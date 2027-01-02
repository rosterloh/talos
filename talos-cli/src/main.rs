mod commands;
mod json;

use std::path::PathBuf;
use std::process;

use clap::{Parser, Subcommand};
use talos_common::session::ProtocolClient;
use talos_common::session::uds::UdsProtocolClient;

#[derive(Parser)]
#[command(name = "talos", about = "CLI for the Talos ROS 2 bridge")]
struct Cli {
    /// Path to the agent Unix socket (mutually exclusive with --remote)
    #[arg(
        long,
        default_value = "/tmp/talos.sock",
        global = true,
        conflicts_with = "remote"
    )]
    socket: String,

    /// Remote agent address for QUIC transport, e.g. 192.168.1.50:4433
    /// (mutually exclusive with --socket)
    #[arg(long, global = true)]
    remote: Option<String>,

    /// Client certificate and trusted agents for --remote
    /// (default: ~/.config/talos/client.toml)
    #[arg(long, global = true)]
    client_config: Option<PathBuf>,

    /// Print machine-readable JSON (ignored by set-param, graph, record, stop, clear-stop and gen-cert)
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List topics the agent is subscribed to
    ListTopics,
    /// List ROS 2 nodes
    ListNodes,
    /// Print the node/topic graph
    Graph {
        /// Output Graphviz DOT, e.g. `talos graph --dot | dot -Tsvg > graph.svg`
        #[arg(long, required = true)]
        dot: bool,
    },
    /// Echo live data from a topic
    Echo {
        /// Topic name to echo
        topic: String,
        /// Number of messages to print (0 = unlimited)
        #[arg(short, long, default_value_t = 0)]
        count: usize,
    },
    /// Record topics to an MCAP file until interrupted
    Record {
        /// One or more topic names
        #[arg(required = true, num_args = 1..)]
        topics: Vec<String>,
        /// File to create; an existing file is never overwritten
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Show a topic's rate, bandwidth and latency as measured by the agent
    Hz {
        /// Topic name
        topic: String,
        /// Exit after this many seconds (default: run until interrupted)
        #[arg(short, long)]
        duration: Option<u64>,
    },
    /// List a node's parameters with their current values
    ListParams {
        /// Fully-qualified node name, e.g. /talos_agent
        node: String,
    },
    /// Get specific parameter values from a node
    GetParam {
        /// Fully-qualified node name, e.g. /talos_agent
        node: String,
        /// One or more parameter names
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
    },
    /// Set a parameter value on a node (type is inferred from the value)
    SetParam {
        /// Fully-qualified node name, e.g. /talos_agent
        node: String,
        /// Parameter name
        name: String,
        /// New value, e.g. true, 42, 3.14, hello, "[1, 2, 3]"
        value: String,
    },
    /// Show a node's logger level, or set it when a level is given
    LogLevel {
        /// Fully-qualified node name, e.g. /talos_agent
        node: String,
        /// New level: unset, debug, info, warn, error or fatal
        level: Option<String>,
        /// Logger name (default: the node's own logger)
        #[arg(long)]
        logger: Option<String>,
    },
    /// Call an allow-listed service with a JSON request body
    Call {
        /// Service name, as listed in the agent's [services] allow-list
        service: String,
        /// Request body as JSON, e.g. '{"a": 20, "b": 22}'
        request: String,
    },
    /// Latch the agent's software stop: hold the joints and refuse joint commands
    ///
    /// Not an e-stop. It only affects joint commands sent through talos, and does
    /// nothing if the agent, the network or the computer is down. Exits non-zero
    /// if the agent did not confirm the latch or could not publish the hold.
    Stop,
    /// Clear the software stop; causes no motion and restores no control session
    ClearStop,
    /// Create a certificate and private key for QUIC, for an agent or a client
    #[cfg(feature = "quic")]
    GenCert {
        /// Directory for cert.pem and key.pem; existing files are never overwritten
        #[arg(short, long)]
        out: PathBuf,
    },
}

