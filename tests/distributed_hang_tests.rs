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

/// The port an agent reports in its line "sai3bench-agent listening (PLAINTEXT) on 127.0.0.1:PORT": started with
/// port 0, it binds a free port itself, so no other process can take it first (B-003).
fn reported_port(log: &str) -> Option<u16> {
    log.lines().find_map(|l| {
        l.split_once("listening (PLAINTEXT) on 127.0.0.1:")
            .and_then(|(_, p)| p.trim().parse().ok())
    })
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
        // Port 0: the agent binds a free port itself and says which (B-003).
        for attempt in 0..5 {
            let mut agent = Agent::spawn_on(work, id, 0, attempt);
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
            let mut agent = Agent::spawn_env(work, id, 0, attempt, env);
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
                eprintln!(
                    "agent exited early ({status}), new port\n{}",
                    self.agent_log()
                );
                return false;
            }
            // Its own word first: the port it says it listens on (with port 0, the one it got).
            let said = reported_port(&self.agent_log());
            if self.port == 0 {
                if let Some(p) = said {
                    self.port = p;
                }
            }
            let says_so = said == Some(self.port) && self.port != 0;
            if says_so && TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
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
    /// Send `signal` to the controller (Ctrl-C is SIGINT).
    fn signal(&self, signal: i32) {
        let pid = self.child.as_ref().unwrap().id() as i32;
        // SAFETY: signals our own child.
        unsafe { libc::kill(pid, signal) };
    }

    fn spawn(args: &[&str], cwd: &Path) -> Ctl {
        Self::spawn_env(args, cwd, &[])
    }

    fn spawn_env(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> Ctl {
        std::fs::create_dir_all(cwd).unwrap();
        let mut child = Command::new(assert_cmd::cargo::cargo_bin!("sai3bench-ctl"))
            .args(args)
            .envs(env.iter().copied())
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
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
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
    assert!(
        conv.status.success(),
        "convert: {}",
        text_of(&conv, &[&agent])
    );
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &agents,
        &data,
        Barrier::None,
        &stages,
    );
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &[&agent],
        &data,
        Barrier::None,
        &stages,
    );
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
    let cfg1 = write_cfg(
        &work.join("job1.yaml"),
        &[&agent],
        &data,
        barrier,
        &exec(1, 1),
    );
    let out = run_job(&cfg1, &format!("{tag}1"), &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert_eq!(
        stage_tsvs(&results_dir(&out, &ctl_cwd(&agent, &format!("{tag}1")))).len(),
        1
    );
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &[&agent],
        &data,
        barrier,
        &exec(1, 1),
    );
    let out = run_job(&cfg, "fresh", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert_eq!(
        stage_tsvs(&results_dir(&out, &ctl_cwd(&agent, "fresh"))).len(),
        1
    );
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &[&agent],
        &data,
        Barrier::None,
        PREP,
    );
    let out = run_job(&cfg, "prep", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    let prepared = std::fs::read_dir(&data)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("prepared-")
        })
        .count();
    assert_eq!(prepared, 6, "prepared objects");
}

// ---------------------------------------------------------------------------------------
// An agent that dies, or stops answering, in the middle of a stage
// ---------------------------------------------------------------------------------------

/// Start a long execute stage and wait until the agent is running it.
fn start_long_stage(extra: &str) -> (TempDir, Agent, Ctl) {
    start_long_stage_env(extra, &[])
}

/// [`start_long_stage`] with `env` for the controller
fn start_long_stage_env(extra: &str, env: &[(&str, &str)]) -> (TempDir, Agent, Ctl) {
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
    let ctl = Ctl::spawn_env(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &ctl_cwd(&agent, "long"),
        env,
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
    use std::sync::Arc;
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
        /// READY, then the first step of an engine replay, then a result announced in more parts than allowed.
        EngineReplayTooManyParts,
        /// An engine replay host of another build
        EngineReplayOtherBuild,
        /// `Ping` answers with another build
        PingOtherBuild,
        /// `Ping` answers without a build: an agent built before builds were reported
        PingNoBuild,
        /// READY, then heartbeats every second: one storage operation under way, and none ever ends
        NoProgress,
        /// READY, then the acknowledgement of an abort that nobody sent (the agent stopped on its own)
        AbortedOnItsOwn,
        /// READY, then heartbeats every second for 20 s with no storage operation under way (a job between its
        /// operations, or waiting at a barrier), then the stream is closed without the agent having finished
        IdleThenClose,
    }

    /// A heartbeat: `in_flight` storage operations under way, 5 ended so far
    fn beat(in_flight: u64) -> LiveStats {
        LiveStats {
            agent_id: "agent-1".into(),
            status: 2,
            ops_in_flight: in_flight,
            ops_completed: 5,
            ..Default::default()
        }
    }

    /// READY, then `n` heartbeats a second apart
    fn beats(in_flight: u64, n: u32) -> Out {
        Box::pin(
            tokio_stream::iter(vec![Ok(ready())]).chain(tokio_stream::iter(0..n).then(
                move |_| async move {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    Ok(beat(in_flight))
                },
            )),
        )
    }

    type Out = Pin<Box<dyn Stream<Item = Result<LiveStats, Status>> + Send>>;

    /// The behaviour, and how many aborts the fake was sent
    struct Fake(Behaviour, Arc<std::sync::atomic::AtomicUsize>);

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
                build: match self.0 {
                    Behaviour::PingOtherBuild => "src-0000000000000000".into(),
                    Behaviour::PingNoBuild => String::new(),
                    _ => sai3_bench::constants::BUILD_ID.into(),
                },
                build_label: "commit 000000000000".into(),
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
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Response::new(Empty {}))
        }
        type ExecuteWorkloadStream = Out;
        async fn execute_workload(
            &self,
            _: Request<tonic::Streaming<ControlMessage>>,
        ) -> Result<Response<Out>, Status> {
            let out: Out = match self.0 {
                Behaviour::NoProgress => beats(1, 600),
                Behaviour::IdleThenClose => beats(0, 20),
                Behaviour::AbortedOnItsOwn => Box::pin(
                    tokio_stream::iter(vec![
                        Ok(ready()),
                        Ok(LiveStats {
                            agent_id: "agent-1".into(),
                            status: 5,
                            ..Default::default()
                        }),
                    ])
                    .chain(tokio_stream::pending()),
                ),
                Behaviour::ReadyThenClose => Box::pin(
                    tokio_stream::iter(vec![Ok(ready())]).chain(
                        tokio_stream::once(())
                            .then(|_| tokio::time::sleep(std::time::Duration::from_secs(1)))
                            .filter_map(|_| None::<Result<LiveStats, Status>>),
                    ),
                ),
                Behaviour::EngineReplayOtherBuild => {
                    use sai3_bench::engine_replay::multi::{encode, HostIdentity, ToController};
                    let identity = ToController::Identity(HostIdentity {
                        agent: "agent-1".into(),
                        trace_sha256: "0".into(),
                        version: env!("CARGO_PKG_VERSION").into(),
                        build: "0000000000000000000000000000000000000000".into(),
                    });
                    let say = LiveStats {
                        agent_id: "agent-1".into(),
                        status: 2,
                        engine_replay: encode(&identity),
                        ..Default::default()
                    };
                    Box::pin(
                        tokio_stream::iter(vec![Ok(ready()), Ok(say)])
                            .chain(tokio_stream::pending::<Result<LiveStats, Status>>()),
                    )
                }
                Behaviour::EngineReplayTooManyParts => {
                    use sai3_bench::engine_replay::multi::{encode, HostIdentity, ToController};
                    let say = |m: ToController| LiveStats {
                        agent_id: "agent-1".into(),
                        status: 2,
                        engine_replay: encode(&m),
                        ..Default::default()
                    };
                    let identity = ToController::Identity(HostIdentity {
                        agent: "agent-1".into(),
                        trace_sha256: "0".into(),
                        version: env!("CARGO_PKG_VERSION").into(),
                        build: sai3_bench::constants::BUILD_ID.into(),
                    });
                    let part = ToController::ResultPart {
                        index: 0,
                        count: sai3_bench::constants::ENGINE_HOSTS_RESULT_MAX_PARTS + 1,
                        bytes: Vec::new(),
                    };
                    Box::pin(
                        tokio_stream::iter(vec![Ok(ready()), Ok(say(identity)), Ok(say(part))])
                            .chain(tokio_stream::pending::<Result<LiveStats, Status>>()),
                    )
                }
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
        /// Aborts the fake was sent
        pub aborts: Arc<std::sync::atomic::AtomicUsize>,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeAgent {
        pub fn start(behaviour: Behaviour) -> FakeAgent {
            let (tx_port, rx_port) = std::sync::mpsc::channel();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let aborts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&aborts);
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
                        .add_service(AgentServer::new(Fake(behaviour, counted)))
                        .serve_with_incoming_shutdown(incoming, async {
                            let _ = stopped.await;
                        })
                        .await;
                });
                rt.shutdown_background();
            });
            FakeAgent {
                port: rx_port.recv().unwrap(),
                aborts,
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
    run_against_fake_with(behaviour, "", extra, limit)
}

/// [`run_against_fake`] with `top` settings at the top of the job file
fn run_against_fake_with(
    behaviour: fake_agent::Behaviour,
    top: &str,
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
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("{top}{text}")).unwrap();
    let t0 = Instant::now();
    let out = run_ctl(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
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

/// Review of B-005, point 8: the controller's progress watch fails an agent whose storage operation under way never
/// ends, naming the agent, after the operation time limit and its margin.
#[test]
fn an_agent_whose_operation_never_ends_is_failed_by_the_progress_watch() {
    let (out, took) = run_against_fake_with(
        fake_agent::Behaviour::NoProgress,
        "op_timeout_secs: 2\n",
        "",
        B005_LIMIT,
    );
    let text = all_text(&out);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(
        text.contains("agent agent-1 has 1 storage operation(s) under way and none has ended"),
        "{text}"
    );
    assert!(took < Duration::from_secs(60), "took {took:?}:\n{text}");
}

/// Review of B-005, points 1 and 8: an agent with no storage operation under way is never stuck, however long nothing
/// ends (a gap of the trace, a wait at a barrier): it fails here only because its stream closes.
#[test]
fn an_agent_with_no_operation_under_way_is_not_failed_by_the_progress_watch() {
    let (out, took) = run_against_fake_with(
        fake_agent::Behaviour::IdleThenClose,
        "op_timeout_secs: 2\n",
        "",
        B005_LIMIT,
    );
    let text = all_text(&out);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(!text.contains("none has ended"), "{text}");
    assert!(took >= Duration::from_secs(18), "took {took:?}:\n{text}");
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &[&agent],
        &data,
        Barrier::None,
        &exec(1, 1),
    );
    assert_job_ok(&run_job(&cfg, "b1", &[&agent]), &[&agent]);
    let t0 = Instant::now();
    let out = run_job(&cfg, "b2", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert!(
        !agent.agent_log().contains("Agent is busy"),
        "second job refused:\n{}",
        agent.agent_log()
    );
    assert!(
        t0.elapsed() < Duration::from_secs(20),
        "took {:?}",
        t0.elapsed()
    );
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &[&agent],
        &data,
        Barrier::Enabled,
        &exec(1, 1),
    );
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
    // This test needs the agent's port before the agent exists, so it cannot let the agent choose. A port chosen here
    // may be taken by another process before the agent binds it: then the agent exits at once, and the test begins
    // again with another port.
    for attempt in 0..5 {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let data = work.join("data");
        std::fs::create_dir(&data).unwrap();
        make_objects(&data);
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let spec = vec![(format!("127.0.0.1:{port}"), "agent-1".to_string())];
        let cfg = write_cfg_for(
            &work.join("job.yaml"),
            &spec,
            &data,
            Barrier::Enabled,
            &exec(1, 1),
            "",
        );
        let ctl = Ctl::spawn(
            &[
                "run",
                "--config",
                cfg.to_str().unwrap(),
                "--start-delay",
                "0",
            ],
            &work.join("ctl"),
        );
        // Nothing listens on the port yet; the controller's first attempts are refused.
        std::thread::sleep(Duration::from_millis(1500));
        let mut agent = Agent::spawn_on(&work.join("a1"), "agent-1", port, attempt);
        if !agent.wait_listening() {
            drop(ctl);
            continue;
        }
        let out = ctl.finish(Duration::from_secs(60), || agent_logs(&[&agent]));
        assert_job_ok(&out, &[&agent]);
        return;
    }
    panic!("no free port in 5 attempts");
}

