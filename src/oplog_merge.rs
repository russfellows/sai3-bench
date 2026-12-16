//! Op-log merging utilities for multi-worker execution
//!
//! When running with multiple workers (MultiProcess or MultiRuntime modes),
//! each worker writes to a separate op-log file to avoid contention. This
//! module provides utilities to merge those separate files into a single
//! chronologically-ordered op-log using streaming k-way merge.
//!
//! **Note**: s3dlio op-log files are zstd-compressed by default, so this module
//! handles decompression on read and compression on write.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

// Use s3dlio-oplog types instead of defining our own
pub use s3dlio_oplog::{OpLogEntry, OpLogStreamReader, OpType};

/// Generate worker-specific op-log path
///
/// Given a base path like "/tmp/test.tsv", generates:
/// - Worker 0: "/tmp/test-worker-0.tsv"
/// - Worker 1: "/tmp/test-worker-1.tsv"
/// - etc.
pub fn worker_oplog_path(base_path: &Path, worker_id: usize) -> PathBuf {
    let base_stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("oplog");

    let extension = base_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("tsv");

    let parent = base_path.parent().unwrap_or(Path::new("."));

    parent.join(format!("{}-worker-{}.{}", base_stem, worker_id, extension))
}

/// Wrapper for OpLogEntry that tracks which worker it came from
/// Used during k-way merge to maintain source information
#[derive(Debug, Clone)]
struct MergeEntry {
    record: OplogRecord,
    worker_id: usize,
}

impl Eq for MergeEntry {}

impl PartialEq for MergeEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl PartialOrd for MergeEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// BinaryHeap is a max-heap, but we want min-heap (earliest timestamp first)
// So we reverse the comparison
//
// Entries with the same start come out in worker order (then in the order the worker
// wrote them), so the merged file does not depend on the heap's internal layout.
impl Ord for MergeEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed for min-heap
        (other.record.entry.start, other.worker_id).cmp(&(self.record.entry.start, self.worker_id))
    }
}

/// Merge multiple worker op-log files using streaming k-way merge
///
/// This uses a min-heap to efficiently merge sorted files without loading
/// everything into memory. Perfect for handling tens of millions of operations.
///
/// **Sorted by start_time** (chronological ordering) - this gives true
/// chronological ordering of when operations began, not when they ended.
///
/// # Arguments
/// * `base_path` - Base path for the merged output file
/// * `num_workers` - Number of worker files to merge
/// * `keep_worker_files` - If true, keep individual worker files; if false, delete them
///
/// # Returns
/// Path to the merged op-log file
pub fn merge_worker_oplogs(
    base_path: &Path,
    num_workers: usize,
    keep_worker_files: bool,
) -> Result<PathBuf> {
    info!(
        "Merging {} worker op-log files using streaming k-way merge...",
        num_workers
    );

    // Open all worker files
    let mut streams: Vec<(usize, OplogRecordReader)> = Vec::new();
    for worker_id in 0..num_workers {
        let worker_path = worker_oplog_path(base_path, worker_id);
        if !worker_path.exists() {
            warn!("Worker file does not exist: {}", worker_path.display());
            continue;
        }

        let stream = OplogRecordReader::open(&worker_path)
            .with_context(|| format!("Failed to open worker file: {}", worker_path.display()))?;
        streams.push((worker_id, stream));
    }

    if streams.is_empty() {
        bail!("No worker files found to merge");
    }

    info!("Opened {} worker files for merging", streams.len());

    // Create output file
    let output_path = base_path.to_path_buf();
    let output_file = File::create(&output_path)
        .with_context(|| format!("Failed to create merged op-log: {}", output_path.display()))?;
    let buf_writer = BufWriter::new(output_file);
    let mut encoder = zstd::stream::write::Encoder::new(buf_writer, 1)?.auto_finish();

    // Write header
    writeln!(encoder, "{}", OPLOG_HEADER)?;

    // Initialize heap with first entry from each worker
    let mut heap: BinaryHeap<MergeEntry> = BinaryHeap::new();
    for (worker_id, stream) in streams.iter_mut() {
        if let Some(record) = stream.next() {
            heap.push(MergeEntry {
                record: record?,
                worker_id: *worker_id,
            });
        }
    }

    let mut output_count = 0u64;

    // Merge loop: take smallest timestamp, write it, read next from that worker
    while let Some(merge_entry) = heap.pop() {
        write_entry(&mut encoder, &merge_entry.record, output_count)?;
        output_count += 1;

        // Read next entry from this worker's stream.  `streams` is indexed by position, and
        // a worker file that does not exist is skipped, so look the stream up by worker id.
        let worker_id = merge_entry.worker_id;
        if let Some((_, stream)) = streams.iter_mut().find(|(id, _)| *id == worker_id) {
            if let Some(next) = stream.next() {
                heap.push(MergeEntry {
                    record: next?,
                    worker_id,
                });
            }
        }
    }

    drop(encoder); // Finish zstd encoding

    info!(
        "Merged {} entries into {}",
        output_count,
        output_path.display()
    );

    // Clean up worker files if requested
    if !keep_worker_files {
        for worker_id in 0..num_workers {
            let worker_path = worker_oplog_path(base_path, worker_id);
            if worker_path.exists() {
                std::fs::remove_file(&worker_path).with_context(|| {
                    format!("Failed to remove worker file: {}", worker_path.display())
                })?;
            }
        }
        info!("Removed {} worker files", num_workers);
    }

    Ok(output_path)
}

