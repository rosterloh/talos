//! Per-client subscription tracking and topic routing.
//!
//! [`TopicRouter`] replaces the `broadcast::channel` used in v0.1.  Instead of
//! sending every message to every client, it keeps a per-client subscription
//! set and routes `TopicData` responses only to clients that have subscribed to
//! the relevant topic.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use talos_common::config::{QosProfile, SubscriptionConfig};
use talos_common::protocol::messages::Response;
use talos_common::protocol::types::{DynValue, Timestamp, TopicStats, TopicStatus};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::limits::{CommandLimits, URDF_TOPIC};

pub type ClientId = u64;

/// Per-client backlog of undelivered topic frames. A client that falls further
/// behind loses new frames instead of growing agent memory without bound.
// ponytail: one shared queue per client, so a flooding topic can crowd out a
// slow one; use per-topic latest-value slots if that matters.
pub const CLIENT_QUEUE_CAPACITY: usize = 1024;

/// Manages per-client subscriptions and routes topic data.
///
/// Wrap in `Arc<tokio::sync::Mutex<TopicRouter>>` and share between the bridge
/// task (caller of [`route`]) and all client handler tasks.
pub struct TopicRouter {
    clients: HashMap<ClientId, ClientEntry>,
    next_id: ClientId,
    stats: HashMap<String, TopicCounter>,
    window_start: Instant,
    /// Latest `TopicData` and arrival time of the topics named by [`Self::keep_latest`].
    latest: HashMap<String, Option<(Response, Instant)>>,
    /// The `latest` topics that [`Self::subscribe`] also sends to new subscribers.
    replayed: HashSet<String>,
    /// Joint limits from the latest URDF, once [`Self::track_limits`] is called.
    limits: Option<CommandLimits>,
}

/// Weight of the newest window in the smoothed stats.
const STATS_EMA_ALPHA: f64 = 0.3;

/// Per-topic counts for the current window, plus the smoothed values that
/// [`TopicRouter::tick_stats`] derives from them.
#[derive(Default)]
struct TopicCounter {
    msgs: u64,
    bytes: u64,
    latency_sum_ms: f64,
    latency_samples: u64,
    windows: u64,
    rate_hz: f64,
    bandwidth_bps: f64,
    latency_ms: Option<f64>,
    /// `(hz, tolerance_pct)` from config.
    expected: Option<(f64, f64)>,
    /// Seconds since the last window that saw a message.
    quiet_secs: f64,
    /// `max_gap_ms` from config.
    max_gap: Option<Duration>,
    last_arrival: Option<Instant>,
    /// Largest inter-arrival gap ending in the current window.
    window_gap: Duration,
    /// Largest inter-arrival gap ending in the last closed window.
    gap: Duration,
}

/// Health of a rate-checked topic, for `/diagnostics`.
#[derive(Debug, Clone, PartialEq)]
pub struct TopicHealth {
    pub topic: String,
    pub status: TopicStatus,
    pub rate_hz: f64,
    pub expected_hz: f64,
    /// Largest inter-arrival gap in the last stats window.
    pub gap_ms: f64,
    pub max_gap_ms: Option<u64>,
}

/// Default allowed deviation from `expected_hz`.
const DEFAULT_RATE_TOLERANCE_PCT: f64 = 10.0;

struct ClientEntry {
    subscriptions: HashSet<String>,
    tx: mpsc::Sender<Response>,
    /// Frames dropped per topic because this client's queue was full.
    dropped: HashMap<String, u64>,
}

impl ClientEntry {
    /// Queue a frame for the client, or count it as dropped if the queue is full.
    fn deliver(&mut self, topic: &str, frame: &Response) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(frame.clone()) {
            *self.dropped.entry(topic.to_string()).or_default() += 1;
        }
    }
}

impl TopicRouter {
    pub fn new() -> Self {
        Self {
            clients: HashMap::new(),
            next_id: 0,
            stats: HashMap::new(),
            window_start: Instant::now(),
            latest: HashMap::new(),
            replayed: HashSet::new(),
            limits: None,
        }
    }