/// The moment the agent says it listens, it must be serving gRPC on that very socket: the first connection to the
/// port it reports is served. (It used to probe-bind the port, release it and bind again, so a client that connected
/// in between was reset and the next client was refused: the controller's "transport error" when it started right
/// after the agent.) With port 0 the agent binds a free port itself, so no other process can take it first (B-003).
#[test]
fn agent_serves_on_the_socket_that_first_accepts_a_connection() {
    use std::io::Write;
    const H2_PREFACE_AND_EMPTY_SETTINGS: &[u8] =
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00";
    // The agent answers at once; this only allows for a machine that is very busy.
    const ANSWER_LIMIT: Duration = Duration::from_secs(30);
    let tmp = TempDir::new().unwrap();
    for round in 0..40 {
        let said = tmp.path().join(format!("agent-{round}.out"));
        let mut child = Command::new(assert_cmd::cargo::cargo_bin!("sai3bench-agent"))
            .args(["--listen", "127.0.0.1:0"])
            .current_dir(tmp.path())
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&said).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sai3bench-agent");
        // Connect the moment the agent names its port (no sleeping), then speak HTTP/2 at once.
        let t0 = Instant::now();
        let port = loop {
            if let Some(p) = reported_port(&std::fs::read_to_string(&said).unwrap_or_default()) {
                break p;
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "round {round}: the agent exited"
            );
            assert!(
                t0.elapsed() < Duration::from_secs(20),
                "agent did not listen"
            );
        };
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap_or_else(|e| {
            panic!("round {round}: port {port} refused the first connection: {e}")
        });
        c.set_read_timeout(Some(ANSWER_LIMIT)).unwrap();
        let mut buf = [0u8; 9];
        let got = c
            .write_all(H2_PREFACE_AND_EMPTY_SETTINGS)
            .and_then(|_| c.read_exact(&mut buf));
        let alive = child.try_wait().unwrap().is_none();
        unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
        let _ = child.wait();
        if let Err(e) = got {
            panic!(
                "round {round}, port {port}: the first connection was not served after {:?}: {e} ({:?}); the agent was {}",
                t0.elapsed(),
                e.kind(),
                if alive { "running" } else { "gone" }
            );
        }
    }
}

// ---------------------------------------------------------------------------------------
// Which connection may act on which job
// ---------------------------------------------------------------------------------------

mod raw {
    use sai3_bench::pb::iobench::agent_client::AgentClient;
    use sai3_bench::pb::iobench::control_message::Command;
    use sai3_bench::pb::iobench::{ControlMessage, Empty, LiveStats, PreFlightRequest};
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

        /// Let the agent go on from barrier `stage`.
        pub fn release(&self, agent_id: &str, stage: u32) {
            let msg = ControlMessage {
                command: Command::ReleaseBarrier as i32,
                agent_id: agent_id.to_string(),
                barrier_sequence: stage,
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

        /// Ask for a validation of `config_yaml`, and go away as soon as `leave` says so. True if it was answered before
        /// that.
        pub fn validate(&self, addr: &str, config_yaml: &str, leave: impl Fn() -> bool) -> bool {
            let addr = format!("http://{addr}");
            let request = PreFlightRequest {
                config_yaml: config_yaml.to_string(),
                agent_id: "agent-1".to_string(),
            };
            self.rt.block_on(async move {
                let mut client = AgentClient::connect(addr).await.expect("connect");
                let gone = async {
                    while !leave() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::select! {
                    _ = client.pre_flight_validation(request) => true,
                    _ = gone => false,
                }
            })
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
    let cfg = write_cfg(
        &work.join("slow.yaml"),
        &[&agent],
        &big,
        Barrier::None,
        &exec(1, 1),
    );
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
    let cfg2 = write_cfg(
        &work.join("ok.yaml"),
        &[&agent],
        &small,
        Barrier::Enabled,
        &exec(1, 1),
    );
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
    let cfg = write_cfg(
        &work.join("fail.yaml"),
        &[agent],
        empty,
        Barrier::None,
        &exec(1, 1),
    );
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
    a.send(
        Command::Start,
        "agent-1",
        &failing_job_yaml(work, &agent, &empty),
    );
    let err = a.until_status(3, Duration::from_secs(30));
    assert!(err.is_some(), "job A must fail:\n{}", agent.agent_log());
    // Connection A stays open. Job B must be accepted at once.
    let cfg = write_cfg(
        &work.join("b.yaml"),
        &[&agent],
        &data,
        Barrier::Enabled,
        &exec(1, 1),
    );
    let out = run_job(&cfg, "b-after-failed", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    assert!(
        !agent.agent_log().contains("Agent is busy"),
        "{}",
        agent.agent_log()
    );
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
    a.send(
        Command::Start,
        "agent-1",
        &failing_job_yaml(work, &agent, &empty),
    );
    assert!(
        a.until_status(3, Duration::from_secs(30)).is_some(),
        "job A must fail"
    );
    a.close();

    // Job B runs for longer than A's 5 s flush delay.
    let cfg = write_cfg(
        &work.join("b.yaml"),
        &[&agent],
        &data,
        Barrier::Enabled,
        &exec(1, 9),
    );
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

    let first = write_cfg(
        &work.join("a.yaml"),
        &[&agent],
        &data,
        Barrier::Enabled,
        &exec(1, 2),
    );
    let mut a = Conn::open(&agent.address());
    a.send(Command::Start, "agent-1", &cfg_text(&first));
    let t0 = Instant::now();
    while !agent.agent_log().contains("Executing EXECUTE stage") {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{}",
            agent.agent_log()
        );
        let _ = a.next(Duration::from_millis(100));
    }
    a.abort_rpc(&agent.address());
    // The agent is given back 5 s after the abort at the latest.
    std::thread::sleep(Duration::from_secs(6));
    a.close();

    // Job B is still running 15 s after the abort.
    let cfg = write_cfg(
        &work.join("b.yaml"),
        &[&agent],
        &data,
        Barrier::Enabled,
        &exec(1, 13),
    );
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

    let cfg = write_cfg(
        &work.join("b.yaml"),
        &[&agent],
        &data,
        Barrier::Enabled,
        &exec(1, 8),
    );
    let ctl = Ctl::spawn(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &ctl_cwd(&agent, "running"),
    );
    let t0 = Instant::now();
    while !agent.agent_log().contains("Executing EXECUTE stage") {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{}",
            agent.agent_log()
        );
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
    let refused = d
        .until_status(3, Duration::from_secs(10))
        .expect("a refusal");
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &agents,
        &data,
        Barrier::None,
        &stages,
    );
    let out = run_job(&cfg, "barrier-wait", &agents);
    assert_job_ok(&out, &agents);
}

/// The first number after `prefix` on the line that starts with it.
fn number_after(text: &str, line_start: &str, prefix: &str) -> f64 {
    let line = text
        .lines()
        .find(|l| l.starts_with(line_start))
        .unwrap_or_else(|| panic!("no line starting with {line_start:?} in:\n{text}"));
    let rest = line
        .split(prefix)
        .nth(1)
        .unwrap_or_else(|| panic!("no {prefix:?} in {line:?}"));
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
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &[&agent],
        &data,
        Barrier::None,
        &exec(1, 2),
    );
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
    assert!(
        stage_secs > 1.9 && stage_secs < 2.6,
        "stage time {stage_secs}"
    );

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

/// The figures on the screen are those of the last stage's results file: operations, rate, time and latencies. Also for
/// jobs of more than 3 s (an agent repeats its last message only in shorter ones), after another stage, and with several
/// agents.
#[test]
fn the_final_figures_are_those_of_the_results_file() {
    let check = |agents: usize, stages: String| {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let data = work.join("data");
        std::fs::create_dir(&data).unwrap();
        make_objects(&data);
        let agents: Vec<Agent> = (1..=agents)
            .map(|i| Agent::start(&work.join(format!("a{i}")), &format!("agent-{i}")))
            .collect();
        let agents: Vec<&Agent> = agents.iter().collect();
        let cfg = write_cfg(
            &work.join("job.yaml"),
            &agents,
            &data,
            Barrier::Enabled,
            &stages,
        );
        let out = run_job(&cfg, "figures", &agents);
        assert_job_ok(&out, &agents);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let dir = results_dir(&out, &ctl_cwd(agents[0], "figures"));
        let last = stage_tsvs(&dir).into_iter().max().unwrap();
        let tsv = std::fs::read_to_string(dir.join(&last)).unwrap();
        let row: Vec<f64> = tsv
            .lines()
            .find_map(|l| l.strip_prefix("GET\tALL\t"))
            .expect("a row for all GETs")
            .split('\t')
            .map(|v| v.parse().unwrap())
            .collect();
        // bucket, mean, p50, p90, p95, p99, max, bytes, ops/s, MiB/s, count
        let on_screen = [
            number_after(&stdout, "Total operations:", "operations:"),
            number_after(&stdout, "GET:", "GET:"),
            number_after(&stdout, "GET:", "mean:"),
            number_after(&stdout, "GET:", "p50:"),
            number_after(&stdout, "GET:", "p95:"),
            number_after(&stdout, "Stage elapsed:", "elapsed:"),
        ];
        let in_file = [
            row[10],
            row[8],
            row[1],
            row[2],
            row[4],
            number_after(&tsv, "# Duration:", "Duration:"),
        ];
        for (screen, file) in on_screen.iter().zip(in_file) {
            assert!(
                (screen - file).abs() <= 0.51,
                "{} agent(s), {last}: on screen {on_screen:?}, in the file {in_file:?}\n{stdout}",
                agents.len()
            );
        }
        assert!(row[10] > 0.0 && row[1] > 0.0);
    };
    std::thread::scope(|scope| {
        for agents in [1, 2] {
            scope.spawn(move || check(agents, format!("{PREP}{}", exec(2, 4))));
            scope.spawn(move || check(agents, format!("{}{}", exec(1, 5), exec(2, 4))));
            scope.spawn(move || check(agents, exec(1, 4)));
        }
    });
}

// ---------------------------------------------------------------------------------------
// A job that is stopped really stops, and the agent is busy until it has
// ---------------------------------------------------------------------------------------

/// A small S3 server that takes its time and remembers when each request began and ended.
mod slow_s3 {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Clone, Debug)]
    pub struct Seen {
        pub method: String,
        pub path: String,
        pub began: Instant,
        pub ended: Option<Instant>,
    }

    pub struct SlowS3 {
        pub port: u16,
        pub seen: Arc<Mutex<Vec<Seen>>>,
        /// While this is set, requests for objects get no answer
        pub hang: Arc<AtomicBool>,
        /// So many requests get their answer all the same
        pub let_go: Arc<AtomicUsize>,
        /// Requests for objects are refused at once
        pub refuse: Arc<AtomicBool>,
    }

    /// How long a request for an object takes
    pub const DELAY: Duration = Duration::from_millis(700);

    impl SlowS3 {
        /// Requests with one of the `slow` methods for an object take `DELAY`, all others are answered at once.
        pub fn start(slow: &'static [&'static str]) -> SlowS3 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let hang = Arc::new(AtomicBool::new(false));
            let (let_go, refuse) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
            let (s, h, g, f) = (
                Arc::clone(&seen),
                Arc::clone(&hang),
                Arc::clone(&let_go),
                Arc::clone(&refuse),
            );
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let (s, h, g, f) = (
                        Arc::clone(&s),
                        Arc::clone(&h),
                        Arc::clone(&g),
                        Arc::clone(&f),
                    );
                    std::thread::spawn(move || serve(stream, slow, &s, &h, &g, &f));
                }
            });
            SlowS3 {
                port,
                seen,
                hang,
                let_go,
                refuse,
            }
        }

        /// Requests for objects below `prefix`
        pub fn objects(&self, prefix: &str) -> Vec<Seen> {
            let seen = self.seen.lock().unwrap();
            seen.iter()
                .filter(|r| r.path.contains(prefix))
                .cloned()
                .collect()
        }
    }

    fn serve(
        stream: TcpStream,
        slow: &[&str],
        seen: &Mutex<Vec<Seen>>,
        hang: &AtomicBool,
        let_go: &AtomicUsize,
        refuse: &AtomicBool,
    ) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut out = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let began = Instant::now();
            let mut words = line.split_whitespace();
            let (Some(method), Some(target)) = (words.next(), words.next()) else {
                return;
            };
            let (method, target) = (method.to_string(), target.to_string());
            let (mut length, mut chunked, mut proceed) = (0usize, false, false);
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 {
                    return;
                }
                let header = header.trim().to_ascii_lowercase();
                if header.is_empty() {
                    break;
                }
                if let Some(v) = header.strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                chunked |= header.starts_with("transfer-encoding:") && header.contains("chunked");
                proceed |= header.starts_with("expect:");
            }
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            let mut of_object = path.trim_matches('/').contains('/');
            let mut method = method;
            let at = {
                let mut seen = seen.lock().unwrap();
                let path = if of_object {
                    path.to_string()
                } else {
                    "a listing".to_string()
                };
                seen.push(Seen {
                    method: method.clone(),
                    path,
                    began,
                    ended: None,
                });
                seen.len() - 1
            };
            if proceed {
                let _ = out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            }
            let mut body = Vec::new();
            if chunked {
                loop {
                    let mut size = String::new();
                    reader.read_line(&mut size).unwrap_or(0);
                    let size = size.trim().split(';').next().unwrap_or("0").to_string();
                    let size = usize::from_str_radix(&size, 16).unwrap_or(0);
                    let mut chunk = vec![0u8; size + 2];
                    if reader.read_exact(&mut chunk).is_err() || size == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..size]);
                }
            } else {
                body = vec![0u8; length];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
            }
            // Objects are deleted with a list of keys in the body.
            let bulk_delete = method == "POST" && query.split('&').any(|q| q.starts_with("delete"));
            if bulk_delete {
                let text = String::from_utf8_lossy(&body).to_string();
                let key = text
                    .split("<Key>")
                    .nth(1)
                    .and_then(|k| k.split('<').next())
                    .unwrap_or("?");
                method = "DELETE".to_string();
                of_object = true;
                let mut seen = seen.lock().unwrap();
                seen[at].method = method.clone();
                seen[at].path = format!("/bucket/{key}");
            }
            if of_object && refuse.load(Ordering::SeqCst) {
                seen.lock().unwrap()[at].ended = Some(Instant::now());
                let _ = out.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            let listing = method == "GET" && !of_object;
            if (of_object && slow.contains(&method.as_str())) || (listing && slow.contains(&"LIST"))
            {
                std::thread::sleep(DELAY);
                while hang.load(Ordering::SeqCst)
                    && let_go
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_err()
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            let body: Vec<u8> = if method == "GET" && !of_object {
                let prefix = query
                    .split('&')
                    .find_map(|q| q.strip_prefix("prefix="))
                    .unwrap_or("")
                    .replace("%2F", "/");
                let prefix = format!("{}/", prefix.trim_matches('/'));
                let items: String = (0..6)
                    .map(|i| {
                        format!("<Contents><Key>{prefix}prepared-{i:08}.dat</Key><LastModified>2020-01-01T00:00:00.000Z</LastModified><ETag>\"0\"</ETag><Size>1024</Size><StorageClass>STANDARD</StorageClass></Contents>")
                    })
                    .collect();
                format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>b</Name><Prefix>{prefix}</Prefix><KeyCount>6</KeyCount><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>{items}</ListBucketResult>").into_bytes()
            } else if method == "GET" {
                vec![7u8; 1024]
            } else if bulk_delete {
                b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"></DeleteResult>".to_vec()
            } else {
                Vec::new()
            };
            let status = if method == "DELETE" && !bulk_delete {
                "204 No Content"
            } else {
                "200 OK"
            };
            let size = if method == "HEAD" { 1024 } else { body.len() };
            let head = format!("HTTP/1.1 {status}\r\nContent-Length: {size}\r\nETag: \"0\"\r\nLast-Modified: Wed, 01 Jan 2020 00:00:00 GMT\r\nContent-Type: application/xml\r\n\r\n");
            // Ended for us when the answer goes out: from then on the client may act on it.
            seen.lock().unwrap()[at].ended = Some(Instant::now());
            if out
                .write_all(head.as_bytes())
                .and_then(|_| out.write_all(&body))
                .is_err()
            {
                return;
            }
        }
    }
}

