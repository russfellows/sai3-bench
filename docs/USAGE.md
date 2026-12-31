# sai3-bench — Usage Guide

sai3-bench is a multi-protocol I/O benchmarking suite with optional distributed execution via gRPC. It ships three binaries:

- **`sai3-bench`** — single-node CLI (health/list/stat/get/put/delete/run/replay) using `s3dlio`
- **`sai3bench-agent`** — per-host gRPC agent that runs I/O operations on that host
- **`sai3bench-ctl`** — controller that coordinates one or more agents

**Supported Backends**: `file://`, `direct://`, `s3://`, `az://`, `gs://`

## Removed Binaries (v0.6.9+)

- **`sai3bench-run`** — Removed (use `sai3-bench run` instead - same functionality, more features)
- **`fs_read_bench`** — Removed (internal development tool, not needed for production)

## Performance Logging (perf_log)

**v0.8.19+**: Performance logging is **always enabled** with **precise 1-second intervals** (±1ms accuracy). No configuration needed!

The perf_log feature captures time-series performance metrics with exact 1-second timing during test execution, providing detailed visibility into performance trends.

**Timing Precision** (v0.8.19):

- Perf_log updates: Exactly 1000ms intervals using dedicated timer with `MissedTickBehavior::Burst`
- Display updates: 500ms intervals for responsive feedback (independent of perf_log timing)
- All perf_log files (aggregate + per-agent) use synchronized timestamps

**Format**: TSV (tab-separated values) with 31 columns (v0.8.17+)

**Columns**:

- Metadata: agent_id, timestamp_epoch_ms, elapsed_s, stage, is_warmup
- GET metrics: ops, bytes, iops, mbps, mean_us, p50_us, p90_us, p99_us
- PUT metrics: ops, bytes, iops, mbps, mean_us, p50_us, p90_us, p99_us  
- META metrics: ops, iops, mean_us, p50_us, p90_us, p99_us
- CPU metrics: user_pct, system_pct, iowait_pct
- Error tracking: errors

**Output files** (automatically created):

- Standalone mode: `results/perf_log.tsv`
- Distributed mode:
  - Per-agent: `results/agents/{agent-id}/perf_log.tsv` (accurate percentiles)
  - Aggregate: `results/perf_log.tsv` (aggregated across agents)

**⚠️ Important - Aggregate Percentile Limitation:**

In distributed mode, the aggregate perf_log.tsv percentiles are computed using weighted averaging, which is a mathematical approximation. For statistically accurate percentile analysis:

- Use **per-agent perf_log files** (`agents/{agent-id}/perf_log.tsv`) - Computed from local HDR histograms
- Use **final workload_results.tsv** - Uses correct HDR histogram merging across agents

The aggregate perf_log is suitable for monitoring during execution, but final analysis should use the above sources. See [docs/CHANGELOG.md](CHANGELOG.md) v0.8.17 for technical details.

---

## Persistent Metadata Cache (v0.8.60+)

**v0.8.60** introduces a persistent KV-based metadata cache using **fjall v3** (LSM-tree storage) to track object state across prepare, workload, and cleanup phases. This provides dramatic performance improvements and enables resume capability for large-scale tests.

### Key Capabilities

1. **Resume Interrupted Prepare**: If prepare is interrupted (CTRL-C, crash, network failure), restart from the last checkpoint instead of starting over
2. **Instant Path Lookups**: O(1) distributed hash lookups replace O(n) directory tree iteration (10,000x improvement)
3. **Pre-Workload Validation**: Verify ALL planned objects exist before starting benchmark (prevents mid-test failures)
4. **Cleanup Verification**: Delete exactly what was created, detect drift (externally deleted files)
5. **Progress Tracking**: Real-time progress during massive file creation (64M files)
6. **Avoid Expensive LIST**: Cached metadata eliminates slow LIST operations (400x speedup)

### Performance Impact

**Real-world benchmarks** (4 endpoints, 64M files):

- **Tree generation**: 45 seconds → 0.5 seconds (90x speedup on subsequent runs)
- **LIST operations**: 53 minutes → 8 seconds (400x faster with cached metadata)
- **Path lookups**: O(n) iteration → O(1) hash lookups (10,000x improvement)

### Architecture

**Per-Endpoint Caches** (distributed ownership):

- Each endpoint stores metadata ONLY for objects it owns
- Cache location: `{endpoint_uri}/sai3-kv-cache/`
- Example: `file:///mnt/nvme1/sai3-kv-cache/` stores metadata for files on nvme1
- File ownership: Round-robin by file index (`file_idx % num_endpoints == endpoint_idx`)

**Coordinator Cache** (shared global state):

- Stores tree manifests, endpoint registry, global configuration
- Location: `{results_dir}/.sai3-coordinator-cache/`
- Shared across all agents for distributed coordination

### State Tracking

The cache tracks **BOTH** desired state (plan) and current state (actual):

| State | Description | Use Case |
|-------|-------------|----------|
| `Planned` | Object should exist but not created yet | Resume prepare from checkpoint |
| `Creating` | Creation in progress | Detect stale locks, timeout handling |
| `Created` | Successfully created and verified | Pre-workload validation passes |
| `Failed` | Creation failed | Skip during workload, report errors |
| `Deleted` | Was created, now missing | Drift detection, cleanup verification |

**Example workflow**:

1. **Prepare phase**: Plans 64M objects → `Planned` state, creates them → `Created` state
2. **Interrupt**: CTRL-C during prepare at 32M objects
3. **Restart**: Cache knows 32M are `Created`, 32M are `Planned` → continues from 32M
4. **Workload phase**: Validates all 64M objects are `Created` before starting
5. **Cleanup phase**: Deletes only objects in `Created` state, detects drift

### Usage Pattern

**Automatic operation** - No configuration required:

```bash
# Cache automatically created during prepare
./sai3-bench run --config workload.yaml

# Distributed mode - each agent uses its own endpoint cache
./sai3bench-ctl run --config distributed.yaml
```

**Cache locations** (automatically created):

```text
# Standalone mode
file:///mnt/test/sai3-kv-cache/               # Endpoint cache
/tmp/sai3-results-20260209/.sai3-coordinator-cache/  # Coordinator cache

# Distributed mode (4 endpoints)
file:///mnt/nvme1/sai3-kv-cache/              # Agent 1, endpoint 0
file:///mnt/nvme2/sai3-kv-cache/              # Agent 1, endpoint 1
file:///mnt/nvme3/sai3-kv-cache/              # Agent 2, endpoint 0
file:///mnt/nvme4/sai3-kv-cache/              # Agent 2, endpoint 1
/tmp/results/.sai3-coordinator-cache/         # Shared coordinator cache
```

### Integration with Metadata Pre-fetching

The metadata cache **eliminates stat() overhead** by providing instant size lookups:

**Without cache** (v0.8.59):

```text
GET operation → stat() to fetch size → read file → process
              ↑ Network round-trip for every file!
```

**With cache** (v0.8.60+):

```text
Prepare phase → Stores size in cache → Persist to disk
Workload phase → O(1) cache lookup → read file → process
                ↑ ZERO stat() calls, ZERO network round-trips!
```

**Result**: For prepared workloads, achieves **100% cache hit rate** with ZERO stat() overhead.

### When Cache is Used

**Automatically enabled**:

- ✅ All `prepare` stages with `ensure_objects` (creates and tracks objects)
- ✅ Workload phases with `glob_prepared_objects` (uses cached metadata for reads)
- ✅ Directory tree generation (`directory_tree` config) - stores tree manifest
- ✅ Cleanup phases - deletes tracked objects, verifies deletion

**Cache bypassed** (not an error):

- ℹ️ Utility commands (`util ls`, `util health`) - read-only operations
- ℹ️ Replay mode - uses operation log, not live objects
- ℹ️ Manual cleanup (`cleanup_mode: delete_all_test_data`) - scans storage directly

### Debugging Cache Issues

```bash
# Verbose logging shows cache operations
./sai3-bench -vv run --config workload.yaml

# Look for log lines:
#   "Opening metadata cache at file:///mnt/test/sai3-kv-cache"
#   "Planned 10000 objects for endpoint 0"
#   "Marked 10000 objects as Created"
#   "Cache hit rate: 100% (10000/10000)"
```

**Common issues**:

- **"Cache not found"**: Normal for first run - cache created during prepare
- **"Low cache hit rate"**: Objects may not be from current prepare phase (use `cleanup` first)
- **"State mismatch"**: Concurrent modifications or interrupted prepare (restart from checkpoint)

### Cache Persistence and Cleanup

**Cache lifecycle**:

- Created during first `prepare` stage
- Persisted to disk after batch updates (every 1000 objects)
- Reused across runs until cleanup
- Deleted when cleanup runs (configurable via `cleanup_mode`)

**Manual cache cleanup** (if needed):

```bash
# Remove endpoint cache
rm -rf /mnt/test/sai3-kv-cache/

# Remove coordinator cache
rm -rf /tmp/results/.sai3-coordinator-cache/

# Full cleanup (storage + cache)
./sai3-bench run --config workload.yaml --cleanup-only
```

---

## Engine replay

Engine replay replays a trace as one or more *engines* would issue it: an engine loads cached data
before it computes. It reads the objects of a *load* with a small number of reads at once, and the
next load starts when the previous one has ended (plus the gap that was recorded), not at a fixed
time. A storage that is slower or faster than the recording therefore changes the schedule, as it
would for a real engine. It is selected with `--engines N` (real storage) or `--simulate MODE` (no
storage). Without them, `replay` works as before.

### Trace format

Tab-separated, one header line, 13 columns, optionally zstd-compressed (`.zst`); the columns are found
by name:

```
idx thread op client_id n_objects bytes endpoint file error start first_byte end duration_ns
```

- `op` is GET, PUT or DELETE, rows sorted by `start` (ties by `idx`; an unsorted trace is sorted, with a
  warning). Any other operation is an error naming the row, or with `--continue-on-error` it is skipped
  and counted.
- `thread` on a GET is its **load number** (1 or more; the same number on all GETs of a load; each load
  has its own number). On a PUT or DELETE it is not used. In `paced` timing a GET without a load number is
  an error naming the row.
- `file` is a plain object name (no `..` component); `start` and `end` are RFC 3339 with nanoseconds; if
  `end` is empty it is `start` plus `duration_ns`. DELETE rows have 0 bytes.
- Times are kept as integer nanoseconds, relative to the start of the first row (the *origin*).

### Rules

All times are integer nanoseconds. A load's *recorded start* is its first read's start and its
*recorded end* the latest read end. Loads are ordered by recorded start.

- **Loads.** The first load starts at its recorded start (relative to the engine's starting point).
  Load `k` starts at the *actual end* of load `k-1` plus (recorded start of `k` minus recorded end of `k-1`).
  If the two overlapped in the recording (recorded start of `k` before recorded end of `k-1`), load `k`
  starts at the *actual start* of `k-1` plus (recorded start of `k` minus recorded start of `k-1`). The
  actual start of a load is the moment its reads are due; its actual end is the end of its last read.
- **Reads.** All reads of a load are due at its start. At most R reads run at once per engine
  (`--reads-per-engine`, default 4), shared by all its loads. A free slot at once takes the next due read, in
  recorded order, whose object is ready. A read that is not ready takes no slot and does not hold up later reads.
- **Writes and deletes** move with the engine: such an operation takes the latest load boundary (the start or
  the end of a replayed load) at or before its recorded start, and is due at that boundary's actual time plus
  (recorded start minus recorded boundary). With no earlier boundary it is due at its recorded time. (Boundaries
  at the same recorded time are ordered by load, then start before end.) They never take a read slot and never
  hold up a load. At most W writes run at once (`--writes-per-engine`, default 4); waiting writes keep recorded
  order, and a write whose object is not ready does not hold up later ones. Deletes are not limited.
- **Object order** (always on in engine replay; `replay --object-order` for the old replay): within one engine
  and object, a read waits for the last earlier write or delete to finish; a write or delete waits for all
  earlier operations on it. Reads may overlap. A failed operation counts as finished.
- **Timing** (`--engine-timing`): `paced` (the rules above, default) or `recorded`: every operation is due at
  its recorded time relative to the starting point (used for checking; slots and object order still apply; GETs
  need no load number).
- Without `--continue-on-error` the first failed operation stops the replay and nothing is left running (what
  is in flight is cancelled). With it, failures are recorded and counted.

- **Engine replay never gives up the schedule.** It has no best-effort mode and no lag limit (the options of
  `--config` belong to the old replay): however far an engine falls behind, every operation still runs by the rules
  above. The exit status is 0 only if every engine came to its end (the last operation of the trace, or the set end
  of the measured time with everything that was due before it) and no operation failed, also with
  `--continue-on-error`.

The rules are implemented once, as `EngineCore`, a pure state machine without clock or I/O; the real driver and
the virtual driver (`--simulate`) both use it.

### Several engines and starting points

Each engine replays the same trace (held once in memory, 48 bytes per row) in its own folder
`<target>/engine-0001/<file>`, `engine-0002`, ... and from its own *starting point*. An engine replays the
operations with recorded start at or after its starting point, without the reads of a load that began before it.

`--start-from 40m --start-to 85m` gives engine `i` (0 for `engine-0001`) a whole minute in `[from, to]`, a fixed
function of `i` alone. Both must be whole minutes. With `span` minutes in the range (`from` to `to`, inclusive),
`step` is the number in `1..span-1` coprime to `span` and nearest to `0.618034 * span` (1 if `span` is 1), and
engine `i` starts at minute `from + (i * step) mod span`. Because `step` and `span` are coprime, the first `span`
engines all differ, and consecutive engines are spread over the range. The default is starting point 0 for every
engine. The minutes count from the start of the first row of the trace.

Engines after the first `span` share a starting minute with an earlier one. So that their bursts do not come at the same
moments, the clock of each further round of `span` engines is delayed by 37.08 s more (modulo one minute; a fixed function
of the engine number): 37.08 s, 14.16 s, 51.25 s, ... Such an engine does nothing until then. Make the warm-up
longer than one minute when there are more engines than minutes; without `--start-to` that is every engine after the first.

**The objects present at the starting point must already exist** in the engine's folder, with their sizes, and
nothing else may be there: they are the objects written (and not deleted) by the operations before the starting
point. Before the clock starts (real storage), each engine checks this with metadata only (stat and list, no
reads, so no cache is warmed). Anything missing or of the wrong size stops the replay with the engine, the count
and the first name; objects that are there but not expected also stop it, because a delete or a rewrite would
meet a state the trace does not have. Links and sub-folders are refused, also a folder that is itself a link. A missing or
empty folder is fine when nothing is expected. The library
function `engine_replay::trace::objects_present_at(trace, t)` returns that set (writes and deletes with recorded
start before `t`, applied in order); `replay-prefill` creates it.

`--warmup D` and `--duration D` (measured time after the warm-up): what is due before warmup + duration still runs to its
end, so a load that is under way then is measured whole; nothing that is due later starts, and a trace never starts over.
On storage that has fallen behind, the writes that are still waiting then are written before the command ends. The report covers the window
`[warmup, warmup + duration)`: operations that start in it, and loads of which any part is in it. The starting points are printed in the report.

### A fixed stretch of the recording

With `--duration` every engine is measured for the same time. On slow storage an engine then gets through less of the recording, and so has an
easier test. `--recorded-duration D` measures the same work instead: for each engine, what was recorded in the `D` after its warm-up,
however long that takes. `--warmup` is recorded time too. The two options exclude each other.

```bash
sai3-bench replay --op-log trace.tsv.zst --target direct:///data/replay --engines 8 --start-from 40m --start-to 75m \
    --warmup 5m --recorded-duration 30m --report report.json
```

- **What belongs to the stretch** is decided by recorded time alone: a load, with all its reads, by its recorded start, and a write or delete by its own.
  So no load can fall out of the report because it was slow.
- **The time of an engine's stretch** begins when all loads recorded before it have ended and its first recorded moment has come (as for a write
  recorded then), and ends in the same way. Share loading, slip, write backlog and the most operations in flight are over this
  time. For all engines together the last two are from the first begin to the last end.
