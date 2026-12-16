//! Distributed runs must never wait for ever.
//!
//! Every test starts REAL `sai3bench-agent` and `sai3bench-ctl` processes on 127.0.0.1
//! (free ports, small data in a temp directory) and gives the controller an overall time
//! limit, so a hang is a test failure and not a stuck suite. Processes started by a test are
//! killed when the test ends, also when it fails.
//!
//! Covered:
//! - #102: stages without `barrier_sync` complete (one agent, two agents, converted config);
//!   an agent that rejects its stages is reported with the agent's own reason.
//! - #106: a job with ONE stage completes, on a fresh agent and on one that already did a job.
//! - an agent that dies, or goes silent, in the middle of a run is reported by name;
//!   an agent that never answers (ping, pre-flight, READY) or closes its stream without
//!   finishing is reported by name after a bounded time (a small fake agent speaks gRPC).

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// A healthy run here takes well under 30 s; the limit only has to catch a hang.
const CTL_LIMIT: Duration = Duration::from_secs(90);

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// A running `sai3bench-agent` process with its own working/tmp directory.
struct Agent {
    child: Option<Child>,
    port: u16,
    id: String,
    work: PathBuf,
    log: PathBuf,
}

impl Agent {
    fn start(work: &Path, id: &str) -> Agent {
        std::fs::create_dir_all(work).unwrap();
        // A free port can be taken by another test between our probe and the agent's bind;
        // the agent then exits at once, so try again with another port.
        for attempt in 0..5 {
            let mut agent = Agent::spawn_on(work, id, free_port(), attempt);
            if agent.wait_listening() {
                return agent;
            }
        }
        panic!("no agent could be started");
    }

    /// Spawn an agent on `port` without waiting for it.
    fn spawn_on(work: &Path, id: &str, port: u16, attempt: u32) -> Agent {
        Agent::spawn_env(work, id, port, attempt, &[])
    }

    /// `start` with extra environment variables for the agent process.
    fn start_env(work: &Path, id: &str, env: &[(&str, &str)]) -> Agent {
        std::fs::create_dir_all(work).unwrap();
        for attempt in 0..5 {
            let mut agent = Agent::spawn_env(work, id, free_port(), attempt, env);
            if agent.wait_listening() {
                return agent;
            }
        }
        panic!("no agent could be started");
    }

    fn spawn_env(work: &Path, id: &str, port: u16, attempt: u32, env: &[(&str, &str)]) -> Agent {
        std::fs::create_dir_all(work).unwrap();
        let tmp = work.join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = work.join(format!("agent-{attempt}.log"));
        let out = std::fs::File::create(&log).unwrap();
        let err = out.try_clone().unwrap();
        let child = Command::new(assert_cmd::cargo::cargo_bin!("sai3bench-agent"))
            .args(["--listen", &format!("127.0.0.1:{port}"), "-v"])
            .current_dir(work)
            .env("TMPDIR", &tmp)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
            .expect("spawn sai3bench-agent");
        Agent {
            child: Some(child),
            port,
            id: id.to_string(),
            work: work.to_path_buf(),
            log,
        }
    }

    /// True once the agent accepts connections; false if it exited first (port taken).
    fn wait_listening(&mut self) -> bool {
        let t0 = Instant::now();
        loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                eprintln!("agent exited early ({status}), new port\n{}", self.agent_log());
                return false;
            }
            if TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return true;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(20),
                "agent did not listen\n{}",
                self.agent_log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn agent_log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn pid(&self) -> i32 {
        self.child.as_ref().unwrap().id() as i32
    }

