# Copyright (c) 2026 Signal65 Inc.
# SPDX-License-Identifier: LicenseRef-Signal65-Source-Available-1.0
# See LICENSE in this directory. Not covered by the GPL of sai3-bench.
"""Converts one recorded run into a 13-column operation trace, a list of the chunks present at each minute, a list of the
requests and a summary.

    uv run --project tools/capture-convert python tools/capture-convert/convert.py --oplog <operation log> \
        --server-log <server log> --client-rounds <client rounds file> --out <directory> --name <trace name>

The output holds no prompt text, path, host, user, model or request id (README.md, "What the output holds").
"""

import argparse
import hashlib
import io
import json
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass
from pathlib import Path

import zstandard

import config as c
from capture import Capture, CaptureError, ClientRound, Operation, read_capture
from matching import Match, match_requests


@dataclass(slots=True)
class Converted:
    """A converted run, before it is written."""

    trace_rows: list[str]
    present_rows: list[str]
    request_rows: list[list[str]]
    summary: dict


def number_loads(operations: list[Operation], logged: dict[str, int]) -> int:
    """Gives every read its load number, counted from 1 in order of the first read. Returns the number of loads.

    A request reads each chunk once for each load, so a chunk that it reads again begins its next load. The server
    log's number of loads must agree for every request.
    """
    current: dict[str, tuple[int, set[str]]] = {}
    count = 0
    per_request: Counter[str] = Counter()
    for o in operations:
        if o.op != c.OP_READ:
            continue
        if not o.request:
            raise CaptureError("a read without a request")
        load = current.get(o.request)
        if load is None or o.key in load[1]:
            count += 1
            per_request[o.request] += 1
            load = current[o.request] = (count, set())
        load[1].add(o.key)
        o.load = load[0]
    if wrong := [r for r in per_request.keys() | logged.keys() if per_request[r] != logged.get(r, 0)]:
        raise CaptureError(f"the number of loads differs from the server log for {len(wrong)} requests")
    return count


def place_writes_and_deletes(operations: list[Operation]) -> int:
    """Gives writes the latest load of their request, and each delete the load and request of the write it made room for.

    The cache deletes one chunk for each chunk it accepts once it is full, and hands the accepted chunks to its writers in
    the same order. So delete number i belongs to write number i + n, where n is the number of writes before the cache was
    full. Returns the number of deletes whose write is not simply the next write in time.
    """
    latest: dict[str, int] = {}
    writes: list[Operation] = []
    deletes: list[Operation] = []
    for o in operations:
        if o.op == c.OP_READ:
            latest[o.request] = o.load
        elif o.op == c.OP_WRITE:
            if not o.request:
                raise CaptureError("a write without a request")
            o.load = latest.get(o.request, c.NO_LOAD)
            writes.append(o)
        else:
            deletes.append(o)
    first = len(writes) - len(deletes)
    if first < 0:
        raise CaptureError("more deletes than writes")
    other = 0
    following = 0
    for i, delete in enumerate(deletes):
        write = writes[first + i]
        if write.start_ns < delete.start_ns:
            raise CaptureError(f"delete {i + 1} has no write that follows it")
        while writes[following].start_ns < delete.start_ns:
            following += 1
        other += writes[following].request != write.request
        delete.request, delete.load = write.request, write.load
    return other


def check_order(operations: list[Operation]) -> int:
    """Checks that every read and delete finds its chunk and no write repeats one. Returns the largest number present."""
    present: set[str] = set()
    most = 0
    for o in operations:
        if (o.key in present) == (o.op == c.OP_WRITE):
            raise CaptureError(f"a {o.op} that does not fit the chunks present")
        if o.op == c.OP_WRITE:
            present.add(o.key)
            most = max(most, len(present))
        elif o.op == c.OP_DELETE:
            present.discard(o.key)
    return most


