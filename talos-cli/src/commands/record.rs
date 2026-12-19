use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fs::File;
use std::future::Future;
use std::io::{BufWriter, Seek, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use mcap::records::MessageHeader;
use talos_common::protocol::types::{DynValue, Timestamp, TopicFrame, TopicSub};
use talos_common::session::ProtocolClient;
use tokio::signal::unix::{SignalKind, signal};

/// Record `topics` to a new MCAP file at `output` until Ctrl-C.
pub async fn run<C: ProtocolClient>(
    client: &mut C,
    topics: Vec<String>,
    output: PathBuf,
) -> Result<(), Box<dyn Error>> {
    let subs = client
        .subscribe(&topics)
        .await
        .map_err(|e| format!("failed to subscribe: {e}"))?;
    let missing: Vec<_> = topics
        .iter()
        .filter(|t| !subs.iter().any(|s| s.topic == **t))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "agent did not confirm subscription to {} (is it in the agent's [[subscriptions]]?)",
            missing.join(", ")
        )
        .into());
    }

    // Installed before the file exists, so Ctrl-C can't leave it unfinished.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let path = output.display();
    let file = File::create_new(&output).map_err(|e| format!("failed to create '{path}': {e}"))?;
    eprintln!("recording to {path}, press Ctrl-C to stop");

    let (received, finished) =
        record(client, &subs, BufWriter::new(file), interrupt.recv()).await?;
    if let Ok(count) = finished {
        eprintln!("recorded {count} messages to {path}");
    }
    received?;
    finished.map_err(|e| format!("failed to finish '{path}': {e}"))?;
    Ok(())
}

/// Write incoming frames to `out` until `stop` resolves or an error occurs.
/// The file is finished either way, so a lost connection keeps what was
/// captured. Returns how receiving ended, and the message count in the file.
async fn record<C: ProtocolClient, W: Write + Seek>(
    client: &mut C,
    subs: &[TopicSub],
    out: W,
    stop: impl Future,
) -> Result<(Result<(), Box<dyn Error>>, mcap::McapResult<u64>), Box<dyn Error>> {
    let mut recorder = Recorder::new(out, subs)?;
    let mut stop = std::pin::pin!(stop);
    let received = loop {
        tokio::select! {
            _ = &mut stop => break Ok(()),
            data = client.recv_data() => {
                let written = match data {
                    Ok((topic, frame)) => recorder.write(&topic, frame, SystemTime::now()),
                    Err(e) => Err(e.into()),
                };
                if let Err(e) = written {
                    break Err(e);
                }
            }
        }
    };
    Ok((received, recorder.finish()))
}

struct Recorder<W: Write + Seek> {
    writer: mcap::Writer<W>,
    type_names: HashMap<String, String>,
    /// Channel ID by topic, added once the first message reveals the schema.
    channels: HashMap<String, u16>,
}

impl<W: Write + Seek> Recorder<W> {
    fn new(out: W, subs: &[TopicSub]) -> mcap::McapResult<Self> {
        Ok(Self {
            writer: mcap::Writer::new(out)?,
            type_names: subs
                .iter()
                .map(|s| (s.topic.clone(), s.type_name.clone()))
                .collect(),
            channels: HashMap::new(),
        })
    }

    fn write(
        &mut self,
        topic: &str,
        frame: TopicFrame,
        received: SystemTime,
    ) -> Result<(), Box<dyn Error>> {
        // MCAP viewers need an object at the top level, but the agent sends
        // std_msgs/msg/String as a bare string. Restore its `data` field.
        let data = match frame.data {
            message @ DynValue::Struct { .. } => message,
            value => DynValue::Struct {
                type_name: String::new(),
                fields: vec![("data".into(), value)],
            },
        };
        let channel_id = match self.channels.get(topic) {
            Some(&id) => id,
            None => {
                let type_name = self
                    .type_names
                    .get(topic)
                    .ok_or_else(|| format!("received data for unrequested topic '{topic}'"))?;
                let schema = serde_json::to_vec(&crate::json::schema(&data))?;
                let schema_id = self.writer.add_schema(type_name, "jsonschema", &schema)?;
                let id = self
                    .writer
                    .add_channel(schema_id, topic, "json", &BTreeMap::new())?;
                self.channels.insert(topic.to_string(), id);
                id
            }
        };
        let time = timestamp_ns(&frame.stamp, received);
        self.writer.write_to_known_channel(
            &MessageHeader {
                channel_id,
                // Unused: the agent doesn't forward publisher sequence numbers.
                sequence: 0,
                log_time: time,
                publish_time: time,
            },
            &serde_json::to_vec(&crate::json::dynvalue(&data))?,
        )?;
        Ok(())
    }

