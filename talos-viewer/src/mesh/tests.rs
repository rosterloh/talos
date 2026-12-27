use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use talos_urdf::{Robot, Vec3};
use tempfile::TempDir;

use super::{MAX_FILE_BYTES, Meshes, bounds, load, local_transform};

/// One right triangle, legs of 1 along X and 2 along Y.
const CORNERS: [[f32; 3]; 3] = [[0.0; 3], [1.0, 0.0, 0.0], [0.0, 2.0, 0.0]];
const ASCII_STL: &str = "solid t\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\n\
                         vertex 0 2 0\nendloop\nendfacet\nendsolid t\n";
const OBJ: &str = "v 0 0 0\nv 1 0 0\nv 0 2 0\nf 1 2 3\n";

/// With a zero normal, as many exporters write.
fn binary_stl(corners: [[f32; 3]; 3]) -> Vec<u8> {
    let mut out = vec![0; 80];
    out.extend(1u32.to_le_bytes());
    out.extend([0; 12]);
    out.extend(corners.as_flattened().iter().flat_map(|c| c.to_le_bytes()));
    out.extend([0; 2]);
    out
}

/// `ws/arm/meshes/...` is the package, `ws/secret.stl` a valid mesh outside it.
struct Workspace(TempDir);

impl Workspace {
    fn new() -> Self {
        let ws = Self(tempfile::tempdir().unwrap());
        ws.write("arm/meshes/part.stl", binary_stl(CORNERS));
        ws.write("secret.stl", binary_stl(CORNERS));
        ws
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.path().join(file)
    }