    /// Wait until the agent has returned to Idle after `jobs` finished jobs (it stays in
    /// `Completed`/`Failed` for a few seconds and rejects a START that arrives earlier).
    fn wait_idle_after(&self, jobs: usize) {
        let t0 = Instant::now();
        while self.agent_log().matches("\u{2192} Idle").count() < jobs {
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "agent did not return to Idle after job {jobs}\n{}",
                self.agent_log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn kill(&mut self, sig: i32) {
        if let Some(mut c) = self.child.take() {
            // A stopped process must be continued to act on a catchable signal.
            unsafe { libc::kill(c.id() as i32, libc::SIGCONT) };
            unsafe { libc::kill(c.id() as i32, sig) };
            let t0 = Instant::now();
            while c.try_wait().unwrap().is_none() {
                if t0.elapsed() > Duration::from_secs(10) {
                    let _ = c.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = c.wait();
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.kill(libc::SIGTERM);
    }
}

/// How the job asks for barriers.
#[derive(Clone, Copy, PartialEq)]
enum Barrier {
    /// No `barrier_sync`, no stage `barrier:` block.
    None,
    /// `barrier_sync: {enabled: true}`.
    Enabled,
}

const PREP: &str = "    - {name: prep, order: 1, type: prepare, completion: tasks_done}\n";
fn exec(order: u32, secs: u32) -> String {
    format!(
        "    - {{name: exec{order}, order: {order}, type: execute, duration: {secs}s, completion: duration}}\n"
    )
}

/// Where a job's agent lives: (address, id).
type AgentSpec = (String, String);

fn specs(agents: &[&Agent]) -> Vec<AgentSpec> {
    agents.iter().map(|a| (a.address(), a.id.clone())).collect()
}

fn write_cfg(
    path: &Path,
    agents: &[&Agent],
    data: &Path,
    barrier: Barrier,
    stages: &str,
) -> PathBuf {
    write_cfg_for(path, &specs(agents), data, barrier, stages, "")
}

/// `extra` is more `distributed:` settings, indented by two spaces, one per line.
fn write_cfg_for(
    path: &Path,
    agents: &[AgentSpec],
    data: &Path,
    barrier: Barrier,
    stages: &str,
    extra: &str,
) -> PathBuf {
    let uri = format!("file://{}/", data.display());
    let agent_list: String = agents
        .iter()
        .map(|(addr, id)| format!("    - address: \"{addr}\"\n      id: \"{id}\"\n"))
        .collect();
    let barrier_yaml = match barrier {
        Barrier::None => "",
        Barrier::Enabled => "  barrier_sync:\n    enabled: true\n",
    };
    std::fs::write(
        path,
        format!(
            r#"target: "{uri}"
duration: 1s
concurrency: 2
prepare:
  prepare_strategy: sequential
  ensure_objects:
    - base_uri: "{uri}"
      count: 6
      size_spec: 1024
      fill: random
  cleanup: false
workload:
  - op: get
    path: "prepared-*.dat"
    weight: 100
distributed:
  agents:
{agent_list}  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: partitioned
{extra}{barrier_yaml}  stages:
{stages}"#,
        ),
    )
    .unwrap();
    path.to_path_buf()
}

/// A running `sai3bench-ctl`; killed when dropped.
struct Ctl {
    child: Option<Child>,
    out: Option<std::thread::JoinHandle<Vec<u8>>>,
    err: Option<std::thread::JoinHandle<Vec<u8>>>,
}

impl Ctl {
    fn spawn(args: &[&str], cwd: &Path) -> Ctl {
        std::fs::create_dir_all(cwd).unwrap();
        let mut child = Command::new(assert_cmd::cargo::cargo_bin!("sai3bench-ctl"))
            .args(args)
            .current_dir(cwd)
            .env("TMPDIR", cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sai3bench-ctl");
        let mut so = child.stdout.take().unwrap();
        let mut se = child.stderr.take().unwrap();
        let out = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = so.read_to_end(&mut b);
            b
        });
        let err = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = se.read_to_end(&mut b);
            b
        });
        Ctl {
            child: Some(child),
            out: Some(out),
            err: Some(err),
        }
    }

    /// Wait for the controller to exit on its own. Past `limit` it is killed and the test
    /// fails: that is a hang.
    fn finish(mut self, limit: Duration, logs: impl Fn() -> String) -> Output {
        let mut child = self.child.take().unwrap();
        let t0 = Instant::now();
        let mut hung = false;
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if t0.elapsed() > limit {
                unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
                hung = true;
                break child.wait().unwrap();
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let out = Output {
            status,
            stdout: self.out.take().unwrap().join().unwrap(),
            stderr: self.err.take().unwrap().join().unwrap(),
        };
        if hung {
            panic!(
                "sai3bench-ctl still running after {limit:?} (a hang)\nstdout:\n{}\nstderr:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
                logs()
            );
        }
        out
    }
}

impl Drop for Ctl {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            unsafe { libc::kill(c.id() as i32, libc::SIGKILL) };
            let _ = c.wait();
        }
    }
}

fn agent_logs(agents: &[&Agent]) -> String {
    agents
        .iter()
        .map(|a| format!("--- agent {} log\n{}", a.id, a.agent_log()))
        .collect()
}

/// Run `sai3bench-ctl <args>` in `cwd` to its end, within `limit`.
fn run_ctl(args: &[&str], cwd: &Path, limit: Duration, agents: &[&Agent]) -> Output {
    Ctl::spawn(args, cwd).finish(limit, || agent_logs(agents))
}

fn run_job(cfg: &Path, tag: &str, agents: &[&Agent]) -> Output {
    let cwd = ctl_cwd(agents[0], tag);
    run_ctl(
        &["run", "--config", cfg.to_str().unwrap(), "--start-delay", "0"],
        &cwd,
        CTL_LIMIT,
        agents,
    )
}

fn ctl_cwd(agent: &Agent, tag: &str) -> PathBuf {
    agent.work.join(format!("ctl-{tag}"))
}

fn text_of(out: &Output, agents: &[&Agent]) -> String {
    let logs = agent_logs(agents);
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}\n{logs}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn assert_job_ok(out: &Output, agents: &[&Agent]) {
    assert!(out.status.success(), "job failed: {}", text_of(out, agents));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Test PASSED") || stderr.contains("Test PASSED"),
        "no pass message: {}",
        text_of(out, agents)
    );
}

/// The `Results saved to:` directory printed by the controller (relative to its cwd).
fn results_dir(out: &Output, cwd: &Path) -> PathBuf {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find(|l| l.contains("Results saved to:"))
        .unwrap_or_else(|| panic!("no results directory in:\n{stdout}"));
    cwd.join(line.split("Results saved to:").nth(1).unwrap().trim())
}

fn stage_tsvs(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with("_results.tsv"))
        .collect();
    v.sort();
    v
}

// ---------------------------------------------------------------------------------------
// #102: stages without barrier_sync
// ---------------------------------------------------------------------------------------

