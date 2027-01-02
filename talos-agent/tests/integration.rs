//! Integration tests for Talos agent subscription routing.
//!
//! Run UDS-only tests:
//!   cargo test -p talos-agent --test integration
//!
//! Run with QUIC:
//!   cargo test -p talos-agent --test integration --features quic

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use talos_common::config::{
    AgentConfig, ControlConfig, ControlMethod, QosProfile, ServiceConfig, SubscriptionConfig,
    TransportSettings, UdsTransportConfig,
};
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::{DynValue, ParamRange, ParamValue, Timestamp};
use talos_common::session::ProtocolClient;
use talos_common::session::uds::UdsProtocolClient;
use tempfile::TempDir;
use tokio::sync::Mutex;

use talos_agent::lease::ControlLease;
use talos_agent::router::TopicRouter;
use talos_agent::server::{ControlHandle, RouterHandle};
use talos_agent::{GraphHandle, JointPublisher};

/// An agent config and client settings that trust each other's certificate.
#[cfg(feature = "quic")]
fn quic_credentials() -> (
    TempDir,
    talos_common::config::QuicTransportConfig,
    talos_common::config::QuicClientSettings,
) {
    use talos_common::transport::certs::write_self_signed;
    let dir = tempfile::tempdir().unwrap();
    let (agent, client) = (dir.path().join("agent"), dir.path().join("client"));
    let agent_fingerprint = write_self_signed(&agent).unwrap();
    let client_fingerprint = write_self_signed(&client).unwrap();
    let config = talos_common::config::QuicTransportConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        cert_path: Some(agent.join("cert.pem").display().to_string()),
        key_path: Some(agent.join("key.pem").display().to_string()),
        allowed_clients: vec![client_fingerprint],
        observe_clients: vec![],
        insecure: false,
    };
    let settings = talos_common::config::QuicClientSettings {
        cert_path: Some(client.join("cert.pem")),
        key_path: Some(client.join("key.pem")),
        server_fingerprints: vec![agent_fingerprint],
        ..Default::default()
    };
    (dir, config, settings)
}

/// Minimal `AgentConfig` with two configured subscriptions.
fn test_config_uds(socket_path: &str) -> Arc<AgentConfig> {
    Arc::new(AgentConfig {
        transport: TransportSettings {
            uds: Some(UdsTransportConfig {
                socket_path: socket_path.to_string(),
            }),
            quic: None,
        },
        subscriptions: vec![
            SubscriptionConfig {
                topic: "/odom".to_string(),
                msg_type: "nav_msgs/msg/Odometry".to_string(),
                qos: QosProfile::Default,
                expected_hz: None,
                rate_tolerance_pct: None,
                max_gap_ms: None,
            },
            SubscriptionConfig {
                topic: "/joint_states".to_string(),
                msg_type: "sensor_msgs/msg/JointState".to_string(),
                qos: QosProfile::Default,
                expected_hz: None,
                rate_tolerance_pct: None,
                max_gap_ms: None,
            },
        ],
        control: None,
        diagnostics: None,
        poses: {
            let mut poses = HashMap::new();
            poses.insert(
                "home".to_string(),
                HashMap::from([("joint_a".to_string(), 0.0), ("joint_b".to_string(), 1.0)]),
            );
            poses
        },
        services: {
            let mut services = HashMap::new();
            services.insert(
                "/add_two_ints".to_string(),
                ServiceConfig {
                    msg_type: "example_interfaces/srv/AddTwoInts".to_string(),
                    allowed_while_stopped: false,
                },
            );
            services
        },
    })
}

fn inject(router: &RouterHandle, topic: &str) {
    inject_value(router, topic, DynValue::Bool(true));
}

fn inject_value(router: &RouterHandle, topic: &str, data: DynValue) {
    let response = Response::TopicData {
        topic: topic.to_string(),
        type_name: "test/Type".to_string(),
        stamp: Timestamp { sec: 1, nanosec: 0 },
        data,
    };
    // Use try_lock to avoid blocking in test helpers
    if let Ok(mut r) = router.try_lock() {
        r.route(&response);
    }
}

fn make_router() -> RouterHandle {
    Arc::new(Mutex::new(TopicRouter::new()))
}

fn make_joint_publisher() -> JointPublisher {
    Arc::new(Mutex::new(None))
}

fn make_graph_handle() -> GraphHandle {
    Arc::new(Mutex::new(None))
}

/// A lease for tests that don't exercise control.
fn make_control() -> ControlHandle {
    Arc::new(Mutex::new(ControlLease::new(Duration::from_secs(1))))
}

/// Spawn the UDS server in the background and return its router handle.
async fn spawn_uds_server(config: Arc<AgentConfig>) -> RouterHandle {
    let router = make_router();
    let jp = make_joint_publisher();
    let graph = make_graph_handle();
    let r = Arc::clone(&router);
    let jp2 = Arc::clone(&jp);
    tokio::spawn(async move {
        let _ = talos_agent::server::run(config, r, jp2, graph, make_control()).await;
    });
    // Give the listener time to bind
    tokio::time::sleep(Duration::from_millis(80)).await;
    router
}

// ── 8.1: UDS client subscribes to a subset of topics ────────────────────────

/// A UDS client that subscribes only to /odom should receive /odom frames but
/// NOT /joint_states frames injected directly into the router.
#[tokio::test]
async fn uds_subscriber_receives_only_subscribed_topics() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("s8_1.sock").to_string_lossy().into_owned();

    let config = test_config_uds(&path);
    let router = spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    client.subscribe(&["/odom".to_string()]).await.unwrap();

    // Inject /odom × 1, /joint_states × 1, /odom × 1
    inject(&router, "/odom");
    inject(&router, "/joint_states"); // should be silently dropped
    inject(&router, "/odom");

    let timeout = Duration::from_secs(2);

    let (t1, _) = tokio::time::timeout(timeout, client.recv_data())
        .await
        .expect("timed out on frame 1")
        .expect("recv_data error");
    assert_eq!(t1, "/odom", "expected /odom on frame 1, got {t1}");

    let (t2, _) = tokio::time::timeout(timeout, client.recv_data())
        .await
        .expect("timed out on frame 2")
        .expect("recv_data error");
    assert_eq!(t2, "/odom", "expected /odom on frame 2, got {t2}");
}

