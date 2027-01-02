use super::messages::{Request, Response};
use super::params::{ParamDescriptor, ParamInfo, ParamRange, ParamValue};
use super::types::{
    Durability, EndpointInfo, History, QosInfo, Reliability, logger_level_name, parse_logger_level,
};
use super::types::{
    DynValue, JointInfo, JointLimits, JointType, NodeInfo, PoseInfo, Role, StreamHeader, Timestamp,
    TopicFrame, TopicInfo, TopicStats, TopicSub,
};

fn round_trip_request(req: &Request) {
    let bytes = super::codec::to_vec(req).expect("serialize request");
    let decoded: Request = super::codec::from_slice(&bytes).expect("deserialize request");
    assert_eq!(req, &decoded);
}

fn round_trip_response(resp: &Response) {
    let bytes = super::codec::to_vec(resp).expect("serialize response");
    let decoded: Response = super::codec::from_slice(&bytes).expect("deserialize response");
    assert_eq!(resp, &decoded);
}

#[test]
fn request_list_topics() {
    round_trip_request(&Request::ListTopics);
}

#[test]
fn request_list_nodes() {
    round_trip_request(&Request::ListNodes);
}

#[test]
fn request_list_poses() {
    round_trip_request(&Request::ListPoses);
}

#[test]
fn control_session_messages() {
    round_trip_request(&Request::StartControlSession);
    round_trip_request(&Request::ControlHeartbeat);
    round_trip_response(&Response::ControlSession { window_ms: 1000 });
}

#[test]
fn stop_messages() {
    round_trip_request(&Request::Stop);
    round_trip_request(&Request::ClearStop);
    round_trip_request(&Request::GetStopState);
    round_trip_response(&Response::StopLatched {
        hold_published: false,
        detail: "hold NOT published: joint state stale".into(),
    });
    round_trip_response(&Response::StopState { latched: true });
}

#[test]
fn role_messages() {
    round_trip_request(&Request::GetRole);
    round_trip_response(&Response::Role(Role::Observe));
    round_trip_response(&Response::Role(Role::Control));
}

#[test]
fn service_call_messages() {
    round_trip_request(&Request::CallService {
        service: "/reset".into(),
        request: r#"{"data": true}"#.into(),
    });
    round_trip_response(&Response::ServiceResult {
        result: DynValue::Struct {
            type_name: "std_srvs/srv/SetBool_Response".into(),
            fields: vec![
                ("success".into(), DynValue::Bool(true)),
                ("message".into(), DynValue::String("ok".into())),
            ],
        },
    });
}

#[test]
fn request_set_joint_position() {
    round_trip_request(&Request::SetJointPosition {
        joint: "shoulder_pan".into(),
        position: 1.57,
    });
}

#[test]
fn request_execute_pose() {
    round_trip_request(&Request::ExecutePose {
        name: "home".into(),
    });
}

#[test]
fn response_topic_list() {
    round_trip_response(&Response::TopicList(vec![TopicInfo {
        name: "/odom".into(),
        type_name: "nav_msgs/msg/Odometry".into(),
        publisher_count: 1,
        subscriber_count: 2,
    }]));
}

#[test]
fn response_node_list() {
    round_trip_response(&Response::NodeList(vec![NodeInfo {
        name: "robot_state_publisher".into(),
        namespace: "/".into(),
        publishers: vec!["/tf".into()],
        subscribers: vec!["/joint_states".into()],
        services: vec!["/get_parameters".into()],
    }]));
}

