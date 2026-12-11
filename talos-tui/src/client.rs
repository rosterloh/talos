use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use talos_common::error::Error;
use talos_common::protocol::messages::{Request, Response};
use talos_common::session::ProtocolClient;
use talos_common::session::uds::UdsProtocolClient;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::state::{AppState, TransportType};

/// Which transport to use for this session.
pub enum ClientConfig {
    Uds {
        socket_path: String,
    },
    #[cfg(feature = "quic")]
    Quic {
        addr: String,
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
                        {
                            let mut s = state.lock().unwrap();
                            s.connected = true;
                            s.connect_error = None;
                            s.transport_type = Some(TransportType::Uds);
                        }
                        info!(path = %socket_path, "connected to agent via UDS");
                        connect_and_run(client, &state, &mut cmd_rx).await
                    }
                    Err(e) => Err(format!(
                        "UDS connect failed: {}",
                        note_handshake_error(e, &state)
                    )),
                }
            }
            #[cfg(feature = "quic")]
            ClientConfig::Quic { addr } => {
                match talos_common::session::QuicProtocolClient::connect(addr).await {
                    Ok(client) => {
                        {
                            let mut s = state.lock().unwrap();
                            s.connected = true;
                            s.connect_error = None;
                            s.transport_type = Some(TransportType::Quic);
                        }
                        info!(addr = %addr, "connected to agent via QUIC");
                        connect_and_run(client, &state, &mut cmd_rx).await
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
            }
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

    // ── main loop ─────────────────────────────────────────────────────────────
    loop {
        tokio::select! {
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