/// The header line of the op-log files this module writes (13 tab-separated columns).
const OPLOG_HEADER: &str =
    "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns";

/// The columns of the 13-column op-log format that `OpLogEntry` does not carry, plus the
/// original text of `start` and `duration_ns`, so that merging or sorting a TSV file
/// writes every column back as it was read (only `idx` is renumbered).
#[derive(Debug, Clone)]
pub struct OplogRecord {
    /// The parsed entry (its `idx` is the index in the input file)
    pub entry: OpLogEntry,
    /// `thread` column, as text
    pub thread: String,
    /// `client_id` column, as text
    pub client_id: String,
    /// `n_objects` column, as text
    pub n_objects: String,
    /// `first_byte` column, as text (empty when the input has none)
    pub first_byte: String,
    /// `end` column, as text (empty when the input has none)
    pub end: String,
    /// `start` column, as text, so that its precision is not changed
    pub start_text: String,
    /// `duration_ns` column, as text
    pub duration_text: String,
}

impl OplogRecord {
    /// A record for an entry read from a format without the extra columns (JSONL, or a TSV
    /// with another header): thread 0, no client_id, one object, no first_byte and no end.
    pub fn from_entry(entry: OpLogEntry) -> Self {
        let start_text = entry
            .start
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        let duration_text = entry.duration_ns.unwrap_or(0).to_string();
        Self {
            entry,
            thread: "0".to_string(),
            client_id: String::new(),
            n_objects: "1".to_string(),
            first_byte: String::new(),
            end: String::new(),
            start_text,
            duration_text,
        }
    }
}

/// Reads op-log rows with all 13 columns.
///
/// A TSV file whose header names the 13 columns is read here, column by column. Any other
/// file (JSONL, or a TSV with another header such as a Warp CSV) goes through
/// `OpLogStreamReader`, and its rows get the defaults of [`OplogRecord::from_entry`].
pub struct OplogRecordReader {
    inner: RecordSource,
}

enum RecordSource {
    Tsv {
        lines: std::io::Lines<Box<dyn BufRead>>,
        columns: HashMap<String, usize>,
        line_no: usize,
    },
    Stream(OpLogStreamReader),
}

const TSV_COLUMNS: [&str; 13] = [
    "idx",
    "thread",
    "op",
    "client_id",
    "n_objects",
    "bytes",
    "endpoint",
    "file",
    "error",
    "start",
    "first_byte",
    "end",
    "duration_ns",
];

