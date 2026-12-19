//! What an engine folder holds. Prefill and replay look at it in the same way.

use super::real_driver::engine_folder;
use super::store::EngineStore;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;

/// The directory a `file://` or `direct://` target names.
pub(super) fn local_path(target: &str) -> Option<PathBuf> {
    target
        .strip_prefix("file://")
        .or_else(|| target.strip_prefix("direct://"))
        .map(PathBuf::from)
}

/// An entry of an engine folder.
#[derive(Debug, Clone)]
pub(super) struct FolderEntry {
    pub name: String,
    /// A regular file, not a link and not a directory
    pub regular: bool,
    pub bytes: u64,
}

/// What a local engine folder `dir` holds now
fn read_local_folder(dir: &std::path::Path) -> Result<Vec<FolderEntry>> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot look at {}", dir.display())),
        Ok(m) if !m.is_dir() => {
            bail!("{} is not a directory (a link, or a file)", dir.display())
        }
        Ok(_) => {}
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let m = std::fs::symlink_metadata(e.path())?;
        out.push(FolderEntry {
            name: e.file_name().to_string_lossy().to_string(),
            regular: m.is_file(),
            bytes: m.len(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// What an engine folder holds now.
pub(super) async fn read_folder(
    store: &dyn EngineStore,
    target: &str,
    number: u32,
) -> Result<Vec<FolderEntry>> {
    if let Some(root) = local_path(target) {
        let dir = root.join(format!("engine-{number:04}"));
        let shown = dir.display().to_string();
        // System calls that may block: in a blocking thread of the job, within its time limit (B-005)
        crate::job_gate::blocking_op("list", || shown, move || read_local_folder(&dir)).await?
    } else {
        let folder = engine_folder(target, number);
        let mut out = Vec::new();
        for name in store.names_in(&folder).await? {
            let bytes = store
                .size_of(&format!("{folder}/{name}"))
                .await?
                .unwrap_or(0);
            out.push(FolderEntry {
                name,
                regular: true,
                bytes,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}