/// The legacy single-agent config of the issue, converted by `sai3bench-ctl convert`
/// (preflight, prepare, execute; no `barrier:`), must run to the end.
#[test]
fn converted_config_without_barrier_sync_completes() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    let agent = Agent::start(&work.join("a1"), "agent-1");

    let cfg = work.join("l1.yaml");
    std::fs::write(
        &cfg,
        format!(
            r#"target: "file://{d}/"
duration: "2s"
concurrency: 2
prepare:
  ensure_objects:
    - base_uri: "file://{d}/"
      count: 8
      min_size: 4096
      max_size: 4096
      fill: random
workload:
  - op: get
    path: "prepared-*.dat"
    weight: 100
distributed:
  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: random
  agents:
    - address: "{addr}"
      id: "agent-1"
"#,
            d = data.display(),
            addr = agent.address()
        ),
    )
    .unwrap();
    let conv = run_ctl(
        &["convert", "--config", cfg.to_str().unwrap()],
        work,
        Duration::from_secs(30),
        &[&agent],
    );
    assert!(conv.status.success(), "convert: {}", text_of(&conv, &[&agent]));
    let converted = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        converted.contains("preflight") && !converted.contains("\n  barrier_sync"),
        "the converted file has stages and no barrier_sync:\n{converted}"
    );

    let out = run_job(&cfg, "convert", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    let tsvs = stage_tsvs(&results_dir(&out, &ctl_cwd(&agent, "convert")));
    assert_eq!(tsvs.len(), 3, "one results file per stage: {tsvs:?}");
}

/// Two agents, stages, no barrier configuration: both finish every stage.
#[test]
fn two_agents_without_barrier_sync_complete() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    let a1 = Agent::start(&work.join("a1"), "agent-1");
    let a2 = Agent::start(&work.join("a2"), "agent-2");
    let agents = [&a1, &a2];
    let stages = format!("{PREP}{}", exec(2, 1));
    let cfg = write_cfg(&work.join("job.yaml"), &agents, &data, Barrier::None, &stages);
    let out = run_job(&cfg, "two", &agents);
    assert_job_ok(&out, &agents);
    let tsvs = stage_tsvs(&results_dir(&out, &ctl_cwd(&a1, "two")));
    assert_eq!(tsvs.len(), 2, "one results file per stage: {tsvs:?}");
}

/// An agent that cannot use its stages says why; the controller prints THAT reason
/// (not "no response") and exits non-zero soon after the agent reported it.
#[test]
fn rejected_stages_are_reported_with_the_agents_reason() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    let agent = Agent::start(&work.join("a1"), "agent-1");
    // Two stages with the same name: the agent refuses them.
    let stages = format!(
        "{}{}",
        exec(1, 1),
        "    - {name: exec1, order: 2, type: execute, duration: 1s, completion: duration}\n"
    );
    let cfg = write_cfg(&work.join("job.yaml"), &[&agent], &data, Barrier::None, &stages);
    let t0 = Instant::now();
    let out = run_job(&cfg, "dup", &[&agent]);
    let text = text_of(&out, &[&agent]);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("duplicate stage name"),
        "the controller must print the agent's reason:\n{text}"
    );
    assert!(
        !text.contains("no response"),
        "the agent answered, it is not 'no response':\n{text}"
    );
    assert!(
        text.contains("failed during startup") && !text.contains("failed configuration validation"),
        "the wording must fit a failure of the first stage too:\n{text}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(25),
        "the controller must not wait for its startup timeout ({:?}):\n{text}",
        t0.elapsed()
    );
}

// ---------------------------------------------------------------------------------------
// #106: a job with one stage
// ---------------------------------------------------------------------------------------

fn make_objects(data: &Path) {
    for i in 0..6 {
        std::fs::write(data.join(format!("prepared-{i:08}.dat")), vec![7u8; 1024]).unwrap();
    }
}

fn one_stage_job(barrier: Barrier, tag: &str) {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");

    // Job 1 gives the agent a past: two stages.
    let cfg0 = write_cfg(
        &work.join("job0.yaml"),
        &[&agent],
        &data,
        barrier,
        &format!("{}{}", exec(1, 1), exec(2, 1)),
    );
    assert_job_ok(&run_job(&cfg0, &format!("{tag}0"), &[&agent]), &[&agent]);
    agent.wait_idle_after(1);

    // Job 2 on the agent that already did a job: ONE execute stage.
    let cfg1 = write_cfg(&work.join("job1.yaml"), &[&agent], &data, barrier, &exec(1, 1));
    let out = run_job(&cfg1, &format!("{tag}1"), &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert_eq!(stage_tsvs(&results_dir(&out, &ctl_cwd(&agent, &format!("{tag}1")))).len(), 1);
}

#[test]
fn single_stage_job_with_barrier_sync_completes_on_a_used_agent() {
    one_stage_job(Barrier::Enabled, "e");
}

#[test]
fn single_stage_job_without_barrier_sync_completes_on_a_used_agent() {
    one_stage_job(Barrier::None, "n");
}

fn fresh_agent_one_stage(barrier: Barrier) {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    // Objects for the GET stage are made directly, no job is needed first.
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg(&work.join("job.yaml"), &[&agent], &data, barrier, &exec(1, 1));
    let out = run_job(&cfg, "fresh", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert_eq!(stage_tsvs(&results_dir(&out, &ctl_cwd(&agent, "fresh"))).len(), 1);
}

#[test]
fn single_stage_job_with_barrier_sync_completes_on_a_fresh_agent() {
    fresh_agent_one_stage(Barrier::Enabled);
}

#[test]
fn single_stage_job_without_barrier_sync_completes_on_a_fresh_agent() {
    fresh_agent_one_stage(Barrier::None);
}

/// A job that only prepares (its last stage is not an execute stage) is complete and
/// successful when its stage is done.
#[test]
fn single_prepare_stage_job_completes() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg(&work.join("job.yaml"), &[&agent], &data, Barrier::None, PREP);
    let out = run_job(&cfg, "prep", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    let prepared = std::fs::read_dir(&data)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("prepared-"))
        .count();
    assert_eq!(prepared, 6, "prepared objects");
}

// ---------------------------------------------------------------------------------------
// An agent that dies, or stops answering, in the middle of a stage
// ---------------------------------------------------------------------------------------

/// Start a long execute stage and wait until the agent is running it.
fn start_long_stage(extra: &str) -> (TempDir, Agent, Ctl) {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().to_path_buf();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg_for(
        &work.join("job.yaml"),
        &specs(&[&agent]),
        &data,
        Barrier::None,
        &exec(1, 120),
        extra,
    );
    let ctl = Ctl::spawn(
        &["run", "--config", cfg.to_str().unwrap(), "--start-delay", "0"],
        &ctl_cwd(&agent, "long"),
    );
    let t0 = Instant::now();
    while !agent.agent_log().contains("Executing EXECUTE stage") {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "stage did not start\n{}",
            agent.agent_log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    (tmp, agent, ctl)
}

fn assert_failed_naming_agent(out: &Output, agent: &Agent, t0: Instant, limit: Duration) {
    let text = text_of(out, &[agent]);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&agent.id)
            || String::from_utf8_lossy(&out.stdout).contains(&format!("{}:", agent.id))
            || String::from_utf8_lossy(&out.stdout).contains(&format!("Agent {}", agent.id)),
        "the message must name the agent:\n{text}"
    );
    assert!(t0.elapsed() < limit, "took {:?}:\n{text}", t0.elapsed());
}

