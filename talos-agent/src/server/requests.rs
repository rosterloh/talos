use talos_common::config::AgentConfig;
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::TopicSub;

use super::RouterHandle;
use super::control::{
    ControlHandle, clear_stop, configured_poses, execute_pose, heartbeat, set_joint_position,
    start_session, stop, stop_state,
};
use super::graph::{list_nodes, list_topics, topic_endpoints};
use super::logger_levels::{get_logger_level, set_logger_level};
use super::parameters::{get_parameters, list_parameters, set_parameter};
use crate::router::ClientId;
use crate::{GraphHandle, JointPublisher};

pub(super) async fn handle_request(
    request: &Request,
    config: &AgentConfig,
    joint_publisher: &JointPublisher,
    graph_handle: &GraphHandle,
    router: &RouterHandle,
    control: &ControlHandle,
    client_id: ClientId,
) -> Option<Response> {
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
                .subscribe(client_id, topics.iter().cloned());
            Some(Response::Subscribed { topics: topic_subs })
        }
        Request::Unsubscribe { topics } => {
            router.lock().await.unsubscribe(client_id, topics);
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
                client_id,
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
    client_id: ClientId,
) -> Response {
    match request {
        Request::GetTopicStats => Response::TopicStats(router.lock().await.topic_stats(client_id)),
        Request::GetTopicEndpoints { topic } => topic_endpoints(topic, graph_handle).await,
        Request::ListTopics => list_topics(config, graph_handle).await,
        Request::ListNodes => list_nodes(graph_handle).await,
        Request::ListPoses => Response::PoseList(configured_poses(config)),
        Request::StartControlSession => start_session(config, router, control, client_id).await,
        Request::ControlHeartbeat => heartbeat(control, client_id).await,
        Request::SetJointPosition { joint, position } => {
            set_joint_position(
                config,
                router,
                joint_publisher,
                control,
                client_id,
                joint,
                *position,
            )
            .await
        }
        Request::ExecutePose { name } => {
            execute_pose(config, router, joint_publisher, control, client_id, name).await
        }
        Request::Stop => stop(config, router, joint_publisher, control, client_id).await,
        Request::ClearStop => clear_stop(control, client_id).await,
        Request::GetStopState => stop_state(control).await,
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
        _ => Response::Error("unexpected request".into()),
    }
}
