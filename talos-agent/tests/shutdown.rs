//! The agent process must exit on SIGINT.
//!
//! Requires the ROS 2 Lyrical environment:
//!   pixi run -- cargo test -p talos-agent --test shutdown
//!
//! Runs the real binary: the hang this covers was in dropping `main`'s tokio
//! runtime, which waited forever for the thread spinning the ROS 2 executor.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Generous enough for a loaded CI runner.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Kills the agent if the test fails before it exits.
struct Agent(Child);

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_exit(agent: &mut Agent) -> ExitStatus {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = agent.0.try_wait().expect("wait for agent") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "agent still running {TIMEOUT:?} after SIGINT"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sigint_exits_with_a_client_connected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("agent.sock");
    let config = dir.path().join("agent.toml");
    std::fs::write(
        &config,
        format!("[transport.uds]\nsocket_path = {socket:?}\n"),
    )
    .expect("write config");

    let mut agent = Agent(
        Command::new(env!("CARGO_BIN_EXE_talos-agent"))
            .arg("--config")
            .arg(&config)
            .env("RUST_LOG", "talos_agent=info")
            .stdout(Stdio::piped())
            .spawn()
            .expect("start agent"),
    );

    // The bug needs the executor spinning. Keeps draining so the agent can't
    // block or fail on a full or closed pipe.
    let stdout = BufReader::new(agent.0.stdout.take().expect("agent stdout"));
    let (spinning_tx, spinning_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if line.contains("rclrs node spinning") {
                let _ = spinning_tx.send(());
            }
        }
    });
    spinning_rx
        .recv_timeout(TIMEOUT)
        .expect("agent never started spinning");
    let _client = UnixStream::connect(&socket).expect("connect client");

    let sent = Command::new("kill")
        .args(["-INT", &agent.0.id().to_string()])
        .status()
        .expect("run kill");
    assert!(sent.success(), "kill -INT failed");

    let status = wait_for_exit(&mut agent);
    assert!(status.success(), "agent exited with {status}");
}
