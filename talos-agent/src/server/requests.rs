use talos_common::config::AgentConfig;
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::{Role, TopicSub};
use tracing::warn;

use super::RouterHandle;
use super::control::{
    ControlHandle, clear_stop, configured_poses, execute_pose, heartbeat, set_joint_position,
    start_session, stop, stop_state,
};
use super::graph::{list_nodes, list_topics, topic_endpoints};
use super::logger_levels::{get_logger_level, set_logger_level};
use super::parameters::{get_parameters, list_parameters, set_parameter};
use super::services::call_service;
use crate::router::ClientId;
use crate::{GraphHandle, JointPublisher};

/// The connection a request came from.
#[derive(Clone, Copy)]
pub(super) struct Client {
    pub id: ClientId,
    pub role: Role,
}

/// The reply to a request that `client`'s role doesn't cover, or `None` if it
/// may run. Every transport must ask this before it looks at a request.
pub(super) fn refusal(request: &Request, client: Client) -> Option<Response> {
    let required = request.required_role();
    if client.role >= required {
        return None;
    }
    warn!(client = client.id, role = ?client.role, "request refused: it needs the {required:?} role");
    Some(Response::Error(
        "refused: this client may only observe".into(),
    ))
}

pub(super) async fn handle_request(
    request: &Request,
    config: &AgentConfig,
    joint_publisher: &JointPublisher,
    graph_handle: &GraphHandle,
    router: &RouterHandle,
    control: &ControlHandle,
    client: Client,
) -> Option<Response> {
    if let Some(refused) = refusal(request, client) {
        return Some(refused);
    }
    match request {
        Request::Subscribe { topics } => {
            let topic_subs: Vec<TopicSub> = topics
                .iter()
                .filter_map(|t| {
                    config
                        .subscriptions
                        .iter()
                        .find(|s| &s.topic == t)
                        .map(|s| TopicSub {
                            topic: s.topic.clone(),
                            type_name: s.msg_type.clone(),
                        })
                })
                .collect();
            router
                .lock()
                .await
                .subscribe(client.id, topics.iter().cloned());
            Some(Response::Subscribed { topics: topic_subs })
        }
        Request::Unsubscribe { topics } => {
            router.lock().await.unsubscribe(client.id, topics);
            Some(Response::Unsubscribed {
                topics: topics.clone(),
            })
        }
        other => Some(
            handle_control_request(
                other,
                config,
                joint_publisher,
                graph_handle,
                router,
                control,
                client,
            )
            .await,
        ),
    }
}

pub(super) async fn handle_control_request(
    request: &Request,
    config: &AgentConfig,
    joint_publisher: &JointPublisher,
    graph_handle: &GraphHandle,
    router: &RouterHandle,
    control: &ControlHandle,
    client: Client,
) -> Response {
    match request {
        Request::GetTopicStats => Response::TopicStats(router.lock().await.topic_stats(client.id)),
        Request::GetTopicEndpoints { topic } => topic_endpoints(topic, graph_handle).await,
        Request::ListTopics => list_topics(config, graph_handle).await,
        Request::ListNodes => list_nodes(graph_handle).await,
        Request::ListPoses => Response::PoseList(configured_poses(config)),
        Request::StartControlSession => start_session(config, router, control, client.id).await,
        Request::ControlHeartbeat => heartbeat(control, client.id).await,
        Request::SetJointPosition { joint, position } => {
            set_joint_position(
                config,
                router,
                joint_publisher,
                control,
                client.id,
                joint,
                *position,
            )
            .await
        }
        Request::ExecutePose { name } => {
            execute_pose(config, router, joint_publisher, control, client.id, name).await
        }
        Request::Stop => stop(config, router, joint_publisher, control, client.id).await,
        Request::ClearStop => clear_stop(control, client.id).await,
        Request::GetStopState => stop_state(control).await,
        Request::GetRole => Response::Role(client.role),
        Request::ListParameters { node } => list_parameters(node, graph_handle).await,
        Request::GetParameters { node, names } => get_parameters(node, names, graph_handle).await,
        Request::SetParameter { node, name, value } => {
            set_parameter(node, name, value, graph_handle).await
        }
        Request::GetLoggerLevel { node, logger } => {
            get_logger_level(node, logger, graph_handle).await
        }
        Request::SetLoggerLevel {
            node,
            logger,
            level,
        } => set_logger_level(node, logger, *level, graph_handle).await,
        Request::CallService { service, request } => {
            call_service(service, request, config, graph_handle, control).await
        }
        _ => Response::Error("unexpected request".into()),
    }
}