    fn write(&self, file: &str, bytes: impl AsRef<[u8]>) {
        let path = self.path(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// Load `<mesh>` visuals given as (filename, other attributes), after one sphere.
    fn load(&self, visuals: &[(&str, &str)]) -> (Robot, Meshes, Vec<String>) {
        let visuals: String = visuals
            .iter()
            .map(|(file, attrs)| {
                format!(
                    r#"<visual><origin xyz="10 0 0"/>
                       <geometry><mesh filename="{file}" {attrs}/></geometry></visual>"#
                )
            })
            .collect();
        let robot = Robot::from_urdf_str(&format!(
            r#"<robot name="r"><link name="l">
                 <visual><geometry><sphere radius="1"/></geometry></visual>{visuals}
                 <collision><geometry><mesh filename="package://arm/meshes/part.stl"/></geometry></collision>
               </link></robot>"#
        ))
        .unwrap();
        let (meshes, warnings) = load(
            &robot,
            Some(&self.path("arm/urdf")),
            &[self.path("empty"), self.path("")],
        );
        (robot, meshes, warnings)
    }

    /// The only warning from loading `uri`, which must not produce a mesh.
    fn rejected(&self, uri: &str) -> String {
        let (_, meshes, warnings) = self.load(&[(uri, "")]);
        assert!(meshes.is_empty(), "{uri} was loaded");
        let [warning] = &warnings[..] else {
            panic!("{uri}: {warnings:?}");
        };
        assert!(warning.contains(uri), "{warning}");
        warning.clone()
    }
}

#[test]
fn resolves_every_kind_of_uri() {
    let ws = Workspace::new();
    fs::create_dir(ws.path("arm/urdf")).unwrap();
    let file = ws.path("arm/meshes/part.stl");
    let file = file.to_str().unwrap();
    let uris = [
        "package://arm/meshes/part.stl",
        "package://arm/meshes/../meshes/part.stl",
        &format!("file://{file}"),
        &format!("file://localhost{file}"),
        "../meshes/part.stl",
        file,
    ];
    let (_, meshes, warnings) = ws.load(&uris.map(|u| (u, "")));
    assert_eq!(warnings, [""; 0]);
    assert_eq!(meshes.len(), uris.len());
    // One file, however it is named, is loaded once.
    assert!(meshes.values().all(|m| Rc::ptr_eq(m, &meshes[&1])));
}

#[test]
fn unresolvable_uris_are_rejected() {
    let ws = Workspace::new();
    for (uri, why) in [
        ("package://leg/part.stl", "--package-path"),
        ("package://arm/meshes/missing.stl", "No such file"),
        ("http://example.com/part.stl", "scheme"),
        ("file://part.stl", "absolute"),
        ("package://arm/meshes/part.step", "unsupported"),
    ] {
        let warning = ws.rejected(uri);
        assert!(warning.contains(why), "{warning}");
    }
}

#[test]
fn package_uris_cannot_leave_the_package() {
    let ws = Workspace::new();
    let absolute = format!("package://arm/{}", ws.path("secret.stl").display());
    for uri in ["package://arm/../secret.stl", &absolute] {
        let warning = ws.rejected(uri);
        assert!(warning.contains("leaves the package"), "{warning}");
    }
    for uri in ["package://../secret.stl", "package://./secret.stl"] {
        let warning = ws.rejected(uri);
        assert!(warning.contains("invalid package name"), "{warning}");
    }
    ws.rejected(&format!("package://{}", ws.path("secret.stl").display()));
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_leave_the_package() {
    use std::os::unix::fs::symlink;
    let ws = Workspace::new();
    symlink(ws.path("secret.stl"), ws.path("arm/meshes/link.stl")).unwrap();
    symlink(ws.path(""), ws.path("arm/up")).unwrap();
    symlink("part.stl", ws.path("arm/meshes/alias.stl")).unwrap();
    for uri in [
        "package://arm/meshes/link.stl",
        "package://arm/up/secret.stl",
    ] {
        let warning = ws.rejected(uri);
        assert!(warning.contains("leaves the package"), "{warning}");
    }
    let (_, meshes, _) = ws.load(&[("package://arm/meshes/alias.stl", "")]);
    assert_eq!(meshes.len(), 1, "a link inside the package is fine");
}

#[test]
fn loads_each_format() {
    let ws = Workspace::new();
    ws.write("arm/ascii.STL", ASCII_STL);
    ws.write("arm/plain.obj", OBJ);
    // `mtllib` could name any file, so it is ignored.
    ws.write(
        "arm/material.obj",
        format!("mtllib ../secret.mtl\nusemtl m\n{OBJ}"),
    );
    let uris = ["meshes/part.stl", "ascii.STL", "plain.obj", "material.obj"]
        .map(|f| format!("package://arm/{f}"));
    let (_, meshes, warnings) = ws.load(&[0, 1, 2, 3].map(|i| (uris[i].as_str(), "")));
    assert_eq!(warnings, [""; 0]);
    for i in 1..=4 {
        let m = &meshes[&i];
        assert_eq!(m.positions, CORNERS, "{}", uris[i - 1]);
        // Binary STL gives a zero normal and OBJ none: both come from the triangle.
        assert_eq!(m.normals, [[0.0, 0.0, 1.0]; 3], "{}", uris[i - 1]);
        assert_eq!(m.indices, [0, 1, 2]);
    }
}

#[test]
fn scale_applies_after_the_visual_origin() {
    let ws = Workspace::new();
    let part = "package://arm/meshes/part.stl";
    let (robot, meshes, warnings) = ws.load(&[
        (part, r#"scale="0.001 0.001 0.001""#),
        (part, r#"scale="1 -1 1""#),
        (part, r#"scale="1 0 1""#),
    ]);
    let corner = |i: usize| {
        let (_, max) = bounds(&meshes[&i]);
        local_transform(&robot.visuals[i]).transform_point3(max)
    };
    assert!(corner(1).abs_diff_eq(Vec3::new(10.001, 0.002, 0.0), 1e-5));
    assert!(corner(2).abs_diff_eq(Vec3::new(11.0, -2.0, 0.0), 1e-5));
    // Scale is per visual, so the mirrored one still shares the file's mesh.
    assert!(Rc::ptr_eq(&meshes[&1], &meshes[&2]));
    assert!(!meshes.contains_key(&3));
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("scale"), "{warnings:?}");

    // The start camera frames the scaled mesh: sphere from x = -1, mirrored part to x = 11.
    let camera = crate::initial_camera(&robot, &HashMap::new(), &meshes);
    assert!((4.5..5.5).contains(&camera.target.x), "{}", camera.target);
}

#[test]
fn broken_files_warn_and_the_rest_loads() {
    let ws = Workspace::new();
    let mut nan = CORNERS;
    nan[1][0] = f32::NAN;
    let stl = binary_stl(CORNERS);
    for (name, bytes) in [
        ("truncated.stl", &stl[..stl.len() - 9]),
        ("no_triangles.stl", &stl[..84]),
        ("empty.stl", b""),
        ("nan.stl", &binary_stl(nan)),
        ("cut_ascii.stl", &ASCII_STL.as_bytes()[..60]),
        ("range.obj", b"v 0 0 0\nf 1 2 9\n"),
        ("text.obj", b"not a mesh\n"),
    ] {
        ws.write(&format!("arm/{name}"), bytes);
        let bad = format!("package://arm/{name}");
        // Twice, to check for a single warning per file.
        let (_, meshes, warnings) = ws.load(&[
            (&bad, ""),
            ("package://arm/meshes/part.stl", ""),
            (&bad, ""),
        ]);
        assert_eq!(meshes.keys().collect::<Vec<_>>(), [&2], "{name}");
        assert_eq!(warnings.len(), 1, "{name}: {warnings:?}");
        assert!(warnings[0].contains(name), "{warnings:?}");
    }
}

#[test]
fn oversized_files_and_directories_are_not_read() {
    let ws = Workspace::new();
    ws.write("arm/huge.stl", "");
    let huge = fs::File::options()
        .write(true)
        .open(ws.path("arm/huge.stl"))
        .unwrap();
    huge.set_len(MAX_FILE_BYTES + 1).unwrap(); // sparse
    fs::create_dir(ws.path("arm/dir.stl")).unwrap();
    assert!(ws.rejected("package://arm/huge.stl").contains("larger"));
    assert!(ws.rejected("package://arm/dir.stl").contains("regular"));
}

#[test]
fn dae_gets_one_warning_and_no_collision_substitute() {
    let ws = Workspace::new();
    let dae = ("package://arm/meshes/part.dae", "");
    let (robot, meshes, warnings) = ws.load(&[dae, dae]);
    assert_eq!(robot.visuals.len(), 3, "sphere and two DAE visuals only");
    assert!(meshes.is_empty());
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("DAE is not supported yet"));
}
