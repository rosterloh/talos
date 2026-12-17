//! Topic health published as `diagnostic_msgs/DiagnosticArray` on `/diagnostics`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ros_env::builtin_interfaces::msg::Time;
use ros_env::diagnostic_msgs::msg::{DiagnosticArray, DiagnosticStatus, KeyValue};
use ros_env::std_msgs::msg::Header;
use talos_common::protocol::types::TopicStatus;
use tokio::sync::Mutex;
use tracing::warn;

use crate::router::TopicHealth;

pub const TOPIC: &str = "/diagnostics";

/// Filled in by the bridge when `[diagnostics]` is configured.
pub type DiagnosticsPublisher = Arc<Mutex<Option<rclrs::Publisher<DiagnosticArray>>>>;

pub fn level(status: TopicStatus) -> u8 {
    match status {
        TopicStatus::Ok => DiagnosticStatus::OK,
        TopicStatus::OutOfRange => DiagnosticStatus::WARN,
        TopicStatus::Stale => DiagnosticStatus::STALE,
    }
}

pub fn diagnostic_status(health: &TopicHealth) -> DiagnosticStatus {
    let mut values = vec![
        key_value("rate_hz", format!("{:.2}", health.rate_hz)),
        key_value("expected_hz", health.expected_hz.to_string()),
    ];
    if let Some(max) = health.max_gap_ms {
        values.push(key_value("gap_ms", format!("{:.1}", health.gap_ms)));
        values.push(key_value("max_gap_ms", max.to_string()));
    }
    DiagnosticStatus {
        level: level(health.status),
        name: format!("talos_agent: {}", health.topic),
        message: health.status.label().into(),
        hardware_id: String::new(),
        values,
    }
}

pub fn diagnostic_array(health: &[TopicHealth], now: SystemTime) -> DiagnosticArray {
    let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    DiagnosticArray {
        // shortcut: wall clock, like topic latency; wrong under use_sim_time, use the node clock if that matters.
        header: Header {
            stamp: Time {
                sec: since_epoch.as_secs() as i32,
                nanosec: since_epoch.subsec_nanos(),
            },
            frame_id: String::new(),
        },
        status: health.iter().map(diagnostic_status).collect(),
    }
}

/// Publish `health` if the diagnostics publisher exists.
pub async fn publish(publisher: &DiagnosticsPublisher, health: &[TopicHealth]) {
    if let Some(p) = publisher.lock().await.as_ref()
        && let Err(e) = p.publish(diagnostic_array(health, SystemTime::now()))
    {
        warn!("diagnostics not published: {e}");
    }
}

fn key_value(key: &str, value: String) -> KeyValue {
    KeyValue {
        key: key.into(),
        value,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn health(status: TopicStatus, max_gap_ms: Option<u64>) -> TopicHealth {
        TopicHealth {
            topic: "/scan".into(),
            status,
            rate_hz: 9.5,
            expected_hz: 10.0,
            gap_ms: 400.0,
            max_gap_ms,
        }
    }

    #[test]
    fn status_maps_to_diagnostic_level() {
        assert_eq!(level(TopicStatus::Ok), DiagnosticStatus::OK);
        assert_eq!(level(TopicStatus::OutOfRange), DiagnosticStatus::WARN);
        assert_eq!(level(TopicStatus::Stale), DiagnosticStatus::STALE);
    }

    #[test]
    fn diagnostic_status_names_topic_and_carries_values() {
        let s = diagnostic_status(&health(TopicStatus::OutOfRange, Some(250)));
        assert_eq!(s.level, DiagnosticStatus::WARN);
        assert_eq!(s.name, "talos_agent: /scan");
        assert_eq!(s.message, "OUT OF RANGE");
        let values: Vec<_> = s
            .values
            .iter()
            .map(|kv| (kv.key.as_str(), kv.value.as_str()))
            .collect();
        assert_eq!(
            values,
            [
                ("rate_hz", "9.50"),
                ("expected_hz", "10"),
                ("gap_ms", "400.0"),
                ("max_gap_ms", "250")
            ]
        );

        let s = diagnostic_status(&health(TopicStatus::Ok, None));
        assert_eq!(s.values.len(), 2);
    }

    #[test]
    fn array_is_stamped_and_keeps_order() {
        let now = UNIX_EPOCH + Duration::new(12, 34);
        let a = diagnostic_array(
            &[
                health(TopicStatus::Ok, None),
                health(TopicStatus::Stale, None),
            ],
            now,
        );
        assert_eq!((a.header.stamp.sec, a.header.stamp.nanosec), (12, 34));
        let levels: Vec<_> = a.status.iter().map(|s| s.level).collect();
        assert_eq!(levels, [DiagnosticStatus::OK, DiagnosticStatus::STALE]);
    }
}