    fn finish(mut self) -> mcap::McapResult<u64> {
        let summary = self.writer.finish()?;
        self.writer.into_inner().flush()?;
        Ok(summary.stats.map_or(0, |s| s.message_count))
    }
}

/// The message stamp in nanoseconds, or `received` when it is unset (the agent
/// sends zero) or before the epoch, which MCAP can't represent.
fn timestamp_ns(stamp: &Timestamp, received: SystemTime) -> u64 {
    match u64::try_from(stamp.sec) {
        Ok(sec) if sec > 0 || stamp.nanosec > 0 => sec * 1_000_000_000 + u64::from(stamp.nanosec),
        _ => received
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use talos_common::error::Error as TalosError;
    use talos_common::protocol::messages::{Request, Response};

    /// Confirms every topic but `/missing`, then yields `frames`. Once they run
    /// out it fails if `disconnect` is set and waits forever otherwise.
    struct FakeClient {
        frames: VecDeque<(String, TopicFrame)>,
        disconnect: bool,
    }

    impl ProtocolClient for FakeClient {
        async fn request(&mut self, _req: Request) -> Result<Response, TalosError> {
            unimplemented!()
        }

        async fn subscribe(&mut self, topics: &[String]) -> Result<Vec<TopicSub>, TalosError> {
            Ok(topics
                .iter()
                .filter(|t| *t != "/missing")
                .map(|t| sub(t))
                .collect())
        }

        async fn unsubscribe(&mut self, _topics: &[String]) -> Result<Vec<String>, TalosError> {
            unimplemented!()
        }

        async fn recv_data(&mut self) -> Result<(String, TopicFrame), TalosError> {
            match self.frames.pop_front() {
                Some(frame) => Ok(frame),
                None if self.disconnect => Err(TalosError::Config("connection lost".into())),
                None => std::future::pending().await,
            }
        }
    }

    fn sub(topic: &str) -> TopicSub {
        TopicSub {
            topic: topic.into(),
            type_name: format!("test/msg{topic}"),
        }
    }

    fn frame(sec: i32, nanosec: u32, fields: Vec<(&str, DynValue)>) -> TopicFrame {
        TopicFrame {
            stamp: Timestamp { sec, nanosec },
            data: DynValue::Struct {
                type_name: "test/msg".into(),
                fields: fields.into_iter().map(|(n, v)| (n.into(), v)).collect(),
            },
        }
    }

    /// A path that doesn't exist yet, removed again on drop.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new(name: &str) -> Self {
            let file = format!("talos-record-{}-{name}.mcap", std::process::id());
            let path = std::env::temp_dir().join(file);
            let _ = std::fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn now_ns() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    }

    #[tokio::test]
    async fn recording_round_trips_through_the_mcap_reader() {
        let image = |bytes: &[u8]| {
            vec![
                ("width", DynValue::U32(2)),
                ("data", DynValue::Bytes(bytes.to_vec())),
                ("ranges", DynValue::Array(vec![DynValue::F32(0.1)])),
                ("names", DynValue::Array(vec![])),
            ]
        };
        let mut client = FakeClient {
            frames: VecDeque::from([
                ("/image".into(), frame(7, 42, image(&[1, 2, 3]))),
                (
                    "/chatter".into(),
                    TopicFrame {
                        stamp: Timestamp { sec: 0, nanosec: 0 },
                        data: DynValue::String("hi".into()),
                    },
                ),
                ("/image".into(), frame(8, 0, image(&[255]))),
            ]),
            disconnect: false,
        };
        let path = TempPath::new("round-trip");
        let file = File::create_new(&path.0).unwrap();

        // Stops once the client is idle, i.e. all queued frames were taken.
        let before = now_ns();
        let (received, finished) = record(
            &mut client,
            &[sub("/image"), sub("/chatter")],
            BufWriter::new(file),
            tokio::time::sleep(std::time::Duration::from_millis(200)),
        )
        .await
        .unwrap();
        let after = now_ns();
        received.unwrap();
        assert_eq!(finished.unwrap(), 3);

        let bytes = std::fs::read(&path.0).unwrap();
        let summary = mcap::Summary::read(&bytes).unwrap().expect("has a summary");
        assert_eq!(summary.channels.len(), 2);

        let messages: Vec<_> = mcap::MessageStream::new(&bytes)
            .unwrap()
            .map(|m| m.unwrap())
            .collect();
        let topics: Vec<_> = messages.iter().map(|m| m.channel.topic.as_str()).collect();
        assert_eq!(topics, ["/image", "/chatter", "/image"]);

        for m in &messages {
            assert_eq!(m.channel.message_encoding, "json");
            let schema = m.channel.schema.as_ref().unwrap();
            assert_eq!(schema.encoding, "jsonschema");
            assert_eq!(schema.name, format!("test/msg{}", m.channel.topic));
            assert_eq!(m.publish_time, m.log_time);
        }
        let schema = |i: usize| -> Value {
            serde_json::from_slice(&messages[i].channel.schema.as_ref().unwrap().data).unwrap()
        };
        assert_eq!(
            schema(0),
            json!({"type": "object", "properties": {
                "width": {"type": "integer", "minimum": 0},
                "data": {"type": "string", "contentEncoding": "base64"},
                "ranges": {"type": "array", "items": {"type": "number"}},
            }})
        );
        assert_eq!(
            schema(1),
            json!({"type": "object", "properties": {"data": {"type": "string"}}})
        );

        assert_eq!(messages[0].log_time, 7_000_000_042);
        assert!((before..=after).contains(&messages[1].log_time));
        assert_eq!(messages[2].log_time, 8_000_000_000);

        let data = |i: usize| -> Value { serde_json::from_slice(&messages[i].data).unwrap() };
        assert_eq!(
            data(0),
            json!({"width": 2, "data": "AQID", "ranges": [0.1], "names": []})
        );
        assert_eq!(data(1), json!({"data": "hi"}));
        assert_eq!(data(2)["data"], "/w==");
    }

    #[tokio::test]
    async fn lost_connection_fails_but_leaves_a_readable_file() {
        let mut client = FakeClient {
            frames: VecDeque::from([("/a".into(), frame(1, 0, vec![("x", DynValue::I32(1))]))]),
            disconnect: true,
        };
        let path = TempPath::new("disconnect");

        let err = run(&mut client, vec!["/a".into()], path.0.clone())
            .await
            .expect_err("a lost connection should be reported");
        assert!(err.to_string().contains("connection lost"));

        let bytes = std::fs::read(&path.0).unwrap();
        assert!(mcap::Summary::read(&bytes).unwrap().is_some());
        assert_eq!(mcap::MessageStream::new(&bytes).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn unconfirmed_topic_fails_without_creating_the_file() {
        let mut client = FakeClient {
            frames: VecDeque::new(),
            disconnect: true,
        };
        let path = TempPath::new("missing");

        let err = run(
            &mut client,
            vec!["/a".into(), "/missing".into()],
            path.0.clone(),
        )
        .await
        .expect_err("an unconfirmed topic should fail");
        assert!(err.to_string().contains("subscription to /missing"));
        assert!(!path.0.exists());
    }

    #[tokio::test]
    async fn existing_file_is_not_overwritten() {
        let mut client = FakeClient {
            frames: VecDeque::new(),
            disconnect: true,
        };
        let path = TempPath::new("existing");
        std::fs::write(&path.0, "keep me").unwrap();

        run(&mut client, vec!["/a".into()], path.0.clone())
            .await
            .expect_err("an existing file should be refused");
        assert_eq!(std::fs::read_to_string(&path.0).unwrap(), "keep me");
    }

    #[test]
    fn pre_epoch_stamp_falls_back_to_receive_time() {
        let received = UNIX_EPOCH + std::time::Duration::from_nanos(5);
        let stamp = |sec, nanosec| Timestamp { sec, nanosec };
        assert_eq!(timestamp_ns(&stamp(-1, 9), received), 5);
        assert_eq!(timestamp_ns(&stamp(0, 0), received), 5);
        assert_eq!(timestamp_ns(&stamp(0, 9), received), 9);
    }
}
