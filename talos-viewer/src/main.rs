//! Slint 3D URDF viewer: orbit a robot model, drive its joints with sliders,
//! or show the live robot from a Talos agent.
//!
//! Usage: `talos-viewer [path/to/robot.urdf]` (defaults to the bundled demo
//! arm), or `talos-viewer --socket ...` / `--remote ...` for the live robot.

mod live;
mod renderer;

use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use clap::Parser;
use renderer::{MAX_DISTANCE, MIN_DISTANCE, OrbitCamera, Renderer};
use slint::wgpu_30::WGPUConfiguration;
use slint::{Model, VecModel};
use talos_urdf::{Joint, JointKind, Robot, Shape, Vec3};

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
        // Live mode: the pose comes from the agent, the sliders only display.
        in property <bool> live;
        in property <string> status;
        // True when the status needs attention (stale, disconnected, invalid).
        in property <bool> status-warn;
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
                    if root.live: Text {
                        text: root.status;
                        wrap: word-wrap;
                        color: root.status == "live" ? #2f9e44
                            : root.status-warn ? #d9480f
                            : #868e96;
                    }
                    for joint[i] in root.joints: VerticalLayout {
                        Text { text: joint.name + ": " + Math.round(joint.value * 1000) / 1000; }
                        Slider {
                            minimum: joint.minimum;
                            maximum: joint.maximum;
                            // Default step is 1, which skips a 4 cm gripper range in one key press.
                            step: (joint.maximum - joint.minimum) / 100;
                            value: joint.value;
                            // Live mode never commands joints; the sliders only display.
                            enabled: !root.live;
                            changed(v) => { root.joint-changed(i, v); }
                        }
                    }
                }
            }
        }
    }
}

#[derive(Parser)]
#[command(
    name = "talos-viewer",
    about = "3D URDF viewer: a file, or the live robot from an agent"
)]
struct Cli {
    /// URDF file to open; omit to use --socket/--remote or the bundled demo arm
    file: Option<PathBuf>,

    /// Path to the agent Unix socket (mutually exclusive with --remote)
    #[arg(long, conflicts_with = "remote")]
    socket: Option<String>,

    /// Remote agent address for QUIC transport, e.g. 192.168.1.50:4433
    #[arg(long)]
    remote: Option<String>,

    /// Client certificate and trusted agents for --remote
    /// (default: ~/.config/talos/client.toml)
    #[arg(long)]
    client_config: Option<PathBuf>,
}

/// The connection options the CLI offers, resolved for live mode.
fn connection(cli: &Cli) -> Result<Option<live::Connection>, Box<dyn std::error::Error>> {
    #[cfg(feature = "quic")]
    if let Some(addr) = &cli.remote {
        let settings = talos_common::config::ClientConfig::load(cli.client_config.as_deref())?.quic;
        if settings.insecure {
            eprintln!("warning: insecure = true, the agent's identity is not checked");
        }
        return Ok(Some(live::Connection::Quic {
            addr: addr.clone(),
            settings,
        }));
    }
    #[cfg(not(feature = "quic"))]
    if cli.remote.is_some() {
        return Err("this build was compiled without QUIC support (--remote not available)".into());
    }
    Ok(cli.socket.as_ref().map(|path| live::Connection::Uds {
        socket_path: path.clone(),
    }))
}

