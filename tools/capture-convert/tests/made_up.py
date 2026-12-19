# Copyright (c) 2026 Signal65 Inc.
# SPDX-License-Identifier: LicenseRef-Signal65-Source-Available-1.0
# See LICENSE in this directory. Not covered by the GPL of sai3-bench.
"""Writes small made-up captures: an operation log with its summary, a server log and a client rounds file."""

import json
from dataclasses import dataclass
from pathlib import Path

import zstandard

COLUMNS = ("wall_ns", "mono_ns", "hook", "event", "op_id", "request_id", "operation", "key", "bytes_requested",
           "transferred_bytes", "n_failed", "error")
HOOKS = {"read": "local_disk.read_file", "write": "local_disk.write_file", "delete": "local_disk.evict_file",
         "lookup": "local_disk.lru_touch"}
ROUND_COLUMNS = ("client", "round", "pass", "start_ns", "end_ns", "prompt_tokens", "output_tokens", "ttft_ns",
                 "generation_ns", "source")
CHUNK = 4096
MS = 1_000_000
NS = 1_000_000_000
# The server log's clock: second 0 of the capture.
CLOCK_START_NS = 5_000_000_000


@dataclass
class Files:
    """The input files of a made-up capture."""

    oplog: Path
    server_log: Path
    client_rounds: Path

    def arguments(self) -> list[str]:
        """The converter's arguments for them."""
        return ["--oplog", str(self.oplog), "--server-log", str(self.server_log), "--client-rounds", str(self.client_rounds)]


class Run:
    """A made-up run. Times are in milliseconds from its beginning."""

    def __init__(self) -> None:
        self.rows: list[dict[str, str]] = []
        self.log: list[tuple[float, str]] = []
        # Prompt tokens of each client's finished rounds
        self.workers: list[list[int]] = []
        # Output tokens of each client's rounds (9 where not given)
        self.outputs: dict[int, list[int]] = {}
        # Each client's passes with times, in order of its rounds from round 1: (time to the first token, whole time,
        # generation time) of each round, in seconds. Rounds after them have no times.
        self.passes: dict[int, list[list[tuple[float, float, float]]]] = {}

    def op(self, kind: str, key: str, start: float, end: float, request: str = "", **other: str) -> None:
        """One operation: its start row and its end row."""
        number = f"77:{len(self.rows)}"
        first = {"mono_ns": str(CLOCK_START_NS + round(start * MS)), "hook": HOOKS[kind], "event": "intent", "op_id": number,
                 "request_id": request, "operation": kind, "key": json.dumps(["/models/Secretmodel", key]),
                 "bytes_requested": str(CHUNK)}
        last = {"mono_ns": str(CLOCK_START_NS + round(end * MS)), "hook": HOOKS[kind], "event": "completed", "op_id": number,
                "transferred_bytes": "" if kind == "delete" else str(CHUNK), **other}
        self.rows += [first, last]

    def request(self, name: str, tokens: int, at: float, hits: int = 0, engine: int = 0) -> None:
        """The server's line for a request: prompt tokens, tokens the engine had and tokens the cache had."""
        self.log.append((at, f"LMCache INFO: \x1b[32mReqid: {name}, Total tokens {tokens}, Inference Engine computed tokens: "
                             f"{engine}, LMCache hit tokens: {hits}, need to load: {max(0, hits - engine)}"))

    def load(self, name: str, keys: list[str], start: float) -> None:
        """A load: one read for each key, one after the other, 1 ms each, and the server's line about it."""
        for i, key in enumerate(keys):
            self.op("read", key, start + i, start + i + 1, name)
        tokens = 256 * len(keys)
        self.log.append((start + len(keys), f"LMCache INFO: [req_id={name}] Retrieved {tokens} out of {tokens} required tokens"))

    def round_rows(self) -> list[list[str]]:
        """The rows of the client rounds file."""
        rows = []
        for w, prompts in enumerate(self.workers):
            if not prompts:
                rows.append([str(w)] + ["-"] * (len(ROUND_COLUMNS) - 1))
                continue
            timed: list[tuple[int, int, int, float, float, float]] = []
            for p, rounds in enumerate(self.passes.get(w, []), start=1):
                start_ns = 0
                for i, (first, whole, generation) in enumerate(rounds, start=1):
                    timed.append((p, i, start_ns, first, whole, generation))
                    start_ns += round(whole * NS)
            outputs = self.outputs.get(w, [9] * len(prompts))
            for k, prompt in enumerate(prompts):
                if k < len(timed):
                    p, i, start_ns, first, whole, generation = timed[k]
                    times = [str(p), str(start_ns), str(start_ns + round(whole * NS)), str(round(first * NS)),
                             str(round(generation * NS))]
                    source = f"record-{w}-{p}.json:{i}"
                else:
                    times, source = ["-"] * 5, f"client-{w}.log:{k + 1}"
                rows.append([str(w), str(k + 1), *times[:3], str(prompt), str(outputs[k]), *times[3:], source])
        return rows

    def write(self, root: Path) -> Files:
        """Writes the input files."""
        root.mkdir(parents=True, exist_ok=True)
        lines = ["\t".join(COLUMNS)] + ["\t".join(r.get(c, "") for c in COLUMNS) for r in self.rows]
        oplog = root / "trace-77.tsv.zst"
        oplog.write_bytes(zstandard.ZstdCompressor().compress(("\n".join(lines) + "\n").encode()))
        (root / "trace-77.tsv.zst.summary.json").write_text(json.dumps({"host": "secrethost", "output": "/home/secretuser/x"}))
        text = "".join(f"[2031-01-01 00:00:{int(t // 1000):02d},{int(t % 1000):03d}] {line}\n" for t, line in sorted(self.log))
        server_log = root / "server.log"
        server_log.write_text(text)
        client_rounds = root / "client-rounds.tsv"
        client_rounds.write_text("".join("\t".join(r) + "\n" for r in [list(ROUND_COLUMNS), *self.round_rows()]))
        return Files(oplog, server_log, client_rounds)


