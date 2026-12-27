use std::sync::Arc;
use std::time::{Duration, Instant};

use ros_env::sensor_msgs;
use talos_common::config::{AgentConfig, ControlConfig, DEFAULT_HEARTBEAT_WINDOW_MS};
use talos_common::protocol::messages::Response;
use talos_common::protocol::types::{DynValue, PoseInfo};
use tokio::sync::Mutex as TokioMutex;
use tracing::{error, info, warn};

use super::RouterHandle;
use crate::JointPublisher;
use crate::lease::{ControlLease, LeaseError};
use crate::router::ClientId;

/// The joint-control lease shared by every client handler and the expiry monitor.
/// Lock order: lease, then router, then joint publisher.
pub type ControlHandle = Arc<TokioMutex<ControlLease>>;

/// Create the control lease and, if control is configured, start the monitor
/// that holds the joints when a lease lapses.
pub async fn start_control(
    config: &Arc<AgentConfig>,
    router: &RouterHandle,
    joint_publisher: &JointPublisher,
) -> ControlHandle {
    let window = Duration::from_millis(
        config
            .control
            .as_ref()
            .map_or(DEFAULT_HEARTBEAT_WINDOW_MS, |c| c.heartbeat_window_ms),
    );
    let control: ControlHandle = Arc::new(TokioMutex::new(ControlLease::new(window)));
    if let Some(c) = &config.control {
        {
            let mut router = router.lock().await;
            router.keep_latest(&c.state_topic);
            router.track_limits();
        }
        let (config, router, joint_publisher, control) = (
            Arc::clone(config),
            Arc::clone(router),
            Arc::clone(joint_publisher),
            Arc::clone(&control),
        );
        tokio::spawn(async move {
            // Bounds the hold's lateness to window + tick.
            let mut tick = tokio::time::interval((window / 10).max(Duration::from_millis(10)));
            loop {
                tick.tick().await;
                let mut lease = control.lock().await;
                if let Some(client) = lease.take_expired(Instant::now()) {
                    let outcome =
                        hold_joints(&config, &router, &joint_publisher, client, "lease expired")
                            .await;
                    lease.note_expired(client, outcome.unwrap_or_else(|e| e));
                }
            }
        });
    }
    control
}

pub(super) async fn start_session(
    config: &AgentConfig,
    router: &RouterHandle,
    control: &ControlHandle,
    client: ClientId,
) -> Response {
    let Some(c) = &config.control else {
        return Response::Error("control not configured".into());
    };
    let mut lease = control.lock().await;
    if lease.stop_latched() {
        return Response::Error(LeaseError::StopLatched.to_string());
    }
    // Refuse rather than grant a lease the agent couldn't end with a hold.
    if router.lock().await.latest(&c.state_topic).is_none() {
        return Response::Error(format!(
            "no joint state received on {} yet; cannot hold the joints, so control is refused",
            c.state_topic
        ));
    }
    match lease.start(client, Instant::now()) {
        Ok(()) => {
            info!(client, "control session started");
            session_response(&lease)
        }
        Err(e) => {
            warn!(client, "control session refused: {e}");
            Response::Error(e.to_string())
        }
    }
}

pub(super) async fn heartbeat(control: &ControlHandle, client: ClientId) -> Response {
    let mut lease = control.lock().await;
    match lease.heartbeat(client, Instant::now()) {
        Ok(()) => session_response(&lease),
        Err(e) => Response::Error(e.to_string()),
    }
}

fn session_response(lease: &ControlLease) -> Response {
    Response::ControlSession {
        window_ms: lease.window().as_millis() as u64,
    }
}

/// End `client`'s lease when its connection closes, holding the joints if it had one.
pub(super) async fn end_session(
    config: &AgentConfig,
    router: &RouterHandle,
    joint_publisher: &JointPublisher,
    control: &ControlHandle,
    client: ClientId,
) {
    let mut lease = control.lock().await;
    if lease.disconnect(client) {
        // The outcome is logged, and nobody is left to tell.
        let _ = hold_joints(
            config,
            router,
            joint_publisher,
            client,
            "client disconnected",
        )
        .await;
    }
}

/// Latch the software stop for any client and hold the joints, lease or not.
/// Repeating it holds again, so a hold that failed can be retried.
pub(super) async fn stop(
    config: &AgentConfig,
    router: &RouterHandle,
    joint_publisher: &JointPublisher,
    control: &ControlHandle,
    client: ClientId,
) -> Response {
    // Commands publish under this lock too: one already past its check goes out
    // before the hold, and any later one meets the latch.
    let mut lease = control.lock().await;
    let owner = lease.latch_stop();
    warn!(client, lease_owner = ?owner, "software stop latched");
    let hold = hold_joints(config, router, joint_publisher, client, "software stop").await;
    Response::StopLatched {
        hold_published: hold.is_ok(),
        detail: hold.unwrap_or_else(|e| e),
    }
}

