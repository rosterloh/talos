use talos_common::protocol::types::DynValue;

use super::AppState;
use super::filter::matches_filter;

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub node: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    All,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl LogLevel {
    pub const ALL_LEVELS: [LogLevel; 6] = [
        LogLevel::All,
        LogLevel::Debug,
        LogLevel::Info,
        LogLevel::Warn,
        LogLevel::Error,
        LogLevel::Fatal,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            LogLevel::All => "ALL",
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
            LogLevel::Fatal => "FATAL",
        }
    }

    pub fn matches(&self, level: &str) -> bool {
        match self {
            LogLevel::All => true,
            other => other.label() == level,
        }
    }
}

impl AppState {
    pub(crate) fn push_log_entry_from_data(&mut self, data: &DynValue) {
        if let Some(entry) = extract_log_entry(data) {
            // Newest entries go on top; keep the highlight on the same entry.
            if (!self.log_live || self.log_selected > 0)
                && !self.filtered_log_entries().is_empty()
                && self.log_entry_visible(&entry)
            {
                self.log_selected += 1;
                if let Some(viewport) = self.tables.get_mut().get_mut("logs") {
                    *viewport.offset_mut() = viewport.offset().saturating_add(1);
                }
            }
            self.log_entries.push_front(entry);
            while self.log_entries.len() > self.log_max_entries {
                self.log_entries.pop_back();
            }
            self.clamp_log_selection();
        }
    }

    pub fn filtered_log_entries(&self) -> Vec<&LogEntry> {
        self.log_entries
            .iter()
            .filter(|e| self.log_entry_visible(e))
            .collect()
    }

    /// Keep the selection inside the filtered list after the filter changes.
    pub(crate) fn clamp_log_selection(&mut self) {
        let len = self.filtered_log_entries().len();
        self.log_selected = self.log_selected.min(len.saturating_sub(1));
    }

    fn log_entry_visible(&self, e: &LogEntry) -> bool {
        self.log_severity_filter.matches(&e.level)
            && matches_filter(&e.node, &self.log_node_filter)
            && matches_filter(&e.message, &self.log_search)
    }
}

fn extract_log_entry(data: &DynValue) -> Option<LogEntry> {
    let DynValue::Struct { .. } = data else {
        return None;
    };
    let get_str = |name: &str| {
        data.get(name)
            .and_then(DynValue::as_str)
            .unwrap_or_default()
            .to_string()
    };

    let timestamp = data
        .get("stamp")
        .and_then(|stamp| {
            let sec = stamp.get("sec")?.as_i32()?;
            let nanosec = stamp.get("nanosec")?.as_u32()?;
            let total_secs = sec as u64;
            let hours = (total_secs / 3600) % 24;
            let mins = (total_secs / 60) % 60;
            let secs = total_secs % 60;
            Some(format!(
                "{hours:02}:{mins:02}:{secs:02}.{:03}",
                nanosec / 1_000_000
            ))
        })
        .unwrap_or_default();

    Some(LogEntry {
        timestamp,
        level: get_str("level"),
        node: get_str("name"),
        message: get_str("msg"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(level: &str) -> DynValue {
        DynValue::Struct {
            type_name: "rcl_interfaces/msg/Log".into(),
            fields: vec![
                ("level".into(), DynValue::String(level.into())),
                ("name".into(), DynValue::String("n".into())),
                ("msg".into(), DynValue::String("m".into())),
            ],
        }
    }

    #[test]
    fn selection_follows_entry_as_new_logs_arrive() {
        let mut state = AppState::default();
        state.push_log_entry_from_data(&log("INFO"));
        state.push_log_entry_from_data(&log("WARN"));
        state.log_selected = 1; // the INFO entry
        state.push_log_entry_from_data(&log("ERROR"));
        assert_eq!(
            state.filtered_log_entries()[state.log_selected].level,
            "INFO"
        );
    }

    #[test]
    fn selection_is_clamped_when_filter_shrinks_list() {
        let mut state = AppState::default();
        for level in ["INFO", "INFO", "WARN"] {
            state.push_log_entry_from_data(&log(level));
        }
        state.log_selected = 2;
        state.log_severity_filter = LogLevel::Warn;
        state.clamp_log_selection();
        assert_eq!(state.log_selected, 0);
    }

    #[test]
    fn pause_at_newest_preserves_entry_and_eviction_clamps_selection() {
        let mut state = AppState {
            log_live: false,
            log_max_entries: 2,
            ..Default::default()
        };
        state.push_log_entry_from_data(&log("INFO"));
        state.push_log_entry_from_data(&log("WARN"));
        assert_eq!(state.log_selected, 1);
        assert_eq!(
            state.filtered_log_entries()[state.log_selected].level,
            "INFO"
        );
        state.push_log_entry_from_data(&log("ERROR"));
        assert_eq!(state.log_selected, 1);
        assert_eq!(
            state.filtered_log_entries()[state.log_selected].level,
            "WARN"
        );
    }

    #[test]
    fn filtered_out_arrival_does_not_move_paused_selection() {
        let mut state = AppState {
            log_live: false,
            log_severity_filter: LogLevel::Warn,
            ..Default::default()
        };
        state.push_log_entry_from_data(&log("WARN"));
        state.push_log_entry_from_data(&log("INFO"));
        assert_eq!(state.log_selected, 0);
        assert_eq!(state.filtered_log_entries()[0].level, "WARN");
    }

    #[test]
    fn extract_log_entry_formats_stamp_and_skips_wrong_widths() {
        let stamp = |sec, nanosec| DynValue::Struct {
            type_name: "builtin_interfaces/msg/Time".into(),
            fields: vec![("sec".into(), sec), ("nanosec".into(), nanosec)],
        };
        let with_stamp = |s| {
            let DynValue::Struct {
                type_name,
                mut fields,
            } = log("INFO")
            else {
                unreachable!()
            };
            fields.push(("stamp".into(), s));
            DynValue::Struct { type_name, fields }
        };
        let entry = extract_log_entry(&with_stamp(stamp(
            DynValue::I32(3661),
            DynValue::U32(5_000_000),
        )))
        .unwrap();
        assert_eq!(entry.timestamp, "01:01:01.005");
        assert_eq!((entry.level.as_str(), entry.node.as_str()), ("INFO", "n"));
        let entry =
            extract_log_entry(&with_stamp(stamp(DynValue::I64(3661), DynValue::U32(0)))).unwrap();
        assert_eq!(entry.timestamp, "");
        assert!(extract_log_entry(&DynValue::String("x".into())).is_none());
    }
}
