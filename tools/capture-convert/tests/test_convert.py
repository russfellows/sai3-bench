# Copyright (c) 2026 Signal65 Inc.
# SPDX-License-Identifier: LicenseRef-Signal65-Source-Available-1.0
# See LICENSE in this directory. Not covered by the GPL of sai3-bench.
"""The converter on made-up captures. Expected values are worked out by hand from tests/made_up.py."""

import hashlib
import io
import json
from pathlib import Path

import pytest
import zstandard

import config as c
import convert
import verify
from capture import CaptureError, Operation, read_capture, read_client_rounds
from made_up import CHUNK, Files, Run, two_workers
from matching import match_requests


def rows(path: Path) -> list[list[str]]:
    """Header and rows of a compressed table."""
    return [line.split("\t") for line in zstandard.ZstdDecompressor().stream_reader(io.BytesIO(path.read_bytes())).read()
            .decode().splitlines()]


def converted(run: Run, tmp_path: Path) -> tuple[Files, Path]:
    """Writes and converts a made-up run."""
    files, out = run.write(tmp_path / "in"), tmp_path / "out"
    assert convert.main([*files.arguments(), "--out", str(out), "--name", "t"]) == 0
    return files, out


def requests(out: Path) -> list[list[str]]:
    """Header and rows of the requests file."""
    return [line.split("\t") for line in (out / "t.requests.tsv").read_text().splitlines()]


def failure(run: Run, tmp_path: Path, capsys) -> str:
    """The message of a conversion that must fail and write nothing."""
    out = tmp_path / "out"
    assert convert.main([*run.write(tmp_path / "in").arguments(), "--out", str(out), "--name", "t"]) == 1
    assert not out.exists()
    return capsys.readouterr().err


def test_every_column_of_the_whole_trace(tmp_path):
    _, out = converted(two_workers(), tmp_path)
    head, *body = rows(out / "t.tsv.zst")
    assert head == list(c.TRACE_COLUMNS)
    # load, kind, client, chunk, start in microseconds. The trace begins with the first write, 10 ms into the run.
    assert [(r[1], r[2], r[3], r[7], r[9][11:26]) for r in body] == [
        ("0", "PUT", "client-001", "chunk-0000001", "00:00:00.000000"),
        ("0", "PUT", "client-001", "chunk-0000002", "00:00:00.001000"),
        ("0", "PUT", "client-002", "chunk-0000003", "00:00:00.010000"),
        ("1", "GET", "client-002", "chunk-0000001", "00:00:02.000000"),
        ("1", "GET", "client-002", "chunk-0000003", "00:00:02.001000"),
        ("1", "PUT", "client-002", "chunk-0000004", "00:00:02.090000"),
        ("2", "GET", "client-001", "chunk-0000001", "00:00:03.000000"),
        ("2", "GET", "client-001", "chunk-0000002", "00:00:03.001000"),
        ("3", "GET", "client-001", "chunk-0000001", "00:00:03.500000"),
        ("3", "GET", "client-001", "chunk-0000002", "00:00:03.501000"),
        ("4", "GET", "client-001", "chunk-0000002", "00:00:03.520000"),
        ("3", "DELETE", "client-001", "chunk-0000003", "00:00:03.590000"),
        # The next write in time is that of the request before; this delete made room for the open request's write.
        ("4", "DELETE", "client-001", "chunk-0000004", "00:00:03.590200"),
        ("3", "PUT", "client-001", "chunk-0000005", "00:00:03.591000"),
        ("4", "PUT", "client-001", "chunk-0000006", "00:00:03.592000"),
    ]
    assert body[0] == ["0", "0", "PUT", "client-001", "1", str(CHUNK), "file://", "chunk-0000001", "", "2000-01-01T00:00:00.000000000Z",
                       "", "2000-01-01T00:00:00.004000000Z", "4000000"]
    assert body[11][5] == "0"
    assert [r[0] for r in body] == [str(i) for i in range(len(body))]