#[test]
fn agent_killed_in_the_middle_of_a_stage_is_reported() {
    let (_tmp, mut agent, ctl) = start_long_stage("");
    let t0 = Instant::now();
    agent.kill(libc::SIGKILL);
    let out = ctl.finish(Duration::from_secs(60), || agent_logs(&[&agent]));
    assert_failed_naming_agent(&out, &agent, t0, Duration::from_secs(40));
    let text = text_of(&out, &[&agent]);
    assert!(
        text.contains("failed: the agent stopped or the connection to it was lost ("),
        "the message must open with plain words, the technical text after them:\n{text}"
    );
}

/// A stopped process keeps its TCP connection but answers nothing, not even HTTP/2 PINGs:
/// the gRPC keepalive (here 2 s + 2 s) ends the wait and the controller names the agent.
#[test]
fn agent_that_stops_answering_in_the_middle_of_a_stage_is_reported() {
    let (_tmp, agent, ctl) =
        start_long_stage("  grpc_keepalive_interval: 2\n  grpc_keepalive_timeout: 2\n");
    let t0 = Instant::now();
    unsafe { libc::kill(agent.pid(), libc::SIGSTOP) };
    let out = ctl.finish(Duration::from_secs(60), || agent_logs(&[&agent]));
    unsafe { libc::kill(agent.pid(), libc::SIGCONT) };
    assert_failed_naming_agent(&out, &agent, t0, Duration::from_secs(45));
}

// ---------------------------------------------------------------------------------------
// A fake agent that misbehaves in one chosen way
// ---------------------------------------------------------------------------------------

mod fake_agent {
    use sai3_bench::pb::iobench::agent_server::{Agent as AgentRpc, AgentServer};
    use sai3_bench::pb::iobench::*;
    use std::pin::Pin;
    use tokio_stream::{Stream, StreamExt};
    use tonic::{Request, Response, Status};

    #[derive(Clone, Copy)]
    pub enum Behaviour {
        /// `Ping` is never answered (the TCP connection is accepted).
        PingNeverAnswered,
        /// Pre-flight validation never answers.
        PreflightNeverAnswers,
        /// The workload stream opens but READY never comes.
        NoReady,
        /// READY, then the stream is closed without the agent having finished.
        ReadyThenClose,
    }

    type Out = Pin<Box<dyn Stream<Item = Result<LiveStats, Status>> + Send>>;

    struct Fake(Behaviour);

    fn ready() -> LiveStats {
        LiveStats {
            agent_id: "agent-1".into(),
            status: 1,
            ..Default::default()
        }
    }

