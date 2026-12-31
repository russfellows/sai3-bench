//! Op-log merging utilities for multi-worker execution
//!
//! When running with multiple workers (MultiProcess or MultiRuntime modes),
//! each worker writes to a separate op-log file to avoid contention. This
//! module provides utilities to merge those separate files into a single
//! chronologically-ordered op-log using streaming k-way merge.
//!
//! **Note**: s3dlio op-log files are zstd-compressed by default, so this module
//! handles decompression on read and compression on write.
//!
//! ## What is copied
//!
//! A TSV file with the 13 op-log columns is copied as text: every column of every row is
//! written back as it was read, including operations the replay does not model (`HEAD`,
//! `GET_RANGE`, `DELETE_PREFIX`, ...); only `idx` is renumbered to the position in the output.
//! Any other input (JSONL, a TSV with another header, a file with more columns) goes through
//! `OpLogStreamReader`, which does not carry every column: the output is a *reduced copy*, and
//! the functions say so in their report ([`OplogCopyReport::reduced`]).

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
/// From "/tmp/test.tsv", "/tmp/test.tsv.zst" or "file:///tmp/test": "/tmp/test-worker-0.tsv.zst",
/// "/tmp/test-worker-1.tsv.zst", and so on.
pub fn worker_oplog_path(base_path: &Path, worker_id: usize) -> PathBuf {
    // The logger writes zstd-compressed TSV whatever the name, and the reader takes both from the name.
    let base = local_oplog_path(base_path);
    let mut plain = base.clone();
    if plain.extension().is_some_and(|e| e == "zst") {
        plain.set_extension("");
    }
    let base_stem = plain
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("oplog");

    let parent = base.parent().unwrap_or(Path::new("."));

    parent.join(format!("{base_stem}-worker-{worker_id}.tsv.zst"))
}

/// The file the logger writes for `path`: it takes `file://` off.
fn local_oplog_path(path: &Path) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix("file://")) {
        Some(local) => PathBuf::from(local),
        None => path.to_path_buf(),
    }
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
        (other.record.start, other.worker_id).cmp(&(self.record.start, self.worker_id))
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
/// Path to the merged op-log file. If a worker file could not be copied as it is (see the
/// module documentation) the merge says so with a warning; use
/// [`merge_worker_oplogs_report`] to get that as a value.
pub fn merge_worker_oplogs(
    base_path: &Path,
    num_workers: usize,
    keep_worker_files: bool,
) -> Result<PathBuf> {
    let (path, report) = merge_worker_oplogs_report(base_path, num_workers, keep_worker_files)?;
    if let Some(reason) = &report.reduced {
        warn!("{} (the merged op-log is a reduced copy)", reason);
    }
    Ok(path)
}

/// [`merge_worker_oplogs`], returning what was copied too.
pub fn merge_worker_oplogs_report(
    base_path: &Path,
    num_workers: usize,
    keep_worker_files: bool,
) -> Result<(PathBuf, OplogCopyReport)> {
    let mut reduced: Option<String> = None;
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
        if reduced.is_none() {
            reduced = stream
                .reduced_reason()
                .map(|r| format!("{}: {}", worker_path.display(), r));
        }
        streams.push((worker_id, stream));
    }

    if streams.is_empty() {
        bail!("No worker files found to merge");
    }

    info!("Opened {} worker files for merging", streams.len());

    // Create output file
    let output_path = local_oplog_path(base_path);
    let output_count = write_log(&output_path, true, |mut encoder| {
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
        Ok(output_count)
    })?;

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

    Ok((
        output_path,
        OplogCopyReport {
            entries: output_count,
            reduced,
        },
    ))
}