def two_workers() -> Run:
    """Two clients whose first prompts have the same length, a store that holds 4 chunks, a request that loads twice and one
    that is open at the end. The store is full from the fifth write on.

    Client 0: a1 (600 tokens), a2 (900). Client 1: b1 (600), b2 (1200), then b3, open at the end (1500).
    """
    r = Run()
    r.workers = [[600, 900], [600, 1200]]
    r.request("req-b1xx", 600, 0)
    r.request("req-a1xx", 600, 5)
    r.op("write", "sys", 10, 14, "req-b1xx")
    r.op("write", "b-1", 11, 15, "req-b1xx")
    r.op("write", "a-1", 20, 24, "req-a1xx")
    r.request("req-a2xx", 900, 2000, hits=512)
    r.load("req-a2xx", ["sys", "a-1"], 2010)
    r.op("write", "a-2", 2100, 2104, "req-a2xx")
    r.request("req-b2xx", 1200, 3000, hits=512)
    r.load("req-b2xx", ["sys", "b-1"], 3010)
    # It is stopped, continues with a longer prompt, and loads again.
    r.request("req-b2xx", 1209, 3500)
    r.load("req-b2xx", ["sys", "b-1"], 3510)
    r.request("req-b3xx", 1500, 3520, hits=256)
    r.load("req-b3xx", ["b-1"], 3530)
    # Two deletes come before the first of their two writes.
    r.op("delete", "a-1", 3600, 3600.1)
    r.op("delete", "a-2", 3600.2, 3600.3)
    r.op("write", "b-2", 3601, 3605, "req-b2xx")
    r.op("write", "b-3", 3602, 3606, "req-b3xx")
    r.passes[0] = [[(0.5, 1.9, 0.25), (0.5, 1.0, 0.25)]]
    r.outputs[1] = [7, 11]
    r.passes[1] = [[(0.25, 1.0, 0.5)], [(0.125, 1.0, 0.75)]]
    return r
