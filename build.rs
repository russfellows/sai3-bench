//
use std::process::{Command, Stdio};

/// Output of `git args`, trimmed; None if git is missing or fails.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git hash-object --stdin` of `text`: a hash that is the same on every machine.
fn git_hash(text: &str) -> Option<String> {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(text.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The exact build: the commit, and if the tree has changes not committed, `+changes-` and a hash of them (the diff
/// against the commit and every untracked file's content). "unknown" outside a git tree.
fn build_id() -> String {
    let Some(commit) = git(&["rev-parse", "HEAD"]) else {
        return "unknown".to_string();
    };
    let diff = git(&["diff", "HEAD", "--binary"]).unwrap_or_default();
    let untracked = git(&["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
    let mut changes = diff;
    for file in untracked.lines() {
        let blob = git(&["hash-object", file]).unwrap_or_default();
        changes.push_str(&format!("\n{file} {blob}"));
    }
    if changes.trim().is_empty() {
        commit
    } else {
        let hash = git_hash(&changes).unwrap_or_default();
        format!("{commit}+changes-{}", &hash[..hash.len().min(12)])
    }
}

fn main() {
    println!("cargo:rerun-if-changed=proto/iobench.proto");
    // The build id changes with the sources and with what git says: a new commit, a change to the index.
    for path in ["src", "tests", "build.rs", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={path}");
    }
    for which in ["HEAD", "index", "packed-refs"] {
        if let Some(p) = git(&["rev-parse", "--git-path", which]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(p) = git(&["rev-parse", "--git-path", &branch]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    println!("cargo:rustc-env=SAI3_BUILD_ID={}", build_id());
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .out_dir("src/pb") // generate into a real, tracked path
        .compile_protos(&["proto/iobench.proto"], &["proto"])
        .unwrap();
}
