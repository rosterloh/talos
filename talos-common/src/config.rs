use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::protocol::types::Role;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub transport: TransportSettings,
    pub subscriptions: Vec<SubscriptionConfig>,
    pub control: Option<ControlConfig>,
    /// Publishes topic health as `diagnostic_msgs/DiagnosticArray` when present.
    pub diagnostics: Option<DiagnosticsConfig>,
    pub poses: HashMap<String, HashMap<String, f64>>,
    /// Services a client may call through `talos-cli call`, keyed by service
    /// name. Nothing is callable until it is listed here, and the value names
    /// the compiled-in type the agent parses the request JSON into.
    #[serde(default)]
    pub services: HashMap<String, ServiceConfig>,
}

/// One allow-listed service: the compiled-in type to call, and whether the call
/// is allowed while the software stop is latched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// Fully-qualified compiled-in type, e.g. `std_srvs/srv/SetBool`.
    #[serde(rename = "type")]
    pub msg_type: String,
    /// Whether this service may still be called while the software stop is
    /// latched. Defaults to `false`, so service calls stop with the rest of the
    /// robot unless the operator opts one in.
    #[serde(default)]
    pub allowed_while_stopped: bool,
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
    /// The agent's certificate and private key, PEM or DER.
    pub cert_path: Option<String>,
    pub key_path: Option<String>,
    /// Certificates of the clients with [`Role::Control`].
    #[serde(default)]
    pub allowed_clients: Vec<CertFingerprint>,
    /// Certificates of the clients with [`Role::Observe`].
    #[serde(default)]
    pub observe_clients: Vec<CertFingerprint>,
    /// Accept any client, without authentication.
    #[serde(default)]
    pub insecure: bool,
}

impl Default for QuicTransportConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:4433".into(),
            cert_path: None,
            key_path: None,
            allowed_clients: Vec::new(),
            observe_clients: Vec::new(),
            insecure: false,
        }
    }
}

impl QuicTransportConfig {
    pub fn validate(&self) -> Result<(), Error> {
        let fail = |msg: &str| Err(Error::Config(format!("transport.quic: {msg}")));
        if self.cert_path.is_some() != self.key_path.is_some() {
            return fail("cert_path and key_path must be set together");
        }
        if self.insecure {
            if !self.allowed_clients.is_empty() {
                return fail("insecure = true would ignore allowed_clients; remove one of them");
            }
            if !self.observe_clients.is_empty() {
                return fail("insecure = true would ignore observe_clients; remove one of them");
            }
            return Ok(());
        }
        if self.cert_path.is_none() {
            return fail(
                "cert_path and key_path are required; create them with `talos-cli gen-cert`, \
                 or set insecure = true to accept any client",
            );
        }
        if self.allowed_clients.is_empty() && self.observe_clients.is_empty() {
            return fail(
                "allowed_clients and observe_clients are empty, so no client could connect; \
                 list each client certificate's SHA-256 fingerprint, or set insecure = true to accept any client",
            );
        }
        if let Some(both) = self
            .observe_clients
            .iter()
            .find(|c| self.allowed_clients.contains(c))
        {
            return fail(&format!(
                "{both} is in both allowed_clients and observe_clients; remove one of them"
            ));
        }
        Ok(())
    }

    /// The role of the client with this certificate; `None` if it isn't listed.
    pub fn role_of(&self, client: &CertFingerprint) -> Option<Role> {
        if self.observe_clients.contains(client) {
            Some(Role::Observe)
        } else if self.allowed_clients.contains(client) {
            Some(Role::Control)
        } else {
            None
        }
    }
}

/// SHA-256 of a DER-encoded certificate, as `openssl x509 -fingerprint -sha256` prints it.
///
/// Parses 64 hex digits, optionally colon-separated or prefixed with `sha256:`.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CertFingerprint(pub [u8; 32]);

impl FromStr for CertFingerprint {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let bad = || {
            Error::Config(format!(
                "invalid certificate fingerprint '{s}': expected a SHA-256 as 64 hex digits"
            ))
        };
        let lower = s.trim().to_ascii_lowercase();
        let hex = lower.strip_prefix("sha256:").unwrap_or(&lower);
        let digits = hex
            .chars()
            .filter(|c| *c != ':')
            .map(|c| c.to_digit(16).map(|d| d as u8))
            .collect::<Option<Vec<u8>>>()
            .ok_or_else(bad)?;
        if digits.len() != 64 {
            return Err(bad());
        }
        let mut bytes = [0; 32];
        for (byte, [hi, lo]) in bytes.iter_mut().zip(digits.as_chunks().0) {
            *byte = hi << 4 | lo;
        }
        Ok(Self(bytes))
    }
}

