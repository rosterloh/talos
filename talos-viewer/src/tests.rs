use std::collections::HashMap;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use futures_util::{SinkExt, StreamExt};
use slint::wgpu_30::wgpu;
use slint::{Model, VecModel};
use talos_common::protocol::codec::BincodeCodec;
use talos_common::protocol::hello::agent_handshake;
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::{DynValue, Timestamp, TopicSub};
use talos_common::session::uds::UdsProtocolClient;
use talos_urdf::{Robot, Vec3};
use tokio_util::codec::{FramedRead, FramedWrite};

use crate::renderer::Renderer;
use crate::{
    JointSlider, State, apply_event, current_status, initial_camera, initial_positions, live,
    sliders,
};

/// wgpu's native futures complete on first poll, so no executor is needed.
fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            return v;
        }
    }
}

fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::default();
    let adapter = block_on(instance.request_adapter(&Default::default())).ok()?;
    block_on(adapter.request_device(&Default::default())).ok()
}

fn pixel(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    x: u32,
    y: u32,
) -> [u8; 4] {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 256,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: None,
                rows_per_image: None,
            },
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let px = buffer.slice(..4).get_mapped_range().unwrap();
    [px[0], px[1], px[2], px[3]]
}

#[test]
#[ignore = "needs a wgpu adapter: cargo test -p talos-viewer -- --ignored"]
fn renders_robot_over_background() {
    let (device, queue) = gpu().expect("no wgpu adapter");
    let robot: Robot = crate::demo_robot();
    let mut renderer = Renderer::new(&device, &queue, &robot);
    let positions = initial_positions(&robot);
    let camera = initial_camera(&robot, &positions);
    let texture = renderer.render(&positions, &camera, 200, 200);

    let corner = pixel(&device, &queue, &texture, 0, 0);
    let centre = pixel(&device, &queue, &texture, 100, 100);
    assert_ne!(corner, centre, "robot not drawn at viewport centre");
}

const LIMIT: &str = r#"effort="1" velocity="1""#;

#[test]
fn sliders_start_at_the_drawn_pose() {
    let urdf = format!(
        r#"<robot name="r"><link name="a"/><link name="b"/><link name="c"/><link name="d"/>
      <joint name="offset" type="revolute"><parent link="a"/><child link="b"/>
        <limit lower="0.2" upper="1" {LIMIT}/></joint>
      <joint name="locked" type="revolute"><parent link="a"/><child link="c"/>
        <limit lower="0.3" upper="0.3" {LIMIT}/></joint>
      <joint name="spin" type="continuous"><parent link="a"/><child link="d"/></joint></robot>"#
    );
    let robot = Robot::from_urdf_str(&urdf).unwrap();
    let positions = initial_positions(&robot);
    assert_eq!(
        positions,
        HashMap::from([
            ("offset".to_owned(), 0.2),
            ("locked".to_owned(), 0.3),
            ("spin".to_owned(), 0.0),
        ])
    );
    let sliders = sliders(&robot, &positions);
    let rows: Vec<(&str, f32, f32, f32)> = sliders
        .iter()
        .map(|s| (s.name.as_str(), s.value, s.minimum, s.maximum))
        .collect();
    let pi = std::f32::consts::PI;
    assert_eq!(rows, [("offset", 0.2, 0.2, 1.0), ("spin", 0.0, -pi, pi)]);
}

#[test]
fn camera_starts_outside_large_visuals() {
    let robot = Robot::from_urdf_str(
        r#"<robot name="r"><link name="base"><visual>
          <geometry><box size="3 3 1"/></geometry></visual></link></robot>"#,
    )
    .unwrap();
    let camera = initial_camera(&robot, &HashMap::new());
    // Half the box diagonal is about 2.18 m.
    assert!(camera.distance > 2.2, "distance {}", camera.distance);
}

#[test]
fn non_finite_limits_lock_the_joint() {
    let robot = Robot::from_urdf_str(&format!(
        r#"<robot name="r"><link name="a"/><link name="b"/>
          <joint name="j" type="prismatic"><parent link="a"/><child link="b"/>
            <limit lower="NaN" upper="1" {LIMIT}/></joint></robot>"#
    ))
    .unwrap();
    let positions = initial_positions(&robot);
    assert_eq!(positions["j"], 0.0);
    assert!(sliders(&robot, &positions).is_empty());
}