/// The ways in which a controller stops a job
#[derive(Clone, Copy, Debug)]
enum Stop {
    AbortCommand,
    AbortCall,
    Reset,
    Goodbye,
    ConnectionLost,
}

const ALL_STOPS: [Stop; 5] = [
    Stop::AbortCommand,
    Stop::AbortCall,
    Stop::Reset,
    Stop::Goodbye,
    Stop::ConnectionLost,
];

struct StopTest {
    s3: slow_s3::SlowS3,
    agent: Agent,
    tmp: TempDir,
}

impl StopTest {
    fn new(slow: &'static [&'static str]) -> StopTest {
        let s3 = slow_s3::SlowS3::start(slow);
        let tmp = TempDir::new().unwrap();
        let endpoint = format!("http://127.0.0.1:{}", s3.port);
        let agent = Agent::start_env(
            &tmp.path().join("a1"),
            "agent-1",
            &[
                ("AWS_ENDPOINT_URL", &endpoint),
                ("AWS_ACCESS_KEY_ID", "test"),
                ("AWS_SECRET_ACCESS_KEY", "test"),
                ("AWS_REGION", "us-east-1"),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ],
        );
        StopTest { s3, agent, tmp }
    }

    /// A job on the objects below `name`
    fn job(&self, name: &str, stages: &str) -> String {
        let file = self.tmp.path().join(format!("{name}.yaml"));
        let data = Path::new("/DATA");
        write_cfg(&file, &[&self.agent], data, Barrier::None, stages);
        cfg_text(&file)
            .replace("file:///DATA/", &format!("s3://bucket/{name}/"))
            .replace("count: 6", "count: 200")
    }

    fn start(&self, yaml: &str) -> raw::Conn {
        let conn = raw::Conn::open(&self.agent.address());
        conn.send(Command_::Start, "agent-1", yaml);
        conn
    }

    /// Start the job `yaml` on a new connection: None if it is accepted, else the reason of the refusal.
    fn try_next(&self, yaml: &str) -> (raw::Conn, Option<String>) {
        let mut conn = self.start(yaml);
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(20) {
            match conn.next(Duration::from_millis(500)) {
                Some(m) if m.status == 3 => return (conn, Some(m.error_message)),
                Some(m) if m.status == 1 => return (conn, None),
                _ => {}
            }
        }
        panic!("no answer to START\n{}", self.agent.agent_log());
    }

    /// Stop the job of `conn`. The returned connection must be kept: its end would be another stop.
    fn stop(&self, conn: raw::Conn, how: Stop) -> Option<raw::Conn> {
        match how {
            Stop::AbortCommand => conn.send(Command_::Abort, "agent-1", ""),
            Stop::AbortCall => conn.abort_rpc(&self.agent.address()),
            Stop::Reset => conn.send(Command_::Reset, "agent-1", ""),
            Stop::Goodbye => conn.send(Command_::Goodbye, "agent-1", ""),
            Stop::ConnectionLost => {
                conn.close();
                return None;
            }
        }
        Some(conn)
    }
}

use sai3_bench::pb::iobench::control_message::Command as Command_;

/// The time a message to the agent and a request on its way to the server may take
const ON_THE_WAY: Duration = Duration::from_millis(250);

