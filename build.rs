//
use std::path::Path;
use std::process::{Command, Stdio};

#[path = "src/source_id.rs"]
#[allow(dead_code)]
mod source_id;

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

fn main() {
    println!("cargo:rerun-if-changed=proto/iobench.proto");
    // The build id: a hash of the source itself, with or without git; the commit only as a label for people.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for f in source_id::source_files(root) {
        println!("cargo:rerun-if-changed={}", f.display());
    }
    // New files: in src a new file needs a `mod` line in a file watched above; src/pb is written here, so src is not
    // watched as a whole.
    for d in ["tests", "proto"] {
        println!("cargo:rerun-if-changed={d}");
    }
    for which in ["HEAD", "index"] {
        if let Some(p) = git(&["rev-parse", "--git-path", which]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    println!(
        "cargo:rustc-env=SAI3_BUILD_ID={}",
        source_id::source_id(root)
    );
    let label = match git(&["rev-parse", "--short=12", "HEAD"]) {
        Some(c) if git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty()) => {
            format!("commit {c} with changes")
        }
        Some(c) => format!("commit {c}"),
        None => "no git".to_string(),
    };
    println!("cargo:rustc-env=SAI3_BUILD_LABEL={label}");

    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .out_dir("src/pb") // generate into a real, tracked path
        .compile_protos(&["proto/iobench.proto"], &["proto"])
        .unwrap();
}