    /// A router with the rate checks and late-subscriber replay that the
    /// configured subscriptions ask for.
    pub fn for_subscriptions(subscriptions: &[SubscriptionConfig]) -> Self {
        let mut router = Self::new();
        for sub in subscriptions {
            if let Some(hz) = sub.expected_hz {
                router.set_expected_rate(&sub.topic, hz, sub.rate_tolerance_pct);
            }
            if let Some(ms) = sub.max_gap_ms {
                router.set_max_gap(&sub.topic, ms);
            }
            if matches!(sub.qos, QosProfile::TransientLocal) {
                router.keep_latest(&sub.topic);
                router.replayed.insert(sub.topic.clone());
            }
        }
        router
    }

    /// Register a new client and return its ID and the channel it should receive
    /// data on.
    pub fn register(&mut self) -> (ClientId, mpsc::Receiver<Response>) {
        let (tx, rx) = mpsc::channel(CLIENT_QUEUE_CAPACITY);
        let id = self.next_id;
        self.next_id += 1;
        self.clients.insert(
            id,
            ClientEntry {
                subscriptions: HashSet::new(),
                tx,
                dropped: HashMap::new(),
            },
        );
        (id, rx)
    }

    /// Remove a client's subscription state.
    pub fn deregister(&mut self, id: ClientId) {
        self.clients.remove(&id);
    }

    /// Add topics to a client's subscription set, and queue the latest message
    /// of each newly added `transient_local` topic for the client.
    pub fn subscribe(&mut self, id: ClientId, topics: impl IntoIterator<Item = String>) {
        if let Some(entry) = self.clients.get_mut(&id) {
            for t in topics {
                if entry.subscriptions.insert(t.clone())
                    && self.replayed.contains(&t)
                    && let Some(Some((message, _))) = self.latest.get(&t)
                {
                    entry.deliver(&t, message);
                }
            }
        }
    }

    /// Remove topics from a client's subscription set.
    pub fn unsubscribe(&mut self, id: ClientId, topics: &[String]) {
        if let Some(entry) = self.clients.get_mut(&id) {
            for t in topics {
                entry.subscriptions.remove(t);
            }
        }
    }

    /// Route a `TopicData` response to all subscribed clients.
    ///
    /// Non-`TopicData` responses are ignored. A frame for a client whose queue
    /// is full is dropped and counted (see [`record_drop`](Self::record_drop)).
    pub fn route(&mut self, response: &Response) {
        self.route_at(response, Instant::now());
    }

    /// [`route`](Self::route) with an explicit arrival time.
    pub fn route_at(&mut self, response: &Response, now: Instant) {
        if let Response::TopicData {
            topic, stamp, data, ..
        } = response
        {
            let counter = self.stats.entry(topic.clone()).or_default();
            counter.msgs += 1;
            counter.bytes += approx_payload_size(data) as u64;
            if let Some(last) = counter.last_arrival {
                counter.window_gap = counter.window_gap.max(now.saturating_duration_since(last));
            }
            counter.last_arrival = Some(now);
            if let Some(latency) = latency_ms(stamp, SystemTime::now()) {
                counter.latency_sum_ms += latency;
                counter.latency_samples += 1;
            }
            if let Some(slot) = self.latest.get_mut(topic) {
                *slot = Some((response.clone(), now));
            }
            if topic == URDF_TOPIC
                && let Some(limits) = &mut self.limits
            {
                *limits = CommandLimits::from_message(data);
                match limits {
                    CommandLimits::Joints(joints) => {
                        info!(joints = joints.len(), "joint limits read from {URDF_TOPIC}")
                    }
                    CommandLimits::BadUrdf(e) => {
                        warn!("unusable URDF on {URDF_TOPIC}, refusing joint commands: {e}")
                    }
                    CommandLimits::NoUrdf => {}
                }
            }

            for entry in self.clients.values_mut() {
                if entry.subscriptions.contains(topic.as_str()) {
                    entry.deliver(topic, response);
                }
            }
        }
    }
}