/// Write a new op-log: its header, then what `rows` writes. The last writes happen when the stream is finished, so
/// an error there counts too. A log that could not be written in full is removed.
fn write_log<T>(
    path: &Path,
    compress: bool,
    rows: impl FnOnce(&mut dyn Write) -> Result<T>,
) -> Result<T> {
    let file = File::create(path)
        .with_context(|| format!("Failed to create op-log: {}", path.display()))?;
    let unfinished = || format!("Failed to finish op-log: {}", path.display());
    let write = || -> Result<T> {
        let mut plain = BufWriter::new(file);
        if !compress {
            writeln!(plain, "{}", OPLOG_HEADER)?;
            let written = rows(&mut plain)?;
            plain.flush().with_context(unfinished)?;
            return Ok(written);
        }
        let mut packed = zstd::stream::write::Encoder::new(plain, 1)?;
        writeln!(packed, "{}", OPLOG_HEADER)?;
        let written = rows(&mut packed)?;
        packed
            .finish()
            .and_then(|mut plain| plain.flush())
            .with_context(unfinished)?;
        Ok(written)
    };
    write().inspect_err(|_| {
        // Not a device or a link that was given as the output.
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(path);
        }
    })
}

/// What a sort or merge wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OplogCopyReport {
    /// Rows written
    pub entries: u64,
    /// `None` if every row was copied as text (a 13-column TSV). Otherwise why the output is
    /// only a reduced copy: columns the input cannot give (`thread`, `client_id`, `n_objects`,
    /// `first_byte`, `end`) are written as defaults (0, empty, 1, empty, empty), `HEAD` is
    /// written as `STAT`, and `start` is written in RFC 3339 form.
    pub reduced: Option<String>,
}

/// The header line of the op-log files this module writes (13 tab-separated columns).
const OPLOG_HEADER: &str =
    "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns";

/// One op-log row as text: the 13 columns in the standard order, and the parsed `start` that
/// the rows are ordered by. Merging or sorting a 13-column TSV writes every column back as it
/// was read (only `idx` is renumbered), so nothing depends on which operations the replay
/// models.
#[derive(Debug, Clone)]
pub struct OplogRecord {
    /// The `start` column, parsed (the sort key)
    pub start: DateTime<Utc>,
    /// The 13 columns as text, in the order of [`TSV_COLUMNS`] (`idx` first)
    pub columns: [String; 13],
}

impl OplogRecord {
    /// A record for an entry read from a format without the extra columns (JSONL, or a TSV
    /// with another header): thread 0, no client_id, one object, no first_byte and no end;
    /// `HEAD` becomes `STAT` and `start` is written in RFC 3339 form. This is a reduced copy.
    pub fn from_entry(entry: OpLogEntry) -> Self {
        let start_text = entry
            .start
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        let columns = [
            entry.idx.to_string(),
            "0".to_string(),
            entry.op.to_string(),
            String::new(),
            "1".to_string(),
            entry.bytes.to_string(),
            entry.endpoint,
            entry.file,
            entry.error.unwrap_or_default(),
            start_text,
            String::new(),
            String::new(),
            entry.duration_ns.unwrap_or(0).to_string(),
        ];
        Self {
            start: entry.start,
            columns,
        }
    }
}

/// Reads op-log rows with all 13 columns.
///
/// A TSV file whose header names the 13 columns is read here, column by column, as text. Any
/// other file (JSONL, or a TSV with another header such as a Warp CSV) goes through
/// `OpLogStreamReader`, and its rows get the defaults of [`OplogRecord::from_entry`]; see
/// [`OplogRecordReader::reduced_reason`].
pub struct OplogRecordReader {
    inner: RecordSource,
    reduced: Option<String>,
}

enum RecordSource {
    Tsv {
        lines: std::io::Lines<Box<dyn BufRead>>,
        columns: HashMap<String, usize>,
        line_no: usize,
    },
    Stream(OpLogStreamReader),
}

