//! The trace of engine replay: read once, held compactly, shared by all engines.
//!
//! Format: tab-separated, a header line, 13 columns (`idx thread op client_id n_objects bytes
//! endpoint file error start first_byte end duration_ns`), optionally zstd-compressed (`.zst`).
//! Columns are found by their header names. Rows are sorted by `start`, ties by `idx` (a trace
//! that is not is sorted here, and a warning is given).
//!
//! * `op` is GET, PUT or DELETE. Any other operation is an error naming the row, or with
//!   `continue_on_error` it is skipped and counted.
//! * `thread` on a GET is its *load number* (at least 1; one number for all the GETs of a load).
//!   On a PUT or DELETE it is ignored here.
//! * `file` is a plain object name.
//! * `start` and `end` are RFC 3339 with nanoseconds; if `end` is empty it is `start` plus
//!   `duration_ns`.
//!
//! Times are kept as integer nanoseconds relative to the *origin* of the trace, the start of its
//! first row.

use anyhow::{anyhow, bail, Context, Result};
use chrono::DateTime;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use tracing::warn;

/// What an operation does to its object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum OpKind {
    Read,
    Write,
    Delete,
}

impl OpKind {
    /// The name in the trace and in logs.
    pub fn name(self) -> &'static str {
        match self {
            OpKind::Read => "GET",
            OpKind::Write => "PUT",
            OpKind::Delete => "DELETE",
        }
    }

    /// True for the operations that change the object.
    pub fn is_write(self) -> bool {
        !matches!(self, OpKind::Read)
    }
}

/// One operation of the trace (48 bytes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TraceRow {
    /// The `idx` column
    pub idx: u64,
    /// Recorded start, ns since the trace origin
    pub start: i64,
    /// Recorded end, ns since the trace origin (never before `start`)
    pub end: i64,
    /// Bytes read or written (0 for a delete)
    pub bytes: u64,
    /// Load number of a GET (0: none)
    pub load: u32,
    /// Index into `Trace::objects`
    pub object: u32,
    pub kind: OpKind,
    /// The GPU of the engine that does it (0 unless the trace is split, see [`Trace::split_for_gpus`])
    pub gpu: u8,
}

/// A trace held in memory: the rows in recorded order and the object names, each once.
#[derive(Debug, Clone, Default)]
pub struct Trace {
    pub rows: Vec<TraceRow>,
    pub objects: Vec<Box<str>>,
    /// Start of the first row, ns since the Unix epoch
    pub origin_unix_ns: i64,
    /// Rows left out because their operation is not GET, PUT or DELETE
    pub skipped_rows: u64,
}

impl Trace {
    /// The name of an object.
    pub fn object_name(&self, object: u32) -> &str {
        &self.objects[object as usize]
    }

    /// Time of the last row start, ns since the origin (0 for an empty trace).
    pub fn last_start(&self) -> i64 {
        self.rows.last().map_or(0, |r| r.start)
    }

    /// The trace of an engine on `parts` GPUs: every object becomes `parts` objects `name.gpuK` of
    /// [`part_sizes`], and every operation one per GPU, on its own part. Loads, times and order stay; the parts of one
    /// row follow each other. With one part it is the same trace.
    /// GPUs of an engine: 1 unless the trace is split (see [`Trace::split_for_gpus`])
    pub fn gpus(&self) -> usize {
        self.rows
            .iter()
            .map(|r| usize::from(r.gpu) + 1)
            .max()
            .unwrap_or(1)
    }