def request_rows(capture: Capture, match: Match, operations: list[Operation], client: dict) -> tuple[list[list[str]], dict]:
    """One row for each request (REQUEST_COLUMNS), in order of its first operation, then the requests without any in the
    server's order. Returns the rows and the counts of requests without a finished round and without the client's times.

    The requests of a client, in the server's order, are its rounds in the client rounds file; a request after its last
    round was open when the run was stopped.
    """
    first: dict[str, int] = {}
    loads: dict[str, set[int]] = defaultdict(set)
    for i, o in enumerate(operations):
        first.setdefault(o.request, i)
        if o.op == c.OP_READ:
            loads[o.request].add(o.load)
    rounds: dict[str, ClientRound] = {}
    seen: Counter[int] = Counter()
    for request in capture.prompts:
        w = match.worker[request]
        k = seen[w]
        seen[w] += 1
        if k < len(capture.client_rounds[w]):
            rounds[request] = capture.client_rounds[w][k]
    order = sorted(capture.prompts, key=lambda r: (r not in first, first.get(r, 0)))
    rows = []
    source = c.CAPTURE_PREFIX + capture.log_sha256[:c.CAPTURE_DIGITS]
    known = c.NOT_KNOWN

    def value(v: int | None) -> str:
        return known if v is None else str(v)

    for number, request in enumerate(order, start=1):
        line, engine, hits = capture.request_lines[request]
        w = match.worker[request]
        r = rounds.get(request)
        rows.append([
            str(number), client[w], str(first[request]) if request in first else known,
            ",".join(map(str, sorted(loads[request]))) or known, str(capture.prompts[request]), str(engine), str(hits),
            str(r.output_tokens) if r else known, value(r.ttft_ns if r else None), value(r.generation_ns if r else None),
            f"{w}.{r.number}" if r else known, source, f"server.log:{line}", r.source if r else known])
    return rows, {"requests_without_round": len(order) - len(rounds),
                  "requests_without_client_times": sum(r.ttft_ns is None for r in rounds.values())}


def made_up_time(offset_ns: int) -> str:
    """The made-up time `offset_ns` after the start of the trace. Traces are shorter than a day."""
    seconds, ns = divmod(offset_ns, c.NS_PER_SECOND)
    day = 24 * 60 * 60
    if not 0 <= seconds < day:
        raise CaptureError("the trace is a day or longer")
    date = c.MADE_UP_START.split("T", maxsplit=1)[0]
    return f"{date}T{seconds // 3600:02d}:{seconds % 3600 // 60:02d}:{seconds % 60:02d}.{ns:09d}Z"


def in_order_of_appearance(values: list, form: str) -> dict:
    """A meaningless name for each value, numbered from 1 in order of first appearance."""
    return {v: form.format(i) for i, v in enumerate(dict.fromkeys(values), start=1)}


def present_by_minute(operations: list[Operation], chunk: dict[str, str]) -> list[str]:
    """The chunks present at the start of each minute: all operations that began before it are applied, in order."""
    rows = []
    present: dict[str, int] = {}
    begin = operations[0].start_ns
    minute = 0
    for o in operations:
        while o.start_ns - begin >= minute * c.NS_PER_MINUTE:
            rows += [f"{minute}\t{chunk[k]}\t{size}" for k, size in sorted(present.items(), key=lambda x: chunk[x[0]])]
            minute += 1
        if o.op == c.OP_WRITE:
            present[o.key] = o.bytes
        elif o.op == c.OP_DELETE:
            del present[o.key]
    return rows


def convert(capture: Capture) -> Converted:
    """Converts a capture. Any operation that cannot be placed stops the conversion with the reason."""
    operations = capture.operations
    if not operations:
        raise CaptureError("the capture has no storage operation")
    loads = number_loads(operations, capture.logged_loads)
    other_next = place_writes_and_deletes(operations)
    most_present = check_order(operations)
    chunks: dict[str, set[str]] = defaultdict(set)
    for o in operations:
        if o.op != c.OP_DELETE:
            chunks[o.request].add(o.key)
    if unknown := chunks.keys() - capture.prompts.keys():
        raise CaptureError(f"{len(unknown)} requests of the operation log are not in the server log")
    match = match_requests(capture.prompts, capture.rounds, chunks)
    for o in operations:
        o.worker = match.worker[o.request]

    client = in_order_of_appearance([o.worker for o in operations], c.CLIENT_NAME)
    chunk = in_order_of_appearance([o.key for o in operations], c.CHUNK_NAME)
    begin = operations[0].start_ns
    rows = []
    for i, o in enumerate(operations):
        size = c.DELETE_BYTES if o.op == c.OP_DELETE else o.bytes
        rows.append("\t".join((str(i), str(o.load), c.OP_NAMES[o.op], client[o.worker], str(c.OBJECTS_PER_OPERATION), str(size),
                               c.ENDPOINT, chunk[o.key], "", made_up_time(o.start_ns - begin), "",
                               made_up_time(o.end_ns - begin), str(o.end_ns - o.start_ns))))
    present = present_by_minute(operations, chunk)
    for w in range(len(capture.rounds)):
        client.setdefault(w, c.CLIENT_NAME.format(len(client) + 1))
    requests, counts = request_rows(capture, match, operations, client)
    summary = summarize(operations, match, loads, other_next, most_present, len(client), len(chunk))
    summary["requests_without_operations"] = len(capture.prompts.keys() - {o.request for o in operations})
    summary |= counts
    summary["capture_sha256"] = capture.log_sha256
    return Converted(rows, present, requests, summary)