pub(super) async fn clear_stop(control: &ControlHandle, client: ClientId) -> Response {
    control.lock().await.clear_stop();
    warn!(client, "software stop cleared");
    Response::StopState { latched: false }
}

pub(super) async fn stop_state(control: &ControlHandle) -> Response {
    Response::StopState {
        latched: control.lock().await.stop_latched(),
    }
}

/// Publish the latest joint state on the control topic so the controller stops
/// where the joints are. Returns the outcome, already logged; `Err` means no
/// hold went out. Joint state older than the heartbeat window is never held:
/// that could command motion back to an old pose.
///
/// Not checked against the joint limits: a joint can rest slightly outside
/// them, and refusing would leave the controller chasing the last command.
async fn hold_joints(
    config: &AgentConfig,
    router: &RouterHandle,
    joint_publisher: &JointPublisher,
    client: ClientId,
    reason: &str,
) -> Result<String, String> {
    let Some(c) = &config.control else {
        let msg = "hold NOT published: control not configured";
        warn!(client, reason, "{msg}");
        return Err(msg.into());
    };
    let outcome = match hold_message(c, router).await {
        Ok(msg) => {
            let joints = msg.name.len();
            match joint_publisher.lock().await.as_ref() {
                Some(publisher) => match publisher.publish(msg) {
                    Ok(()) => Ok(format!(
                        "hold published for {joints} joints from {}",
                        c.state_topic
                    )),
                    Err(e) => Err(format!("hold NOT published: {e}")),
                },
                None => Err("hold NOT published: joint publisher not ready".into()),
            }
        }
        Err(e) => Err(e),
    };
    match &outcome {
        Ok(msg) => warn!(client, reason, "{msg}"),
        Err(msg) => error!(client, reason, "{msg}"),
    }
    outcome
}

async fn hold_message(
    c: &ControlConfig,
    router: &RouterHandle,
) -> Result<sensor_msgs::msg::JointState, String> {
    let router = router.lock().await;
    let Some((state, at)) = router.latest(&c.state_topic) else {
        return Err(format!(
            "hold NOT published: no joint state received on {}",
            c.state_topic
        ));
    };
    let age = at.elapsed();
    // Positions older than a window may no longer be where the joints are.
    if age > Duration::from_millis(c.heartbeat_window_ms) {
        return Err(format!(
            "hold NOT published: joint state stale ({} last arrived {} ms ago)",
            c.state_topic,
            age.as_millis()
        ));
    }
    let (name, position) = joint_positions(state).ok_or_else(|| {
        format!(
            "hold NOT published: {} carried no joint positions",
            c.state_topic
        )
    })?;
    Ok(sensor_msgs::msg::JointState {
        name,
        position,
        ..Default::default()
    })
}