/// Stop a job in the middle of `stages`, in every way, and start the next one at once. `method` is the kind of request
/// the stage in question makes.
fn check_stop(stages: &str, method: &'static str) {
    std::thread::scope(|scope| {
        for how in ALL_STOPS {
            scope.spawn(move || {
                let t = StopTest::new(match method {
                    "GET" => &["GET"],
                    "PUT" => &["PUT"],
                    _ => &["DELETE"],
                });
                let conn = t.start(&t.job("old", stages));
                let of_stage = || {
                    let mut all = t.s3.objects("/old/");
                    all.retain(|r| r.method == method);
                    all
                };
                let t0 = Instant::now();
                while of_stage().iter().filter(|r| r.ended.is_some()).count() < 2
                    || of_stage().iter().all(|r| r.ended.is_some())
                {
                    assert!(
                        t0.elapsed() < Duration::from_secs(60),
                        "{how:?}: no requests\n{}",
                        t.agent.agent_log()
                    );
                    if t.agent.agent_log().contains("waiting at barrier") {
                        // The first barrier has the number 0.
                        conn.release("agent-1", 0);
                        std::thread::sleep(Duration::from_millis(190));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let stopped = Instant::now();
                let _keep = t.stop(conn, how);

                // The next job, at once and until it is accepted.
                let next = t.job("new", &exec(1, 1));
                let (mut refusals, mut accepted) = (Vec::new(), None);
                while accepted.is_none() {
                    assert!(
                        stopped.elapsed() < Duration::from_secs(30),
                        "{how:?}: never free again\n{}",
                        t.agent.agent_log()
                    );
                    let (conn, refused) = t.try_next(&next);
                    match refused {
                        Some(reason) => refusals.push(reason),
                        None => accepted = Some((conn, Instant::now())),
                    }
                }
                let (_conn, accepted) = accepted.unwrap();
                std::thread::sleep(Duration::from_secs(2));
                let old = t.s3.objects("/old/");
                let late = old.iter().filter(|r| r.began > stopped + ON_THE_WAY).count();
                let under_way = old
                    .iter()
                    .filter(|r| r.ended.is_none_or(|e| e > accepted))
                    .count();
                assert_eq!(
                    (late, under_way),
                    (0, 0),
                    "{how:?}: requests of the old job that began after the stop, and that were under way when the next \
                     job was accepted\n{}",
                    t.agent.agent_log()
                );
                assert!(
                    accepted - stopped < slow_s3::DELAY + Duration::from_secs(3),
                    "{how:?}: free after {:?}",
                    accepted - stopped
                );
                assert!(
                    refusals.first().is_some_and(|r| r.contains("still stopping")),
                    "{how:?}: the first try must be refused: {refusals:?}"
                );
            });
        }
    });
}

#[test]
fn a_stopped_execute_stage_is_over_before_the_next_job() {
    check_stop(&exec(1, 60), "GET");
}

#[test]
fn a_stopped_prepare_stage_is_over_before_the_next_job() {
    check_stop(PREP, "PUT");
}

#[test]
fn a_stopped_cleanup_stage_is_over_before_the_next_job() {
    check_stop(
        &format!("{PREP}    - {{name: clean, order: 2, type: cleanup, completion: tasks_done}}\n"),
        "DELETE",
    );
}

/// A custom command is stopped with everything it has started.
#[test]
fn a_stopped_custom_stage_is_over_before_the_next_job() {
    std::thread::scope(|scope| {
        for how in ALL_STOPS {
            scope.spawn(move || {
                let t = StopTest::new(&[]);
                let file = t.tmp.path().join("written");
                let stage = format!(
                    "    - {{name: own, order: 1, type: custom, command: sh, args: [\"-c\", \"(while true; do echo x >> {}; sleep 0.05; done) & wait\"], completion: script_exit}}\n",
                    file.display()
                );
                let conn = t.start(&t.job("old", &stage));
                let t0 = Instant::now();
                while !file.exists() {
                    assert!(t0.elapsed() < Duration::from_secs(60), "{}", t.agent.agent_log());
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _keep = t.stop(conn, how);
                let next = t.job("new", &exec(1, 1));
                let t0 = Instant::now();
                let _conn = loop {
                    assert!(t0.elapsed() < Duration::from_secs(30), "{}", t.agent.agent_log());
                    if let (conn, None) = t.try_next(&next) {
                        break conn;
                    }
                };
                let size = std::fs::metadata(&file).unwrap().len();
                std::thread::sleep(Duration::from_millis(500));
                assert_eq!(
                    std::fs::metadata(&file).unwrap().len(),
                    size,
                    "{how:?}: the command still writes while the next job runs"
                );
            });
        }
    });
}

/// An operation that never returns keeps the agent busy for as long as it takes, and the agent says why.
#[test]
fn an_operation_that_never_returns_keeps_the_agent_busy() {
    let t = StopTest::new(&["GET"]);
    let conn = t.start(&t.job("old", &exec(1, 60)));
    let t0 = Instant::now();
    while t.s3.objects("/old/").len() < 3 {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{}",
            t.agent.agent_log()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    t.s3.hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let _keep = t.stop(conn, Stop::AbortCall);
    let next = t.job("new", &exec(1, 1));
    let stopped = Instant::now();
    while stopped.elapsed() < Duration::from_secs(18) {
        let (_, refused) = t.try_next(&next);
        let reason = refused.expect("accepted while a request of the old job is under way");
        assert!(
            reason.contains("still stopping") && reason.contains("storage operation(s)"),
            "{reason}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(
        t.agent.agent_log().contains("needs a restart of the agent"),
        "{}",
        t.agent.agent_log()
    );
    t.s3.hang.store(false, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    while t.try_next(&next).1.is_some() {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "{}",
            t.agent.agent_log()
        );
    }
}

/// A controller that goes away during the validation leaves requests behind. No job starts before they have ended.
#[test]
fn a_validation_that_was_given_up_is_over_before_the_next_job() {
    let t = StopTest::new(&["LIST"]);
    let conn = raw::Conn::open(&t.agent.address());
    let job = t.job("old", &exec(1, 1));
    // Its first request gets no answer, so it is under way when the controller goes away.
    t.s3.hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let under_way = || t.s3.seen.lock().unwrap().iter().any(|r| r.ended.is_none());
    assert!(!conn.validate(&t.agent.address(), &job, under_way));
    let (_, refused) = t.try_next(&job);
    let reason = refused.expect("accepted during a validation");
    assert!(reason.contains("earlier validation"), "{reason}");
    t.s3.hang.store(false, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    while t.try_next(&job).1.is_some() {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "{}",
            t.agent.agent_log()
        );
    }
}

/// Start the next job again and again until it is accepted, and check that nothing of the old one is left then.
fn next_job_finds_nothing_of_the_old_one(t: &StopTest, limit: Duration) {
    let next = t.job("new", &exec(1, 1));
    let t0 = Instant::now();
    let (_conn, accepted) = loop {
        assert!(
            t0.elapsed() < limit,
            "never free again\n{}",
            t.agent.agent_log()
        );
        if let (conn, None) = t.try_next(&next) {
            break (conn, Instant::now());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    std::thread::sleep(Duration::from_secs(2));
    let old = t.s3.objects("/old/");
    let left = old
        .iter()
        .filter(|r| r.ended.is_none_or(|e| e > accepted))
        .count();
    assert_eq!(
        left,
        0,
        "requests of the old job after the next one was accepted\n{}",
        t.agent.agent_log()
    );
}

/// One worker of a job fails, and the job with it, while another is in the middle of an operation.
#[test]
fn a_failed_job_is_over_before_the_next_job() {
    let t = StopTest::new(&["GET"]);
    let job = t
        .job("old", &exec(1, 60))
        .replace(
            "duration: 1s",
            "duration: 1s\nerror_handling: {max_total_errors: 1}",
        )
        .replace("concurrency: 2", "concurrency: 8");
    let mut conn = t.start(&job);
    let t0 = Instant::now();
    while t.s3.objects("/old/").len() < 20 {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{}",
            t.agent.agent_log()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Every worker is held in an operation. They are let go one by one, and the next request of each is refused. The job
    // fails when its first worker has failed; others are held for longer.
    use std::sync::atomic::Ordering::SeqCst;
    t.s3.hang.store(true, SeqCst);
    t.s3.refuse.store(true, SeqCst);
    let t0 = Instant::now();
    while conn
        .next(Duration::from_millis(1))
        .is_none_or(|m| m.status != 3)
    {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "must fail\n{}",
            t.agent.agent_log()
        );
        if t0.elapsed() > slow_s3::DELAY * 2 && t.s3.let_go.load(SeqCst) == 0 {
            t.s3.let_go.store(1, SeqCst);
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    let held =
        t.s3.objects("/old/")
            .iter()
            .filter(|r| r.ended.is_none())
            .count();
    if held > 0 {
        let reason = t.try_next(&t.job("new", &exec(1, 1))).1;
        let reason = reason.expect("accepted while the failed job still had requests under way");
        assert!(reason.contains("still stopping"), "{reason}");
    }
    t.s3.refuse.store(false, SeqCst);
    t.s3.hang.store(false, SeqCst);
    next_job_finds_nothing_of_the_old_one(&t, Duration::from_secs(20));
}

/// A crash in a stage is reported with the name of the stage, and the agent is free again.
#[test]
fn a_crash_in_a_stage_is_reported() {
    let t = StopTest::new(&[]);
    // No clock reaches that far: adding this to the time of day is a panic.
    let stage = exec(1, 1).replace("duration: 1s", "duration: 18000000000000000000s");
    let mut conn = t.start(&t.job("old", &stage));
    let failed = conn
        .until_status(3, Duration::from_secs(15))
        .unwrap_or_else(|| panic!("the crash is not reported\n{}", t.agent.agent_log()));
    assert!(
        failed.error_message.contains("crashed in stage 'exec1'"),
        "{}",
        failed.error_message
    );
    next_job_finds_nothing_of_the_old_one(&t, Duration::from_secs(20));
}

/// A controller that falls silent without closing the connection (powered off, network cut): a stopped process does not
/// answer either. A short silence is survived.
#[test]
fn a_silent_controller_ends_its_job() {
    let silence = |seconds: u32| {
        let t = StopTest::new(&["GET"]);
        t.job("old", &exec(1, seconds));
        let cfg = t.tmp.path().join("old-run.yaml");
        std::fs::write(&cfg, t.job("old", &exec(1, seconds))).unwrap();
        let args = [
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ];
        let ctl = Ctl::spawn(&args, &ctl_cwd(&t.agent, "silent"));
        let t0 = Instant::now();
        while t.s3.objects("/old/").len() < 3 {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "{}",
                t.agent.agent_log()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = ctl.child.as_ref().unwrap().id() as i32;
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        (t, ctl, pid)
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (t, ctl, pid) = silence(12);
            std::thread::sleep(Duration::from_secs(8));
            unsafe { libc::kill(pid, libc::SIGCONT) };
            let out = ctl.finish(CTL_LIMIT, || t.agent.agent_log());
            assert_job_ok(&out, &[&t.agent]);
        });
        scope.spawn(|| {
            let (t, _ctl, _) = silence(300);
            use sai3_bench::constants::{
                AGENT_GRPC_KEEPALIVE_INTERVAL_SECS, AGENT_GRPC_KEEPALIVE_TIMEOUT_SECS,
            };
            let limit = AGENT_GRPC_KEEPALIVE_INTERVAL_SECS + AGENT_GRPC_KEEPALIVE_TIMEOUT_SECS + 5;
            next_job_finds_nothing_of_the_old_one(&t, Duration::from_secs(limit));
        });
    });
}

/// A validation that is nearly over does not turn the next job away.
#[test]
fn a_job_waits_a_moment_for_the_end_of_a_validation() {
    let t = StopTest::new(&["LIST"]);
    let conn = raw::Conn::open(&t.agent.address());
    let job = t.job("old", &exec(1, 1));
    let under_way = || t.s3.seen.lock().unwrap().iter().any(|r| r.ended.is_none());
    assert!(!conn.validate(&t.agent.address(), &job, under_way));
    assert_eq!(t.try_next(&job).1, None);
}

/// Directories are made and removed by agents too: those of a directory tree, and by operations of their own.
#[test]
fn agents_make_and_remove_directories() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let run = |name: &str, stages: &str, operation: &str| {
        let cfg = write_cfg(&work.join(name), &[&agent], &data, Barrier::None, stages);
        let text = cfg_text(&cfg)
            .replace(
                "  prepare_strategy: sequential\n",
                "  prepare_strategy: sequential\n  directory_structure: {width: 2, depth: 2, files_per_dir: 2, distribution: bottom, dir_mask: \"d%d_w%d.dir\"}\n",
            )
            .replace("  - op: get\n    path: \"prepared-*.dat\"\n", operation)
            .replace("count: 6", "count: 8")
            .replace(
                "duration: 1s\nconcurrency",
                "error_handling: {max_total_errors: 100000000, error_rate_threshold: 1.0e9}\nduration: 1s\nconcurrency",
            );
        std::fs::write(&cfg, text).unwrap();
        let out = run_job(&cfg, name, &[&agent]);
        assert_job_ok(&out, &[&agent]);
    };
    // These operations work on the directories of the tree, whatever their path says.
    fn directories(of: &Path) -> usize {
        let inside = std::fs::read_dir(of).unwrap().flatten().map(|e| e.path());
        inside
            .filter(|p| p.is_dir())
            .map(|p| 1 + directories(&p))
            .sum()
    }
    run("prepare", PREP, "  - op: mkdir\n    path: \"x/\"\n");
    let tree = directories(&data);
    assert_eq!(tree, 2 + 4, "two levels, each directory with two below it");
    for top in std::fs::read_dir(&data)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
    {
        std::fs::remove_dir_all(top.path()).unwrap();
    }
    run("make", &exec(1, 1), "  - op: mkdir\n    path: \"x/\"\n");
    let made = directories(&data);
    assert!(made > 0, "mkdir\n{}", agent.agent_log());
    run(
        "remove",
        &exec(1, 1),
        "  - op: rmdir\n    path: \"x/\"\n    recursive: true\n",
    );
    assert!(directories(&data) < made, "rmdir\n{}", agent.agent_log());
}

// ---------------------------------------------------------------------------------------
// Engine replay on several hosts
// ---------------------------------------------------------------------------------------

mod hosts {
    use super::*;

    const SECOND: i64 = 1_000_000_000;
    /// Every chunk the trace reads exists from the start; this is their size.
    const CHUNK: u64 = 4096;
    const CHUNKS: u32 = 7;
    /// Eight minutes of loads, one every 3 s
    const LOADS: u32 = 160;

    /// Eight minutes: the chunks are written first; then a load of three reads every 3 s, each load writing a new object
    /// that the load after the next deletes.
    fn trace_text(extra_read_ns: i64) -> String {
        trace_text_of(extra_read_ns, CHUNK)
    }

    fn trace_text_of(extra_read_ns: i64, chunk: u64) -> String {
        let at = |ns: i64| {
            let base = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
            (base + chrono::Duration::nanoseconds(ns))
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        };
        let mut text = String::from(
            "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
        );
        let mut n = 0;
        let mut row =
            |op: &str, thread: u32, object: String, start: i64, length: i64, bytes: u64| {
                text.push_str(&format!(
                    "{n}\t{thread}\t{op}\tc\t1\t{bytes}\tfile://\t{object}\t\t{}\t\t{}\t{length}\n",
                    at(start),
                    at(start + length)
                ));
                n += 1;
            };
        for c in 0..CHUNKS {
            row(
                "PUT",
                0,
                format!("chunk-{c:04}"),
                i64::from(c) * 1_000_000,
                5_000_000,
                chunk,
            );
        }
        for load in 1..=LOADS {
            let t = i64::from(load) * 3 * SECOND;
            for k in 0..3 {
                let object = format!("chunk-{:04}", (load + k) % CHUNKS);
                row(
                    "GET",
                    load,
                    object,
                    t + i64::from(k) * 1_000_000,
                    20_000_000 + extra_read_ns,
                    chunk,
                );
            }
            row(
                "PUT",
                0,
                format!("new-{load:04}"),
                t + SECOND,
                5_000_000,
                chunk,
            );
            if load > 2 {
                row(
                    "DELETE",
                    0,
                    format!("new-{:04}", load - 2),
                    t + 2 * SECOND,
                    1_000_000,
                    0,
                );
            }
        }
        text
    }

    /// What is present at minutes 1 to 7: the chunks, and the two newest objects (written 2 s and 5 s before the minute,
    /// deleted after it).
    fn present_text() -> String {
        present_text_of(CHUNK)
    }

    fn present_text_of(chunk: u64) -> String {
        let mut text = String::from("minute\tfile\tbytes\n");
        for minute in 1..8u32 {
            for c in 0..CHUNKS {
                text.push_str(&format!("{minute}\tchunk-{c:04}\t{chunk}\n"));
            }
            for load in [20 * minute - 2, 20 * minute - 1] {
                text.push_str(&format!("{minute}\tnew-{load:04}\t{chunk}\n"));
            }
        }
        text
    }

    /// A job file with one engine replay stage; `options` are more of its settings, indented by six spaces.
    fn job(path: &Path, agents: &[&Agent], options: &str) -> PathBuf {
        let list: String = agents
            .iter()
            .map(|a| {
                format!(
                    "    - address: \"{}\"\n      id: \"{}\"\n",
                    a.address(),
                    a.id
                )
            })
            .collect();
        std::fs::write(
            path,
            format!(
                "duration: 1s\nconcurrency: 1\nworkload:\n  - op: get\n    path: \"unused\"\n    weight: 100\ndistributed:\n  agents:\n{list}  shared_filesystem: false\n  tree_creation_mode: isolated\n  path_selection: random\n  stages:\n    - name: replay\n      order: 1\n      type: engine_replay\n      completion: tasks_done\n      op_log: trace.tsv\n      engines: 4\n      start_from: 1m\n      start_to: 4m\n{options}"
            ),
        )
        .unwrap();
        path.to_path_buf()
    }

    /// Agents that each find `trace.tsv` and `present.tsv` in their working directory.
    fn agents(work: &Path, n: usize, trace: &str, env: &[(&str, &str)]) -> Vec<Agent> {
        (1..=n)
            .map(|i| {
                let dir = work.join(format!("a{i}"));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("trace.tsv"), trace).unwrap();
                std::fs::write(dir.join("present.tsv"), present_text()).unwrap();
                let env: Vec<(&str, &str)> = if i == n { env.to_vec() } else { Vec::new() };
                Agent::start_env(&dir, &format!("agent-{i}"), &env)
            })
            .collect()
    }

    fn report(out: &Output, cwd: &Path) -> serde_json::Value {
        let dir = results_dir(out, cwd);
        serde_json::from_str(
            &std::fs::read_to_string(dir.join("engine_replay_report.json")).unwrap(),
        )
        .unwrap()
    }

    fn without_hosts(mut v: serde_json::Value) -> serde_json::Value {
        let o = v.as_object_mut().unwrap();
        o.remove("hosts");
        o.remove("worst_hosts");
        v
    }

    /// Tests 1 and 6: two hosts make the same report as one host with all engines (the simulation is exact).
    #[test]
    fn two_hosts_report_what_one_host_reports() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let trace = trace_text(0);
        let a = agents(work, 2, &trace, &[]);
        let refs: Vec<&Agent> = a.iter().collect();
        let options = "      simulate: recorded\n      recorded_duration: 20s\n";
        let cfg = job(&work.join("job.yaml"), &refs, options);
        let out = run_job(&cfg, "sim", &refs);
        assert_job_ok(&out, &refs);
        let several = report(&out, &ctl_cwd(refs[0], "sim"));
        assert_eq!(several["hosts"].as_array().unwrap().len(), 2, "{several}");

        let single = work.join("single.json");
        let alone = Command::new(assert_cmd::cargo::cargo_bin!("sai3-bench"))
            .args([
                "replay",
                "--op-log",
                work.join("a1/trace.tsv").to_str().unwrap(),
            ])
            .args([
                "--engines",
                "4",
                "--start-from",
                "1m",
                "--start-to",
                "4m",
                "--simulate",
                "recorded",
            ])
            .args([
                "--recorded-duration",
                "20s",
                "--report",
                single.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            alone.status.success(),
            "{}",
            String::from_utf8_lossy(&alone.stdout)
        );
        let one: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&single).unwrap()).unwrap();
        assert_eq!(without_hosts(several), one);
    }

    /// Test 2: a host with another trace is refused before any storage is touched.
    #[test]
    fn a_host_with_another_trace_is_refused_before_any_io() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let a = [
            agents(&work.join("x"), 1, &trace_text(0), &[]).remove(0),
            agents(&work.join("y"), 1, &trace_text(1), &[]).remove(0),
        ];
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 10s\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let out = run_ctl(
            &["run", "--config", cfg.to_str().unwrap()],
            &ctl_cwd(refs[0], "refused"),
            CTL_LIMIT,
            &refs,
        );
        assert!(!out.status.success());
        let text = text_of(&out, &refs);
        assert!(text.contains("has another trace"), "{text}");
        assert!(!target.exists(), "nothing may be written");
        let r = report(&out, &ctl_cwd(refs[0], "refused"));
        assert!(
            r["error"].as_str().unwrap().contains("has another trace"),
            "{r}"
        );
    }

    /// Tests 3, and the real driver on several hosts: a host whose clock is 400 ms ahead starts with the others.
    #[test]
    fn hosts_start_together_whatever_their_clocks_say() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let a = agents(
            work,
            2,
            &trace_text(0),
            &[("SAI3_AGENT_CLOCK_SKEW_MS", "400")],
        );
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 10s\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let out = run_job(&cfg, "skew", &refs);
        assert_job_ok(&out, &refs);
        let r = report(&out, &ctl_cwd(refs[0], "skew"));
        assert_eq!(r["complete"], true, "{r}");
        let offsets: Vec<i64> = r["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["start_offset_ns"].as_i64().unwrap())
            .collect();
        // The real starts, from the agents' own logs
        let real: Vec<i64> = refs
            .iter()
            .map(|a| {
                let log = a.agent_log();
                let line = log
                    .lines()
                    .find(|l| l.contains("engine clocks started at"))
                    .unwrap_or_else(|| panic!("{log}"));
                line.split("started at ")
                    .nth(1)
                    .unwrap()
                    .split(' ')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect();
        let spread = (real[0] - real[1]).abs();
        assert!(
            spread < 10_000_000,
            "the hosts really started {spread} ns apart; reported {offsets:?}"
        );
        assert!(offsets.iter().all(|o| *o < 10_000_000), "{offsets:?}");
        // Each host's clock offset is reported with its uncertainty: the second runs 400 ms ahead.
        let hosts = r["hosts"].as_array().unwrap();
        let offset = |i: usize| {
            hosts[i]["clock_offset_ns"]
                .as_i64()
                .unwrap_or_else(|| panic!("{r}"))
        };
        let uncertainty = |i: usize| {
            hosts[i]["clock_uncertainty_ns"]
                .as_i64()
                .unwrap_or_else(|| panic!("{r}"))
        };
        assert!(offset(0).abs() < 50_000_000, "{r}");
        assert!((offset(1) - 400_000_000).abs() < 50_000_000, "{r}");
        assert!(
            uncertainty(0) > 0 && uncertainty(0) < 50_000_000 && uncertainty(1) < 50_000_000,
            "{r}"
        );
        for engine in 1..=4 {
            assert!(
                target
                    .join(format!("engine-{engine:04}/chunk-0000"))
                    .exists(),
                "prefill of engine {engine}"
            );
        }
    }

    /// Test 4: one host that falls behind stops all of them, and the run says the storage could not keep up (exit 3).
    #[test]
    fn one_host_too_slow_stops_all() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let a = agents(work, 2, &trace_text(0), &[]);
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 30s\n      max_slowdown: 1.2\n      progress_secs: 1\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let ctl = Ctl::spawn(
            &["run", "--config", cfg.to_str().unwrap()],
            &ctl_cwd(refs[0], "slow"),
        );
        let t0 = Instant::now();
        while !refs[1].agent_log().contains("engine clocks started at") {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "{}",
                refs[1].agent_log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // The second host stands still for 10 s: its engines fall behind by more than the 20% allowed.
        unsafe { libc::kill(refs[1].pid(), libc::SIGSTOP) };
        std::thread::sleep(Duration::from_secs(10));
        unsafe { libc::kill(refs[1].pid(), libc::SIGCONT) };
        let out = ctl.finish(CTL_LIMIT, || agent_logs(&refs));
        assert_eq!(out.status.code(), Some(3), "{}", text_of(&out, &refs));
        let r = report(&out, &ctl_cwd(refs[0], "slow"));
        assert_eq!(r["stretch"]["cannot_keep_up"], true, "{r}");
        let why = r["error"].as_str().unwrap().to_string();
        assert!(
            why.contains("engine 0003") || why.contains("engine 0004"),
            "an engine of the second host: {why}"
        );
        // The first host gave up too, before its stretch was over.
        let first = &r["hosts"][0];
        assert_eq!(first["agent"], "agent-1");
        // B-001: each line appears once: the controller prints it, the host does not.
        assert!(
            !refs[1].agent_log().contains("progress after"),
            "{}",
            refs[1].agent_log()
        );
        // B-001: the controller showed how far the engines had come, and warned before the stop.
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            said.contains("agent-2: progress") && said.contains("agent-1: progress"),
            "{}",
            text_of(&out, &refs)
        );
        assert!(
            said.lines()
                .any(|l| l.starts_with("agent-2:   WARNING: engine 000")
                    && (l.contains("is projected to come to the end of its stretch")
                        || l.contains("has made no progress"))),
            "{}",
            text_of(&out, &refs)
        );
    }

    /// Test 5: a host that is lost makes the run fail and is named; the others stop.
    #[test]
    fn a_lost_host_is_named_and_the_others_stop() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let mut a = agents(work, 2, &trace_text(0), &[]);
        let target = work.join("target");
        let refs: Vec<&Agent> = a.iter().collect();
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 60s\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let ctl = Ctl::spawn(
            &["run", "--config", cfg.to_str().unwrap()],
            &ctl_cwd(refs[0], "lost"),
        );
        let t0 = Instant::now();
        while !refs[1].agent_log().contains("engine clocks started at") {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "{}",
                refs[1].agent_log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_secs(2));
        a[1].kill(libc::SIGKILL);
        let refs: Vec<&Agent> = a.iter().collect();
        let out = ctl.finish(CTL_LIMIT, || agent_logs(&refs));
        assert!(!out.status.success());
        let text = text_of(&out, &refs);
        assert!(text.contains("agent-2"), "{text}");
        // The report says the run is not valid, and why.
        let r = report(&out, &ctl_cwd(refs[0], "lost"));
        assert_eq!(r["complete"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("agent-2"), "{r}");
        // The first host stopped its replay and is free again.
        let t0 = Instant::now();
        while !a[0].agent_log().contains("nothing of job 1 is left") {
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "{}",
                a[0].agent_log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// A host that fails (here a read of an object that is gone) stops every host at once; the run is not valid and
    /// names it.
    #[test]
    fn a_failing_host_stops_all() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let a = agents(work, 2, &trace_text(0), &[]);
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 90s\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let ctl = Ctl::spawn(
            &["run", "--config", cfg.to_str().unwrap()],
            &ctl_cwd(refs[0], "fails"),
        );
        let t0 = Instant::now();
        while !refs[1].agent_log().contains("engine clocks started at") {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "{}",
                refs[1].agent_log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // Every chunk of engine 3 (on the second host) disappears: its next read fails.
        for c in 0..CHUNKS {
            let _ = std::fs::remove_file(target.join(format!("engine-0003/chunk-{c:04}")));
        }
        let stopped = Instant::now();
        let out = ctl.finish(CTL_LIMIT, || agent_logs(&refs));
        assert!(
            stopped.elapsed() < Duration::from_secs(30),
            "the first host went on: {:?}",
            stopped.elapsed()
        );
        assert!(!out.status.success(), "{}", text_of(&out, &refs));
        let r = report(&out, &ctl_cwd(refs[0], "fails"));
        assert_eq!(r["complete"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("agent-2"), "{r}");
    }

    /// A host whose messages make no sense ends the job at once (the controller's own way to stop a job), and the
    /// engine replay still gets its report, which says why.
    #[test]
    fn a_host_that_breaks_the_rules_still_gets_a_report() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let fake = super::fake_agent::FakeAgent::start(
            super::fake_agent::Behaviour::EngineReplayTooManyParts,
        );
        let spec = vec![(format!("127.0.0.1:{}", fake.port), "agent-1".to_string())];
        let stage = "    - {name: replay, order: 1, type: engine_replay, completion: tasks_done, op_log: t.tsv, engines: 1, simulate: recorded}\n";
        let cfg = write_cfg_for(
            &work.join("job.yaml"),
            &spec,
            &work.join("data"),
            Barrier::None,
            stage,
            "",
        );
        let cwd = work.join("ctl");
        let out = run_ctl(
            &[
                "run",
                "--config",
                cfg.to_str().unwrap(),
                "--start-delay",
                "0",
            ],
            &cwd,
            CTL_LIMIT,
            &[],
        );
        assert!(!out.status.success());
        let r = report(&out, &cwd);
        assert_eq!(r["complete"], false, "{r}");
        let why = r["error"].as_str().unwrap();
        assert!(why.contains("parts") && why.contains("agent-1"), "{why}");
    }

    /// A trace of few reads with long gaps: the chunks are written first; each engine's 40 s from minute 1 and minute 2
    /// read at 1 s, 2 s and 32 s (nothing in between for 30 s); the recording ends at minute 3.
    fn gappy_trace(extra: u32) -> String {
        let at = |ns: i64| {
            let base = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
            (base + chrono::Duration::nanoseconds(ns))
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        };
        let mut text = String::from(
            "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
        );
        let mut n = 0;
        let mut row = |op: &str, thread: u32, object: String, start: i64| {
            let bytes = CHUNK;
            text.push_str(&format!(
                "{n}\t{thread}\t{op}\tc\t1\t{bytes}\tfile://\t{object}\t\t{}\t\t{}\t1000000\n",
                at(start),
                at(start + 1_000_000)
            ));
            n += 1;
        };
        for c in 0..CHUNKS {
            row("PUT", 0, format!("chunk-{c:04}"), i64::from(c) * 1_000_000);
        }
        for minute in [1i64, 2] {
            for (k, offset) in [1i64, 2, 32].into_iter().enumerate() {
                let c = (k as u32 + 1) % CHUNKS;
                row(
                    "GET",
                    1 + k as u32,
                    format!("chunk-{c:04}"),
                    (minute * 60 + offset) * SECOND,
                );
            }
        }
        // Objects written between the two minutes, present at minute 2
        for e in 0..extra {
            row(
                "PUT",
                5,
                format!("extra-{e:04}"),
                105 * SECOND + i64::from(e) * 1_000_000,
            );
        }
        // The recording goes on past the end of the second engine's 40 s
        row("GET", 4, "chunk-0000".to_string(), 180 * SECOND);
        text
    }

    /// What is present at minutes 1 and 2: the chunks, and at minute 2 also the `extra` objects written before it
    fn gappy_present(extra: u32) -> String {
        let mut text = String::from("minute\tfile\tbytes\n");
        for minute in 1..3u32 {
            for c in 0..CHUNKS {
                text.push_str(&format!("{minute}\tchunk-{c:04}\t{CHUNK}\n"));
            }
        }
        for e in 0..extra {
            text.push_str(&format!("2\textra-{e:04}\t{CHUNK}\n"));
        }
        text
    }

    /// Two hosts of one engine each (minute 1 and minute 2) replaying [`gappy_trace`] with an operation time limit of
    /// 2 s; the second host has `env`, and minute 2 has `extra` objects more.
    fn gappy_run(
        work: &Path,
        tag: &str,
        extra: u32,
        env: &[(&str, &str)],
    ) -> (Output, PathBuf, Vec<Agent>) {
        let a: Vec<Agent> = (1..=2)
            .map(|i| {
                let dir = work.join(format!("a{i}"));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("trace.tsv"), gappy_trace(extra)).unwrap();
                std::fs::write(dir.join("present.tsv"), gappy_present(extra)).unwrap();
                let env: Vec<(&str, &str)> = if i == 2 { env.to_vec() } else { Vec::new() };
                Agent::start_env(&dir, &format!("agent-{i}"), &env)
            })
            .collect();
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 40s\n      op_timeout_secs: 2\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let text = std::fs::read_to_string(&cfg)
            .unwrap()
            .replace("engines: 4", "engines: 2")
            .replace("start_to: 4m", "start_to: 2m");
        std::fs::write(&cfg, text).unwrap();
        let cwd = ctl_cwd(refs[0], tag);
        let ctl = Ctl::spawn(&["run", "--config", cfg.to_str().unwrap()], &cwd);
        let out = ctl.finish(super::B005_LIMIT, || agent_logs(&refs));
        (out, cwd, a)
    }

    /// Review of B-005, point 1: a replay whose trace has nothing to do for longer than the operation time limit and its
    /// margin (30 s against 2 s and 10 s) is not stuck: a host's replay is no storage operation.
    #[test]
    fn a_gap_in_the_trace_longer_than_the_limit_passes() {
        let tmp = TempDir::new().unwrap();
        let (out, _, a) = gappy_run(tmp.path(), "gap", 0, &[]);
        let refs: Vec<&Agent> = a.iter().collect();
        assert_job_ok(&out, &refs);
        assert!(!text_of(&out, &refs).contains("none has ended"));
    }

    /// Review of B-005, point 1: the first host waits at the barrier after its prefill while the second host's writes go
    /// on (each 1.5 s late, under the 2 s limit, eight at a time: about 24 s): the waiting host is not stuck.
    #[test]
    // Needs the test hooks of the agent
    #[cfg_attr(not(feature = "test-hooks"), ignore)]
    fn a_host_waiting_at_a_barrier_past_the_limit_passes() {
        let tmp = TempDir::new().unwrap();
        let (out, _, a) = gappy_run(
            tmp.path(),
            "barrier",
            128,
            &[(sai3_bench::constants::NEVER_ANSWERS_ENV, "put:extra-@1.5")],
        );
        let refs: Vec<&Agent> = a.iter().collect();
        assert_job_ok(&out, &refs);
        assert!(!text_of(&out, &refs).contains("none has ended"));
    }

    /// B-005: on two hosts, the second host's reads never answer. They fail after the time limit, naming the object;
    /// the run ends with that error and a report, and both hosts stop and take the next job.
    #[test]
    // Needs the test hooks of the agent
    #[cfg_attr(not(feature = "test-hooks"), ignore)]
    fn reads_that_never_answer_end_the_replay_on_every_host() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let a = agents(
            work,
            2,
            &trace_text(0),
            // A read of a local file runs in a blocking thread of the job, as the operation "read" (review of B-005, 3)
            &[(sai3_bench::constants::NEVER_ANSWERS_ENV, "read:chunk-")],
        );
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 30s\n      op_timeout_secs: 2\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let cwd = ctl_cwd(refs[0], "never");
        let ctl = Ctl::spawn(&["run", "--config", cfg.to_str().unwrap()], &cwd);
        let out = ctl.finish(super::B005_LIMIT, || agent_logs(&refs));
        assert!(!out.status.success(), "{}", text_of(&out, &refs));
        let r = report(&out, &cwd);
        let why = r["error"].as_str().unwrap_or_default();
        assert!(
            why.contains("took longer than its time limit of 2 s") && why.contains("chunk-"),
            "{r}"
        );
        // The job gate's limit ended it (no other limit applies in an agent): review of B-005, point 8
        assert!(
            refs[1]
                .agent_log()
                .contains("is set aside until it returns"),
            "{}",
            refs[1].agent_log()
        );
        for agent in &refs {
            super::wait_until_free(agent, super::B005_LIMIT);
        }
    }

    /// B-002: any distributed job is refused before it starts on any agent when an agent runs another build than the
    /// controller, with both named; an agent that reports no build is called an older build. The agent of the right
    /// build never begins.
    #[test]
    fn an_agent_of_another_build_stops_the_job_before_it_starts() {
        for (behaviour, words) in [
            (
                super::fake_agent::Behaviour::PingOtherBuild,
                "agent-2 runs build src-0000000000000000 (commit 000000000000)".to_string(),
            ),
            (
                super::fake_agent::Behaviour::PingNoBuild,
                "agent-2 is an older build that does not report one".to_string(),
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            let work = tmp.path();
            let data = work.join("data");
            std::fs::create_dir(&data).unwrap();
            make_objects(&data);
            let agent = Agent::start(&work.join("a1"), "agent-1");
            let fake = super::fake_agent::FakeAgent::start(behaviour);
            let mut spec = specs(&[&agent]);
            spec.push((format!("127.0.0.1:{}", fake.port), "agent-2".to_string()));
            let cfg = write_cfg_for(
                &work.join("job.yaml"),
                &spec,
                &data,
                Barrier::None,
                &exec(1, 120),
                "",
            );
            let t0 = Instant::now();
            let out = run_ctl(
                &[
                    "run",
                    "--config",
                    cfg.to_str().unwrap(),
                    "--start-delay",
                    "0",
                ],
                &ctl_cwd(&agent, "build"),
                CTL_LIMIT,
                &[],
            );
            let text = text_of(&out, &[&agent]);
            assert!(!out.status.success(), "{text}");
            assert!(t0.elapsed() < Duration::from_secs(30), "{text}");
            assert!(
                text.contains(&words)
                    && text.contains(&format!(
                        "the controller runs build {}",
                        sai3_bench::constants::BUILD_ID
                    )),
                "{text}"
            );
            assert!(
                !agent.agent_log().contains("Executing"),
                "{}",
                agent.agent_log()
            );
        }
    }

    /// B-002: a host of another build than the controller's is refused, and the report names both builds, although
    /// both report the same version number.
    #[test]
    fn a_host_of_another_build_is_refused() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let fake = super::fake_agent::FakeAgent::start(
            super::fake_agent::Behaviour::EngineReplayOtherBuild,
        );
        let spec = vec![(format!("127.0.0.1:{}", fake.port), "agent-1".to_string())];
        let stage = "    - {name: replay, order: 1, type: engine_replay, completion: tasks_done, op_log: t.tsv, engines: 1, simulate: recorded}\n";
        let cfg = write_cfg_for(
            &work.join("job.yaml"),
            &spec,
            &work.join("data"),
            Barrier::None,
            stage,
            "",
        );
        let cwd = work.join("ctl");
        let out = run_ctl(
            &[
                "run",
                "--config",
                cfg.to_str().unwrap(),
                "--start-delay",
                "0",
            ],
            &cwd,
            CTL_LIMIT,
            &[],
        );
        assert!(!out.status.success());
        let r = report(&out, &cwd);
        let why = r["error"].as_str().unwrap();
        assert!(
            why.contains("agent-1 runs build 0000000000000000000000000000000000000000")
                && why.contains(&format!(
                    "the controller runs build {}",
                    sai3_bench::constants::BUILD_ID
                )),
            "{why}"
        );
    }

    /// A host may begin its part while the controller still waits for another host to be ready (here the first one
    /// takes its time to check its configuration); its first message must not be lost.
    #[test]
    fn a_host_that_is_ready_early_is_not_forgotten() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let a = agents(work, 2, &trace_text(0), &[]);
        // Checking the configuration lists these files: slow on the first host, quick on the second.
        std::fs::create_dir_all(work.join("a1/big")).unwrap();
        make_many_objects(&work.join("a1/big"), 150_000);
        std::fs::create_dir_all(work.join("a2/big")).unwrap();
        std::fs::write(work.join("a2/big/one"), b"x").unwrap();
        let refs: Vec<&Agent> = a.iter().collect();
        let options = "      simulate: recorded\n      recorded_duration: 20s\n";
        let cfg = job(&work.join("job.yaml"), &refs, options);
        std::fs::write(
            &cfg,
            cfg_text(&cfg).replace("path: \"unused\"", "path: \"file://big/*\""),
        )
        .unwrap();
        let out = run_job(&cfg, "early", &refs);
        assert_job_ok(&out, &refs);
        assert_eq!(report(&out, &ctl_cwd(refs[0], "early"))["complete"], true);
    }

    /// Test 7 on real storage of each node: a moved load reads nothing, and the receiving node writes what the moved
    /// request wrote, into its own folder.
    #[test]
    fn returns_on_another_node_are_written_there() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        let a = agents(work, 2, &trace_text(0), &[]);
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 20s\n      moved_share: 0.5\n      moved_seed: 3\n      moved_storage: per_node\n      recompute_tokens_per_sec: 1000\n      kv_bytes_per_token: 4096\n      recompute_source: a test\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let out = run_job(&cfg, "moved", &refs);
        assert_job_ok(&out, &refs);
        let r = report(&out, &ctl_cwd(refs[0], "moved"));
        assert_eq!(r["complete"], true, "{r}");
        let m = &r["moved"];
        assert!(
            m["loads"].as_u64().unwrap() > 0 && m["reads_not_issued"].as_u64().unwrap() > 0,
            "{m}"
        );
        let extra = m["extra_writes"].as_u64().unwrap();
        assert!(extra > 0, "{m}");
        // The same writes, kept at home only so that its later loads find them: counted apart
        assert_eq!(m["home_writes_kept"].as_u64().unwrap(), extra, "{m}");
        let written: usize = (1..=4)
            .map(|e| {
                std::fs::read_dir(target.join(format!("engine-{e:04}-moved")))
                    .map_or(0, |d| d.count())
            })
            .sum();
        assert!(
            written > 0 && written as u64 <= extra,
            "{written} files for {extra} writes"
        );
        assert_eq!(m["recompute_source"], "a test");
    }

    /// One engine on two GPUs on real storage: the parts NAME.gpuK are written by the prefill, found by the check of what
    /// is present, and read and written by the replay; the report has the GPUs' figures.
    #[test]
    fn engines_on_two_gpus_on_real_storage() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        const BIG: u64 = 1 << 20;
        let a = agents(work, 2, &trace_text_of(0, BIG), &[]);
        for i in 1..=2 {
            std::fs::write(work.join(format!("a{i}/present.tsv")), present_text_of(BIG)).unwrap();
        }
        let refs: Vec<&Agent> = a.iter().collect();
        let target = work.join("target");
        let options = format!(
            "      target: \"file://{}\"\n      prefill: per_host\n      present: present.tsv\n      recorded_duration: 10s\n      gpus_per_engine: 2\n",
            target.display()
        );
        let cfg = job(&work.join("job.yaml"), &refs, &options);
        let out = run_job(&cfg, "gpus", &refs);
        assert_job_ok(&out, &refs);
        let r = report(&out, &ctl_cwd(refs[0], "gpus"));
        assert_eq!(r["complete"], true, "{r}");
        assert_eq!(r["gpus"]["parts_per_object"], 2, "{r}");
        assert_eq!(
            r["gpus"]["most_reads_per_engine"].as_u64().unwrap(),
            6,
            "{r}"
        );
        for part in ["chunk-0000.gpu0", "chunk-0000.gpu1"] {
            let len = std::fs::metadata(target.join("engine-0001").join(part))
                .unwrap()
                .len();
            assert_eq!(len, BIG / 2);
        }
        assert!(!target.join("engine-0001/chunk-0000").exists());
    }
}

