mod client;
mod input;
mod state;
mod stop;
mod ui;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{self, Event, KeyEventKind};
use ratatui::DefaultTerminal;
use talos_common::protocol::messages::Request;
use tokio::sync::mpsc;

use state::{AppState, StopCommand};

/// Parse `--socket <path>`, `--remote <addr:port>` and `--client-config <path>` from argv.
fn parse_args(args: &[String]) -> (Option<String>, Option<String>, Option<PathBuf>) {
    let mut socket = None::<String>;
    let mut remote = None::<String>;
    let mut client_config = None::<PathBuf>;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" | "-s" => {
                i += 1;
                if i < args.len() {
                    socket = Some(args[i].clone());
                }
            }
            "--remote" | "-r" => {
                i += 1;
                if i < args.len() {
                    remote = Some(args[i].clone());
                }
            }
            "--client-config" => {
                i += 1;
                if i < args.len() {
                    client_config = Some(PathBuf::from(&args[i]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    (socket, remote, client_config)
}

fn build_client_config(
    socket_path: Option<String>,
    remote_addr: Option<String>,
    #[cfg_attr(not(feature = "quic"), allow(unused_variables))] config_path: Option<&Path>,
) -> client::ClientConfig {
    #[cfg(feature = "quic")]
    if let Some(addr) = remote_addr {
        let settings = match talos_common::config::ClientConfig::load(config_path) {
            Ok(config) => config.quic,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        };
        if settings.insecure {
            eprintln!("warning: insecure = true, the agent's identity is not checked");
        }
        return client::ClientConfig::Quic { addr, settings };
    }
    #[cfg(not(feature = "quic"))]
    if remote_addr.is_some() {
        eprintln!("error: this build was compiled without QUIC support (--remote not available)");
        std::process::exit(1);
    }
    client::ClientConfig::Uds {
        socket_path: socket_path.unwrap_or_else(|| "/tmp/talos.sock".to_string()),
    }
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let (socket_path, remote_addr, config_path) = parse_args(&args);

    if socket_path.is_some() && remote_addr.is_some() {
        eprintln!("error: --socket and --remote are mutually exclusive");
        std::process::exit(1);
    }

    // Before the terminal switches screens, so its errors stay readable.
    let client_config = build_client_config(socket_path, remote_addr, config_path.as_deref());

    // Also installs a panic hook that restores the terminal before unwinding.
    let mut terminal = ratatui::init();

    let state = Arc::new(Mutex::new(AppState::default()));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Request>();

    // Spawn IPC client on tokio runtime
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (stop_tx, stop_rx) = mpsc::unbounded_channel::<StopCommand>();
    rt.spawn(stop::run(
        client_config.clone(),
        Arc::clone(&state),
        stop_rx,
    ));
    let client_state = Arc::clone(&state);
    rt.spawn(async move {
        client::run(client_config, client_state, cmd_rx).await;
    });

    let result = run_app(&mut terminal, &state, &cmd_tx, &stop_tx);

    ratatui::restore();
    result
}

fn run_app(
    terminal: &mut DefaultTerminal,
    state: &Arc<Mutex<AppState>>,
    cmd_tx: &mpsc::UnboundedSender<Request>,
    stop_tx: &mpsc::UnboundedSender<StopCommand>,
) -> io::Result<()> {
    let tick_rate = Duration::from_millis(50); // ~20 FPS

    loop {
        {
            let s = state.lock().unwrap();
            terminal.draw(|f| ui::draw(f, &s))?;
        }

        if event::poll(tick_rate)?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }

            let mut s = state.lock().unwrap();
            match input::handle_key_event(&mut s, cmd_tx, key) {
                input::AppAction::Quit => return Ok(()),
                input::AppAction::Stop(command) => {
                    if stop_tx.send(command).is_err() {
                        s.finish_stop_command(command, Err("stop connection ended".into()));
                    }
                }
                input::AppAction::Continue => {}
            }
        }
    }
}
