//! The build id: a hash of the source the program is built from, the same with or without git (B-002). Used by
//! `build.rs` (which includes this file) and tested here.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// What the id covers, relative to the package root: these directories (all files in them) and files
pub const SOURCE_DIRS: [&str; 3] = ["src", "tests", "proto"];
pub const SOURCE_FILES: [&str; 3] = ["build.rs", "Cargo.toml", "Cargo.lock"];
/// Left out: written by `build.rs` itself from `proto/`, which the id covers
pub const GENERATED_DIR: &str = "src/pb";
/// Hex digits of the hash in the id
pub const ID_DIGITS: usize = 16;

/// Every file the id covers, as paths relative to `root`, sorted.
pub fn source_files(root: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
            return;
        };
        for e in entries.flatten() {
            let rel = dir.join(e.file_name());
            if rel == Path::new(GENERATED_DIR) {
                continue;
            }
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(root, &rel, out),
                Ok(t) if t.is_file() => out.push(rel),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    for d in SOURCE_DIRS {
        walk(root, Path::new(d), &mut out);
    }
    out.extend(
        SOURCE_FILES
            .iter()
            .map(PathBuf::from)
            .filter(|f| root.join(f).is_file()),
    );
    out.sort();
    out
}

/// The id of the source under `root`: `src-` and the start of the SHA-256 over each covered file's path (with `/`) and
/// content, each preceded by its length.
pub fn source_id(root: &Path) -> String {
    let mut hash = Sha256::new();
    for f in source_files(root) {
        let name = f.to_string_lossy().replace('\\', "/");
        let content = std::fs::read(root.join(&f)).unwrap_or_default();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update((content.len() as u64).to_le_bytes());
        hash.update(&content);
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("src-{}", &hex[..ID_DIGITS])
}

/// Agents whose build is not the controller's: `agents` are (agent, build, label), with an empty build from an agent
/// built before builds were reported. The error names every one and both builds; None if all run the controller's.
pub fn check_builds(
    controller: (&str, &str),
    agents: &[(String, String, String)],
) -> Option<String> {
    let wrong: Vec<String> = agents
        .iter()
        .filter(|(_, build, _)| build != controller.0)
        .map(|(agent, build, label)| {
            if build.is_empty() {
                format!("{agent} is an older build that does not report one")
            } else {
                format!("{agent} runs build {build} ({label})")
            }
        })
        .collect();
    (!wrong.is_empty()).then(|| {
        format!(
            "agents of another build than the controller's: {}; the controller runs build {} ({}). Rebuild and restart every agent from the controller's source",
            wrong.join("; "),
            controller.0,
            controller.1
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(root: &Path, with_git: bool) {
        for (f, text) in [
            ("src/lib.rs", "pub fn a() {}\n"),
            ("src/x/y.rs", "// y\n"),
            ("src/pb/gen.rs", "// generated\n"),
            ("tests/t.rs", "#[test] fn t() {}\n"),
            ("proto/p.proto", "syntax = \"proto3\";\n"),
            ("Cargo.toml", "[package]\n"),
            ("Cargo.lock", "# lock\n"),
            ("build.rs", "fn main() {}\n"),
            ("README.md", "not covered\n"),
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        if with_git {
            std::fs::create_dir_all(root.join(".git/refs")).unwrap();
            std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/x\n").unwrap();
        }
    }

    /// The same source gives the same id with and without git; one byte more gives another. Files outside the source
    /// and the generated code do not count.
    #[test]
    fn the_id_is_that_of_the_source_alone() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        tree(a.path(), true);
        tree(b.path(), false);
        let id = source_id(a.path());
        assert!(id.starts_with("src-") && id.len() == 4 + ID_DIGITS, "{id}");
        assert_eq!(id, source_id(b.path()));
        std::fs::write(b.path().join("README.md"), "other\n").unwrap();
        std::fs::write(b.path().join("src/pb/gen.rs"), "// other\n").unwrap();
        assert_eq!(id, source_id(b.path()));
        // One byte, the same length
        std::fs::write(b.path().join("src/x/y.rs"), "// z\n").unwrap();
        assert_ne!(id, source_id(b.path()));
    }

    #[test]
    fn agents_of_another_build_are_named() {
        let a = |id: &str, build: &str| (id.to_string(), build.to_string(), "commit c".to_string());
        assert_eq!(
            check_builds(("src-1", "commit x"), &[a("a", "src-1"), a("b", "src-1")]),
            None
        );
        let e = check_builds(
            ("src-1", "commit x"),
            &[a("a", "src-1"), a("b", "src-2"), a("c", "")],
        )
        .unwrap();
        assert!(e.contains("b runs build src-2 (commit c)"), "{e}");
        assert!(
            e.contains("c is an older build that does not report one"),
            "{e}"
        );
        assert!(
            e.contains("the controller runs build src-1 (commit x)"),
            "{e}"
        );
        assert!(!e.contains("a runs"), "{e}");
    }
}