def test_the_summary(tmp_path):
    _, out = converted(two_workers(), tmp_path)
    s = json.loads((out / "t.summary.json").read_text())
    assert s["operations"] == {"GET": 7, "PUT": 6, "DELETE": 2}
    assert s["bytes"] == {"GET": 7 * CHUNK, "PUT": 6 * CHUNK}
    assert (s["loads"], s["clients"], s["chunks"], s["most_chunks_present"]) == (4, 2, 6, 4)
    assert (s["requests"], s["requests_open_at_the_end"], s["requests_undecided"], s["operations_without_client"]) == (5, 1, 0, 0)
    assert s["deletes_whose_write_is_not_the_next_write"] == 1


def test_chunks_present_at_each_minute(tmp_path):
    r = Run()
    r.workers = [[600]]
    r.request("req-1", 600, 0)
    r.op("write", "a", 0, 1, "req-1")
    r.op("write", "b", 59_999, 60_500, "req-1")
    r.op("write", "c", 60_000, 60_001, "req-1")  # exactly at minute 1: not before it
    r.op("delete", "a", 100_000, 100_001)
    r.op("write", "d", 180_000, 180_001, "req-1")
    _, out = converted(r, tmp_path)
    got: dict[str, list[str]] = {}
    for minute, chunk, size in rows(out / "t.present.tsv.zst")[1:]:
        assert size == str(CHUNK)
        got.setdefault(minute, []).append(chunk[-1])
    assert got == {"1": ["1", "2"], "2": ["2", "3"], "3": ["2", "3"]}


def test_nothing_private_in_any_output(tmp_path):
    _, out = converted(two_workers(), tmp_path)
    text = "".join("\n".join("\t".join(r) for r in rows(p)) for p in out.glob("*.zst")) + (out / "t.summary.json").read_text()
    for word in ("secret", "Secretmodel", "req-", "xx", "sys", "data", "models", "worker", "2031"):
        assert word not in text
    assert sorted(p.name for p in out.iterdir()) == ["t.present.tsv.zst", "t.requests.tsv", "t.summary.json", "t.tsv.zst"]


def test_the_private_words_come_from_every_private_input(tmp_path):
    files = two_workers().write(tmp_path)
    private = read_capture(files.oplog, files.server_log, files.client_rounds).private_words
    assert {"secrethost", "secretuser", "Secretmodel", "b1xx", "a2xx"} <= private
    assert not {"chunk", "client"} & private


GOOD_ROW = "0\t1\tGET\tclient-001\t1\t4096\tfile://\tchunk-0000001\t\t2000-01-01T00:00:00.000000000Z\t\t2000-01-01T00:00:00.000000001Z\t1"


@pytest.mark.parametrize("old, new", [("client-001", "client-001x"), ("chunk-0000001", "/data/x/chunk-0000001"), ("\t\t2000", "\tsome text\t2000"),
                                      ("file://", "file://host"), ("GET", "LIST"), ("2000-01-01T00", "2000-01-01 00"), ("\t1\t4096", "\t2\t4096")])
def test_the_scan_stops_any_other_form(old, new):
    convert.scan([GOOD_ROW], c.TRACE_ROW_FORM, set(), "trace")
    with pytest.raises(CaptureError, match="row 2 does not have the allowed form"):
        convert.scan([GOOD_ROW, GOOD_ROW.replace(old, new, 1)], c.TRACE_ROW_FORM, set(), "trace")


def test_the_scan_stops_a_private_word_in_the_allowed_form():
    with pytest.raises(CaptureError, match="1 private words"):
        convert.scan([GOOD_ROW], c.TRACE_ROW_FORM, {"01T00"}, "trace")


def test_a_private_trace_name_is_stopped(tmp_path, capsys):
    out = tmp_path / "out"
    assert convert.main([*two_workers().write(tmp_path / "in").arguments(), "--out", str(out), "--name", "on-secrethost"]) == 1
    assert "private words" in capsys.readouterr().err
    assert not out.exists()


def test_a_failed_operation_stops_the_conversion(tmp_path, capsys):
    r = two_workers()
    r.op("write", "z", 5000, 5001, "req-b3xx", n_failed="1")
    assert "a failed operation" in failure(r, tmp_path, capsys)