// ---------------------------------------------------------------------------------------
// B-005: an operation that never returns, and stage time limits
// ---------------------------------------------------------------------------------------

/// Every test of B-005 ends within this, so that a hang fails instead of stopping the suite.
const B005_LIMIT: Duration = Duration::from_secs(120);

/// Wait until `agent` says its job is over and nothing of it is left: it takes the next job.
fn wait_until_free(agent: &Agent, limit: Duration) {
    let t0 = Instant::now();
    while !agent
        .agent_log()
        .contains("No operation and no task of the job is left")
    {
        assert!(
            t0.elapsed() < limit,
            "the agent is not free:\n{}",
            agent.agent_log()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The STATUS.txt of a results folder under `dir`, if any
fn walkdir_status(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == "STATUS.txt") {
                return Some(p);
            }
        }
    }
    None
}

/// A job file whose GETs time out after 2 s and whose first error ends the stage
fn strict_job(path: &Path, agent: &Agent, data: &Path, stages: &str) -> PathBuf {
    let cfg = write_cfg_for(path, &specs(&[agent]), data, Barrier::None, stages, "");
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(
        &cfg,
        format!("op_timeout_secs: 2\nerror_handling:\n  max_total_errors: 1\n{text}"),
    )
    .unwrap();
    cfg
}