impl TopicRouter {
    /// Remember the latest value of `topic`, for [`Self::latest`].
    pub fn keep_latest(&mut self, topic: &str) {
        self.latest.entry(topic.to_string()).or_default();
    }

    /// Latest value of a [`Self::keep_latest`] topic, with when it arrived.
    pub fn latest(&self, topic: &str) -> Option<(&DynValue, Instant)> {
        match self.latest.get(topic)? {
            Some((Response::TopicData { data, .. }, at)) => Some((data, *at)),
            _ => None,
        }
    }

    /// Keep [`Self::check_command`] up to date with every URDF that arrives.
    pub fn track_limits(&mut self) {
        self.limits.get_or_insert_default();
    }

    /// Whether every position is within the limits of the latest URDF.
    pub fn check_command<'a>(
        &self,
        positions: impl IntoIterator<Item = (&'a str, f64)>,
    ) -> Result<(), String> {
        match &self.limits {
            Some(limits) => limits.check(positions),
            None => CommandLimits::NoUrdf.check(positions),
        }
    }

    /// Check `topic`'s rate against `hz` (± `tolerance_pct`, default 10%).
    /// The topic is reported as stale until its first message arrives.
    pub fn set_expected_rate(&mut self, topic: &str, hz: f64, tolerance_pct: Option<f64>) {
        self.stats.entry(topic.to_string()).or_default().expected =
            Some((hz, tolerance_pct.unwrap_or(DEFAULT_RATE_TOLERANCE_PCT)));
    }

    /// Report `topic` as out of range when two messages are more than
    /// `max_gap_ms` apart. Only applies alongside [`Self::set_expected_rate`].
    pub fn set_max_gap(&mut self, topic: &str, max_gap_ms: u64) {
        self.stats.entry(topic.to_string()).or_default().max_gap =
            Some(Duration::from_millis(max_gap_ms));
    }

    /// Close the current stats window: turn its counts into rates, fold them
    /// into the smoothed values, and start a new window. Call about once a
    /// second.
    pub fn tick_stats(&mut self, now: Instant) {
        let elapsed = now
            .duration_since(self.window_start)
            .as_secs_f64()
            .max(1e-6);
        self.window_start = now;
        for c in self.stats.values_mut() {
            let rate = c.msgs as f64 / elapsed;
            let bandwidth = c.bytes as f64 / elapsed;
            // Also seed on first traffic: an expected-rate topic has empty windows before it.
            if c.windows == 0 || c.rate_hz == 0.0 {
                c.rate_hz = rate;
                c.bandwidth_bps = bandwidth;
            } else {
                c.rate_hz += STATS_EMA_ALPHA * (rate - c.rate_hz);
                c.bandwidth_bps += STATS_EMA_ALPHA * (bandwidth - c.bandwidth_bps);
            }
            if c.latency_samples > 0 {
                let mean = c.latency_sum_ms / c.latency_samples as f64;
                c.latency_ms = Some(match c.latency_ms {
                    Some(prev) => prev + STATS_EMA_ALPHA * (mean - prev),
                    None => mean,
                });
            }
            c.quiet_secs = if c.msgs == 0 {
                c.quiet_secs + elapsed
            } else {
                0.0
            };
            c.gap = std::mem::take(&mut c.window_gap);
            c.windows += 1;
            c.msgs = 0;
            c.bytes = 0;
            c.latency_sum_ms = 0.0;
            c.latency_samples = 0;
        }
    }

    /// Count a frame for `topic` that `id` lost after the router handed it
    /// over, e.g. in a full QUIC stream queue.
    pub fn record_drop(&mut self, id: ClientId, topic: &str) {
        if let Some(entry) = self.clients.get_mut(&id) {
            *entry.dropped.entry(topic.to_string()).or_default() += 1;
        }
    }

