// tests/grpc_integration.rs
//
// Integration test for the gRPC Agent and Controller binaries (PLAINTEXT mode).
// We only exercise `ping` here to avoid requiring AWS credentials or S3 access.

use std::net::TcpStream;
use std::process::{Child, Command as StdCommand};
use std::thread;
use std::time::{Duration, Instant};

/// The port an agent reports in its line "sai3bench-agent listening (PLAINTEXT) on 127.0.0.1:PORT": started with
/// port 0, it binds a free port itself, so no other process can take it first.
fn reported_port(text: &str) -> Option<u16> {
    text.lines().find_map(|l| {
        l.split_once("listening (PLAINTEXT) on 127.0.0.1:")
            .and_then(|(_, p)| p.trim().parse().ok())
    })
}

/// Wait until the TCP port is connectable (agent is accepting) or timeout.
fn wait_for_port(addr: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if TcpStream::connect(addr).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Spawns the agent with `--listen` (PLAINTEXT), waits for readiness,
/// then runs the controller `ping` with `--insecure`.
#[test]
fn agent_and_controller_ping() {
    // 1) Start the agent on port 0 (PLAINTEXT): it binds a free port itself and says which
    let dir = tempfile::tempdir().unwrap();
    let said = dir.path().join("agent.out");
    let agent: Child = StdCommand::new(assert_cmd::cargo::cargo_bin!("sai3bench-agent"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .stdout(std::fs::File::create(&said).unwrap())
        .spawn()
        .expect("failed to spawn sai3bench-agent");

    // Ensure we kill the agent at the end of the test, even on panic
    struct Guard(Option<Child>);
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let _guard = Guard(Some(agent));

    // 2) Its port, as it says
    let start = Instant::now();
    let port = loop {
        if let Some(p) = reported_port(&std::fs::read_to_string(&said).unwrap_or_default()) {
            break p;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "agent did not say its port"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let addr = format!("127.0.0.1:{port}");

    // 3) Wait for the agent to be listening (up to 3 seconds)
    assert!(
        wait_for_port(&addr, Duration::from_secs(3)),
        "agent didn't start listening at {addr} in time"
    );

    // 4) Run the controller `ping` against the agent (plaintext/insecure is now default)
    let output = StdCommand::new(assert_cmd::cargo::cargo_bin!("sai3bench-ctl"))
        .arg("--agents")
        .arg(&addr)
        .arg("ping")
        .output()
        .expect("failed to run sai3bench-ctl");

    // 5) Assert success and that either stdout or stderr contains the "connected" line
    let out = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "controller ping failed\nstatus={:?}\nstdout=\n{}\nstderr=\n{}",
        output.status,
        out,
        err
    );
    assert!(
        out.contains(&format!("connected to {}", addr))
            || err.contains(&format!("connected to {}", addr)),
        "expected controller to print 'connected to {}'\nstdout=\n{}\nstderr=\n{}",
        addr,
        out,
        err
    );
}
