//! Slint 3D URDF viewer: orbit a robot model and drive its joints with sliders.

mod mesh;
mod renderer;

use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::PathBuf;
use std::rc::Rc;

use clap::Parser;
use mesh::Meshes;
use renderer::{MAX_DISTANCE, MIN_DISTANCE, OrbitCamera, Renderer};
use slint::wgpu_30::WGPUConfiguration;
use slint::{Model, VecModel};
use talos_urdf::{Joint, JointKind, Robot, Shape, Vec3};

/// 3D URDF viewer
#[derive(Parser)]
#[command(name = "talos-viewer")]
struct Cli {
    /// URDF file to show (default: a bundled demo arm)
    urdf: Option<PathBuf>,

    /// Directory holding ROS packages: package://<pkg>/... is read from <DIR>/<pkg>/...
    /// Repeat to search several; the first one holding <pkg> is used
    #[arg(long, value_name = "DIR")]
    package_path: Vec<PathBuf>,
}

slint::slint! {
    #[edition = "1.19"]
    import { Slider, ScrollView } from "std-widgets.slint";

    export struct JointSlider { name: string, value: float, minimum: float, maximum: float }

    export component App inherits Window {
        title: "Talos viewer";
        preferred-width: 1100px;
        preferred-height: 720px;

        in property <image> texture;
        out property <int> texture-width: view.width / 1phx;
        out property <int> texture-height: view.height / 1phx;
        in-out property <[JointSlider]> joints;
        callback joint-changed(int, float);
        callback orbit(float, float);
        callback zoom(float);

        HorizontalLayout {
            view := Rectangle {
                horizontal-stretch: 1;
                Image { source: root.texture; width: 100%; height: 100%; }
                TouchArea {
                    property <length> last-x;
                    property <length> last-y;
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down {
                            self.last-x = self.mouse-x;
                            self.last-y = self.mouse-y;
                        }
                    }
                    moved => {
                        root.orbit((self.mouse-x - self.last-x) / 1px, (self.mouse-y - self.last-y) / 1px);
                        self.last-x = self.mouse-x;
                        self.last-y = self.mouse-y;
                    }
                    scroll-event(e) => {
                        root.zoom(e.delta-y / 1px);
                        accept
                    }
                }
            }
            ScrollView {
                width: 300px;
                VerticalLayout {
                    padding: 12px;
                    spacing: 6px;
                    alignment: start;
                    for joint[i] in root.joints: VerticalLayout {
                        Text { text: joint.name + ": " + Math.round(joint.value * 1000) / 1000; }
                        Slider {
                            minimum: joint.minimum;
                            maximum: joint.maximum;
                            // Default step is 1, which skips a 4 cm gripper range in one key press.
                            step: (joint.maximum - joint.minimum) / 100;
                            value: joint.value;
                            changed(v) => { root.joint-changed(i, v); }
                        }
                    }
                }
            }
        }
    }
}

struct State {
    robot: Robot,
    meshes: Meshes,
    positions: HashMap<String, f64>,
    camera: OrbitCamera,
    renderer: Option<Renderer>,
}

/// Slider range, or `None` when equal, missing or non-finite limits lock the joint.
fn slider_range(j: &Joint) -> Option<(f64, f64)> {
    if j.kind == JointKind::Continuous {
        return Some((-PI, PI));
    }
    // Checked as the f32 Slint gets: 1..1.00000001 collapses and 1e39 overflows there.
    let (lo, hi) = (j.lower as f32, j.upper as f32);
    (lo.is_finite() && hi.is_finite() && lo < hi).then_some((j.lower, j.upper))
}

/// Start pose: every movable joint at zero, clamped into its limits.
fn initial_positions(robot: &Robot) -> HashMap<String, f64> {
    robot
        .joints()
        .iter()
        .filter(|j| j.is_movable())
        .map(|j| {
            let q = match slider_range(j) {
                Some((lo, hi)) => 0f64.clamp(lo, hi),
                None if j.lower.is_finite() => j.lower,
                None => 0.0,
            };
            (j.name.clone(), q)
        })
        .collect()
}

fn sliders(robot: &Robot, positions: &HashMap<String, f64>) -> Vec<JointSlider> {
    robot
        .joints()
        .iter()
        .filter(|j| j.is_movable())
        .filter_map(|j| {
            let (lo, hi) = slider_range(j)?;
            Some(JointSlider {
                name: j.name.as_str().into(),
                value: positions[&j.name] as f32,
                minimum: lo as f32,
                maximum: hi as f32,
            })
        })
        .collect()
}