    /// Smoothed stats for every topic seen so far, sorted by topic, with the
    /// frames dropped for client `id`.
    pub fn topic_stats(&self, id: ClientId) -> Vec<TopicStats> {
        let dropped = self.clients.get(&id).map(|e| &e.dropped);
        let mut stats: Vec<TopicStats> = self
            .stats
            .iter()
            .filter(|(_, c)| c.windows > 0)
            .map(|(topic, c)| TopicStats {
                topic: topic.clone(),
                rate_hz: c.rate_hz,
                bandwidth_bps: c.bandwidth_bps,
                latency_ms: c.latency_ms,
                expected_hz: c.expected.map(|(hz, _)| hz),
                status: c.expected.map(|(hz, tol)| rate_status(c, hz, tol)),
                dropped: dropped.and_then(|d| d.get(topic)).copied().unwrap_or(0),
            })
            .collect();
        stats.sort_by(|a, b| a.topic.cmp(&b.topic));
        stats
    }

    /// Status of every rate-checked topic, sorted by topic.
    pub fn topic_health(&self) -> Vec<TopicHealth> {
        let mut health: Vec<TopicHealth> = self
            .stats
            .iter()
            .filter(|(_, c)| c.windows > 0)
            .filter_map(|(topic, c)| {
                let (hz, tol) = c.expected?;
                Some(TopicHealth {
                    topic: topic.clone(),
                    status: rate_status(c, hz, tol),
                    rate_hz: c.rate_hz,
                    expected_hz: hz,
                    gap_ms: c.gap.as_nanos() as f64 / 1e6,
                    max_gap_ms: c.max_gap.map(|g| g.as_millis() as u64),
                })
            })
            .collect();
        health.sort_by(|a, b| a.topic.cmp(&b.topic));
        health
    }
}

fn rate_status(c: &TopicCounter, hz: f64, tolerance_pct: f64) -> TopicStatus {
    if c.quiet_secs > 0.0 && c.quiet_secs >= 2.0 / hz {
        TopicStatus::Stale
    } else if (c.rate_hz - hz).abs() > hz * tolerance_pct / 100.0
        || c.max_gap.is_some_and(|max| c.gap > max)
    {
        TopicStatus::OutOfRange
    } else {
        TopicStatus::Ok
    }
}

/// Receive time minus the message stamp. Unstamped messages carry a zero
/// stamp and have no latency.
fn latency_ms(stamp: &Timestamp, now: SystemTime) -> Option<f64> {
    if stamp.sec == 0 && stamp.nanosec == 0 {
        return None;
    }
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    let stamp = stamp.sec as f64 + stamp.nanosec as f64 * 1e-9;
    Some((now - stamp) * 1000.0)
}

/// Size of the message's data, roughly its CDR payload without length
/// prefixes or alignment padding.
fn approx_payload_size(value: &DynValue) -> usize {
    match value {
        DynValue::Bool(_) | DynValue::I8(_) | DynValue::U8(_) => 1,
        DynValue::I16(_) | DynValue::U16(_) => 2,
        DynValue::I32(_) | DynValue::U32(_) | DynValue::F32(_) => 4,
        DynValue::I64(_) | DynValue::U64(_) | DynValue::F64(_) => 8,
        DynValue::String(s) => s.len(),
        DynValue::Bytes(b) => b.len(),
        DynValue::Array(items) => items.iter().map(approx_payload_size).sum(),
        DynValue::Struct { fields, .. } => fields.iter().map(|(_, v)| approx_payload_size(v)).sum(),
    }
}

impl Default for TopicRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn keeps_the_latest_value_of_watched_topics_only() {
        let mut router = TopicRouter::new();
        router.keep_latest("/joint_states");
        let stamp = Timestamp { sec: 0, nanosec: 0 };
        assert!(router.latest("/joint_states").is_none());

        router.route(&data("/joint_states", stamp.clone(), DynValue::I32(1)));
        router.route(&data("/joint_states", stamp.clone(), DynValue::I32(2)));
        router.route(&data("/odom", stamp, DynValue::I32(3)));