/// B-005: in a plain workload, GETs that never answer fail after the job's time limit with an error that names them;
/// the run ends with that error and a STATUS, and the agent cuts off what is left and takes the next job.
#[test]
// Needs the test hooks of the agent
#[cfg_attr(not(feature = "test-hooks"), ignore)]
fn a_get_that_never_answers_fails_the_run_and_frees_the_agent() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start_env(
        &work.join("a1"),
        "agent-1",
        &[(sai3_bench::constants::NEVER_ANSWERS_ENV, "get:prepared-")],
    );
    let cfg = strict_job(&work.join("job.yaml"), &agent, &data, &exec(1, 30));
    let cwd = ctl_cwd(&agent, "never");
    let t0 = Instant::now();
    let out = run_ctl(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &cwd,
        B005_LIMIT,
        &[],
    );
    let text = text_of(&out, &[&agent]);
    assert!(!out.status.success(), "{text}");
    assert!(t0.elapsed() < Duration::from_secs(60), "{text}");
    assert!(
        text.contains("took longer than its time limit of 2 s") && text.contains("prepared-"),
        "{text}"
    );
    // The job gate's limit ended it (no other limit applies in an agent): review of B-005, point 8
    assert!(
        agent.agent_log().contains("is set aside until it returns"),
        "{}",
        agent.agent_log()
    );
    // The results folder holds a STATUS (where it is said is a matter of B-006, the report of every ending)
    assert!(
        walkdir_status(&cwd).is_some(),
        "no STATUS.txt under {}:\n{text}",
        cwd.display()
    );
    wait_until_free(&agent, B005_LIMIT);
}

