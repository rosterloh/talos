use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use talos_common::error::Error;
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::Role;
use talos_common::session::ProtocolClient;
use talos_common::session::uds::UdsProtocolClient;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::state::{AppState, TransportType};

/// Which transport to use for this session.
#[derive(Clone)]
pub enum ClientConfig {
    Uds {
        socket_path: String,
    },
    #[cfg(feature = "quic")]
    Quic {
        addr: String,
        settings: talos_common::config::QuicClientSettings,
    },
}

/// Connect (and reconnect on error) using the given transport configuration.
pub async fn run(
    config: ClientConfig,
    state: Arc<Mutex<AppState>>,
    mut cmd_rx: mpsc::UnboundedReceiver<Request>,
) {
    loop {
        let result = match &config {
            ClientConfig::Uds { socket_path } => {
                match UdsProtocolClient::connect(socket_path).await {
                    Ok(client) => {
                        info!(path = %socket_path, "connected to agent via UDS");
                        run_session(client, TransportType::Uds, &state, &mut cmd_rx).await
                    }
                    Err(e) => Err(format!(
                        "UDS connect failed: {}",
                        note_handshake_error(e, &state)
                    )),
                }
            }
            #[cfg(feature = "quic")]
            ClientConfig::Quic { addr, settings } => {
                match talos_common::session::QuicProtocolClient::connect(addr, settings).await {
                    Ok(client) => {
                        info!(addr = %addr, "connected to agent via QUIC");
                        run_session(client, TransportType::Quic, &state, &mut cmd_rx).await
                    }
                    Err(e) => Err(format!(
                        "QUIC connect failed: {}",
                        note_handshake_error(e, &state)
                    )),
                }
            }
        };

        {
            let mut s = state.lock().unwrap();
            s.connected = false;
            s.transport_type = None;
            if s.joint_pending {
                s.joint_pending = false;
                s.joint_status = Some("error: connection lost; command outcome unknown".into());
            } else if s.control_active {
                s.joint_status = Some(
                    "connection lost while in control; the agent holds the joints on disconnect"
                        .into(),
                );
            }
            s.control_active = false;
            if s.param_awaiting_reply {
                s.param_awaiting_reply = false;
                s.param_status = Some("error: connection lost; request outcome unknown".into());
            }
        }

        match result {
            Ok(()) => info!("connection closed"),
            Err(e) => warn!("connection error: {e}"),
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        info!("reconnecting...");
    }
}

/// Show a version mismatch or failed handshake in the header until a connect
/// succeeds; reconnecting continues, so upgrading the agent recovers.
fn note_handshake_error(e: Error, state: &Mutex<AppState>) -> Error {
    if matches!(e, Error::ProtocolMismatch { .. } | Error::Handshake(_)) {
        state.lock().unwrap().connect_error = Some(e.to_string());
    }
    e
}

/// Learn this client's role before the UI shows the connection, then run it.
async fn run_session<C: ProtocolClient>(
    mut client: C,
    transport: TransportType,
    state: &Arc<Mutex<AppState>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Request>,
) -> Result<(), String> {
    let role = match client.request(Request::GetRole).await {
        Ok(Response::Role(role)) => role,
        Ok(other) => return Err(format!("unexpected reply to GetRole: {other:?}")),
        Err(e) => return Err(e.to_string()),
    };
    {
        let mut s = state.lock().unwrap();
        s.connected = true;
        s.connect_error = None;
        s.transport_type = Some(transport);
        s.observe_only = role == Role::Observe;
    }
    connect_and_run(client, state, cmd_rx).await
}

/// Run the protocol session for one connection lifetime.
///
/// 1. Sends `ListTopics` and `ListNodes` to populate the UI.
/// 2. Subscribes to the state-owned desired topic set.
/// 3. Enters a select loop that concurrently handles incoming data frames
///    and outgoing commands from the UI, and re-fetches the topic and node
///    lists every [`LIST_REFRESH_INTERVAL`] (or at once on a UI `ListTopics`).
///
/// On reconnect, this function is called again with a fresh client.
/// How often to fetch agent-side topic stats (matches the agent's window).
const STATS_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often to re-fetch the topic and node lists.
const LIST_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

async fn connect_and_run<C: ProtocolClient>(
    mut client: C,
    state: &Arc<Mutex<AppState>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Request>,
) -> Result<(), String> {
    // ── discover topics ───────────────────────────────────────────────────────
    let list_resp = client
        .request(Request::ListTopics)
        .await
        .map_err(|e| e.to_string())?;

    // Collect type info so we can reconstruct it in TopicData frames later
    let mut type_map: HashMap<String, String> = HashMap::new();
    if let Response::TopicList(ref topics) = list_resp {
        for t in topics {
            type_map.insert(t.name.clone(), t.type_name.clone());
        }
    }

    let desired_topics = {
        let mut s = state.lock().unwrap();
        s.handle_response(list_resp);
        s.desired_topics_for_connection()
    };

    // ── list nodes ────────────────────────────────────────────────────────────
    if let Ok(resp) = client.request(Request::ListNodes).await {
        let mut s = state.lock().unwrap();
        s.handle_response(resp);
    }

    // ── list configured poses ────────────────────────────────────────────────
    if let Ok(resp) = client.request(Request::ListPoses).await {
        let mut s = state.lock().unwrap();
        s.handle_response(resp);
    }

    let mut stats_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + STATS_POLL_INTERVAL,
        STATS_POLL_INTERVAL,
    );
    let mut list_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + LIST_REFRESH_INTERVAL,
        LIST_REFRESH_INTERVAL,
    );

    // ── subscribe to the desired topics for this session ─────────────────────
    if !desired_topics.is_empty() {
        {
            let mut s = state.lock().unwrap();
            s.mark_topics_pending_subscribe(&desired_topics);
        }

        match client.subscribe(&desired_topics).await {
            Ok(subs) => {
                // Update type_map with confirmed subscriptions (may include type info)
                for s in &subs {
                    type_map.insert(s.topic.clone(), s.type_name.clone());
                }
                {
                    let mut s = state.lock().unwrap();
                    s.handle_response(Response::Subscribed {
                        topics: subs.clone(),
                    });
                }
                info!("subscribed to {} topics", subs.len());
            }
            Err(e) => {
                let error = e.to_string();
                {
                    let mut s = state.lock().unwrap();
                    // Keep desired subscription intent intact so reconnect can retry it.
                    s.mark_subscription_error(&desired_topics, &error);
                }
                warn!("initial subscribe failed: {error}");
            }
        }
    }

    // Ticks while this connection holds the control lease.
    let mut heartbeat: Option<tokio::time::Interval> = None;

    // ── main loop ─────────────────────────────────────────────────────────────
    loop {
        tokio::select! {
            _ = tick(&mut heartbeat), if heartbeat.is_some() => {
                match client
                    .request(Request::ControlHeartbeat)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    Response::ControlSession { .. } => {}
                    response => {
                        heartbeat = None;
                        let mut s = state.lock().unwrap();
                        s.control_active = false;
                        s.joint_status = Some(match response {
                            Response::Error(e) => format!("control lost: {e}"),
                            other => format!("control lost: unexpected reply {other:?}"),
                        });
                    }
                }
            }
            _ = stats_tick.tick() => {
                let response = client
                    .request(Request::GetTopicStats)
                    .await
                    .map_err(|e| e.to_string())?;
                let endpoint_topic = {
                    let mut s = state.lock().unwrap();
                    s.handle_response(response);
                    s.endpoint_query_topic()
                };
                if let Some(topic) = endpoint_topic {
                    let response = client
                        .request(Request::GetTopicEndpoints { topic })
                        .await
                        .map_err(|e| e.to_string())?;
                    state.lock().unwrap().handle_endpoints_response(response);
                }
            }
            _ = list_tick.tick() => {
                let response = client
                    .request(Request::ListTopics)
                    .await
                    .map_err(|e| e.to_string())?;
                if let Response::TopicList(ref topics) = response {
                    for t in topics {
                        type_map.insert(t.name.clone(), t.type_name.clone());
                    }
                }
                let new_topics = {
                    let mut s = state.lock().unwrap();
                    s.handle_response(response);
                    s.desired_topics_to_subscribe()
                };
                if !new_topics.is_empty() {
                    subscribe_topics(&mut client, state, new_topics).await;
                }
                match client
                    .request(Request::ListNodes)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    // Not routed to `handle_response`, which would take it as
                    // the reply to a pending parameter request.
                    Response::Error(e) => warn!("failed to list nodes: {e}"),
                    response => state.lock().unwrap().handle_response(response),
                }
            }
            data_result = client.recv_data() => {
                match data_result {
                    Ok((topic, frame)) => {
                        let type_name = type_map
                            .get(&topic)
                            .cloned()
                            .unwrap_or_default();
                        let response = Response::TopicData {
                            topic,
                            type_name,
                            stamp: frame.stamp,
                            data: frame.data,
                        };
                        let mut s = state.lock().unwrap();
                        s.handle_response(response);
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(request) => {
                        match request {
                            Request::Subscribe { topics } => {
                                subscribe_topics(&mut client, state, topics).await;
                            }
                            // The UI's refresh key: re-fetch the lists now.
                            Request::ListTopics => list_tick.reset_immediately(),
                            Request::Unsubscribe { topics } => {
                                {
                                    let mut s = state.lock().unwrap();
                                    s.mark_topics_pending_unsubscribe(&topics);
                                }
                                match client.unsubscribe(&topics).await {
                                    Ok(unsubscribed) => {
                                        let mut s = state.lock().unwrap();
                                        s.handle_response(Response::Unsubscribed {
                                            topics: unsubscribed,
                                        });
                                    }
                                    Err(e) => {
                                        let error = e.to_string();
                                        {
                                            let mut s = state.lock().unwrap();
                                            // AppState already recorded the user's desired intent.
                                            // Preserve it so the next reconnect retries this topic.
                                            s.mark_subscription_error(&topics, &error);
                                        }
                                        warn!(topics = ?topics, "unsubscribe command failed: {error}");
                                    }
                                }
                            }
                            other => {
                                let joint_command = matches!(
                                    other,
                                    Request::SetJointPosition { .. } | Request::ExecutePose { .. }
                                );
                                let logger_command = matches!(
                                    other,
                                    Request::GetLoggerLevel { .. } | Request::SetLoggerLevel { .. }
                                );
                                if joint_command {
                                    let mut s = state.lock().unwrap();
                                    if s.joint_cancelled {
                                        s.handle_joint_command_response(Response::Error(
                                            "not sent: cancelled by the software stop".into(),
                                        ));
                                        continue;
                                    }
                                }
                                if joint_command && heartbeat.is_none() {
                                    match client
                                        .request(Request::StartControlSession)
                                        .await
                                        .map_err(|e| e.to_string())?
                                    {
                                        Response::ControlSession { window_ms } => {
                                            heartbeat = Some(heartbeat_interval(window_ms));
                                            state.lock().unwrap().control_active = true;
                                        }
                                        response => {
                                            let e = match response {
                                                Response::Error(e) => e,
                                                other => format!("unexpected reply {other:?}"),
                                            };
                                            state.lock().unwrap().handle_joint_command_response(
                                                Response::Error(format!("control refused: {e}")),
                                            );
                                            continue;
                                        }
                                    }
                                }
                                match client.request(other).await {
                                Ok(response) => {
                                let mut s = state.lock().unwrap();
                                if joint_command {
                                    s.handle_joint_command_response(response);
                                } else if logger_command {
                                    s.handle_logger_response(response);
                                } else {
                                    s.handle_response(response);
                                }
                            }
                                Err(e) => return Err(e.to_string()),
                            }
                            }
                        }
                    }
                    None => return Ok(()),
                }
            }
        }
    }
}