#[test]
fn response_topic_data_with_nested_struct() {
    let data = DynValue::Struct {
        type_name: "Twist".into(),
        fields: vec![
            (
                "linear".into(),
                DynValue::Struct {
                    type_name: "Vector3".into(),
                    fields: vec![
                        ("x".into(), DynValue::F64(1.0)),
                        ("y".into(), DynValue::F64(0.0)),
                        ("z".into(), DynValue::F64(0.0)),
                    ],
                },
            ),
            (
                "angular".into(),
                DynValue::Struct {
                    type_name: "Vector3".into(),
                    fields: vec![
                        ("x".into(), DynValue::F64(0.0)),
                        ("y".into(), DynValue::F64(0.0)),
                        ("z".into(), DynValue::F64(0.1)),
                    ],
                },
            ),
        ],
    };
    round_trip_response(&Response::TopicData {
        topic: "/cmd_vel".into(),
        type_name: "geometry_msgs/msg/Twist".into(),
        stamp: Timestamp {
            sec: 1000,
            nanosec: 500,
        },
        data,
    });
}

#[test]
fn response_topic_data_with_arrays() {
    let data = DynValue::Struct {
        type_name: "JointState".into(),
        fields: vec![
            (
                "name".into(),
                DynValue::Array(vec![
                    DynValue::String("joint1".into()),
                    DynValue::String("joint2".into()),
                ]),
            ),
            (
                "position".into(),
                DynValue::Array(vec![DynValue::F64(1.0), DynValue::F64(2.0)]),
            ),
        ],
    };
    round_trip_response(&Response::TopicData {
        topic: "/joint_states".into(),
        type_name: "sensor_msgs/msg/JointState".into(),
        stamp: Timestamp {
            sec: 42,
            nanosec: 0,
        },
        data,
    });
}

#[test]
fn response_pose_list() {
    round_trip_response(&Response::PoseList(vec![PoseInfo {
        name: "home".into(),
        positions: vec![("shoulder_pan".into(), 0.0), ("elbow".into(), 1.57)],
    }]));
}

#[test]
fn response_error() {
    round_trip_response(&Response::Error("something went wrong".into()));
}

#[test]
fn response_ok() {
    round_trip_response(&Response::Ok("done".into()));
}

#[test]
fn request_subscribe() {
    round_trip_request(&Request::Subscribe {
        topics: vec!["/odom".into(), "/joint_states".into()],
    });
}

#[test]
fn request_unsubscribe() {
    round_trip_request(&Request::Unsubscribe {
        topics: vec!["/odom".into()],
    });
}

#[test]
fn response_subscribed() {
    round_trip_response(&Response::Subscribed {
        topics: vec![
            TopicSub {
                topic: "/odom".into(),
                type_name: "nav_msgs/msg/Odometry".into(),
            },
            TopicSub {
                topic: "/joint_states".into(),
                type_name: "sensor_msgs/msg/JointState".into(),
            },
        ],
    });
}

#[test]
fn response_unsubscribed() {
    round_trip_response(&Response::Unsubscribed {
        topics: vec!["/odom".into()],
    });
}

#[test]
fn topic_frame_round_trip() {
    let frame = TopicFrame {
        stamp: Timestamp {
            sec: 100,
            nanosec: 500_000,
        },
        data: DynValue::Struct {
            type_name: "Point".into(),
            fields: vec![
                ("x".into(), DynValue::F64(1.0)),
                ("y".into(), DynValue::F64(2.0)),
            ],
        },
    };
    let bytes = super::codec::to_vec(&frame).expect("serialize");
    let decoded: TopicFrame = super::codec::from_slice(&bytes).expect("deserialize");
    assert_eq!(frame, decoded);
}

#[test]
fn stream_header_round_trip() {
    let header = StreamHeader {
        topic: "/odom".into(),
        type_name: "nav_msgs/msg/Odometry".into(),
    };
    let bytes = super::codec::to_vec(&header).expect("serialize");
    let decoded: StreamHeader = super::codec::from_slice(&bytes).expect("deserialize");
    assert_eq!(header, decoded);
}

#[test]
fn topic_sub_round_trip() {
    let ts = TopicSub {
        topic: "/cmd_vel".into(),
        type_name: "geometry_msgs/msg/Twist".into(),
    };
    let bytes = super::codec::to_vec(&ts).expect("serialize");
    let decoded: TopicSub = super::codec::from_slice(&bytes).expect("deserialize");
    assert_eq!(ts, decoded);
}

