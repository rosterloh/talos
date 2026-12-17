use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Error;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub transport: TransportSettings,
    pub subscriptions: Vec<SubscriptionConfig>,
    pub control: Option<ControlConfig>,
    /// Publishes topic health as `diagnostic_msgs/DiagnosticArray` when present.
    pub diagnostics: Option<DiagnosticsConfig>,
    pub poses: HashMap<String, HashMap<String, f64>>,
}

/// Top-level transport settings. Both `uds` and `quic` are optional; at least one should be
/// configured for the agent to accept connections. Defaults to UDS-only on the default socket
/// path when the config file is absent (via `AgentConfig::default()`).
///
/// Note: **no** `#[serde(default)]` here — individual `Option<T>` fields already default to
/// `None` when absent from the TOML.  Adding `#[serde(default)]` on the struct would cause
/// absent fields to use `TransportSettings::default()` (which enables UDS), overriding the
/// intent of a `[transport.quic]`-only config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportSettings {
    pub uds: Option<UdsTransportConfig>,
    pub quic: Option<QuicTransportConfig>,
}

impl Default for TransportSettings {
    fn default() -> Self {
        Self {
            uds: Some(UdsTransportConfig::default()),
            quic: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UdsTransportConfig {
    pub socket_path: String,
}

impl Default for UdsTransportConfig {
    fn default() -> Self {
        Self {
            socket_path: "/tmp/talos.sock".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuicTransportConfig {
    pub bind_addr: String,
    pub cert_path: Option<String>,
    pub key_path: Option<String>,
}

impl Default for QuicTransportConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:4433".into(),
            cert_path: None,
            key_path: None,
        }
    }
}

/// QoS profile for a subscription.
///
/// `Default` uses the rclrs default QoS profile (Reliable reliability, Volatile durability,
/// KeepLast history). The exact depth is inherited from the rclrs/rmw default and is not
/// enforced explicitly here. Suitable for infrequent or control topics.
///
/// `SensorData` maps to `QOS_PROFILE_SENSOR_DATA`: BestEffort reliability, Volatile durability,
/// KeepLast history with depth 5. Suitable for high-rate sensor topics (laser, IMU, etc.)
/// where occasional message loss is acceptable and low latency matters.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QosProfile {
    #[default]
    Default,
    SensorData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionConfig {
    pub topic: String,
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default)]
    pub qos: QosProfile,
    /// Expected publish rate; enables the rate health check in topic stats.
    #[serde(default)]
    pub expected_hz: Option<f64>,
    /// Allowed deviation from `expected_hz`, in percent. Defaults to 10.
    #[serde(default)]
    pub rate_tolerance_pct: Option<f64>,
    /// Largest allowed gap between two messages, in milliseconds. Needs `expected_hz`.
    #[serde(default)]
    pub max_gap_ms: Option<u64>,
}

/// `[diagnostics]`: publish the status of every rate-checked topic on `/diagnostics`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnosticsConfig {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlConfig {
    pub method: ControlMethod,
    pub topic: String,
    #[serde(rename = "type")]
    pub msg_type: String,
    /// A control session expires when its client sends no heartbeat for this long.
    #[serde(default = "default_heartbeat_window_ms")]
    pub heartbeat_window_ms: u64,
    /// `sensor_msgs/msg/JointState` topic whose latest positions the agent
    /// publishes as a hold when a control session ends. Must be subscribed.
    #[serde(default = "default_state_topic")]
    pub state_topic: String,
}

fn default_state_topic() -> String {
    "/joint_states".into()
}

/// Short, so a dead client stops commanding quickly; clients heartbeat several times per window.
pub const DEFAULT_HEARTBEAT_WINDOW_MS: u64 = 1000;