#[test]
fn camera_frames_visuals_far_from_an_empty_world_link() {
    let robot = Robot::from_urdf_str(
        r#"<robot name="r"><link name="world"/>
          <link name="ball"><visual><geometry><sphere radius="0.2"/></geometry></visual></link>
          <joint name="j" type="fixed"><parent link="world"/><child link="ball"/>
            <origin xyz="500 0 0"/></joint></robot>"#,
    )
    .unwrap();
    let camera = initial_camera(&robot, &HashMap::new());
    assert!(
        camera
            .target
            .abs_diff_eq(talos_urdf::Vec3::new(500.0, 0.0, 0.0), 1e-3)
    );
}

#[test]
fn narrow_viewport_keeps_the_robot_in_view() {
    let robot = Robot::from_urdf_str(
        r#"<robot name="r"><link name="base"><visual>
          <geometry><sphere radius="1"/></geometry></visual></link></robot>"#,
    )
    .unwrap();
    let camera = initial_camera(&robot, &HashMap::new());
    let view_proj = camera.view_proj(200.0 / 720.0);
    for d in [
        talos_urdf::Vec3::X,
        talos_urdf::Vec3::NEG_X,
        talos_urdf::Vec3::Y,
        talos_urdf::Vec3::NEG_Y,
    ] {
        let ndc = view_proj.project_point3(camera.target + d);
        assert!(ndc.x.abs() <= 1.0 && ndc.y.abs() <= 1.0, "{d} -> {ndc}");
    }
}

#[test]
fn skipped_meshes_do_not_move_the_camera() {
    let robot = Robot::from_urdf_str(
        r#"<robot name="r"><link name="base">
          <visual><geometry><sphere radius="1"/></geometry></visual>
          <visual><origin xyz="500 0 0"/><geometry><mesh filename="package://x.stl"/></geometry></visual>
        </link></robot>"#,
    )
    .unwrap();
    let camera = initial_camera(&robot, &HashMap::new());
    assert!(camera.target.length() < 1e-3, "target {}", camera.target);
}

#[test]
fn large_primitive_fits_the_view() {
    let robot = Robot::from_urdf_str(
        r#"<robot name="r"><link name="base"><visual>
          <geometry><sphere radius="25"/></geometry></visual></link></robot>"#,
    )
    .unwrap();
    let camera = initial_camera(&robot, &HashMap::new());
    let view_proj = camera.view_proj(1.0);
    for d in [
        talos_urdf::Vec3::X,
        talos_urdf::Vec3::Y,
        talos_urdf::Vec3::Z,
    ] {
        for p in [camera.target + d * 25.0, camera.target - d * 25.0] {
            let ndc = view_proj.project_point3(p);
            // Inside the viewport and between the clip planes.
            assert!(ndc.x.abs() <= 1.0 && ndc.y.abs() <= 1.0, "{p} -> {ndc}");
            assert!((0.0..=1.0).contains(&ndc.z), "{p} -> {ndc}");
        }
    }
}

#[test]
fn limits_that_collapse_in_f32_lock_the_joint() {
    for (lower, upper) in [("1", "1.00000001"), ("-1e39", "1e39")] {
        let robot = Robot::from_urdf_str(&format!(
            r#"<robot name="r"><link name="a"/><link name="b"/>
              <joint name="j" type="prismatic"><parent link="a"/><child link="b"/>
                <limit lower="{lower}" upper="{upper}" {LIMIT}/></joint></robot>"#
        ))
        .unwrap();
        assert!(
            sliders(&robot, &initial_positions(&robot)).is_empty(),
            "{lower}..{upper}"
        );
    }
}

/// A two-link arm: b sits 1 m along x from a via a z-axis revolute j1, and c
/// sits 1 m along y from b via a z-axis continuous j2.
const LIVE_URDF: &str = r#"<robot name="r">
  <link name="a"/><link name="b"/><link name="c"/>
  <joint name="j1" type="revolute"><parent link="a"/><child link="b"/>
    <origin xyz="1 0 0"/><axis xyz="0 0 1"/>
    <limit lower="-3.2" upper="3.2" effort="1" velocity="1"/></joint>
  <joint name="j2" type="continuous"><parent link="b"/><child link="c"/>
    <origin xyz="0 1 0"/><axis xyz="0 0 1"/></joint>
</robot>"#;