/// B-005: a stage with `timeout_secs` that runs longer fails, naming the stage and its limit.
#[test]
fn a_stage_past_its_time_limit_fails() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let stage = "    - {name: long, order: 1, type: execute, duration: 60s, completion: duration, timeout_secs: 2}\n";
    let cfg = write_cfg_for(
        &work.join("job.yaml"),
        &specs(&[&agent]),
        &data,
        Barrier::None,
        stage,
        "",
    );
    let t0 = Instant::now();
    let out = run_ctl(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &ctl_cwd(&agent, "stage-limit"),
        B005_LIMIT,
        &[],
    );
    let text = text_of(&out, &[&agent]);
    assert!(!out.status.success(), "{text}");
    assert!(t0.elapsed() < Duration::from_secs(45), "{text}");
    assert!(
        text.contains("Stage 'long' exceeded its time limit of 2 s"),
        "{text}"
    );
    wait_until_free(&agent, B005_LIMIT);
}

// ---------------------------------------------------------------------------------------
// B-006: a report in every ending
// ---------------------------------------------------------------------------------------

/// Every test of B-006 ends within this: the slowest ending (a startup that waits its 3 s for READY, an abort of 2 s, a
/// cleanup cut short) needs well under it.
const B006_LIMIT: Duration = Duration::from_secs(60);

/// The ending a run wrote (`run_ending.json` in its results folder under `cwd`), and its STATUS.txt
fn ending_under(cwd: &Path) -> Option<(serde_json::Value, String)> {
    let mut stack = vec![cwd.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == "run_ending.json") {
                let json = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
                let status =
                    std::fs::read_to_string(p.with_file_name("STATUS.txt")).unwrap_or_default();
                return Some((json, status));
            }
        }
    }
    None
}

/// The run's ending must be there and say what is expected; the controller's output must say where it is.
fn assert_ending(
    out: &Output,
    cwd: &Path,
    kind: &str,
    phase: &str,
    agent: &str,
) -> serde_json::Value {
    let text = all_text(out);
    let (json, status) = ending_under(cwd)
        .unwrap_or_else(|| panic!("no run_ending.json under {}:\n{text}", cwd.display()));
    assert_eq!(
        (json["kind"].as_str(), json["phase"].as_str()),
        (Some(kind), Some(phase)),
        "{json}\n{text}"
    );
    assert_eq!(json["complete"], false, "{json}");
    assert!(json["agents"].get(agent).is_some(), "{json}");
    assert!(
        status.contains("How the run ended") && status.contains("INCOMPLETE"),
        "{status}"
    );
    assert_one_ending(&status);
    // Review of B-006, point 5: the first line states the final outcome
    let first = status.lines().next().unwrap_or_default();
    assert!(
        first.starts_with("TEST STATUS: FAILURE") && first.contains(kind),
        "{status}"
    );
    assert!(text.contains("Results saved to:"), "{text}");
    assert_eq!(
        json["exit_code"].as_i64(),
        out.status.code().map(i64::from),
        "{json}"
    );
    json
}

/// Exactly one report of the ending (review of B-006, point 1)
fn assert_one_ending(status: &str) {
    assert_eq!(
        status.matches("=== How the run ended ===").count(),
        1,
        "{status}"
    );
}

/// A job against one fake agent; with `interrupt`, Ctrl-C after that long. The folder is kept for the checks.
fn fake_run(
    behaviour: fake_agent::Behaviour,
    extra: &str,
    interrupt: Option<Duration>,
) -> (TempDir, Output, PathBuf) {
    let (tmp, out, cwd, _) = fake_run_counting(behaviour, extra, interrupt);
    (tmp, out, cwd)
}

/// [`fake_run`], also giving how many aborts the fake agent was sent
fn fake_run_counting(
    behaviour: fake_agent::Behaviour,
    extra: &str,
    interrupt: Option<Duration>,
) -> (TempDir, Output, PathBuf, usize) {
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
    let cwd = work.join("ctl");
    let ctl = Ctl::spawn(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &cwd,
    );
    if let Some(after) = interrupt {
        std::thread::sleep(after);
        ctl.signal(libc::SIGINT);
    }
    let out = ctl.finish(B006_LIMIT, String::new);
    let aborts = fake.aborts.load(std::sync::atomic::Ordering::SeqCst);
    (tmp, out, cwd, aborts)
}

/// B-006: a refused build writes its ending.
#[test]
fn a_refused_build_writes_its_ending() {
    let (_tmp, out, cwd) = fake_run(fake_agent::Behaviour::PingOtherBuild, "", None);
    assert!(!out.status.success());
    let json = assert_ending(&out, &cwd, "build_refused", "ping", "agent-1");
    assert!(
        json["reason"]
            .as_str()
            .unwrap()
            .contains("agent-1 runs build src-0000000000000000"),
        "{json}"
    );
}

/// B-006: an agent that cannot be reached at the start writes its ending.
#[test]
fn an_unreachable_agent_writes_its_ending() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    // A port with nothing behind it
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let spec = vec![(format!("127.0.0.1:{port}"), "agent-1".to_string())];
    let cfg = write_cfg_for(
        &work.join("job.yaml"),
        &spec,
        &data,
        Barrier::None,
        &exec(1, 1),
        "",
    );
    let cwd = work.join("ctl");
    let out = run_ctl(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &cwd,
        B006_LIMIT,
        &[],
    );
    assert!(!out.status.success());
    assert_ending(&out, &cwd, "unreachable", "connect", "agent-1");
}

/// B-006: a pre-flight that fails writes its ending.
#[test]
fn a_failed_preflight_writes_its_ending() {
    let (_tmp, out, cwd) = fake_run(
        fake_agent::Behaviour::PreflightNeverAnswers,
        "  agent_ready_timeout: 3\n  grpc_keepalive_interval: 3600\n  grpc_keepalive_timeout: 3600\n",
        None,
    );
    assert!(!out.status.success());
    assert_ending(&out, &cwd, "preflight_failed", "preflight", "agent-1");
}

/// B-006: an agent that never says READY fails the startup, which writes its ending.
#[test]
fn a_startup_failure_writes_its_ending() {
    let (_tmp, out, cwd) = fake_run(
        fake_agent::Behaviour::NoReady,
        "  agent_ready_timeout: 3\n",
        None,
    );
    assert!(!out.status.success());
    assert_ending(&out, &cwd, "startup_failed", "startup", "agent-1");
}

/// B-006: Ctrl-C before the run (here while the pre-flight waits) writes the ending, with the exit status of an
/// interrupted program.
#[test]
fn ctrl_c_before_the_run_writes_its_ending() {
    let (_tmp, out, cwd) = fake_run(
        fake_agent::Behaviour::PreflightNeverAnswers,
        "  grpc_keepalive_interval: 3600\n  grpc_keepalive_timeout: 3600\n",
        Some(Duration::from_secs(3)),
    );
    assert_eq!(out.status.code(), Some(130), "{}", all_text(&out));
    assert_ending(&out, &cwd, "interrupted", "preflight", "agent-1");
}

/// B-006: Ctrl-C during the run stops the agents and writes the ending.
#[test]
fn ctrl_c_during_the_run_writes_its_ending() {
    let (_tmp, agent, ctl) = start_long_stage("");
    let cwd = ctl_cwd(&agent, "long");
    ctl.signal(libc::SIGINT);
    let out = ctl.finish(B006_LIMIT, || agent.agent_log());
    // Review of B-006, point 6: Ctrl-C ends with 130 in every phase
    assert_eq!(out.status.code(), Some(130), "{}", all_text(&out));
    assert_ending(&out, &cwd, "interrupted", "run", "agent-1");
}

/// B-006: a host lost in the middle of the run writes the ending, naming it.
#[test]
fn a_host_lost_in_the_run_writes_its_ending() {
    let (_tmp, mut agent, ctl) = start_long_stage("");
    let cwd = ctl_cwd(&agent, "long");
    agent.kill(libc::SIGKILL);
    let out = ctl.finish(B006_LIMIT, String::new);
    assert!(!out.status.success());
    let json = assert_ending(&out, &cwd, "host_lost", "run", "agent-1");
    assert!(
        json["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("agent-1"),
        "{json}"
    );
}

// ---------------------------------------------------------------------------------------
// Review of B-006: one ending, decided once, in every phase and for every cause
// ---------------------------------------------------------------------------------------

/// Wait until the controller in `cwd` has reached the test hook `hook` (it leaves a file there).
fn wait_for_hook(cwd: &Path, hook: &str) {
    let marker = cwd.join(format!("{hook}.reached"));
    let t0 = Instant::now();
    while !marker.exists() {
        assert!(
            t0.elapsed() < B006_LIMIT,
            "the controller never reached {hook}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A run that finishes writes a complete ending, with SUCCESS on the first line of STATUS and the metadata finished.
#[test]
fn a_complete_run_writes_its_ending() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg_for(
        &work.join("job.yaml"),
        &specs(&[&agent]),
        &data,
        Barrier::None,
        &exec(1, 1),
        "",
    );
    let cwd = ctl_cwd(&agent, "complete");
    let out = run_ctl(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &cwd,
        B006_LIMIT,
        &[&agent],
    );
    assert!(out.status.success(), "{}", text_of(&out, &[&agent]));
    let (json, status) = ending_under(&cwd).expect("an ending");
    assert_eq!(
        (json["kind"].as_str(), json["phase"].as_str()),
        (Some("complete"), Some("post")),
        "{json}"
    );
    assert_eq!(
        (json["complete"].as_bool(), json["exit_code"].as_i64()),
        (Some(true), Some(0)),
        "{json}"
    );
    assert!(status.starts_with("TEST STATUS: SUCCESS"), "{status}");
    assert_one_ending(&status);
    let dir = results_dir(&out, &cwd);
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("metadata.json")).unwrap()).unwrap();
    assert!(
        meta["end_time"].is_string() && meta["complete"] == true,
        "{meta}"
    );
}

/// An agent whose work fails ends the run as agent_failed, and every results file says the results are incomplete.
#[test]
// Needs the test hooks of the agent
#[cfg_attr(not(feature = "test-hooks"), ignore)]
fn a_failed_agent_writes_its_ending_and_marks_the_results_incomplete() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start_env(
        &work.join("a1"),
        "agent-1",
        &[(sai3_bench::constants::NEVER_ANSWERS_ENV, "get:prepared-")],
    );
    let cfg = strict_job(&work.join("job.yaml"), &agent, &data, &exec(1, 30));
    let cwd = ctl_cwd(&agent, "failed");
    let out = run_ctl(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &cwd,
        B006_LIMIT,
        &[],
    );
    assert_eq!(out.status.code(), Some(1), "{}", all_text(&out));
    let json = assert_ending(&out, &cwd, "agent_failed", "run", "agent-1");
    let dir = results_dir(&out, &cwd);
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("metadata.json")).unwrap()).unwrap();
    assert!(
        meta["end_time"].is_string() && meta["complete"] == false,
        "{meta}"
    );
    for tsv in json["results_so_far"].as_array().unwrap() {
        let name = tsv.as_str().unwrap();
        if name.ends_with(".tsv") && !name.starts_with("agents/") && name.contains("results") {
            let text = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(text.contains("# INCOMPLETE"), "{name}:\n{text}");
        }
    }
    assert!(
        json["results_so_far"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f.as_str().unwrap().starts_with("agents/")),
        "{json}"
    );
    wait_until_free(&agent, B006_LIMIT);
}