    pub fn split_for_gpus(&self, parts: u32) -> Result<Trace> {
        if parts <= 1 {
            return Ok(self.clone());
        }
        if parts > u32::from(u8::MAX) {
            bail!("at most {} GPUs per engine", u8::MAX);
        }
        let mut objects = Vec::with_capacity(self.objects.len() * parts as usize);
        for name in &self.objects {
            for k in 0..parts {
                objects.push(part_name(name, k, parts).into_boxed_str());
            }
        }
        let mut rows = Vec::with_capacity(self.rows.len() * parts as usize);
        for row in &self.rows {
            let sizes = part_sizes(row.bytes, parts).with_context(|| format!("row {}", row.idx))?;
            for (k, bytes) in sizes.into_iter().enumerate() {
                rows.push(TraceRow {
                    object: row.object * parts + k as u32,
                    bytes,
                    gpu: k as u8,
                    ..*row
                });
            }
        }
        Ok(Trace {
            rows,
            objects,
            origin_unix_ns: self.origin_unix_ns,
            skipped_rows: self.skipped_rows,
        })
    }

    /// Bytes of the largest operation of one kind (for sizing buffers; 0 if there is none).
    pub fn largest(&self, kind: OpKind) -> u64 {
        self.rows
            .iter()
            .filter(|r| r.kind == kind)
            .map(|r| r.bytes)
            .max()
            .unwrap_or(0)
    }
}

/// The name of part `k` of `parts` of an object: the name itself for one part, else `name.gpuK`.
pub fn part_name(name: &str, k: u32, parts: u32) -> String {
    if parts <= 1 {
        name.to_string()
    } else {
        format!("{name}.gpu{k}")
    }
}

/// The sizes of the `parts` parts of an object of `bytes`: the size divided by the number of parts, rounded up to
/// 4 KiB, with the last part taking the rest. The same on every target, so that results stay comparable; the total is
/// the recorded size. An object too small for that is an error (an empty one has empty parts).
pub fn part_sizes(bytes: u64, parts: u32) -> Result<Vec<u64>> {
    let parts = u64::from(parts.max(1));
    if parts == 1 || bytes == 0 {
        return Ok(vec![bytes; parts as usize]);
    }
    let part = bytes.div_ceil(parts).div_ceil(PART_ALIGN) * PART_ALIGN;
    if part * (parts - 1) >= bytes {
        bail!(
            "an object of {bytes} bytes cannot be split into {parts} parts of whole {PART_ALIGN} bytes, the last one not empty"
        );
    }
    let mut sizes = vec![part; parts as usize - 1];
    sizes.push(bytes - part * (parts - 1));
    Ok(sizes)
}

/// Parts of an object are whole multiples of this many bytes (but the last)
const PART_ALIGN: u64 = 4096;

/// How a trace is read.
#[derive(Debug, Clone, Copy, Default)]
pub struct TraceOptions {
    /// Skip (and count) a row that cannot be used instead of stopping at it
    pub continue_on_error: bool,
    /// A GET must have a load number (paced timing); without this it may have none
    pub require_load_numbers: bool,
}

/// An object present at some time, and its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentObject {
    pub name: String,
    pub bytes: u64,
}