struct State {
    /// `None` in live mode until `/robot_description` arrives.
    robot: Option<Robot>,
    positions: HashMap<String, f64>,
    camera: OrbitCamera,
    renderer: Option<Renderer>,
    /// Slint's wgpu handles, kept so the renderer can be rebuilt when the
    /// robot changes.
    gpu: Option<(slint::wgpu_30::wgpu::Device, slint::wgpu_30::wgpu::Queue)>,
    live: bool,
    /// The URDF text currently loaded, to ignore replays of the same description.
    urdf: Option<String>,
    /// Latest parsed `/joint_states` so far, applied when the model is rebuilt.
    latest_positions: Option<HashMap<String, f64>>,
    last_joint: Option<Instant>,
    connected: bool,
    /// Connection error or invalid URDF; shown until the next good event.
    problem: Option<String>,
    /// The status text last shown, so the property is only set when it changes.
    shown: String,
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
fn initial_camera(robot: &Robot, positions: &HashMap<String, f64>) -> OrbitCamera {
    let poses = robot.link_poses(positions);
    // Drawn visuals only: an empty `world` link or a skipped mesh far away must not pull
    // the target off what is on screen. Include meshes once they are loaded.
    let spheres: Vec<(Vec3, f32)> = robot
        .visuals
        .iter()
        .filter(|v| !matches!(v.shape, Shape::Mesh { .. }))
        .map(|v| {
            let centre = (poses[v.link] * v.origin).w_axis.truncate();
            (centre, v.shape.bounding_radius())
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

/// Parse a URDF, warning about the mesh visuals it cannot draw yet.
fn robot_from_urdf(xml: &str) -> Result<Robot, Box<dyn std::error::Error>> {
    let robot = Robot::from_urdf_str(xml)?;
    for v in &robot.visuals {
        if let talos_urdf::Shape::Mesh { filename, .. } = &v.shape {
            eprintln!("skipping mesh {filename}: mesh loading is not supported yet");
        }
    }
    Ok(robot)
}

/// The status line in live mode.
fn current_status(state: &State) -> String {
    if let Some(p) = &state.problem {
        return p.clone();
    }
    if !state.connected {
        return "connecting…".into();
    }
    if state.robot.is_none() {
        return format!("waiting for {}…", live::URDF_TOPIC);
    }
    match state.last_joint {
        None => format!("stale — no {} yet", live::JOINT_STATE_TOPIC),
        Some(t) if t.elapsed() >= live::STALE_AFTER => format!(
            "stale — no {} for {}s",
            live::JOINT_STATE_TOPIC,
            t.elapsed().as_secs()
        ),
        Some(_) => "live".into(),
    }
}

/// True when the status is not just transitional (connecting, waiting).
fn status_warn(status: &str) -> bool {
    status != "live" && status != "connecting…" && !status.starts_with("waiting for ")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if cli.file.is_some()
        && (cli.socket.is_some() || cli.remote.is_some() || cli.client_config.is_some())
    {
        return Err("pass a URDF file or agent connection options, not both".into());
    }
    let connection = connection(&cli)?;
    let robot = match &cli.file {
        Some(path) => {
            let xml =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            Some(robot_from_urdf(&xml)?)
        }
        // Live mode starts empty and fills in from /robot_description.
        None if connection.is_some() => None,
        None => Some(robot_from_urdf(include_str!("../demo.urdf"))?),
    };

    slint::BackendSelector::new()
        .require_wgpu_30(WGPUConfiguration::default())
        .select()?;

    let app = App::new()?;
    let positions = robot.as_ref().map(initial_positions).unwrap_or_default();
    let camera = robot
        .as_ref()
        .map(|r| initial_camera(r, &positions))
        .unwrap_or(OrbitCamera {
            target: Vec3::ZERO,
            yaw: 0.6,
            pitch: 0.35,
            distance: 1.0,
        });
    let joints = Rc::new(VecModel::from(
        robot
            .as_ref()
            .map(|r| sliders(r, &positions))
            .unwrap_or_default(),
    ));
    app.set_joints(joints.clone().into());

    let state = Rc::new(RefCell::new(State {
        robot,
        positions,
        camera,
        renderer: None,
        gpu: None,
        live: connection.is_some(),
        urdf: None,
        latest_positions: None,
        last_joint: None,
        connected: connection.is_none(),
        problem: None,
        shown: String::new(),
    }));

    let weak = app.as_weak();
    app.on_joint_changed({
        let state = state.clone();
        let joints = joints.clone();
        move |i, value| {
            // The viewer never sends joint commands; in live mode this must
            // not even move the displayed pose.
            if state.borrow().live {
                return;
            }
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

    let notifier_state = state.clone();
    let notifier_weak = weak.clone();
    app.window().set_rendering_notifier(move |rendering, api| {
        let mut state = notifier_state.borrow_mut();
        let state = &mut *state;
        match (rendering, api) {
            (
                slint::RenderingState::RenderingSetup,
                slint::GraphicsAPI::WGPU30 { device, queue, .. },
            ) => {
                state.gpu = Some((device.clone(), queue.clone()));
            }
            (slint::RenderingState::BeforeRendering, _) => {
                let (Some(app), Some((device, queue)), Some(robot)) = (
                    notifier_weak.upgrade(),
                    state.gpu.clone(),
                    state.robot.as_ref(),
                ) else {
                    return;
                };
                // Rebuilt when the robot changes (a new /robot_description).
                if state.renderer.is_none() {
                    state.renderer = Some(Renderer::new(&device, &queue, robot));
                }
                let Some(renderer) = state.renderer.as_mut() else {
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

    if let Some(connection) = connection {
        let (tx, rx) = std::sync::mpsc::channel();
        // The session future is not Send (the ProtocolClient trait does not
        // promise Send futures), so it gets its own thread and runtime.
        std::thread::Builder::new()
            .name("talos-live".into())
            .spawn(move || {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = tx.send(live::Event::Disconnected(e.to_string()));
                        return;
                    }
                };
                rt.block_on(live::run(connection, tx));
            })?;
        app.set_live(true);

        // Drain agent events and refresh the status; the timer must stay
        // alive, so it is bound here rather than started and dropped.
        let timer_state = state.clone();
        let timer_joints = joints.clone();
        let weak_timer = weak.clone();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(33),
            move || {
                let Some(app) = weak_timer.upgrade() else {
                    return;
                };
                let mut state = timer_state.borrow_mut();
                let mut dirty = false;
                while let Ok(event) = rx.try_recv() {
                    dirty = true;
                    match event {
                        live::Event::Connected => {
                            state.connected = true;
                            state.problem = None;
                        }
                        live::Event::Disconnected(msg) => {
                            state.connected = false;
                            state.problem = Some(format!("disconnected: {msg} — reconnecting…"));
                        }
                        live::Event::RobotDescription(xml) => {
                            // A transient_local replay of the same description
                            // must not reset the model.
                            if state.urdf.as_deref() == Some(xml.as_str()) {
                                continue;
                            }
                            match robot_from_urdf(&xml) {
                                Ok(robot) => {
                                    state.urdf = Some(xml);
                                    state.positions = state
                                        .latest_positions
                                        .clone()
                                        .unwrap_or_else(|| initial_positions(&robot));
                                    state.robot = Some(robot);
                                    state.camera = initial_camera(
                                        state.robot.as_ref().unwrap(),
                                        &state.positions,
                                    );
                                    state.renderer = None;
                                    timer_joints.set_vec(sliders(
                                        state.robot.as_ref().unwrap(),
                                        &state.positions,
                                    ));
                                }
                                Err(e) => {
                                    state.problem =
                                        Some(format!("invalid {}: {e}", live::URDF_TOPIC));
                                }
                            }
                        }
                        live::Event::JointState(positions) => {
                            state.last_joint = Some(Instant::now());
                            // Merge, so a partial message keeps the other
                            // joints where they were, slider and pose alike.
                            state
                                .latest_positions
                                .get_or_insert_with(HashMap::new)
                                .extend(positions.iter().map(|(k, v)| (k.clone(), *v)));
                            state.positions.extend(positions);
                            for i in 0..timer_joints.row_count() {
                                let Some(mut row) = timer_joints.row_data(i) else {
                                    continue;
                                };
                                if let Some(q) = state.positions.get(row.name.as_str()) {
                                    row.value = *q as f32;
                                    timer_joints.set_row_data(i, row);
                                }
                            }
                        }
                    }
                }
                let status = current_status(&state);
                if status != state.shown {
                    state.shown = status.clone();
                    app.set_status_warn(status_warn(&status));
                    app.set_status(status.into());
                    dirty = true;
                }
                if dirty {
                    app.window().request_redraw();
                }
            },
        );
    }

    app.run()?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
fn demo_robot() -> Robot {
    Robot::from_urdf_str(include_str!("../demo.urdf")).unwrap()
}