def test_an_operation_without_an_end_stops_the_conversion(tmp_path, capsys):
    r = two_workers()
    r.op("write", "z", 5000, 5001, "req-b3xx")
    del r.rows[-1]
    assert "1 operations have no end" in failure(r, tmp_path, capsys)


def test_a_short_transfer_stops_the_conversion(tmp_path, capsys):
    r = two_workers()
    r.op("write", "z", 5000, 5001, "req-b3xx", transferred_bytes="7")
    assert "7 of 4096 bytes" in failure(r, tmp_path, capsys)


def test_a_load_missing_from_the_server_log_stops_the_conversion(tmp_path, capsys):
    r = two_workers()
    r.log = [x for x in r.log if not (3510 < x[0] < 3520 and "Retrieved" in x[1])]
    assert "differs from the server log for 1 requests" in failure(r, tmp_path, capsys)


def test_a_request_missing_from_the_server_log_stops_the_conversion(tmp_path, capsys):
    r = two_workers()
    r.op("write", "z", 5000, 5001, "req-unknown")
    assert "1 requests of the operation log are not in the server log" in failure(r, tmp_path, capsys)


def test_a_read_of_an_absent_chunk_stops_the_conversion(tmp_path, capsys):
    r = two_workers()
    r.op("read", "a-1", 5000, 5001, "req-b3xx")
    assert "a read that does not fit the chunks present" in failure(r, tmp_path, capsys)


def test_client_rounds_that_do_not_fit_stop_the_conversion(tmp_path, capsys):
    r = two_workers()
    r.workers = [[600, 901], [600, 1200]]
    assert "no assignment of the requests fits" in failure(r, tmp_path, capsys)


def test_the_delete_rule_needs_a_write_after_each_delete():
    a = [Operation("write", "k", "r", 1, 0, 1), Operation("delete", "k", "", 1, 2, 3)]
    with pytest.raises(CaptureError, match="no write that follows"):
        convert.place_writes_and_deletes(a)


# --- matching --------------------------------------------------------------------------------------------------------

def test_a_wrong_first_choice_is_taken_back():
    # Both workers start with 10 tokens and no chunk tells them apart at first; y's second round (30) must be worker 1's.
    m = match_requests({"x": 10, "y": 10, "x2": 20, "y2": 30}, [[10, 30], [10, 20]],
                       {"x": {"p"}, "y": {"q"}, "x2": {"p"}, "y2": {"q"}})
    assert m.worker == {"x": 1, "y": 0, "x2": 1, "y2": 0}
    assert not m.undecided and not m.unfinished


def test_requests_that_nothing_tells_apart_are_reported():
    # Either could be worker 0's.
    m = match_requests({"x": 10, "y": 10}, [[10], [10]], {"x": {"p"}, "y": {"q"}})
    assert m.undecided == {"x", "y"}


def test_an_open_request_goes_to_the_worker_whose_chunks_it_uses():
    m = match_requests({"x": 10, "y": 20, "z": 99}, [[10], [20]], {"x": {"p"}, "y": {"q"}, "z": {"q", "s"}})
    assert m.worker["z"] == 1
    assert m.unfinished == {"z"}


def test_the_solution_that_shares_fewer_chunks_wins():
    # Both workers send 10, then 20 and 30 in a different order, so no length names a worker. By number, "x" goes to worker 0
    # first, and that fits every log, but then both chunks are used by both workers.
    m = match_requests({"x": 10, "y": 10, "x2": 20, "y2": 30, "x3": 30, "y3": 20}, [[10, 30, 20], [10, 20, 30]],
                       {"x": {"p"}, "y": {"q"}, "x2": {"p"}, "y2": {"q"}, "x3": {"p"}, "y3": {"q"}})
    assert m.worker == {"x": 1, "y": 0, "x2": 1, "y2": 0, "x3": 1, "y3": 0}
    assert not m.undecided


