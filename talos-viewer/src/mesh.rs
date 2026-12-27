//! Loads the URDF's mesh files from local disk.
//!
//! The URDF and the files it names are untrusted: anything wrong with a mesh becomes a
//! warning and that visual is left out.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::panic::catch_unwind;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use talos_urdf::{Mat4, Robot, Shape, TriMesh, Vec3, Visual};

#[cfg(test)]
mod tests;

/// Loaded meshes by index into [`Robot::visuals`]; visuals of the same file share one.
pub type Meshes = HashMap<usize, Rc<TriMesh>>;

const MAX_FILE_BYTES: u64 = 64 << 20;
/// 72 bytes of vertices each, which keeps a mesh within wgpu's default 256 MiB buffer limit.
const MAX_TRIANGLES: usize = 2_000_000;

/// Load every mesh visual of `robot`, with one warning per file (or bad scale) skipped.
///
/// Relative paths start at `urdf_dir`; `package://` is looked up in `package_paths`.
pub fn load(
    robot: &Robot,
    urdf_dir: Option<&Path>,
    package_paths: &[PathBuf],
) -> (Meshes, Vec<String>) {
    let mut meshes = Meshes::new();
    let mut warnings = vec![];
    let mut by_uri: HashMap<&str, Option<Rc<TriMesh>>> = HashMap::new();
    // Different URIs can name one file.
    let mut by_file: HashMap<PathBuf, Option<Rc<TriMesh>>> = HashMap::new();
    for (i, v) in robot.visuals.iter().enumerate() {
        let Shape::Mesh { filename, scale } = &v.shape else {
            continue;
        };
        // {filename:?} below: Debug escapes control characters meant for the terminal.
        let mesh = by_uri.entry(filename).or_insert_with(|| {
            let mut warn = |e: String| {
                warnings.push(format!("skipping mesh {filename:?}: {e}"));
                None
            };
            let found = Format::of(filename)
                .and_then(|f| Ok((f, resolve(filename, urdf_dir, package_paths)?)));
            let (format, path) = match found {
                Ok(found) => found,
                Err(e) => return warn(e),
            };
            by_file
                .entry(path)
                .or_insert_with_key(|path| match read(path, format) {
                    Ok(mesh) => Some(Rc::new(mesh)),
                    Err(e) => warn(e),
                })
                .clone()
        });
        let Some(mesh) = mesh else { continue };
        let (lo, hi) = bounds(mesh);
        let usable = scale.cmpne(Vec3::ZERO).all()
            && [lo, hi].iter().all(|c| (*c * *scale).length().is_finite());
        if usable {
            meshes.insert(i, mesh.clone());
        } else {
            let scale = scale.to_array();
            warnings.push(format!(
                "skipping mesh {filename:?}: unusable scale {scale:?}"
            ));
        }
    }
    (meshes, warnings)
}

/// Geometry to link frame: the visual's origin, then the mesh scale if it has one.
pub fn local_transform(v: &Visual) -> Mat4 {
    match v.shape {
        Shape::Mesh { scale, .. } => v.origin * Mat4::from_scale(scale),
        _ => v.origin,
    }
}

/// Axis-aligned (min, max) of an unscaled mesh.
pub fn bounds(mesh: &TriMesh) -> (Vec3, Vec3) {
    mesh.positions
        .iter()
        .map(|p| Vec3::from(*p))
        .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(lo, hi), p| {
            (lo.min(p), hi.max(p))
        })
}

#[derive(Clone, Copy)]
enum Format {
    Stl,
    Obj,
    Dae,
}

impl Format {
    fn of(uri: &str) -> Result<Self, String> {
        let ext = Path::new(uri).extension().unwrap_or_default();
        match ext.to_ascii_lowercase().to_str() {
            Some("stl") => Ok(Self::Stl),
            Some("obj") => Ok(Self::Obj),
            Some("dae") => Ok(Self::Dae),
            _ => Err("unsupported mesh format, expected .stl, .obj or .dae".into()),
        }
    }
}

