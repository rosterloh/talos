//! The TUI's own connection for the software stop, so that `Stop` never waits
//! behind a slow request on the main connection.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use talos_common::error::Error;
use talos_common::protocol::messages::{Request, Response};
use talos_common::session::ProtocolClient;
use talos_common::session::uds::UdsProtocolClient;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::warn;

use crate::client::ClientConfig;
use crate::state::{AppState, StopCommand, StopNotice};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Pause after a failed poll, like the main connection's.
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

enum Link {
    Uds(UdsProtocolClient),
    #[cfg(feature = "quic")]
    Quic(Box<talos_common::session::QuicProtocolClient>),
}

impl Link {
    async fn connect(config: &ClientConfig) -> Result<Self, Error> {
        match config {
            ClientConfig::Uds { socket_path } => {
                UdsProtocolClient::connect(socket_path).await.map(Self::Uds)
            }
            #[cfg(feature = "quic")]
            ClientConfig::Quic { addr, settings } => {
                talos_common::session::QuicProtocolClient::connect(addr, settings)
                    .await
                    .map(|client| Self::Quic(Box::new(client)))
            }
        }
    }

    async fn request(&mut self, request: Request) -> Result<Response, Error> {
        match self {
            Self::Uds(client) => client.request(request).await,
            #[cfg(feature = "quic")]
            Self::Quic(client) => client.request(request).await,
        }
    }
}

/// Send the UI's stop commands and keep `state.stop_latched` current.
pub async fn run(
    config: ClientConfig,
    state: Arc<Mutex<AppState>>,
    mut commands: mpsc::UnboundedReceiver<StopCommand>,
) {
    let mut link = None;
    let mut next_poll = Instant::now();
    loop {
        // A command interrupts a poll, even one stuck connecting.
        let command = tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(command) => command,
                None => return,
            },
            latched = poll(&config, &mut link, next_poll) => {
                let interval = if latched.is_some() { POLL_INTERVAL } else { RETRY_INTERVAL };
                next_poll = Instant::now() + interval;
                state.lock().unwrap().set_stop_latched(latched);
                continue;
            }
        };
        let result = send(&config, &mut link, command).await;
        if let Err(e) = &result {
            warn!("{command:?} not confirmed: {e}");
        }
        state.lock().unwrap().finish_stop_command(command, result);
        next_poll = Instant::now() + POLL_INTERVAL;
    }
}

/// Wait until `at`, then ask for the stop state. `None` means unknown.
async fn poll(config: &ClientConfig, link: &mut Option<Link>, at: Instant) -> Option<bool> {
    sleep_until(at).await;
    match request(config, link, Request::GetStopState).await {
        Ok(Response::StopState { latched }) => Some(latched),
        _ => None,
    }
}

async fn send(
    config: &ClientConfig,
    link: &mut Option<Link>,
    command: StopCommand,
) -> Result<StopNotice, String> {
    let reused = link.is_some();
    let wire = match command {
        StopCommand::Stop => Request::Stop,
        StopCommand::Clear => Request::ClearStop,
    };
    let mut reply = request(config, link, wire.clone()).await;
    // The old connection may have died since the last poll. Only Stop is
    // retried: a second Clear could undo someone else's newer Stop.
    if reply.is_err() && reused && command == StopCommand::Stop {
        reply = request(config, link, wire).await;
    }
    match (command, reply?) {
        (
            StopCommand::Stop,
            Response::StopLatched {
                hold_published,
                detail,
            },
        ) => Ok(StopNotice::Latched {
            hold_published,
            detail,
        }),
        (StopCommand::Clear, Response::StopState { latched: false }) => Ok(StopNotice::Cleared),
        (_, Response::Error(e)) => Err(e),
        (_, other) => Err(format!("unexpected reply {other:?}")),
    }
}

