# Copyright (c) 2026 Signal65 Inc.
# SPDX-License-Identifier: LicenseRef-Signal65-Source-Available-1.0
# See LICENSE in this directory. Not covered by the GPL of sai3-bench.
"""Reads a capture: the storage operations (the operation log), the requests (the server log) and the rounds of each client
(the client rounds file)."""

import hashlib
import io
import json
from dataclasses import dataclass, field
from pathlib import Path

import zstandard

import config as c


class CaptureError(Exception):
    """The capture cannot be converted. The message says why."""


@dataclass(slots=True)
class Operation:
    """One storage operation, as recorded."""

    op: str
    key: str
    request: str
    bytes: int
    start_ns: int
    end_ns: int = -1
    # Filled in by the converter.
    load: int = c.NO_LOAD
    worker: int | None = None


@dataclass(slots=True)
class ClientRound:
    """One finished round of a client (README.md, "Client rounds"). The times are None where the client recorded none."""

    client: int
    number: int
    pass_number: int | None
    start_ns: int | None
    end_ns: int | None
    prompt_tokens: int
    output_tokens: int
    ttft_ns: int | None
    generation_ns: int | None
    source: str


@dataclass(slots=True)
class Capture:
    """Everything the conversion needs from one run."""

    operations: list[Operation]
    # Request id -> prompt tokens, in the order in which the server first handled the requests.
    prompts: dict[str, int]
    # Request id -> number of loads the server log reports.
    logged_loads: dict[str, int]
    # Prompt tokens of each client's finished rounds, in order.
    rounds: list[list[int]]
    # Request id -> line of the server log that first names it, tokens the engine had and tokens the cache had there.
    request_lines: dict[str, tuple[int, int, int]] = field(default_factory=dict)
    # Each client's finished rounds, in order.
    client_rounds: list[list[ClientRound]] = field(default_factory=list)
    # SHA-256 of the operation log: which capture this is, without naming it.
    log_sha256: str = ""
    # Words of the private inputs; none of them may appear in an output file.
    private_words: set[str] = field(default_factory=set)


def words(text: str) -> set[str]:
    """The words of `text` that could identify something. A word of digits only is left out: every number in an output is
    made by the converter, and one of them can equal such a word by chance."""
    return {w for w in c.WORD.findall(text)
            if len(w) >= c.MIN_PRIVATE_WORD and not w.isdigit() and w.lower() not in c.FORMAT_WORDS}


def read_operations(path: Path) -> tuple[list[Operation], set[str]]:
    """The storage operations of an operation log in order of their start, and the private words of its rows."""
    open_operations: dict[str, Operation] = {}
    operations: list[Operation] = []
    private: set[str] = set()
    with path.open("rb") as raw:
        text = io.TextIOWrapper(zstandard.ZstdDecompressor().stream_reader(raw), encoding="utf-8", newline="\n")
        column = {name: i for i, name in enumerate(text.readline().rstrip("\n").split("\t"))}
        for number, line in enumerate(text, start=2):
            row = line.rstrip("\n").split("\t")
            if row[column[c.COL_HOOK]] not in c.STORAGE_HOOKS:
                continue
            op_id = row[column[c.COL_OP_ID]]
            if row[column[c.COL_ERROR]] or row[column[c.COL_FAILED]] not in c.NO_FAILURES:
                raise CaptureError(f"operation log line {number}: a failed operation")
            if row[column[c.COL_EVENT]] == c.EVENT_START:
                operation = Operation(op=row[column[c.COL_OPERATION]], key=row[column[c.COL_KEY]],
                                      request=row[column[c.COL_REQUEST_ID]],
                                      bytes=int(row[column[c.COL_BYTES_REQUESTED]]),
                                      start_ns=int(row[column[c.COL_MONO_NS]]))
                if operation.op not in c.OP_NAMES:
                    raise CaptureError(f"operation log line {number}: unknown operation")
                if op_id in open_operations:
                    raise CaptureError(f"operation log line {number}: the operation started twice")
                open_operations[op_id] = operation
                operations.append(operation)
                private |= words(operation.key)
            elif row[column[c.COL_EVENT]] == c.EVENT_END:
                operation = open_operations.pop(op_id, None)
                if operation is None:
                    raise CaptureError(f"operation log line {number}: an end without a start")
                operation.end_ns = int(row[column[c.COL_MONO_NS]])
                moved = int(row[column[c.COL_TRANSFERRED]] or 0)
                if operation.op != c.OP_DELETE and moved != operation.bytes:
                    raise CaptureError(f"operation log line {number}: {moved} of {operation.bytes} bytes moved")
            else:
                raise CaptureError(f"operation log line {number}: unknown event")
    if open_operations:
        raise CaptureError(f"{len(open_operations)} operations have no end")
    # Each thread writes its rows in batches, so the file is not in order of time. The sort is stable.
    operations.sort(key=lambda o: o.start_ns)
    return operations, private


def read_server_log(text: str, lines: dict[str, tuple[int, int, int]] | None = None) -> tuple[dict[str, int], dict[str, int]]:
    """Prompt tokens by request, in order of first appearance, and the number of loads by request. Fills `lines` with the
    line that first names each request and its tokens there (the engine's, the cache's)."""
    prompts: dict[str, int] = {}
    loads: dict[str, int] = {}
    for number, line in enumerate(text.splitlines(), start=1):
        line = c.ANSI_COLOUR.sub("", line)
        if found := c.LOG_REQUEST.search(line):
            # A request that waits is reported again on every step, and a resumed one with its answer so far added.
            if found[1] not in prompts and lines is not None:
                tokens = c.LOG_REQUEST_TOKENS.search(line)
                if tokens is None:
                    raise CaptureError(f"server log line {number}: a request without its cached tokens")
                lines[found[1]] = (number, int(tokens[1]), int(tokens[2]))
            prompts.setdefault(found[1], int(found[2]))
        elif found := c.LOG_LOAD.search(line):
            loads[found[1]] = loads.get(found[1], 0) + 1
    return prompts, loads