#[tokio::main]
async fn main() {
    // Rust ignores SIGPIPE, which makes `println!` panic once a pipe reader
    // like `head` exits. Restore the default so the CLI ends quietly instead.
    // SAFETY: resetting to SIG_DFL installs no Rust handler, and nothing else in
    // the CLI manages SIGPIPE.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();

    if let Err(e) = run(cli).await {
        eprintln!("error: {e}");
        process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(feature = "quic")]
    if let Command::GenCert { out } = &cli.command {
        let fingerprint = talos_common::transport::certs::write_self_signed(out)?;
        println!("certificate: {}", out.join("cert.pem").display());
        println!("private key: {}", out.join("key.pem").display());
        println!("fingerprint: {fingerprint}");
        return Ok(());
    }

    #[cfg(feature = "quic")]
    if let Some(ref addr) = cli.remote {
        let quic = talos_common::config::ClientConfig::load(cli.client_config.as_deref())?.quic;
        if quic.insecure {
            eprintln!("warning: insecure = true, the agent's identity is not checked");
        }
        let client = talos_common::session::QuicProtocolClient::connect(addr, &quic).await?;
        return run_with_client(client, cli.command, cli.json).await;
    }

    #[cfg(not(feature = "quic"))]
    if cli.remote.is_some() {
        return Err("this build was compiled without QUIC support (--remote not available)".into());
    }

    let client = UdsProtocolClient::connect(&cli.socket).await?;
    run_with_client(client, cli.command, cli.json).await
}

async fn run_with_client<C: ProtocolClient>(
    mut client: C,
    command: Command,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::ListTopics => commands::topics::list(&mut client, json).await?,
        Command::ListNodes => commands::nodes::list(&mut client, json).await?,
        Command::Graph { dot: _ } => commands::graph::dot(&mut client).await?,
        Command::Echo { topic, count } => {
            commands::echo::run(&mut client, topic, count, json).await?
        }
        Command::Record { topics, output } => {
            commands::record::run(&mut client, topics, output).await?
        }
        Command::Hz { topic, duration } => {
            commands::hz::run(&mut client, topic, duration, json).await?
        }
        Command::ListParams { node } => commands::parameters::list(&mut client, node, json).await?,
        Command::GetParam { node, names } => {
            commands::parameters::get(&mut client, node, names, json).await?
        }
        Command::SetParam { node, name, value } => {
            commands::parameters::set(&mut client, node, name, value).await?
        }
        Command::LogLevel {
            node,
            level,
            logger,
        } => commands::log_level::run(&mut client, node, level, logger.unwrap_or_default()).await?,
        Command::Call { service, request } => {
            commands::call::call(&mut client, service, request, json).await?
        }
        Command::Stop => commands::stop::stop(&mut client).await?,
        Command::ClearStop => commands::stop::clear(&mut client).await?,
        #[cfg(feature = "quic")]
        Command::GenCert { .. } => unreachable!("handled before connecting"),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use talos_common::error::Error;
    use talos_common::protocol::messages::{Request, Response};
    use talos_common::protocol::types::{TopicFrame, TopicSub};

    struct FakeClient {
        response: Option<Response>,
    }

    impl FakeClient {
        fn with_response(response: Response) -> Self {
            Self {
                response: Some(response),
            }
        }
    }

    impl ProtocolClient for FakeClient {
        async fn request(&mut self, _req: Request) -> Result<Response, Error> {
            self.response
                .take()
                .ok_or_else(|| Error::Config("no response queued".into()))
        }

        async fn subscribe(&mut self, _topics: &[String]) -> Result<Vec<TopicSub>, Error> {
            Ok(Vec::new())
        }

        async fn unsubscribe(&mut self, _topics: &[String]) -> Result<Vec<String>, Error> {
            Ok(Vec::new())
        }

        async fn recv_data(&mut self) -> Result<(String, TopicFrame), Error> {
            Err(Error::Config("no topic data queued".into()))
        }
    }

    #[tokio::test]
    async fn list_topics_error_response_returns_error() {
        let err = run_with_client(
            FakeClient::with_response(Response::Error("boom".into())),
            Command::ListTopics,
            false,
        )
        .await
        .expect_err("list topics error response should fail");

        assert_eq!(err.to_string(), "boom");
    }

    #[tokio::test]
    async fn list_nodes_error_response_returns_error() {
        let err = run_with_client(
            FakeClient::with_response(Response::Error("missing graph".into())),
            Command::ListNodes,
            false,
        )
        .await
        .expect_err("list nodes error response should fail");

        assert_eq!(err.to_string(), "missing graph");
    }

    #[tokio::test]
    async fn stop_succeeds_only_if_the_hold_was_published() {
        let stop = |hold_published, detail: &str| {
            let reply = Response::StopLatched {
                hold_published,
                detail: detail.into(),
            };
            run_with_client(FakeClient::with_response(reply), Command::Stop, false)
        };
        stop(true, "hold published for 2 joints").await.unwrap();
        let err = stop(false, "hold NOT published: joint state stale")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "software stop latched, but hold NOT published: joint state stale"
        );
    }

    #[tokio::test]
    async fn clear_stop_needs_the_agents_confirmation() {
        let clear = |latched| {
            let reply = Response::StopState { latched };
            run_with_client(FakeClient::with_response(reply), Command::ClearStop, false)
        };
        clear(false).await.unwrap();
        clear(true).await.unwrap_err();
    }
}