/// A JointState frame in the DynValue shape the agent's bridge produces, with
/// the given name/position order.
fn joint_state_msg(names: &[&str], positions: &[f64]) -> DynValue {
    DynValue::Struct {
        type_name: "JointState".into(),
        fields: vec![
            (
                "name".into(),
                DynValue::Array(
                    names
                        .iter()
                        .map(|n| DynValue::String((*n).to_owned()))
                        .collect(),
                ),
            ),
            (
                "position".into(),
                DynValue::Array(positions.iter().map(|&v| DynValue::F64(v)).collect()),
            ),
        ],
    }
}

fn link_at(robot: &Robot, poses: &[talos_urdf::Mat4], name: &str) -> Vec3 {
    let i = robot
        .links()
        .iter()
        .position(|l| l == name)
        .unwrap_or_else(|| panic!("no link {name}"));
    poses[i].w_axis.truncate()
}

#[test]
fn joint_states_match_by_name_not_message_order() {
    let robot = Robot::from_urdf_str(LIVE_URDF).unwrap();
    // The message lists the joints in the opposite order to the URDF.
    let msg = joint_state_msg(&["j2", "j1"], &[0.5, 1.0]);
    let positions = live::joint_positions(&msg).unwrap();
    assert_eq!(positions["j1"], 1.0);
    assert_eq!(positions["j2"], 0.5);

    let poses = robot.link_poses(&positions);
    // b: 1 m along x from a; the angle only turns it, it does not move it.
    assert!(link_at(&robot, &poses, "b").abs_diff_eq(Vec3::X, 1e-6));
    // c: b plus rotZ(1.0) applied to (0, 1, 0). Matching by index instead
    // would swap the angles and land c at about (0.52, 0.88, 0).
    let expected = Vec3::new(1.0 - 1.0f32.sin(), 1.0f32.cos(), 0.0);
    assert!(
        link_at(&robot, &poses, "c").abs_diff_eq(expected, 1e-6),
        "c at {}",
        link_at(&robot, &poses, "c")
    );
}

#[test]
fn unknown_joint_names_are_kept_but_change_no_pose() {
    let robot = Robot::from_urdf_str(LIVE_URDF).unwrap();
    let msg = joint_state_msg(&["j1", "gripper_roll", "j2"], &[1.0, 9.9, 0.5]);
    let positions = live::joint_positions(&msg).unwrap();
    assert_eq!(positions.len(), 3);
    let poses = robot.link_poses(&positions);
    assert!(
        link_at(&robot, &poses, "c")
            .abs_diff_eq(Vec3::new(1.0 - 1.0f32.sin(), 1.0f32.cos(), 0.0), 1e-6)
    );
}

#[test]
fn malformed_joint_state_frames_are_errors() {
    // One name short of the positions.
    assert!(live::joint_positions(&joint_state_msg(&["j1"], &[0.0, 1.0])).is_err());
    // A position that is not a number.
    let msg = DynValue::Struct {
        type_name: "JointState".into(),
        fields: vec![
            (
                "name".into(),
                DynValue::Array(vec![DynValue::String("j1".into())]),
            ),
            (
                "position".into(),
                DynValue::Array(vec![DynValue::String("x".into())]),
            ),
        ],
    };
    assert!(live::joint_positions(&msg).is_err());
    // No fields at all.
    let msg = DynValue::Struct {
        type_name: "JointState".into(),
        fields: vec![],
    };
    assert!(live::joint_positions(&msg).is_err());
}