#[tokio::test]
async fn uds_list_poses_returns_configured_poses() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("poses.sock").to_string_lossy().into_owned();

    let config = test_config_uds(&path);
    spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    let response = client.request(Request::ListPoses).await.unwrap();

    match response {
        Response::PoseList(poses) => {
            assert_eq!(poses.len(), 1);
            assert_eq!(poses[0].name, "home");
            assert_eq!(poses[0].positions.len(), 2);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

/// Without a live ROS 2 graph (graph handle is `None` in these tests), the
/// parameter handlers must report the node as unavailable rather than hang or
/// panic. This also exercises the new dispatch arms over a real UDS round-trip.
#[tokio::test]
async fn uds_list_parameters_without_graph_returns_error() {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("listparams.sock")
        .to_string_lossy()
        .into_owned();

    let config = test_config_uds(&path);
    spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    let response = client
        .request(Request::ListParameters {
            node: "/some_node".to_string(),
        })
        .await
        .unwrap();

    match response {
        Response::Error(msg) => assert!(
            msg.contains("not available"),
            "expected node-unavailable error, got: {msg}"
        ),
        other => panic!("unexpected response: {other:?}"),
    }
}

#[tokio::test]
async fn uds_set_parameter_without_graph_returns_error() {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("setparam.sock")
        .to_string_lossy()
        .into_owned();

    let config = test_config_uds(&path);
    spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    let response = client
        .request(Request::SetParameter {
            node: "/some_node".to_string(),
            name: "rate".to_string(),
            value: ParamValue::Integer(10),
        })
        .await
        .unwrap();

    match response {
        Response::Error(msg) => assert!(
            msg.contains("not available"),
            "expected node-unavailable error, got: {msg}"
        ),
        other => panic!("unexpected response: {other:?}"),
    }
}

/// End-to-end parameter round trip against a live ROS 2 node.
///
/// Spins a real `rclrs` node (mirroring the bridge node) that declares a
/// parameter and, by default, hosts the standard `rcl_interfaces` parameter
/// services. The agent's handlers create service clients on that same node and
/// drive list/get/set through DDS, exactly as in production.
#[tokio::test]
async fn uds_parameter_round_trip_against_live_node() {
    use rclrs::CreateBasicExecutor;

    const NODE: &str = "/talos_param_live_test";

    // The rclrs context, executor, node, and parameter all live on the spin
    // thread; the executor blocks in `spin`, so it must not run on the async
    // runtime. A clone of the node handle is sent back for the graph handle.
    let (node_tx, node_rx) = std::sync::mpsc::channel::<rclrs::Node>();
    std::thread::spawn(move || {
        let context = rclrs::Context::default_from_env().expect("rclrs context");
        let mut executor = context.create_basic_executor();
        let node = executor
            .create_node("talos_param_live_test")
            .expect("create node");
        let _rate = node
            .declare_parameter("rate")
            .default(10_i64)
            .description("loop rate")
            .range(rclrs::ParameterRange {
                lower: Some(0),
                upper: Some(100),
                step: Some(5),
            })
            .mandatory()
            .expect("declare rate");
        node_tx.send(Arc::clone(&node)).expect("send node handle");
        // Keep `_rate` alive for the lifetime of the spin so the parameter
        // stays declared.
        executor.spin(rclrs::SpinOptions::default());
        drop(_rate);
    });
    let node = node_rx.recv().expect("receive node handle");

    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("param_live.sock")
        .to_string_lossy()
        .into_owned();
    let config = test_config_uds(&path);

    let graph: GraphHandle = Arc::new(Mutex::new(Some(node)));
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            config,
            make_router(),
            make_joint_publisher(),
            graph,
            make_control(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();

    // List: the declared parameter shows up with its initial value.
    let response = client
        .request(Request::ListParameters { node: NODE.into() })
        .await
        .unwrap();
    let listed = match response {
        Response::Parameters { parameters, .. } => parameters,
        other => panic!("list: unexpected response: {other:?}"),
    };
    let rate = listed
        .iter()
        .find(|p| p.name == "rate")
        .expect("'rate' present in parameter list");
    assert_eq!(rate.value, ParamValue::Integer(10), "initial value");
    assert_eq!(rate.descriptor.description, "loop rate");
    assert_eq!(
        rate.descriptor.range,
        Some(ParamRange::Integer {
            from: 0,
            to: 100,
            step: 5
        })
    );
    assert!(!rate.descriptor.read_only);

    // Set the parameter to a new value.
    let response = client
        .request(Request::SetParameter {
            node: NODE.into(),
            name: "rate".into(),
            value: ParamValue::Integer(50),
        })
        .await
        .unwrap();
    match response {
        Response::ParameterSet {
            successful, reason, ..
        } => assert!(successful, "set rejected: {reason}"),
        other => panic!("set: unexpected response: {other:?}"),
    }

    // Get: the new value is reflected back.
    let response = client
        .request(Request::GetParameters {
            node: NODE.into(),
            names: vec!["rate".into()],
        })
        .await
        .unwrap();
    match response {
        Response::Parameters { parameters, .. } => {
            assert_eq!(parameters.len(), 1);
            assert_eq!(parameters[0].name, "rate");
            assert_eq!(
                parameters[0].value,
                ParamValue::Integer(50),
                "value after set"
            );
        }
        other => panic!("get: unexpected response: {other:?}"),
    }
}

#[tokio::test]
async fn uds_get_logger_level_without_graph_returns_error() {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("loglevel.sock")
        .to_string_lossy()
        .into_owned();

    let config = test_config_uds(&path);
    spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    let response = client
        .request(Request::GetLoggerLevel {
            node: "/some_node".to_string(),
            logger: String::new(),
        })
        .await
        .unwrap();

    match response {
        Response::Error(msg) => assert!(
            msg.contains("not available"),
            "expected node-unavailable error, got: {msg}"
        ),
        other => panic!("unexpected response: {other:?}"),
    }
}

/// End-to-end logger level round trip against a live ROS 2 node.
///
/// rclrs can't host the rclcpp logger services, so the test node serves its
/// own `get_logger_levels` / `set_logger_levels` backed by a map, which is
/// enough to drive the agent's clients through DDS.
#[tokio::test]
async fn uds_logger_level_round_trip_against_live_node() {
    use rclrs::CreateBasicExecutor;
    use ros_env::rcl_interfaces;
    use std::sync::Mutex as StdMutex;

    const NODE: &str = "/talos_logger_live_test";

    let (node_tx, node_rx) = std::sync::mpsc::channel::<rclrs::Node>();
    std::thread::spawn(move || {
        let context = rclrs::Context::default_from_env().expect("rclrs context");
        let mut executor = context.create_basic_executor();
        let node = executor
            .create_node("talos_logger_live_test")
            .expect("create node");
        let levels = Arc::new(StdMutex::new(HashMap::<String, u32>::new()));

        let get_levels = Arc::clone(&levels);
        let _get = node
            .create_service::<rcl_interfaces::srv::GetLoggerLevels, _>(
                "/talos_logger_live_test/get_logger_levels",
                move |req: rcl_interfaces::srv::GetLoggerLevels_Request| {
                    let levels = get_levels.lock().unwrap();
                    rcl_interfaces::srv::GetLoggerLevels_Response {
                        levels: req
                            .names
                            .into_iter()
                            .map(|name| rcl_interfaces::msg::LoggerLevel {
                                level: levels.get(&name).copied().unwrap_or(0),
                                name,
                            })
                            .collect(),
                    }
                },
            )
            .expect("create get_logger_levels");
        let _set = node
            .create_service::<rcl_interfaces::srv::SetLoggerLevels, _>(
                "/talos_logger_live_test/set_logger_levels",
                move |req: rcl_interfaces::srv::SetLoggerLevels_Request| {
                    let mut map = levels.lock().unwrap();
                    rcl_interfaces::srv::SetLoggerLevels_Response {
                        results: req
                            .levels
                            .into_iter()
                            .map(|l| {
                                map.insert(l.name, l.level);
                                rcl_interfaces::msg::SetLoggerLevelsResult {
                                    successful: true,
                                    reason: String::new(),
                                }
                            })
                            .collect(),
                    }
                },
            )
            .expect("create set_logger_levels");
        node_tx.send(Arc::clone(&node)).expect("send node handle");
        executor.spin(rclrs::SpinOptions::default());
    });
    let node = node_rx.recv().expect("receive node handle");

    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("logger_live.sock")
        .to_string_lossy()
        .into_owned();
    let config = test_config_uds(&path);

    let graph: GraphHandle = Arc::new(Mutex::new(Some(node)));
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            config,
            make_router(),
            make_joint_publisher(),
            graph,
            make_control(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();

    let response = client
        .request(Request::SetLoggerLevel {
            node: NODE.into(),
            logger: String::new(),
            level: 10,
        })
        .await
        .unwrap();
    match response {
        Response::LoggerLevelSet {
            logger,
            successful,
            reason,
            ..
        } => {
            assert!(successful, "set rejected: {reason}");
            assert_eq!(logger, "talos_logger_live_test");
        }
        other => panic!("set: unexpected response: {other:?}"),
    }

    let response = client
        .request(Request::GetLoggerLevel {
            node: NODE.into(),
            logger: String::new(),
        })
        .await
        .unwrap();
    match response {
        Response::LoggerLevel { logger, level, .. } => {
            assert_eq!(logger, "talos_logger_live_test");
            assert_eq!(level, 10, "level after set");
        }
        other => panic!("get: unexpected response: {other:?}"),
    }
}

// ── #99: calling allow-listed services ──────────────────────────────────────

/// A service the agent's allow-list does not name is refused before any client
/// is created or any service is contacted.
#[tokio::test]
async fn uds_call_service_outside_allow_list_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("call_not_allowed.sock")
        .to_string_lossy()
        .into_owned();

    let config = test_config_uds(&path);
    spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    let response = client
        .request(Request::CallService {
            service: "/not_allow_listed".to_string(),
            request: "{}".to_string(),
        })
        .await
        .unwrap();

    match response {
        Response::Error(msg) => assert!(
            msg.contains("allow-list"),
            "expected an allow-list refusal, got: {msg}"
        ),
        other => panic!("unexpected response: {other:?}"),
    }
}

/// An allow-listed service whose request the compiled-in type cannot accept is
/// refused by the agent's parser before anything is sent over DDS.
#[tokio::test]
async fn uds_call_service_with_bad_request_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("call_bad_request.sock")
        .to_string_lossy()
        .into_owned();

    let config = test_config_uds(&path);
    spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    // "/add_two_ints" is allow-listed as example_interfaces/srv/AddTwoInts, but
    // field 'b' is missing, so the agent must refuse the request itself.
    let response = client
        .request(Request::CallService {
            service: "/add_two_ints".to_string(),
            request: r#"{"a": 20}"#.to_string(),
        })
        .await
        .unwrap();

    match response {
        Response::Error(msg) => assert!(
            msg.contains("field 'b'"),
            "expected a request-validation error, got: {msg}"
        ),
        other => panic!("unexpected response: {other:?}"),
    }
}

/// End-to-end service call against a live ROS 2 node whose handler outlives the
/// agent's call timeout: the agent must report the timeout and state that the
/// result is unknown, because the service may still have run.
#[tokio::test]
async fn uds_call_service_timeout_reports_unknown_result() {
    use rclrs::CreateBasicExecutor;
    use ros_env::std_srvs;

    const SERVICE: &str = "/talos_service_timeout_test/slow_set_bool";

    // The rclrs context, executor and node live on the spin thread; the
    // executor blocks in `spin`, so it must not run on the async runtime. The
    // service handler sleeps past the agent's call timeout.
    let (node_tx, node_rx) = std::sync::mpsc::channel::<rclrs::Node>();
    std::thread::spawn(move || {
        let context = rclrs::Context::default_from_env().expect("rclrs context");
        let mut executor = context.create_basic_executor();
        let node = executor
            .create_node("talos_service_timeout_test")
            .expect("create node");
        let _slow = node
            .create_service::<std_srvs::srv::SetBool, _>(
                SERVICE,
                |req: std_srvs::srv::SetBool_Request| {
                    std::thread::sleep(Duration::from_secs(15));
                    std_srvs::srv::SetBool_Response {
                        success: true,
                        message: format!("data={}", req.data),
                    }
                },
            )
            .expect("create slow service");
        node_tx.send(Arc::clone(&node)).expect("send node handle");
        executor.spin(rclrs::SpinOptions::default());
    });
    let node = node_rx.recv().expect("receive node handle");

    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("call_timeout.sock")
        .to_string_lossy()
        .into_owned();
    let mut config = (*test_config_uds(&path)).clone();
    config.services.insert(
        SERVICE.to_string(),
        ServiceConfig {
            msg_type: "std_srvs/srv/SetBool".to_string(),
            allowed_while_stopped: false,
        },
    );
    let config = Arc::new(config);

    let graph: GraphHandle = Arc::new(Mutex::new(Some(node)));
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            config,
            make_router(),
            make_joint_publisher(),
            graph,
            make_control(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    let response = client
        .request(Request::CallService {
            service: SERVICE.to_string(),
            request: r#"{"data": true}"#.to_string(),
        })
        .await
        .unwrap();

    match response {
        Response::Error(msg) => {
            assert!(msg.contains("timed out"), "expected a timeout, got: {msg}");
            assert!(
                msg.contains("unknown"),
                "the timeout must state the result is unknown, got: {msg}"
            );
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

/// Serve an agent whose graph is a live, spinning node, with `services` (name,
/// `allowed_while_stopped`) allow-listed as `SetBool`. Returns the node.
async fn spawn_service_agent(
    path: &str,
    node_name: &'static str,
    services: &[(&str, bool)],
) -> rclrs::Node {
    use rclrs::CreateBasicExecutor;

    let (node_tx, node_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let context = rclrs::Context::default_from_env().expect("rclrs context");
        let mut executor = context.create_basic_executor();
        let node = executor.create_node(node_name).expect("create node");
        node_tx.send(node).expect("send node handle");
        executor.spin(rclrs::SpinOptions::default());
    });
    let node = node_rx.recv().expect("receive node handle");

    let mut config = (*test_config_uds(path)).clone();
    for (service, allowed_while_stopped) in services {
        config.services.insert(
            service.to_string(),
            ServiceConfig {
                msg_type: "std_srvs/srv/SetBool".to_string(),
                allowed_while_stopped: *allowed_while_stopped,
            },
        );
    }
    let graph: GraphHandle = Arc::new(Mutex::new(Some(Arc::clone(&node))));
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            Arc::new(config),
            make_router(),
            make_joint_publisher(),
            graph,
            make_control(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    node
}

/// A live `SetBool` server on `service`, and the number of calls it has handled.
fn serve_set_bool(
    node: &rclrs::Node,
    service: &str,
) -> (
    rclrs::Service<ros_env::std_srvs::srv::SetBool>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use ros_env::std_srvs::srv::{SetBool, SetBool_Request, SetBool_Response};

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let server = node
        .create_service::<SetBool, _>(service, move |req: SetBool_Request| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            SetBool_Response {
                success: true,
                message: format!("data={}", req.data),
            }
        })
        .expect("create service");
    (server, calls)
}

fn call_set_bool(service: &str) -> Request {
    Request::CallService {
        service: service.to_string(),
        request: r#"{"data": true}"#.to_string(),
    }
}

/// What [`serve_set_bool`] answers to [`call_set_bool`], as clients see it.
fn set_bool_result() -> Response {
    Response::ServiceResult {
        result: DynValue::Struct {
            type_name: "std_srvs/srv/SetBool_Response".into(),
            fields: vec![
                ("success".into(), DynValue::Bool(true)),
                ("message".into(), DynValue::String("data=true".into())),
            ],
        },
    }
}

#[tokio::test]
async fn uds_call_service_returns_the_typed_response() {
    const SERVICE: &str = "/talos_service_live_test/set_bool";
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("call.sock").to_string_lossy().into_owned();
    let node = spawn_service_agent(&path, "talos_service_live_test", &[(SERVICE, false)]).await;
    let (_server, calls) = serve_set_bool(&node, SERVICE);

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    let reply = client.request(call_set_bool(SERVICE)).await.unwrap();
    assert_eq!(reply, set_bool_result());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn uds_latched_stop_refuses_service_calls_unless_allowed() {
    const REFUSED: &str = "/talos_service_stop_test/refused";
    const ALLOWED: &str = "/talos_service_stop_test/allowed";
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("call.sock").to_string_lossy().into_owned();
    let node = spawn_service_agent(
        &path,
        "talos_service_stop_test",
        &[(REFUSED, false), (ALLOWED, true)],
    )
    .await;
    let (_refused_server, refused_calls) = serve_set_bool(&node, REFUSED);
    let (_allowed_server, _) = serve_set_bool(&node, ALLOWED);

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    send_stop(&mut client).await;
    expect_error(
        &mut client,
        call_set_bool(REFUSED),
        "software stop is latched",
    )
    .await;
    assert_eq!(refused_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let reply = client.request(call_set_bool(ALLOWED)).await.unwrap();
    assert_eq!(reply, set_bool_result());

    expect_stop_state(&mut client, Request::ClearStop, false).await;
    let reply = client.request(call_set_bool(REFUSED)).await.unwrap();
    assert_eq!(reply, set_bool_result());
}

/// A call that passed the first stop check and is waiting for its service must
/// not go out when the service appears after a stop.
#[tokio::test]
async fn uds_stop_while_waiting_for_the_service_prevents_the_call() {
    const SERVICE: &str = "/talos_service_race_test/late";
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("call.sock").to_string_lossy().into_owned();
    let node = spawn_service_agent(&path, "talos_service_race_test", &[(SERVICE, false)]).await;

    let mut caller = UdsProtocolClient::connect(&path).await.unwrap();
    let mut stopper = UdsProtocolClient::connect(&path).await.unwrap();
    let call = tokio::spawn(async move { caller.request(call_set_bool(SERVICE)).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(500)).await;
    send_stop(&mut stopper).await;
    // Not refused by the first check, so the agent is waiting for the service.
    assert!(!call.is_finished());

    let (_server, calls) = serve_set_bool(&node, SERVICE);
    match call.await.unwrap() {
        Response::Error(e) => assert!(e.contains("software stop is latched"), "{e}"),
        other => panic!("the call went out after the stop: {other:?}"),
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_list_poses_returns_configured_poses() {
    let (_certs, quic_config, quic_settings) = quic_credentials();
    use talos_common::session::QuicProtocolClient;
    use talos_common::transport::quic::QuicTransport;

    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("poses-quic.sock")
        .to_string_lossy()
        .into_owned();

    let mut config = (*test_config_uds(&path)).clone();
    config.transport.quic = Some(quic_config);
    let config = Arc::new(config);
    let router = make_router();

    let quic_cfg = config.transport.quic.as_ref().unwrap();
    let endpoint = QuicTransport::bind(quic_cfg).await.unwrap();
    let quic_addr = endpoint.local_addr().unwrap();

    {
        let r = Arc::clone(&router);
        let jp = make_joint_publisher();
        let cfg = Arc::clone(&config);
        tokio::spawn(async move {
            while let Some(inc) = endpoint.accept().await {
                if let Ok(conn) = inc.await {
                    let r2 = Arc::clone(&r);
                    let j2 = Arc::clone(&jp);
                    let cfg2 = Arc::clone(&cfg);
                    let graph = make_graph_handle();
                    tokio::spawn(talos_agent::server::handle_quic_client(
                        conn,
                        cfg2,
                        r2,
                        j2,
                        graph,
                        make_control(),
                    ));
                }
            }
        });
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = QuicProtocolClient::connect(&quic_addr.to_string(), &quic_settings)
        .await
        .unwrap();
    let response = client.request(Request::ListPoses).await.unwrap();

    match response {
        Response::PoseList(poses) => {
            assert_eq!(poses.len(), 1);
            assert_eq!(poses[0].name, "home");
            assert_eq!(poses[0].positions.len(), 2);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

// ── 8.2: QUIC client subscribes and receives data on uni streams ─────────────

#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_client_subscribes_and_receives_data() {
    let (_certs, quic_config, quic_settings) = quic_credentials();
    use talos_common::session::QuicProtocolClient;
    use talos_common::transport::quic::QuicTransport;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("s8_2.sock").to_string_lossy().into_owned();

    let config = Arc::new(AgentConfig {
        transport: TransportSettings {
            uds: Some(UdsTransportConfig { socket_path: path }),
            quic: Some(quic_config),
        },
        subscriptions: vec![SubscriptionConfig {
            topic: "/odom".to_string(),
            msg_type: "nav_msgs/msg/Odometry".to_string(),
            qos: QosProfile::Default,
            expected_hz: None,
            rate_tolerance_pct: None,
            max_gap_ms: None,
        }],
        control: None,
        diagnostics: None,
        poses: Default::default(),
        services: Default::default(),
    });

    let router = make_router();

    // Bind the QUIC endpoint separately so we know the port
    let quic_cfg = config.transport.quic.as_ref().unwrap();
    let endpoint = QuicTransport::bind(quic_cfg).await.unwrap();
    let quic_addr = endpoint.local_addr().unwrap();

    // Accept loop
    {
        let r = Arc::clone(&router);
        let jp = make_joint_publisher();
        let cfg = Arc::clone(&config);
        tokio::spawn(async move {
            while let Some(inc) = endpoint.accept().await {
                if let Ok(conn) = inc.await {
                    let r2 = Arc::clone(&r);
                    let j2 = Arc::clone(&jp);
                    let cfg2 = Arc::clone(&cfg);
                    let graph = make_graph_handle();
                    tokio::spawn(talos_agent::server::handle_quic_client(
                        conn,
                        cfg2,
                        r2,
                        j2,
                        graph,
                        make_control(),
                    ));
                }
            }
        });
    }

    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = QuicProtocolClient::connect(&quic_addr.to_string(), &quic_settings)
        .await
        .unwrap();
    client.subscribe(&["/odom".to_string()]).await.unwrap();

    // Give the server time to open the uni stream
    tokio::time::sleep(Duration::from_millis(50)).await;

    inject(&router, "/odom");

    let (topic, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_data())
        .await
        .expect("timed out waiting for QUIC data frame")
        .expect("recv_data error");

    assert_eq!(topic, "/odom");
}

/// A 10 MiB frame is within the protocol's 16 MiB limit and must reach a QUIC
/// client; the data-stream codec used to cap frames at 8 MiB and kill the stream.
#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_client_receives_frames_above_8_mib() {
    let (_certs, quic_config, quic_settings) = quic_credentials();
    use talos_common::session::QuicProtocolClient;
    use talos_common::transport::quic::QuicTransport;

    let config = Arc::new(AgentConfig {
        transport: TransportSettings {
            uds: None,
            quic: Some(quic_config),
        },
        subscriptions: vec![SubscriptionConfig {
            topic: "/cloud".to_string(),
            msg_type: "sensor_msgs/msg/PointCloud2".to_string(),
            qos: QosProfile::Default,
            expected_hz: None,
            rate_tolerance_pct: None,
            max_gap_ms: None,
        }],
        control: None,
        diagnostics: None,
        poses: Default::default(),
        services: Default::default(),
    });

    let router = make_router();
    let endpoint = QuicTransport::bind(config.transport.quic.as_ref().unwrap())
        .await
        .unwrap();
    let quic_addr = endpoint.local_addr().unwrap();
    {
        let r = Arc::clone(&router);
        let cfg = Arc::clone(&config);
        tokio::spawn(async move {
            if let Some(inc) = endpoint.accept().await
                && let Ok(conn) = inc.await
            {
                talos_agent::server::handle_quic_client(
                    conn,
                    cfg,
                    r,
                    make_joint_publisher(),
                    make_graph_handle(),
                    make_control(),
                )
                .await;
            }
        });
    }

    let mut client = QuicProtocolClient::connect(&quic_addr.to_string(), &quic_settings)
        .await
        .unwrap();
    client.subscribe(&["/cloud".to_string()]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    inject_value(
        &router,
        "/cloud",
        DynValue::Bytes(vec![0; 10 * 1024 * 1024]),
    );

    let (topic, frame) = tokio::time::timeout(Duration::from_secs(5), client.recv_data())
        .await
        .expect("timed out waiting for large QUIC frame")
        .expect("recv_data error");
    assert_eq!(topic, "/cloud");
    assert!(matches!(frame.data, DynValue::Bytes(b) if b.len() == 10 * 1024 * 1024));
}

// ── 8.3: Dual-mode agent serves UDS and QUIC simultaneously ─────────────────

#[cfg(feature = "quic")]
#[tokio::test]
async fn dual_mode_agent_serves_uds_and_quic() {
    let (_certs, quic_config, quic_settings) = quic_credentials();
    use talos_common::session::QuicProtocolClient;
    use talos_common::transport::quic::QuicTransport;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("s8_3.sock").to_string_lossy().into_owned();

    let config = Arc::new(AgentConfig {
        transport: TransportSettings {
            uds: Some(UdsTransportConfig {
                socket_path: path.clone(),
            }),
            quic: Some(quic_config),
        },
        subscriptions: vec![SubscriptionConfig {
            topic: "/odom".to_string(),
            msg_type: "nav_msgs/msg/Odometry".to_string(),
            qos: QosProfile::Default,
            expected_hz: None,
            rate_tolerance_pct: None,
            max_gap_ms: None,
        }],
        control: None,
        diagnostics: None,
        poses: Default::default(),
        services: Default::default(),
    });

    let router = make_router();

    // UDS server
    {
        let r = Arc::clone(&router);
        let jp = make_joint_publisher();
        let cfg = Arc::clone(&config);
        let graph = make_graph_handle();
        tokio::spawn(async move {
            let _ = talos_agent::server::run(cfg, r, jp, graph, make_control()).await;
        });
    }

    // QUIC server
    let quic_addr = {
        let quic_cfg = config.transport.quic.as_ref().unwrap();
        let endpoint = QuicTransport::bind(quic_cfg).await.unwrap();
        let addr = endpoint.local_addr().unwrap();
        let r = Arc::clone(&router);
        let jp = make_joint_publisher();
        let cfg = Arc::clone(&config);
        tokio::spawn(async move {
            while let Some(inc) = endpoint.accept().await {
                if let Ok(conn) = inc.await {
                    let r2 = Arc::clone(&r);
                    let j2 = Arc::clone(&jp);
                    let cfg2 = Arc::clone(&cfg);
                    let graph = make_graph_handle();
                    tokio::spawn(talos_agent::server::handle_quic_client(
                        conn,
                        cfg2,
                        r2,
                        j2,
                        graph,
                        make_control(),
                    ));
                }
            }
        });
        addr
    };

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Connect both clients
    let mut uds = UdsProtocolClient::connect(&path).await.unwrap();
    uds.subscribe(&["/odom".to_string()]).await.unwrap();

    let mut quic = QuicProtocolClient::connect(&quic_addr.to_string(), &quic_settings)
        .await
        .unwrap();
    quic.subscribe(&["/odom".to_string()]).await.unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;
    inject(&router, "/odom");

    let timeout = Duration::from_secs(2);
    let (t_uds, _) = tokio::time::timeout(timeout, uds.recv_data())
        .await
        .unwrap()
        .unwrap();
    let (t_quic, _) = tokio::time::timeout(timeout, quic.recv_data())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(t_uds, "/odom");
    assert_eq!(t_quic, "/odom");
}

// ── Late subscribers get the latest transient_local message ──────────────────

const LATCHED: &str = "/robot_description";

/// [`test_config_uds`] plus a `transient_local` `/robot_description`.
fn latched_config(socket_path: &str) -> AgentConfig {
    let mut config = (*test_config_uds(socket_path)).clone();
    config.subscriptions.push(SubscriptionConfig {
        topic: LATCHED.into(),
        msg_type: "std_msgs/msg/String".into(),
        qos: QosProfile::TransientLocal,
        expected_hz: None,
        rate_tolerance_pct: None,
        max_gap_ms: None,
    });
    config
}

/// A router set up as the binary does, after `/odom` and two URDFs arrived.
async fn router_with_earlier_messages(config: &AgentConfig) -> RouterHandle {
    let router = Arc::new(Mutex::new(TopicRouter::for_subscriptions(
        &config.subscriptions,
    )));
    inject(&router, "/odom");
    for (sec, xml) in [(1, "<old/>"), (2, CONTROL_URDF)] {
        router.lock().await.route(&Response::TopicData {
            topic: LATCHED.into(),
            type_name: "std_msgs/msg/String".into(),
            stamp: Timestamp { sec, nanosec: 0 },
            data: DynValue::String(xml.into()),
        });
    }
    router
}

/// Subscribing to both topics must deliver the latest URDF and no `/odom`.
async fn expect_urdf_replay_only(client: &mut impl ProtocolClient) {
    client
        .subscribe(&["/odom".to_string(), LATCHED.to_string()])
        .await
        .unwrap();
    let (topic, frame) = tokio::time::timeout(Duration::from_secs(2), client.recv_data())
        .await
        .expect("the latched message was not replayed")
        .unwrap();
    assert_eq!(topic, LATCHED);
    assert_eq!(frame.stamp, Timestamp { sec: 2, nanosec: 0 });
    assert_eq!(frame.data, DynValue::String(CONTROL_URDF.into()));
    let more = tokio::time::timeout(Duration::from_millis(200), client.recv_data()).await;
    assert!(more.is_err(), "unexpected replay: {more:?}");
}

#[tokio::test]
async fn uds_late_subscriber_gets_the_latched_message() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("late.sock").to_string_lossy().into_owned();
    let config = Arc::new(latched_config(&path));
    let router = router_with_earlier_messages(&config).await;
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            config,
            router,
            make_joint_publisher(),
            make_graph_handle(),
            make_control(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    expect_urdf_replay_only(&mut client).await;
}

#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_late_subscriber_gets_the_latched_message() {
    use talos_common::session::QuicProtocolClient;
    use talos_common::transport::quic::QuicTransport;

    let (_certs, quic_config, quic_settings) = quic_credentials();
    let endpoint = QuicTransport::bind(&quic_config).await.unwrap();
    let addr = endpoint.local_addr().unwrap().to_string();
    let mut config = latched_config("unused");
    config.transport.quic = Some(quic_config);
    let config = Arc::new(config);
    let router = router_with_earlier_messages(&config).await;
    tokio::spawn(async move {
        let connection = endpoint.accept().await.unwrap().await.unwrap();
        talos_agent::server::handle_quic_client(
            connection,
            config,
            router,
            make_joint_publisher(),
            make_graph_handle(),
            make_control(),
        )
        .await;
    });

    let mut client = QuicProtocolClient::connect(&addr, &quic_settings)
        .await
        .unwrap();
    expect_urdf_replay_only(&mut client).await;
}

/// A default-QoS topic delivers only what arrives after the subscription.
#[tokio::test]
async fn uds_default_qos_topic_is_not_replayed() {
    let dir = TempDir::new().unwrap();
    let path = dir
        .path()
        .join("volatile.sock")
        .to_string_lossy()
        .into_owned();
    let config = Arc::new(latched_config(&path));
    let router = router_with_earlier_messages(&config).await;
    let served = Arc::clone(&router);
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            config,
            served,
            make_joint_publisher(),
            make_graph_handle(),
            make_control(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    client.subscribe(&["/odom".to_string()]).await.unwrap();
    inject_value(&router, "/odom", DynValue::I32(2));
    let (_, frame) = tokio::time::timeout(Duration::from_secs(2), client.recv_data())
        .await
        .expect("timed out waiting for /odom")
        .unwrap();
    assert_eq!(frame.data, DynValue::I32(2));
}

// ── 8.4: Unsubscribe closes data delivery ────────────────────────────────────

/// After unsubscribing, the client should not receive further frames for
/// that topic (verified with a short timeout).
#[tokio::test]
async fn uds_unsubscribe_stops_data_delivery() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("s8_4.sock").to_string_lossy().into_owned();

    let config = test_config_uds(&path);
    let router = spawn_uds_server(config).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    client.subscribe(&["/odom".to_string()]).await.unwrap();

    // First frame should arrive
    inject(&router, "/odom");
    let (topic, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_data())
        .await
        .expect("timed out on first frame")
        .unwrap();
    assert_eq!(topic, "/odom");

    // Unsubscribe
    client.unsubscribe(&["/odom".to_string()]).await.unwrap();

    // Inject another frame — should not be delivered
    inject(&router, "/odom");
    let result = tokio::time::timeout(Duration::from_millis(200), client.recv_data()).await;
    assert!(
        result.is_err(),
        "recv_data should have timed out after unsubscribe, but got a frame"
    );
}

/// A frame over the 16 MiB protocol limit must be dropped, not tear down the
/// client's connection.
#[tokio::test]
async fn uds_oversized_frame_is_dropped_without_disconnecting() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("big.sock").to_string_lossy().into_owned();
    let router = spawn_uds_server(test_config_uds(&path)).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    client.subscribe(&["/odom".to_string()]).await.unwrap();

    inject_value(&router, "/odom", DynValue::Bytes(vec![0; 17 * 1024 * 1024]));
    inject(&router, "/odom");

    let (topic, frame) = tokio::time::timeout(Duration::from_secs(2), client.recv_data())
        .await
        .expect("timed out: oversized frame closed the session")
        .expect("recv_data error");
    assert_eq!(topic, "/odom");
    assert_eq!(frame.data, DynValue::Bool(true));
}

/// A topic stream the client isn't reading (QUIC flow control is exhausted)
/// must not stall the control stream for that client.
#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_stalled_topic_stream_does_not_block_control() {
    use futures_util::{SinkExt, StreamExt};
    let (_certs, quic_config, quic_settings) = quic_credentials();
    use talos_common::protocol::codec::BincodeCodec;
    use talos_common::transport::quic::QuicTransport;
    use tokio_util::codec::{FramedRead, FramedWrite};

    let mut config = (*test_config_uds("/unused.sock")).clone();
    config.transport.uds = None;
    config.transport.quic = Some(quic_config);
    let config = Arc::new(config);
    let router = make_router();
    let endpoint = QuicTransport::bind(config.transport.quic.as_ref().unwrap())
        .await
        .unwrap();
    let addr = endpoint.local_addr().unwrap();
    {
        let r = Arc::clone(&router);
        let cfg = Arc::clone(&config);
        tokio::spawn(async move {
            if let Some(inc) = endpoint.accept().await
                && let Ok(conn) = inc.await
            {
                talos_agent::server::handle_quic_client(
                    conn,
                    cfg,
                    r,
                    make_joint_publisher(),
                    make_graph_handle(),
                    make_control(),
                )
                .await;
            }
        });
    }

    // Raw client that never accepts its data streams.
    let conn = QuicTransport::connect(addr, &quic_settings).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    talos_common::protocol::hello::client_handshake(&mut recv, &mut send)
        .await
        .unwrap();
    let mut tx = FramedWrite::new(send, BincodeCodec::<Request>::new());
    let mut rx = FramedRead::new(recv, BincodeCodec::<Response>::new());
    tx.send(Request::Subscribe {
        topics: vec!["/odom".into()],
    })
    .await
    .unwrap();
    assert!(matches!(
        rx.next().await,
        Some(Ok(Response::Subscribed { .. }))
    ));

    // Far more than the stream's flow-control window.
    for _ in 0..32 {
        inject_value(&router, "/odom", DynValue::Bytes(vec![0; 1024 * 1024]));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    tx.send(Request::ListPoses).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(2), rx.next())
        .await
        .expect("control stream blocked behind a stalled topic stream");
    assert!(matches!(reply, Some(Ok(Response::PoseList(_)))));
}

#[tokio::test]
async fn uds_get_topic_stats_reports_agent_side_rate() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stats.sock").to_string_lossy().into_owned();
    let router = spawn_uds_server(test_config_uds(&path)).await;

    // No client subscribes: stats count every bridged message regardless.
    let start = std::time::Instant::now();
    router.lock().await.tick_stats(start);
    for _ in 0..5 {
        inject(&router, "/odom");
    }
    router
        .lock()
        .await
        .tick_stats(start + Duration::from_secs(1));

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    match client.request(Request::GetTopicStats).await.unwrap() {
        Response::TopicStats(stats) => {
            assert_eq!(stats.len(), 1);
            assert_eq!(stats[0].topic, "/odom");
            assert!(
                (stats[0].rate_hz - 5.0).abs() < 1e-6,
                "{}",
                stats[0].rate_hz
            );
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

/// Endpoint QoS comes from the live ROS graph, and a best-effort publisher
/// paired with a reliable subscriber is flagged as incompatible.
#[tokio::test]
async fn uds_topic_endpoints_report_live_qos() {
    use rclrs::{CreateBasicExecutor, IntoPrimitiveOptions};
    use ros_env::std_msgs;
    use talos_common::protocol::types::Reliability;

    const TOPIC: &str = "/talos_qos_probe";

    let (node_tx, node_rx) = std::sync::mpsc::channel::<rclrs::Node>();
    std::thread::spawn(move || {
        let context = rclrs::Context::default_from_env().expect("rclrs context");
        let mut executor = context.create_basic_executor();
        let node = executor.create_node("talos_qos_test").expect("create node");
        let _publisher = node
            .create_publisher::<std_msgs::msg::String>(TOPIC.sensor_data_qos())
            .expect("publisher");
        let _subscription = node
            .create_subscription::<std_msgs::msg::String, _>(
                TOPIC.reliable(),
                |_msg: std_msgs::msg::String| {},
            )
            .expect("subscription");
        node_tx.send(Arc::clone(&node)).expect("send node handle");
        executor.spin(rclrs::SpinOptions::default());
    });
    let node = node_rx.recv().expect("receive node handle");

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("qos.sock").to_string_lossy().into_owned();
    let graph: GraphHandle = Arc::new(Mutex::new(Some(node)));
    let config = test_config_uds(&path);
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            config,
            make_router(),
            make_joint_publisher(),
            graph,
            make_control(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut client = UdsProtocolClient::connect(&path).await.unwrap();

    // Graph discovery is asynchronous; poll until both endpoints show up.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let (publishers, subscribers) = loop {
        let response = client
            .request(Request::GetTopicEndpoints {
                topic: TOPIC.into(),
            })
            .await
            .unwrap();
        if let Response::TopicEndpoints {
            publishers,
            subscribers,
            ..
        } = response
            && !publishers.is_empty()
            && !subscribers.is_empty()
        {
            break (publishers, subscribers);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "endpoints never appeared"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    assert_eq!(publishers[0].node_name, "talos_qos_test");
    assert_eq!(publishers[0].topic_type, "std_msgs/msg/String");
    assert_eq!(publishers[0].qos.reliability, Reliability::BestEffort);
    assert_eq!(subscribers[0].qos.reliability, Reliability::Reliable);
    assert!(
        publishers[0]
            .qos
            .incompatibility_with(&subscribers[0].qos)
            .is_some()
    );
}

#[tokio::test]
async fn uds_agent_answers_and_drops_a_client_on_another_protocol_version() {
    use talos_common::protocol::codec::{from_slice, to_vec};
    use talos_common::protocol::hello::{Hello, PROTOCOL_VERSION};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hello.sock").to_string_lossy().into_owned();
    spawn_uds_server(test_config_uds(&path)).await;

    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    let hello = to_vec(&Hello {
        version: PROTOCOL_VERSION + 1,
        release: "9.9.9".into(),
    })
    .unwrap();
    stream.write_u32(hello.len() as u32).await.unwrap();
    stream.write_all(&hello).await.unwrap();

    let len = stream.read_u32().await.unwrap() as usize;
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await.unwrap();
    let agent: Hello = from_slice(&buf).unwrap();
    assert_eq!(agent.version, PROTOCOL_VERSION);
    // The agent then closes the connection.
    assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
}

/// Over QUIC the agent must still deliver its Hello before dropping a client
/// on another protocol version, so the client can report the mismatch.
#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_agent_answers_a_client_on_another_protocol_version() {
    let (_certs, quic_config, quic_settings) = quic_credentials();
    use talos_common::protocol::codec::{from_slice, to_vec};
    use talos_common::protocol::hello::{Hello, PROTOCOL_VERSION};
    use talos_common::transport::quic::QuicTransport;

    let mut config = (*test_config_uds("/unused.sock")).clone();
    config.transport.uds = None;
    config.transport.quic = Some(quic_config);
    let config = Arc::new(config);
    let endpoint = QuicTransport::bind(config.transport.quic.as_ref().unwrap())
        .await
        .unwrap();
    let addr = endpoint.local_addr().unwrap();
    let router = make_router();
    tokio::spawn(async move {
        if let Some(inc) = endpoint.accept().await
            && let Ok(conn) = inc.await
        {
            talos_agent::server::handle_quic_client(
                conn,
                config,
                router,
                make_joint_publisher(),
                make_graph_handle(),
                make_control(),
            )
            .await;
        }
    });

    let conn = QuicTransport::connect(addr, &quic_settings).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = to_vec(&Hello {
        version: PROTOCOL_VERSION + 1,
        release: "9.9.9".into(),
    })
    .unwrap();
    let mut frame = (hello.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&hello);
    send.write_all(&frame).await.unwrap();

    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.unwrap();
    let mut buf = vec![0; u32::from_be_bytes(len) as usize];
    recv.read_exact(&mut buf).await.unwrap();
    let agent: Hello = from_slice(&buf).unwrap();
    assert_eq!(agent.version, PROTOCOL_VERSION);
}

// ── Control lease ────────────────────────────────────────────────────────────

const HOLD_WINDOW: Duration = Duration::from_millis(300);
/// The agent's expiry check runs every window / 10.
const HOLD_TICK: Duration = Duration::from_millis(30);
/// Allowance for DDS delivery of the hold to the in-process listener.
const DDS_SLACK: Duration = Duration::from_millis(200);
/// Covers DDS discovery between the publisher and the listener.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);

fn control_config(socket_path: &str, cmd_topic: &str) -> Arc<AgentConfig> {
    let mut config = (*test_config_uds(socket_path)).clone();
    config.control = Some(ControlConfig {
        method: ControlMethod::Topic,
        topic: cmd_topic.into(),
        msg_type: "sensor_msgs/msg/JointState".into(),
        heartbeat_window_ms: HOLD_WINDOW.as_millis() as u64,
        state_topic: "/joint_states".into(),
    });
    config.poses.insert(
        "one_joint_too_far".into(),
        HashMap::from([("joint_a".into(), 0.5), ("joint_b".into(), 99.0)]),
    );
    Arc::new(config)
}

/// `joint_a` moves in [-1.5, 1.5], `joint_b` in [0, 1].
const CONTROL_URDF: &str = r#"<robot name="r">
  <link name="base"/><link name="a"/><link name="b"/>
  <joint name="joint_a" type="revolute">
    <parent link="base"/><child link="a"/>
    <limit lower="-1.5" upper="1.5" effort="1" velocity="1"/>
  </joint>
  <joint name="joint_b" type="revolute">
    <parent link="a"/><child link="b"/>
    <limit lower="0" upper="1" effort="1" velocity="1"/>
  </joint>
</robot>"#;

async fn route_urdf(router: &RouterHandle, xml: &str) {
    router.lock().await.route(&Response::TopicData {
        topic: "/robot_description".into(),
        type_name: "std_msgs/msg/String".into(),
        stamp: Timestamp { sec: 0, nanosec: 0 },
        data: DynValue::String(xml.into()),
    });
}

/// A converted `sensor_msgs/JointState`, as the bridge routes it.
fn joint_state(joints: &[(&str, f64)]) -> DynValue {
    DynValue::Struct {
        type_name: "JointState".into(),
        fields: vec![
            (
                "name".into(),
                DynValue::Array(
                    joints
                        .iter()
                        .map(|(n, _)| DynValue::String((*n).into()))
                        .collect(),
                ),
            ),
            (
                "position".into(),
                DynValue::Array(joints.iter().map(|(_, p)| DynValue::F64(*p)).collect()),
            ),
        ],
    }
}

/// Route `/joint_states` every 20 ms, like a robot driver would.
fn spawn_joint_state_feed(router: RouterHandle) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let response = Response::TopicData {
            topic: "/joint_states".into(),
            type_name: "sensor_msgs/msg/JointState".into(),
            stamp: Timestamp { sec: 1, nanosec: 0 },
            data: joint_state(&[("joint_a", 0.1), ("joint_b", 0.2)]),
        };
        loop {
            router.lock().await.route(&response);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
}

/// A live joint-command publisher on `cmd_topic`, and a listener that forwards
/// everything published there.
fn spawn_command_listener(
    node_name: &'static str,
    cmd_topic: &'static str,
) -> (
    JointPublisher,
    tokio::sync::mpsc::UnboundedReceiver<ros_env::sensor_msgs::msg::JointState>,
) {
    use rclrs::CreateBasicExecutor;
    use ros_env::sensor_msgs::msg::JointState;

    let (pub_tx, pub_rx) = std::sync::mpsc::channel();
    let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let context = rclrs::Context::default_from_env().expect("rclrs context");
        let mut executor = context.create_basic_executor();
        let node = executor.create_node(node_name).expect("create node");
        let publisher = node
            .create_publisher::<JointState>(cmd_topic)
            .expect("publisher");
        let _listener = node
            .create_subscription::<JointState, _>(cmd_topic, move |msg: JointState| {
                let _ = msg_tx.send(msg);
            })
            .expect("listener");
        pub_tx.send(publisher).expect("send publisher");
        executor.spin(rclrs::SpinOptions::default());
    });
    let publisher = pub_rx.recv().expect("receive publisher");
    (Arc::new(Mutex::new(Some(publisher))), msg_rx)
}

/// Start an agent with control on `cmd_topic`, a URDF and a live joint-state feed.
async fn spawn_control_agent(
    path: &str,
    cmd_topic: &str,
    joint_publisher: JointPublisher,
) -> tokio::task::JoinHandle<()> {
    let router = make_router();
    let feed = spawn_control_agent_on(&router, path, cmd_topic, joint_publisher).await;
    route_urdf(&router, CONTROL_URDF).await;
    feed
}

/// [`spawn_control_agent`] on a given router, without a URDF.
async fn spawn_control_agent_on(
    router: &RouterHandle,
    path: &str,
    cmd_topic: &str,
    joint_publisher: JointPublisher,
) -> tokio::task::JoinHandle<()> {
    let config = control_config(path, cmd_topic);
    let router = Arc::clone(router);
    let control = talos_agent::server::start_control(&config, &router, &joint_publisher).await;
    let feed = spawn_joint_state_feed(Arc::clone(&router));
    tokio::spawn(async move {
        let _ = talos_agent::server::run(
            config,
            router,
            joint_publisher,
            make_graph_handle(),
            control,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    feed
}

async fn expect_session(client: &mut UdsProtocolClient, request: Request) {
    match client.request(request).await.unwrap() {
        Response::ControlSession { window_ms } => {
            assert_eq!(window_ms, HOLD_WINDOW.as_millis() as u64)
        }
        other => panic!("expected a live session, got {other:?}"),
    }
}

async fn expect_error(client: &mut UdsProtocolClient, request: Request, needle: &str) {
    match client.request(request).await.unwrap() {
        Response::Error(e) => assert!(e.contains(needle), "{e:?} lacks {needle:?}"),
        other => panic!("expected an error containing {needle:?}, got {other:?}"),
    }
}

/// Command `joint_a` and heartbeat until the listener sees the command, so the
/// publisher and listener are matched before the test relies on a hold arriving.
async fn command_until_delivered(
    client: &mut UdsProtocolClient,
    listener: &mut tokio::sync::mpsc::UnboundedReceiver<ros_env::sensor_msgs::msg::JointState>,
) {
    let deadline = std::time::Instant::now() + DISCOVERY_TIMEOUT;
    loop {
        match client
            .request(Request::SetJointPosition {
                joint: "joint_a".into(),
                position: 1.0,
            })
            .await
            .unwrap()
        {
            Response::Ok(_) => {}
            other => panic!("command refused: {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        expect_session(client, Request::ControlHeartbeat).await;
        while let Ok(m) = listener.try_recv() {
            if m.position == [1.0] {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "command never reached the listener"
        );
    }
}

#[tokio::test]
async fn uds_joint_commands_need_a_control_session() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("lease.sock").to_string_lossy().into_owned();
    let config = control_config(&path, "/talos_lease_test_cmd");
    let router = make_router();
    let jp = make_joint_publisher();
    let control = talos_agent::server::start_control(&config, &router, &jp).await;
    {
        let router = Arc::clone(&router);
        tokio::spawn(async move {
            let _ =
                talos_agent::server::run(config, router, jp, make_graph_handle(), control).await;
        });
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut client = UdsProtocolClient::connect(&path).await.unwrap();

    let set = Request::SetJointPosition {
        joint: "joint_a".into(),
        position: 1.0,
    };
    expect_error(&mut client, set.clone(), "no live control session").await;
    expect_error(
        &mut client,
        Request::ExecutePose {
            name: "home".into(),
        },
        "no live control session",
    )
    .await;
    expect_error(
        &mut client,
        Request::ControlHeartbeat,
        "no live control session",
    )
    .await;
    // Without a joint state the agent couldn't hold, so it won't grant control.
    expect_error(
        &mut client,
        Request::StartControlSession,
        "no joint state received",
    )
    .await;

    route_urdf(&router, CONTROL_URDF).await;
    let feed = spawn_joint_state_feed(router);
    tokio::time::sleep(Duration::from_millis(50)).await;
    expect_session(&mut client, Request::StartControlSession).await;
    // Past the lease check, the publisher (absent here) is what stops it.
    expect_error(&mut client, set, "joint publisher not ready").await;
    feed.abort();
}

/// Acceptance for talos#64: once the client stops heartbeating, the agent
/// publishes the current joint positions as a hold within window + tick.
#[tokio::test]
async fn uds_agent_holds_joints_when_heartbeats_stop() {
    const CMD: &str = "/talos_hold_expiry_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_hold_expiry_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hold.sock").to_string_lossy().into_owned();
    let feed = spawn_control_agent(&path, CMD, jp).await;

    let mut owner = UdsProtocolClient::connect(&path).await.unwrap();
    let mut other = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut owner, Request::StartControlSession).await;

    // A second client is refused while the lease is live.
    expect_error(
        &mut other,
        Request::StartControlSession,
        "held by another client",
    )
    .await;
    expect_error(
        &mut other,
        Request::SetJointPosition {
            joint: "joint_a".into(),
            position: -1.0,
        },
        "held by another client",
    )
    .await;

    command_until_delivered(&mut owner, &mut listener).await;

    // Last heartbeat; the lease lapses HOLD_WINDOW after the agent handles it.
    let sent = std::time::Instant::now();
    expect_session(&mut owner, Request::ControlHeartbeat).await;
    let renewed = std::time::Instant::now();

    let hold = tokio::time::timeout(HOLD_WINDOW + HOLD_TICK + DDS_SLACK, listener.recv())
        .await
        .expect("no hold published within window + tick")
        .unwrap();
    let arrived = std::time::Instant::now();
    assert!(
        arrived - sent >= HOLD_WINDOW,
        "hold arrived {:?} after a heartbeat, inside the window",
        arrived - sent
    );
    assert!(
        arrived - renewed <= HOLD_WINDOW + HOLD_TICK + DDS_SLACK,
        "hold took {:?}",
        arrived - renewed
    );
    assert_eq!(hold.name, ["joint_a", "joint_b"]);
    assert_eq!(hold.position, [0.1, 0.2]);

    // The owner learns what happened; the other client may now take control.
    expect_error(
        &mut owner,
        Request::ControlHeartbeat,
        "hold published for 2 joints",
    )
    .await;
    expect_session(&mut other, Request::StartControlSession).await;
    feed.abort();
}

#[tokio::test]
async fn uds_agent_does_not_hold_with_stale_joint_state() {
    const CMD: &str = "/talos_hold_stale_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_hold_stale_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stale.sock").to_string_lossy().into_owned();
    let feed = spawn_control_agent(&path, CMD, jp).await;

    let mut owner = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut owner, Request::StartControlSession).await;
    command_until_delivered(&mut owner, &mut listener).await;

    // The robot stops reporting, then the client stops heartbeating.
    feed.abort();
    expect_session(&mut owner, Request::ControlHeartbeat).await;
    tokio::time::sleep(HOLD_WINDOW + HOLD_TICK + DDS_SLACK).await;

    assert!(
        listener.try_recv().is_err(),
        "published stale positions as a hold"
    );
    expect_error(
        &mut owner,
        Request::ControlHeartbeat,
        "hold NOT published: joint state stale",
    )
    .await;
}

#[tokio::test]
async fn uds_agent_holds_joints_when_the_controlling_client_disconnects() {
    const CMD: &str = "/talos_hold_disconnect_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_hold_disconnect_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("drop.sock").to_string_lossy().into_owned();
    let feed = spawn_control_agent(&path, CMD, jp).await;

    let mut owner = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut owner, Request::StartControlSession).await;
    command_until_delivered(&mut owner, &mut listener).await;

    let dropped = std::time::Instant::now();
    drop(owner);
    let hold = tokio::time::timeout(HOLD_WINDOW, listener.recv())
        .await
        .expect("no hold published on disconnect")
        .unwrap();
    // Disconnect holds at once rather than waiting out the window.
    assert!(dropped.elapsed() < HOLD_WINDOW);
    assert_eq!(hold.position, [0.1, 0.2]);
    feed.abort();
}

/// Send `refused` requests, then one good command, and require that the good
/// command is the only new message on the control topic.
async fn expect_nothing_published(
    client: &mut UdsProtocolClient,
    listener: &mut tokio::sync::mpsc::UnboundedReceiver<ros_env::sensor_msgs::msg::JointState>,
    refused: impl IntoIterator<Item = (Request, &'static str)>,
) {
    const SENTINEL: f64 = 0.25;
    for (request, needle) in refused {
        expect_error(client, request, needle).await;
        expect_session(client, Request::ControlHeartbeat).await;
    }
    let sentinel = Request::SetJointPosition {
        joint: "joint_a".into(),
        position: SENTINEL,
    };
    let reply = client.request(sentinel).await.unwrap();
    assert!(matches!(reply, Response::Ok(_)), "{reply:?}");
    // One publisher, so messages arrive in order.
    loop {
        let msg = tokio::time::timeout(HOLD_WINDOW, listener.recv())
            .await
            .expect("good command never arrived")
            .unwrap();
        if msg.position == [SENTINEL] {
            return;
        }
        // Left over from command_until_delivered.
        assert_eq!(
            (msg.name, msg.position),
            (vec!["joint_a".into()], vec![1.0])
        );
    }
}

fn set_joint(joint: &str, position: f64) -> Request {
    Request::SetJointPosition {
        joint: joint.into(),
        position,
    }
}

/// Acceptance for talos#93: a raw client holding the lease can't get a bad
/// position or a bad pose onto the control topic.
#[tokio::test]
async fn uds_commands_outside_the_joint_limits_publish_nothing() {
    const CMD: &str = "/talos_joint_limits_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_joint_limits_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("lim.sock").to_string_lossy().into_owned();
    let feed = spawn_control_agent(&path, CMD, jp).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut client, Request::StartControlSession).await;
    command_until_delivered(&mut client, &mut listener).await;

    let pose = Request::ExecutePose {
        name: "one_joint_too_far".into(),
    };
    expect_nothing_published(
        &mut client,
        &mut listener,
        [
            (
                set_joint("joint_a", 1.6),
                "joint 'joint_a': position 1.6 is outside [-1.5, 1.5]",
            ),
            (set_joint("joint_a", f64::NAN), "not finite"),
            (set_joint("joint_a", f64::INFINITY), "not finite"),
            (set_joint("nope", 0.0), "joint 'nope'"),
            (pose, "joint 'joint_b': position 99 is outside [0, 1]"),
        ],
    )
    .await;

    // A pose within the limits still goes out whole.
    let home = Request::ExecutePose {
        name: "home".into(),
    };
    let reply = client.request(home).await.unwrap();
    assert!(matches!(reply, Response::Ok(_)), "{reply:?}");
    let msg = tokio::time::timeout(HOLD_WINDOW, listener.recv())
        .await
        .expect("pose never arrived")
        .unwrap();
    assert_eq!(msg.name.len(), 2);
    feed.abort();
}

/// The limits follow the latest URDF: none yet, or a broken one, refuses.
#[tokio::test]
async fn uds_commands_follow_the_latest_urdf() {
    const CMD: &str = "/talos_urdf_change_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_urdf_change_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("urdf.sock").to_string_lossy().into_owned();
    let router = make_router();
    let feed = spawn_control_agent_on(&router, &path, CMD, jp).await;

    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut client, Request::StartControlSession).await;
    expect_error(&mut client, set_joint("joint_a", 0.0), "no URDF received").await;

    route_urdf(&router, CONTROL_URDF).await;
    command_until_delivered(&mut client, &mut listener).await;

    // The old limits must not outlive a URDF that replaced them.
    route_urdf(&router, "<robot").await;
    expect_error(&mut client, set_joint("joint_a", 0.0), "unusable").await;

    route_urdf(&router, &CONTROL_URDF.replace("1.5", "0.5")).await;
    expect_nothing_published(
        &mut client,
        &mut listener,
        [(set_joint("joint_a", 1.0), "[-0.5, 0.5]")],
    )
    .await;
    feed.abort();
}

/// The hold repeats measured positions, so the limits must not block it.
#[tokio::test]
async fn uds_hold_is_published_for_a_joint_outside_its_limits() {
    const CMD: &str = "/talos_hold_outside_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_hold_outside_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("out.sock").to_string_lossy().into_owned();
    let router = make_router();
    let feed = spawn_control_agent_on(&router, &path, CMD, jp).await;
    route_urdf(&router, CONTROL_URDF).await;

    let mut owner = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut owner, Request::StartControlSession).await;
    command_until_delivered(&mut owner, &mut listener).await;

    // The feed's joint_b sits at 0.2, now below its lower limit.
    let shifted = CONTROL_URDF.replace(r#"lower="0""#, r#"lower="0.21""#);
    route_urdf(&router, &shifted).await;
    expect_error(&mut owner, set_joint("joint_b", 0.2), "[0.21, 1]").await;

    drop(owner);
    let hold = tokio::time::timeout(HOLD_WINDOW, listener.recv())
        .await
        .expect("hold blocked by the joint limits")
        .unwrap();
    assert_eq!(hold.position, [0.1, 0.2]);
    feed.abort();
}

// ── Software stop ────────────────────────────────────────────────────────────

/// Send `Stop`, require the latch, and return whether the hold went out and why.
async fn send_stop(client: &mut UdsProtocolClient) -> (bool, String) {
    match client.request(Request::Stop).await.unwrap() {
        Response::StopLatched {
            hold_published,
            detail,
        } => (hold_published, detail),
        other => panic!("expected StopLatched, got {other:?}"),
    }
}

async fn expect_stop_state(client: &mut UdsProtocolClient, request: Request, latched: bool) {
    assert_eq!(
        client.request(request).await.unwrap(),
        Response::StopState { latched }
    );
}

async fn next_message(
    listener: &mut tokio::sync::mpsc::UnboundedReceiver<ros_env::sensor_msgs::msg::JointState>,
) -> ros_env::sensor_msgs::msg::JointState {
    tokio::time::timeout(HOLD_WINDOW, listener.recv())
        .await
        .expect("nothing published")
        .unwrap()
}

/// Send `Stop` without a lease until its hold reaches the listener, then drain.
async fn stop_until_delivered(
    client: &mut UdsProtocolClient,
    listener: &mut tokio::sync::mpsc::UnboundedReceiver<ros_env::sensor_msgs::msg::JointState>,
) {
    let deadline = std::time::Instant::now() + DISCOVERY_TIMEOUT;
    while listener.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "hold never reached the listener"
        );
        let (published, detail) = send_stop(client).await;
        assert!(published, "{detail}");
        tokio::time::sleep(DDS_SLACK).await;
    }
    while let Ok(hold) = listener.try_recv() {
        assert_eq!(hold.position, [0.1, 0.2]);
    }
}

/// Acceptance for talos#95: `Stop` from a client without the lease publishes
/// the hold and shuts the lease holder out until a new session.
#[tokio::test]
async fn uds_stop_from_a_second_client_holds_and_refuses_the_lease_holder() {
    const CMD: &str = "/talos_stop_second_client_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_stop_second_client_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stop.sock").to_string_lossy().into_owned();
    let feed = spawn_control_agent(&path, CMD, jp).await;

    let mut owner = UdsProtocolClient::connect(&path).await.unwrap();
    let mut other = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut owner, Request::StartControlSession).await;
    command_until_delivered(&mut owner, &mut listener).await;
    expect_stop_state(&mut other, Request::GetStopState, false).await;

    let (published, detail) = send_stop(&mut other).await;
    assert!(published, "{detail}");
    assert!(detail.contains("hold published for 2 joints"), "{detail}");
    let hold = next_message(&mut listener).await;
    assert_eq!(hold.name, ["joint_a", "joint_b"]);
    assert_eq!(hold.position, [0.1, 0.2]);

    let home = Request::ExecutePose {
        name: "home".into(),
    };
    for request in [
        set_joint("joint_a", 1.0),
        home,
        Request::ControlHeartbeat,
        Request::StartControlSession,
    ] {
        expect_error(&mut owner, request.clone(), "software stop is latched").await;
        expect_error(&mut other, request, "software stop is latched").await;
    }

    // A client that connects later sees it, and the sender may leave.
    drop(other);
    let mut late = UdsProtocolClient::connect(&path).await.unwrap();
    expect_stop_state(&mut late, Request::GetStopState, true).await;

    // Repeating it holds again.
    assert!(send_stop(&mut late).await.0);
    assert_eq!(next_message(&mut listener).await.position, [0.1, 0.2]);

    // Clearing moves nothing and gives nobody the lease back.
    expect_stop_state(&mut late, Request::ClearStop, false).await;
    expect_stop_state(&mut owner, Request::GetStopState, false).await;
    expect_error(
        &mut owner,
        set_joint("joint_a", 1.0),
        "no live control session",
    )
    .await;
    // Longer than a lease window, so a surviving lease's hold would show up.
    tokio::time::sleep(HOLD_WINDOW + HOLD_TICK + DDS_SLACK).await;
    assert!(listener.try_recv().is_err(), "clearing published a command");

    expect_session(&mut owner, Request::StartControlSession).await;
    let reply = owner.request(set_joint("joint_a", 1.0)).await.unwrap();
    assert!(matches!(reply, Response::Ok(_)), "{reply:?}");
    feed.abort();
}

/// The lease holder commands as fast as it can while another client stops:
/// nothing may follow the hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uds_no_command_follows_the_stop_hold() {
    const CMD: &str = "/talos_stop_race_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_stop_race_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("race.sock").to_string_lossy().into_owned();
    let feed = spawn_control_agent(&path, CMD, jp).await;

    let mut owner = UdsProtocolClient::connect(&path).await.unwrap();
    let mut other = UdsProtocolClient::connect(&path).await.unwrap();
    expect_session(&mut owner, Request::StartControlSession).await;
    command_until_delivered(&mut owner, &mut listener).await;

    for round in 0..20 {
        expect_session(&mut owner, Request::StartControlSession).await;
        let flood = tokio::spawn(async move {
            let mut sent = 0;
            loop {
                match owner.request(set_joint("joint_a", 1.0)).await.unwrap() {
                    Response::Ok(_) => sent += 1,
                    Response::Error(e) => {
                        assert!(e.contains("software stop is latched"), "{e}");
                        // Keep trying, to give a late command its chance.
                        for _ in 0..20 {
                            expect_error(&mut owner, set_joint("joint_a", 1.0), "latched").await;
                        }
                        return (owner, sent);
                    }
                    other => panic!("unexpected reply {other:?}"),
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(5 + round % 7)).await;
        let (published, detail) = send_stop(&mut other).await;
        assert!(published, "{detail}");
        let sent;
        (owner, sent) = flood.await.unwrap();
        assert!(sent > 0, "the flood never got a command out");

        while next_message(&mut listener).await.position != [0.1, 0.2] {}
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            listener.try_recv().is_err(),
            "round {round}: a command followed the hold"
        );
        expect_stop_state(&mut other, Request::ClearStop, false).await;
    }
    feed.abort();
}

/// Stop latches whatever state the agent is in, but never holds positions it
/// can't trust: an old pose would move the robot.
#[tokio::test]
async fn uds_stop_without_a_fresh_joint_state_latches_and_publishes_nothing() {
    const CMD: &str = "/talos_stop_stale_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_stop_stale_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("nost.sock").to_string_lossy().into_owned();
    let router = make_router();
    let feed = spawn_control_agent_on(&router, &path, CMD, Arc::clone(&jp)).await;
    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    stop_until_delivered(&mut client, &mut listener).await;

    feed.abort();
    tokio::time::sleep(HOLD_WINDOW + Duration::from_millis(50)).await;
    expect_stop_state(&mut client, Request::ClearStop, false).await;
    let (published, detail) = send_stop(&mut client).await;
    assert!(!published);
    assert!(
        detail.contains("hold NOT published: joint state stale"),
        "{detail}"
    );
    expect_stop_state(&mut client, Request::GetStopState, true).await;

    // An agent that never saw a joint state, on the same control topic.
    let path = dir.path().join("none.sock").to_string_lossy().into_owned();
    let config = control_config(&path, CMD);
    let router = make_router();
    let control = talos_agent::server::start_control(&config, &router, &jp).await;
    tokio::spawn(talos_agent::server::run(
        config,
        router,
        jp,
        make_graph_handle(),
        control,
    ));
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    for _ in 0..2 {
        let (published, detail) = send_stop(&mut client).await;
        assert!(!published);
        assert!(
            detail.contains("hold NOT published: no joint state received"),
            "{detail}"
        );
        expect_stop_state(&mut client, Request::GetStopState, true).await;
    }
    expect_error(
        &mut client,
        Request::StartControlSession,
        "software stop is latched",
    )
    .await;

    tokio::time::sleep(DDS_SLACK).await;
    assert!(listener.try_recv().is_err(), "held untrusted positions");
}

/// The joint limits refuse commands without a usable URDF or outside its range.
/// None of that may block the hold of a stop.
#[tokio::test]
async fn uds_stop_hold_ignores_the_joint_limits() {
    const CMD: &str = "/talos_stop_limits_test_cmd";
    let (jp, mut listener) = spawn_command_listener("talos_stop_limits_test", CMD);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("slim.sock").to_string_lossy().into_owned();
    let router = make_router();
    let feed = spawn_control_agent_on(&router, &path, CMD, jp).await;
    let mut client = UdsProtocolClient::connect(&path).await.unwrap();

    // No robot description yet, and no lease.
    stop_until_delivered(&mut client, &mut listener).await;

    // The feed's joint_b sits at 0.2, below this lower limit; then a broken URDF.
    let shifted = CONTROL_URDF.replace(r#"lower="0""#, r#"lower="0.21""#);
    for urdf in [shifted.as_str(), "<robot"] {
        route_urdf(&router, urdf).await;
        let (published, detail) = send_stop(&mut client).await;
        assert!(published, "{detail}");
        assert_eq!(next_message(&mut listener).await.position, [0.1, 0.2]);
    }
    feed.abort();
}

#[tokio::test]
async fn uds_stop_without_control_configured_still_latches() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("nc.sock").to_string_lossy().into_owned();
    spawn_uds_server(test_config_uds(&path)).await;
    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    assert_eq!(
        send_stop(&mut client).await,
        (
            false,
            "hold NOT published: control not configured".to_string()
        )
    );
    expect_stop_state(&mut client, Request::GetStopState, true).await;
}

/// A peer that starts a TLS handshake and goes silent must not keep an
/// authenticated client waiting.
#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_stalled_handshake_does_not_block_other_clients() {
    let (_certs, mut quic_config, quic_settings) = quic_credentials();
    let agent_addr = {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap()
    };
    quic_config.bind_addr = agent_addr.to_string();
    let mut config = (*test_config_uds("unused")).clone();
    config.transport.quic = Some(quic_config);
    let server = tokio::spawn(talos_agent::server::run_quic(
        Arc::new(config),
        make_router(),
        make_joint_publisher(),
        make_graph_handle(),
        make_control(),
    ));

    // One-way relay: the agent gets the first packet, its answers go nowhere.
    let relay = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay.local_addr().unwrap();
    let settings = quic_settings.clone();
    let stalled = tokio::spawn(async move {
        talos_common::transport::quic::QuicTransport::connect(relay_addr, &settings).await
    });
    let mut packet = [0; 2048];
    let (len, _) = relay.recv_from(&mut packet).await.unwrap();
    relay.send_to(&packet[..len], agent_addr).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        talos_common::session::QuicProtocolClient::connect(&agent_addr.to_string(), &quic_settings),
    )
    .await
    .expect("blocked by the stalled handshake")
    .unwrap();
    assert!(!stalled.is_finished());
    stalled.abort();
    server.abort();
}

// ── Client roles ─────────────────────────────────────────────────────────────

/// Every request, and whether it changes something. `Stop` is left out: it is
/// open to both roles but changes what the others answer.
#[cfg(feature = "quic")]
fn every_request_but_stop() -> Vec<(Request, bool)> {
    let node = || "/some_node".to_string();
    vec![
        (Request::ListTopics, false),
        (Request::ListNodes, false),
        (Request::ListPoses, false),
        (
            Request::Subscribe {
                topics: vec!["/odom".into()],
            },
            false,
        ),
        (
            Request::Unsubscribe {
                topics: vec!["/odom".into()],
            },
            false,
        ),
        (Request::ListParameters { node: node() }, false),
        (
            Request::GetParameters {
                node: node(),
                names: vec![],
            },
            false,
        ),
        (Request::GetTopicStats, false),
        (
            Request::GetTopicEndpoints {
                topic: "/odom".into(),
            },
            false,
        ),
        (
            Request::GetLoggerLevel {
                node: node(),
                logger: String::new(),
            },
            false,
        ),
        (Request::GetStopState, false),
        (Request::GetRole, false),
        (Request::StartControlSession, true),
        (Request::ControlHeartbeat, true),
        (set_joint("joint_a", 1.0), true),
        (
            Request::ExecutePose {
                name: "home".into(),
            },
            true,
        ),
        (
            Request::SetParameter {
                node: node(),
                name: "rate".into(),
                value: ParamValue::Integer(10),
            },
            true,
        ),
        (
            Request::SetLoggerLevel {
                node: node(),
                logger: String::new(),
                level: 10,
            },
            true,
        ),
        (Request::ClearStop, true),
        (
            Request::CallService {
                service: "/some_service".into(),
                request: "{}".into(),
            },
            true,
        ),
    ]
}

#[cfg(feature = "quic")]
fn observe_refusal() -> Response {
    Response::Error("refused: this client may only observe".into())
}

/// Run an agent with control on `quic`, as the binary does, and return its address.
#[cfg(feature = "quic")]
async fn spawn_quic_control_agent(
    mut quic: talos_common::config::QuicTransportConfig,
) -> (String, RouterHandle) {
    let addr = {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().to_string()
    };
    quic.bind_addr = addr.clone();
    let mut config = (*control_config("unused", "/unused_cmd")).clone();
    config.transport.quic = Some(quic);
    // No test here lets a lease lapse, so a slow machine mustn't either.
    config.control.as_mut().unwrap().heartbeat_window_ms = 60_000;
    let config = Arc::new(config);
    let router = make_router();
    let jp = make_joint_publisher();
    let control = talos_agent::server::start_control(&config, &router, &jp).await;
    route_urdf(&router, CONTROL_URDF).await;
    router.lock().await.route(&Response::TopicData {
        topic: "/joint_states".into(),
        type_name: "sensor_msgs/msg/JointState".into(),
        stamp: Timestamp { sec: 1, nanosec: 0 },
        data: joint_state(&[("joint_a", 0.1), ("joint_b", 0.2)]),
    });
    let served = Arc::clone(&router);
    tokio::spawn(async move {
        talos_agent::server::run_quic(config, served, jp, make_graph_handle(), control)
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    (addr, router)
}

/// Acceptance for talos#96.
#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_observe_client_is_refused_every_mutating_request_but_can_watch_and_stop() {
    use talos_common::protocol::types::Role;
    use talos_common::session::QuicProtocolClient;

    let (certs, mut quic, control_settings) = quic_credentials();
    let dir = certs.path().join("observer");
    quic.observe_clients = vec![talos_common::transport::certs::write_self_signed(&dir).unwrap()];
    let observe_settings = talos_common::config::QuicClientSettings {
        cert_path: Some(dir.join("cert.pem")),
        key_path: Some(dir.join("key.pem")),
        ..control_settings.clone()
    };
    let (addr, router) = spawn_quic_control_agent(quic).await;
    let mut observer = QuicProtocolClient::connect(&addr, &observe_settings)
        .await
        .unwrap();
    let mut controller = QuicProtocolClient::connect(&addr, &control_settings)
        .await
        .unwrap();
    for (client, role) in [
        (&mut observer, Role::Observe),
        (&mut controller, Role::Control),
    ] {
        let reply = client.request(Request::GetRole).await.unwrap();
        assert_eq!(reply, Response::Role(role));
    }

    for (request, mutating) in every_request_but_stop() {
        let reply = observer.request(request.clone()).await.unwrap();
        assert_eq!(
            reply == observe_refusal(),
            mutating,
            "{request:?}: {reply:?}"
        );
    }

    // Its session request left the lease free, and it can't touch a live one.
    let session = Response::ControlSession { window_ms: 60_000 };
    let reply = controller.request(Request::StartControlSession).await;
    assert_eq!(reply.unwrap(), session);
    for (request, _) in every_request_but_stop().into_iter().filter(|(_, m)| *m) {
        assert_eq!(observer.request(request).await.unwrap(), observe_refusal());
    }
    let reply = controller.request(Request::ControlHeartbeat).await;
    assert_eq!(reply.unwrap(), session);

    let subscribed = observer.subscribe(&["/odom".into()]).await.unwrap();
    assert_eq!(subscribed.len(), 1);
    inject(&router, "/odom");
    let (topic, _) = tokio::time::timeout(Duration::from_secs(5), observer.recv_data())
        .await
        .expect("no data for the observer")
        .unwrap();
    assert_eq!(topic, "/odom");

    // Stopping is open to it, clearing is not.
    let reply = observer.request(Request::Stop).await.unwrap();
    assert!(matches!(reply, Response::StopLatched { .. }), "{reply:?}");
    let reply = observer.request(Request::ClearStop).await.unwrap();
    assert_eq!(reply, observe_refusal());
    for (request, latched) in [(Request::GetStopState, true), (Request::ClearStop, false)] {
        let reply = controller.request(request).await.unwrap();
        assert_eq!(reply, Response::StopState { latched });
    }
}

#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_config_with_only_allowed_clients_keeps_full_access() {
    use talos_common::protocol::types::Role;
    use talos_common::session::QuicProtocolClient;

    let (certs, quic, settings) = quic_credentials();
    // A file as written before `observe_clients` existed.
    let path = certs.path().join("talos-agent.toml");
    std::fs::write(
        &path,
        format!(
            "[transport.quic]\nbind_addr = \"127.0.0.1:0\"\ncert_path = {:?}\n\
             key_path = {:?}\nallowed_clients = [\"{}\"]\n",
            quic.cert_path.unwrap(),
            quic.key_path.unwrap(),
            quic.allowed_clients[0]
        ),
    )
    .unwrap();
    let quic = AgentConfig::load(&path).unwrap().transport.quic.unwrap();
    let (addr, _router) = spawn_quic_control_agent(quic).await;
    let mut client = QuicProtocolClient::connect(&addr, &settings).await.unwrap();

    let reply = client.request(Request::GetRole).await.unwrap();
    assert_eq!(reply, Response::Role(Role::Control));
    for (request, _) in every_request_but_stop() {
        let reply = client.request(request.clone()).await.unwrap();
        assert_ne!(reply, observe_refusal(), "{request:?}");
        if matches!(request, Request::SetJointPosition { .. }) {
            // Past the role, lease and limits; only the publisher is absent.
            assert_eq!(reply, Response::Error("joint publisher not ready".into()));
        }
    }
}

/// The handler looks the certificate up itself, so a client that some other
/// check let in still gets nothing without a role.
#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_client_without_a_role_is_not_served() {
    use talos_common::session::QuicProtocolClient;
    use talos_common::transport::quic::QuicTransport;

    let (_certs, quic, settings) = quic_credentials();
    let endpoint = QuicTransport::bind(&quic).await.unwrap();
    let addr = endpoint.local_addr().unwrap().to_string();
    let mut config = (*test_config_uds("unused")).clone();
    config.transport.quic = Some(talos_common::config::QuicTransportConfig {
        allowed_clients: vec![],
        ..quic
    });
    tokio::spawn(async move {
        let connection = endpoint.accept().await.unwrap().await.unwrap();
        talos_agent::server::handle_quic_client(
            connection,
            Arc::new(config),
            make_router(),
            make_joint_publisher(),
            make_graph_handle(),
            make_control(),
        )
        .await;
        endpoint.wait_idle().await;
    });
    let connected = tokio::time::timeout(
        Duration::from_secs(5),
        QuicProtocolClient::connect(&addr, &settings),
    )
    .await
    .expect("neither served nor refused");
    assert!(connected.is_err());
}

#[cfg(feature = "quic")]
#[tokio::test]
async fn uds_client_has_the_control_role() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("role.sock").to_string_lossy().into_owned();
    spawn_uds_server(test_config_uds(&path)).await;
    let mut client = UdsProtocolClient::connect(&path).await.unwrap();
    assert_eq!(
        client.request(Request::GetRole).await.unwrap(),
        Response::Role(talos_common::protocol::types::Role::Control)
    );
    for (request, _) in every_request_but_stop() {
        let reply = client.request(request.clone()).await.unwrap();
        assert_ne!(reply, observe_refusal(), "{request:?}");
    }
}
