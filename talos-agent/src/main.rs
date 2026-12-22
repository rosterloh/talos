use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use talos_agent::diagnostics::DiagnosticsPublisher;
use talos_agent::router::TopicRouter;
use talos_agent::server::RouterHandle;
use talos_agent::{GraphHandle, JointPublisher};
use talos_common::config::AgentConfig;
use tokio::sync::{Mutex, mpsc};
use tracing::{error, info};

#[derive(Parser)]
#[command(name = "talos-agent", about = "ROS 2 bridge agent for Talos")]
struct Cli {
    #[arg(short, long, help = "Path to agent config file")]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "talos_agent=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let config = AgentConfig::load_or_default(cli.config.as_deref())?;
    let config = Arc::new(config);

    let has_uds = config.transport.uds.is_some();
    let has_quic = config.transport.quic.is_some();

    info!(
        uds = has_uds,
        quic = has_quic,
        subscriptions = config.subscriptions.len(),
        "starting talos-agent"
    );

    if !has_uds && !has_quic {
        return Err(
            "no transport configured — set [transport.uds] or [transport.quic] in config".into(),
        );
    }

    #[cfg(feature = "quic")]
    if let Some(quic) = &config.transport.quic {
        if quic.insecure {
            tracing::warn!(
                "transport.quic.insecure is set: anyone who can reach {} can read topics, \
                 set parameters and move joints",
                quic.bind_addr
            );
        }
        // Checked here as well as in the listener, so bad files fail the start.
        if let (Some(cert), Some(key)) = (&quic.cert_path, &quic.key_path) {
            use talos_common::transport::certs;
            let (chain, _) = certs::load_cert_and_key(cert, key)?;
            info!(
                "agent certificate fingerprint (for server_fingerprints): {}",
                certs::fingerprint(&chain[0])
            );
        }
    }

    let mut topic_router = TopicRouter::new();
    for sub in &config.subscriptions {
        if let Some(hz) = sub.expected_hz {
            topic_router.set_expected_rate(&sub.topic, hz, sub.rate_tolerance_pct);
        }
        if let Some(ms) = sub.max_gap_ms {
            topic_router.set_max_gap(&sub.topic, ms);
        }
    }
    let router: RouterHandle = Arc::new(Mutex::new(topic_router));
    let joint_publisher: JointPublisher = Arc::new(Mutex::new(None));
    let graph_handle: GraphHandle = Arc::new(Mutex::new(None));
    let diagnostics_publisher: DiagnosticsPublisher = Arc::new(Mutex::new(None));
    let control = talos_agent::server::start_control(&config, &router, &joint_publisher).await;

    let shutdown = tokio::signal::ctrl_c();

    // ── UDS listener ──────────────────────────────────────────────────────────
    let uds_handle = if has_uds {
        let config = Arc::clone(&config);
        let router = Arc::clone(&router);
        let joint_pub = Arc::clone(&joint_publisher);
        let graph = Arc::clone(&graph_handle);
        let control = Arc::clone(&control);
        let h = tokio::spawn(async move {
            if let Err(e) =
                talos_agent::server::run(config, router, joint_pub, graph, control).await
            {
                error!("UDS server error: {e}");
            }
        });
        Some(h)
    } else {
        None
    };

    // ── QUIC listener ─────────────────────────────────────────────────────────
    #[cfg(feature = "quic")]
    let quic_handle = if has_quic {
        let config = Arc::clone(&config);
        let router = Arc::clone(&router);
        let joint_pub = Arc::clone(&joint_publisher);
        let graph = Arc::clone(&graph_handle);
        let control = Arc::clone(&control);
        let h = tokio::spawn(async move {
            if let Err(e) =
                talos_agent::server::run_quic(config, router, joint_pub, graph, control).await
            {
                error!("QUIC server error: {e}");
            }
        });
        Some(h)
    } else {
        None
    };

    #[cfg(not(feature = "quic"))]
    let quic_handle: Option<tokio::task::JoinHandle<()>> = None;

    // ── ROS 2 bridge ─────────────────────────────────────────────────────────
    // The bridge sends topic data through an mpsc channel instead of locking
    // the router directly, avoiding blocking_lock() in ROS 2 callbacks.
    let (bridge_tx, mut bridge_rx) = mpsc::unbounded_channel();

    let forward_handle = {
        let router = Arc::clone(&router);
        tokio::spawn(async move {
            while let Some(response) = bridge_rx.recv().await {
                router.lock().await.route(&response);
            }
        })
    };

    // Close a topic-stats window every second, then publish diagnostics.
    let _stats_handle = {
        let router = Arc::clone(&router);
        let diagnostics = Arc::clone(&diagnostics_publisher);
        let publish_diagnostics = config.diagnostics.is_some();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                interval.tick().await;
                let health = {
                    let mut router = router.lock().await;
                    router.tick_stats(std::time::Instant::now());
                    publish_diagnostics.then(|| router.topic_health())
                };
                if let Some(health) = health {
                    talos_agent::diagnostics::publish(&diagnostics, &health).await;
                }
            }
        })
    };

    let bridge_handle = {
        let config = Arc::clone(&config);
        let joint_pub = Arc::clone(&joint_publisher);
        let graph = Arc::clone(&graph_handle);
        let diagnostics = Arc::clone(&diagnostics_publisher);
        tokio::spawn(async move {
            if let Err(e) =
                talos_agent::bridge::run(config, bridge_tx, joint_pub, graph, diagnostics).await
            {
                error!("bridge error: {e}");
            }
        })
    };

    // ── Wait for first exit condition ─────────────────────────────────────────
    tokio::select! {
        _ = shutdown => {
            info!("received shutdown signal");
        }
        _ = async {
            if let Some(h) = uds_handle {
                let _ = h.await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            error!("UDS server exited unexpectedly");
        }
        _ = async {
            if let Some(h) = quic_handle {
                let _ = h.await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            error!("QUIC server exited unexpectedly");
        }
        _ = bridge_handle => {
            error!("bridge exited unexpectedly");
        }
        _ = forward_handle => {
            error!("bridge→router forwarding task exited unexpectedly");
        }
    }

    info!("talos-agent shut down");
    Ok(())
}
