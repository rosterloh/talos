//! The viewer window against a mock agent: connect, receive a description and
//! joint states, and stay up. Needs a display and a wgpu adapter, so it is
//! ignored by default: `cargo test -p talos-viewer -- --ignored`.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use talos_common::protocol::codec::BincodeCodec;
use talos_common::protocol::hello::agent_handshake;
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::{DynValue, Timestamp, TopicSub};
use tokio_util::codec::{FramedRead, FramedWrite};

const URDF: &str = r#"<robot name="r">
  <link name="a"/><link name="b"/>
  <joint name="j1" type="revolute"><parent link="a"/><child link="b"/>
    <origin xyz="1 0 0"/><axis xyz="0 0 1"/>
    <limit lower="-3.2" upper="3.2" effort="1" velocity="1"/></joint>
</robot>"#;

fn joint_state() -> DynValue {
    DynValue::Struct {
        type_name: "JointState".into(),
        fields: vec![
            (
                "name".into(),
                DynValue::Array(vec![DynValue::String("j1".into())]),
            ),
            ("position".into(), DynValue::Array(vec![DynValue::F64(1.0)])),
        ],
    }
}

/// Handshake, subscribe, then a description and joint states every 200 ms.
fn spawn_mock_agent(socket_path: String) {
    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut r, mut w) = stream.into_split();
        agent_handshake(&mut r, &mut w).await.unwrap();
        let mut reader = FramedRead::new(r, BincodeCodec::<Request>::new());
        let mut writer = FramedWrite::new(w, BincodeCodec::<Response>::new());
        while let Some(Ok(Request::Subscribe { topics })) = reader.next().await {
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
                    topic: "/robot_description".into(),
                    type_name: "std_msgs/msg/String".into(),
                    stamp: Timestamp { sec: 0, nanosec: 0 },
                    data: DynValue::String(URDF.into()),
                })
                .await;
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let frame = Response::TopicData {
                    topic: "/joint_states".into(),
                    type_name: "sensor_msgs/msg/JointState".into(),
                    stamp: Timestamp { sec: 0, nanosec: 0 },
                    data: joint_state(),
                };
                if writer.send(frame).await.is_err() {
                    break;
                }
            }
        }
    });
}

#[tokio::test]
#[ignore = "needs a display and a wgpu adapter: cargo test -p talos-viewer -- --ignored"]
async fn viewer_window_stays_up_against_a_mock_agent() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("agent.sock").to_string_lossy().into_owned();
    spawn_mock_agent(path.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_talos-viewer"))
        .arg("--socket")
        .arg(&path)
        .spawn()
        .expect("spawn the viewer");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "the viewer exited instead of showing the live robot"
    );
    child.kill().unwrap();
    let _ = child.wait();
}