/// One request on the kept connection, or on a new one. The connection is only
/// kept after a complete reply, so a late reply can't answer the next request,
/// also when this future is dropped halfway.
async fn request(
    config: &ClientConfig,
    link: &mut Option<Link>,
    request: Request,
) -> Result<Response, String> {
    let mut current = match link.take() {
        Some(current) => current,
        None => timeout(CONNECT_TIMEOUT, Link::connect(config))
            .await
            .map_err(|_| format!("no connection to the agent within {CONNECT_TIMEOUT:?}"))?
            .map_err(|e| e.to_string())?,
    };
    let response = timeout(REPLY_TIMEOUT, current.request(request))
        .await
        .map_err(|_| format!("no reply from the agent within {REPLY_TIMEOUT:?}"))?
        .map_err(|e| e.to_string())?;
    *link = Some(current);
    Ok(response)
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use talos_common::protocol::codec::BincodeCodec;
    use talos_common::protocol::hello::agent_handshake;
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::task::JoinHandle;
    use tokio_util::codec::{FramedRead, FramedWrite};

    use super::*;

    /// Reply for each request; `None` leaves the client waiting.
    type Answer = fn(&Request) -> Option<Response>;

    /// Confirms everything and reports the stop as not latched.
    fn healthy(request: &Request) -> Option<Response> {
        Some(match request {
            Request::Stop => Response::StopLatched {
                hold_published: true,
                detail: "hold published for 2 joints".into(),
            },
            _ => Response::StopState { latched: false },
        })
    }

    async fn serve<R, W>(mut r: R, mut w: W, answer: Answer)
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        agent_handshake(&mut r, &mut w).await.unwrap();
        let mut requests = FramedRead::new(r, BincodeCodec::<Request>::new());
        let mut replies = FramedWrite::new(w, BincodeCodec::<Response>::new());
        while let Some(Ok(request)) = requests.next().await {
            if let Some(reply) = answer(&request) {
                replies.send(reply).await.unwrap();
            }
        }
    }

    /// A stub agent. Aborting it also drops its connections.
    fn uds_agent(path: &str, answer: Answer) -> JoinHandle<()> {
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, w) = stream.into_split();
                connections.spawn(serve(r, w, answer));
            }
        })
    }

    struct Tui {
        state: Arc<Mutex<AppState>>,
        commands: mpsc::UnboundedSender<StopCommand>,
    }

    impl Tui {
        fn start(config: ClientConfig) -> Self {
            let state = Arc::new(Mutex::new(AppState::default()));
            let (commands, rx) = mpsc::unbounded_channel();
            tokio::spawn(run(config, Arc::clone(&state), rx));
            Self { state, commands }
        }

        async fn send(&self, command: StopCommand) -> StopNotice {
            assert!(self.state.lock().unwrap().begin_stop_command(command));
            self.commands.send(command).unwrap();
            self.wait_for(|s| {
                let notice = s.stop_notice.clone().unwrap();
                (notice != StopNotice::Sending(command)).then_some(notice)
            })
            .await
        }

        async fn wait_for<T>(&self, mut f: impl FnMut(&AppState) -> Option<T>) -> T {
            for _ in 0..1000 {
                if let Some(value) = f(&self.state.lock().unwrap()) {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("timed out");
        }

        async fn wait_for_latched(&self, latched: Option<bool>) {
            self.wait_for(|s| (s.stop_latched == latched).then_some(()))
                .await
        }
    }

    fn confirmed() -> StopNotice {
        StopNotice::Latched {
            hold_published: true,
            detail: "hold published for 2 joints".into(),
        }
    }

    fn uds(name: &str) -> (String, ClientConfig) {
        let path = std::env::temp_dir()
            .join(format!("talos-tui-{name}-{}.sock", std::process::id()))
            .display()
            .to_string();
        let config = ClientConfig::Uds {
            socket_path: path.clone(),
        };
        (path, config)
    }

    #[tokio::test]
    async fn stop_and_state_survive_an_agent_restart() {
        let (path, config) = uds("restart");
        let agent = uds_agent(&path, healthy);
        let tui = Tui::start(config);
        tui.wait_for_latched(Some(false)).await;
        assert_eq!(tui.send(StopCommand::Stop).await, confirmed());
        assert_eq!(tui.state.lock().unwrap().stop_latched, Some(true));
        // The stub reports "not latched" next, as if someone else had cleared it.
        tui.wait_for_latched(Some(false)).await;
        assert_eq!(tui.state.lock().unwrap().stop_notice, None);

        // The kept connection is dead, so the first Stop needs a new one.
        agent.abort();
        let _ = agent.await;
        let agent = uds_agent(&path, healthy);
        assert_eq!(tui.send(StopCommand::Stop).await, confirmed());
        assert_eq!(tui.send(StopCommand::Clear).await, StopNotice::Cleared);

        // Agent gone: unknown, and Stop still tries.
        agent.abort();
        let _ = agent.await;
        std::fs::remove_file(&path).unwrap();
        tui.wait_for_latched(None).await;
        let notice = tui.send(StopCommand::Stop).await;
        assert!(
            matches!(notice, StopNotice::NotConfirmed(StopCommand::Stop, _)),
            "{notice:?}"
        );
        assert_eq!(tui.state.lock().unwrap().stop_latched, None);

        // It comes back by itself.
        let _agent = uds_agent(&path, healthy);
        tui.wait_for_latched(Some(false)).await;
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn stop_does_not_wait_for_a_stuck_poll() {
        let (path, config) = uds("stuck");
        let _agent = uds_agent(&path, |request| match request {
            Request::GetStopState => None,
            other => healthy(other),
        });
        let tui = Tui::start(config);
        // Long enough for the first poll to be waiting for its reply.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(tui.state.lock().unwrap().stop_latched, None);
        let pressed = Instant::now();
        assert_eq!(tui.send(StopCommand::Stop).await, confirmed());
        assert!(pressed.elapsed() < REPLY_TIMEOUT / 2);
        // Later polls get no reply either, so the state stops being known.
        tui.wait_for_latched(None).await;
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn a_silent_agent_never_confirms() {
        let (path, config) = uds("silent");
        let _agent = uds_agent(&path, |_| None);
        let tui = Tui::start(config);
        for command in [StopCommand::Stop, StopCommand::Clear] {
            assert_eq!(
                tui.send(command).await,
                StopNotice::NotConfirmed(command, "no reply from the agent within 2s".into())
            );
            assert_eq!(tui.state.lock().unwrap().stop_latched, None);
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// A stub agent on QUIC: its address, a way to shut it down, and its task.
    #[cfg(feature = "quic")]
    async fn quic_agent(
        config: &talos_common::config::QuicTransportConfig,
    ) -> (
        String,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let endpoint = talos_common::transport::quic::QuicTransport::bind(config)
            .await
            .unwrap();
        let addr = endpoint.local_addr().unwrap().to_string();
        let (close_tx, mut close_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut close_rx => break,
                    incoming = endpoint.accept() => {
                        tokio::spawn(async move {
                            let connection = incoming.unwrap().await.unwrap();
                            let (w, r) = connection.accept_bi().await.unwrap();
                            serve(r, w, healthy).await;
                        });
                    }
                }
            }
            endpoint.close(0u32.into(), b"restart");
            endpoint.wait_idle().await;
        });
        (addr, close_tx, task)
    }

    /// `--remote` with mutual TLS: the same settings open this connection
    /// beside the main one, and it reconnects after an agent restart.
    #[cfg(feature = "quic")]
    #[tokio::test]
    async fn stop_connection_works_over_quic_beside_the_main_one() {
        use talos_common::config::{QuicClientSettings, QuicTransportConfig};
        use talos_common::session::QuicProtocolClient;
        use talos_common::transport::certs::write_self_signed;

        let dir = std::env::temp_dir().join(format!("talos-tui-quic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (agent_dir, client_dir) = (dir.join("agent"), dir.join("client"));
        let agent_pin = write_self_signed(&agent_dir).unwrap();
        let client_pin = write_self_signed(&client_dir).unwrap();
        let path = |dir: &std::path::Path, file| Some(dir.join(file).display().to_string());
        let mut agent_config = QuicTransportConfig {
            bind_addr: "127.0.0.1:0".into(),
            cert_path: path(&agent_dir, "cert.pem"),
            key_path: path(&agent_dir, "key.pem"),
            allowed_clients: vec![client_pin],
            observe_clients: vec![],
            insecure: false,
        };
        let settings = QuicClientSettings {
            cert_path: Some(client_dir.join("cert.pem")),
            key_path: Some(client_dir.join("key.pem")),
            server_fingerprints: vec![agent_pin],
            insecure: false,
        };

        let (addr, restart, agent) = quic_agent(&agent_config).await;

        let mut main = QuicProtocolClient::connect(&addr, &settings).await.unwrap();
        let tui = Tui::start(ClientConfig::Quic {
            addr: addr.clone(),
            settings,
        });
        tui.wait_for_latched(Some(false)).await;
        assert_eq!(tui.send(StopCommand::Stop).await, confirmed());
        main.request(Request::GetStopState).await.unwrap();

        restart.send(()).unwrap();
        agent.await.unwrap();
        tui.wait_for_latched(None).await;
        agent_config.bind_addr = addr;
        let _agent = quic_agent(&agent_config).await;
        tui.wait_for_latched(Some(false)).await;
        assert_eq!(tui.send(StopCommand::Stop).await, confirmed());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
