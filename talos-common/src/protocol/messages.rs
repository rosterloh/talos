use serde::{Deserialize, Serialize};

use super::params::{ParamInfo, ParamValue};
use super::types::{
    DynValue, EndpointInfo, NodeInfo, PoseInfo, Role, Timestamp, TopicInfo, TopicStats, TopicSub,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    ListTopics,
    ListNodes,
    ListPoses,
    /// Take the joint-control lease for this connection. `SetJointPosition` and
    /// `ExecutePose` are refused without it, and while another client holds it.
    StartControlSession,
    /// Renew this connection's control lease. Missing the heartbeat window ends
    /// the lease and makes the agent hold the joints where they are.
    ControlHeartbeat,
    SetJointPosition {
        joint: String,
        position: f64,
    },
    ExecutePose {
        name: String,
    },
    Subscribe {
        topics: Vec<String>,
    },
    Unsubscribe {
        topics: Vec<String>,
    },
    /// List all parameters of a node (names with their current values).
    ListParameters {
        node: String,
    },
    /// Get the current values of specific parameters of a node.
    GetParameters {
        node: String,
        names: Vec<String>,
    },
    /// Set a single parameter value on a node.
    SetParameter {
        node: String,
        name: String,
        value: ParamValue,
    },
    /// Agent-side rate/bandwidth/latency for every bridged topic.
    GetTopicStats,
    /// Publishers and subscriptions on `topic`, with their QoS.
    GetTopicEndpoints {
        topic: String,
    },
    /// Level of a node's logger; an empty `logger` means the node's own logger.
    GetLoggerLevel {
        node: String,
        logger: String,
    },
    /// Set the level of a node's logger; an empty `logger` means the node's own logger.
    SetLoggerLevel {
        node: String,
        logger: String,
        level: u32,
    },
    /// Latch the software stop: end any control lease, hold the joints and
    /// refuse joint commands until `ClearStop`. Needs no lease. Not an e-stop.
    Stop,
    /// Clear the software stop. Causes no motion and restores no lease.
    ClearStop,
    /// Whether the software stop is latched.
    GetStopState,
    /// This connection's role. The agent refuses requests above it.
    GetRole,
    /// Call an allow-listed service. `request` is the JSON the agent parses into
    /// the service's compiled-in request type; see `[services]` in the config.
    CallService {
        service: String,
        request: String,
    },
}

impl Request {
    /// The role a client needs to send this. Keep the match free of wildcards,
    /// so that a new request doesn't compile until it has a role.
    pub fn required_role(&self) -> Role {
        match self {
            Self::ListTopics
            | Self::ListNodes
            | Self::ListPoses
            | Self::Subscribe { .. }
            | Self::Unsubscribe { .. }
            | Self::ListParameters { .. }
            | Self::GetParameters { .. }
            | Self::GetTopicStats
            | Self::GetTopicEndpoints { .. }
            | Self::GetLoggerLevel { .. }
            | Self::GetStopState
            | Self::GetRole
            // Stopping is open to every client; making motion possible again isn't.
            | Self::Stop => Role::Observe,
            Self::StartControlSession
            | Self::ControlHeartbeat
            | Self::SetJointPosition { .. }
            | Self::ExecutePose { .. }
            | Self::SetParameter { .. }
            | Self::SetLoggerLevel { .. }
            | Self::ClearStop
            | Self::CallService { .. } => Role::Control,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    TopicList(Vec<TopicInfo>),
    NodeList(Vec<NodeInfo>),
    TopicData {
        topic: String,
        type_name: String,
        stamp: Timestamp,
        data: DynValue,
    },
    PoseList(Vec<PoseInfo>),
    Subscribed {
        topics: Vec<TopicSub>,
    },
    Unsubscribed {
        topics: Vec<String>,
    },
    /// Parameter names with values, for both `ListParameters` and `GetParameters`.
    Parameters {
        node: String,
        parameters: Vec<ParamInfo>,
    },
    /// Result of a `SetParameter` request.
    ParameterSet {
        node: String,
        name: String,
        successful: bool,
        reason: String,
    },
    /// Reply to `StartControlSession` and `ControlHeartbeat`: the lease is live,
    /// and lapses unless renewed within `window_ms`.
    ControlSession {
        window_ms: u64,
    },
    Ok(String),
    Error(String),
    /// Reply to `GetTopicStats`.
    TopicStats(Vec<TopicStats>),
    /// Reply to `GetTopicEndpoints`.
    TopicEndpoints {
        topic: String,
        publishers: Vec<EndpointInfo>,
        subscribers: Vec<EndpointInfo>,
    },
    /// Reply to `GetLoggerLevel`, with the resolved logger name.
    LoggerLevel {
        node: String,
        logger: String,
        level: u32,
    },
    /// Reply to `SetLoggerLevel`.
    LoggerLevelSet {
        node: String,
        logger: String,
        successful: bool,
        reason: String,
    },
    /// Reply to `Stop`: joint commands are now refused. This says what the agent
    /// did, not that the robot stopped.
    StopLatched {
        hold_published: bool,
        /// The hold's outcome, or why it was not published.
        detail: String,
    },
    /// Reply to `ClearStop` and `GetStopState`.
    StopState {
        latched: bool,
    },
    /// Reply to `GetRole`.
    Role(Role),
    /// Reply to `CallService`: the service response as a `DynValue` tree.
    ServiceResult {
        result: DynValue,
    },
}