def test_chunks_used_later_avoid_wrong_first_choices(monkeypatch):
    # 30 is in worker 0's log only, so chunk q points to worker 0. Without that hint "x" goes there first and is taken back.
    monkeypatch.setattr(c, "MAX_BACKTRACKS", 0)
    m = match_requests({"x": 10, "y": 10, "y2": 30, "x2": 20}, [[10, 30], [10, 20]],
                       {"x": {"p"}, "y": {"q"}, "y2": {"q"}, "x2": {"p"}})
    assert m.worker == {"x": 1, "y": 0, "y2": 0, "x2": 1}


def test_the_order_of_the_capture_file_does_not_matter(tmp_path):
    (tmp_path / "1").mkdir()
    (tmp_path / "2").mkdir()
    _, out = converted(two_workers(), tmp_path / "1")
    r = two_workers()
    pairs = [r.rows[i:i + 2] for i in range(0, len(r.rows), 2)]
    r.rows = [row for pair in reversed(pairs) for row in pair]
    _, other = converted(r, tmp_path / "2")
    assert (out / "t.tsv.zst").read_bytes() == (other / "t.tsv.zst").read_bytes()


# --- the second check ------------------------------------------------------------------------------------------------

def check(files: Files, out: Path) -> int:
    """The exit status of the second check."""
    return verify.main([*files.arguments(), "--converted", str(out), "--name", "t"])


def test_the_second_check_agrees(tmp_path, capsys):
    run, out = converted(two_workers(), tmp_path)
    assert check(run, out) == 0
    text = capsys.readouterr().out
    assert "3 of 3 passes with times (4 rounds)" in text and "WRONG" not in text


@pytest.mark.parametrize("change, finds", [
    (lambda b: b[5].__setitem__(1, "2"), "equal the recorded operations"),
    (lambda b: b[4].__setitem__(5, "4095"), "counts and bytes"),
    (lambda b: b[3].__setitem__(9, b[3][9].replace(".000000000Z", ".000000001Z")), "equal the recorded operations"),
    (lambda b: b[3].__setitem__(7, "chunk-0000002"), "map one to one"),
    (lambda b: b[4].__setitem__(1, "2"), "same numbers of chunks"),
    (lambda b: b[4].__setitem__(3, "client-001"), "every request has one client"),
    (lambda b: b.pop(), "counts and bytes"),
])
def test_the_second_check_finds_each_kind_of_mistake(tmp_path, capsys, change, finds):
    run, out = converted(two_workers(), tmp_path)
    head, *body = rows(out / "t.tsv.zst")
    change(body)
    (out / "t.tsv.zst").write_bytes(convert.compressed(tuple(head), ["\t".join(r) for r in body]))
    assert check(run, out) == 1
    assert any(line.startswith("WRONG") and finds in line for line in capsys.readouterr().out.splitlines())


def test_the_second_check_finds_two_swapped_requests(tmp_path, capsys):
    # Two workers send the same prompt lengths, 20 s apart. With the second requests swapped, everything else still agrees.
    r = Run()
    r.workers = [[600, 900], [600, 900]]
    for name, at in (("a", 0), ("b", 20_000)):
        r.request(f"req-{name}1", 600, at)
        r.op("write", f"{name}-1", at + 10, at + 11, f"req-{name}1")
        r.request(f"req-{name}2", 900, at + 5000)
        r.load(f"req-{name}2", [f"{name}-1"], at + 5010)
        r.passes[0 if name == "a" else 1] = [[(0.5, 5.0, 0.25), (0.5, 1.0, 0.25)]]
    run, out = converted(r, tmp_path)
    assert check(run, out) == 0
    capsys.readouterr()
    head, *body = rows(out / "t.tsv.zst")
    for row in body:
        if row[2] == "GET":
            row[3] = {"client-001": "client-002", "client-002": "client-001"}[row[3]]
    (out / "t.tsv.zst").write_bytes(convert.compressed(tuple(head), ["\t".join(r) for r in body]))
    assert check(run, out) == 1
    assert [x for x in capsys.readouterr().out.splitlines() if x.startswith("WRONG")] == [
        "WRONG 0 of 2 passes with times (0 rounds) fit the client's own times"]