/// The objects present at recorded time `t` (ns since the trace origin): the PUTs and DELETEs
/// with recorded start before `t`, applied in recorded order. An object's size is that of its
/// last PUT. Sorted by name.
///
/// An object that a GET before `t` reads but that no PUT before `t` wrote is not in the result:
/// the trace does not say it exists, but it must, for that GET to succeed.
pub fn objects_present_at(trace: &Trace, t: i64) -> Vec<PresentObject> {
    let mut present: HashMap<u32, u64> = HashMap::new();
    for row in trace.rows.iter().take_while(|r| r.start < t) {
        match row.kind {
            OpKind::Write => {
                present.insert(row.object, row.bytes);
            }
            OpKind::Delete => {
                present.remove(&row.object);
            }
            OpKind::Read => {}
        }
    }
    let mut out: Vec<PresentObject> = present
        .into_iter()
        .map(|(o, bytes)| PresentObject {
            name: trace.object_name(o).to_string(),
            bytes,
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Read a trace from a file (`.zst` is decompressed).
pub fn load_trace(path: &Path, options: TraceOptions) -> Result<Trace> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("cannot open trace {}", path.display()))?;
    let is_zst = path.extension().is_some_and(|e| e == "zst");
    let reader: Box<dyn BufRead> = if is_zst {
        Box::new(BufReader::with_capacity(
            1 << 20,
            zstd::stream::read::Decoder::new(file)
                .with_context(|| format!("cannot decompress trace {}", path.display()))?,
        ))
    } else {
        Box::new(BufReader::with_capacity(1 << 20, file))
    };
    parse_trace(reader, options).with_context(|| format!("in trace {}", path.display()))
}

/// Column positions found from the header.
struct Columns {
    idx: Option<usize>,
    thread: Option<usize>,
    op: usize,
    bytes: usize,
    file: usize,
    start: usize,
    end: Option<usize>,
    duration: Option<usize>,
}

impl Columns {
    fn from_header(header: &str) -> Result<Self> {
        let names: HashMap<String, usize> = header
            .split('\t')
            .enumerate()
            .map(|(i, n)| (n.trim().to_lowercase(), i))
            .collect();
        let required = |n: &str| -> Result<usize> {
            names
                .get(n)
                .copied()
                .ok_or_else(|| anyhow!("the header has no '{n}' column"))
        };
        Ok(Self {
            idx: names.get("idx").copied(),
            thread: names.get("thread").copied(),
            op: required("op")?,
            bytes: required("bytes")?,
            file: required("file")?,
            start: required("start")?,
            end: names.get("end").copied(),
            duration: names.get("duration_ns").copied(),
        })
    }
}

fn parse_time(text: &str, what: &str) -> Result<i64> {
    let t =
        DateTime::parse_from_rfc3339(text).map_err(|e| anyhow!("invalid {what} '{text}': {e}"))?;
    t.timestamp_nanos_opt()
        .ok_or_else(|| anyhow!("{what} '{text}' is outside the range of nanosecond times"))
}

fn parse_u64(text: &str, what: &str) -> Result<u64> {
    if text.is_empty() {
        return Ok(0);
    }
    text.parse::<u64>()
        .map_err(|_| anyhow!("invalid {what} '{text}'"))
}

/// A row before its times are made relative to the origin.
struct RawRow {
    idx: u64,
    start: i64,
    end: i64,
    bytes: u64,
    load: u32,
    object: u32,
    kind: OpKind,
}

/// Parse the trace from a reader (a header line, then rows).
pub fn parse_trace<R: BufRead>(reader: R, options: TraceOptions) -> Result<Trace> {
    let mut lines = reader.lines();
    let header = lines
        .next()
        .ok_or_else(|| anyhow!("the trace is empty"))??;
    let cols = Columns::from_header(&header)?;

    let mut raw: Vec<RawRow> = Vec::new();
    let mut intern: HashMap<Box<str>, u32> = HashMap::new();
    let mut objects: Vec<Box<str>> = Vec::new();
    let mut skipped = 0u64;

    for (n, line) in lines.enumerate() {
        let line_no = n + 2;
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let field = |i: usize| -> &str { fields.get(i).copied().unwrap_or("") };
        let idx_text = cols.idx.map_or("", field);
        let idx = if cols.idx.is_some() {
            idx_text.parse::<u64>().unwrap_or(n as u64)
        } else {
            n as u64
        };
        let at = |msg: String| anyhow!("row {idx} (line {line_no}): {msg}");

        let kind = match field(cols.op).to_uppercase().as_str() {
            "GET" => OpKind::Read,
            "PUT" => OpKind::Write,
            "DELETE" => OpKind::Delete,
            other => {
                if options.continue_on_error {
                    skipped += 1;
                    warn!(
                        "row {idx} (line {line_no}): operation '{other}' is not GET, PUT or DELETE, skipped"
                    );
                    continue;
                }
                bail!(
                    "{}",
                    at(format!(
                        "operation '{other}' cannot be replayed (engine replay does GET, PUT and DELETE); use --continue-on-error to skip such rows"
                    ))
                );
            }
        };

        // Everything else that can be wrong with the row.
        let row = (|| -> Result<RawRow> {
            let start = parse_time(field(cols.start), "start")?;
            let duration = cols
                .duration
                .map_or(Ok(0), |i| parse_u64(field(i), "duration_ns"))?;
            let end_text = cols.end.map_or("", field);
            let end = if end_text.is_empty() {
                start
                    .checked_add(
                        i64::try_from(duration).map_err(|_| anyhow!("duration_ns too large"))?,
                    )
                    .ok_or_else(|| anyhow!("duration_ns too large"))?
            } else {
                parse_time(end_text, "end")?
            };
            if end < start {
                bail!("end is before start");
            }
            let bytes = if kind == OpKind::Delete {
                0
            } else {
                parse_u64(field(cols.bytes), "bytes")?
            };
            let load = if kind == OpKind::Read {
                let text = cols.thread.map_or("", field);
                let n = parse_u64(text, "thread (load number)")?;
                u32::try_from(n).map_err(|_| anyhow!("load number '{text}' too large"))?
            } else {
                0
            };
            let name = field(cols.file).trim_start_matches('/');
            check_object_name(name)?;
            let object = match intern.get(name) {
                Some(&o) => o,
                None => {
                    let o = u32::try_from(objects.len())
                        .map_err(|_| anyhow!("more than 4 billion objects"))?;
                    objects.push(name.into());
                    intern.insert(name.into(), o);
                    o
                }
            };
            Ok(RawRow {
                idx,
                start,
                end,
                bytes,
                load,
                object,
                kind,
            })
        })();
        match row {
            Ok(r) => {
                // A GET without a load number is an error in paced timing, and is not
                // skipped with --continue-on-error: the loads would be wrong.
                if r.kind == OpKind::Read && r.load == 0 && options.require_load_numbers {
                    return Err(at(
                        "a GET has no load number (the thread column is 0 or empty), which paced timing needs".to_string(),
                    ));
                }
                raw.push(r)
            }
            Err(e) => {
                let msg = at(format!("{e}"));
                if options.continue_on_error {
                    skipped += 1;
                    warn!("{msg}, skipped");
                    continue;
                }
                return Err(msg);
            }
        }
    }

    // Recorded order: by start, ties by idx.
    if !raw
        .windows(2)
        .all(|w| (w[0].start, w[0].idx) <= (w[1].start, w[1].idx))
    {
        warn!("the trace is not sorted by start (ties by idx): sorting it");
        raw.sort_by_key(|r| (r.start, r.idx));
    }
    let origin = raw.first().map_or(0, |r| r.start);
    let rows = raw
        .into_iter()
        .map(|r| TraceRow {
            idx: r.idx,
            start: r.start - origin,
            end: r.end - origin,
            bytes: r.bytes,
            load: r.load,
            object: r.object,
            kind: r.kind,
            gpu: 0,
        })
        .collect();
    Ok(Trace {
        rows,
        objects,
        origin_unix_ns: origin,
        skipped_rows: skipped,
    })
}

/// An object name is one plain name; it must not leave the folder of its engine.
pub(crate) fn check_object_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("empty object name");
    }
    if name.contains('\0') || name.contains('\\') {
        bail!("object name '{name}' has a character that is not allowed");
    }
    if name.split('/').any(|part| part == ".." || part == ".") {
        bail!("object name '{name}' has a '.' or '..' component");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A trace from rows `(op, load, object, start_ns, end_ns, bytes)`, times in ns after the
    /// origin, idx numbered from 0 in the order given. Made-up data.
    pub fn trace_of(rows: &[(&str, u32, &str, i64, i64, u64)]) -> Trace {
        let base = DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
        let mut text = String::from(
            "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
        );
        for (i, (op, load, object, start, end, bytes)) in rows.iter().enumerate() {
            let s = base + chrono::Duration::nanoseconds(*start);
            let e = base + chrono::Duration::nanoseconds(*end);
            text.push_str(&format!(
                "{i}\t{load}\t{op}\tc\t1\t{bytes}\tfile://\t{object}\t\t{}\t\t{}\t{}\n",
                s.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
                e.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
                end - start
            ));
        }
        parse_trace(text.as_bytes(), TraceOptions::default()).unwrap()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn parts_are_equal_whole_pages_and_add_up() {
        assert_eq!(part_sizes(0, 4).unwrap(), vec![0; 4]);
        assert_eq!(part_sizes(5000, 1).unwrap(), vec![5000]);
        // 32 MiB in 4: four equal parts
        assert_eq!(part_sizes(32 << 20, 4).unwrap(), vec![8 << 20; 4]);
        // 12,320,768 bytes in 3: 4,106,923 each, rounded up to 4,108,288; the last takes the rest
        let sizes = part_sizes(12_320_768, 3).unwrap();
        assert_eq!(sizes, vec![4_108_288, 4_108_288, 4_104_192]);
        assert_eq!(sizes.iter().sum::<u64>(), 12_320_768);
        assert!(part_sizes(8192, 4)
            .unwrap_err()
            .to_string()
            .contains("cannot be split"));
        assert_eq!(part_name("chunk-1", 2, 4), "chunk-1.gpu2");
        assert_eq!(part_name("chunk-1", 0, 1), "chunk-1");
    }

    #[test]
    fn a_split_trace_has_one_operation_per_gpu_on_its_part() {
        let trace = super::test_support::trace_of(&[
            ("PUT", 0, "a", 0, 10, 1 << 20),
            ("GET", 1, "a", 20, 30, 1 << 20),
            ("DELETE", 0, "a", 40, 41, 0),
        ]);
        let split = trace.split_for_gpus(4).unwrap();
        assert_eq!(split.rows.len(), 12);
        assert_eq!(split.objects.len(), 4);
        for (i, r) in split.rows.iter().enumerate() {
            let k = (i % 4) as u32;
            assert_eq!(u32::from(r.gpu), k);
            assert_eq!(split.object_name(r.object), format!("a.gpu{k}"));
        }
        let read: u64 = split
            .rows
            .iter()
            .filter(|r| r.kind == OpKind::Read)
            .map(|r| r.bytes)
            .sum();
        assert_eq!(read, 1 << 20);
        assert!(split
            .rows
            .iter()
            .filter(|r| r.kind == OpKind::Read)
            .all(|r| r.load == 1));
        assert_eq!(trace.split_for_gpus(1).unwrap().rows, trace.rows);
    }

    use super::test_support::trace_of;
    use super::*;

    fn parse(text: &str, options: TraceOptions) -> Result<Trace> {
        parse_trace(text.as_bytes(), options)
    }

    const HEADER: &str =
        "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n";

    #[test]
    fn rows_are_read_with_times_relative_to_the_first_start() {
        let t = trace_of(&[
            ("GET", 1, "a", 1_000, 5_000, 10),
            ("PUT", 0, "b", 2_500, 2_600, 20),
            ("DELETE", 0, "a", 9_000, 9_100, 99),
        ]);
        assert_eq!(t.rows.len(), 3);
        assert_eq!(t.rows[0].start, 0);
        assert_eq!(t.rows[0].end, 4_000);
        assert_eq!(t.rows[1].start, 1_500);
        assert_eq!(t.rows[0].load, 1);
        assert_eq!(t.rows[2].bytes, 0, "a delete has no bytes");
        assert_eq!(t.objects.len(), 2);
        assert_eq!(t.rows[0].object, t.rows[2].object);
    }

    #[test]
    fn an_empty_end_is_start_plus_duration() {
        let text = format!(
            "{HEADER}0\t1\tGET\tc\t1\t5\tfile://\tx\t\t2030-01-01T00:00:00.000000100Z\t\t\t250\n"
        );
        let t = parse(&text, TraceOptions::default()).unwrap();
        assert_eq!(t.rows[0].end - t.rows[0].start, 250);
    }

    #[test]
    fn an_unsupported_operation_is_an_error_naming_the_row_or_is_skipped() {
        let text = format!(
            "{HEADER}0\t0\tGET\tc\t1\t5\tfile://\tx\t\t2030-01-01T00:00:00Z\t\t\t10\n7\t0\tLIST\tc\t1\t0\tfile://\tx\t\t2030-01-01T00:00:01Z\t\t\t10\n"
        );
        let err = parse(&text, TraceOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("row 7") && err.contains("LIST"), "{err}");
        let t = parse(
            &text,
            TraceOptions {
                continue_on_error: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.rows.len(), 1);
        assert_eq!(t.skipped_rows, 1);
    }

    #[test]
    fn a_get_without_a_load_number_is_an_error_when_loads_are_required() {
        let text =
            format!("{HEADER}3\t0\tGET\tc\t1\t5\tfile://\tx\t\t2030-01-01T00:00:00Z\t\t\t10\n");
        for continue_on_error in [false, true] {
            let err = parse(
                &text,
                TraceOptions {
                    require_load_numbers: true,
                    continue_on_error,
                },
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("row 3") && err.contains("load number"),
                "{err}"
            );
        }
        // not required: fine
        assert!(parse(&text, TraceOptions::default()).is_ok());
    }

    #[test]
    fn an_unsorted_trace_is_sorted_by_start_then_idx() {
        let text = format!(
            "{HEADER}1\t1\tGET\tc\t1\t5\tfile://\tb\t\t2030-01-01T00:00:02Z\t\t\t10\n0\t1\tGET\tc\t1\t5\tfile://\ta\t\t2030-01-01T00:00:02Z\t\t\t10\n2\t1\tGET\tc\t1\t5\tfile://\tc\t\t2030-01-01T00:00:01Z\t\t\t10\n"
        );
        let t = parse(&text, TraceOptions::default()).unwrap();
        let idx: Vec<u64> = t.rows.iter().map(|r| r.idx).collect();
        assert_eq!(idx, vec![2, 0, 1]);
    }

    #[test]
    fn object_names_cannot_leave_the_engine_folder() {
        for bad in ["../x", "a/../b", "a\\b", ""] {
            let text = format!(
                "{HEADER}0\t1\tGET\tc\t1\t5\tfile://\t{bad}\t\t2030-01-01T00:00:00Z\t\t\t10\n"
            );
            assert!(parse(&text, TraceOptions::default()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn objects_present_at_applies_puts_and_deletes_before_t_in_order() {
        let t = trace_of(&[
            ("PUT", 0, "a", 0, 10, 100),
            ("PUT", 0, "b", 100, 110, 200),
            ("GET", 1, "a", 150, 160, 100),
            ("PUT", 0, "a", 200, 210, 300),
            ("DELETE", 0, "b", 300, 310, 0),
            ("PUT", 0, "c", 400, 410, 5),
        ]);
        let names = |t_ns: i64| -> Vec<(String, u64)> {
            objects_present_at(&t, t_ns)
                .into_iter()
                .map(|o| (o.name, o.bytes))
                .collect()
        };
        assert!(
            names(0).is_empty(),
            "operations at exactly T are not applied"
        );
        assert_eq!(names(1), vec![("a".to_string(), 100)]);
        assert_eq!(
            names(250),
            vec![("a".to_string(), 300), ("b".to_string(), 200)]
        );
        assert_eq!(names(301), vec![("a".to_string(), 300)]);
        assert_eq!(
            names(i64::MAX),
            vec![("a".to_string(), 300), ("c".to_string(), 5)]
        );
    }
}