    #[tonic::async_trait]
    impl AgentRpc for Fake {
        async fn ping(&self, _: Request<Empty>) -> Result<Response<PingReply>, Status> {
            if matches!(self.0, Behaviour::PingNeverAnswered) {
                std::future::pending::<()>().await;
            }
            Ok(Response::new(PingReply {
                version: env!("CARGO_PKG_VERSION").to_string(),
            }))
        }
        async fn run_get(&self, _: Request<RunGetRequest>) -> Result<Response<OpSummary>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn run_put(&self, _: Request<RunPutRequest>) -> Result<Response<OpSummary>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn run_workload(
            &self,
            _: Request<RunWorkloadRequest>,
        ) -> Result<Response<WorkloadSummary>, Status> {
            Err(Status::unimplemented("fake"))
        }
        type RunWorkloadWithLiveStatsStream = Out;
        async fn run_workload_with_live_stats(
            &self,
            _: Request<RunWorkloadRequest>,
        ) -> Result<Response<Out>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn abort_workload(&self, _: Request<Empty>) -> Result<Response<Empty>, Status> {
            Ok(Response::new(Empty {}))
        }
        type ExecuteWorkloadStream = Out;
        async fn execute_workload(
            &self,
            _: Request<tonic::Streaming<ControlMessage>>,
        ) -> Result<Response<Out>, Status> {
            let out: Out = match self.0 {
                Behaviour::ReadyThenClose => Box::pin(
                    tokio_stream::iter(vec![Ok(ready())]).chain(
                        tokio_stream::once(())
                            .then(|_| tokio::time::sleep(std::time::Duration::from_secs(1)))
                            .filter_map(|_| None::<Result<LiveStats, Status>>),
                    ),
                ),
                _ => Box::pin(tokio_stream::pending::<Result<LiveStats, Status>>()),
            };
            Ok(Response::new(out))
        }
        async fn pre_flight_validation(
            &self,
            _: Request<PreFlightRequest>,
        ) -> Result<Response<PreFlightResponse>, Status> {
            if matches!(self.0, Behaviour::PreflightNeverAnswers) {
                std::future::pending::<()>().await;
            }
            Ok(Response::new(PreFlightResponse {
                passed: true,
                ..Default::default()
            }))
        }
        async fn report_barrier_ready(
            &self,
            _: Request<BarrierRequest>,
        ) -> Result<Response<BarrierResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }
        async fn query_agent_status(
            &self,
            _: Request<AgentQueryRequest>,
        ) -> Result<Response<AgentQueryResponse>, Status> {
            Err(Status::unimplemented("fake"))
        }
    }

    /// Runs until dropped. The port is known before this returns (the socket is bound once).
    pub struct FakeAgent {
        pub port: u16,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeAgent {
        pub fn start(behaviour: Behaviour) -> FakeAgent {
            let (tx_port, rx_port) = std::sync::mpsc::channel();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let thread = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    tx_port.send(listener.local_addr().unwrap().port()).unwrap();
                    let incoming = tonic::transport::server::TcpIncoming::from(listener);
                    let _ = tonic::transport::Server::builder()
                        .add_service(AgentServer::new(Fake(behaviour)))
                        .serve_with_incoming_shutdown(incoming, async {
                            let _ = stopped.await;
                        })
                        .await;
                });
                rt.shutdown_background();
            });
            FakeAgent {
                port: rx_port.recv().unwrap(),
                stop: Some(stop),
                thread: Some(thread),
            }
        }
    }

    impl Drop for FakeAgent {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

/// Run a job against a fake agent; returns the output and how long the controller took.
fn run_against_fake(
    behaviour: fake_agent::Behaviour,
    extra: &str,
    limit: Duration,
) -> (Output, Duration) {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let fake = fake_agent::FakeAgent::start(behaviour);
    let spec = vec![(format!("127.0.0.1:{}", fake.port), "agent-1".to_string())];
    let cfg = write_cfg_for(
        &work.join("job.yaml"),
        &spec,
        &data,
        Barrier::None,
        &exec(1, 1),
        extra,
    );
    let t0 = Instant::now();
    let out = run_ctl(
        &["run", "--config", cfg.to_str().unwrap(), "--start-delay", "0"],
        &work.join("ctl"),
        limit,
        &[],
    );
    (out, t0.elapsed())
}

fn all_text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A TCP peer that accepts the connection and then never says anything: the controller must
/// give up on the ping after its short limit, although gRPC keepalive is set to an hour.
#[test]
fn agent_that_never_answers_ping_is_reported() {
    let (out, took) = run_against_fake(
        fake_agent::Behaviour::PingNeverAnswered,
        "  grpc_keepalive_interval: 3600\n  grpc_keepalive_timeout: 3600\n",
        Duration::from_secs(60),
    );
    let text = all_text(&out);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(
        text.contains("agent-1") && text.contains("ping"),
        "must name the agent and the ping:\n{text}"
    );
    assert!(took < Duration::from_secs(30), "took {took:?}:\n{text}");
}

#[test]
fn agent_that_never_answers_preflight_is_reported() {
    let (out, took) = run_against_fake(
        fake_agent::Behaviour::PreflightNeverAnswers,
        "  agent_ready_timeout: 3\n  grpc_keepalive_interval: 3600\n  grpc_keepalive_timeout: 3600\n",
        Duration::from_secs(60),
    );
    let text = all_text(&out);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(
        text.contains("agent-1") && text.contains("pre-flight") && text.contains("3s"),
        "must name the agent, the step and the limit:\n{text}"
    );
    assert!(took < Duration::from_secs(30), "took {took:?}:\n{text}");
}

#[test]
fn agent_that_never_sends_ready_is_reported() {
    let (out, took) = run_against_fake(
        fake_agent::Behaviour::NoReady,
        "  agent_ready_timeout: 3\n",
        Duration::from_secs(90),
    );
    let text = all_text(&out);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(
        text.contains("agent-1") && text.contains("did not send READY within 3s"),
        "must name the agent and what was awaited:\n{text}"
    );
    assert!(
        !text.contains("no response"),
        "the reason is known, it is not 'no response':\n{text}"
    );
    assert!(took < Duration::from_secs(30), "took {took:?}:\n{text}");
}

#[test]
fn agent_that_closes_its_stream_without_finishing_is_reported() {
    let (out, took) = run_against_fake(
        fake_agent::Behaviour::ReadyThenClose,
        "",
        Duration::from_secs(90),
    );
    let text = all_text(&out);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(
        text.contains("agent-1") && text.contains("closed its stream"),
        "must name the agent and what happened:\n{text}"
    );
    assert!(took < Duration::from_secs(45), "took {took:?}:\n{text}");
}

/// Two jobs back to back on one agent: the second must not be refused because the agent is
/// still finishing the first (#107).
#[test]
fn second_job_right_after_the_first_is_accepted() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg(&work.join("job.yaml"), &[&agent], &data, Barrier::None, &exec(1, 1));
    assert_job_ok(&run_job(&cfg, "b1", &[&agent]), &[&agent]);
    let t0 = Instant::now();
    let out = run_job(&cfg, "b2", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert!(
        !agent.agent_log().contains("Agent is busy"),
        "second job refused:\n{}",
        agent.agent_log()
    );
    assert!(t0.elapsed() < Duration::from_secs(20), "took {:?}", t0.elapsed());
}

/// A barrier is released as soon as the agent reports it: a 1 s job takes a few seconds
/// (the agent reports for at least 3 s after finishing), not 10 s more for a countdown that
/// stage runs do not use.
#[test]
fn a_short_job_is_not_held_back_by_a_start_countdown() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg(&work.join("job.yaml"), &[&agent], &data, Barrier::Enabled, &exec(1, 1));
    let t0 = Instant::now();
    let out = run_job(&cfg, "fast", &[&agent]);
    let took = t0.elapsed();
    assert_job_ok(&out, &[&agent]);
    assert!(took < Duration::from_secs(9), "a 1 s job took {took:?}");
}