def test_the_second_check_finds_a_wrong_list_of_chunks(tmp_path, capsys):
    run, out = converted(two_workers(), tmp_path)
    (out / "t.present.tsv.zst").write_bytes(convert.compressed(c.PRESENT_COLUMNS, ["0\tchunk-0000001\t4096"]))
    assert check(run, out) == 1
    assert "WRONG chunks present" in capsys.readouterr().out


def test_every_request_with_its_tokens_times_and_sources(tmp_path):
    files, out = converted(two_workers(), tmp_path)
    head, *body = requests(out)
    log = hashlib.sha256(files.oplog.read_bytes()).hexdigest()
    cap = "oplog-sha256:" + log[:16]
    assert head == list(c.REQUEST_COLUMNS)
    # In order of the first operation: b1, a1, a2, b2, b3. Client 1 is client-001 (the first operation is b1's write).
    assert body == [
        ["1", "client-001", "0", "-", "600", "0", "0", "7", "250000000", "500000000", "1.1", cap, "server.log:1",
         "record-1-1.json:1"],
        ["2", "client-002", "2", "-", "600", "0", "0", "9", "500000000", "250000000", "0.1", cap, "server.log:2",
         "record-0-1.json:1"],
        ["3", "client-002", "3", "1", "900", "0", "512", "9", "500000000", "250000000", "0.2", cap, "server.log:3",
         "record-0-1.json:2"],
        # Its first line counts; the server reports it again when it resumes.
        ["4", "client-001", "6", "2,3", "1200", "0", "512", "11", "125000000", "750000000", "1.2", cap,
         "server.log:5", "record-1-2.json:1"],
        # Open at the end: no finished round, so nothing the client measured. `round` is client and round number: the same
        # round in another run of the same sessions.
        ["5", "client-001", "10", "4", "1500", "0", "256", "-", "-", "-", "-", cap, "server.log:9", "-"],
    ]
    s = json.loads((out / "t.summary.json").read_text())
    assert (s["capture_sha256"], s["requests_without_round"]) == (log, 1)
    assert "t.requests.tsv" in s["sha256"]


def test_a_round_without_times_has_its_output_tokens_and_source(tmp_path):
    run = two_workers()
    # The client recorded no times for client 1's second round (its pass was under way when the run was stopped).
    run.passes[1] = run.passes[1][:1]
    _, out = converted(run, tmp_path)
    _, *body = requests(out)
    assert body[3][7:11] == ["11", "-", "-", "1.2"] and body[3][13] == "client-1.log:2"
    s = json.loads((out / "t.summary.json").read_text())
    assert (s["requests_without_round"], s["requests_without_client_times"]) == (1, 1)


def test_a_client_without_rounds_counts(tmp_path):
    r = Run()
    r.workers = [[600], []]
    r.request("req-a1xx", 600, 0)
    r.op("write", "a-1", 10, 11, "req-a1xx")
    r.request("req-b1xx", 700, 20)
    r.op("write", "b-1", 30, 31, "req-b1xx")
    _, out = converted(r, tmp_path)
    s = json.loads((out / "t.summary.json").read_text())
    # A client without a finished round is a client of the trace all the same.
    assert (s["clients"], s["requests"], s["requests_open_at_the_end"]) == (2, 2, 1)


# --- the client rounds file, checked strictly ------------------------------------------------------------------------

GOOD = "0\t1\t1\t0\t9\t600\t9\t5\t3\tx.json:1"