/// Heartbeats per lease window, so one late heartbeat doesn't end the lease.
const HEARTBEATS_PER_WINDOW: u32 = 4;

fn heartbeat_interval(window_ms: u64) -> tokio::time::Interval {
    let period = Duration::from_millis(window_ms) / HEARTBEATS_PER_WINDOW;
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

async fn tick(interval: &mut Option<tokio::time::Interval>) {
    match interval {
        Some(i) => {
            i.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Subscribe to `topics` mid-session. A failure marks the topics as errored
/// but keeps the session alive.
async fn subscribe_topics<C: ProtocolClient>(
    client: &mut C,
    state: &Arc<Mutex<AppState>>,
    topics: Vec<String>,
) {
    {
        let mut s = state.lock().unwrap();
        s.mark_topics_pending_subscribe(&topics);
    }
    match client.subscribe(&topics).await {
        Ok(subs) => {
            let mut s = state.lock().unwrap();
            s.handle_response(Response::Subscribed { topics: subs });
        }
        Err(e) => {
            let error = e.to_string();
            {
                let mut s = state.lock().unwrap();
                // AppState already recorded the user's desired intent.
                // Preserve it so the next reconnect retries this topic.
                s.mark_subscription_error(&topics, &error);
            }
            warn!(topics = ?topics, "subscribe command failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use talos_common::error::Error;
    use talos_common::protocol::types::{TopicInfo, TopicSub};

    use super::*;

    #[derive(Clone)]
    struct FakeClient {
        topics: Vec<TopicInfo>,
        subscribe_calls: Arc<Mutex<Vec<Vec<String>>>>,
        unsubscribe_calls: Arc<Mutex<Vec<Vec<String>>>>,
        request_calls: Arc<Mutex<Vec<Request>>>,
        request_responses: Arc<Mutex<VecDeque<Response>>>,
        fail_subscribe_call: Option<usize>,
        fail_unsubscribe_call: Option<usize>,
    }

    impl FakeClient {
        fn new(topics: Vec<TopicInfo>) -> Self {
            let mut request_responses = VecDeque::new();
            request_responses.push_back(Response::NodeList(vec![]));
            request_responses.push_back(Response::PoseList(vec![]));

            Self {
                topics,
                subscribe_calls: Arc::new(Mutex::new(Vec::new())),
                unsubscribe_calls: Arc::new(Mutex::new(Vec::new())),
                request_calls: Arc::new(Mutex::new(Vec::new())),
                request_responses: Arc::new(Mutex::new(request_responses)),
                fail_subscribe_call: None,
                fail_unsubscribe_call: None,
            }
        }

        fn with_failed_subscribe_call(mut self, call: usize) -> Self {
            self.fail_subscribe_call = Some(call);
            self
        }

        fn with_failed_unsubscribe_call(mut self, call: usize) -> Self {
            self.fail_unsubscribe_call = Some(call);
            self
        }

        fn with_request_responses(self, responses: impl IntoIterator<Item = Response>) -> Self {
            self.request_responses.lock().unwrap().extend(responses);
            self
        }

        fn subscribe_calls(&self) -> Vec<Vec<String>> {
            self.subscribe_calls.lock().unwrap().clone()
        }

        fn unsubscribe_calls(&self) -> Vec<Vec<String>> {
            self.unsubscribe_calls.lock().unwrap().clone()
        }

        fn request_calls(&self) -> Vec<Request> {
            self.request_calls.lock().unwrap().clone()
        }
    }

    impl ProtocolClient for FakeClient {
        async fn request(&mut self, req: Request) -> Result<Response, Error> {
            self.request_calls.lock().unwrap().push(req.clone());

            match req {
                Request::ListTopics => Ok(Response::TopicList(self.topics.clone())),
                Request::Subscribe { topics } => Ok(Response::Subscribed {
                    topics: topics
                        .into_iter()
                        .map(|topic| TopicSub {
                            type_name: self
                                .topics
                                .iter()
                                .find(|info| info.name == topic)
                                .map(|info| info.type_name.clone())
                                .unwrap_or_default(),
                            topic,
                        })
                        .collect(),
                }),
                Request::Unsubscribe { topics } => Ok(Response::Unsubscribed { topics }),
                Request::GetTopicStats => Ok(Response::TopicStats(vec![])),
                // Queued replies first, then an empty list for periodic refreshes.
                Request::ListNodes => Ok(self
                    .request_responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Response::NodeList(vec![]))),
                Request::GetTopicEndpoints { topic } => Ok(Response::TopicEndpoints {
                    topic,
                    publishers: vec![],
                    subscribers: vec![],
                }),
                _ => self
                    .request_responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| Error::Config("missing fake response".into())),
            }
        }

        async fn subscribe(&mut self, topics: &[String]) -> Result<Vec<TopicSub>, Error> {
            let call = {
                let mut calls = self.subscribe_calls.lock().unwrap();
                calls.push(topics.to_vec());
                calls.len()
            };
            if self.fail_subscribe_call == Some(call) {
                return Err(Error::Config("subscribe failed".into()));
            }
            Ok(topics
                .iter()
                .cloned()
                .map(|topic| TopicSub {
                    type_name: self
                        .topics
                        .iter()
                        .find(|info| info.name == topic)
                        .map(|info| info.type_name.clone())
                        .unwrap_or_default(),
                    topic,
                })
                .collect())
        }

        async fn unsubscribe(&mut self, topics: &[String]) -> Result<Vec<String>, Error> {
            let call = {
                let mut calls = self.unsubscribe_calls.lock().unwrap();
                calls.push(topics.to_vec());
                calls.len()
            };
            if self.fail_unsubscribe_call == Some(call) {
                return Err(Error::Config("unsubscribe failed".into()));
            }
            Ok(topics.to_vec())
        }

        async fn recv_data(
            &mut self,
        ) -> Result<(String, talos_common::protocol::types::TopicFrame), Error> {
            std::future::pending().await
        }
    }

    fn sample_topics() -> Vec<TopicInfo> {
        vec![
            TopicInfo {
                name: "/camera".into(),
                type_name: "sensor_msgs/msg/Image".into(),
                publisher_count: 1,
                subscriber_count: 0,
            },
            TopicInfo {
                name: "/rosout".into(),
                type_name: "rcl_interfaces/msg/Log".into(),
                publisher_count: 1,
                subscriber_count: 0,
            },
        ]
    }

    async fn wait_for(mut predicate: impl FnMut() -> bool) {
        for _ in 0..100 {
            if predicate() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("timed out waiting for test condition");
    }

    #[tokio::test]
    async fn reconnect_respects_previous_unsubscribe_choice() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_tx);

        let first_client = FakeClient::new(sample_topics());
        connect_and_run(first_client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        {
            let mut app = state.lock().unwrap();
            app.topic_selected = 1;
            assert_eq!(
                app.toggle_selected_topic_subscription(),
                Some(Request::Unsubscribe {
                    topics: vec!["/rosout".to_string()]
                })
            );
        }

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_tx);
        let second_client = FakeClient::new(sample_topics());
        connect_and_run(second_client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        assert_eq!(
            first_client.subscribe_calls(),
            vec![vec!["/camera".to_string(), "/rosout".to_string()]]
        );
        assert_eq!(
            second_client.subscribe_calls(),
            vec![vec!["/camera".to_string()]]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn topic_stats_and_selected_endpoints_are_polled_every_second() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let client = FakeClient::new(sample_topics());

        let session = {
            let (client, state) = (client.clone(), Arc::clone(&state));
            tokio::spawn(async move { connect_and_run(client, &state, &mut cmd_rx).await })
        };
        // Paused time jumps straight to each tick while the session idles.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        drop(cmd_tx);
        session.await.unwrap().expect("session ends cleanly");

        let polls = client
            .request_calls()
            .iter()
            .filter(|r| matches!(r, Request::GetTopicStats))
            .count();
        assert_eq!(polls, 2);
        let selected = sample_topics()[0].name.clone();
        assert!(
            client
                .request_calls()
                .contains(&Request::GetTopicEndpoints {
                    topic: selected.clone()
                })
        );
        assert_eq!(
            state
                .lock()
                .unwrap()
                .topic_endpoints
                .as_ref()
                .map(|e| &e.topic),
            Some(&selected)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lists_are_refreshed_periodically_and_on_demand() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let client = FakeClient::new(sample_topics());

        let session = {
            let (client, state) = (client.clone(), Arc::clone(&state));
            tokio::spawn(async move { connect_and_run(client, &state, &mut cmd_rx).await })
        };
        // The refresh key sends `ListTopics`: one immediate refresh, then
        // the 2 s interval restarts from it.
        cmd_tx.send(Request::ListTopics).unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        drop(cmd_tx);
        session.await.unwrap().expect("session ends cleanly");

        let count = |want: &Request| client.request_calls().iter().filter(|r| *r == want).count();
        assert_eq!(count(&Request::ListTopics), 3);
        assert_eq!(count(&Request::ListNodes), 3);
    }

    fn set_joint() -> Request {
        Request::SetJointPosition {
            joint: "elbow".into(),
            position: 0.5,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn joint_command_starts_a_heartbeated_session_and_reports_its_loss() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let client = FakeClient::new(sample_topics()).with_request_responses([
            Response::ControlSession { window_ms: 1000 },
            Response::Ok("joint command published".into()),
            Response::ControlSession { window_ms: 1000 },
            Response::Error("control session expired: hold published for 2 joints".into()),
        ]);

        let session = {
            let (client, state) = (client.clone(), Arc::clone(&state));
            tokio::spawn(async move { connect_and_run(client, &state, &mut cmd_rx).await })
        };
        cmd_tx.send(set_joint()).unwrap();
        // Heartbeats every 250 ms; the second one finds the lease gone.
        tokio::time::sleep(Duration::from_millis(600)).await;
        drop(cmd_tx);
        session.await.unwrap().expect("session ends cleanly");

        let control: Vec<Request> = client
            .request_calls()
            .into_iter()
            .filter(|r| {
                matches!(
                    r,
                    Request::StartControlSession
                        | Request::ControlHeartbeat
                        | Request::SetJointPosition { .. }
                )
            })
            .collect();
        assert_eq!(
            control,
            vec![
                Request::StartControlSession,
                set_joint(),
                Request::ControlHeartbeat,
                Request::ControlHeartbeat,
            ]
        );
        let s = state.lock().unwrap();
        assert!(!s.control_active);
        assert_eq!(
            s.joint_status.as_deref(),
            Some("control lost: control session expired: hold published for 2 joints")
        );
    }

    #[tokio::test]
    async fn refused_session_skips_the_joint_command() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        cmd_tx.send(set_joint()).unwrap();
        drop(cmd_tx);
        let client = FakeClient::new(sample_topics()).with_request_responses([Response::Error(
            "joint control is held by another client".into(),
        )]);

        connect_and_run(client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        assert!(!client.request_calls().contains(&set_joint()));
        let s = state.lock().unwrap();
        assert!(!s.control_active);
        assert_eq!(
            s.joint_status.as_deref(),
            Some("error: control refused: joint control is held by another client")
        );
    }

    #[tokio::test]
    async fn joint_command_queued_before_a_stop_is_never_sent() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        cmd_tx.send(set_joint()).unwrap();
        drop(cmd_tx);
        {
            let mut s = state.lock().unwrap();
            s.joint_pending = true;
            s.begin_stop_command(crate::state::StopCommand::Stop);
            // Cleared again before the queue got to the command.
            s.set_stop_latched(Some(false));
        }
        let client = FakeClient::new(sample_topics());

        connect_and_run(client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        let calls = client.request_calls();
        assert!(!calls.contains(&Request::StartControlSession));
        assert!(!calls.contains(&set_joint()));
        let s = state.lock().unwrap();
        assert!(!s.joint_pending && !s.joint_cancelled);
        assert_eq!(
            s.joint_status.as_deref(),
            Some("error: not sent: cancelled by the software stop")
        );
    }

    #[tokio::test]
    async fn the_agent_decides_whether_the_tui_only_observes() {
        let state = Arc::new(Mutex::new(AppState::default()));
        for (role, observe_only) in [(Role::Observe, true), (Role::Control, false)] {
            let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
            drop(cmd_tx);
            let client = FakeClient::new(sample_topics());
            client
                .request_responses
                .lock()
                .unwrap()
                .push_front(Response::Role(role));
            run_session(client, TransportType::Uds, &state, &mut cmd_rx)
                .await
                .unwrap();
            assert_eq!(state.lock().unwrap().observe_only, observe_only);
        }
    }

    #[tokio::test]
    async fn manual_unsubscribe_uses_protocol_helper() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        cmd_tx
            .send(Request::Unsubscribe {
                topics: vec!["/rosout".into()],
            })
            .unwrap();
        drop(cmd_tx);

        let client = FakeClient::new(sample_topics());
        connect_and_run(client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        assert_eq!(
            client.unsubscribe_calls(),
            vec![vec!["/rosout".to_string()]]
        );
        assert!(
            !client
                .request_calls()
                .iter()
                .any(|request| matches!(request, Request::Unsubscribe { .. }))
        );
    }

    #[tokio::test]
    async fn reconnect_skips_topics_missing_from_latest_topic_list() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_tx);

        let first_client = FakeClient::new(sample_topics());
        connect_and_run(first_client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_tx);
        let second_client = FakeClient::new(vec![sample_topics()[0].clone()]);
        connect_and_run(second_client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        assert_eq!(
            second_client.subscribe_calls(),
            vec![vec!["/camera".to_string()]]
        );
    }

    #[tokio::test]
    async fn unsubscribe_failure_marks_topic_error_and_keeps_session_alive() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let client = FakeClient::new(sample_topics())
            .with_failed_unsubscribe_call(1)
            .with_request_responses([Response::NodeList(vec![])]);

        let state_for_task = Arc::clone(&state);
        let client_for_task = client.clone();
        let handle = tokio::spawn(async move {
            let mut cmd_rx = cmd_rx;
            connect_and_run(client_for_task, &state_for_task, &mut cmd_rx).await
        });

        wait_for(|| client.subscribe_calls().len() == 1).await;

        {
            let mut app = state.lock().unwrap();
            app.topic_selected = 1;
            let request = app.toggle_selected_topic_subscription().unwrap();
            assert_eq!(
                request,
                Request::Unsubscribe {
                    topics: vec!["/rosout".to_string()]
                }
            );
            cmd_tx.send(request).unwrap();
        }

        wait_for(|| {
            let app = state.lock().unwrap();
            app.topics
                .get("/rosout")
                .map(|topic| topic.subscription == crate::state::TopicSubscriptionState::Error)
                .unwrap_or(false)
        })
        .await;

        cmd_tx.send(Request::ListNodes).unwrap();
        drop(cmd_tx);
        handle.await.unwrap().unwrap();

        {
            let app = state.lock().unwrap();
            assert!(!app.desired_subscriptions.contains("/rosout"));
            assert_eq!(
                app.topics["/rosout"].subscription,
                crate::state::TopicSubscriptionState::Error
            );
            assert!(
                app.topics["/rosout"]
                    .subscription_error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("unsubscribe failed")
            );
        }
        assert_eq!(
            client.request_calls(),
            vec![
                Request::ListTopics,
                Request::ListNodes,
                Request::ListPoses,
                Request::ListNodes,
            ]
        );

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_tx);
        let reconnect_client = FakeClient::new(sample_topics());
        connect_and_run(reconnect_client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        assert_eq!(
            reconnect_client.subscribe_calls(),
            vec![vec!["/camera".to_string()]]
        );

        let app = state.lock().unwrap();
        assert_eq!(
            app.topics["/rosout"].subscription,
            crate::state::TopicSubscriptionState::Unsubscribed
        );
        assert_eq!(app.topics["/rosout"].subscription_error, None);
    }

    #[tokio::test]
    async fn subscribe_failure_marks_topic_error_and_keeps_session_alive() {
        let state = Arc::new(Mutex::new(AppState::default()));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let client = FakeClient::new(sample_topics())
            .with_failed_subscribe_call(2)
            .with_request_responses([Response::NodeList(vec![])]);

        let state_for_task = Arc::clone(&state);
        let client_for_task = client.clone();
        let handle = tokio::spawn(async move {
            let mut cmd_rx = cmd_rx;
            connect_and_run(client_for_task, &state_for_task, &mut cmd_rx).await
        });

        wait_for(|| client.subscribe_calls().len() == 1).await;

        {
            let mut app = state.lock().unwrap();
            app.topic_selected = 1;
            let request = app.toggle_selected_topic_subscription().unwrap();
            assert_eq!(
                request,
                Request::Unsubscribe {
                    topics: vec!["/rosout".to_string()]
                }
            );
            cmd_tx.send(request).unwrap();
        }

        wait_for(|| {
            let app = state.lock().unwrap();
            app.topics
                .get("/rosout")
                .map(|topic| {
                    topic.subscription == crate::state::TopicSubscriptionState::Unsubscribed
                })
                .unwrap_or(false)
        })
        .await;

        {
            let mut app = state.lock().unwrap();
            app.topic_selected = 1;
            let request = app.toggle_selected_topic_subscription().unwrap();
            assert_eq!(
                request,
                Request::Subscribe {
                    topics: vec!["/rosout".to_string()]
                }
            );
            cmd_tx.send(request).unwrap();
        }

        wait_for(|| {
            let app = state.lock().unwrap();
            app.topics
                .get("/rosout")
                .map(|topic| topic.subscription == crate::state::TopicSubscriptionState::Error)
                .unwrap_or(false)
        })
        .await;

        cmd_tx.send(Request::ListNodes).unwrap();
        drop(cmd_tx);
        handle.await.unwrap().unwrap();

        {
            let app = state.lock().unwrap();
            assert!(app.desired_subscriptions.contains("/rosout"));
            assert_eq!(
                app.topics["/rosout"].subscription,
                crate::state::TopicSubscriptionState::Error
            );
            assert!(
                app.topics["/rosout"]
                    .subscription_error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("subscribe failed")
            );
        }
        assert_eq!(
            client.request_calls(),
            vec![
                Request::ListTopics,
                Request::ListNodes,
                Request::ListPoses,
                Request::ListNodes,
            ]
        );

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_tx);
        let reconnect_client = FakeClient::new(sample_topics());
        connect_and_run(reconnect_client.clone(), &state, &mut cmd_rx)
            .await
            .unwrap();

        assert_eq!(
            reconnect_client.subscribe_calls(),
            vec![vec!["/camera".to_string(), "/rosout".to_string()]]
        );

        let app = state.lock().unwrap();
        assert_eq!(
            app.topics["/rosout"].subscription,
            crate::state::TopicSubscriptionState::Subscribed
        );
        assert_eq!(app.topics["/rosout"].subscription_error, None);
    }
}
