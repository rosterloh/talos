//! Live agent session: decodes `/robot_description` and `/joint_states` frames
//! and forwards them to the UI thread as [`Event`]s.
//!
//! Decoding is pure and GPU-free, so tests check link poses without a window.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::time::Duration;

use talos_common::error::Error;
use talos_common::protocol::types::DynValue;
use talos_common::session::ProtocolClient;
use talos_common::session::uds::UdsProtocolClient;

pub const URDF_TOPIC: &str = "/robot_description";
pub const JOINT_STATE_TOPIC: &str = "/joint_states";

/// How long without a `/joint_states` frame before the pose counts as stale.
/// Joint states usually arrive many times per second, so anything slower is
/// not live.
pub const STALE_AFTER: Duration = Duration::from_secs(2);

/// Delay between reconnect attempts, as in the TUI.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// How the viewer reaches the agent; the same choices as the CLI.
pub enum Connection {
    Uds {
        socket_path: String,
    },
    #[cfg(feature = "quic")]
    Quic {
        addr: String,
        settings: talos_common::config::QuicClientSettings,
    },
}

/// What the session task tells the UI thread.
#[derive(Debug)]
pub enum Event {
    /// The connection is up; the agent may not have confirmed our topics yet.
    Connected,
    /// A fresh `/robot_description` (URDF XML).
    RobotDescription(String),
    /// Joint positions from `/joint_states`, keyed by joint name.
    JointState(HashMap<String, f64>),
    /// The connection failed or dropped; the session retries in the background.
    Disconnected(String),
}

/// Any numeric width, as the position arrays of a JointState may carry.
fn as_f64(value: &DynValue) -> Option<f64> {
    match value {
        DynValue::I8(v) => Some(*v as f64),
        DynValue::I16(v) => Some(*v as f64),
        DynValue::I32(v) => Some(*v as f64),
        DynValue::I64(v) => Some(*v as f64),
        DynValue::U8(v) => Some(*v as f64),
        DynValue::U16(v) => Some(*v as f64),
        DynValue::U32(v) => Some(*v as f64),
        DynValue::U64(v) => Some(*v as f64),
        DynValue::F32(v) => Some(*v as f64),
        DynValue::F64(v) => Some(*v),
        _ => None,
    }
}

/// Positions from a `sensor_msgs/msg/JointState` frame, keyed by joint name.
///
/// Names and positions match by index, in the message's own order, which need
/// not be the URDF's. Unknown joint names are kept; they simply match no joint.
/// A malformed frame is an error, never a partial pose.
pub fn joint_positions(msg: &DynValue) -> Result<HashMap<String, f64>, String> {
    let names = msg
        .get("name")
        .and_then(DynValue::as_array)
        .ok_or("`name` array missing")?;
    let positions = msg
        .get("position")
        .and_then(DynValue::as_array)
        .ok_or("`position` array missing")?;
    if names.len() != positions.len() {
        return Err(format!(
            "{} names but {} positions",
            names.len(),
            positions.len()
        ));
    }
    names
        .iter()
        .zip(positions)
        .map(|(name, pos)| {
            let name = name
                .as_str()
                .ok_or_else(|| "a joint name is not a string".to_string())?;
            let pos = as_f64(pos).ok_or_else(|| format!("position of {name} is not a number"))?;
            Ok((name.to_owned(), pos))
        })
        .collect()
}

fn send(tx: &Sender<Event>, event: Event) -> Result<(), Error> {
    tx.send(event)
        .map_err(|_| Error::Config("the viewer closed".into()))
}

/// Connect, subscribe and forward frames until the connection drops.
pub(crate) async fn session<C: ProtocolClient>(
    mut client: C,
    tx: &Sender<Event>,
) -> Result<(), Error> {
    let topics = [URDF_TOPIC.to_string(), JOINT_STATE_TOPIC.to_string()];
    let subs = client.subscribe(&topics).await?;
    if !subs.iter().any(|s| s.topic == URDF_TOPIC) {
        return Err(Error::Config(format!(
            "the agent does not subscribe {URDF_TOPIC}; add it to [[subscriptions]] \
             with type std_msgs/msg/String and qos = \"transient_local\""
        )));
    }
    if !subs.iter().any(|s| s.topic == JOINT_STATE_TOPIC) {
        eprintln!(
            "warning: the agent does not subscribe {JOINT_STATE_TOPIC}; the pose stays stale"
        );
    }
    loop {
        let (topic, frame) = client.recv_data().await?;
        let event = match topic.as_str() {
            URDF_TOPIC => frame
                .data
                .as_str()
                .map(|s| s.to_owned())
                .map(Event::RobotDescription),
            JOINT_STATE_TOPIC => match joint_positions(&frame.data) {
                Ok(positions) => Some(Event::JointState(positions)),
                Err(e) => {
                    eprintln!("ignoring malformed {JOINT_STATE_TOPIC}: {e}");
                    None
                }
            },
            _ => None,
        };
        if let Some(event) = event {
            send(tx, event)?;
        }
    }
}

/// Announce the connection, then run [`session`] on it.
async fn drive<C: ProtocolClient>(client: C, tx: &Sender<Event>) -> Result<(), Error> {
    send(tx, Event::Connected)?;
    session(client, tx).await
}

/// One connection attempt: connect, announce, and run [`session`].
async fn attempt(connection: &Connection, tx: &Sender<Event>) -> Result<(), Error> {
    match connection {
        Connection::Uds { socket_path } => {
            let client = UdsProtocolClient::connect(socket_path).await?;
            drive(client, tx).await
        }
        #[cfg(feature = "quic")]
        Connection::Quic { addr, settings } => {
            let client = talos_common::session::QuicProtocolClient::connect(addr, settings).await?;
            drive(client, tx).await
        }
    }
}

/// Connect and run [`session`], reconnecting every [`RECONNECT_DELAY`] until
/// the UI thread goes away (its event channel closes).
pub async fn run(connection: Connection, tx: Sender<Event>) {
    loop {
        let result = attempt(&connection, &tx).await;
        let event = match result {
            Ok(()) => Event::Disconnected("the agent closed the connection".into()),
            Err(e) => Event::Disconnected(e.to_string()),
        };
        if send(&tx, event).is_err() {
            return;
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}