@pytest.mark.parametrize("text, says", [
    ("client\tround\n0\t1\n", "the header must be"),
    ("HEAD\n0\t1\t1\t0\t9\t600\t9\t5\t3\n", "9 columns"),
    ("HEAD\n1\t1\t1\t0\t9\t600\t9\t5\t3\tx.json:1\n", "numbered from 0 without a gap"),
    ("HEAD\n0\t2\t1\t0\t9\t600\t9\t5\t3\tx.json:1\n", "is not its round 1"),
    ("HEAD\n0\t1\t1\t0\t-\t600\t9\t5\t3\tx.json:1\n", "all known, or all -"),
    ("HEAD\n0\t1\t1\t9\t0\t600\t9\t5\t3\tx.json:1\n", "end_ns is before start_ns"),
    ("HEAD\n0\t1\t0\t0\t9\t600\t9\t5\t3\tx.json:1\n", "pass must be a whole number of at least 1"),
    ("HEAD\n0\t1\t1\t0\t9\t06\t9\t5\t3\tx.json:1\n", "prompt_tokens must be a whole number"),
    ("HEAD\n0\t1\t1\t0\t9\t600\t9\t5\t3\t/data/x.json:1\n", "the source must be NAME:NUMBER"),
    ("HEAD\n0\t1\t1\t0\t9\t600\t9\t5\t3\tx.json\n", "the source must be NAME:NUMBER"),
    ("HEAD\n0\t-\t-\t-\t-\t-\t-\t-\t-\tx.json:1\n", "a client without rounds has no values"),
    ("HEAD\n" + GOOD + "\n0\t-\t-\t-\t-\t-\t-\t-\t-\t-\n", "a client without rounds has no values and no other row"),
    ("HEAD\n0\t-\t-\t-\t-\t-\t-\t-\t-\t-\n" + GOOD + "\n", "has a row without rounds already"),
    # A row with too many columns, a negative time, the same round twice, a blank line
    ("HEAD\n" + GOOD + "\tmore\n", "11 columns, not 10"),
    ("HEAD\n0\t1\t1\t-5\t9\t600\t9\t5\t3\tx.json:1\n", "start_ns must be a whole number"),
    ("HEAD\n0\t1\t1\t0\t9\t600\t9\t-1\t3\tx.json:1\n", "ttft_ns must be a whole number"),
    ("HEAD\n" + GOOD + "\n" + GOOD + "\n", "client 0's round 1 is not its round 2"),
    ("HEAD\n" + GOOD + "\n\n0\t2\t-\t-\t-\t700\t8\t-\t-\tc.log:4\n", "line 3: 1 columns, not 10"),
])
def test_a_client_rounds_file_out_of_form_stops_the_conversion(tmp_path, text, says):
    path = tmp_path / "rounds.tsv"
    path.write_text(text.replace("HEAD", "\t".join(c.CLIENT_ROUNDS_COLUMNS)))
    with pytest.raises(CaptureError, match=says):
        read_client_rounds(path)


def test_a_client_rounds_file_that_is_not_ascii_stops_the_conversion(tmp_path):
    path = tmp_path / "rounds.tsv"
    path.write_text("\t".join(c.CLIENT_ROUNDS_COLUMNS) + "\n" + GOOD.replace("x.json", "x\u00e9.json") + "\n",
                    encoding="utf-8")
    with pytest.raises(CaptureError, match="client rounds: cannot read rounds.tsv"):
        read_client_rounds(path)


def test_a_good_client_rounds_file(tmp_path):
    path = tmp_path / "rounds.tsv"
    path.write_text("\t".join(c.CLIENT_ROUNDS_COLUMNS) + "\n" + GOOD + "\n1\t-\t-\t-\t-\t-\t-\t-\t-\t-\n"
                    + "0\t2\t-\t-\t-\t700\t8\t-\t-\tc.log:4\n")
    rounds = read_client_rounds(path)
    assert [[(x.number, x.prompt_tokens, x.ttft_ns, x.source) for x in own] for own in rounds] == [
        [(1, 600, 5, "x.json:1"), (2, 700, None, "c.log:4")], []]


def test_missing_inputs_are_named(tmp_path, capsys):
    files = two_workers().write(tmp_path / "in")
    (files.oplog.parent / (files.oplog.name + ".summary.json")).unlink()
    assert convert.main([*files.arguments(), "--out", str(tmp_path / "out"), "--name", "t"]) == 1
    assert "the summary of the operation log" in capsys.readouterr().err


def test_the_requests_file_holds_nothing_private(tmp_path):
    _, out = converted(two_workers(), tmp_path)
    text = (out / "t.requests.tsv").read_text()
    for word in ("req-", "Secretmodel", "secrethost", "secretuser"):
        assert word not in text
