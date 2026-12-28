use std::sync::Arc;

use bytes::{BufMut, BytesMut};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use talos_common::config::AgentConfig;
use talos_common::error::Error;
use talos_common::protocol::codec::{BincodeCodec, MAX_FRAME_SIZE};
use talos_common::protocol::hello::agent_handshake;
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::{StreamHeader, TopicFrame, TopicSub};
use talos_common::transport::quic::client_role;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::codec::{FramedRead, FramedWrite};
use tracing::{error, info, warn};

use super::RouterHandle;
use super::control::{ControlHandle, end_session};
use super::requests::{Client, handle_control_request, refusal};
use crate::{GraphHandle, JointPublisher};

pub async fn run_quic(
    config: Arc<AgentConfig>,
    router: RouterHandle,
    joint_publisher: JointPublisher,
    graph_handle: GraphHandle,
    control: ControlHandle,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use talos_common::transport::quic::QuicTransport;

    let quic_cfg = config
        .transport
        .quic
        .as_ref()
        .ok_or("QUIC transport not configured")?;

    let endpoint = QuicTransport::bind(quic_cfg).await?;
    info!(addr = %quic_cfg.bind_addr, "listening for QUIC clients");

    while let Some(incoming) = endpoint.accept().await {
        let config = Arc::clone(&config);
        let router = Arc::clone(&router);
        let joint_pub = Arc::clone(&joint_publisher);
        let graph = Arc::clone(&graph_handle);
        let control = Arc::clone(&control);

        // The TLS handshake runs in the task, so a stalled peer can't block others.
        tokio::spawn(async move {
            let remote = incoming.remote_address();
            let connection = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    warn!("QUIC connection from {remote} refused: {e}");
                    return;
                }
            };
            info!("QUIC client connected from {remote}");
            handle_quic_client(connection, config, router, joint_pub, graph, control).await;
        });
    }

    Ok(())
}