impl OplogRecordReader {
    /// Open an op-log file (`.tsv`, `.csv`, `.jsonl`, each optionally `.zst`).
    pub fn open(path: &Path) -> Result<Self> {
        let name = path.to_string_lossy();
        let is_tsv = name.ends_with(".tsv") || name.ends_with(".tsv.zst");
        if is_tsv {
            let file = File::open(path)
                .with_context(|| format!("Failed to open file: {}", path.display()))?;
            let reader: Box<dyn BufRead> = if name.ends_with(".zst") {
                Box::new(BufReader::new(zstd::stream::read::Decoder::new(file)?))
            } else {
                Box::new(BufReader::new(file))
            };
            let mut lines = reader.lines();
            if let Some(header) = lines.next() {
                let header = header?;
                let columns: HashMap<String, usize> = header
                    .split('\t')
                    .enumerate()
                    .map(|(i, h)| (h.trim().to_lowercase(), i))
                    .collect();
                if TSV_COLUMNS.iter().all(|c| columns.contains_key(*c)) {
                    return Ok(Self {
                        inner: RecordSource::Tsv {
                            lines,
                            columns,
                            line_no: 1,
                        },
                    });
                }
            }
        }
        Ok(Self {
            inner: RecordSource::Stream(OpLogStreamReader::from_file(path)?),
        })
    }
}

impl Iterator for OplogRecordReader {
    type Item = Result<OplogRecord>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            RecordSource::Stream(s) => s.next().map(|r| r.map(OplogRecord::from_entry)),
            RecordSource::Tsv {
                lines,
                columns,
                line_no,
            } => loop {
                let line = match lines.next()? {
                    Ok(l) => l,
                    Err(e) => return Some(Err(e.into())),
                };
                *line_no += 1;
                if line.trim().is_empty() || line.trim_start().starts_with('#') {
                    continue;
                }
                return Some(parse_tsv_record(&line, columns, *line_no));
            },
        }
    }
}

fn parse_tsv_record(
    line: &str,
    columns: &HashMap<String, usize>,
    line_no: usize,
) -> Result<OplogRecord> {
    let fields: Vec<&str> = line.split('\t').collect();
    let get = |name: &str| -> &str {
        columns
            .get(name)
            .and_then(|&i| fields.get(i))
            .copied()
            .unwrap_or("")
    };
    let num = |name: &str| -> Result<u64> {
        let text = get(name);
        if text.is_empty() {
            return Ok(0);
        }
        text.parse::<u64>()
            .with_context(|| format!("line {line_no}: invalid {name} value '{text}'"))
    };
    let op = get("op")
        .parse::<OpType>()
        .with_context(|| format!("line {line_no}: invalid operation '{}'", get("op")))?;
    let start_text = get("start");
    let start = DateTime::parse_from_rfc3339(start_text)
        .with_context(|| format!("line {line_no}: invalid start value '{start_text}'"))?
        .with_timezone(&Utc);
    let duration_text = get("duration_ns");
    let entry = OpLogEntry {
        idx: num("idx")?,
        op,
        bytes: num("bytes")?,
        endpoint: get("endpoint").to_string(),
        file: get("file").to_string(),
        start,
        duration_ns: if duration_text.is_empty() {
            None
        } else {
            Some(num("duration_ns")?)
        },
        error: Some(get("error").to_string()).filter(|e| !e.is_empty()),
    };
    Ok(OplogRecord {
        entry,
        thread: get("thread").to_string(),
        client_id: get("client_id").to_string(),
        n_objects: get("n_objects").to_string(),
        first_byte: get("first_byte").to_string(),
        end: get("end").to_string(),
        start_text: start_text.to_string(),
        duration_text: duration_text.to_string(),
    })
}

/// Helper function to write a record to the encoder: all 13 columns, `idx` renumbered.
fn write_entry<W: Write>(encoder: &mut W, record: &OplogRecord, idx: u64) -> Result<()> {
    let entry = &record.entry;
    writeln!(
        encoder,
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        idx,
        record.thread,
        entry.op,
        record.client_id,
        record.n_objects,
        entry.bytes,
        entry.endpoint,
        entry.file,
        entry.error.as_deref().unwrap_or(""),
        record.start_text,
        record.first_byte,
        record.end,
        record.duration_text
    )?;
    Ok(())
}

