# Copyright (c) 2026 Signal65 Inc.
# SPDX-License-Identifier: LicenseRef-Signal65-Source-Available-1.0
# See LICENSE in this directory. Not covered by the GPL of sai3-bench.
"""A second, independent check of a converted trace against its capture. It imports nothing from the converter.

    uv run --project tools/capture-convert python tools/capture-convert/verify.py --oplog <operation log> \
        --server-log <server log> --client-rounds <client rounds file> --converted <directory> --name <trace name>

1. Operations and bytes, counted by `zstd` and `awk` in both files.
2. Every row: kind, start, duration and bytes equal those of the recorded operation, and chunk names map one to one to keys.
3. Loads: the server log says how many tokens each load fetched. In order of time, they equal the reads of each load.
4. Clients: the client timed its own rounds (the client rounds file). Every pass with times must fit the times at which the
   server handled the requests that the conversion gave to that client.
5. The chunks listed for each minute, computed a second way.

Exit status 0: everything agrees. The output names no private content.
"""

import argparse
import calendar
import io
import re
import subprocess
import sys
import time
from collections import Counter, defaultdict
from pathlib import Path

import zstandard

MOVES = {"read": "GET", "write": "PUT", "delete": "DELETE"}
TOKENS_PER_CHUNK = 256
NS = 1_000_000_000
MINUTE_NS = 60 * NS
# Server log times are in whole milliseconds and the client's clock includes its own work between two rounds.
EARLY_S = 1.0
LATE_S = 2.0

AWK_RAW = r"""BEGIN{FS="\t"} NR==1{for(i=1;i<=NF;i++)c[$i]=i;next}
$c["hook"]!~/lru_touch/&&$c["event"]=="intent"{n[$c["operation"]]++;b[$c["operation"]]+=$c["bytes_requested"]}
END{for(o in n)printf "%s %d %.0f\n",o,n[o],o=="delete"?0:b[o]}"""
AWK_NEW = r"""BEGIN{FS="\t"} NR==1{next}{n[$3]++;b[$3]+=$6} END{for(o in n)printf "%s %d %.0f\n",o,n[o],b[o]}"""


def count(path: Path, program: str) -> dict[str, tuple[int, int]]:
    """Operations and bytes by kind, counted by awk."""
    cat = subprocess.Popen(["zstd", "-dc", str(path)], stdout=subprocess.PIPE)
    out = subprocess.run(["awk", program], stdin=cat.stdout, capture_output=True, text=True, check=True).stdout
    if cat.wait() != 0:
        raise SystemExit("zstd failed")
    return {MOVES.get(k, k): (int(n), int(b)) for k, n, b in (line.split() for line in out.splitlines())}


def table(path: Path) -> list[dict[str, str]]:
    """The rows of a compressed table."""
    with path.open("rb") as f:
        lines = io.TextIOWrapper(zstandard.ZstdDecompressor().stream_reader(f), encoding="utf-8")
        head = next(lines).rstrip("\n").split("\t")
        return [dict(zip(head, line.rstrip("\n").split("\t"), strict=True)) for line in lines if "lru_touch" not in line]


def ns_of(stamp: str) -> int:
    """Nanoseconds of an output time."""
    whole, fraction = stamp.removesuffix("Z").split(".")
    return calendar.timegm(time.strptime(whole, "%Y-%m-%dT%H:%M:%S")) * NS + int(fraction)


class Checks:
    """Prints each check and remembers failures."""

    failed = 0

    def check(self, ok: bool, text: str) -> None:
        """Prints one result."""
        print(("ok    " if ok else "WRONG ") + text)
        self.failed += not ok


def timed_passes(path: Path) -> list[list[tuple[int, float, float]]]:
    """The rounds of each pass with times in the client rounds file: prompt tokens, and the earliest and latest second (from
    the start of the pass) at which the server can have seen the request: its start, and its start plus its time to the
    first token."""
    lines = path.read_text(encoding="ascii").splitlines()
    head = lines[0].split("\t")
    passes: dict[tuple[str, str], list[tuple[int, float, float]]] = defaultdict(list)
    for line in lines[1:]:
        row = dict(zip(head, line.split("\t"), strict=True))
        if row["pass"] == "-":
            continue
        start = int(row["start_ns"]) / NS
        passes[(row["client"], row["pass"])].append((int(row["prompt_tokens"]), start, start + int(row["ttft_ns"]) / NS))
    return list(passes.values())


def sessions_fit(rounds_file: Path, times: dict[str, list[tuple[float, int]]], idle: list[tuple[float, int]]) -> tuple[int, int, int]:
    """Passes with times, those that fit the requests of one client, and rounds checked.

    `idle` holds the requests without any storage operation. The trace has no client for them, so each is tried with every one."""
    total = fit = rounds = 0
    for detail in timed_passes(rounds_file):
        total += 1
        prompts = [p for p, _, _ in detail]
        earliest = [e for _, e, _ in detail]
        latest = [l for _, _, l in detail]
        good = False
        for own in times.values():
            seen = sorted(own + [x for x in idle if x[1] in prompts])
            lengths = [p for _, p in seen]
            for i in range(len(seen) - len(prompts) + 1):
                if lengths[i:i + len(prompts)] != prompts:
                    continue
                at = [t for t, _ in seen[i:i + len(prompts)]]
                # The session may begin at any time a for which every request was handled within [a+earliest, a+latest].
                low = max(t - b for t, b in zip(at, latest)) - LATE_S
                high = min(t - a for t, a in zip(at, earliest)) + EARLY_S
                good |= low <= high
        fit += good
        rounds += len(prompts) if good else 0
    return total, fit, rounds