pub async fn handle_quic_client(
    connection: quinn::Connection,
    config: Arc<AgentConfig>,
    router: RouterHandle,
    joint_publisher: JointPublisher,
    graph_handle: GraphHandle,
    control: ControlHandle,
) {
    let Some(role) = config
        .transport
        .quic
        .as_ref()
        .and_then(|quic| client_role(&connection, quic))
    else {
        warn!(
            "rejecting QUIC client from {}: it has no role",
            connection.remote_address()
        );
        connection.close(0u32.into(), b"this client has no role");
        return;
    };
    // Client opens the first bidirectional stream for control messages.
    let (mut send, mut recv) = match connection.accept_bi().await {
        Ok(s) => s,
        Err(e) => {
            error!("QUIC: failed to accept control stream: {e}");
            return;
        }
    };
    if let Err(e) = agent_handshake(&mut recv, &mut send).await {
        warn!("rejecting QUIC client: {e}");
        // Let our Hello reach the client before the connection drops.
        let _ = send.finish();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), send.stopped()).await;
        return;
    }
    let (client_id, mut data_rx) = router.lock().await.register();
    let client = Client {
        id: client_id,
        role,
    };
    info!(client = client_id, ?role, "QUIC client session started");

    let mut control_tx = FramedWrite::new(send, BincodeCodec::<Response>::new());
    let mut control_rx = FramedRead::new(recv, BincodeCodec::<Request>::new());

    // One writer task per topic stream, so a stream stalled by QUIC flow
    // control only drops its own frames instead of blocking this loop.
    let mut topic_streams: std::collections::HashMap<String, mpsc::Sender<TopicFrame>> =
        std::collections::HashMap::new();

    loop {
        tokio::select! {
            req = control_rx.next() => {
                // Here, because subscriptions don't go through handle_control_request.
                if let Some(Ok(request)) = &req
                    && let Some(refused) = refusal(request, client)
                {
                    let _ = control_tx.send(refused).await;
                    continue;
                }
                match req {
                    Some(Ok(Request::Subscribe { topics })) => {
                        let topic_subs: Vec<TopicSub> = topics.iter()
                            .filter_map(|t| {
                                config.subscriptions.iter().find(|s| &s.topic == t)
                                    .map(|s| TopicSub {
                                        topic: s.topic.clone(),
                                        type_name: s.msg_type.clone(),
                                    })
                            })
                            .collect();

                        router.lock().await.subscribe(client_id, topics.iter().cloned());

                        for ts in &topic_subs {
                            if !topic_streams.contains_key(&ts.topic) {
                                match connection.open_uni().await {
                                    Ok(mut send) => {
                                        let header = StreamHeader {
                                            topic: ts.topic.clone(),
                                            type_name: ts.type_name.clone(),
                                        };
                                        if write_quic_frame(&mut send, &header).await.is_ok() {
                                            topic_streams
                                                .insert(ts.topic.clone(), spawn_topic_writer(ts.topic.clone(), send));
                                        } else {
                                            warn!(topic = %ts.topic, "failed to write stream header");
                                        }
                                    }
                                    Err(e) => error!("QUIC open_uni failed: {e}"),
                                }
                            }
                        }

                        let _ = control_tx.send(Response::Subscribed { topics: topic_subs }).await;
                    }
                    Some(Ok(Request::Unsubscribe { topics })) => {
                        router.lock().await.unsubscribe(client_id, &topics);
                        for topic in &topics {
                            // Dropping the sender lets the writer finish the stream.
                            topic_streams.remove(topic);
                        }
                        let _ = control_tx.send(Response::Unsubscribed { topics }).await;
                    }
                    Some(Ok(other)) => {
                        let response =
                            handle_control_request(&other, &config, &joint_publisher, &graph_handle, &router, &control, client).await;
                        let _ = control_tx.send(response).await;
                    }
                    Some(Err(e)) => {
                        error!("QUIC control stream error: {e}");
                        break;
                    }
                    None => {
                        info!("QUIC client disconnected");
                        break;
                    }
                }
            }
            data = data_rx.recv() => {
                if let Some(Response::TopicData { topic, stamp, data, .. }) = data
                    && let Some(tx) = topic_streams.get(&topic)
                {
                    match tx.try_send(TopicFrame { stamp, data }) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => router.lock().await.record_drop(client_id, &topic),
                        // The stream failed.
                        Err(TrySendError::Closed(_)) => {
                            topic_streams.remove(&topic);
                        }
                    }
                }
            }
        }
    }

    drop(topic_streams);
    end_session(&config, &router, &joint_publisher, &control, client_id).await;
    router.lock().await.deregister(client_id);
    info!("QUIC client session ended");
}

/// Frames buffered per topic stream while QUIC flow control holds it back.
const TOPIC_STREAM_QUEUE: usize = 16;

fn spawn_topic_writer(topic: String, mut send: quinn::SendStream) -> mpsc::Sender<TopicFrame> {
    let (tx, mut rx) = mpsc::channel::<TopicFrame>(TOPIC_STREAM_QUEUE);
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            match write_quic_frame(&mut send, &frame).await {
                Ok(()) => {}
                Err(e @ Error::FrameTooLarge { .. }) => {
                    warn!(topic = %topic, "dropping topic data: {e}");
                }
                Err(_) => return,
            }
        }
        let _ = send.finish();
    });
    tx
}

/// Write a single length-prefixed bincode frame to a QUIC SendStream.
async fn write_quic_frame<T: Serialize>(
    send: &mut quinn::SendStream,
    value: &T,
) -> Result<(), Error> {
    let payload = talos_common::protocol::codec::to_vec(value)?;
    if payload.len() > MAX_FRAME_SIZE {
        return Err(Error::FrameTooLarge {
            size: payload.len(),
            max: MAX_FRAME_SIZE,
        });
    }
    let mut buf = BytesMut::with_capacity(4 + payload.len());
    buf.put_u32(payload.len() as u32);
    buf.put_slice(&payload);
    send.write_all(&buf).await.map_err(|e| Error::Io(e.into()))
}