def read_client_rounds(path: Path) -> list[list[ClientRound]]:
    """The client rounds file, checked strictly: each client's rounds in order, clients numbered from 0 without a gap."""
    try:
        lines = path.read_text(encoding="ascii").splitlines()
    except (OSError, UnicodeDecodeError) as e:
        raise CaptureError(f"client rounds: cannot read {path.name}: {e}") from None
    if not lines or tuple(lines[0].split("\t")) != c.CLIENT_ROUNDS_COLUMNS:
        raise CaptureError("client rounds line 1: the header must be " + " ".join(c.CLIENT_ROUNDS_COLUMNS))
    by_client: dict[int, list[ClientRound]] = {}
    without_rounds: set[int] = set()

    def number(text: str, at: int, what: str, minimum: int = 0) -> int:
        if not c.NUMBER_FORM.fullmatch(text) or int(text) < minimum:
            raise CaptureError(f"client rounds line {at}: {what} must be a whole number of at least {minimum}")
        return int(text)

    def maybe(text: str, at: int, what: str, minimum: int = 0) -> int | None:
        return None if text == c.NOT_KNOWN else number(text, at, what, minimum)

    for at, line in enumerate(lines[1:], start=2):
        row = line.split("\t")
        if len(row) != len(c.CLIENT_ROUNDS_COLUMNS):
            raise CaptureError(f"client rounds line {at}: {len(row)} columns, not {len(c.CLIENT_ROUNDS_COLUMNS)}")
        client = number(row[0], at, "client")
        if client in without_rounds:
            raise CaptureError(f"client rounds line {at}: client {client} has a row without rounds already")
        if row[1] == c.NOT_KNOWN:
            # A client that finished no round: every other value is unknown, and it has no other row.
            if any(v != c.NOT_KNOWN for v in row[2:]) or client in by_client:
                raise CaptureError(f"client rounds line {at}: a client without rounds has no values and no other row")
            without_rounds.add(client)
            continue
        own = by_client.setdefault(client, [])
        round_number = number(row[1], at, "round", 1)
        if round_number != len(own) + 1:
            raise CaptureError(f"client rounds line {at}: client {client}'s round {round_number} is not its round {len(own) + 1}")
        timed = [maybe(row[i], at, c.CLIENT_ROUNDS_COLUMNS[i], 1 if i == 2 else 0) for i in (2, 3, 4, 7, 8)]
        if len({v is None for v in timed}) != 1:
            raise CaptureError(f"client rounds line {at}: pass, start_ns, end_ns, ttft_ns and generation_ns are all known, "
                               f"or all {c.NOT_KNOWN}")
        pass_number, start, end, ttft, generation = timed
        if start is not None and end < start:
            raise CaptureError(f"client rounds line {at}: end_ns is before start_ns")
        if not c.SOURCE_FORM.fullmatch(row[9]):
            raise CaptureError(f"client rounds line {at}: the source must be NAME:NUMBER (letters, digits, '.', '_', '-')")
        own.append(ClientRound(client=client, number=round_number, pass_number=pass_number, start_ns=start, end_ns=end,
                               prompt_tokens=number(row[5], at, "prompt_tokens"),
                               output_tokens=number(row[6], at, "output_tokens"), ttft_ns=ttft, generation_ns=generation,
                               source=row[9]))
    clients = sorted(by_client.keys() | without_rounds)
    if not clients or clients != list(range(len(clients))):
        raise CaptureError(f"client rounds: the clients must be numbered from 0 without a gap, found {clients}")
    return [by_client.get(k, []) for k in clients]


def read_capture(oplog: Path, server_log: Path, client_rounds: Path) -> Capture:
    """Reads a capture: the operation log (with its summary next to it), the server log and the client rounds file."""
    for path, what in ((oplog, "operation log"), (server_log, "server log"), (client_rounds, "client rounds file")):
        if not path.is_file():
            raise CaptureError(f"the {what} {path.name} is not a file")
    summary_path = oplog.with_name(oplog.name + c.SUMMARY_SUFFIX)
    if not summary_path.is_file():
        raise CaptureError(f"the summary of the operation log, {summary_path.name}, is missing")
    operations, private = read_operations(oplog)
    lines: dict[str, tuple[int, int, int]] = {}
    prompts, loads = read_server_log(server_log.read_text(encoding="utf-8", errors="replace"), lines)
    summary = json.loads(summary_path.read_text(encoding="utf-8"))
    for name in c.SUMMARY_PRIVATE_FIELDS:
        private |= words(str(summary.get(name, "")))
    for request in prompts:
        private |= words(request)
    rounds = read_client_rounds(client_rounds)
    return Capture(operations=operations, prompts=prompts, logged_loads=loads,
                   rounds=[[r.prompt_tokens for r in own] for own in rounds], private_words=private,
                   request_lines=lines, client_rounds=rounds, log_sha256=hashlib.sha256(oplog.read_bytes()).hexdigest())