#[test]
fn dynvalue_all_primitives() {
    let values = vec![
        DynValue::Bool(true),
        DynValue::I8(-1),
        DynValue::I16(-256),
        DynValue::I32(-65536),
        DynValue::I64(-1_000_000),
        DynValue::U8(255),
        DynValue::U16(65535),
        DynValue::U32(4_294_967_295),
        DynValue::U64(u64::MAX),
        DynValue::F32(std::f32::consts::PI),
        DynValue::F64(std::f64::consts::PI),
        DynValue::String("hello".into()),
        DynValue::Bytes(vec![0xDE, 0xAD, 0xBE, 0xEF]),
    ];
    for val in &values {
        let bytes = super::codec::to_vec(val).expect("serialize");
        let decoded: DynValue = super::codec::from_slice(&bytes).expect("deserialize");
        assert_eq!(val, &decoded);
    }
}

#[test]
fn joint_info_round_trip() {
    let info = JointInfo {
        name: "shoulder_pan".into(),
        joint_type: JointType::Revolute,
        parent_link: "base_link".into(),
        child_link: "shoulder_link".into(),
        limits: Some(JointLimits {
            lower: -std::f64::consts::PI,
            upper: std::f64::consts::PI,
            effort: 100.0,
            velocity: 1.0,
        }),
    };
    let bytes = super::codec::to_vec(&info).expect("serialize");
    let decoded: JointInfo = super::codec::from_slice(&bytes).expect("deserialize");
    assert_eq!(info, decoded);
}

#[test]
fn request_list_parameters() {
    round_trip_request(&Request::ListParameters {
        node: "/talos_agent".into(),
    });
}

#[test]
fn request_get_parameters() {
    round_trip_request(&Request::GetParameters {
        node: "/talos_agent".into(),
        names: vec!["use_sim_time".into(), "rate".into()],
    });
}

#[test]
fn request_set_parameter() {
    round_trip_request(&Request::SetParameter {
        node: "/talos_agent".into(),
        name: "rate".into(),
        value: ParamValue::Double(50.0),
    });
}

#[test]
fn response_parameters() {
    round_trip_response(&Response::Parameters {
        node: "/talos_agent".into(),
        parameters: vec![
            ParamInfo {
                name: "use_sim_time".into(),
                value: ParamValue::Bool(false),
                descriptor: Default::default(),
            },
            ParamInfo {
                name: "rate".into(),
                value: ParamValue::Double(50.0),
                descriptor: ParamDescriptor {
                    description: "loop rate".into(),
                    additional_constraints: String::new(),
                    read_only: true,
                    range: Some(ParamRange::Double {
                        from: 1.0,
                        to: 100.0,
                        step: 0.0,
                    }),
                },
            },
            ParamInfo {
                name: "frames".into(),
                value: ParamValue::StringArray(vec!["base".into(), "tool".into()]),
                descriptor: Default::default(),
            },
        ],
    });
}

#[test]
fn response_parameter_set() {
    round_trip_response(&Response::ParameterSet {
        node: "/talos_agent".into(),
        name: "rate".into(),
        successful: true,
        reason: String::new(),
    });
}

#[test]
fn topic_stats_round_trip() {
    round_trip_request(&Request::GetTopicStats);
    round_trip_response(&Response::TopicStats(vec![TopicStats {
        topic: "/scan".into(),
        rate_hz: 10.0,
        bandwidth_bps: 2048.0,
        latency_ms: Some(3.5),
        expected_hz: None,
        status: None,
        dropped: 0,
    }]));
}

fn qos(reliability: Reliability, durability: Durability, deadline_ms: Option<f64>) -> QosInfo {
    QosInfo {
        reliability,
        durability,
        history: History::KeepLast { depth: 10 },
        deadline_ms,
    }
}