/// The controller may be started a moment before its agent is accepting connections. It
/// must keep trying for a few seconds instead of failing at once with "transport error".
#[test]
fn controller_started_just_before_its_agent_waits_for_it() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let port = free_port();
    let spec = vec![(format!("127.0.0.1:{port}"), "agent-1".to_string())];
    let cfg = write_cfg_for(&work.join("job.yaml"), &spec, &data, Barrier::Enabled, &exec(1, 1), "");
    let ctl = Ctl::spawn(
        &["run", "--config", cfg.to_str().unwrap(), "--start-delay", "0"],
        &work.join("ctl"),
    );
    // Nothing listens on the port yet; the controller's first attempts are refused.
    std::thread::sleep(Duration::from_millis(1500));
    let mut agent = Agent::spawn_on(&work.join("a1"), "agent-1", port, 0);
    assert!(agent.wait_listening(), "port taken by another test");
    let out = ctl.finish(Duration::from_secs(60), || agent_logs(&[&agent]));
    assert_job_ok(&out, &[&agent]);
}

/// The moment a TCP connection to the agent's port succeeds, the agent must be serving gRPC
/// on that very socket. (It used to probe-bind the port, release it and bind again, so a client
/// that connected in between was reset and the next client was refused: the controller's
/// "transport error" when it started right after the agent.)
#[test]
fn agent_serves_on_the_socket_that_first_accepts_a_connection() {
    use std::io::Write;
    const H2_PREFACE_AND_EMPTY_SETTINGS: &[u8] =
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00";
    let tmp = TempDir::new().unwrap();
    for round in 0..40 {
        let port = free_port();
        let mut child = Command::new(assert_cmd::cargo::cargo_bin!("sai3bench-agent"))
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .current_dir(tmp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sai3bench-agent");
        // Connect as early as possible (no sleeping), then speak HTTP/2 at once.
        let t0 = Instant::now();
        let verdict = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Err(format!("agent exited early: {status} (port taken by another test)"));
            }
            if let Ok(mut c) = TcpStream::connect(("127.0.0.1", port)) {
                c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut buf = [0u8; 9];
                let got = c
                    .write_all(H2_PREFACE_AND_EMPTY_SETTINGS)
                    .and_then(|_| c.read_exact(&mut buf));
                break got.map_err(|e| format!("first connection was not served: {e}"));
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "agent did not listen");
        };
        unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
        let _ = child.wait();
        if let Err(e) = verdict {
            if e.starts_with("agent exited early") {
                continue; // somebody else's port; not what is tested
            }
            panic!("round {round}: {e}");
        }
    }
}

// ---------------------------------------------------------------------------------------
// Which connection may act on which job
// ---------------------------------------------------------------------------------------

mod raw {
    use sai3_bench::pb::iobench::agent_client::AgentClient;
    use sai3_bench::pb::iobench::control_message::Command;
    use sai3_bench::pb::iobench::{ControlMessage, Empty, LiveStats};
    use std::time::Duration;
    use tokio_stream::wrappers::ReceiverStream;

    /// A hand-made controller connection to an agent (one `ExecuteWorkload` stream).
    pub struct Conn {
        rt: tokio::runtime::Runtime,
        tx: Option<tokio::sync::mpsc::Sender<ControlMessage>>,
        rx: Option<tonic::Streaming<LiveStats>>,
    }

    impl Conn {
        pub fn open(addr: &str) -> Conn {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let addr = format!("http://{addr}");
            let stream = rt.block_on(async move {
                let mut client = AgentClient::connect(addr).await.expect("connect");
                client
                    .execute_workload(ReceiverStream::new(rx))
                    .await
                    .expect("open stream")
                    .into_inner()
            });
            Conn {
                rt,
                tx: Some(tx),
                rx: Some(stream),
            }
        }

        pub fn send(&self, command: Command, agent_id: &str, config_yaml: &str) {
            let msg = ControlMessage {
                command: command as i32,
                agent_id: agent_id.to_string(),
                config_yaml: config_yaml.to_string(),
                shared_storage: true,
                num_agents: 1,
                ..Default::default()
            };
            let tx = self.tx.as_ref().unwrap().clone();
            self.rt.block_on(async move {
                let _ = tx.send(msg).await;
            });
        }

        /// The next message, or None after `limit` / at the end of the stream.
        pub fn next(&mut self, limit: Duration) -> Option<LiveStats> {
            let rx = self.rx.as_mut().unwrap();
            self.rt.block_on(async {
                match tokio::time::timeout(limit, rx.message()).await {
                    Ok(Ok(m)) => m,
                    _ => None,
                }
            })
        }

        /// Messages until one has `status`; None if the stream ends or `limit` passes first.
        pub fn until_status(&mut self, status: i32, limit: Duration) -> Option<LiveStats> {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < limit {
                match self.next(Duration::from_millis(500)) {
                    Some(m) if m.status == status => return Some(m),
                    Some(_) => {}
                    None => {
                        if t0.elapsed() >= limit {
                            break;
                        }
                    }
                }
            }
            None
        }