/// Ctrl-C in the startup (an agent that never says READY) aborts the agent and ends with 130.
#[test]
fn ctrl_c_in_the_startup_aborts_the_agents_and_writes_its_ending() {
    let (_tmp, out, cwd, aborts) = fake_run_counting(
        fake_agent::Behaviour::NoReady,
        "  agent_ready_timeout: 60\n",
        Some(Duration::from_secs(4)),
    );
    assert_eq!(out.status.code(), Some(130), "{}", all_text(&out));
    assert_ending(&out, &cwd, "interrupted", "startup", "agent-1");
    assert!(
        aborts >= 1,
        "the agent was not told to abort:\n{}",
        all_text(&out)
    );
}

/// A one-second job on a real agent, with the controller's test hook `hook`
fn hooked_short_run(tag: &str, hook: &str) -> (TempDir, Agent, Ctl, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    std::fs::create_dir(&data).unwrap();
    make_objects(&data);
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg_for(
        &work.join("job.yaml"),
        &specs(&[&agent]),
        &data,
        Barrier::None,
        &exec(1, 1),
        "",
    );
    let cwd = ctl_cwd(&agent, tag);
    let ctl = Ctl::spawn_env(
        &[
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--start-delay",
            "0",
        ],
        &cwd,
        &[(sai3_bench::constants::CONTROLLER_HOOK_ENV, hook)],
    );
    (tmp, agent, ctl, cwd)
}

/// A complete ending, with `note` in its reason
fn assert_complete_with(out: &Output, cwd: &Path, code: i32, note: &str) {
    assert_eq!(out.status.code(), Some(code), "{}", all_text(out));
    let (json, status) = ending_under(cwd).expect("an ending");
    assert_eq!(
        (
            json["kind"].as_str(),
            json["complete"].as_bool(),
            json["valid"].as_bool()
        ),
        (Some("complete"), Some(true), Some(true)),
        "{json}"
    );
    assert!(
        json["reason"].as_str().unwrap_or_default().contains(note),
        "{json}"
    );
    assert!(status.starts_with("TEST STATUS: SUCCESS"), "{status}");
    assert_one_ending(&status);
}

/// Verification of 6529178, point 2: a signal after the run (its results written) skips the rest of the
/// post-processing at once; the run stays complete and exits 0. SIGTERM the same.
#[test]
#[cfg_attr(not(feature = "test-hooks"), ignore)]
fn a_signal_after_the_run_skips_the_post_processing() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let (_tmp, agent, ctl, cwd) =
            hooked_short_run("post", sai3_bench::constants::HOOK_PAUSE_IN_POST);
        wait_for_hook(&cwd, sai3_bench::constants::HOOK_PAUSE_IN_POST);
        let sent = Instant::now();
        ctl.signal(signal);
        let out = ctl.finish(B006_LIMIT, || agent.agent_log());
        assert!(
            sent.elapsed() < Duration::from_secs(15),
            "signal {signal}: {:?}",
            sent.elapsed()
        );
        assert_complete_with(&out, &cwd, 0, "post-processing skipped");
    }
}

/// Verification of 6529178, point 1: a cleanup that hangs does not keep a complete run from exiting.
#[test]
#[cfg_attr(not(feature = "test-hooks"), ignore)]
fn a_cleanup_that_hangs_does_not_hold_up_the_exit() {
    let (_tmp, agent, ctl, cwd) =
        hooked_short_run("hang", sai3_bench::constants::HOOK_SLOW_CLEANUP);
    let out = ctl.finish(Duration::from_secs(30), || agent.agent_log());
    assert_complete_with(&out, &cwd, 0, "cleanup");
}

/// Verification of 6529178, point 3: a failure after the results are complete (a panic in the run, or in a task)
/// keeps the run complete, with a note and its own exit status.
#[test]
#[cfg_attr(not(feature = "test-hooks"), ignore)]
fn a_failure_after_the_results_keeps_the_run_complete() {
    for hook in [
        sai3_bench::constants::HOOK_PANIC_IN_POST,
        sai3_bench::constants::HOOK_PANIC_IN_POST_TASK,
    ] {
        let (_tmp, agent, ctl, cwd) = hooked_short_run("postfail", hook);
        let out = ctl.finish(B006_LIMIT, || agent.agent_log());
        assert_complete_with(
            &out,
            &cwd,
            sai3_bench::constants::CONTROLLER_POST_FAILED_EXIT,
            "post-processing failed",
        );
    }
}

/// Verification of 6529178, point 4: an agent that acknowledges an abort nobody sent has not completed the run (it used
/// to count as completed, and the run waited for ever): the run fails at once, and STATUS says so.
#[test]
fn an_agent_that_stops_on_its_own_fails_the_run() {
    let (_tmp, out, cwd) = fake_run(fake_agent::Behaviour::AbortedOnItsOwn, "", None);
    assert_eq!(out.status.code(), Some(1), "{}", all_text(&out));
    let json = assert_ending(&out, &cwd, "agent_failed", "run", "agent-1");
    assert!(
        json["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("stopped on its own"),
        "{json}"
    );
}

/// SIGTERM and SIGHUP end a run like Ctrl-C, each with its own exit status.
#[test]
fn sigterm_and_sighup_end_the_run_like_ctrl_c() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let (_tmp, agent, ctl) = start_long_stage("");
        let cwd = ctl_cwd(&agent, "long");
        ctl.signal(signal);
        let out = ctl.finish(B006_LIMIT, || agent.agent_log());
        // Verification of 6529178, point 8: 128 + the signal's number (143, 129)
        assert_eq!(
            out.status.code(),
            Some(128 + signal),
            "signal {signal}: {}",
            all_text(&out)
        );
        assert_ending(&out, &cwd, "interrupted", "run", "agent-1");
    }
}

/// A second Ctrl-C while the stopped run cleans up skips the rest of the cleanup and writes the ending at once.
#[test]
#[cfg_attr(not(feature = "test-hooks"), ignore)]
fn a_second_ctrl_c_during_cleanup_writes_the_ending_at_once() {
    let (_tmp, agent, ctl) = start_long_stage_env(
        "",
        &[(
            sai3_bench::constants::CONTROLLER_HOOK_ENV,
            sai3_bench::constants::HOOK_SLOW_CLEANUP,
        )],
    );
    let cwd = ctl_cwd(&agent, "long");
    ctl.signal(libc::SIGINT);
    wait_for_hook(&cwd, sai3_bench::constants::HOOK_SLOW_CLEANUP);
    let second = Instant::now();
    ctl.signal(libc::SIGINT);
    let out = ctl.finish(B006_LIMIT, || agent.agent_log());
    assert!(
        second.elapsed() < Duration::from_secs(10),
        "{:?}",
        second.elapsed()
    );
    assert_eq!(out.status.code(), Some(130), "{}", all_text(&out));
    let json = assert_ending(&out, &cwd, "interrupted", "run", "agent-1");
    assert!(
        json["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("cleanup"),
        "{json}"
    );
}

/// A panic in the run, in its main future or in one of its tasks, ends it as crashed, with a report.
#[test]
#[cfg_attr(not(feature = "test-hooks"), ignore)]
fn a_panic_ends_the_run_as_crashed() {
    for hook in [
        sai3_bench::constants::HOOK_PANIC_IN_RUN,
        sai3_bench::constants::HOOK_PANIC_IN_TASK,
    ] {
        let (_tmp, agent, ctl) =
            start_long_stage_env("", &[(sai3_bench::constants::CONTROLLER_HOOK_ENV, hook)]);
        let cwd = ctl_cwd(&agent, "long");
        let out = ctl.finish(B006_LIMIT, || agent.agent_log());
        assert_eq!(
            out.status.code(),
            Some(sai3_bench::constants::CONTROLLER_CRASHED_EXIT),
            "{hook}: {}",
            all_text(&out)
        );
        assert_ending(&out, &cwd, "crashed", "run", "agent-1");
        wait_until_free(&agent, B006_LIMIT);
    }
}

// ---------------------------------------------------------------------------------------
// What the controller says about a run
// ---------------------------------------------------------------------------------------

/// Two execute stages of one operation on `target`, on one agent.
fn two_stage_job(work: &Path, agent: &Agent, target: &str, workload: &str) -> PathBuf {
    let path = work.join("job.yaml");
    std::fs::write(
        &path,
        format!(
            "target: \"{target}\"\nduration: 1s\nconcurrency: 2\nworkload:\n  - {workload}\n    weight: 1\n\
             distributed:\n  agents:\n    - address: \"{}\"\n      id: \"{}\"\n  shared_filesystem: false\n  \
             tree_creation_mode: isolated\n  path_selection: random\n  stages:\n{}{}",
            agent.address(),
            agent.id,
            exec(1, 1),
            exec(2, 1),
        ),
    )
    .unwrap();
    path
}

/// The line about direct writes counts all stages. Needs O_DIRECT below the target directory.
#[test]
fn the_controller_prints_the_direct_writes_of_all_stages() {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let work = tmp.path();
    let agent = Agent::start(&work.join("a1"), "agent-1");
    std::fs::create_dir(work.join("data")).unwrap();
    let target = format!("direct://{}/data/", work.display());
    let put = "op: put\n    path: \"o/\"\n    object_size: 65536";
    let cfg = two_stage_job(work, &agent, &target, put);
    let out = run_job(&cfg, "direct", &[&agent]);
    assert_job_ok(&out, &[&agent]);
    let dir = results_dir(&out, &ctl_cwd(&agent, "direct"));
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("metadata.json")).unwrap()).unwrap();
    let writes = metadata["direct_transfers"]["transfers"].as_u64().unwrap();
    // Every stage has the files of the writes it made: together they are all the writes.
    let line = format!(
        "direct:// writes copied because memory was not page aligned: 0 of {writes} (all stages)"
    );
    let text = text_of(&out, &[&agent]);
    assert!(writes > 0 && text.contains(&line), "{text}");
    let console = std::fs::read_to_string(dir.join("console_log.txt")).unwrap();
    assert!(console.contains(&line), "{console}");
}

#[test]
fn a_stage_in_which_nothing_succeeded_fails_the_run() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let target = format!("file://{}/", work.display());
    let cfg = two_stage_job(work, &agent, &target, "op: get\n    path: \"missing\"");
    let out = run_job(&cfg, "fail", &[&agent]);
    let text = text_of(&out, &[&agent]);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(!text.contains("Test PASSED"), "{text}");
    assert!(text.contains("No operation succeeded"), "{text}");
}

#[test]
fn a_prepare_stage_in_which_nothing_succeeded_fails_the_run() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path();
    let data = work.join("data");
    // A folder where each object is to be: every write of the prepare fails.
    for i in 0..6 {
        std::fs::create_dir_all(data.join(format!("prepared-{i:08}.dat"))).unwrap();
    }
    let agent = Agent::start(&work.join("a1"), "agent-1");
    let cfg = write_cfg(
        &work.join("job.yaml"),
        &[&agent],
        &data,
        Barrier::None,
        PREP,
    );
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("enable_metadata_cache: false\n{text}")).unwrap();
    let out = run_job(&cfg, "noprep", &[&agent]);
    let text = text_of(&out, &[&agent]);
    assert!(!out.status.success(), "must fail:\n{text}");
    assert!(!text.contains("Test PASSED"), "{text}");
    assert!(text.contains("No object was prepared: 6 errors"), "{text}");
}