        assert_eq!(router.latest("/joint_states").unwrap().0, &DynValue::I32(2));
        assert!(router.latest("/odom").is_none());
    }

    #[test]
    fn replay_reaches_new_subscribers_once_and_leaves_stats_alone() {
        let sub = |topic: &str, qos| SubscriptionConfig {
            topic: topic.into(),
            msg_type: "t".into(),
            qos,
            expected_hz: Some(1.0),
            rate_tolerance_pct: None,
            max_gap_ms: None,
        };
        let mut router = TopicRouter::for_subscriptions(&[
            sub("/latched", QosProfile::TransientLocal),
            sub("/default", QosProfile::Default),
            sub("/sensor", QosProfile::SensorData),
        ]);
        // Kept for control, as `state_topic` is; that alone must not replay it.
        router.keep_latest("/default");
        for topic in ["/latched", "/default", "/sensor"] {
            router.route(&data(topic, NO_STAMP, DynValue::I32(1)));
            router.route(&data(topic, NO_STAMP, DynValue::I32(2)));
        }
        let counts = |r: &TopicRouter| (r.stats["/latched"].msgs, r.stats["/latched"].bytes);
        let before = counts(&router);

        let (id, mut rx) = router.register();
        let topics = || ["/latched", "/default", "/sensor"].map(String::from);
        router.subscribe(id, topics());
        router.subscribe(id, topics());

        let expected = data("/latched", NO_STAMP, DynValue::I32(2));
        assert_eq!(rx.try_recv().unwrap(), expected);
        assert!(rx.try_recv().is_err());
        assert_eq!(counts(&router), before);
    }

    fn data(topic: &str, stamp: Timestamp, data: DynValue) -> Response {
        Response::TopicData {
            topic: topic.into(),
            type_name: "t".into(),
            stamp,
            data,
        }
    }

    const NO_STAMP: Timestamp = Timestamp { sec: 0, nanosec: 0 };

    #[test]
    fn stats_count_rate_and_bandwidth_per_window() {
        let mut router = TopicRouter::new();
        let start = router.window_start;
        for _ in 0..20 {
            router.route(&data("/scan", NO_STAMP, DynValue::Bytes(vec![0; 100])));
        }
        router.tick_stats(start + Duration::from_secs(2));

        let stats = router.topic_stats(0);
        assert_eq!(stats.len(), 1);
        assert!((stats[0].rate_hz - 10.0).abs() < 1e-9);
        assert!((stats[0].bandwidth_bps - 1000.0).abs() < 1e-9);
        assert_eq!(stats[0].latency_ms, None);
    }

    #[test]
    fn stats_decay_when_topic_goes_quiet() {
        let mut router = TopicRouter::new();
        let start = router.window_start;
        for _ in 0..10 {
            router.route(&data("/t", NO_STAMP, DynValue::Bool(true)));
        }
        router.tick_stats(start + Duration::from_secs(1));
        router.tick_stats(start + Duration::from_secs(2));
        assert!((router.topic_stats(0)[0].rate_hz - 7.0).abs() < 1e-9);
    }

    #[test]
    fn stats_latency_uses_header_stamp() {
        let mut router = TopicRouter::new();
        let sent = SystemTime::now() - Duration::from_millis(250);
        let since_epoch = sent.duration_since(UNIX_EPOCH).unwrap();
        let stamp = Timestamp {
            sec: since_epoch.as_secs() as i32,
            nanosec: since_epoch.subsec_nanos(),
        };
        router.route(&data("/imu", stamp, DynValue::Bool(true)));
        router.tick_stats(Instant::now());

        let latency = router.topic_stats(0)[0].latency_ms.unwrap();
        assert!((250.0..1000.0).contains(&latency), "{latency}");
    }

    #[test]
    fn expected_rate_reports_ok_out_of_range_and_stale() {
        let mut router = TopicRouter::new();
        router.set_expected_rate("/scan", 10.0, None);
        let start = router.window_start;
        router.tick_stats(start + Duration::from_secs(1));
        let status = |r: &TopicRouter| r.topic_stats(0)[0].status;
        assert_eq!(status(&router), Some(TopicStatus::Stale));

        for _ in 0..10 {
            router.route(&data("/scan", NO_STAMP, DynValue::Bool(true)));
        }
        router.tick_stats(start + Duration::from_secs(2));
        assert_eq!(status(&router), Some(TopicStatus::Ok));
        assert_eq!(router.topic_stats(0)[0].expected_hz, Some(10.0));

        for _ in 0..5 {
            router.route(&data("/scan", NO_STAMP, DynValue::Bool(true)));
        }
        router.tick_stats(start + Duration::from_secs(3));
        assert_eq!(status(&router), Some(TopicStatus::OutOfRange));

        router.tick_stats(start + Duration::from_secs(4));
        assert_eq!(status(&router), Some(TopicStatus::Stale));
    }

    #[test]
    fn gap_over_max_gap_flags_the_window_it_ends_in() {
        let mut router = TopicRouter::new();
        router.set_expected_rate("/scan", 10.0, Some(50.0));
        router.set_max_gap("/scan", 250);
        let start = router.window_start;
        let ms = |n: u64| start + Duration::from_millis(n);
        let msg = data("/scan", NO_STAMP, DynValue::Bool(true));
        let status = |r: &TopicRouter| r.topic_stats(0)[0].status;

        // 10 messages, 100 ms apart.
        for t in (0..1000).step_by(100) {
            router.route_at(&msg, ms(t));
        }
        router.tick_stats(ms(1000));
        assert_eq!(status(&router), Some(TopicStatus::Ok));
        assert_eq!(router.topic_health()[0].gap_ms, 100.0);

        // Same average rate, but one 400 ms stall spanning the window boundary.
        for t in [1300, 1400, 1500, 1600, 1700, 1800, 1850, 1900, 1950] {
            router.route_at(&msg, ms(t));
        }
        router.tick_stats(ms(2000));
        assert_eq!(status(&router), Some(TopicStatus::OutOfRange));
        let health = &router.topic_health()[0];
        assert_eq!((health.gap_ms, health.max_gap_ms), (400.0, Some(250)));

        // A gap of exactly max_gap_ms is allowed.
        for t in (2200..3000).step_by(100) {
            router.route_at(&msg, ms(t));
        }
        router.tick_stats(ms(3000));
        assert_eq!(router.topic_health()[0].gap_ms, 250.0);
        assert_eq!(status(&router), Some(TopicStatus::Ok));
    }

    #[test]
    fn topic_health_lists_only_rate_checked_topics() {
        let mut router = TopicRouter::new();
        router.set_expected_rate("/scan", 10.0, None);
        router.route(&data("/odom", NO_STAMP, DynValue::Bool(true)));
        router.tick_stats(router.window_start + Duration::from_secs(1));
        let health = router.topic_health();
        assert_eq!(health.len(), 1);
        assert_eq!(health[0].topic, "/scan");
        assert_eq!(health[0].status, TopicStatus::Stale);
    }

    #[test]
    fn slow_low_rate_topic_is_not_stale_after_one_empty_window() {
        let mut router = TopicRouter::new();
        router.set_expected_rate("/map", 0.25, Some(50.0));
        let start = router.window_start;
        router.route(&data("/map", NO_STAMP, DynValue::Bool(true)));
        router.tick_stats(start + Duration::from_secs(4));
        router.tick_stats(start + Duration::from_secs(5));
        assert_eq!(router.topic_stats(0)[0].status, Some(TopicStatus::Ok));
    }

    #[test]
    fn slow_client_backlog_is_bounded() {
        let mut router = TopicRouter::new();
        let (id, mut rx) = router.register();
        router.subscribe(id, ["/t".to_string()]);
        let frame = Response::TopicData {
            topic: "/t".into(),
            type_name: "t".into(),
            stamp: Timestamp { sec: 0, nanosec: 0 },
            data: DynValue::Bool(true),
        };
        for _ in 0..CLIENT_QUEUE_CAPACITY + 10 {
            router.route(&frame);
        }
        let mut queued = 0;
        while rx.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, CLIENT_QUEUE_CAPACITY);

        router.record_drop(id, "/t");
        router.tick_stats(Instant::now());
        assert_eq!(router.topic_stats(id)[0].dropped, 11);
        // Another client sees only its own drops.
        assert_eq!(router.topic_stats(id + 1)[0].dropped, 0);
    }
}
