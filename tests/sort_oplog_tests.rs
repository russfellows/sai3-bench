//! `sai3-bench sort`: what the command says about its output.
//!
//! A 13-column TSV is copied as it is (only `idx` is renumbered) and the command says so.
//! Any other input gives a reduced copy, and the command says that plainly.

use assert_cmd::Command;
use std::io::BufRead;

const HEADER: &str =
    "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns";

fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
}

fn sort(file: &std::path::Path) -> (Option<i32>, String, String) {
    let out = Command::cargo_bin("sai3-bench")
        .unwrap()
        .args(["sort", "--files"])
        .arg(file)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn read_zst(path: &std::path::Path) -> Vec<String> {
    let f = std::fs::File::open(path).unwrap();
    std::io::BufReader::new(zstd::stream::read::Decoder::new(f).unwrap())
        .lines()
        .map(|l| l.unwrap())
        .collect()
}

#[test]
fn a_thirteen_column_tsv_is_copied_as_it_is_and_the_command_says_so() {
    let dir = scratch();
    let input = dir.path().join("in.tsv");
    let rows = [
        "1\t77\tHEAD\tc1\t1\t9\ts3://b\tb/x\t\t2030-05-05T10:00:02.000000001Z\t\t2030-05-05T10:00:02.5Z\t4",
        "0\t78\tGET_RANGE\t\t1\t9\ts3://b\tb/y\t\t2030-05-05T10:00:01Z\t2030-05-05T10:00:01.1Z\t\t5",
    ];
    std::fs::write(&input, format!("{HEADER}\n{}\n{}\n", rows[0], rows[1])).unwrap();
    let (code, stdout, stderr) = sort(&input);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stdout.contains("2 rows copied as they are"), "{stdout}");
    assert!(!stdout.contains("REDUCED COPY"), "{stdout}");
    let lines = read_zst(&dir.path().join("in.sorted.tsv.zst"));
    assert_eq!(lines[0], HEADER);
    // sorted by start; every column as read except idx
    assert_eq!(
        lines[1],
        "0\t78\tGET_RANGE\t\t1\t9\ts3://b\tb/y\t\t2030-05-05T10:00:01Z\t2030-05-05T10:00:01.1Z\t\t5"
    );
    assert_eq!(
        lines[2],
        "1\t77\tHEAD\tc1\t1\t9\ts3://b\tb/x\t\t2030-05-05T10:00:02.000000001Z\t\t2030-05-05T10:00:02.5Z\t4"
    );
}

#[test]
fn another_input_gives_a_reduced_copy_and_the_command_says_so() {
    let dir = scratch();
    let input = dir.path().join("in.jsonl");
    std::fs::write(
        &input,
        "{\"op\":\"HEAD\",\"bytes\":10,\"endpoint\":\"file://\",\"file\":\"x\",\"start\":\"2030-01-01T00:00:00Z\"}\n",
    )
    .unwrap();
    let (code, stdout, stderr) = sort(&input);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stdout.contains("REDUCED COPY"), "{stdout}");
    assert!(stdout.contains("not a TSV"), "{stdout}");
    assert!(stdout.contains("HEAD is written as STAT"), "{stdout}");
    assert!(
        stdout.contains("thread, client_id, n_objects, first_byte and end"),
        "{stdout}"
    );
    assert!(!stdout.contains("copied as they are"), "{stdout}");
}

/// Whatever the input is called, the program can read what it wrote.
#[test]
fn a_sorted_file_can_be_read_again() {
    let row = |i: u32, s: u32| {
        format!("{i}\t1\tGET\t\t1\t9\tfile://\t/x{i}\t\t2030-05-05T10:00:0{s}Z\t\t\t5\n")
    };
    let text = format!("{HEADER}\n{}{}", row(0, 2), row(1, 1));
    let replay = |file: &std::path::Path| {
        let out = Command::cargo_bin("sai3-bench")
            .unwrap()
            .args(["replay", "--dry-run", "--op-log"])
            .arg(file)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    for (name, sorted) in [
        ("a.tsv", "a.sorted.tsv.zst"),
        ("b.tsv.zst", "b.sorted.tsv.zst"),
    ] {
        let dir = scratch();
        let input = dir.path().join(name);
        let bytes = if name.ends_with("zst") {
            zstd::encode_all(text.as_bytes(), 1).unwrap()
        } else {
            text.clone().into_bytes()
        };
        std::fs::write(&input, bytes).unwrap();
        assert!(replay(&input).contains("NOT sorted"), "{name}");
        let (code, stdout, stderr) = sort(&input);
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
        let out = replay(&dir.path().join(sorted));
        assert!(
            out.contains("is sorted") && out.contains("Total operations: 2"),
            "{out}"
        );
        // and in place, also a file that is not compressed
        let done = Command::cargo_bin("sai3-bench")
            .unwrap()
            .args(["sort", "--in-place", "--files"])
            .arg(&input)
            .output()
            .unwrap();
        assert!(done.status.success());
        let out = replay(&input);
        assert!(
            out.contains("is sorted") && out.contains("Total operations: 2"),
            "{name}: {out}"
        );
    }
}

#[test]
fn a_file_that_is_no_tsv_is_not_replaced_by_one() {
    let dir = scratch();
    let input = dir.path().join("in.jsonl");
    let text = "{\"op\":\"GET\",\"bytes\":1,\"endpoint\":\"file://\",\"file\":\"/x\",\"start\":\"2030-01-01T00:00:00Z\"}\n";
    std::fs::write(&input, text).unwrap();
    let out = Command::cargo_bin("sai3-bench")
        .unwrap()
        .args(["sort", "--in-place", "--files"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("without --in-place"));
    assert_eq!(std::fs::read_to_string(&input).unwrap(), text);
}
