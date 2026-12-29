use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use talos_common::config::AgentConfig;
use talos_common::error::Error;
use talos_common::protocol::codec::BincodeCodec;
use talos_common::protocol::hello::agent_handshake;
use talos_common::protocol::messages::{Request, Response};
use talos_common::protocol::types::Role;
use talos_common::transport::uds::UdsTransport;
use talos_common::transport::{TransportConfig, TransportServer};
use tokio_util::codec::{FramedRead, FramedWrite};
use tracing::{error, info, warn};

use super::RouterHandle;
use super::control::{ControlHandle, end_session};
use super::requests::{Client, handle_request};
use crate::{GraphHandle, JointPublisher};

/// Accept UDS connections and spawn a handler task for each client.
/// This is the primary entry point for the UDS server loop.
pub async fn run(
    config: Arc<AgentConfig>,
    router: RouterHandle,
    joint_publisher: JointPublisher,
    graph_handle: GraphHandle,
    control: ControlHandle,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let socket_path = config
        .transport
        .uds
        .as_ref()
        .map(|u| u.socket_path.clone())
        .unwrap_or_else(|| "/tmp/talos.sock".to_string());

    let transport_config = TransportConfig {
        socket_path: socket_path.clone(),
    };

    let listener = UdsTransport::bind(&transport_config).await?;
    info!(path = %socket_path, "listening for UDS clients");

    loop {
        let conn = UdsTransport::accept(&listener).await?;
        let config = Arc::clone(&config);
        let router = Arc::clone(&router);
        let joint_pub = Arc::clone(&joint_publisher);
        let graph = Arc::clone(&graph_handle);
        let control = Arc::clone(&control);

        info!("UDS client connected");
        tokio::spawn(async move {
            handle_uds_connection(conn, config, router, joint_pub, graph, control).await;
        });
    }
}

async fn handle_uds_connection(
    mut conn: talos_common::transport::Connection<UdsTransport>,
    config: Arc<AgentConfig>,
    router: RouterHandle,
    joint_publisher: JointPublisher,
    graph_handle: GraphHandle,
    control: ControlHandle,
) {
    if let Err(e) = agent_handshake(&mut conn.reader, &mut conn.writer).await {
        warn!("rejecting UDS client: {e}");
        return;
    }
    let (client_id, mut data_rx) = router.lock().await.register();
    // Access to the socket is its file permissions.
    let client = Client {
        id: client_id,
        role: Role::Control,
    };

    let mut reader = FramedRead::new(conn.reader, BincodeCodec::<Request>::new());
    let mut writer = FramedWrite::new(conn.writer, BincodeCodec::<Response>::new());

    loop {
        tokio::select! {
            req = reader.next() => {
                match req {
                    Some(Ok(request)) => {
                        if let Some(response) =
                            handle_request(&request, &config, &joint_publisher, &graph_handle, &router, &control, client).await
                            && let Err(e) = writer.send(response).await
                        {
                            error!("failed to send response: {e}");
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        error!("failed to read request: {e}");
                        break;
                    }
                    None => {
                        info!("UDS client disconnected");
                        break;
                    }
                }
            }
            data = data_rx.recv() => {
                match data {
                    Some(response) => match writer.send(response).await {
                        Ok(()) => {}
                        // The encoder rejects before writing, so the stream stays usable.
                        Err(e @ Error::FrameTooLarge { .. }) => warn!("dropping topic data: {e}"),
                        Err(e) => {
                            error!("failed to push topic data: {e}");
                            break;
                        }
                    },
                    None => break,
                }
            }
        }
    }

    end_session(&config, &router, &joint_publisher, &control, client_id).await;
    router.lock().await.deregister(client_id);
    info!("UDS client session ended");
}