        /// Call the separate abort RPC, as a controller does when its run fails.
        pub fn abort_rpc(&self, addr: &str) {
            let addr = format!("http://{addr}");
            self.rt.block_on(async move {
                let mut client = AgentClient::connect(addr).await.expect("connect");
                client.abort_workload(Empty {}).await.expect("abort");
            });
        }

        /// Close the stream (the controller "went away").
        pub fn close(mut self) {
            self.tx = None;
            self.rx = None;
        }
    }
}

fn cfg_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Many empty files make the agent's validation of `file://.../prepared-*.dat` slow.
fn make_many_objects(dir: &Path, n: usize) {
    for i in 0..n {
        std::fs::File::create(dir.join(format!("prepared-{i:08}.dat"))).unwrap();
    }
}

/// A controller that goes away while the agent is still validating its job must not leave the
/// agent "busy" for ever.
#[test]
fn agent_is_free_again_when_the_controller_leaves_during_validation() {
    use raw::Conn;
    use sai3_bench::pb::iobench::control_message::Command;
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let big = work.join("big");
    std::fs::create_dir(&big).unwrap();
    make_many_objects(&big, 150_000);
    let small = work.join("small");
    std::fs::create_dir(&small).unwrap();
    make_objects(&small);
    let agent = Agent::start(&work.join("a1"), "agent-1");

    // A job whose validation lists 150 000 files.
    let cfg = write_cfg(&work.join("slow.yaml"), &[&agent], &big, Barrier::None, &exec(1, 1));
    let yaml = cfg_text(&cfg).replace(
        "path: \"prepared-*.dat\"",
        &format!("path: \"file://{}/prepared-*.dat\"", big.display()),
    );
    let conn = Conn::open(&agent.address());
    conn.send(Command::Start, "agent-1", &yaml);
    std::thread::sleep(Duration::from_millis(30));
    conn.close(); // the controller leaves while the agent validates

    // Give the validation time to end, then a normal job must be accepted.
    std::thread::sleep(Duration::from_secs(4));
    let cfg2 = write_cfg(&work.join("ok.yaml"), &[&agent], &small, Barrier::Enabled, &exec(1, 1));
    let out = run_job(&cfg2, "after-validation", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert!(
        !agent.agent_log().contains("Agent is busy"),
        "agent stayed busy:\n{}",
        agent.agent_log()
    );
}

/// An execute stage over data that is not there: the job fails at run time.
fn failing_job_yaml(work: &Path, agent: &Agent, empty: &Path) -> String {
    let cfg = write_cfg(&work.join("fail.yaml"), &[agent], empty, Barrier::None, &exec(1, 1));
    cfg_text(&cfg)
}

/// A job that failed gives the agent back at once; the next job does not have to wait for
/// the old connection to be flushed or closed.
#[test]
fn agent_accepts_a_job_while_the_connection_of_a_failed_job_is_still_open() {
    use raw::Conn;
    use sai3_bench::pb::iobench::control_message::Command;
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let empty = work.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");

    let mut a = Conn::open(&agent.address());
    a.send(Command::Start, "agent-1", &failing_job_yaml(work, &agent, &empty));
    let err = a.until_status(3, Duration::from_secs(30));
    assert!(err.is_some(), "job A must fail:\n{}", agent.agent_log());
    // Connection A stays open. Job B must be accepted at once.
    let cfg = write_cfg(&work.join("b.yaml"), &[&agent], &data, Barrier::Enabled, &exec(1, 1));
    let out = run_job(&cfg, "b-after-failed", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert!(!agent.agent_log().contains("Agent is busy"), "{}", agent.agent_log());
    a.close();
}

/// What a failed job leaves behind (its stats writer wakes up 5 s later) must not mark the
/// next job failed.
#[test]
fn a_failed_job_does_not_fail_the_job_that_follows_it() {
    use raw::Conn;
    use sai3_bench::pb::iobench::control_message::Command;
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let empty = work.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");

    let mut a = Conn::open(&agent.address());
    a.send(Command::Start, "agent-1", &failing_job_yaml(work, &agent, &empty));
    assert!(a.until_status(3, Duration::from_secs(30)).is_some(), "job A must fail");
    a.close();

    // Job B runs for longer than A's 5 s flush delay.
    let cfg = write_cfg(&work.join("b.yaml"), &[&agent], &data, Barrier::Enabled, &exec(1, 9));
    let out = run_job(&cfg, "b-long", &[&agent]);
    assert_job_ok(&out, &[&agent]);
}

/// The abort call watches the aborted job for 15 s. That must not touch the job that follows it.
#[test]
fn an_aborted_job_does_not_reset_the_job_that_follows_it() {
    use raw::Conn;
    use sai3_bench::pb::iobench::control_message::Command;
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");

    let first = write_cfg(&work.join("a.yaml"), &[&agent], &data, Barrier::Enabled, &exec(1, 2));
    let mut a = Conn::open(&agent.address());
    a.send(Command::Start, "agent-1", &cfg_text(&first));
    let t0 = Instant::now();
    while !agent.agent_log().contains("Executing EXECUTE stage") {
        assert!(t0.elapsed() < Duration::from_secs(60), "{}", agent.agent_log());
        let _ = a.next(Duration::from_millis(100));
    }
    a.abort_rpc(&agent.address());
    // The agent is given back 5 s after the abort at the latest.
    std::thread::sleep(Duration::from_secs(6));
    a.close();

    // Job B is still running 15 s after the abort.
    let cfg = write_cfg(&work.join("b.yaml"), &[&agent], &data, Barrier::Enabled, &exec(1, 13));
    let out = run_job(&cfg, "after-abort", &[&agent]);
    assert_job_ok(&out, &[&agent]);
}

/// A connection that has no job (or only some other connection's job) must not stop,
/// reset or release the job that is running.
#[test]
fn a_connection_without_a_job_cannot_stop_the_running_job() {
    use raw::Conn;
    use sai3_bench::pb::iobench::control_message::Command;
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");

    let cfg = write_cfg(&work.join("b.yaml"), &[&agent], &data, Barrier::Enabled, &exec(1, 8));
    let ctl = Ctl::spawn(
        &["run", "--config", cfg.to_str().unwrap(), "--start-delay", "0"],
        &ctl_cwd(&agent, "running"),
    );
    let t0 = Instant::now();
    while !agent.agent_log().contains("Executing EXECUTE stage") {
        assert!(t0.elapsed() < Duration::from_secs(60), "{}", agent.agent_log());
        std::thread::sleep(Duration::from_millis(100));
    }
    // A stranger: no job of its own.
    let mut c = Conn::open(&agent.address());
    c.send(Command::Reset, "agent-1", "");
    c.send(Command::Goodbye, "agent-1", "");
    let _ = c.next(Duration::from_millis(500));
    c.close();
    // A second stranger whose START is refused (the agent is busy) and then goes away.
    let mut d = Conn::open(&agent.address());
    d.send(Command::Start, "agent-1", &cfg_text(&cfg));
    let refused = d.until_status(3, Duration::from_secs(10)).expect("a refusal");
    assert!(
        refused.error_message.contains("busy"),
        "the stranger's job must be refused as busy, not accepted: {}\n{}",
        refused.error_message,
        agent.agent_log()
    );
    d.close();

    let out = ctl.finish(Duration::from_secs(90), || agent_logs(&[&agent]));
    assert_job_ok(&out, &[&agent]);
}

/// An agent that waited at a barrier longer than its own barrier timeout still accepts the
/// release when it comes (the agent's retry counter is not part of the release).
#[test]
fn an_agent_that_waited_past_its_barrier_timeout_accepts_the_release() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let fast = Agent::start(&work.join("a1"), "agent-1");
    // The second agent's first stage takes 7 s longer.
    let slow = Agent::start_env(&work.join("a2"), "agent-2", &[("SAI3_TEST_SLOW", "1")]);
    let stages = format!(
        "{}{}",
        "    - {name: wait, order: 1, type: custom, command: sh, args: [\"-c\", \"if [ -n \\\"$SAI3_TEST_SLOW\\\" ]; then sleep 7; fi\"], completion: script_exit, barrier: {type: all_or_nothing, agent_barrier_timeout: 2}}\n",
        exec(2, 1)
    );
    let agents = [&fast, &slow];
    let cfg = write_cfg(&work.join("job.yaml"), &agents, &data, Barrier::None, &stages);
    let out = run_job(&cfg, "barrier-wait", &agents);
    assert_job_ok(&out, &agents);
}

/// The first number after `prefix` on the line that starts with it.
fn number_after(text: &str, line_start: &str, prefix: &str) -> f64 {
    let line = text
        .lines()
        .find(|l| l.starts_with(line_start))
        .unwrap_or_else(|| panic!("no line starting with {line_start:?} in:\n{text}"));
    let rest = line.split(prefix).nth(1).unwrap_or_else(|| panic!("no {prefix:?} in {line:?}"));
    rest.trim_start()
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()
        .unwrap()
        .parse()
        .unwrap_or_else(|_| panic!("no number after {prefix:?} in {line:?}"))
}

/// The rates on the screen are the stage's operations over the stage's time, the same as its
/// results file: a 2 s stage is 2 s, not the agent's whole job time plus the padding the
/// agent adds to its last messages. The saved run duration is the run's wall-clock time.
#[test]
fn final_summary_uses_the_time_of_the_measured_stage() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg(&work.join("job.yaml"), &[&agent], &data, Barrier::None, &exec(1, 2));
    let out = run_job(&cfg, "rates", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();

    // Screen: total GET operations / reported GET ops/s = the time the rates are over.
    let ops = number_after(&stdout, "Total operations:", "operations:");
    let rate = number_after(&stdout, "GET:", "GET:");
    let screen_secs = ops / rate;

    // The stage's own results file.
    let dir = results_dir(&out, &ctl_cwd(&agent, "rates"));
    let names = stage_tsvs(&dir);
    assert_eq!(names.len(), 1, "{names:?}");
    let tsv = std::fs::read_to_string(dir.join(&names[0])).unwrap();
    let stage_secs = number_after(&tsv, "# Duration:", "Duration:");
    assert!(
        (screen_secs - stage_secs).abs() < 0.05,
        "the screen rates are over {screen_secs:.2} s, the stage took {stage_secs:.2} s\n{stdout}"
    );
    assert!(stage_secs > 1.9 && stage_secs < 2.6, "stage time {stage_secs}");

    // Saved metadata: the run's wall-clock time, not the padded agent time.
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("metadata.json")).unwrap()).unwrap();
    let start = chrono::DateTime::parse_from_rfc3339(meta["start_time"].as_str().unwrap()).unwrap();
    let end = chrono::DateTime::parse_from_rfc3339(meta["end_time"].as_str().unwrap()).unwrap();
    let wall = (end - start).num_milliseconds() as f64 / 1000.0;
    let saved = meta["duration_secs"].as_f64().unwrap();
    assert!(
        (saved - wall).abs() < 0.6,
        "metadata duration_secs {saved:.2} s, wall clock {wall:.2} s"
    );
}