def main(arguments: list[str] | None = None) -> int:
    """Runs all checks."""
    parser = argparse.ArgumentParser(description="Checks a converted trace against its capture, independently.")
    parser.add_argument("--oplog", type=Path, required=True)
    parser.add_argument("--server-log", type=Path, required=True)
    parser.add_argument("--client-rounds", type=Path, required=True)
    parser.add_argument("--converted", type=Path, required=True)
    parser.add_argument("--name", required=True)
    a = parser.parse_args(arguments)
    c = Checks()
    raw_path = a.oplog
    new_path = a.converted / f"{a.name}.tsv.zst"

    old_count, new_count = count(raw_path, AWK_RAW), count(new_path, AWK_NEW)
    c.check(old_count == new_count, f"counts and bytes {new_count}")

    began, recorded = {}, []
    for r in table(raw_path):
        if r["event"] == "intent":
            began[r["op_id"]] = r
        else:
            b = began.pop(r["op_id"])
            recorded.append((int(b["mono_ns"]), int(r["mono_ns"]), b["operation"], b["key"], b["request_id"],
                             int(b["bytes_requested"])))
    recorded.sort()
    new = table(new_path)
    zero_old, zero_new = recorded[0][0], ns_of(new[0]["start"])
    different = len(recorded) != len(new)
    pairs = set()
    client_of: dict[str, set[str]] = defaultdict(set)
    reads: Counter[int] = Counter()
    load_of: dict[str, list[int]] = defaultdict(list)
    for i, (o, n) in enumerate(zip(recorded, new)):
        size = 0 if o[2] == "delete" else o[5]
        start = ns_of(n["start"]) - zero_new
        different |= (int(n["idx"]), n["op"], start, ns_of(n["end"]) - zero_new, int(n["duration_ns"]), int(n["bytes"])) != (
            i, MOVES[o[2]], o[0] - zero_old, o[1] - zero_old, o[1] - o[0], size)
        pairs.add((o[3], n["file"]))
        load = int(n["thread"])
        if o[4]:
            client_of[o[4]].add(n["client_id"])
            if o[2] == "read":
                reads[load] += 1
                if load not in load_of[o[4]]:
                    load_of[o[4]].append(load)
            else:
                different |= load != (load_of[o[4]][-1] if load_of[o[4]] else 0)
    c.check(not different, f"all {len(new)} rows equal the recorded operations in kind, start, end and bytes")
    c.check(len(pairs) == len({k for k, _ in pairs}) == len({f for _, f in pairs}), f"{len(pairs)} chunks map one to one")
    c.check(all(len(v) == 1 for v in client_of.values()), "every request has one client")

    log_path = a.server_log
    log = re.sub(r"\x1b\[[0-9;]*m", "", log_path.read_text(encoding="utf-8", errors="replace"))
    fetched = [int(n) / TOKENS_PER_CHUNK for n in re.findall(r"\] Retrieved (\d+) out of \d+ required tokens", log)]
    c.check(fetched == [reads[i] for i in range(1, len(reads) + 1)],
            f"the server log's {len(fetched)} loads have the same numbers of chunks, in the same order")

    times: dict[str, list[tuple[float, int]]] = defaultdict(list)
    idle: list[tuple[float, int]] = []
    known: set[str] = set()
    for day, ms, request, tokens in re.findall(r"\[(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d),(\d{3})\] LMCache INFO: Reqid: (\S+), Total tokens (\d+)",
                                               log):
        if request in known:
            continue
        known.add(request)
        second = calendar.timegm(time.strptime(day, "%Y-%m-%d %H:%M:%S")) + int(ms) / 1000
        for client in client_of.get(request, ()):
            times[client].append((second, int(tokens)))
        if request not in client_of:
            idle.append((second, int(tokens)))
    total, fit, rounds = sessions_fit(a.client_rounds, times, idle)
    c.check(total == fit, f"{fit} of {total} passes with times ({rounds} rounds) fit the client's own times")

    listed: dict[int, set[str]] = defaultdict(set)
    for r in table(a.converted / f"{a.name}.present.tsv.zst"):
        listed[int(r["minute"])].add(r["file"])
    changes: dict[str, list[tuple[int, bool]]] = defaultdict(list)
    for n in new:
        if n["op"] != "GET":
            changes[n["file"]].append((ns_of(n["start"]) - zero_new, n["op"] == "PUT"))
    last = ns_of(new[-1]["start"]) - zero_new
    good = True
    for minute in range(last // MINUTE_NS + 1):
        there = {f for f, v in changes.items() if ([w for t, w in v if t < minute * MINUTE_NS] or [False])[-1]}
        good &= there == listed.get(minute, set())
    c.check(good and max(listed, default=0) <= last // MINUTE_NS, f"chunks present at each of {last // MINUTE_NS + 1} minutes")
    return 1 if c.failed else 0


if __name__ == "__main__":
    sys.exit(main())