/// Names and positions from a converted `JointState`, if it has both for every joint.
fn joint_positions(state: &DynValue) -> Option<(Vec<String>, Vec<f64>)> {
    let DynValue::Struct { fields, .. } = state else {
        return None;
    };
    let field = |name: &str| match fields.iter().find(|(k, _)| k == name) {
        Some((_, DynValue::Array(items))) => Some(items),
        _ => None,
    };
    let names: Vec<String> = field("name")?
        .iter()
        .map(|v| match v {
            DynValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let positions: Vec<f64> = field("position")?
        .iter()
        .map(|v| match v {
            DynValue::F64(f) if f.is_finite() => Some(*f),
            _ => None,
        })
        .collect::<Option<_>>()?;
    (!names.is_empty() && names.len() == positions.len()).then_some((names, positions))
}

pub(super) async fn set_joint_position(
    config: &AgentConfig,
    router: &RouterHandle,
    joint_publisher: &JointPublisher,
    control: &ControlHandle,
    client: ClientId,
    joint: &str,
    position: f64,
) -> Response {
    if config.control.is_none() {
        return Response::Error("control not configured".into());
    }
    let command = vec![(joint.to_string(), position)];
    match publish_command(router, joint_publisher, control, client, command).await {
        Ok(()) => {
            info!(joint = %joint, position = %position, "published joint command");
            Response::Ok("joint command published".into())
        }
        Err(e) => {
            warn!(client, joint = %joint, "joint command refused: {e}");
            Response::Error(e)
        }
    }
}

pub(super) async fn execute_pose(
    config: &AgentConfig,
    router: &RouterHandle,
    joint_publisher: &JointPublisher,
    control: &ControlHandle,
    client: ClientId,
    name: &str,
) -> Response {
    if config.control.is_none() {
        return Response::Error("control not configured".into());
    }
    let Some(positions) = config.poses.get(name) else {
        return Response::Error(format!("unknown pose: {name}"));
    };
    let command = positions.iter().map(|(k, v)| (k.clone(), *v)).collect();
    match publish_command(router, joint_publisher, control, client, command).await {
        Ok(()) => {
            info!(pose = %name, joints = positions.len(), "published pose");
            Response::Ok(format!("pose '{name}' published"))
        }
        Err(e) => {
            warn!(client, pose = %name, "pose refused: {e}");
            Response::Error(e)
        }
    }
}

/// Publish a client's command, or nothing. Every client command goes through
/// here, so none skips the lease or the joint limits.
async fn publish_command(
    router: &RouterHandle,
    joint_publisher: &JointPublisher,
    control: &ControlHandle,
    client: ClientId,
    command: Vec<(String, f64)>,
) -> Result<(), String> {
    // Held across the publish so a hold for a lapsing lease can't be overtaken.
    let mut lease = control.lock().await;
    lease
        .check(client, Instant::now())
        .map_err(|e| e.to_string())?;
    router
        .lock()
        .await
        .check_command(command.iter().map(|(joint, p)| (joint.as_str(), *p)))?;

    let guard = joint_publisher.lock().await;
    let publisher = guard.as_ref().ok_or("joint publisher not ready")?;
    let (name, position) = command.into_iter().unzip();
    publisher
        .publish(sensor_msgs::msg::JointState {
            name,
            position,
            ..Default::default()
        })
        .map_err(|e| {
            error!("failed to publish joint command: {e}");
            format!("publish failed: {e}")
        })
}

pub(super) fn configured_poses(config: &AgentConfig) -> Vec<PoseInfo> {
    let mut poses: Vec<PoseInfo> = config
        .poses
        .iter()
        .map(|(name, positions)| {
            let mut positions: Vec<(String, f64)> =
                positions.iter().map(|(k, v)| (k.clone(), *v)).collect();
            positions.sort_by(|a, b| a.0.cmp(&b.0));
            PoseInfo {
                name: name.clone(),
                positions,
            }
        })
        .collect();
    poses.sort_by(|a, b| a.name.cmp(&b.name));
    poses
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use talos_common::config::AgentConfig;

    use super::*;

    #[test]
    fn joint_positions_need_a_finite_position_per_name() {
        let state = |names: &[&str], positions: Vec<DynValue>| DynValue::Struct {
            type_name: "JointState".into(),
            fields: vec![
                (
                    "name".into(),
                    DynValue::Array(
                        names
                            .iter()
                            .map(|n| DynValue::String((*n).into()))
                            .collect(),
                    ),
                ),
                ("position".into(), DynValue::Array(positions)),
            ],
        };
        assert_eq!(
            joint_positions(&state(
                &["a", "b"],
                vec![DynValue::F64(0.5), DynValue::F64(-1.0)]
            )),
            Some((vec!["a".into(), "b".into()], vec![0.5, -1.0]))
        );
        // Velocity- or effort-only states carry no positions to hold.
        assert_eq!(joint_positions(&state(&["a"], vec![])), None);
        assert_eq!(
            joint_positions(&state(&["a"], vec![DynValue::F64(f64::NAN)])),
            None
        );
        assert_eq!(joint_positions(&state(&[], vec![])), None);
        assert_eq!(joint_positions(&DynValue::Bool(true)), None);
    }

    #[test]
    fn configured_poses_are_sorted_by_pose_and_joint_name() {
        let config = AgentConfig {
            poses: HashMap::from([
                (
                    "stand".into(),
                    HashMap::from([("knee".into(), 0.5), ("ankle".into(), -0.25)]),
                ),
                (
                    "home".into(),
                    HashMap::from([("shoulder".into(), 1.0), ("elbow".into(), 0.0)]),
                ),
            ]),
            ..Default::default()
        };

        let poses = configured_poses(&config);

        assert_eq!(
            poses
                .iter()
                .map(|pose| pose.name.as_str())
                .collect::<Vec<_>>(),
            vec!["home", "stand"]
        );
        assert_eq!(
            poses[0]
                .positions
                .iter()
                .map(|(joint, position)| (joint.as_str(), *position))
                .collect::<Vec<_>>(),
            vec![("elbow", 0.0), ("shoulder", 1.0)]
        );
        assert_eq!(
            poses[1]
                .positions
                .iter()
                .map(|(joint, position)| (joint.as_str(), *position))
                .collect::<Vec<_>>(),
            vec![("ankle", -0.25), ("knee", 0.5)]
        );
    }
}