- **Writes can end later.** An engine does not wait for its writes, so writes that were recorded in the stretch can still be waiting or running
  when it ends. They are not part of its actual length. Storage that is slow only at writing therefore can have a good actual length: look at
  the write backlog at the end of the stretch, which shows what was still to be written.
- **An engine that has finished goes on**, unmeasured, until all have finished, so that the load on the storage does not drop. If one comes to the end of
  the trace before that, the report starts with `NOT A FULL LOAD` and says when the first one did.
- **Too slow:** if an engine needs more than `--max-slowdown` (3) times the recorded time, warm-up included and counted from the start of its own
  clock, everything stops, the report says `CANNOT KEEP UP`, and the exit status is 3.
- Every engine must have enough recording after its starting point; otherwise the command refuses to start.

The report gives for each engine, and added up: the recorded and the actual length, and the sum of the measured load times. In JSON also every measured load with
its number of reads and its time.

### Storage and buffers

Reads go into a reusable pool of page-aligned buffers through `ObjectStore::get_into` (the buffer is exactly the
object's size from the trace; a different size is an error). If a store answers `Unsupported`, reads fall back to `get()` and
a copy, and this is said once. Write data is prepared before the write is due and handed to `put()` without a copy. Every
buffer is generated whole and anew for every write, from its first byte and with its own seed: nothing of an earlier write is left in
it, so storage that finds equal or similar data gains nothing.

**Writes come in bursts.** An engine stores what it has computed in one go: dozens of writes within milliseconds. So the data of the next
64 writes of each engine (`--writes-ahead`) is kept ready. All of it is there before the clock starts, and it is made again between the
bursts by one pool of threads for all engines (half the CPUs, at most 32; `DGEN_THREADS` overrides it), which serves the write that is due first. The command times this
first filling, prints how many writes ahead the bursts of the trace need at half that rate (reads use the memory too), and warns if
`--writes-ahead` is lower.

Memory is bounded, and grows with the number of engines so that no engine waits for a buffer that another one holds.
Read buffers: engines x reads-per-engine, each as large as the largest object read (rounded up to a power of two), all
allocated before the clock starts. Write buffers (being filled, ready, or being written): engines x (writes-ahead +
writes-per-engine), each as large as the largest object written. With objects of 32 MiB and the default limits this is about
2.3 GiB per engine. The command prints the total at the start, and refuses to start if it does not fit in the free memory.

**Limited by the client.** If writes still wait for their data, the report says how many and how long ("data not ready"). If more than 1 % of the
reads, writes or deletes start more than 2 ms after they could, and at least 10 of them (in a short run: more than 10 %, and at least 2), for
all engines together or for any one of them, the report names the worst engine and starts with `LIMITED BY THE CLIENT, NOT A STORAGE
RESULT`, JSON has the reason in `client_limited`, and the exit status is 4.

**Threads.** A read of a local store blocks the thread it runs on. The runtime therefore has one worker for each CPU plus
one for each read that can be in flight (engines x reads-per-engine), and enough threads for all writes. The command prints both
numbers, and the report the most reads and writes that were in flight at once. If the first is below engines x reads-per-engine on
busy storage, the client is the limit.

**Size of one request.** s3dlio reads a local object in pieces of 16 MiB, one after the other: an object of 32 MiB is two reads of the
device. Compare with a device benchmark at both sizes.

**Direct I/O.** On a `direct://` target an operation whose direct I/O fails is an error; nothing is done again through the page
cache. Engine replay and `replay-prefill` also compare s3dlio's counters before and after, print them, and exit with an error if
fewer operations are counted as direct than succeeded.

**Files and interrupts.** The replay log and the report file are opened after the start-state check and before the clock starts. After
Ctrl-C or SIGTERM the replay stops, closes its log and writes the report of what was done, with a non-zero exit status; a second one ends
the command at once.

### Simulation

`--simulate MODE` runs the same rules on a simulated store and a virtual clock; no storage is touched, nothing
sleeps, `--target` is not needed, and the result is exact to the nanosecond and the same every time. 200,000
operations take a fraction of a second in a release build. Modes: `recorded` (each operation takes its recorded
time), `recorded-loads` (a read ends at the actual load start plus its recorded end minus the recorded load start,
so every load takes exactly its recorded time, unless a read could only start after that moment, which then takes
no time; the others as recorded), `scale:F` (recorded time x F) and `fixed:MS`. The report and the replay log are
the same as for a real run.

### Progress

While it runs, a replay prints every 60 s (`--progress-secs N`, `progress_secs`; 0: never) a line for each engine: the
share of its operations done, or `done`, and how far it is behind the recording. The lines are sampled on a timer from
what the engines last published, so an engine that waits on an operation that never ends is seen falling further
behind. An engine is behind by the delay of its last load whose start is known, or by how long the next load, or the
oldest operation under way, is overdue in the recording. With `--recorded-duration`, an engine that is projected to
miss its limit (the stretch times `--max-slowdown`), at its pace over the last 3 reports, gets a `WARNING` line
right after its own, with the projected end, well before the replay stops as cannot keep up. On several hosts each
host sends its reports to the controller, which prints each line once, starting with the agent's name.

### Report

Text on standard output, and JSON with `--report FILE`, per engine and for all engines together. Percentiles are exact (nearest
rank). With several engines it also names the worst engine for each measure: an average can hide one that is far behind. Failures
in the warm-up are in the total of failures. With `--duration`, "operations not started" is expected: they come after the set end.

The report of a replay that was stopped, or in which anything failed, starts with `NOT A VALID RESULT` and the reason; its window ends where
the replay stopped. In JSON: `complete` (true or false), `error`, and `direct_io` with the counts of direct operations (the counts of buffered ones are always 0). If the
replay log cannot be written, for example on a full disk, the replay goes on, the report is given, and the exit status is non-zero.

| Field | Meaning |
|---|---|
| load time | from when the load's reads are due until its last read ends: count, mean, p50, p90, p99, max; the same for loads of more than `--large-load-reads` (100) reads; the number and share above `--slow-load-secs` (0.5,1,2). Loads under way when the window begins are included with their whole time, and also counted apart: on very slow storage one load can span the whole window |
| share loading | the union of the load intervals over the measured time |
| schedule slip | how far the engine is behind its recording, at the end of the window and the largest in it: actual minus recorded load start, growing while a load takes longer than recorded. For all engines together: that of the one furthest behind |
| most in flight | the most reads, and the most writes, in flight at once, and the most that were possible: due, object ready and a slot free. If clearly more were possible than were in flight, the client did not keep up |
| started late | operations that started more than 2 ms after they could, and their share: also the client's doing |
| write backlog | bytes of writes that are due and not finished: largest, at the end, and a series sampled every `--backlog-sample-secs` (10) |
| start delay | actual start minus the moment the operation could start (the latest of: due, object ready, slot free for it), p50, p99, max, for reads, writes and deletes; and the part of the writes' delay spent waiting for their data to be generated |
| counts | reads, writes, deletes and their bytes; failures |

`--replay-log FILE` (zstd if the name ends in `.zst`) writes one TSV row per operation, off the hot path:
`engine, idx, op, load, due_ns, ready_ns, could_start_ns, start_ns, end_ns, bytes, error`, with times in ns since the
replay started. (`idx` is the trace row's `idx`; `ready_ns` is 0 for an operation that waited for nothing; `load` of a
write is the load of its request, the latest load start or end before it.)

### Example

```bash
# Create what engines 1 and 2 need at minutes 40 and 69 (the minutes of --start-from/--start-to)
sai3-bench replay-prefill --present present.tsv.zst --target file:///data/replay/ \
    --engines 2 --start-from 40m --start-to 85m

# Replay: 2 engines, 8 reads at once, 10 minutes after a 1 minute warm-up
sai3-bench replay --op-log trace.tsv.zst --target file:///data/replay/ --engines 2 \
    --start-from 40m --start-to 85m --reads-per-engine 8 --warmup 1m --duration 10m \
    --report report.json --replay-log replay.tsv.zst

# The rules only, on a virtual clock (a read takes twice its recorded time)
sai3-bench replay --op-log trace.tsv.zst --simulate scale:2 --engines 4 --report sim.json
```

### replay-prefill

`replay-prefill` creates the objects that exist when each engine starts. Input: a *present list*, a tab-separated
table (optionally `.zst`) with a header and the columns `minute`, `file`, `bytes`: the objects that exist when a replay
starts at that minute (all writes and deletes with recorded start before `minute * 60 s`, applied in order). A minute
without rows has no objects; a minute after the last one in the list is an error.

```
sai3-bench replay-prefill --present FILE --target URI --engines N [--start-from D --start-to D]
                          [--clear --op-log TRACE] [--writes-at-once K]
```

- The engines and their minutes come from the same function as in the replay, so prefill and replay cannot disagree.
- Data comes from the same generator, buffers and put path as the writes of the replay, with the sizes of the list.
  `direct://` targets use direct I/O; the command prints whether the target does.
- Before anything is written, for all engines together: every folder is checked, then the free space (`file://` and
  `direct://`: `statvfs` on the target's file system; needed bytes plus a 1 GiB margin). If it is not enough it stops and
  names both numbers. Object stores: free space is not checked (it says so). Space that `--clear` will free is counted
  only after it has really been freed: if the space is short and there is something to clear, the clearing is done
  first and the space is measured again.
- It leaves exactly the listed objects. A folder that is not empty is refused, unless `--clear` is given.
- `--clear` needs `--op-log TRACE`. An entry is deleted only if it is directly inside an `engine-NNNN` folder that this
  call uses, is a regular file (no link, no directory), and its name is an object name in that trace. If any entry in
  any folder does not qualify, nothing at all is deleted and the command reports how many and the first. It never deletes
  recursively and never touches anything outside those folders.
- At the end each folder is listed and checked against the list (names and sizes). The exit status is non-zero on any
  difference and after any failed write.

### Engine replay on several hosts

An `engine_replay` stage of a distributed job runs an engine replay on every agent, each with its own share of the engine
numbers. Each agent has a contiguous share; shares differ by at most one engine. Everything an engine does depends only on
its number and the total number of engines, so 16 engines on 2 hosts and on 4 hosts are the same work, engine by engine.

```yaml
distributed:
  agents:
    - { address: "host1:7761", id: "host1" }
    - { address: "host2:7761", id: "host2" }
  stages:
    - name: replay
      order: 1
      type: engine_replay
      completion: tasks_done
      op_log: /data/trace.tsv.zst      # the same file on every host
      target: "direct:///mnt/kv"       # each engine uses <target>/engine-NNNN/
      engines: 16                      # on all hosts together
      start_from: 40m
      start_to: 75m
      warmup: 5m
      recorded_duration: 30m
      prefill: per_host                # none (default), per_host or one_host
      present: /data/trace.present.tsv.zst
```

The other settings are those of `replay --engines`, with `_` for `-` (`reads_per_engine`, `max_slowdown`, `simulate`, ...),
except `report`: the controller writes the report.

What happens, in order:

1. Every agent sends the SHA-256 of its trace, its program version and its build. If the hosts' traces, versions or
   builds differ, the job is refused before any storage is touched, naming the hosts that differ. (Every distributed
   job checks the builds before it starts, see "Builds" below; this repeats it for the replay's own hosts.)
2. `prefill: per_host` makes each agent write the objects present at its own engines' starting points (for storage on each
   host); `one_host` makes the first agent write them for all engines (for shared storage). Every agent then checks its
   own engines' folders, as `replay --engines` does.
3. Before that, the controller measures each agent's clock with five probes and keeps the one with the shortest round
   trip: the offset of the agent's clock, give or take half that round trip. When all are ready, it sets one start,
   half a second ahead, and sends it to each agent on that agent's own clock. Each agent logs when its engines' clocks
   started (on its real clock). The report gives each host's start after the first one, its clock offset and the
   uncertainty of that offset. The start times show how exactly each host kept the start it was given (more than 10 ms
   apart makes the result invalid); that the hosts' clocks agree is known only to within the stated uncertainty,
   typically well under a millisecond in one rack. Engines start minutes apart in the recording anyway.
4. With `recorded_duration`, every engine on every host goes on until all have finished their stretch, as on one host. An
   engine that is too slow on any host stops all of them, and the controller exits with status 3.
5. Each agent sends everything its engines did to the controller, which makes one report from all of it, exactly as one
   host would for all engines (percentiles from all values, never averaged), and adds each host's part and the worst
   host for each measure. It is printed and written to `engine_replay_report.json` and `.txt` in the results directory.
   The exit status is that of `replay --engines`: 3 cannot keep up, 4 limited by the client, 1 anything else wrong.

A host that fails (a storage error, an interrupt) or is lost, a stop of the job, or a refusal ends the replay on every host
at once; the report is still written, says that the run is not valid, and names the host. No host accepts another job
before every operation of its part has ended. A job can have one `engine_replay` stage. With `simulate`, the hosts give
the same report as one host would.

### One engine on several GPUs

A model spread over G GPUs (tensor parallel) stores its cache in parts: every GPU writes and reads its own part of each
chunk, and one request makes all of them read at once.

| Option (stage setting) | Meaning |
|---|---|
| `--gpus-per-engine G` (`gpus_per_engine`) | 1 (default), 2, 4 or 8 |
| `--store-ranks 1` (`store_ranks: 1`) | The cache is stored once for all GPUs (a compressed cache, MLA): one object per chunk, as with one GPU |

Every recorded object becomes G objects `NAME.gpu0` to `NAME.gpu{G-1}` in the engine's folder. Each is the recorded size
divided by G, rounded up to 4 KiB, and the last takes the rest: the bytes are the recorded ones, and the same on every
target, so that results stay comparable. An object too small for that is refused. Every read, write and delete becomes
one per GPU, on its own part; the order rules hold for each part. Each GPU has its own reads and writes at once
(`--reads-per-engine` and `--writes-per-engine` are per GPU), so an engine has up to G times as many, and as many
buffers and threads (the startup lines give the memory this needs). A load's parts are
due on all GPUs at the same moment; each GPU's share ends with its last part, and the load with the last share.
`replay-prefill` and the check of what is present take the same options and work on the parts.

The report adds how far apart the GPUs began and ended each measured load and each write of its request (p50, p99, max;
not the writes kept for consistency), which GPU finished a load last and how often, the slowest GPU of each engine, and
the most reads at once on one GPU and on one engine. Its header always gives the GPUs per engine, the store ranks and
the parts per object. With more than one part, its counts of reads, writes and failures are of parts, and a large load
is one of more than so many recorded chunks.

The only recording of an engine on several GPUs we have is a summary of one capture (four GPUs, seven loads): the GPUs
began within 2.5 ms and ended within 0.8 ms of each other, loads took about 182 ms, and 16 reads were in flight. A
replay with `--gpus-per-engine 4` on the same drives can be compared with those figures for plausibility only; it is
not a check against a replayed recording.

### Returns on another node

Every engine replay assumes session affinity: a session's requests go to the node that has its cache. A stated share of
them lands on another node all the same (a failed, drained or busy node):

| Option (stage setting) | Meaning |
|---|---|
| `--moved-share F` (`moved_share`) | Share of the loads that move, 0 to 1 (default 0) |
| `--moved-seed N` (`moved_seed`) | Which loads: the choice depends only on the seed, the engine number and the load number, so it is the same on any number of hosts and at any speed (default 0) |
| `--moved-storage per-node\|shared` (`moved_storage: per_node\|shared`) | Where a moved load's data is |
| `--recompute-tokens-per-sec T`, `--kv-bytes-per-token B`, `--recompute-source TEXT` | How fast the GPU recomputes, and where that figure comes from (needed for `per-node`) |

A moved load of engine N goes to engine N + E/2 (counted round, of E engines). With an even number of engines on two
hosts or more, that engine is always on another host; on several hosts an odd number of engines is refused for
`per_node`.

* **per-node**: the receiving node does not have the data, so it recomputes it. The load reads nothing, and the engine
  stalls for the recompute time, the bytes the load would have read divided by bytes per token and tokens per second
  (paced timing only): a recompute takes the whole GPU, so no load or read of that engine starts during it, however it
  became free to start; they wait until it is over. Writes and deletes are not held: the server does them in the
  background, not the GPU. The home engine still writes what the request wrote, so that its later loads find their
  objects. **This understates the cost of moved sessions:** in a real system those objects would exist only on the
  receiving node, and the home node's later loads of that session would partly recompute. The report counts these home
  writes separately ("kept for consistency"); they are not real traffic. The receiving node keeps what it computed: a guest engine on the receiving engine's host writes those objects
  into `<target>/engine-NNNN-moved/` (N the receiving engine), at their recorded times on the home engine's clock. They
  are never read or deleted in this replay, and the report counts them as extra writes. Clear those folders before the
  next run (`replay-prefill --clear` does not).
* **shared**: the receiving node reads the same objects from the shared target. The reads are issued as before (from the
  home host: the storage sees the same load); the report counts the moved loads.

The report adds the measured moved loads and, for exactly those, the reads not issued and their bytes, the recompute
time (from the formula; longer waits on earlier operations are shown apart), the receiving nodes' writes and the home
writes kept for consistency. The totals, figures and failures of the report hold the real traffic: the receiving nodes' writes
are in them, the home writes kept for consistency are not (their failures have their own line). It also gives the GPU time saved over the measured loads with and without the moved ones: the recompute time avoided, less
the load time, as a share of the recompute time (a load recomputed elsewhere saves nothing). The recompute speed and its
source are in the report.

### Traces from a recorded inference server

`tools/capture-convert` turns one recorded run of an inference server with an on-disk KV cache (its cache's operation
log, its server log, and a small file of the rounds its clients finished) into a trace for engine replay
(`NAME.tsv.zst`), the objects present at each starting minute (`NAME.present.tsv.zst`, for `replay-prefill`), and the
requests file of the scores below (`NAME.requests.tsv`). It is a separate Python program under its own licence (see
`tools/capture-convert/README.md` and `LICENSE` there); sai3-bench does not use its code. Run it with `uv`:

```bash
uv run --project tools/capture-convert python tools/capture-convert/convert.py --oplog OPLOG --server-log LOG \
    --client-rounds ROUNDS --out DIR --name NAME
```

### Scores

With `--decode-tokens-per-sec T` the report scores the replay by what the GPUs would get from it. Nothing runs on a GPU:
the scores come from measured speeds and from a **requests file** next to the trace (`NAME.requests.tsv` for
`NAME.tsv.zst` or `NAME.tsv`, or `--requests FILE`), one row per request of the recording, tab-separated with a header.
The columns used, by name: `request`, `client_id`, `first_op` (the trace `idx` of its first operation), `loads` (its
load numbers, comma-separated), `prompt_tokens`, `engine_hit_tokens` (tokens the engine had in its own memory),
`storage_hit_tokens` (tokens the cache provided in the recording), `output_tokens`, `ttft_ns` (recorded time to the
first token) and `round` (the same round in another recording of the same sessions); `-` where a value is not known.
Other columns, such as where each value came from, are kept in the file and ignored here.

| Option (stage setting) | Meaning |
|---|---|
| `--decode-tokens-per-sec T` (`decode_tokens_per_sec`) | Output tokens per second one engine decodes, at the recorded number of sessions. Turns the scores on |
| `--decode-sessions N`, `--decode-source TEXT` | The sessions it was measured at, and where it comes from, for the report |
| `--recompute-tokens-per-sec T`, `--recompute-source TEXT`, `--kv-bytes-per-token B` | Needed too |
| `--requests FILE` | The requests file, if not next to the trace |
| `--output-tokens-from FILE` | The output tokens of another recording of the same sessions: setups compare on the same work. A request matches the row with its `round` (the worker, which is the client across recordings, and the round number) and the same prompt tokens (`client_id` is numbered anew in each trace, so the worker in `round` is what identifies the
client across recordings); a round twice in either file is refused, and the report counts rounds matched, with other prompt tokens, missing and extra |

An engine (one model instance, on one or more GPUs) spends GPU time on three things, each of which holds up every
session on it: decoding, recomputing the prompt tokens nothing provided, and waiting for its loads.

* **GPU time** = output tokens / decode speed + tokens recomputed / recompute speed + load time, over the measured
  requests (a request counts when its first load is measured, or, without loads, its first operation). The load time
  is the time the engine had any load under way (the union of its loads' intervals): an engine cannot be held twice
  in the same instant. Recompute is a sum, since GPU compute is done one after the other. The tokens a request loads
  count up to the prompt tokens the engine did not already have.
* **Output tokens per second** = output tokens / GPU time, also for **no storage cache** (every prompt token
  recomputed) and **perfect storage** (every loaded token free), with where the result lies between them.
* **GPU time saved** = (recompute time the loads avoided − load time) / (recompute time of all loaded tokens): 0 is no
  better than recomputing, 100 % is instant storage, below 0 worse than no cache. Provisional pass mark: 90 %. A load
  recomputed on another node (per-node storage) avoids nothing.
* **Estimated time to the first token** = the recorded one + the extra load time (or the recompute that replaced a
  load), never below 0. It shows no queueing or batching that slower loads would change, and is no measurement of a
  live server. It holds only while the replay keeps the recording's schedule: the report marks it not valid if the
  replay could not keep up, ended in error, was limited by the client, or more than 1 % of the measured operations
  started more than 2 ms later than they could (due, their object free, a read or write slot free: the report's
  "started late"). Waiting for a slot is the engine behaving as recorded, and slow loads do not make it invalid either:
  they are what it measures.

A request whose load did not end (the replay stopped) counts as recomputing that load's tokens, with the load time up
to the stop. Of the measured requests, those without output tokens (open when the recording stopped) are left out,
and both kinds are counted: above 1 % the report warns, above 5 % it marks the scores unreliable and gives no pass or
fail. Requests without any operation cannot be placed in time and are counted apart. The decode speed holds
for the number of sessions it was measured at; the report says so and gives the recording's number of clients. Each
engine is scored on its own; a host and the whole replay are sums, so several hosts give the scores of one, and each
host's part is given too. With G GPUs per engine the speeds are an engine's, and output tokens per second per GPU are
divided by G. On several hosts the controller reads the requests file: it must be there.

## Controller Autotune (v0.8.70+)

`sai3bench-ctl autotune` sweeps a parameter matrix across distributed agents and prints ranked results showing which combination gives the best throughput (or lowest latency).

All tuning parameters live in the YAML config file — there are **no CLI flags** for individual parameters. The only flags are `--config <file>` and `--dry-run`.

### Quick Start

```bash
# Preview the sweep plan without running any trials
./target/release/sai3bench-ctl autotune \
  --config examples/distributed-autotune-minimal.yaml --dry-run

# Run the full sweep
./target/release/sai3bench-ctl autotune \
  --config examples/distributed-autotune-minimal.yaml
```

### Autotune YAML Reference

All parameters go under an `autotune:` key in the config file alongside the normal `distributed:` block (agent list, stages, etc.).

```yaml
autotune:
  # ── Target ─────────────────────────────────────────────────────
  uri: "gs://my-bucket/bench/autotune/obj*.dat"  # glob; must match real objects

  # ── Size sweep ─────────────────────────────────────────────────
  # Option A: log-spaced range (lo-hi, N steps)
  size_range: "32MiB-64MiB"   # inclusive range
  size_steps: 3                # number of log-spaced points (3 → 32, ~45, 64 MiB)

  # Option B: explicit list (mutually exclusive with size_range/size_steps)
  # sizes: "32MiB,64MiB,128MiB"

  # ── Thread sweep ───────────────────────────────────────────────
  threads: "16,32"             # comma-separated thread counts to try

  # ── GCS gRPC channel sweep (choose ONE of the two options) ─────
  # Option A: channels_per_thread — scales with thread count (recommended for GCS RAPID)
  channels_per_thread: "1,2"   # effective = threads × multiplier; valid range 1-8; default 1
  # Option B: channels — absolute counts (mutually exclusive with channels_per_thread)
  # channels: "16,32"

  # ── Range-download tuning ──────────────────────────────────────
  range_enabled: "false,true"  # sweep range-download on/off
  range_thresholds_mb: "32"    # comma list of threshold values in MB

  # ── GCS write-chunk tuning ─────────────────────────────────────
  gcs_write_chunk_sizes: "2097152"   # bytes; e.g. "2097152,4194304"

  # ── GCS RAPID mode ─────────────────────────────────────────────
  # Controls s3dlio's gRPC transport selection for GCS.
  #   auto   — use RAPID if available, fall back to standard gRPC (default)
  #   on     — force RAPID gRPC (fails if not supported)
  #   off    — force standard gRPC even if RAPID is available
  gcs_rapid_mode: auto

  # ── Trial settings ─────────────────────────────────────────────
  objects: 64            # objects issued per trial run
  trials: 1              # repetitions per configuration (increase for stability)
  optimize_for: throughput  # "throughput" or "latency"
  ops: both              # "get", "put", or "both"
```

### Sweep Dimensions and Log-Spacing

When `size_range` + `size_steps` is used, sizes are computed with **log-spacing**:

```text
size[i] = lo × (hi / lo) ^ (i / (steps - 1))   for i = 0 … steps-1
```

Each value is rounded to the nearest 1 KiB boundary. Example with `size_range: "32MiB-64MiB"` and `size_steps: 3`:

- Step 0: 32.0 MiB
- Step 1: 45.3 MiB  ← geometric mean
- Step 2: 64.0 MiB

### `channels_per_thread` vs `channels`

For GCS workloads the number of gRPC subchannels significantly affects throughput. Two ways to express the channel sweep:

| Parameter | Meaning | Example |
|---|---|---|
| `channels_per_thread: "1,2"` | Multiplier; effective = threads × value | 16 threads → tries 16 and 32 channels |
| `channels: "16,32"` | Absolute count regardless of thread count | Always uses 16 or 32 channels |

`channels_per_thread` is preferred for GCS RAPID workloads because the optimal subchannel count tends to scale with parallelism.

> **Note**: `channels` and `channels_per_thread` are mutually exclusive. Specifying both is an error. `channels_per_thread: 0` is rejected.

### Dry-Run: Planning Before Running

Always use `--dry-run` first to verify the sweep before committing to a long run:

```bash
./target/release/sai3bench-ctl autotune \
  --config examples/distributed-autotune-minimal.yaml --dry-run
```

Example output:

```text
┌─ Autotune Configuration ──────────────────────────────────────────┐
│ URI:          gs://my-bucket/bench/autotune/obj*.dat
│ Size Range:   32MiB-64MiB (log-spaced, 3 steps) → 3 size(s): ["32.0 MiB", "45.3 MiB", "64.0 MiB"]
│ Threads:      16,32 → 2 value(s): [16, 32]
│ Channels/Thr: 1,2 → 2 value(s)  [effective = threads × cpt]
│               e.g. 16 threads × [1, 2] = [16, 32] channels
│ Range Enabled: false,true → 2 value(s)
│ Range Thresh: 32 MB → 1 value(s)
│ GCS Chunks:   2097152 bytes → 1 value(s)
│ GCS RAPID:    auto
│ Objects:      64
│ Trials:       1
│
│ ── Sweep summary ─────────────────────────────────────────────────
│   Loop order  : sizes(3) × threads(2) × channels(2) × range_en(2) × thresh(1) × gcs_chunk(1)
│   Total cases : 24
│   Trials/case : 1
│   Total runs  : 24 case(s) × 1 trial(s) = 24 runs
│   Object I/Os : 24 runs × 2 op(s) × 64 objects = 3,072 I/Os
└───────────────────────────────────────────────────────────────────┘
```

There is **no hard limit** on trial count. The dry-run sweep summary is the planning tool — it warns if the total run count exceeds 200. Narrow your parameter ranges if the run count is too large.

### Reference Example

See `examples/distributed-autotune-minimal.yaml` for a fully commented example including the `distributed:` block with agent addresses.

### Dry-Run Validation Checks

Use these commands to validate YAML parsing and distributed preflight before execution:

```bash
# Single-node validation
./target/release/sai3-bench run --config tests/configs/test_fill_random.yaml --dry-run

# Distributed validation through controller
./target/release/sai3bench-ctl \
  run --config tests/configs/custom_stage_test.yaml --dry-run
```

---

## Configuration Syntax

For detailed YAML configuration syntax, see:

- **[Configuration Syntax Reference](CONFIG_SYNTAX.md)** - Complete syntax guide
- **[Example Configurations](../examples/)** - Ready-to-use example configs

**Quick syntax reminder**:

```yaml
# Use glob patterns with wildcards (*)
- op: get
  path: "data/prepared-*.dat"  # ✅ Correct

# NOT brace expansions
- op: get
  path: "data/obj_{00000..19999}"  # ❌ ERROR
```

This doc focuses on the distributed controller/agent mode, including plaintext and TLS (self‑signed) operation.

---

# Prerequisites

- **Rust toolchain** 1.94.1 or newer (2021 edition)
- **Protobuf compiler** (`protoc`) — required by `tonic-build`  
  - Debian/Ubuntu: `sudo apt-get install -y protobuf-compiler`
- **Storage Backend Credentials** on each agent host:
  - **AWS S3**: The agent uses the AWS SDK default chain. Ensure one of:
    - `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (+ optional `AWS_SESSION_TOKEN`)
    - or `~/.aws/credentials` with a default or selected profile
    - or `./.env` file containing ACCESS_KEY_ID, SECRET_ACCESS_KEY and other required params
  - **Azure Blob Storage**: Requires environment variables:
    - `AZURE_STORAGE_ACCOUNT="your-storage-account-name"`
    - `AZURE_STORAGE_ACCOUNT_KEY="your-account-key"`
  - **Google Cloud Storage**: Application Default Credentials via gcloud CLI:
    - `gcloud auth application-default login`
  - **File/Direct I/O**: No credentials required, uses local filesystem
- **Open firewall** for the agent port (default: `7167`)

## Custom Endpoints (Local Emulators & Proxies)

All three cloud backends support custom endpoints for local emulators, on-prem storage, or multi-protocol proxies. Set the appropriate environment variable before running sai3-bench:

| Backend | Environment Variable(s) | Example |
|---------|------------------------|---------|
| **S3** | `AWS_ENDPOINT_URL` | `http://localhost:9000` (MinIO) |
| **Azure Blob** | `AZURE_STORAGE_ENDPOINT` or `AZURE_BLOB_ENDPOINT_URL` | `http://localhost:10000` (Azurite) |
| **GCS** | `GCS_ENDPOINT_URL` or `STORAGE_EMULATOR_HOST` | `http://localhost:4443` (fake-gcs-server) |

### Usage Examples

```bash
# S3 with MinIO or other S3-compatible storage
export AWS_ENDPOINT_URL=http://localhost:9000
export AWS_ACCESS_KEY_ID=minioadmin
export AWS_SECRET_ACCESS_KEY=minioadmin
sai3-bench util ls s3://mybucket/

# Azure Blob with Azurite emulator
export AZURE_STORAGE_ENDPOINT=http://127.0.0.1:10000
export AZURE_STORAGE_ACCOUNT=devstoreaccount1
export AZURE_STORAGE_ACCOUNT_KEY="Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw=="
sai3-bench util ls az://testcontainer/

# GCS with fake-gcs-server
export GCS_ENDPOINT_URL=http://localhost:4443
sai3-bench util ls gs://testbucket/

# Alternative GCS emulator syntax (Google's convention)
export STORAGE_EMULATOR_HOST=localhost:4443  # http:// added automatically
sai3-bench util ls gs://testbucket/
```

### Multi-Protocol Proxy

When using a multi-protocol proxy that exposes S3, Azure, and GCS on different ports:

```bash
# Configure all backends to use the proxy
export AWS_ENDPOINT_URL=http://proxy.local:9000
export AZURE_STORAGE_ENDPOINT=http://proxy.local:9001  
export GCS_ENDPOINT_URL=http://proxy.local:9002

# Now all URI schemes work through the proxy
sai3-bench util ls s3://bucket/
sai3-bench util ls az://container/
sai3-bench util ls gs://bucket/
```

### Path-Style Addressing

When `AWS_ENDPOINT_URL` is set, S3 requests automatically use path-style addressing (`endpoint/bucket/key`) instead of virtual-hosted style (`bucket.endpoint/key`). This is required for most S3-compatible storage systems.

To use virtual-hosted style, set `AWS_S3_ADDRESSING_STYLE=virtual` (or `auto`); the default is `path`. The setting applies
to every S3 request, and any other value is an error at the first S3 operation. For distributed runs, set it on the
controller: it forwards every `AWS_*` variable to the agents.

Build all binaries:

```bash
cargo build --release
```

Binaries will be in target/release/

# Agent & Controller CLI Summary

```text
sai3bench-agent
USAGE:
  sai3bench-agent [--listen <addr>] [--tls] [--tls-domain <name>]
                [--tls-sans <csv>] [--tls-write-ca <dir>] [--op-log <path>]

FLAGS/OPTIONS:
  --listen <addr>       Listen address (default: 0.0.0.0:7167); with port 0 the agent binds a free port and its line
                        "sai3bench-agent listening ... on ADDRESS" gives the port it got
  --tls                 Enable TLS with an ephemeral self-signed cert
  --tls-domain <name>   Subject CN / default SAN if --tls-sans not set (default: "localhost")
  --tls-sans <csv>      Comma-separated SANs (DNS names and/or IPs) for the cert (e.g. "hostA,10.1.2.3,127.0.0.1")
  --tls-write-ca <dir>  If set, writes PEM files (agent_cert.pem, agent_key.pem) into this directory
  --op-log <path>       Optional s3dlio operation log path (e.g., /data/oplogs/trace.tsv.zst)
                        Agent appends agent_id to filename to prevent collisions
                        Can be overridden per-workload via config YAML op_log_path field
                        Supports s3dlio oplog environment variable: S3DLIO_OPLOG_BUF (buffer size)
```

```text
sai3bench-ctl
USAGE:
  sai3bench-ctl [--agents <csv>] [--tls] [--agent-ca <path>] [--agent-domain <name>] <SUBCOMMAND> ...

GLOBAL FLAGS/OPTIONS:
  --agents <csv>        Comma-separated list of agent addresses (host:port)
                        Optional: can also specify in config YAML under distributed.agents
                        If both specified, config YAML takes precedence
  --tls                 Enable TLS for secure connections (requires --agent-ca)
                        Default is plaintext HTTP/2 (no TLS)
  --agent-ca <path>     Path to agent's certificate PEM (required when --tls enabled)
  --agent-domain <name> Override SNI / DNS name when validating TLS

SUBCOMMANDS:
  ping                              Ping agents and print versions
  get   --uri <s3://bucket/prefix>  Run GET workload via agents
         [--jobs <N>]

  put   --bucket <bucket> --prefix <prefix>
        [--object-size <bytes>] [--objects <count>] [--concurrency <N>]
```

**Note:** When agents are started with --tls, the controller must also
use --tls --agent-ca <path> to trust the agent's self-signed certificate.
By default (no --tls flag), both controller and agents use plaintext HTTP.

## Builds of controller and agents

Every distributed job begins by asking each agent for its version and its exact build. The build is a hash of the
source it was made from (`src` but for the generated `src/pb`, `tests`, `proto`, `build.rs`, `Cargo.toml`,
`Cargo.lock`), the same whether or not the source is a git tree; the git commit is shown with it for people. If any
agent's build is not the controller's, the job starts on no agent: the controller names every such agent and both
builds, and exits with an error. The same version number is not enough. An agent built before builds were reported is
named as "an older build that does not report one". Rebuild and restart every agent from the controller's source.

## How a distributed run ends

Every ending finishes the results folder with a report of how the run ended: `run_ending.json` and a section of
`STATUS.txt` ("How the run ended"). They say what kind of ending it was (`complete`, `agent_failed`, `host_lost`,
`build_refused`, `unreachable`, `preflight_failed`, `startup_failed`, `interrupted`, `error`), in which phase (setup,
connect, ping, pre-flight, startup, run, post-processing), when the run started and ended, why, what was last known
of each agent, and which files exist so far (the agents' files under `agents/` included), marked incomplete unless
the run finished. The controller prints where the folder is.

The ending is decided once: the first cause wins, and the report is written once (one `run_ending.json`, one "How the
run ended" section), then the program ends with the ending's exit status, whatever is still left (a cleanup past its
limit). The first line of `STATUS.txt` states the outcome:

- `TEST STATUS: SUCCESS`: the run is complete (every agent completed, the results are written) and valid.
- `TEST STATUS: COMPLETE, NOT VALID: WHY`: an engine replay that could not keep up, or was limited by its client; the
  results are complete (`"complete": true, "valid": false` in `run_ending.json`).
- `TEST STATUS: FAILURE (KIND, results incomplete)`: anything else. Then `metadata.json` has `"complete": false`, the
  ending's kind and the end time, and every results TSV of the folder ends with a line `# INCOMPLETE: ...`.

Once the results are written, what follows (the summary, the cleanup) cannot undo them: a signal there skips the rest
("post-processing skipped", exit status as if it had finished), and a failure or panic there is noted ("post-processing
failed: ...", exit status 5). A signal while the results are still being written gives them up to 30 s; a second
signal ends the run at once.

Exit statuses:

| Status | Ending | Before |
|---|---|---|
| 0 | complete and valid | 0 |
| 3 | an engine replay that could not keep up: complete, not valid | 3 |
| 4 | an engine replay limited by its client: complete, not valid | 4 |
| 1 | a failed run (an agent failed or stopped on its own, a host was lost, a refused build, a replay that failed, ...) | 1 (an agent that stopped on its own counted as completed, and the run could wait for ever) |
| 5 | the results are complete, but the post-processing after them failed | 1, or a crash |
| 130 | Ctrl-C (SIGINT), in every phase | 130 before startup and after the run, 1 during them |
| 143 | SIGTERM, in every phase | as SIGINT |
| 129 | SIGHUP, in every phase | the program was killed, with no report |
| 101 | the controller crashed (a panic before the results were written), with its report | killed, with no report |

From the moment the agents' workload streams open, a signal first stops the agents (an abort, a few seconds at most),
then writes the ending. Agents deployed over SSH are cleaned up at every ending, within 60 s; a second signal during
the cleanup skips the rest of it and the ending is written at once. If the report itself cannot be written within
10 s, the controller says so on stderr and still exits with the ending's status.

## Specifying Agents (v0.7.12+)

You have three flexible options for specifying agent addresses:

### Option 1: YAML Config Only (Recommended)

```yaml
distributed:
  agents:
    - address: "node1.example.com:7167"
      id: "agent-1"
    - address: "node2.example.com:7167"
      id: "agent-2"
```

```bash
# No --agents flag needed
./sai3bench-ctl run --config workload.yaml
```

### Option 2: CLI Only (Quick Testing)

```bash
# Specify on command line
./sai3bench-ctl --agents node1:7167,node2:7167 run --config workload.yaml
```

### Option 3: Both (Config Takes Precedence)

```bash
# Config YAML agents override CLI agents
./sai3bench-ctl --agents localhost:7167,localhost:7168 run --config workload.yaml
# Uses agents from workload.yaml, not CLI
```

**Best Practice**: Define agents in your YAML config for reproducibility and documentation.
Use CLI `--agents` for quick ad-hoc testing.

**Note**: If agents are defined in your config YAML, the `--agents` CLI flag is optional.
The controller will use agents from the config file when `--agents` is not specified.

If the agent cert doesn't include the default DNS
name the controller uses, add --agent-domain.

## Distributed Configuration Validation (v0.8.23+)

The controller performs pre-flight validation of distributed configurations to catch common misconfigurations before execution:

### Common Error: base_uri in Isolated Mode

**The Problem**: When using `tree_creation_mode: isolated` with `shared_filesystem: false` and `use_multi_endpoint: true`, specifying `base_uri` causes listing failures because agents try to list from storage they're not configured to access.

**❌ WRONG** (causes h2 protocol errors):

```yaml
distributed:
  shared_filesystem: false      # Per-agent storage
  tree_creation_mode: isolated  # Each agent creates separate tree
  agents:
    - address: "node1:7167"
      multi_endpoint:
        endpoints: ["file:///mnt/filesys1/"]
    - address: "node2:7167"
      multi_endpoint:
        endpoints: ["file:///mnt/filesys5/"]

prepare:
  ensure_objects:
    - base_uri: "file:///mnt/filesys1/"  # ❌ BUG - only node1 can access this!
      use_multi_endpoint: true
```

**✅ CORRECT** (each agent uses its own endpoints):

```yaml
prepare:
  ensure_objects:
    - # No base_uri - each agent uses first multi_endpoint for listing
      use_multi_endpoint: true
      count: 1000
```

### Shared Filesystem Configuration

When `shared_filesystem: true`, `base_uri` is allowed because all agents access the same underlying storage:

```yaml
distributed:
  shared_filesystem: true       # All agents access same data
  tree_creation_mode: concurrent
  agents:
    - address: "node1:7167"
      multi_endpoint:
        endpoints: ["file:///mnt/shared/"]  # Different mount, same storage
    - address: "node2:7167"
      multi_endpoint:
        endpoints: ["file:///mnt/shared/"]

prepare:
  ensure_objects:
    - base_uri: "file:///mnt/shared/test/"  # ✅ OK - all agents can access
      use_multi_endpoint: true
```

# Advanced Features

## Multi-Endpoint Load Balancing (v0.8.22+)

Distribute I/O operations across multiple storage endpoints to maximize bandwidth utilization. Perfect for:

- **Multi-NIC storage systems** (VAST, Weka, MinIO clusters)
- **Regional redundancy** (multiple S3 buckets, Azure regions)
- **NFS multi-path** (same namespace via different mount points)

### Quick Example

```yaml
# Global configuration - all agents use these endpoints
multi_endpoint:
  strategy: round_robin
  endpoints:
    - "s3://192.168.1.10:9000/bucket/"
    - "s3://192.168.1.11:9000/bucket/"
    - "s3://192.168.1.12:9000/bucket/"

workload:
  - op: get
    path: "data/*.dat"
    weight: 100
    use_multi_endpoint: true  # Enable load balancing
```

**Load balancing strategies:**

- `round_robin`: Simple sequential rotation (default, predictable)
- `least_connections`: Adaptive routing to least-loaded endpoint

**Per-agent endpoint mapping** (static assignment):

```yaml
distributed:
  agents:
    - address: "host1:7167"
      multi_endpoint:
        endpoints: ["s3://10.0.1.10:9000/bucket/"]  # Host1 specific
    - address: "host2:7167"
      multi_endpoint:
        endpoints: ["s3://10.0.1.11:9000/bucket/"]  # Host2 specific
```

**Use case**: 4 test hosts × 2 endpoints/host = 8 storage IPs fully utilized.

**Output**: Per-endpoint statistics files (`workload_endpoint_stats.tsv`, `prepare_endpoint_stats.tsv`) for diagnosing load balancing effectiveness.

For complete multi-endpoint documentation including NFS examples, troubleshooting, and isolated vs shared storage modes, see **[CONFIG_SYNTAX.md § Multi-Endpoint Load Balancing](CONFIG_SYNTAX.md#multi-endpoint-load-balancing)**.

## Namespace Sharding for Hash-Partitioned Storage (v0.8.97+)

Storage systems like VAST, Weka, and some S3-compatible clusters route namespace requests
by a hash of the key prefix.  When all prepared objects share a long common prefix
(e.g. `prepared-0000…`), they hash to the **same director node**, concentrating metadata
load and limiting throughput.

`key_prefix_shards` inserts a 2-hex-character shard directory before every key, giving
256 distinct top-level prefixes (`00/` through `ff/`) and distributing metadata evenly
across all director nodes.

```yaml
prepare:
  key_prefix_shards: 256          # 256 hex shard dirs: 00/ … ff/
  ensure_objects:
    - base_uri: "s3://bucket/data/"
      count: 1000000
      min_size: 1048576
      max_size: 1048576
```

Object keys produced:

```text
00/prepared-00000000.dat    ← shard 00  (index % 256 = 0)
a3/prepared-00000001.dat    ← shard a3
ff/prepared-00000002.dat    ← shard ff
```

Workload PUT operations are also sharded automatically — no extra config needed:

```text
2b/obj_13792847362          ← live PUT (random key % 256)
```

**Default**: `0` (disabled, full backward compatibility).  
**Recommended**: `256` for any VAST deployment or hash-partitioned system.

## Dynamic GET Pool for Mixed Workloads (v0.8.97+)

By default the list of objects available for GET selection is frozen at startup
(pre-resolved from the prepare stage or a glob scan).  In a mixed PUT+GET workload
this means GET workers cannot access any of the objects written during the run.

Setting `dynamic_put_pool: true` adds each successfully PUT object URI to the GET pool
in real time, matching warp's mixed-mode behavior:

```yaml
dynamic_put_pool: true

workload:
  - op: put
    path: "s3://bucket/data/new-"
    object_size: 1048576
    weight: 30
  - op: get
    path: "s3://bucket/data/prepared-*.dat"
    weight: 70
```

**How it works**: All worker tasks share the same `Arc<RwLock<Vec<String>>>` GET pool.
After each PUT completes, the new URI is appended via a write lock held for nanoseconds —
negligible overhead relative to millisecond network I/O.  The pool grows monotonically
throughout the run; no objects are ever removed.

**When to use `dynamic_put_pool: true`**:

- Warp-style mixed workloads where organic object population growth is the test scenario
- Validating that a storage system scales smoothly as the namespace grows during load

**Why the default is `false`** (frozen pool):

- Reproducibility: two runs with the same pre-populated dataset produce identical GET
  pool membership regardless of PUT throughput variation
- Simpler latency analysis: GET latency doesn't drift as pool size changes

## YAML-Driven Stage Orchestration (v0.8.50+)

Define multi-stage test workflows beyond traditional prepare→execute→cleanup:

**v0.8.61+**: `distributed.stages` is **required** for distributed runs. Empty or missing stage lists are invalid.

### Legacy Config Conversion (v0.8.61+)

Use the built-in converter to update older YAML files with implicit stages:

```bash
# Convert a single file
sai3-bench convert --config legacy.yaml
sai3bench-ctl convert --config legacy.yaml

# Convert multiple files with a glob
sai3-bench convert --files "tests/configs/*.yaml"
sai3bench-ctl convert --files "tests/configs/*.yaml"
```

### Basic Concept

Instead of a single workload run, define **independent stages** with custom ordering:

```yaml
distributed:
  stages:
    - name: "preflight"
      order: 1
      completion: validation_passed
      config:
        type: validation
    
    - name: "prepare"
      order: 2
      completion: tasks_done
      config:
        type: prepare
    
    - name: "benchmark"
      order: 3
      completion: duration
      config:
        type: execute
        duration: "30m"
    
    - name: "cleanup"
      order: 4
      completion: tasks_done
      optional: true  # Allow test to succeed even if cleanup fails
      config:
        type: cleanup
```

**Stage types:**

- **Execute**: Run workload for fixed duration
- **Prepare**: Create baseline objects
- **Cleanup**: Delete objects
- **Validation**: Pre-flight configuration checks
- **Hybrid**: Duration OR task completion (whichever first)
- **Custom**: Run custom scripts/commands

**Completion criteria:**

- `duration`: Complete after time period (execute stages)
- `tasks_done`: Complete when all tasks finished (prepare/cleanup)
- `validation_passed`: Complete when checks pass (validation)
- `duration_or_tasks`: Whichever completes first (hybrid)
- `script_exit`: Complete when command exits (custom)

**Real-world use cases:**

- Multi-epoch ML training with checkpointing between stages
- Tiered testing (smoke test → medium test → full test)
- Complex workflows (generate → convert → validate → benchmark)

**Output**: Each stage produces numbered TSV file (`01_preflight_results.tsv`, `02_prepare_results.tsv`, etc.) preserving execution order in analysis tools.

A job may have any number of stages, including a single one (for example only an `execute` stage on data that already exists); the controller reports it as soon as that stage is done.

Jobs can follow each other on one agent without a pause: an agent that has finished (or failed) a job accepts the next one at once. A job sent to an agent that is still running another job is refused with a message saying so.

For complete stage orchestration documentation including hybrid stages, custom commands, and default stage behavior, see **[CONFIG_SYNTAX.md § YAML-Driven Stage Orchestration](CONFIG_SYNTAX.md#yaml-driven-stage-orchestration)**.

## Barrier Synchronization (v0.8.25+)

Ensure all agents reach coordination points before proceeding. Critical for multi-stage workflows with timing precision.

**v0.8.61+**: Barriers are keyed by **numeric stage order** (stage index), not string names.

### Why Barriers Matter

**Without barriers:**

```text
Agent 1: Prepare (30s) → Execute starts at T=30
Agent 2: Prepare (45s) → Execute starts at T=45
Result: 15-second timing skew ❌
```

Without `barrier_sync.enabled` and without a stage `barrier:` block the run does not stall: each agent
is released from each stage by the controller as soon as it reports the stage done, and carries on with its
next stage (that is the skew above). `sai3bench-ctl convert` writes stages without barriers, and they run
as written; add `barrier_sync: {enabled: true}` to synchronise the agents. `--start-delay` and the 10 s
start countdown belong to the legacy (no stages) format; stage runs start at once.

**With barriers:**

```text
Agent 1: Prepare (30s) → Wait at barrier
Agent 2: Prepare (45s) → Reach barrier
Both: Execute starts at T=45 (synchronized) ✅
```

### Configuration

```yaml
distributed:
  barrier_sync:
    enabled: true
    default_heartbeat_interval: 30  # Status report every 30s
    default_missed_threshold: 3     # Query after 3 missed heartbeats
    
    # Per-stage barrier override
    prepare:
      type: all_or_nothing         # All agents must complete
      agent_barrier_timeout: 600   # 10 minutes for large datasets
    
    execute:
      type: all_or_nothing
      agent_barrier_timeout: 300   # 5 minutes
    
    cleanup:
      type: best_effort            # Don't block on cleanup failures
```

**Barrier types:**

- `all_or_nothing`: ALL agents must reach barrier (strict)
- `majority`: >50% agents sufficient (fault-tolerant)
- `best_effort`: Proceed when stragglers fail liveness check (opportunistic)

**Scaling for large tests (300k+ directories):**

```yaml
barrier_sync:
  prepare:
    agent_barrier_timeout: 1800  # 30 minutes for massive prepare
    heartbeat_interval: 60       # Less frequent reports
```

For complete barrier synchronization documentation including timing parameters, troubleshooting, and large-scale test tuning, see **[CONFIG_SYNTAX.md § Barrier Synchronization](CONFIG_SYNTAX.md#barrier-synchronization)**.

## Timeout Configuration (v0.8.50+)

Prevent indefinite hangs in distributed testing with comprehensive timeout controls.

### Three Timeout Categories

**1. Agent operation timeouts** (per-stage):

```yaml
stages:
  - name: "prepare"
    timeout_secs: 600         # 10 minutes for data generation
  
  - name: "execute"
    timeout_secs: 3600        # 1 hour for workload
  
  - name: "cleanup"
    timeout_secs: 1800        # 30 minutes for deletion
```

**2. Barrier synchronization timeouts**:

```yaml
barrier_sync:
  prepare:
    agent_barrier_timeout: 600  # How long agents wait at barrier
```

**3. gRPC communication timeouts**:

```yaml
distributed:
  grpc_keepalive_interval: 30   # PING every 30 seconds
  grpc_keepalive_timeout: 10    # Wait 10s for PONG
```

**Default timeouts** (if not specified):

- Prepare: 600s (10 minutes)
- Execute: 3600s (1 hour)
- Cleanup: 3600s (1 hour)
- Validation: 300s (5 minutes)
- Barrier sync: 120s (2 minutes)
- gRPC keepalive: 30s interval + 10s timeout

**For slow operations (>60s latency):**

```yaml
distributed:
  grpc_keepalive_interval: 120  # Avoid spurious disconnects
```

### Distributed runs: what is waited for

Nothing in a distributed run waits for ever. Each wait ends with an error that names the agent and what
was awaited, and `sai3bench-ctl` exits non-zero. The limits are on **silence or on a missing step, never on
the length of the work**: a stage of any length is fine while its agent keeps reporting (about once a second).

| Waiting for | Limit | Setting |
|---|---|---|
| Connecting to an agent | 5 s per try, 3 more tries after 0.5 s, 1 s, 2 s | constant `CONTROLLER_CONNECTION_RETRIES` |
| Agent answers ping | 5 s | constant `CONTROLLER_PING_TIMEOUT_SECS` |
| Agent answers pre-flight validation; accepts the job stream; sends READY | `agent_ready_timeout` (120 s) | `distributed.agent_ready_timeout` |
| All agents READY or ERROR | the larger of 30 s + 5 s per agent and `agent_ready_timeout` + 10 s | constants `CONTROLLER_STARTUP_*` |
| An accepted agent that stops reporting | 600 s of silence | constant `CONTROLLER_AGENT_SILENCE_TIMEOUT_SECS` |
| An agent that closes its stream without finishing | at once | - |
| Dead connection (either side) | keepalive PING interval + timeout (30 s + 10 s) | `distributed.grpc_keepalive_*` (agent: `AGENT_GRPC_KEEPALIVE_*`) |
| Agent at a stage barrier waiting for the release | `agent_barrier_timeout` (120 s) x 6 tries | stage `barrier:` settings |

An agent refuses a job that arrives while another job is running on it, and says so. Only the connection that started a job can stop, reset or release it (GOODBYE, RESET, ABORT, barrier releases, closing the stream); the separate abort call works on whatever runs. A finished job does not
block the next one.

**Stopping a job.** When a job is aborted, fails, or loses its controller, no new storage operation starts. Operations
already under way finish, which takes about as long as the slowest one. Until then the agent refuses the next job with
"an earlier job is still stopping"; start it again after that. If the message does not go away, an operation never
returned: restart the agent. A custom command is stopped with everything it started, unless it moved a process to
another process group or session.

For complete timeout documentation including best practices, timeout hierarchy, and troubleshooting, see **[CONFIG_SYNTAX.md § Timeout Configuration](CONFIG_SYNTAX.md#timeout-configuration)**.

# 2 Data Generation Methods

## Fill Patterns

For realistic storage performance testing, **always use `fill: random`** (the default).

### Available Fill Patterns

- **`random`** (default): ✅ **ALWAYS USE THIS** - Produces truly incompressible data for realistic storage testing
- **`zero`**: ❌ **DO NOT USE** - All-zero data (100% compressible, completely unrealistic for storage testing)

**Why this matters**: Storage systems with compression or deduplication perform very differently with incompressible vs compressible data. Using `zero` will show artificially high performance that doesn't represent real-world behavior.

### Configuration Example

```yaml
prepare:
  ensure_objects:
    - base_uri: "s3://bucket/test-data/"
      count: 1000
      min_size: 1048576
      max_size: 1048576
      fill: random              # ✅ Default - use for all storage testing
```

# 3 Quick Start — Single Host (PLAINTEXT)

In one terminal:

## Run agent without TLS on port 7167

./target/release/sai3bench-agent --listen 127.0.0.1:7167
In another terminal:

## Controller talking to that agent (plaintext is default)

./target/release/sai3bench-ctl --agents 127.0.0.1:7167 ping

## Example GET workload (jobs = concurrency for downloads)

./target/release/sai3bench-ctl --agents 127.0.0.1:7167 get \
  --uri s3://my-bucket/path/ --jobs 8

# 4 Multi-Host (PLAINTEXT)

On each agent host (e.g., node1, node2):

./sai3bench-agent --listen 0.0.0.0:7167
From the controller host:

./sai3bench-ctl --agents node1:7167,node2:7167 ping

./sai3bench-ctl --agents node1:7167,node2:7167 get \
  --uri s3://my-bucket/data/ --jobs 16

# 5 TLS with Self‑Signed Certificates (No CA hassles)

You can enable TLS on the agent with an ephemeral self‑signed certificate
generated at startup. You do not need a public CA. The controller just needs
the generated cert to trust the agent connection.

## 5.1 Start the Agent with TLS and write the cert

Pick a DNS name (CN) you’ll use from the controller—typically the agent’s
resolvable hostname or IP. If you need multiple names or IPs, use --tls-sans.

### Example: agent runs on loki-node3, reachable by name and IP

Write cert & key into /tmp/agent-ca/  (for you to scp to controller)
./sai3bench-agent \
  --listen 0.0.0.0:7167 \
  --tls \
  --tls-domain loki-node3 \
  --tls-sans "loki-node3,127.0.0.1,10.10.0.23" \
  --tls-write-ca /tmp/agent-ca

This produces:
   /tmp/agent-ca/agent_cert.pem
   /tmp/agent-ca/agent_key.pem

**Tip:** --tls-domain is the CN; if --tls-sans is not specified,
it will be used as a single SAN. If --tls-sans is provided, the SANs
list replaces the default and should include all names (or IPs) you plan to
use to connect to this agent.

Copy the certificate to the controller host (key stays on the agent):

### From controller host

scp user@loki-node3:/tmp/agent-ca/agent_cert.pem /tmp/agent_ca.pem

## 5.2 Connect from the Controller (TLS)

Single agent:

```text
./sai3bench-ctl \
  --agents loki-node3:7167 \
  --agent-ca /tmp/agent_ca.pem \
  ping
```

If you connect by an alternate name or IP that’s in the SANs, you may need
--agent-domain to set the SNI / TLS server_name to match the certificate:

## Connecting to the agent by IP, telling TLS to expect "loki-node3" (in SANs)

```text
./sai3bench-ctl \
  --agents 10.10.0.23:7167 \
  --agent-ca /tmp/agent_ca.pem \
  --agent-domain loki-node3 \
  ping
```

Multiple agents (all in TLS mode):

```text
./sai3bench-ctl \
  --agents loki-node3:7167,loki-node4:7167 \
  --agent-ca /tmp/agent_ca.pem \
  ping
```

```text
./sai3bench-ctl \
  --agents loki-node3:7167,loki-node4:7167 \
  --agent-ca /tmp/agent_ca.pem \
  get --uri s3://my-bucket/data/ --jobs 16
```

**Important:** When the agent is running with --tls, the controller must also use --tls --agent-ca <path>.
By default, both use plaintext (no flags needed).

# 6 Distributed Live Stats (v0.7.6+)

## Real-Time Progress Display

### Controller View (sai3bench-ctl)

When running distributed workloads with `sai3bench-ctl run`, you'll see a real-time progress display showing:

- **Progress bar**: Visual progress with elapsed/total seconds (e.g., `[=====>] 15/30s`)
- **Live metrics**: Aggregate stats updated every second across all agents
- **Microsecond precision**: All latency values shown in µs for accuracy
- **Agent count**: Number of active agents
- **Per-operation stats**: Separate lines for GET, PUT, META operations

### Agent Console View (sai3bench-agent)

Each agent also displays its own progress on its console (v0.8.3):

- **Prepare phase**: Progress bar showing file creation/discovery
  - Format: `[agent-id] [=====>] 45/90 objects`
- **Workload phase**: Live statistics spinner
  - Format: `[agent-id] 1234 ops/s | 12.3 MiB/s | avg 95ms`
  - Updates every 0.5 seconds with throughput and latency

This allows you to monitor individual agent progress when running agents in separate terminals or log files.

### Example Controller Output

```text
=== Distributed Workload ===
Config: tests/configs/workload.yaml
Agents: 2
Start delay: 2s
Storage mode: local (per-agent)

Starting workload on 2 agents with live stats...

⏳ Waiting for agents to validate configuration...
  ✅ agent-1 ready
  ✅ agent-2 ready
✅ All 2 agents ready - starting workload execution

[========================================] 30/30s
2 agents
  GET: 19882 ops/s, 19.4 MiB/s (mean: 95µs, p50: 96µs, p95: 135µs)
  PUT: 8541 ops/s, 16.7 MiB/s (mean: 102µs, p50: 98µs, p95: 136µs)
✓ All 2 agents completed


=== Live Aggregate Stats (from streaming) ===
(totals and rates: the last stage, 'exec1')
Total operations: 689656 GET, 296040 PUT, 0 META
GET: 19882 ops/s, 19.4 MiB/s (mean: 95µs, p50: 96µs, p95: 135µs)
PUT: 8541 ops/s, 16.7 MiB/s (mean: 102µs, p50: 98µs, p95: 136µs)
Stage elapsed: 35.00s

=== Distributed Results ===
[... per-agent results ...]
```

The counters restart with every stage, so these totals and rates are those of the **last stage**, taken over that
stage's own time (the same time as in its `NN_<stage>_results.tsv`). With several stages, read the per-stage files for
the others. `metadata.json` records `duration_secs` as the wall-clock time of the run.

A run that wrote to `direct://` with memory of its own also prints `direct:// writes copied because memory was not page
aligned: 0 of 12345` among its results, and saves it in `metadata.json`; the controller adds all stages and agents and ends the
line with `(all stages)`. Reads are not counted.

A measured run with errors in which no operation succeeded ends with an error, and so does a prepare with errors that neither
created nor found any object. Results, op-log and cleanup are done first, unless the run
was stopped by an error limit (`error_handling.max_total_errors`, `error_handling.error_rate_threshold`) or the prepare by its
own limit: then no results are saved, op-logs are not merged and nothing is cleaned up. In a distributed run one agent on which nothing
succeeded fails the job, also if other agents had successes, as any other failure of an agent does.

## Startup Handshake Protocol (v0.7.12)

The controller implements a sophisticated startup handshake with improved timing:

1. **Validation phase** (~40 seconds for 2 agents): Agents validate configuration
   - Checks file:// patterns match actual files
   - Verifies PUT operations have object sizes
   - Validates all required parameters
   - Timeout scales with agent count: 30s + (5s × agent_count)
2. **Ready reporting**: Each agent sends READY or ERROR status
3. **Error handling**: If any agent fails validation, controller displays errors and aborts
4. **Countdown display** (v0.7.12): Visual countdown shows time until workload starts
   - "⏳ Starting in 10s..." (counts down second by second)
   - Clear feedback that system is working, not hung
5. **Synchronized start**: All agents begin workload at exact same coordinated timestamp
6. **Fast coordinated start** (v0.7.12): Fixed 10-second delay (down from 30-50 seconds)
   - Plus 2-second user-configurable delay (default)
   - Total: ~12 seconds from agents ready to workload start

### Configuration Errors

If agents detect configuration issues, you'll see clear error messages:

```text
⏳ Waiting for agents to validate configuration...
  ✅ agent-1 ready
  ❌ agent-2 error: Pattern 'data/*.dat' matches no files

❌ 1 agent(s) failed configuration validation:
  ❌ agent-2: Pattern 'data/*.dat' matches no files

Ready agents: 1/2
  ✅ agent-1

Error: 1 agent(s) failed startup validation
```

### v0.7.12 Startup Sequence

The improved startup sequence provides better visibility:

```text
⏳ Waiting for agents to validate configuration...
  ✅ agent-1 ready
  ✅ agent-2 ready
✅ All 2 agents ready - starting workload execution

⏳ Starting in 12s...
⏳ Starting in 11s...
⏳ Starting in 10s...
...
⏳ Starting in 1s...
✅ Starting workload now!
```

## Adjusting Start Delay

The default start delay is 2 seconds (on top of the 10-second coordinated start). You can adjust it:

```bash
./sai3bench-ctl --agents node1:7167,node2:7167 \
  --start-delay 5 \  # 5s instead of 2s (total: 15s coordinated start)
  run --config workload.yaml
```

For more details on the implementation, see `docs/DISTRIBUTED_LIVE_STATS_IMPLEMENTATION.md`.

# 7 Examples for Workloads

GET (download) via controller

### PLAINTEXT (Default)

```text
./sai3bench-ctl --agents node1:7167 get \
  --uri s3://my-bucket/prefix/ --jobs 16
```

### TLS

```text
./sai3bench-ctl --agents node1:7167 \
  --agent-ca /tmp/agent_ca.pem \
  get --uri s3://my-bucket/prefix/ --jobs 16
```

--uri accepts a single object (s3://bucket/key), a prefix (s3://bucket/prefix/), or a simple glob under a prefix (e.g., s3://bucket/prefix/*).

--jobs controls per-agent concurrency for GET.
PUT (upload) via controller

## Create N objects of size S under bucket/prefix, using M concurrency per agent

### PLAINTEXT

```text
./sai3bench-ctl --agents node1:7167 put \
  --bucket my-bucket \
  --prefix test/ \
  --object-size 1048576 \
  --objects 100 \
  --concurrency 8
```

### TLS

```text
./sai3bench-ctl --agents node1:7167 \
  --agent-ca /tmp/agent_ca.pem \
  put --bucket my-bucket \
  --prefix test/ \
  --object-size 1048576 \
  --objects 100 \
  --concurrency 8
```

# 8 Localhost Demo (No Makefile Needed)

### Terminal A — agent (PLAINTEXT)

```text
./target/release/sai3bench-agent --listen 127.0.0.1:7167
```

### Terminal B — controller

```text
./target/release/sai3bench-ctl --agents 127.0.0.1:7167 ping
```

```text
./target/release/sai3bench-ctl --agents 127.0.0.1:7167 get \
  --uri s3://my-bucket/prefix/ --jobs 4
```

## For TLS on localhost

### Terminal A — agent with TLS & SANs covering "localhost" and "127.0.0.1"

```text
./sai3bench-agent --listen 127.0.0.1:7167 --tls \
  --tls-domain localhost \
  --tls-sans "localhost,127.0.0.1" \
  --tls-write-ca /tmp/agent-ca
```

### Terminal B — controller

```text
./sai3bench-ctl --agents 127.0.0.1:7167 \
  --agent-ca /tmp/agent-ca/agent_cert.pem \
  --agent-domain localhost \
  ping
```

# 9 Troubleshooting

TLS is enabled ... but --agent-ca was not provided
You're connecting to a TLS-enabled agent, but the controller is missing
--agent-ca. Provide the agent's agent_cert.pem or run the controller with
plaintext (default, no --tls) if the agent is also plaintext. Use --tls on both if the agent uses --tls.
h2 protocol error: http2 error / frame with invalid size

Most commonly a TLS name mismatch or wrong certificate. Ensure:
The controller uses --agent-ca that matches the agent's certificate.
The SNI matches (--agent-domain) a SAN entry on the agent certificate.
The address you dial (host/IP) is present in the SANs (or you provide
--agent-domain to override the SNI to a SAN value).

No objects found for GET
Verify the --uri prefix and that your AWS credentials (on the agent
hosts) allow ListObjectsV2 and GetObject.

Throughput lower than expected
Increase --jobs (GET) or --concurrency (PUT), and/or add more agents.
Verify network path and S3 region distance.
Check CPU/network utilization on agent hosts.

Agent startup validation timeout
One or more agents didn't respond within the validation window (3 seconds).
Check that:

- Agents are running and reachable
- Network connectivity is stable
- Agents have access to required files/resources
- Increase --start-delay if agents need more time

Configuration validation failed
Agents perform pre-flight validation before starting workload. Common issues:

- file:// patterns don't match any files: Verify path is correct and files exist
- PUT operation missing object_size: Add object_size to PUT operations
- Empty workload: Ensure workload array has at least one operation

## Error Handling and Agent Auto-Reset (v0.8.0+)

Agents implement comprehensive error handling with automatic recovery:

### Error Thresholds (Default Values)

- **max_total_errors**: 100 total errors before aborting
- **error_rate_threshold**: 5.0 errors/second triggers smart backoff
- **max_retries**: 3 retry attempts per operation (when retry_on_error=true)

These defaults can be overridden in your config YAML:

```yaml
error_handling:
  max_total_errors: 200
  error_rate_threshold: 10.0
  max_retries: 5
  retry_on_error: true
```

### Smart Backoff

When error rate exceeds threshold, agents skip operations to reduce system load,
allowing the backend to recover. Retries use exponential backoff.

### Agent Auto-Reset

After encountering errors, agents automatically reset to listening state.
This means agents accept new workload requests immediately without requiring restart.

**Example**: If agent encounters I/O errors during workload execution:

1. Agent reports errors to controller
2. Agent transitions: Failed → Idle state
3. Agent ready for next workload request
4. No manual restart required

### Verbosity Levels

Control error/retry logging with verbosity flags:

**Default** (no flags): Shows only critical failures and threshold warnings

```bash
./sai3bench-agent --listen 0.0.0.0:7167
```

**`-v` (info level)**: Adds retry attempt logging with 🔄 emoji

```bash
./sai3bench-agent --listen 0.0.0.0:7167 -v
# Output: 🔄 Retry 1/3 for operation get on s3://bucket/key
```

**`-vv` (debug level)**: Shows individual errors with full context

```bash
./sai3bench-agent --listen 0.0.0.0:7167 -vv
# Output: ❌ Error on get s3://bucket/key: Connection timeout (attempt 1/3)
```

**Best Practice**: Use `-v` for production monitoring, `-vv` for debugging specific issues.

### Operation Logging (v0.8.1+)

Capture detailed operation traces for performance analysis and replay using s3dlio oplogs.

**Oplog Format** (s3dlio v0.9.22+):

```text
idx  thread  op  client_id  n_objects  bytes  endpoint  file  error  start  first_byte  end  duration_ns
```

**Key Fields**:

- `client_id`: Agent identifier (set automatically, or via SAI3_CLIENT_ID env var)
- `first_byte`: Approximate time-to-first-byte for GET operations (see limitations below)
- `start`/`end`: ISO 8601 timestamps (synchronized to controller time in distributed mode)
- `duration_ns`: Operation duration in nanoseconds

**Clock Synchronization** (Distributed Mode):

- Agent automatically calculates clock offset from controller's start_timestamp_ns
- All operation timestamps adjusted to controller's reference time
- Enables accurate cross-agent analysis even with clock skew

**Client Identification**:

- Standalone mode: Uses "standalone" or SAI3_CLIENT_ID env var
- Distributed mode: Uses agent_id from config (e.g., "agent-1", "agent-2")
- Enables per-agent filtering in merged oplogs

**First Byte Tracking** (Approximate):

- GET operations: first_byte ≈ end (when complete data available)
- PUT operations: first_byte = start (upload begins immediately)
- Metadata operations (LIST/HEAD/DELETE): first_byte empty (not applicable)
- **Limitation**: Current implementation captures when `get()` completes, not when first byte arrives
- **Use for**: Throughput analysis, relative comparisons, small object benchmarking
- **Don't use for**: Precise TTFB metrics on large objects (>10MB)
- See [s3dlio OPERATION_LOGGING.md](https://github.com/russfellows/s3dlio/blob/main/docs/OPERATION_LOGGING.md) for detailed explanation

**CLI Flag** (applies to all workloads on agent):

```bash
# Enable oplog via CLI flag
./sai3bench-agent --listen 0.0.0.0:7167 --op-log /data/oplogs/trace.tsv.zst
# Creates: /data/oplogs/trace-agent1.tsv.zst (agent_id automatically appended)
```

**YAML Config** (per-workload control, takes precedence over CLI):

```yaml
# Enable in config YAML
op_log_path: /shared/storage/oplogs/benchmark.tsv.zst

distributed:
  agents:
    - address: "node1:7167"
      id: agent1
    - address: "node2:7167"
      id: agent2
```

Results in per-agent files:

- `/shared/storage/oplogs/benchmark-agent1.tsv.zst`
- `/shared/storage/oplogs/benchmark-agent2.tsv.zst`

**Environment Variables** (s3dlio oplog settings):

```bash
# Optional: configure buffer size (default: 64KB)
export S3DLIO_OPLOG_BUF=131072

./sai3bench-agent --listen 0.0.0.0:7167 --op-log /data/oplogs/trace.tsv.zst
```

**Post-Processing: Sorting Oplogs**:

Operation logs are NOT sorted during capture due to concurrent writes. To sort chronologically:

```bash
# Sort by start timestamp (creates .sorted.tsv.zst files)
./sai3-bench sort --files /data/oplogs/trace-agent1.tsv.zst /data/oplogs/trace-agent2.tsv.zst

# Or in-place (overwrites originals)
./sai3-bench sort --files /data/oplogs/*.tsv.zst --in-place

# Validate sorting
./sai3-bench replay --op-log /data/oplogs/trace-agent1.sorted.tsv.zst --dry-run
```

**What sort and merge write**:

- A TSV with the 13 op-log columns is **copied as it is**: every column of every row is written
  back as text, exactly as it was read (`thread`, `client_id`, `n_objects`, `first_byte`, `end`,
  the notation of the timestamps, `HEAD` as `HEAD`), including rows whose operation the replay does
  not model (`GET_RANGE`, `DELETE_PREFIX`, ...). Only `idx` changes: it is renumbered to the row's
  position in the output, so it differs from the input where the input was not in start order.
  The sort needs only a valid `start` in each row (an unreadable one is an error that names the
  line). Columns are written in the standard order; if the input header has the 13 columns in
  another order the values are kept and put in the standard order.
- Any **other input** (JSONL, CSV, a TSV with another header, or a header with columns beyond the 13)
  gives a **reduced copy**, and `sort` says so (`REDUCED COPY: ...`) after each file. Such rows do
  not carry every column: `thread` is written as 0, `client_id` empty, `n_objects` as 1,
  `first_byte` and `end` empty, `HEAD` as `STAT`, `start` in RFC 3339 form, and a missing
  duration as 0. Do not use a reduced copy for analysis that depends on those columns.
- The same applies to the merge of the per-worker op-logs of a multi-process run (a reduced copy
  is reported with a warning).
- The sort is a window sort (`--window-size`, 10000 rows): it fully orders a log whose disorder
  stays within the window.

**Benefits of Sorting**:

- Better compression (sorted files are ~30-40% smaller)
- Enables chronological replay for debugging
- Required for accurate latency analysis

**Oplog Analysis**:

```bash
# Decompress and view oplog
zstd -d < /data/oplogs/trace-agent1.tsv.zst | head -20

# Count operations
zstd -d < /data/oplogs/trace-agent1.tsv.zst | wc -l

# Sort operations by latency (column 13: duration_ns)
zstd -d < /data/oplogs/trace-agent1.tsv.zst | tail -n +2 | sort -t$'\t' -k13 -n | tail -10
```

**Use Cases**:

- **Performance Analysis**: Identify slow operations, latency percentiles per agent
- **Workload Replay**: Capture production traffic and replay at different speeds
- **Debugging**: Trace specific operations that failed or exceeded thresholds
- **Comparison**: Compare operation latencies across agents to identify hotspots

# 10 Replay Backpressure (v0.8.10+)

When replaying operation logs, the system may not sustain the original I/O rate. The **replay backpressure** feature detects the lag and reports it: it measures how late operations start and switches a **mode** between normal and best-effort. The mode is a status for the report (the log and the summary); it does not change when an operation starts.

## Backpressure Modes

- **Normal Mode**: the replay keeps up with the recording
- **Best-Effort Mode**: the replay is behind the recording (lag above `lag_threshold`)

In **both** modes an operation never starts before its scheduled time (its recorded start divided
by `--speed`), and an operation that is already late starts at once, so a replay that is behind
catches up as fast as the target allows and quiet gaps in the log are kept. The modes do not
change that; they tell you whether the target kept up. (Operations that depend on each other
still wait for each other, see "Order of Operations on One Object".)

## Configuration

Enable backpressure configuration via `--config`. The settings may be written under a
`replay:` key (as below) or at the top level of the file; both in one file is an error, and so is
a key that is not a setting (a misspelled setting would otherwise leave the default in place
without a word). Every setting is optional.

```bash
# With YAML config for backpressure settings
./target/release/sai3-bench replay \
  --op-log /data/oplogs/trace.tsv.zst \
  --config tests/configs/replay_backpressure.yaml
```

### YAML Configuration Options

```yaml
# tests/configs/replay_backpressure.yaml
replay:
  lag_threshold: 5s           # Report best-effort mode when lag exceeds this
  recovery_threshold: 1s      # Switch back to normal when lag drops below this
  max_flaps_per_minute: 3     # More mode switches than this in a minute: report best-effort for good
  drain_timeout: 10s          # On an early end: time for running ops to finish
  max_concurrent: 1000        # Operations whose I/O may be in progress at once
  max_pending: 10000          # How far the reader may run ahead (memory bound)
```

### Configuration Fields

| Field | Default | Description |
|-------|---------|-------------|
| `lag_threshold` | 5s | Lag that switches the reported mode to best-effort |
| `recovery_threshold` | 1s | Lag that allows return to normal mode |
| `max_flaps_per_minute` | 3 | Maximum mode switches in a minute; one more and the replay stays in best-effort mode for the rest of the log |
| `drain_timeout` | 10s | When the replay ends early (see "Exit status"), how long operations that are already running get to finish before they are abandoned. Operations that have not started their I/O are not started. It has no effect on a replay that runs to the end |
| `max_concurrent` | 1000 | Operations whose I/O may be in progress at the same time. An operation that only waits (for its scheduled time, or for the operations it follows) does not count |
| `max_pending` | 10000 | How many operations the reader may have submitted that have not finished (waiting or running). It bounds memory and is not a concurrency limit; raised to `max_concurrent` if smaller |

The data of a write is generated up to a second before the write is scheduled, so that the time this takes is not part of the write. Up to
1 GiB is kept for it. A write that does not fit generates its data when it is its turn; the write then starts later, and that shows as lag.

## Behavior

1. **Lag Detection**: Each operation measures its lag when its I/O actually starts: the actual
   start minus the scheduled start (recorded start divided by `--speed`). The lag includes any
   time spent waiting for a free place (`max_concurrent`) and for the operations it follows (the
   object order), so a slow target shows as lag however the replay is configured.
2. **Mode Switch**: When the lag exceeds `lag_threshold`, the mode switches to best-effort. The
   mode follows the smallest lag among the last 16 operations that started
   (`DEFAULT_REPLAY_LAG_WINDOW`): operations run in parallel, so a punctual one and a late one
   (for example a read that waited for a slow write) alternate, and one late operation must not
   switch the mode. The replay counts as behind when even the best-placed recent operation was
   late.
3. **Recovery**: When the lag drops below `recovery_threshold`, returns to normal timing
4. **Flap Prevention**: If the mode would switch more than `max_flaps_per_minute` times (default
   3) in a minute, the status stays best-effort for the rest of the log and the replay finishes
   it, still without starting any operation early. It says so once when it happens ("reported as
   best-effort for the rest of the log"), and the summary says "Stayed in best-effort mode for
   the rest of the log".

`max_concurrent` limits the operations whose I/O is in progress. Operations that only wait for
their scheduled time do not use it up; the reader runs ahead of the clock at most `max_pending`
unfinished operations.

## Output Statistics

The replay summary always includes the lag statistics and the time the replay took next to the
time the log spans (first start to last recorded end, start plus duration, divided by `--speed`):

```text
Replay Summary:
  Total operations: 200
  Completed: 200
  Failed: 0
  Skipped: 0
  Replay time: 8.9s vs original 2.0s (445.0%)

Backpressure Statistics:
  Operations started: 200
  Mean lag at start: 112us
  Peak lag: 3.1ms
  Mode transitions: 0
  Time in best-effort mode: 0us
```

The example is a target that takes four times as long as the recording although every operation
started on time (the lag is small): the replay time and the ratio show it at a glance. A ratio
near 100% means the target kept up.

## Exit Status

| Outcome | Exit status | Output |
|---|---|---|
| The replay ran to the end and no operation failed | 0 | the summary |
| Rows the replay does not support (for example `DELETE_PREFIX`) were skipped with `--continue-on-error` | 0 | the summary, `Skipped: N`, a warning for each row |
| `--continue-on-error` and at least one operation failed | non-zero, after the summary | the summary, then "N of M operations failed" |
| The replay ended early: an operation failed without `--continue-on-error`, a row could not be read, or an operation task crashed | non-zero | the summary with `Not attempted: N`, then the reason and "N of M operations in the log were not attempted" |

When a replay ends early, operations that have not started their I/O are not started, operations
that are running get `drain_timeout` to finish (those still running after it are abandoned and
counted as `Abandoned`), and the rest of the log is counted, not replayed. Operations that were
submitted before the failure may already have changed the storage. A script can therefore tell a
complete replay (exit 0) from a partial one.

## Dry-Run Validation

Validate your config before running:

```bash
./target/release/sai3-bench replay \
  --op-log /data/oplogs/trace.tsv.zst \
  --config tests/configs/replay_backpressure.yaml \
  --dry-run

# Output:
# Dry-run mode: Validating replay op-log file...
#   File: /data/oplogs/trace.tsv.zst
#   Checking sort order (first 10,000 lines)...
#   ✓ Op-log is sorted (10000 lines checked)
#   Total operations: 25000
#   Backpressure config: tests/configs/replay_backpressure.yaml
#   ✓ Backpressure config is valid
#       lag_threshold: 5s
#       recovery_threshold: 1s
#       max_flaps_per_minute: 3
#       drain_timeout: 10s
#       max_concurrent: 1000
#       max_pending: 10000
#
# ✓ Dry-run validation complete
```

The values shown are the ones the replay will use. A settings file with a key that is not a
setting is an error, with `--dry-run` as well as in a real run:

```text
Error: Failed to parse the replay settings file: replay.yaml

Caused by:
    unknown key `lag_treshold` under `replay:`; valid keys: lag_threshold, recovery_threshold, max_flaps_per_minute, drain_timeout, max_concurrent, max_pending
```

# 11 Notes and Best Practices

Use resolvable hostnames for agents and include them in --tls-sans when
using TLS. If connecting by IP from the controller, add that IP to
--tls-sans or set --agent-domain to a SAN value.
Keep the private key (agent_key.pem) on the agent host; only the cert
(agent_cert.pem) should be copied to the controller(s).
For repeatable test environments, you can pre-generate and persist the certs
(via --tls-write-ca) and reuse them.
Monitor live stats during execution to catch issues early (low throughput,
high latency, stalled agents).
All latency metrics are reported in microseconds (µs) for precision with
fast operations.

# 12 Running Tests

Unit + integration tests, the full suite:

cargo test --features test-hooks

The feature `test-hooks` lets the tests make chosen storage operations never answer (or answer late) and make the
controller pause, clean up slowly or panic at chosen points. Without it those tests are skipped (shown as ignored), so
the suite is run with it; a release build never has it, and there the hooks' variables are ignored with a warning.
The gRPC integration test starts a local agent, then checks controller
connectivity (plaintext). For full TLS tests between hosts, use the examples in
Sections 3–4.

# 13 Versioning

The agent reports its version on ping:

```text
./sai3bench-ctl --agents node1:7167 ping
# connected to node1:7167 (agent version X.Y.Z)
```

Keep controller/agent binaries from the same source build when testing.

---

## Workload Config Examples

### Simple Single-Node Config

```yaml
target: "file:///tmp/benchmark/"
duration: "60s"
concurrency: 16

prepare:
  ensure_objects:
    - base_uri: "data/"
      count: 1000
      min_size: 1048576
      max_size: 1048576
      fill: random

workload:
  - op: get
    path: "data/*"
    weight: 70
  - op: put
    path: "data/"
    size_spec: 1048576
    weight: 30
```

```bash
sai3-bench run --config my-test.yaml --dry-run
sai3-bench run --config my-test.yaml
```

### Distributed Config

```yaml
target: "file:///shared/benchmark/"
duration: "120s"
concurrency: 32

perf_log:
  enabled: true
  interval: 1s

distributed:
  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: random
  agents:
    - address: "host1:7167"
      id: "agent-1"
    - address: "host2:7167"
      id: "agent-2"

prepare:
  ensure_objects:
    - base_uri: "data/"
      count: 5000
      min_size: 524288
      max_size: 10485760
      fill: random

workload:
  - op: get
    path: "data/*"
    weight: 60
  - op: put
    path: "data/"
    size_spec: 2097152
    weight: 30
  - op: list
    path: "data/"
    weight: 10
```

```bash
# Start agents on test hosts
./target/release/sai3bench-agent --listen 0.0.0.0:7167

# Run from controller
./target/release/sai3bench-ctl run --config distributed-test.yaml
```

---

## Directory Tree Workloads

Test realistic shared filesystem scenarios with configurable directory hierarchies:

```yaml
prepare:
  directory_structure:
    width: 3              # Subdirectories per level
    depth: 2              # Tree depth (2 = 3 + 9 directories)
    files_per_dir: 10     # Files per directory
    distribution: bottom  # "bottom" (leaf only) or "all" (every level)
    dir_mask: "d%d_w%d.dir"

  ensure_objects:
    - base_uri: "file:///tmp/tree-test/"
      count: 0            # Files created by directory_structure above
      size_spec:
        type: uniform
        min: 4096         # 4 KiB
        max: 16384        # 16 KiB
      fill: random
      dedup_factor: 1
      compress_factor: 1
```

> **Fill pattern**: Always use `fill: random` for benchmarks. `zero` triggers storage dedup/compression and produces unrealistic results.

**Key notes**:

- `distribution: bottom` — files only in leaf directories (most realistic for filesystem workloads)
- `distribution: all` — files at every level
- `--dry-run` shows total directory/file counts and data size before execution
- Works with S3, Azure Blob, GCS (implicit directories), and all `file://` paths
- `TreeManifest` ensures collision-free file numbering across distributed agents

```bash
./sai3-bench run --config tree-test.yaml --dry-run
# Output: Total Directories: 12, Total Files: 60, Total Data: 600 KiB

./sai3-bench run --config tree-test.yaml
```

See [tests/configs/directory-tree/README.md](../tests/configs/directory-tree/README.md) for example configs.

---

## Workload Replay

Capture production I/O traces via s3dlio op-logs, then replay against any target with original
timing, accelerated speed, or remapped URIs.

### Capturing with s3dlio — Python

```python
import s3dlio

s3dlio.init_op_log("/tmp/production_trace.tsv.zst")

data = s3dlio.get("s3://bucket/model.bin")
s3dlio.put("s3://bucket/results/output.json", result_bytes)
files = s3dlio.list("s3://bucket/data/")

s3dlio.finalize_op_log()
```

### Capturing with s3dlio — Rust

```rust
use s3dlio::{init_op_logger, store_for_uri, LoggedObjectStore, global_logger};

init_op_logger("production_trace.tsv.zst")?;

let store = store_for_uri("s3://bucket/")?;
let logged_store = LoggedObjectStore::new(Arc::from(store), global_logger().unwrap());

let data = logged_store.get("s3://bucket/file.bin").await?;
```

> **Note**: sai3-bench can also capture op-logs during benchmark runs with `--op-log`, primarily for
> analyzing benchmark I/O patterns rather than capturing production workloads.

### Replaying Captured Traces

```bash
# Replay against test environment with original timing
sai3-bench replay --op-log /tmp/production_trace.tsv.zst --target "az://test-storage/"

# Replay at 5x speed for accelerated load testing
sai3-bench replay --op-log /tmp/production_trace.tsv.zst --speed 5.0
```

### Order of Operations on One Object

By default replay keeps dependent operations in order (`--no-object-order` turns this off).
An operation waits for an earlier operation on the same object **only if the log shows that the
earlier one had ended when the later one started**: the recorded end is the start plus
`duration_ns` (an operation with no duration counts as ended at its start). One of the two must
be a write (PUT or DELETE): reads never wait for reads. Operations that overlapped in the
recording stay concurrent, and so may operations on different objects. A read that followed a
write by 60 ms in the recording therefore never runs before that write has finished, however
slow the target is, and in either mode.

- The object is the destination URI, after `--target` or `--remap`: two recorded names that map
  to one destination are one object.
- An operation waits for every earlier operation it follows, not only for the last write: it may
  have overlapped the last write but not an earlier one.
- An operation that failed counts as finished, so a failure never blocks the operations behind
  it.
- The wait counts as lag (see section 10), so a slow target still shows as slow.
- `LIST` is treated as a read of its URI; it is not matched against the objects below it.

```bash
# Replay without the order: every operation runs at its recorded time
sai3-bench replay --op-log trace.tsv.zst --no-object-order
```

### Backpressure Configuration

When target storage can't sustain the recorded I/O rate:

```yaml
# replay_config.yaml
lag_threshold: 5s        # Report best-effort mode when lag exceeds this
recovery_threshold: 1s   # Switch back when lag drops below this
max_flaps_per_minute: 3  # Report best-effort for good if the mode oscillates too much
max_concurrent: 1000     # Maximum operations whose I/O is in progress
drain_timeout: 10s       # When the replay ends early: time for running operations
```

```bash
sai3-bench replay --op-log trace.tsv.zst --config replay_config.yaml --target "s3://bucket/"
```

### URI Remapping

```yaml
# remap.yaml — 1:1 bucket rename
rules:
  - match:
      bucket: "prod-bucket"
    map_to:
      bucket: "staging-bucket"
      prefix: "migrated/"
```

```bash
sai3-bench replay --op-log trace.tsv.zst --remap remap.yaml --target "s3://staging-bucket/"
```

**Remapping strategies**: 1→1 (rename), 1→N (fanout with `round_robin`/`sticky_key`), N→1 (consolidate), N→M (regex-based cross-cloud).

See [tests/configs/remap_examples.yaml](../tests/configs/remap_examples.yaml) for complete examples.

**Use Cases**: Pre-migration validation, performance regression testing, capacity planning, cross-cloud comparison.

---

## Storage Efficiency Testing

Validate vendor dedup/compression claims with controlled data patterns. Both `dedup_factor` and
`compress_factor` default to `1` (no dedup, no compression) if omitted.

### Default — No Dedup/Compression

```yaml
prepare:
  ensure_objects:
    - base_uri: "s3://bucket/unique-media/"
      count: 500
      size_spec: 10485760   # 10 MB
      fill: random
      # dedup_factor: 1  (default — all blocks unique)
      # compress_factor: 1  (default — incompressible)
```

### 3:1 Deduplication

```yaml
prepare:
  ensure_objects:
    - base_uri: "s3://bucket/vm-snapshots/"
      count: 100
      size_spec: 52428800   # 50 MB
      fill: random
      dedup_factor: 3       # 1/3 blocks unique, 2/3 duplicates
      compress_factor: 1
```

100 files × 50 MB = 5 GB logical → ~1.67 GB unique (3:1 dedup).

### Combined Dedup + Compression

```yaml
prepare:
  ensure_objects:
    - base_uri: "s3://bucket/log-archives/"
      count: 200
      size_spec:
        type: uniform
        min: 5242880    # 5 MB
        max: 52428800   # 50 MB
      fill: random
      dedup_factor: 5   # 5:1 dedup — 1/5 unique
      compress_factor: 2  # 2:1 compression — 50% zeros
```

Avg 28.5 MB × 200 = 5.7 GB logical → ~1.14 GB unique → ~570 MB after compression.

### Ratio Reference

| Setting | Value | Meaning | Storage Impact |
|---------|-------|---------|----------------|
| `dedup_factor: 1` | 1:1 | All unique (default) | No savings |
| `dedup_factor: 3` | 3:1 | 1/3 unique | 67% savings |
| `dedup_factor: 5` | 5:1 | 1/5 unique | 80% savings |
| `compress_factor: 1` | 1:1 | Incompressible (default) | No savings |
| `compress_factor: 2` | 2:1 | 50% zeros | 50% savings |
| `compress_factor: 4` | 4:1 | 75% zeros | 75% savings |

> **Fill pattern**: Always use `fill: random`. `zero` triggers storage dedup/compression and produces unrealistic benchmark results.

---

## Realistic Size Distributions

```yaml
workload:
  - op: put
    path: "data/"
    weight: 100
    size_spec:
      type: lognormal    # many small files, few large (realistic)
      mean: 1048576      # 1 MB
      std_dev: 524288    # 512 KB
      min: 1024          # floor: 1 KB
      max: 10485760      # ceiling: 10 MB
    fill: random
```

**Distribution types**:

- `lognormal` — realistic; requires `mean` and `std_dev`
- `uniform` — even spread between `min` and `max`
- Fixed integer — e.g. `size_spec: 1048576`

Research shows object storage naturally follows lognormal distributions (many small configs/thumbnails, few large videos/backups).

---

## Distributed Testing — Advanced Patterns

### SSH Deployment

```bash
# One-time setup — configure passwordless SSH
sai3bench-ctl ssh-setup --hosts ubuntu@vm1,ubuntu@vm2,ubuntu@vm3

# Run distributed test — agents deploy automatically
sai3bench-ctl run --config distributed-workload.yaml
```

### Per-Agent Overrides

```yaml
distributed:
  agents:
    - address: "vm1.example.com"
      id: "us-west-agent"
      target_override: "s3://us-west-bucket/"
      concurrency_override: 128
      env: { AWS_PROFILE: "benchmark" }
    - address: "vm2.example.com"
      id: "us-east-agent"
      target_override: "s3://us-east-bucket/"

  ssh:
    enabled: true
    key_path: "~/.ssh/sai3bench_id_rsa"

  deployment:
    container_runtime: "docker"    # or "podman"
    image: "sai3bench:latest"
    network_mode: "host"
```

### Scale-Out vs Scale-Up

**Scale-Out** (multiple VMs — maximum bandwidth, fault tolerance):

```yaml
agents:
  - { address: "vm1:7167", id: "agent-1" }
  - { address: "vm2:7167", id: "agent-2" }
  # ... vm3-vm8
```

**Scale-Up** (single large VM — cost optimization, lower latency):

```yaml
agents:
  - { address: "big-vm:7167", id: "c1", listen_port: 7167 }
  - { address: "big-vm:7168", id: "c2", listen_port: 7168 }
  # ... c3-c8
```

Cloud automation scripts: `scripts/gcp_distributed_test.sh`, `scripts/cloud_test_template.sh`, `scripts/local_docker_test.sh`.

---

## I/O Rate Control

```yaml
io_rate:
  iops: 1000
  distribution: exponential   # Poisson arrivals (realistic)
                               # "uniform" — fixed intervals
                               # "deterministic" — precise timing
```

- Per-worker division: target IOPS is automatically split across concurrent workers
- Drift compensation via `tokio::time::Interval` for uniform distribution
- Zero overhead when `io_rate:` is omitted

See [docs/IO_RATE_CONTROL_GUIDE.md](IO_RATE_CONTROL_GUIDE.md) for detailed usage.

## Per-Operation Concurrency

```yaml
concurrency: 32   # global default

workload:
  - op: get
    path: "data/*"
    weight: 70
    concurrency: 64   # more GET workers
  - op: put
    path: "uploads/"
    weight: 30
    concurrency: 8    # fewer PUT workers
```