/// Check if an op-log file is sorted by start timestamp
///
/// Reads up to `max_lines` from the file and checks if timestamps are in order.
/// Returns (is_sorted, lines_checked, first_out_of_order_line) where:
/// - is_sorted: true if all checked lines are in chronological order
/// - lines_checked: number of data lines checked (excluding header)
/// - first_out_of_order_line: line number of first out-of-order timestamp, or None if sorted
///
/// # Arguments
/// * `path` - Path to op-log file (supports .zst compression)
/// * `max_lines` - Maximum number of lines to check (None = check all)
pub fn check_oplog_sorted(
    path: &Path,
    max_lines: Option<usize>,
) -> Result<(bool, usize, Option<usize>)> {
    let stream = OpLogStreamReader::from_file(path)
        .with_context(|| format!("Failed to open op-log file: {}", path.display()))?;

    let mut prev_time: Option<DateTime<Utc>> = None;
    let mut line_num = 0;
    let max = max_lines.unwrap_or(usize::MAX);

    for entry_result in stream {
        let entry = entry_result?;
        line_num += 1;

        if let Some(prev) = prev_time {
            if entry.start < prev {
                // Found out-of-order timestamp
                return Ok((false, line_num, Some(line_num)));
            }
        }

        prev_time = Some(entry.start);

        if line_num >= max {
            break;
        }
    }

    Ok((true, line_num, None))
}