/// The columns of the 13-column op-log format, in order.
pub const TSV_COLUMNS: [&str; 13] = [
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
        let reduced = if is_tsv {
            "its header does not name the 13 op-log columns".to_string()
        } else {
            "it is not a TSV file (JSONL and CSV rows carry only some of the columns)".to_string()
        };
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
                let names: Vec<String> = header
                    .split('\t')
                    .map(|h| h.trim().to_lowercase())
                    .collect();
                let columns: HashMap<String, usize> = names
                    .iter()
                    .enumerate()
                    .map(|(i, h)| (h.clone(), i))
                    .collect();
                if TSV_COLUMNS.iter().all(|c| columns.contains_key(*c)) {
                    let extra = names.len().saturating_sub(TSV_COLUMNS.len());
                    return Ok(Self {
                        inner: RecordSource::Tsv {
                            lines,
                            columns,
                            line_no: 1,
                        },
                        reduced: (extra > 0).then(|| {
                            format!(
                                "its header has {extra} column(s) beyond the 13 op-log columns, which are not copied"
                            )
                        }),
                    });
                }
            }
        }
        Ok(Self {
            inner: RecordSource::Stream(OpLogStreamReader::from_file(path)?),
            reduced: Some(reduced),
        })
    }

    /// Why the rows of this file cannot be copied as they are, or `None` if they can (a TSV
    /// with the 13 columns). The output of a sort or merge of such a file is a reduced copy.
    pub fn reduced_reason(&self) -> Option<&str> {
        self.reduced.as_deref()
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

/// Read one TSV row as text. Only `start` is parsed (it is the sort key); the operation is
/// kept as written, so operations the replay does not model are copied like any other.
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
    let start_text = get("start");
    let start = DateTime::parse_from_rfc3339(start_text)
        .with_context(|| format!("line {line_no}: invalid start value '{start_text}'"))?
        .with_timezone(&Utc);
    let columns: [String; 13] = std::array::from_fn(|i| get(TSV_COLUMNS[i]).to_string());
    Ok(OplogRecord { start, columns })
}