#[test]
fn topic_endpoints_round_trip() {
    round_trip_request(&Request::GetTopicEndpoints {
        topic: "/scan".into(),
    });
    round_trip_response(&Response::TopicEndpoints {
        topic: "/scan".into(),
        publishers: vec![EndpointInfo {
            node_name: "lidar".into(),
            node_namespace: "/".into(),
            topic_type: "sensor_msgs/msg/LaserScan".into(),
            qos: qos(Reliability::BestEffort, Durability::Volatile, None),
        }],
        subscribers: vec![],
    });
}

#[test]
fn qos_incompatibilities_follow_ros_rules() {
    use Durability::*;
    use Reliability::*;
    let incompatible = |p: QosInfo, s: QosInfo| p.incompatibility_with(&s).is_some();
    assert!(incompatible(
        qos(BestEffort, Volatile, None),
        qos(Reliable, Volatile, None)
    ));
    assert!(!incompatible(
        qos(Reliable, Volatile, None),
        qos(BestEffort, Volatile, None)
    ));
    assert!(incompatible(
        qos(Reliable, Volatile, None),
        qos(Reliable, TransientLocal, None)
    ));
    assert!(!incompatible(
        qos(Reliable, TransientLocal, None),
        qos(Reliable, Volatile, None)
    ));
    // Deadline: the publisher must promise at least as often as requested.
    assert!(incompatible(
        qos(Reliable, Volatile, None),
        qos(Reliable, Volatile, Some(100.0))
    ));
    assert!(incompatible(
        qos(Reliable, Volatile, Some(200.0)),
        qos(Reliable, Volatile, Some(100.0))
    ));
    assert!(!incompatible(
        qos(Reliable, Volatile, Some(50.0)),
        qos(Reliable, Volatile, Some(100.0))
    ));
    // Policies left to the RMW can't be judged.
    assert!(!incompatible(
        qos(Reliability::SystemDefault, Durability::SystemDefault, None),
        qos(Reliable, TransientLocal, None)
    ));
}

#[test]
fn qos_display_is_compact() {
    let mut q = qos(Reliability::BestEffort, Durability::TransientLocal, None);
    assert_eq!(q.to_string(), "best_effort transient_local keep_last(10)");
    q.reliability = Reliability::SystemDefault;
    q.durability = Durability::BestAvailable;
    q.history = History::KeepAll;
    q.deadline_ms = Some(100.0);
    assert_eq!(
        q.to_string(),
        "default best_available keep_all deadline 100ms"
    );
    q.reliability = Reliability::BestAvailable;
    q.durability = Durability::SystemDefault;
    q.history = History::SystemDefault { depth: 3 };
    q.deadline_ms = None;
    assert_eq!(q.to_string(), "best_available default default(3)");
}

#[test]
fn logger_level_round_trip() {
    round_trip_request(&Request::GetLoggerLevel {
        node: "/talos_agent".into(),
        logger: String::new(),
    });
    round_trip_request(&Request::SetLoggerLevel {
        node: "/talos_agent".into(),
        logger: "rclcpp".into(),
        level: 10,
    });
    round_trip_response(&Response::LoggerLevel {
        node: "/talos_agent".into(),
        logger: "talos_agent".into(),
        level: 20,
    });
    round_trip_response(&Response::LoggerLevelSet {
        node: "/talos_agent".into(),
        logger: "talos_agent".into(),
        successful: false,
        reason: "bad level".into(),
    });
}

#[test]
fn logger_level_names() {
    assert_eq!(logger_level_name(0), Some("UNSET"));
    assert_eq!(logger_level_name(30), Some("WARN"));
    assert_eq!(logger_level_name(15), None);
    assert_eq!(parse_logger_level("debug"), Some(10));
    assert_eq!(parse_logger_level(" Warning "), Some(30));
    assert_eq!(parse_logger_level("FATAL"), Some(50));
    assert_eq!(parse_logger_level("verbose"), None);
}