/// Sort an op-log file by start timestamp using streaming window-based algorithm
///
/// This function uses a sliding window approach to sort with constant memory usage.
/// The window size should be larger than the maximum out-of-order distance.
///
/// # Arguments
/// * `input_path` - Path to unsorted op-log file (supports .zst compression)
/// * `output_path` - Path for sorted output file (will be zstd-compressed)
/// * `window_size` - Number of entries to buffer (default: 10000)
///
/// # Algorithm
/// 1. Read entries into a sorted window buffer (Vec<OpLogEntry>)
/// 2. When window is full, output the earliest entry
/// 3. At EOF, output all remaining entries in sorted order
pub fn sort_oplog_file(input_path: &Path, output_path: &Path, window_size: usize) -> Result<()> {
    info!(
        "Sorting op-log file: {} -> {} (window_size={})",
        input_path.display(),
        output_path.display(),
        window_size
    );

    let stream = OplogRecordReader::open(input_path)
        .with_context(|| format!("Failed to open input file: {}", input_path.display()))?;

    // Create output file with zstd compression
    let output_file = File::create(output_path)
        .with_context(|| format!("Failed to create output file: {}", output_path.display()))?;
    let buf_writer = BufWriter::new(output_file);
    let mut encoder = zstd::stream::write::Encoder::new(buf_writer, 1)?.auto_finish();

    // Write header
    writeln!(encoder, "{}", OPLOG_HEADER)?;

    // Sliding window buffer (kept sorted)
    let mut window: Vec<OplogRecord> = Vec::with_capacity(window_size);
    let mut output_count: u64 = 0;

    for entry_result in stream {
        let record = entry_result?;

        // Insert into sorted position: after the entries with the same start, so that
        // equal starts keep their input order
        let insert_pos = window.partition_point(|e| e.entry.start <= record.entry.start);
        window.insert(insert_pos, record);

        // If window is full, output the earliest entry
        while window.len() > window_size {
            let oldest = window.remove(0);
            write_entry(&mut encoder, &oldest, output_count)?;
            output_count += 1;
        }
    }

    // Output remaining entries in window (all sorted)
    for entry in window {
        write_entry(&mut encoder, &entry, output_count)?;
        output_count += 1;
    }

    drop(encoder); // Finish zstd stream

    info!(
        "Sorted {} entries to {}",
        output_count,
        output_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = OPLOG_HEADER;

    /// A scratch directory under the build's target directory (never /tmp or a data volume).
    fn scratch_dir() -> tempfile::TempDir {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        std::fs::create_dir_all(&root).unwrap();
        tempfile::Builder::new().tempdir_in(root).unwrap()
    }

    fn write_plain(path: &Path, rows: &[&str]) {
        let mut text = String::from(HEADER);
        text.push('\n');
        for r in rows {
            text.push_str(r);
            text.push('\n');
        }
        std::fs::write(path, text).unwrap();
    }

    fn read_zst_lines(path: &Path) -> Vec<String> {
        let file = File::open(path).unwrap();
        let reader = BufReader::new(zstd::stream::read::Decoder::new(file).unwrap());
        reader.lines().map(|l| l.unwrap()).collect()
    }

    // Two made-up rows with every column set, in the order the format gives them.
    const ROW_A: &str = "7\t3\tGET\tclient-a\t2\t4096\tfile://\tobj-a\t\t2030-01-01T00:00:02.000000123Z\t2030-01-01T00:00:02.000500000Z\t2030-01-01T00:00:02.001000000Z\t1000000";
    const ROW_B: &str =
        "8\t0\tPUT\t\t1\t100\tfile://\tobj-b\t\t2030-01-01T00:00:01.000000000Z\t\t\t5";

    #[test]
    fn sort_keeps_all_thirteen_columns_and_renumbers_idx() {
        let dir = scratch_dir();
        let input = dir.path().join("in.tsv");
        let output = dir.path().join("out.tsv.zst");
        write_plain(&input, &[ROW_A, ROW_B]);
        sort_oplog_file(&input, &output, 10).unwrap();
        let lines = read_zst_lines(&output);
        assert_eq!(lines[0], HEADER);
        // ROW_B starts first; only idx changes (renumbered from 0)
        assert_eq!(
            lines[1],
            "0\t0\tPUT\t\t1\t100\tfile://\tobj-b\t\t2030-01-01T00:00:01.000000000Z\t\t\t5"
        );
        assert_eq!(
            lines[2],
            "1\t3\tGET\tclient-a\t2\t4096\tfile://\tobj-a\t\t2030-01-01T00:00:02.000000123Z\t2030-01-01T00:00:02.000500000Z\t2030-01-01T00:00:02.001000000Z\t1000000"
        );
    }

    #[test]
    fn merge_keeps_all_thirteen_columns() {
        let dir = scratch_dir();
        let base = dir.path().join("merged.tsv");
        write_plain(&worker_oplog_path(&base, 0), &[ROW_A]);
        write_plain(&worker_oplog_path(&base, 1), &[ROW_B]);
        let out = merge_worker_oplogs(&base, 2, true).unwrap();
        let lines = read_zst_lines(&out);
        assert_eq!(lines.len(), 3);
        assert!(lines[1].starts_with("0\t0\tPUT\t\t1\t100\t"));
        assert!(lines[2].starts_with("1\t3\tGET\tclient-a\t2\t4096\t"));
        assert!(lines[2]
            .contains("\t2030-01-01T00:00:02.000500000Z\t2030-01-01T00:00:02.001000000Z\t1000000"));
    }

    #[test]
    fn merge_survives_a_missing_worker_file() {
        // worker 0 has no file; worker 1 and 2 do. The next row of each must still be read.
        let dir = scratch_dir();
        let base = dir.path().join("merged.tsv");
        write_plain(&worker_oplog_path(&base, 1), &[ROW_B, ROW_A]);
        write_plain(&worker_oplog_path(&base, 2), &[ROW_A]);
        let out = merge_worker_oplogs(&base, 3, true).unwrap();
        assert_eq!(read_zst_lines(&out).len(), 1 + 3);
    }

    #[test]
    fn rows_without_the_extra_columns_get_defaults() {
        let dir = scratch_dir();
        let input = dir.path().join("in.jsonl");
        std::fs::write(
            &input,
            "{\"op\":\"GET\",\"bytes\":10,\"endpoint\":\"file://\",\"file\":\"x\",\"start\":\"2030-01-01T00:00:00Z\"}\n",
        )
        .unwrap();
        let output = dir.path().join("out.tsv.zst");
        sort_oplog_file(&input, &output, 10).unwrap();
        let lines = read_zst_lines(&output);
        let cols: Vec<&str> = lines[1].split('\t').collect();
        assert_eq!(cols.len(), 13);
        assert_eq!(cols[1], "0");
        assert_eq!(cols[3], "");
        assert_eq!(cols[10], "");
        assert_eq!(cols[11], "");
    }
}