def summarize(operations: list[Operation], match: Match, loads: int, other_next: int, most_present: int, clients: int,
              chunks: int) -> dict:
    """Counts of a conversion, and how the requests were placed. It holds numbers only."""
    with_operations = {o.request for o in operations}
    undecided = match.undecided & with_operations
    return {
        "operations": {name: sum(o.op == op for o in operations) for op, name in c.OP_NAMES.items()},
        "bytes": {name: sum(o.bytes for o in operations if o.op == op) for op, name in c.OP_NAMES.items()
                  if op != c.OP_DELETE},
        "span_ns": max(o.end_ns for o in operations) - operations[0].start_ns,
        "loads": loads,
        "clients": clients,
        "chunks": chunks,
        "most_chunks_present": most_present,
        "requests": len(match.worker),
        "requests_with_operations": len(with_operations),
        "requests_open_at_the_end": len(match.unfinished),
        "requests_placed_by": dict(sorted(Counter(match.how.values()).items())),
        "requests_undecided": len(undecided),
        "operations_undecided": sum(o.request in undecided for o in operations),
        "operations_without_client": sum(o.worker is None for o in operations),
        "operations_without_load": {name: sum(o.op == op and o.load == c.NO_LOAD for o in operations)
                                    for op, name in c.OP_NAMES.items()},
        "deletes_whose_write_is_not_the_next_write": other_next,
    }


def scan(rows: list[str], form, private: set[str], what: str) -> None:
    """Stops if a row has anything but the allowed form, or a word of the private inputs."""
    for number, row in enumerate(rows, start=1):
        if not form.fullmatch(row):
            raise CaptureError(f"{what} row {number} does not have the allowed form")
        if found := private.intersection(c.WORD.findall(row)):
            raise CaptureError(f"{what} row {number} holds {len(found)} private words")


def compressed(columns: tuple[str, ...], rows: list[str]) -> bytes:
    """Header and rows, compressed."""
    out = io.StringIO()
    out.write("\t".join(columns) + "\n")
    for row in rows:
        out.write(row + "\n")
    return zstandard.ZstdCompressor(level=c.ZSTD_LEVEL).compress(out.getvalue().encode("ascii"))


def write_outputs(result: Converted, private: set[str], out: Path, name: str) -> dict:
    """Scans the result for private content and writes the four files. Nothing is written if the scan fails."""
    scan(result.trace_rows, c.TRACE_ROW_FORM, private, "trace")
    scan(result.present_rows, c.PRESENT_ROW_FORM, private, "presence")
    scan(["\t".join(r) for r in result.request_rows], c.REQUEST_ROW_FORM, private, "request")
    files = {name + c.TRACE_SUFFIX: compressed(c.TRACE_COLUMNS, result.trace_rows),
             name + c.PRESENT_SUFFIX: compressed(c.PRESENT_COLUMNS, result.present_rows),
             name + c.REQUESTS_SUFFIX: "".join("\t".join(r) + "\n" for r in [list(c.REQUEST_COLUMNS), *result.request_rows])
             .encode("ascii")}
    summary = {"name": name, **result.summary,
               "sha256": {f: hashlib.sha256(b).hexdigest() for f, b in files.items()}}
    text = json.dumps(summary, indent=2) + "\n"
    if found := private.intersection(c.WORD.findall(text)):
        raise CaptureError(f"the summary holds {len(found)} private words")
    files[name + c.REPORT_SUFFIX] = text.encode("ascii")
    out.mkdir(parents=True, exist_ok=True)
    for file, data in files.items():
        (out / file).write_bytes(data)
    return summary


def main(arguments: list[str] | None = None) -> int:
    """The command line."""
    parser = argparse.ArgumentParser(description="Converts one recorded run into an operation trace without private content.")
    parser.add_argument("--oplog", type=Path, required=True,
                        help="the operation log (LMCache's intent trace, .tsv.zst), with its .summary.json next to it")
    parser.add_argument("--server-log", type=Path, required=True, help="the server log, with LMCache's lines")
    parser.add_argument("--client-rounds", type=Path, required=True, help="the client rounds file (README.md)")
    parser.add_argument("--out", type=Path, required=True, help="the directory for the converted files")
    parser.add_argument("--name", required=True, help="the name of the trace, used in the file names")
    a = parser.parse_args(arguments)
    try:
        capture = read_capture(a.oplog, a.server_log, a.client_rounds)
        summary = write_outputs(convert(capture), capture.private_words, a.out, a.name)
    except CaptureError as e:
        print(f"convert: {e}", file=sys.stderr)
        return 1
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