impl TryFrom<String> for CertFingerprint {
    type Error = Error;

    fn try_from(s: String) -> Result<Self, Error> {
        s.parse()
    }
}

impl From<CertFingerprint> for String {
    fn from(f: CertFingerprint) -> Self {
        f.to_string()
    }
}

impl fmt::Display for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sha256:")?;
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Client-side config file (`client.toml`) of the CLI and TUI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    pub quic: QuicClientSettings,
}

/// `[quic]`: how a client proves who it is, and which agents it trusts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QuicClientSettings {
    /// The client's certificate and private key, PEM or DER.
    pub cert_path: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
    /// Certificates of the agents to trust.
    pub server_fingerprints: Vec<CertFingerprint>,
    /// Accept any agent certificate.
    pub insecure: bool,
}

impl ClientConfig {
    /// `$XDG_CONFIG_HOME/talos/client.toml`, or `~/.config/talos/client.toml`.
    pub fn default_path() -> Option<PathBuf> {
        let dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))?;
        Some(dir.join("talos/client.toml"))
    }

    /// Load `path`, or the default path when `None`. Relative paths inside the
    /// file are resolved against its directory.
    pub fn load(path: Option<&Path>) -> Result<Self, Error> {
        let path = match path {
            Some(p) => p.to_path_buf(),
            None => Self::default_path().ok_or_else(|| {
                Error::Config("HOME is not set; pass the client config explicitly".into())
            })?,
        };
        let in_file = |e: String| Error::Config(format!("client config {}: {e}", path.display()));
        let contents = std::fs::read_to_string(&path).map_err(|e| {
            in_file(format!(
                "{e}; QUIC needs client credentials, see \"QUIC Client Config\" in the Talos docs"
            ))
        })?;
        let mut config: Self = toml::from_str(&contents).map_err(|e| in_file(e.to_string()))?;
        let dir = path.parent().unwrap_or(Path::new(""));
        let quic = &mut config.quic;
        for p in [&mut quic.cert_path, &mut quic.key_path]
            .into_iter()
            .flatten()
        {
            *p = dir.join(&*p);
        }
        quic.validate().map_err(|e| match e {
            Error::Config(msg) => in_file(msg),
            e => e,
        })?;
        Ok(config)
    }
}