/// Helper function to write a record to the encoder: all 13 columns as text, `idx` renumbered.
fn write_entry<W: Write>(encoder: &mut W, record: &OplogRecord, idx: u64) -> Result<()> {
    write!(encoder, "{idx}")?;
    for column in &record.columns[1..] {
        write!(encoder, "\t{column}")?;
    }
    writeln!(encoder)?;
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
    let stream = OplogRecordReader::open(path)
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
/// Rows are copied as text (see the module documentation): only `idx` is renumbered, to the
/// position in the output. The returned report says whether the output is a reduced copy.
///
/// # Algorithm
/// 1. Read entries into a sorted window buffer (Vec<OplogRecord>)
/// 2. When window is full, output the earliest entry
/// 3. At EOF, output all remaining entries in sorted order
pub fn sort_oplog_file(
    input_path: &Path,
    output_path: &Path,
    window_size: usize,
) -> Result<OplogCopyReport> {
    info!(
        "Sorting op-log file: {} -> {} (window_size={})",
        input_path.display(),
        output_path.display(),
        window_size
    );

    let stream = OplogRecordReader::open(input_path)
        .with_context(|| format!("Failed to open input file: {}", input_path.display()))?;
    let reduced = stream.reduced_reason().map(str::to_owned);

    // Create output file, compressed if its name ends in .zst
    let compress = output_path.extension().is_some_and(|e| e == "zst");
    let output_count = write_log(output_path, compress, |mut encoder| {
        // Sliding window buffer (kept sorted)
        let mut window: Vec<OplogRecord> = Vec::with_capacity(window_size);
        let mut output_count: u64 = 0;

        for entry_result in stream {
            let record = entry_result?;

            // Insert into sorted position: after the entries with the same start, so that
            // equal starts keep their input order
            let insert_pos = window.partition_point(|e| e.start <= record.start);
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
        Ok(output_count)
    })?;

    info!(
        "Sorted {} entries to {}",
        output_count,
        output_path.display()
    );
    Ok(OplogCopyReport {
        entries: output_count,
        reduced,
    })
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

    /// A worker's file is what the logger writes: zstd-compressed.
    fn write_worker(path: &Path, rows: &[&str]) {
        write_plain(path, rows);
        let packed = zstd::encode_all(std::fs::File::open(path).unwrap(), 1).unwrap();
        std::fs::write(path, packed).unwrap();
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
    fn worker_files_are_named_for_what_the_logger_writes() {
        for (base, want) in [
            ("/t/ops.tsv.zst", "/t/ops-worker-1.tsv.zst"),
            ("ops.tsv.zst", "ops-worker-1.tsv.zst"),
            ("/t/ops.tsv", "/t/ops-worker-1.tsv.zst"),
            ("ops", "ops-worker-1.tsv.zst"),
            ("ops.csv", "ops-worker-1.tsv.zst"),
            ("ops.jsonl", "ops-worker-1.tsv.zst"),
            ("ops.log", "ops-worker-1.tsv.zst"),
            ("ops.log.zst", "ops-worker-1.tsv.zst"),
            ("ops.jsonl.zst", "ops-worker-1.tsv.zst"),
            ("ops.zst", "ops-worker-1.tsv.zst"),
            ("/t/a.b.tsv.zst", "/t/a.b-worker-1.tsv.zst"),
            ("file:///t/ops.tsv.zst", "/t/ops-worker-1.tsv.zst"),
        ] {
            assert_eq!(
                worker_oplog_path(Path::new(base), 1),
                PathBuf::from(want),
                "{base}"
            );
        }
    }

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
        write_worker(&worker_oplog_path(&base, 0), &[ROW_A]);
        write_worker(&worker_oplog_path(&base, 1), &[ROW_B]);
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
        write_worker(&worker_oplog_path(&base, 1), &[ROW_B, ROW_A]);
        write_worker(&worker_oplog_path(&base, 2), &[ROW_A]);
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

    // ---- Issue #91: sort and merge copy rows as text ------------------------------------

    /// The row text without its `idx` column.
    fn without_idx(line: &str) -> String {
        line.split_once('\t').unwrap().1.to_string()
    }

    /// Made-up rows in the shape of the issue: a HEAD, a LIST of two objects, operations the
    /// replay does not model, distinct thread ids and client ids, measured first_byte and end,
    /// and start times in more than one notation. Not in start order.
    fn issue_rows() -> Vec<String> {
        vec![
            "9\t7981520858864097140\tLIST\t\t2\t0\ts3://bkt\tbkt/\t\t2030-05-05T10:00:03.500000000Z\t\t\t789226".to_string(),
            "4\t5357406925723651718\tHEAD\t\t1\t9\ts3://bkt\tbkt/data/x\t\t2030-05-05T10:00:01.449324038Z\t\t2030-05-05T10:00:01.463989263Z\t14665225".to_string(),
            "5\t42\tGET_RANGE\tclient-7\t1\t512\ts3://bkt\tbkt/data/y\t\t2030-05-05T10:00:02.000000000Z\t2030-05-05T10:00:02.000300000Z\t2030-05-05T10:00:02.000900000Z\t900000".to_string(),
            "6\t42\tDELETE_PREFIX\tclient-7\t3\t0\tfile://\t/tmp/dir/\t\t2030-05-05T10:00:02.500+00:00\t\t\t12".to_string(),
            "7\t43\tPUT\tclient-8\t1\t100\tfile://\t/tmp/z\tdisk full\t2030-05-05T10:00:04Z\t2030-05-05T10:00:04.000100000Z\t2030-05-05T10:00:04.000200000Z\t200000".to_string(),
        ]
    }

    #[test]
    fn sort_copies_rows_as_text_whatever_the_operation() {
        let dir = scratch_dir();
        let input = dir.path().join("in.tsv");
        let output = dir.path().join("out.tsv.zst");
        let rows = issue_rows();
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        write_plain(&input, &refs);
        let report = sort_oplog_file(&input, &output, 10).unwrap();
        assert_eq!(report.entries, 5);
        assert_eq!(report.reduced, None, "a 13-column TSV is copied as it is");

        let lines = read_zst_lines(&output);
        assert_eq!(lines[0], HEADER);
        // in start order: HEAD (1.449), GET_RANGE (2.0), DELETE_PREFIX (2.5), LIST (3.5), PUT (4.0)
        let order = [1usize, 2, 3, 0, 4];
        for (out_idx, &in_idx) in order.iter().enumerate() {
            assert_eq!(
                without_idx(&lines[1 + out_idx]),
                without_idx(&rows[in_idx]),
                "row {out_idx} is not the input row {in_idx} as text"
            );
            // idx is the position in the output
            assert!(lines[1 + out_idx].starts_with(&format!("{out_idx}\t")));
        }
        // the things the issue lists, spelled out
        assert!(
            lines[1].contains("\tHEAD\t"),
            "HEAD stays HEAD: {}",
            lines[1]
        );
        assert!(lines[1].starts_with("0\t5357406925723651718\t"));
        assert!(
            lines[4].contains("\tLIST\t\t2\t0\t"),
            "n_objects of the LIST: {}",
            lines[4]
        );
        assert!(lines[2].contains("\tGET_RANGE\t"));
        assert!(lines[3].contains("\tDELETE_PREFIX\t"));
        assert!(
            lines[3].contains("2030-05-05T10:00:02.500+00:00"),
            "start notation kept"
        );
        assert!(lines[5].contains("\tdisk full\t"));
    }

    #[test]
    fn sort_of_a_log_already_in_order_gives_the_same_rows_byte_for_byte() {
        let dir = scratch_dir();
        let input = dir.path().join("in.tsv");
        let output = dir.path().join("out.tsv.zst");
        let mut rows = issue_rows();
        rows.sort_by(|a, b| {
            let start = |r: &str| r.split('\t').nth(9).unwrap().to_string();
            DateTime::parse_from_rfc3339(&start(a))
                .unwrap()
                .cmp(&DateTime::parse_from_rfc3339(&start(b)).unwrap())
        });
        // number the rows as the sort will
        let rows: Vec<String> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| format!("{i}\t{}", without_idx(r)))
            .collect();
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        write_plain(&input, &refs);
        sort_oplog_file(&input, &output, 10).unwrap();
        let lines = read_zst_lines(&output);
        assert_eq!(&lines[1..], &rows[..]);
    }

    #[test]
    fn merge_copies_rows_as_text_whatever_the_operation() {
        let dir = scratch_dir();
        let base = dir.path().join("merged.tsv");
        let rows = issue_rows();
        write_worker(
            &worker_oplog_path(&base, 0),
            &[rows[1].as_str(), rows[3].as_str()],
        );
        write_worker(
            &worker_oplog_path(&base, 1),
            &[rows[2].as_str(), rows[0].as_str(), rows[4].as_str()],
        );
        let (out, report) = merge_worker_oplogs_report(&base, 2, true).unwrap();
        assert_eq!(report.reduced, None);
        let lines = read_zst_lines(&out);
        assert_eq!(lines.len(), 6);
        // both worker files are in start order, as the k-way merge assumes
        let expected = [1usize, 2, 3, 0, 4];
        for (i, &r) in expected.iter().enumerate() {
            assert_eq!(without_idx(&lines[1 + i]), without_idx(&rows[r]), "row {i}");
        }
    }

    #[test]
    fn a_header_with_the_columns_in_another_order_is_copied_in_the_standard_order() {
        let dir = scratch_dir();
        let input = dir.path().join("in.tsv");
        let output = dir.path().join("out.tsv.zst");
        // same 13 columns, start and op first
        std::fs::write(
            &input,
            "start\top\tidx\tthread\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tfirst_byte\tend\tduration_ns\n\
             2030-01-01T00:00:00Z\tHEAD\t3\t17\tc\t1\t9\ts3://b\tb/k\t\t\t\t5\n",
        )
        .unwrap();
        let report = sort_oplog_file(&input, &output, 10).unwrap();
        assert_eq!(report.reduced, None);
        let lines = read_zst_lines(&output);
        assert_eq!(
            lines[1],
            "0\t17\tHEAD\tc\t1\t9\ts3://b\tb/k\t\t2030-01-01T00:00:00Z\t\t\t5"
        );
    }

    #[test]
    fn an_input_that_cannot_be_copied_as_text_is_reported_as_a_reduced_copy() {
        let dir = scratch_dir();
        let output = dir.path().join("out.tsv.zst");

        // JSONL
        let jsonl = dir.path().join("in.jsonl");
        std::fs::write(
            &jsonl,
            "{\"op\":\"GET\",\"bytes\":10,\"endpoint\":\"file://\",\"file\":\"x\",\"start\":\"2030-01-01T00:00:00Z\"}\n",
        )
        .unwrap();
        let report = sort_oplog_file(&jsonl, &output, 10).unwrap();
        let reason = report.reduced.expect("JSONL gives a reduced copy");
        assert!(reason.contains("not a TSV"), "{reason}");

        // a TSV with another header
        let other = dir.path().join("other.tsv");
        std::fs::write(
            &other,
            "operation\tfile\tbytes\tduration_ns\tstart\nGET\tx\t10\t5\t2030-01-01T00:00:00Z\n",
        )
        .unwrap();
        let report = sort_oplog_file(&other, &output, 10).unwrap();
        assert!(report.reduced.unwrap().contains("13 op-log columns"));

        // more columns than the 13: the extra ones are not copied, and that is said
        let wide = dir.path().join("wide.tsv");
        std::fs::write(&wide, format!("{HEADER}\textra\n{ROW_B}\tmore\n")).unwrap();
        let report = sort_oplog_file(&wide, &output, 10).unwrap();
        assert!(report.reduced.unwrap().contains("beyond the 13"));
        let lines = read_zst_lines(&output);
        assert_eq!(without_idx(&lines[1]), without_idx(ROW_B));
    }

    #[test]
    fn a_row_with_no_valid_start_is_an_error_naming_its_line() {
        let dir = scratch_dir();
        let input = dir.path().join("in.tsv");
        let output = dir.path().join("out.tsv.zst");
        write_plain(
            &input,
            &[ROW_A, "1\t0\tGET\t\t1\t1\tfile://\tx\t\tyesterday\t\t\t1"],
        );
        let err = sort_oplog_file(&input, &output, 10)
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 3") && err.contains("start"), "{err}");
    }

    #[test]
    fn the_sort_check_accepts_operations_the_replay_does_not_model() {
        let dir = scratch_dir();
        let input = dir.path().join("in.tsv");
        let rows = issue_rows();
        write_plain(
            &input,
            &[rows[1].as_str(), rows[2].as_str(), rows[3].as_str()],
        );
        assert_eq!(check_oplog_sorted(&input, None).unwrap(), (true, 3, None));
        write_plain(&input, &[rows[2].as_str(), rows[1].as_str()]);
        assert_eq!(
            check_oplog_sorted(&input, None).unwrap(),
            (false, 2, Some(2))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_at_the_last_write_is_an_error_and_keeps_the_workers_files() {
        // So small a log is written only when the stream is finished.
        let dir = scratch_dir();
        let base = dir.path().join("merged.tsv.zst");
        std::os::unix::fs::symlink("/dev/full", &base).unwrap();
        let workers = [worker_oplog_path(&base, 0), worker_oplog_path(&base, 1)];
        write_worker(&workers[0], &[ROW_A]);
        write_worker(&workers[1], &[ROW_B]);
        let merged = merge_worker_oplogs(&base, 2, false);
        assert!(workers.iter().all(|w| w.exists()), "{merged:?}");
        let error = format!("{:#}", merged.unwrap_err());
        assert!(error.contains("No space left"), "{error}");
        assert!(sort_oplog_file(&workers[0], &base, 10).is_err());
    }

    #[test]
    fn a_merge_or_sort_that_fails_leaves_no_partial_log() {
        let dir = scratch_dir();
        let base = dir.path().join("merged.tsv.zst");
        let workers = [worker_oplog_path(&base, 0), worker_oplog_path(&base, 1)];
        write_worker(&workers[0], &[ROW_B]);
        write_worker(&workers[1], &[ROW_A, "not a row"]);
        assert!(merge_worker_oplogs(&base, 2, false).is_err());
        assert!(!base.exists());
        assert!(workers.iter().all(|w| w.exists()));

        let sorted = dir.path().join("sorted.tsv");
        assert!(sort_oplog_file(&workers[1], &sorted, 1).is_err());
        assert!(!sorted.exists());
    }
}