fn default_heartbeat_window_ms() -> u64 {
    DEFAULT_HEARTBEAT_WINDOW_MS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ControlMethod {
    Topic,
    Action,
}

impl AgentConfig {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let contents = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("failed to read config file: {e}")))?;
        let config: AgentConfig = toml::from_str(&contents)
            .map_err(|e| Error::Config(format!("failed to parse config: {e}")))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), Error> {
        if let Some(control) = &self.control {
            if control.heartbeat_window_ms == 0 {
                return Err(Error::Config(
                    "control.heartbeat_window_ms must be positive".into(),
                ));
            }
            if !self.subscriptions.iter().any(|s| {
                s.topic == control.state_topic && s.msg_type == "sensor_msgs/msg/JointState"
            }) {
                return Err(Error::Config(format!(
                    "control.state_topic {} must be a [[subscriptions]] entry of type sensor_msgs/msg/JointState",
                    control.state_topic
                )));
            }
        }
        for sub in &self.subscriptions {
            if sub
                .expected_hz
                .is_some_and(|hz| !(hz > 0.0 && hz.is_finite()))
            {
                return Err(Error::Config(format!(
                    "{}: expected_hz must be a positive number",
                    sub.topic
                )));
            }
            if sub
                .rate_tolerance_pct
                .is_some_and(|t| !(t >= 0.0 && t.is_finite()))
            {
                return Err(Error::Config(format!(
                    "{}: rate_tolerance_pct must be zero or positive",
                    sub.topic
                )));
            }
            if sub.max_gap_ms == Some(0) {
                return Err(Error::Config(format!(
                    "{}: max_gap_ms must be positive",
                    sub.topic
                )));
            }
            if sub.max_gap_ms.is_some() && sub.expected_hz.is_none() {
                return Err(Error::Config(format!(
                    "{}: max_gap_ms needs expected_hz",
                    sub.topic
                )));
            }
        }
        Ok(())
    }

    pub fn load_or_default(path: Option<&Path>) -> Result<Self, Error> {
        match path {
            Some(p) => Self::load(p),
            None => {
                let default_path = Path::new("talos-agent.toml");
                if default_path.exists() {
                    Self::load(default_path)
                } else {
                    Ok(Self::default())
                }
            }
        }
    }

    /// Returns the UDS socket path if UDS transport is configured.
    pub fn uds_socket_path(&self) -> Option<&str> {
        self.transport.uds.as_ref().map(|u| u.socket_path.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_without_qos_defaults_to_default_profile() {
        let toml = r#"
            topic = "/scan"
            type  = "sensor_msgs/msg/LaserScan"
        "#;
        let sub: SubscriptionConfig = toml::from_str(toml).unwrap();
        assert!(matches!(sub.qos, QosProfile::Default));
    }

    #[test]
    fn subscription_with_sensor_data_qos_parses_correctly() {
        let toml = r#"
            topic = "/scan"
            type  = "sensor_msgs/msg/LaserScan"
            qos   = "sensor_data"
        "#;
        let sub: SubscriptionConfig = toml::from_str(toml).unwrap();
        assert!(matches!(sub.qos, QosProfile::SensorData));
    }

    #[test]
    fn heartbeat_window_defaults_and_rejects_zero() {
        let control = "[[subscriptions]]\ntopic = \"/joint_states\"\ntype = \"sensor_msgs/msg/JointState\"\n\
                       [control]\nmethod = \"topic\"\ntopic = \"/cmd\"\ntype = \"t\"\n";
        let config: AgentConfig = toml::from_str(control).unwrap();
        config.validate().unwrap();
        let parsed = config.control.unwrap();
        assert_eq!(parsed.heartbeat_window_ms, DEFAULT_HEARTBEAT_WINDOW_MS);
        assert_eq!(parsed.state_topic, "/joint_states");

        let config: AgentConfig =
            toml::from_str(&format!("{control}heartbeat_window_ms = 0\n")).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn control_state_topic_must_be_subscribed() {
        let config: AgentConfig = toml::from_str(
            "[control]\nmethod = \"topic\"\ntopic = \"/cmd\"\ntype = \"t\"\nstate_topic = \"/js\"\n",
        )
        .unwrap();
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("/js"), "{err}");
    }

    #[test]
    fn non_positive_expected_hz_is_rejected() {
        let config: AgentConfig = toml::from_str(
            "[[subscriptions]]\ntopic = \"/scan\"\ntype = \"t\"\nexpected_hz = 0.0\n",
        )
        .unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn max_gap_ms_parses_and_is_validated() {
        let sub = "[[subscriptions]]\ntopic = \"/scan\"\ntype = \"t\"\n";
        let config: AgentConfig =
            toml::from_str(&format!("{sub}expected_hz = 10.0\nmax_gap_ms = 250\n")).unwrap();
        config.validate().unwrap();
        assert_eq!(config.subscriptions[0].max_gap_ms, Some(250));

        let config: AgentConfig = toml::from_str(sub).unwrap();
        assert_eq!(config.subscriptions[0].max_gap_ms, None);

        for bad in ["expected_hz = 10.0\nmax_gap_ms = 0\n", "max_gap_ms = 250\n"] {
            let config: AgentConfig = toml::from_str(&format!("{sub}{bad}")).unwrap();
            assert!(config.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn diagnostics_is_opt_in() {
        let config: AgentConfig = toml::from_str("").unwrap();
        assert!(config.diagnostics.is_none());
        let config: AgentConfig = toml::from_str("[diagnostics]\n").unwrap();
        assert!(config.diagnostics.is_some());
    }

    #[test]
    fn subscription_with_unknown_qos_returns_error() {
        let toml = r#"
            topic = "/scan"
            type  = "sensor_msgs/msg/LaserScan"
            qos   = "best_effort"
        "#;
        assert!(toml::from_str::<SubscriptionConfig>(toml).is_err());
    }
}