impl QuicClientSettings {
    pub fn validate(&self) -> Result<(), Error> {
        let fail = |msg: &str| Err(Error::Config(format!("quic: {msg}")));
        if self.cert_path.is_some() != self.key_path.is_some() {
            return fail("cert_path and key_path must be set together");
        }
        let pinned = !self.server_fingerprints.is_empty();
        if self.insecure {
            if pinned {
                return fail(
                    "insecure = true would ignore server_fingerprints; remove one of them",
                );
            }
            return Ok(());
        }
        if self.cert_path.is_none() {
            return fail(
                "cert_path and key_path are required; create them with `talos-cli gen-cert`",
            );
        }
        if !pinned {
            return fail(
                "set server_fingerprints (the agent logs its own at startup), \
                 or set insecure = true to trust any agent",
            );
        }
        Ok(())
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
///
/// `TransientLocal` is `Default` with TransientLocal durability: it also receives what a
/// transient-local publisher sent before the agent started. Suitable for topics published once,
/// such as `/robot_description`. It never matches a volatile publisher.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QosProfile {
    #[default]
    Default,
    SensorData,
    TransientLocal,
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
        if let Some(quic) = &self.transport.quic {
            quic.validate()?;
        }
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
    fn subscription_with_transient_local_qos_parses_correctly() {
        let toml = r#"
            topic = "/robot_description"
            type  = "std_msgs/msg/String"
            qos   = "transient_local"
        "#;
        let sub: SubscriptionConfig = toml::from_str(toml).unwrap();
        assert!(matches!(sub.qos, QosProfile::TransientLocal));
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
    fn services_parse_and_default_to_refused_while_stopped() {
        let config: AgentConfig = toml::from_str(
            "[services.\"/reset\"]\ntype = \"std_srvs/srv/Trigger\"\n\
             [services.\"/lights\"]\ntype = \"std_srvs/srv/SetBool\"\nallowed_while_stopped = true\n",
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.services.len(), 2);
        assert_eq!(config.services["/reset"].msg_type, "std_srvs/srv/Trigger");
        assert!(!config.services["/reset"].allowed_while_stopped);
        assert!(config.services["/lights"].allowed_while_stopped);

        let config: AgentConfig = toml::from_str("").unwrap();
        assert!(config.services.is_empty());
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

    const HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    #[test]
    fn fingerprint_accepts_openssl_and_plain_forms() {
        let plain: CertFingerprint = HEX.parse().unwrap();
        assert_eq!(plain.0[1], 0x11);
        assert_eq!(plain.to_string(), format!("sha256:{HEX}"));
        let colons = HEX
            .to_uppercase()
            .as_bytes()
            .chunks(2)
            .map(|p| std::str::from_utf8(p).unwrap().to_string())
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(plain, colons.parse().unwrap());
        assert_eq!(plain, plain.to_string().parse().unwrap());
        for bad in ["", "abcd", &HEX[1..], &HEX.replace('f', "g")] {
            let err = bad.parse::<CertFingerprint>().unwrap_err().to_string();
            assert!(err.contains("64 hex digits"), "{err}");
        }
    }

    #[test]
    fn quic_requires_credentials_or_an_explicit_insecure() {
        let check = |body: &str| {
            let toml = format!("[transport.quic]\nbind_addr = \"127.0.0.1:0\"\n{body}");
            toml::from_str::<AgentConfig>(&toml)
                .map_err(|e| e.to_string())
                .and_then(|c| c.validate().map(|()| c).map_err(|e| e.to_string()))
        };
        let keys = "cert_path = \"c\"\nkey_path = \"k\"\n";
        let allow = format!("allowed_clients = [\"{HEX}\"]\n");

        // The same certificate, spelled differently.
        let observe = format!("observe_clients = [\"sha256:{}\"]\n", HEX.to_uppercase());

        let client = HEX.parse().unwrap();
        let role = |config: AgentConfig| config.transport.quic.unwrap().role_of(&client);
        assert_eq!(
            role(check(&format!("{keys}{allow}")).unwrap()),
            Some(Role::Control)
        );
        assert_eq!(
            role(check(&format!("{keys}{observe}")).unwrap()),
            Some(Role::Observe)
        );
        assert_eq!(role(check("insecure = true\n").unwrap()), None);
        check("insecure = true\n").unwrap();
        for (body, expected) in [
            (String::new(), "cert_path"),
            (allow.clone(), "cert_path"),
            (keys.to_string(), "allowed_clients"),
            ("cert_path = \"c\"\ninsecure = true\n".into(), "together"),
            (format!("{allow}insecure = true\n"), "insecure"),
            (format!("{observe}insecure = true\n"), "observe_clients"),
            (format!("{keys}{allow}{observe}"), "is in both"),
            (
                format!("{keys}allowed_clients = [\"nope\"]\n"),
                "invalid certificate fingerprint 'nope'",
            ),
        ] {
            let err = check(&body).unwrap_err();
            assert!(err.contains(expected), "{body}: {err}");
        }
    }

    #[test]
    fn client_config_resolves_paths_and_requires_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.toml");
        let load = |body: &str| {
            std::fs::write(&path, format!("[quic]\n{body}")).unwrap();
            ClientConfig::load(Some(&path)).map_err(|e| e.to_string())
        };
        let keys = "cert_path = \"cert.pem\"\nkey_path = \"/abs/key.pem\"\n";
        let pin = format!("server_fingerprints = [\"{HEX}\"]\n");

        let quic = load(&format!("{keys}{pin}")).unwrap().quic;
        assert_eq!(quic.cert_path.unwrap(), dir.path().join("cert.pem"));
        assert_eq!(quic.key_path.unwrap(), Path::new("/abs/key.pem"));
        load("insecure = true\n").unwrap();
        for (body, expected) in [
            (String::new(), "cert_path"),
            (pin.clone(), "cert_path"),
            (keys.to_string(), "server_fingerprints"),
            // An unknown key must not stand in for a pin.
            (
                format!("{keys}server_ca_path = \"ca.pem\"\n"),
                "server_fingerprints",
            ),
            (format!("{pin}insecure = true\n"), "insecure"),
            (
                format!("{keys}server_fingerprints = [\"nope\"]\n"),
                "invalid certificate fingerprint 'nope'",
            ),
        ] {
            let err = load(&body).unwrap_err();
            assert!(err.contains(expected), "{body}: {err}");
            assert!(err.contains("client.toml"), "{err}");
        }

        let err = ClientConfig::load(Some(&dir.path().join("absent.toml"))).unwrap_err();
        assert!(err.to_string().contains("absent.toml"), "{err}");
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
