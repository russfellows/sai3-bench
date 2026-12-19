# capture-convert

> **Licence:** Signal65 Source-Available Licence 1.0, not the GPL of the rest of this repository. You may read the
> code, run it on your own captures, and change it for use inside your own organisation; you are free to use and share
> the traces it makes. Redistributing it, or sharing changed versions, needs written permission from Signal65 Inc. See
> `LICENSE` in this folder.
>
> **Changes:** please report problems and suggest changes as GitHub issues. Pull requests to this folder are not
> accepted.

Turns one recorded run of an inference server with an LMCache on-disk KV cache into an operation trace that
`sai3-bench replay` can read, with a list of the chunks present at each minute and a list of the requests for the
scores of a replay. The trace holds no private content.

```
uv run --project tools/capture-convert python tools/capture-convert/convert.py --oplog <operation log> \
    --server-log <server log> --client-rounds <client rounds file> --out <directory> --name <name>
uv run --project tools/capture-convert python tools/capture-convert/verify.py --oplog <operation log> \
    --server-log <server log> --client-rounds <client rounds file> --converted <directory> --name <name>
```

`convert.py` exits with 0 and writes four files, or with 1 and a message, and writes nothing. It never skips or guesses an
operation silently. `verify.py` checks the result without using any code of the converter, and exits with 0 if everything
agrees. It needs `zstd` and `awk`.

## Input

- **The operation log**: LMCache's intent trace of its local disk backend, a zstd-compressed TSV (`trace-<pid>.tsv.zst`)
  with the columns `wall_ns`, `mono_ns`, `hook`, `event`, `op_id`, `request_id`, `operation`, `key`, `bytes_requested`,
  `transferred_bytes`, `n_failed`, `error`. Rows of the hooks `local_disk.write_file`, `read_file`, `evict_file` and
  `remove_file` are storage operations; each has an `intent` row and a `completed` row. Its summary,
  `<operation log>.summary.json`, must be next to it: the words of its `host`, `run_id`, `boot_id`, `output` and `kernel`
  may not appear in any output file.
- **The server log**, with LMCache's lines: `Reqid: <id>, Total tokens <n>, Inference Engine computed tokens: <n>, LMCache
  hit tokens: <n>` (the first one of a request gives its prompt tokens) and `[req_id=<id>] Retrieved <n> out of ...` (one for
  each load).
- **The client rounds file** (below): the rounds the clients finished, from the program that sent the requests.

### Client rounds

A TSV file, ASCII, with this header and one row for each finished round of each client, each client's rounds in order:

| Column | Unit | Content |
|---|---|---|
| `client` | number | The client (one worker that sends one request at a time), numbered from 0 without a gap |
| `round` | number | The round of that client, from 1, one more than its previous row |
| `pass` | number | The client's pass (one recording of its sessions, from 1) whose record has this round's times |
| `start_ns`, `end_ns` | ns | When the round's request started and ended, from the start of its pass, on the client's clock |
| `prompt_tokens`, `output_tokens` | tokens | Of the round's request |
| `ttft_ns`, `generation_ns` | ns | Time to the first token, and generation time |
| `source` | text | Where the values come from: `NAME:NUMBER` (a file or record and its line or item); letters, digits, `.`, `_`, `-` |

`pass`, `start_ns`, `end_ns`, `ttft_ns` and `generation_ns` are all known or all `-` (no times were recorded for the round).
A client that finished no round (it may still have had a request open when the run was stopped) has one row with its number
and `-` in every other column. Anything else stops the conversion with the line and the reason: numbers must be whole
numbers without a leading zero, `end_ns` may not be before `start_ns`, and no other text is allowed.

## What the output holds

**`<name>.tsv.zst`**: 13 tab-separated columns, one row for each storage operation, in order of start.

| Column | Content |
|---|---|
| `idx` | Row number from 0 |
| `thread` | Load number, from 1, in order of the first read. A write has the latest load of its request, a delete that of its write. 0: the request had no load before |
| `op` | `GET`, `PUT`, `DELETE` |
| `client_id` | One made-up name for each client, kept when it repeats its session |
| `n_objects`, `bytes` | 1, and the size (0 for a delete) |
| `endpoint`, `file` | `file://`, and a made-up chunk name, numbered in order of first use |
| `error`, `first_byte` | Empty: nothing failed, and the capture has no time of the first byte |
| `start`, `end`, `duration_ns` | Recorded intervals to the nanosecond, from a made-up start of 2000-01-01 |

**`<name>.present.tsv.zst`**: `minute`, `file`, `bytes`. The chunks that exist when a replay starts at that minute: every write and
delete that began before it, in order.

**`<name>.requests.tsv`**: one row per request, for the scores of a replay, in order of its first operation (then those without
any).

| Column | Content |
|---|---|
| `request`, `client_id` | Number from 1, and the client of the trace |
| `first_op`, `loads` | The trace row (`idx`) of its first operation, and its load numbers, comma-separated |
| `prompt_tokens`, `engine_hit_tokens`, `storage_hit_tokens` | From the server log's first line for it: prompt tokens, tokens the engine had in its own memory, tokens the cache had |
| `output_tokens`, `ttft_ns`, `generation_ns` | From its round in the client rounds file |
| `round` | Client and round number (`3.12`): the same round in another run of the same sessions |
| `capture`, `server_log`, `client_round` | Where the values come from: `oplog-sha256:` and the start of the operation log's SHA-256 (the summary has all of it), the server log line, and the round's `source` |

`-` where there is no value: a request that was open when the run was stopped has no round, and a round without times has none.
Requests without any storage operation (see below) are included without `first_op`.

**`<name>.summary.json`**: counts, how the requests were placed (and how many have no round, or no times), the SHA-256 of the
operation log, and the checksums of the other files.

Before anything is written, every row must match a fixed form that has no room for free text, and no word of the keys, request
ids, or the summary's names of the machine and run may appear.

## Rules

- **Load.** A request reads a chunk once for each load, so reading one again begins its next load. The server log's number
  of loads must agree for every request.
- **Delete.** Once the cache is full, it deletes one chunk for each one it accepts and writes the accepted ones in the same order.
  So delete *i* belongs to write *i + n*, where *n* is the number of writes before it was full. This is the write that follows it, but
  not always the very next one in time: when two requests store at once, the next one can still be the other request's. The summary
  counts these.
- **Client.** `matching.py` explains it: the server log has no client and the client rounds have no request id; the order and
  prompt length of each client's rounds, and the chunks its requests share, join them. They must fit together completely.
  Requests that were open when the run was stopped are included. A request for which another solution is as good is counted as
  undecided.

Requests without any storage operation do not appear in the trace: the server may log a request as a full cache hit without a
load in its log or in the operation log.

## Tests

`uv run --project tools/capture-convert pytest tools/capture-convert`. The captures in the tests are made up (`tests/made_up.py`).