/// Frame the drawn visuals at the start pose, or the link origins when none are drawn.
fn initial_camera(robot: &Robot, positions: &HashMap<String, f64>, meshes: &Meshes) -> OrbitCamera {
    let poses = robot.link_poses(positions);
    // Drawn visuals only: an empty `world` link or a skipped mesh far away must not pull
    // the target off what is on screen.
    let spheres: Vec<(Vec3, f32)> = robot
        .visuals
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let (centre, radius) = match (&v.shape, meshes.get(&i)) {
                (Shape::Mesh { scale, .. }, Some(m)) => {
                    let (lo, hi) = mesh::bounds(m);
                    ((lo + hi) / 2.0, ((hi - lo) / 2.0 * *scale).length())
                }
                (Shape::Mesh { .. }, None) => return None,
                _ => (Vec3::ZERO, v.shape.bounding_radius()),
            };
            let model = poses[v.link] * mesh::local_transform(v);
            Some((model.transform_point3(centre), radius))
        })
        .collect();
    let spheres = if spheres.is_empty() {
        poses.iter().map(|m| (m.w_axis.truncate(), 0.0)).collect()
    } else {
        spheres
    };
    let (min, max) = spheres
        .into_iter()
        .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(lo, hi), (c, r)| {
            (lo.min(c - r), hi.max(c + r))
        });
    let radius = ((max - min).length() / 2.0).max(0.3);
    OrbitCamera {
        target: (min + max) / 2.0,
        yaw: 0.6,
        pitch: 0.35,
        // 3x the bounding radius fits it inside the 45° field of view on the narrower axis.
        distance: (radius * 3.0).clamp(MIN_DISTANCE, MAX_DISTANCE),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let xml = match &cli.urdf {
        Some(path) => {
            std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?
        }
        None => include_str!("../demo.urdf").to_owned(),
    };
    let robot = Robot::from_urdf_str(&xml)?;
    let urdf_dir = cli.urdf.as_deref().and_then(|p| p.parent());
    let (meshes, warnings) = mesh::load(&robot, urdf_dir, &cli.package_path);
    for w in warnings {
        eprintln!("warning: {w}");
    }

    slint::BackendSelector::new()
        .require_wgpu_30(WGPUConfiguration::default())
        .select()?;

    let app = App::new()?;
    let positions = initial_positions(&robot);
    let joints = Rc::new(VecModel::from(sliders(&robot, &positions)));
    app.set_joints(joints.clone().into());

    let state = Rc::new(RefCell::new(State {
        camera: initial_camera(&robot, &positions, &meshes),
        positions,
        renderer: None,
        meshes,
        robot,
    }));

    let weak = app.as_weak();
    app.on_joint_changed({
        let state = state.clone();
        move |i, value| {
            let i = i as usize;
            let Some(mut row) = joints.row_data(i) else {
                return;
            };
            state
                .borrow_mut()
                .positions
                .insert(row.name.to_string(), value.into());
            row.value = value;
            joints.set_row_data(i, row);
        }
    });
    app.on_orbit({
        let (state, weak) = (state.clone(), weak.clone());
        move |dx, dy| {
            state.borrow_mut().camera.orbit(dx, dy);
            weak.upgrade().inspect(|app| app.window().request_redraw());
        }
    });
    app.on_zoom({
        let (state, weak) = (state.clone(), weak.clone());
        move |delta| {
            state.borrow_mut().camera.zoom(delta);
            weak.upgrade().inspect(|app| app.window().request_redraw());
        }
    });

    app.window().set_rendering_notifier(move |rendering, api| {
        let mut state = state.borrow_mut();
        let state = &mut *state;
        match (rendering, api) {
            (
                slint::RenderingState::RenderingSetup,
                slint::GraphicsAPI::WGPU30 { device, queue, .. },
            ) => {
                state.renderer = Some(Renderer::new(device, queue, &state.robot, &state.meshes));
            }
            (slint::RenderingState::BeforeRendering, _) => {
                let (Some(renderer), Some(app)) = (state.renderer.as_mut(), weak.upgrade()) else {
                    return;
                };
                let texture = renderer.render(
                    &state.positions,
                    &state.camera,
                    app.get_texture_width() as u32,
                    app.get_texture_height() as u32,
                );
                match slint::Image::try_from(texture) {
                    Ok(image) => app.set_texture(image),
                    Err(e) => eprintln!("cannot display viewport texture: {e}"),
                }
            }
            (slint::RenderingState::RenderingTeardown, _) => state.renderer = None,
            _ => {}
        }
    })?;

    app.run()?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
fn demo_robot() -> Robot {
    Robot::from_urdf_str(include_str!("../demo.urdf")).unwrap()
}
