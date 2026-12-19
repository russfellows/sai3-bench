# Copyright (c) 2026 Signal65 Inc.
# SPDX-License-Identifier: LicenseRef-Signal65-Source-Available-1.0
# See LICENSE in this directory. Not covered by the GPL of sai3-bench.
"""Named values of the capture converter (README.md)."""

import re

# --- input -----------------------------------------------------------------------------------------------------------

# The operation log (LMCache's intent trace of its local disk backend) has a summary next to it, with this suffix.
SUMMARY_SUFFIX = ".summary.json"
# Fields of that summary that name the machine or the run: none of their words may appear in an output file.
SUMMARY_PRIVATE_FIELDS = ("host", "run_id", "boot_id", "output", "kernel")

# Columns of the operation log.
COL_WALL_NS = "wall_ns"
COL_MONO_NS = "mono_ns"
COL_HOOK = "hook"
COL_EVENT = "event"
COL_OP_ID = "op_id"
COL_REQUEST_ID = "request_id"
COL_OPERATION = "operation"
COL_KEY = "key"
COL_BYTES_REQUESTED = "bytes_requested"
COL_TRANSFERRED = "transferred_bytes"
COL_FAILED = "n_failed"
COL_ERROR = "error"

EVENT_START = "intent"
EVENT_END = "completed"
# Rows of these hooks are storage operations. The other rows record the order of the cache's list and move no data.
STORAGE_HOOKS = frozenset({
    "local_disk.write_file",
    "local_disk.read_file",
    "local_disk.evict_file",
    "local_disk.remove_file",
})
OP_READ = "read"
OP_WRITE = "write"
OP_DELETE = "delete"
NO_FAILURES = frozenset({"", "0"})

# Server log: the first line of a request gives its prompt length; one "Retrieved" line is written for each load.
ANSI_COLOUR = re.compile(r"\x1b\[[0-9;]*m")
LOG_REQUEST = re.compile(r"Reqid: (\S+), Total tokens (\d+), ")
# The same line: tokens the engine had already (its own prefix cache) and tokens the cache had stored.
LOG_REQUEST_TOKENS = re.compile(r"Reqid: \S+, Total tokens \d+, Inference Engine computed tokens: (\d+), LMCache hit tokens: (\d+)")
LOG_LOAD = re.compile(r"\[req_id=(\S+)\] Retrieved \d+ out of ")
# The client rounds file (README.md, "Client rounds"): one row for each finished round of each client, in order.
CLIENT_ROUNDS_COLUMNS = ("client", "round", "pass", "start_ns", "end_ns", "prompt_tokens", "output_tokens", "ttft_ns",
                         "generation_ns", "source")
# Where a round's values come from: a name and a line or item number. Letters, digits, `.`, `_` and `-` only.
SOURCE_FORM = re.compile(r"[A-Za-z0-9._-]+:\d+")
NUMBER_FORM = re.compile(r"0|[1-9]\d*")

# --- output ----------------------------------------------------------------------------------------------------------

TRACE_COLUMNS = ("idx", "thread", "op", "client_id", "n_objects", "bytes", "endpoint", "file", "error", "start",
                 "first_byte", "end", "duration_ns")
OP_NAMES = {OP_READ: "GET", OP_WRITE: "PUT", OP_DELETE: "DELETE"}
OBJECTS_PER_OPERATION = 1
# A delete moves no data.
DELETE_BYTES = 0
NO_LOAD = 0
ENDPOINT = "file://"
CHUNK_NAME = "chunk-{:07d}"
CLIENT_NAME = "client-{:03d}"
# The first operation of every trace starts at this made-up time. All intervals are the recorded ones.
MADE_UP_START = "2000-01-01T00:00:00"
NS_PER_SECOND = 1_000_000_000
NS_PER_MINUTE = 60 * NS_PER_SECOND

PRESENT_COLUMNS = ("minute", "file", "bytes")

# One row for each request. `first_op` is the trace row of its first operation; `loads` its load numbers; the tokens are
# the server's first line for it (prompt, tokens the engine had, tokens the cache had); output tokens, time to the first
# token and generation time are those of its round in the client rounds file. The server log line, and the source of the
# round, are the sources. `round` is the client number and its round number (`3.12`): the same round in another run of the
# same sessions.
# `capture` is the capture: CAPTURE_PREFIX and the start of the SHA-256 of its operation log (the summary has
# all of it). NOT_KNOWN where there is no value (no operation, or no finished round).
REQUEST_COLUMNS = ("request", "client_id", "first_op", "loads", "prompt_tokens", "engine_hit_tokens", "storage_hit_tokens",
                   "output_tokens", "ttft_ns", "generation_ns", "round", "capture", "server_log", "client_round")
NOT_KNOWN = "-"
REQUESTS_SUFFIX = ".requests.tsv"
CAPTURE_PREFIX = "oplog-sha256:"
CAPTURE_DIGITS = 16

TRACE_SUFFIX = ".tsv.zst"
PRESENT_SUFFIX = ".present.tsv.zst"
REPORT_SUFFIX = ".summary.json"
ZSTD_LEVEL = 12

# --- the scan for private content ------------------------------------------------------------------------------------

# Every row must have exactly this form. It leaves no place for a name, a path, a prompt or a request id.
TIME_FORM = r"20\d\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{9}Z"
TRACE_ROW_FORM = re.compile(
    r"\d+\t\d+\t(?:GET|PUT|DELETE)\tclient-\d{3,}\t1\t\d+\tfile://\tchunk-\d{7,}\t\t"
    + TIME_FORM + r"\t\t" + TIME_FORM + r"\t\d+")
PRESENT_ROW_FORM = re.compile(r"\d+\tchunk-\d{7,}\t\d+")
REQUEST_ROW_FORM = re.compile(
    r"\d+\tclient-\d{3,}\t(?:-|\d+)\t(?:-|\d+(?:,\d+)*)\t\d+\t\d+\t\d+\t(?:-|\d+)\t(?:-|\d+)\t(?:-|\d+)"
    r"\t(?:-|\d+\.\d+)\toplog-sha256:[0-9a-f]{16}\tserver\.log:\d+\t(?:-|[A-Za-z0-9._-]+:\d+)")
# Text is cut into words at anything that is not a letter or a digit. Shorter words say nothing.
WORD = re.compile(r"[A-Za-z0-9]+")
MIN_PRIVATE_WORD = 4
# Words of the private inputs that also belong to the format or to this tool's own report, and name nothing.
FORMAT_WORDS = frozenset({"chunk", "client", "file", "minute", "bytes", "start", "error", "endpoint", "thread", "duration",
                          "first", "byte", "objects", "delete", "server", "worker", "json"})

# The matching stops with an error after this many steps back (a guard against a capture whose logs do not fit).
MAX_BACKTRACKS = 100_000