/// Canonical path of the file `uri` names. A `package://` file must lie inside its package.
fn resolve(
    uri: &str,
    urdf_dir: Option<&Path>,
    package_paths: &[PathBuf],
) -> Result<PathBuf, String> {
    let canonical = |p: &Path| p.canonicalize().map_err(|e| format!("{p:?}: {e}"));
    if let Some(rest) = uri.strip_prefix("package://") {
        let (package, file) = rest.split_once('/').unwrap_or((rest, ""));
        // Exactly one plain name: not `..`, `.` or empty, which would move the root itself.
        let mut parts = Path::new(package).components();
        if !matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        ) {
            return Err("invalid package name".into());
        }
        let root = package_paths
            .iter()
            .map(|dir| dir.join(package))
            .find(|dir| dir.is_dir())
            .ok_or_else(|| format!("package {package:?} is not in any --package-path directory"))?;
        let root = canonical(&root)?;
        // `file` may start with `/`, which would make `join` drop the root; the check catches it.
        let path = canonical(&root.join(file))?;
        // Compared after resolving `..` and symlinks.
        if !path.starts_with(&root) {
            return Err(format!("leaves the package directory {root:?}"));
        }
        return Ok(path);
    }
    if let Some(path) = uri.strip_prefix("file://") {
        let path = path.strip_prefix("localhost").unwrap_or(path);
        if !path.starts_with('/') {
            return Err("file:// needs an absolute path".into());
        }
        return canonical(Path::new(path));
    }
    if uri.contains("://") {
        return Err("unsupported URI scheme".into());
    }
    let dir = urdf_dir.ok_or("a relative path needs a URDF file to start from")?;
    canonical(&dir.join(uri))
}

fn read(path: &Path, format: Format) -> Result<TriMesh, String> {
    let too_big = || format!("larger than {} MiB", MAX_FILE_BYTES >> 20);
    // Checked before opening: opening a FIFO blocks.
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(too_big());
    }
    let mut bytes = vec![];
    File::open(path)
        .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_big());
    }
    parse(&bytes, format)
}

fn parse(bytes: &[u8], format: Format) -> Result<TriMesh, String> {
    let scene = catch_unwind(|| match format {
        Format::Stl => mesh_loader::stl::from_slice(bytes),
        // No path, so `mtllib` is ignored: it could name any file on this machine.
        Format::Obj => mesh_loader::obj::from_slice(bytes, None, |_| {
            Err::<Vec<u8>, _>(io::ErrorKind::Unsupported.into())
        }),
        // One mesh per use of a geometry, placed and in metres. Bytes only, so the images
        // it names are not looked for. `up_axis` is ignored, as in RViz.
        Format::Dae => mesh_loader::collada::from_slice(bytes),
    })
    .map_err(|_| "the mesh parser panicked")?
    .map_err(|e| e.to_string())?;

    let triangles: usize = scene.meshes.iter().map(|m| m.faces.len()).sum();
    if triangles == 0 {
        return Err("no triangles in the file".into());
    }
    if triangles > MAX_TRIANGLES {
        return Err(format!("{triangles} triangles, more than {MAX_TRIANGLES}"));
    }
    let mut out = TriMesh::default();
    for m in &scene.meshes {
        for face in &m.faces {
            let mut corners = [Vec3::ZERO; 3];
            for (c, &i) in corners.iter_mut().zip(face) {
                let v = m
                    .vertices
                    .get(i as usize)
                    .ok_or("face index out of range")?;
                *c = Vec3::from(*v);
                if !c.is_finite() {
                    return Err("vertex coordinate is not finite".into());
                }
            }
            let [a, b, c] = corners;
            // Many exporters write zero STL normals; OBJ and DAE normals are optional.
            let flat = (b - a).cross(c - a).normalize_or(Vec3::Z);
            for (corner, &i) in corners.iter().zip(face) {
                let given = m.normals.get(i as usize).map_or(Vec3::ZERO, |&n| n.into());
                out.indices.push(out.positions.len() as u32);
                out.positions.push(corner.to_array());
                out.normals.push(given.normalize_or(flat).to_array());
            }
        }
    }
    Ok(out)
}