fn joint_state() -> DynValue {
    DynValue::Struct {
        type_name: "sensor_msgs/msg/JointState".into(),
        fields: vec![
            (
                "header".into(),
                DynValue::Struct {
                    type_name: "std_msgs/msg/Header".into(),
                    fields: vec![("frame_id".into(), DynValue::String("base".into()))],
                },
            ),
            (
                "position".into(),
                DynValue::Array(vec![DynValue::F64(0.5), DynValue::F64(1.5)]),
            ),
        ],
    }
}

#[test]
fn get_walks_struct_fields_and_array_indices() {
    let v = joint_state();
    let frame = v.get("header").and_then(|h| h.get("frame_id"));
    assert_eq!(frame.and_then(DynValue::as_str), Some("base"));
    assert_eq!(v.get(String::from("header")), v.get("header"));
    let position = v.get("position").unwrap();
    assert_eq!(position.get(1).and_then(DynValue::as_f64), Some(1.5));
    assert_eq!(position.as_array().map(<[_]>::len), Some(2));
}

#[test]
fn get_misses_return_none() {
    let v = joint_state();
    assert_eq!(v.get("missing"), None);
    assert_eq!(v.get("position").unwrap().get(2), None);
    // Wrong key kind for the container.
    assert_eq!(v.get(0), None);
    assert_eq!(v.get("position").unwrap().get("x"), None);
    assert_eq!(DynValue::I32(1).get("x"), None);
}

#[test]
fn scalar_accessors_match_only_their_own_width() {
    assert_eq!(DynValue::Bool(true).as_bool(), Some(true));
    assert_eq!(DynValue::I8(-1).as_i8(), Some(-1));
    assert_eq!(DynValue::I16(-2).as_i16(), Some(-2));
    assert_eq!(DynValue::I32(-3).as_i32(), Some(-3));
    assert_eq!(DynValue::I64(-4).as_i64(), Some(-4));
    assert_eq!(DynValue::U8(1).as_u8(), Some(1));
    assert_eq!(DynValue::U16(2).as_u16(), Some(2));
    assert_eq!(DynValue::U32(3).as_u32(), Some(3));
    assert_eq!(DynValue::U64(4).as_u64(), Some(4));
    assert_eq!(DynValue::F32(0.5).as_f32(), Some(0.5));
    assert_eq!(DynValue::F64(0.25).as_f64(), Some(0.25));
    assert_eq!(DynValue::String("s".into()).as_str(), Some("s"));
    assert_eq!(DynValue::Bytes(vec![7]).as_bytes(), Some(&[7u8][..]));

    // No coercion between widths, signedness or int/float.
    assert_eq!(DynValue::I32(1).as_i16(), None);
    assert_eq!(DynValue::I32(1).as_i64(), None);
    assert_eq!(DynValue::I32(1).as_u32(), None);
    assert_eq!(DynValue::U8(1).as_u16(), None);
    assert_eq!(DynValue::F32(1.0).as_f64(), None);
    assert_eq!(DynValue::F64(1.0).as_f32(), None);
    assert_eq!(DynValue::I64(1).as_f64(), None);
    assert_eq!(DynValue::U8(1).as_bool(), None);
    assert_eq!(DynValue::Bytes(vec![]).as_str(), None);
    assert_eq!(DynValue::Bytes(vec![]).as_array(), None);
    assert_eq!(DynValue::String("s".into()).as_bytes(), None);
}

#[test]
fn is_number_covers_every_width_but_not_bool() {
    let numbers = [
        DynValue::I8(0),
        DynValue::I16(0),
        DynValue::I32(0),
        DynValue::I64(0),
        DynValue::U8(0),
        DynValue::U16(0),
        DynValue::U32(0),
        DynValue::U64(0),
        DynValue::F32(0.0),
        DynValue::F64(0.0),
    ];
    assert!(numbers.iter().all(DynValue::is_number));
    assert!(!DynValue::Bool(false).is_number());
    assert!(!DynValue::String("1".into()).is_number());
    assert!(!DynValue::Array(vec![DynValue::I8(0)]).is_number());
}