/// A minimal agent: handshake, one subscribe, then a `/robot_description` and
/// a `/joint_states` frame. With `keep_open` it stays connected and keeps
/// sending joint states, like a live agent would.
fn spawn_mock_agent(socket_path: String, keep_open: bool) {
    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (mut r, mut w) = stream.into_split();
            if agent_handshake(&mut r, &mut w).await.is_err() {
                continue;
            }
            let mut reader = FramedRead::new(r, BincodeCodec::<Request>::new());
            let mut writer = FramedWrite::new(w, BincodeCodec::<Response>::new());
            while let Some(Ok(req)) = reader.next().await {
                let Request::Subscribe { topics } = req else {
                    continue;
                };
                let subs: Vec<TopicSub> = topics
                    .iter()
                    .map(|t| TopicSub {
                        topic: t.clone(),
                        type_name: String::new(),
                    })
                    .collect();
                let _ = writer.send(Response::Subscribed { topics: subs }).await;
                let _ = writer
                    .send(Response::TopicData {
                        topic: live::URDF_TOPIC.into(),
                        type_name: "std_msgs/msg/String".into(),
                        stamp: Timestamp { sec: 0, nanosec: 0 },
                        data: DynValue::String(LIVE_URDF.into()),
                    })
                    .await;
                let frame = || Response::TopicData {
                    topic: live::JOINT_STATE_TOPIC.into(),
                    type_name: "sensor_msgs/msg/JointState".into(),
                    stamp: Timestamp { sec: 0, nanosec: 0 },
                    data: joint_state_msg(&["j1", "j2"], &[1.0, 0.5]),
                };
                if !keep_open {
                    let _ = writer.send(frame()).await;
                    break; // close the connection
                }
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    if writer.send(frame()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn drain(rx: &std::sync::mpsc::Receiver<live::Event>) -> Vec<live::Event> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn session_delivers_description_and_joint_states() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("agent.sock").to_string_lossy().into_owned();
    spawn_mock_agent(path.clone(), false);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let (tx, rx) = std::sync::mpsc::channel();
    let client = UdsProtocolClient::connect(&path).await.unwrap();
    let result = live::session(client, &tx).await;
    assert!(result.is_err(), "session ends when the agent closes");

    let events = drain(&rx);
    let urdf = events.iter().find_map(|e| match e {
        live::Event::RobotDescription(xml) => Some(xml.clone()),
        _ => None,
    });
    assert_eq!(urdf.as_deref(), Some(LIVE_URDF));
    let joints = events
        .iter()
        .find_map(|e| match e {
            live::Event::JointState(p) => Some(p.clone()),
            _ => None,
        })
        .expect("no JointState event");
    assert_eq!(joints["j1"], 1.0);
    assert_eq!(joints["j2"], 0.5);
}

/// The live-mode state after connecting, before any frame.
fn connected_state() -> State {
    let mut state = State {
        robot: None,
        positions: HashMap::new(),
        camera: initial_camera(&crate::demo_robot(), &HashMap::new()),
        renderer: None,
        gpu: None,
        live: true,
        urdf: None,
        latest_positions: None,
        last_joint: None,
        connected: false,
        problem: None,
        shown: String::new(),
    };
    apply_event(&mut state, &VecModel::default(), live::Event::Connected);
    state
}

fn slider_values(joints: &VecModel<JointSlider>) -> Vec<(String, f32)> {
    joints
        .iter()
        .map(|j| (j.name.to_string(), j.value))
        .collect()
}

#[test]
fn joints_missing_from_an_earlier_joint_state_start_at_their_initial_value() {
    // j3's range excludes zero, so its initial value is its lower limit.
    let urdf = LIVE_URDF.replace(
        "</robot>",
        r#"<link name="d"/><joint name="j3" type="prismatic"><parent link="c"/><child link="d"/>
           <limit lower="0.5" upper="1" effort="1" velocity="1"/></joint></robot>"#,
    );
    let mut state = connected_state();
    let joints = VecModel::default();
    let partial = live::Event::JointState(HashMap::from([("j1".into(), 1.0)]));
    apply_event(&mut state, &joints, partial);
    // First description, then one that adds a joint.
    for (xml, expected) in [
        (LIVE_URDF, vec![("j1", 1.0), ("j2", 0.0)]),
        (&urdf, vec![("j1", 1.0), ("j2", 0.0), ("j3", 0.5)]),
    ] {
        apply_event(
            &mut state,
            &joints,
            live::Event::RobotDescription(xml.into()),
        );
        let expected: Vec<_> = expected.iter().map(|(n, v)| (n.to_string(), *v)).collect();
        assert_eq!(slider_values(&joints), expected);
    }
}

#[test]
fn status_recovers_after_an_invalid_description() {
    let mut state = connected_state();
    let joints = VecModel::default();
    let describe = |xml: &str| live::Event::RobotDescription(xml.into());
    let other = LIVE_URDF.replace("name=\"r\"", "name=\"other\"");

    apply_event(&mut state, &joints, describe(LIVE_URDF));
    assert!(current_status(&state).starts_with("stale"));
    apply_event(
        &mut state,
        &joints,
        live::Event::JointState(HashMap::from([("j1".into(), 1.0)])),
    );
    assert_eq!(current_status(&state), "live");

    // The unchanged description clears the problem, and so does a new one.
    for valid in [LIVE_URDF, &other] {
        apply_event(&mut state, &joints, describe("<not-a-robot"));
        assert!(current_status(&state).starts_with("invalid /robot_description"));
        apply_event(&mut state, &joints, describe(valid));
        assert_eq!(current_status(&state), "live");
    }

    state.last_joint = std::time::Instant::now().checked_sub(live::STALE_AFTER);
    assert!(current_status(&state).starts_with("stale"));
}
