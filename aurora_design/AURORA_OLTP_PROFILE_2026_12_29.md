# Aurora OLTP profiling, 2026-12-29

## Scope and success criterion

Starting MariaDB revision: `a86ec6bbf83145150a4f01dbb70d6cd6d36463c1`.
Pageserver source: `bd0cb78`, with unchanged final Rust runtime code.
Measurements were collected before committing the MariaDB working-tree changes.
The validated patch is now committed locally as
`d264282e7a2b4b6f11dfb55ef33a5291718a3fa4`; it has not been pushed.

The target is 2x standard InnoDB flush-at-commit 1 throughput, without
acknowledging a transaction before its Pageserver batch has been acknowledged.
The experiment does not establish equal host/power-loss durability.

Artifacts and executable reproduction tools:
`/git/mdb-13/.devin/aurora-perf-1229/`.
Binaries, scripts, result files, error logs and raw CPU profiles are retained
(approximately 2.3 GiB). After explicit user approval on 2026-12-29, the
30 runtime `data`/`ps`/`tmp` directories of this profiling run were deleted,
freeing 47.29 GiB. The old test databases and their WAL are no longer retained.
The system MariaDB service and unrelated datadirs were not used.

## Workload and measurement

- Standard `/usr/local/share/sysbench/oltp_read_write.lua`.
- Four tables of 250,000 rows, 16 threads, uniform access, seed 1729.
- Prepared statements over Unix sockets; existing client transport defaults
  were retained for every variant.
- MariaDB 13.2.2, 1 GiB buffer pool, 512 MiB redo, flush-at-commit 1,
  O_DIRECT, adaptive hash disabled, binary log and performance schema disabled.
- Final unprofiled series: 30-second warmup, three 30-second measurements.
- The local-InnoDB control uses the patched server with Pageserver disabled.
  Its SQL/optimizer/B-tree implementation is the same as the Aurora build.
- Each measured run stores commands, SHA-256 binary identities, configuration,
  status counters, RSS, TPS, p95 and Pageserver WAL growth.
- Buffer-pool read counters are recorded before/after, not inferred from
  configured memory size. Final measured intervals have no additional reads.
- CPU sampling: perf 7.4-1, `cpu-clock`, 99 Hz, DWARF stacks of 8192 bytes,
  targeting compute and Pageserver together. Samples are on-CPU only and
  cannot quantify mutex/socket wait duration.
- Comparisons of medians use medians of per-run TPS or p95, not a pooled
  percentile. The host is not isolated and measurements show variation.

## Findings and focused changes

### Deferred commit submitted twice

`innobase_commit_ordered_2()` in `storage/innobase/handler/ha_innodb.cc` sets
`trx->flush_log_later=true` before `innobase_commit_low()`. In `a86ec6bbf83`,
`trx_t::commit_in_memory()` nevertheless calls
`ps_commit_and_schedule_ack(commit_lsn, nullptr)` on that path, doing a
synchronous RPC. `trx_commit_complete_for_mysql()` subsequently submits
another operation through `trx_flush_log_if_needed()`.

The fix respects `flush_log_later`. This retains the existing deferred
completion boundary and avoids an RPC in the ordered-commit portion.
It does not add another SQL scheduler or change local InnoDB commit logic.

### Shadow misses amplify WAL

The initial CPU-profiled `a86` run achieved 4671.87 TPS and appended
7,981,744,470 WAL bytes in 20 seconds, about 85 kB per transaction.
Offline WAL inspection found 1,080,662 INIT operations among 1,377,421
physical-redo records across the whole prepared/warmed/measured lab.

The 64 MiB shadow cache is smaller than this workload's pages.
Also, erasing `unordered_map::begin()` is not LRU and does not prefer cold
entries. Increasing the bounded shadow budget substantially reduces
repeated full-page initialization; this is not a lock-contention diagnosis.

The final client uses an 8 MiB nominal budget per shard: 512 MiB across
64 shards for ordinary 16 KiB pages. It remains fixed rather than growing
with the buffer pool. This intentionally increases the previous shadow
budget by 448 MiB. Map/allocator overhead, staging and payload memory are
additional; total RSS and batch size are not hard-bounded by this limit.

### Stable zero-copy staging

The original flusher copied a raw buffer-pool frame pointer without a
buffer fix or a page latch. The final staging entry owns one buffer fix.
The flusher detaches the entry, takes its update latch, copies the frame,
unlocks, publishes the new shadow image, and only then unfixes it. Retaining
the fix through publication prevents eviction followed by a stale cache
read between the copy and shadow replacement. The update latch excludes
X/SX modification while allowing ordinary S-latched readers.

Explicit frame replacement and space deletion release retained fixes.
The staging count is incremented under the same shard mutex as insertion,
so a concurrent drain cannot subtract an entry before it is counted.
The epoch/fast-seen shortcut is removed: every modification participates
in shard bookkeeping.

An exclusive-latch intermediate was slower and is not the final variant.
Only two existing MTR hook arguments and one transaction guard change
outside the Pageserver client/interface.

### Failed shipments must not complete commits

Previously the background caller ignored `DB_IO_ERROR` and decremented
pending operations anyway. Shadow bases had already advanced and staged
frames had been detached. The final sender fails the compute process on
connection failure, rejected redo, or exhausted response retries instead
of returning a successful pending operation.

Fail-stop is deliberate: this does not implement safe online reconnect,
an automatic retry/recovery service, or a transaction rollback after an
in-memory commit.

## Final results

| Variant | Three unprofiled TPS measurements | Median TPS | Median p95, ms |
|---|---|---:|---:|
| Local InnoDB, flush-at-commit 1 (`vanilla-u`) | 3330.66 / 3294.16 / 3627.30 | 3330.66 | 8.67 |
| Final Aurora client (`final`) | 6871.15 / 5561.78 / 4093.16 | 5561.78 | 4.78 |

The observed median ratio is **1.67x**, not 2x. The target of a sustained
2x speedup is **not met** by this final series. The 6871.15 TPS maximum
must not be substituted for the final median.

The preceding update-latch intermediate reached a 6577.95 TPS median
(6296.95 / 6577.95 / 6793.16), about 1.97x this control. A final lifetime
correction retains the buffer fix through shadow publication; this
intermediate's higher median is not attributed to the final binary.
There is insufficient evidence to assign the throughput variation to one
cause. In particular, these runs do not isolate WAL-history, scheduling,
CPU-frequency and storage interference effects.

The control and final binary differ only in Pageserver-client code for
the last lifetime correction; the local-InnoDB path is unchanged.
The series are sequential, not simultaneous measurements on isolated
hardware. Repeated 30-second intervals are not a long steady-state
production benchmark.

Final WAL growth is about **4920 bytes/transaction**, versus about
**85,406 bytes/transaction** in the initial `a86` profile: approximately
17x less WAL per transaction. This does not imply 17x higher TPS.
Final sampled compute RSS peaks at 817,740 KiB in the three throughput
snapshots; this is not a guaranteed RSS ceiling.

All six final/control measured intervals have zero additional buffer-pool
reads. Sysbench reports 37 ignored retryable errors across the three final
runs and 10 in the control. CHECK TABLE passes; this is not a zero-error
workload claim.

The exact final binary is `mariadbd-final`, also installed in
`/git/BuildOf_mdb-13/sql/mariadbd`; identities are in
`final-binaries.sha256`, and the source patch is `optimized.patch`.
The final CPU-profiled run is 3990.12 TPS, p95 5.15 ms. Do not compare it
as an uninstrumented repeat or infer exact profiling overhead from a
separate earlier series.

The final profile has no reported lost samples. `mysql_execute_command()`
accounts for 67.06% inclusive on-CPU samples, `ps_flush_redo_up_to()` for
3.67% inclusive, and `encode_phys_diff_ops()` for 1.16% self samples.
These nested/inclusive and self percentages must not be added. They do
not establish which wait limits throughput; no off-CPU profile was taken.

Key result artifacts:

- `vanilla/1798560206276732872-{0,1,2}.{log,json}`
- `final/1798560401896483248-{0,1,2}.{log,json}`
- `final/1798560586829374149-0.data`
- `final-self-final.txt`, `final-children-final.txt`
- `results.csv`, `summary.json`, and the corresponding `*-meta.json`

## Diagnostic experiments, not final performance claims

| Variant | TPS | Qualification |
|---|---:|---|
| Initial `a86`, CPU-profiled | 4671.87 | One 20-second profile, old 64 MiB shadow |
| Deferred guard only, CPU-profiled | 3963.77 | Different time/lab state; not evidence of a standalone speedup |
| Cache-only intermediate, CPU-profiled | 7027.13 / 7025.09 | Predates stable buffer fixing/latching; not the final result |
| Exclusive-latch intermediate, fresh lab | 5219.11 / 5710.05 / 5727.62 | Unprofiled; superseded by update latch |
| Exclusive latch, reused diagnostic lab | 3714.15 / 4004.24 / 4202.75 | Different accumulated WAL history; do not substitute for a fresh-lab control |
| Experimental Pageserver `sync_data()` | 1759.48 / 1934.15 / 2118.73 | Stronger ACK boundary; not shipped in final runtime changes |

Additional diagnostic runs of the `sync_data()` experiment reached
2809.22 TPS with profiling and 3429.05 TPS with an fdatasync timing
interposer. These are separate runs, not repeat medians.
The interposer recorded 19,000 fdatasync calls consuming 17.36 seconds
in total, with considerable latency variation. It was used only for
diagnosis, never for final performance or correctness runs.

`sync_data()` was restored to the original flush-only runtime behavior
after the experiment; the final Rust source has no runtime change.
This preserves the starting branch's ACK contract, not power-loss safety.
Performance with a stronger durable-storage contract must be measured and
reported separately, not inferred from the faster flush-only results.

## Functional verification and limits

- CMake builds `mariadbd`; `git diff --check` passes.
- `cargo test --locked`: 31 tests pass; live tests are ignored by default.
- The non-crash Pageserver live acceptance test is run separately.
- A Unix-socket proxy holds a real PUT_REDO response for 300 ms. A SQL
  transaction completes its DML before the gate is armed, then sends
  COMMIT and a marker query. No marker arrives before ACK release;
  it arrives after release, in both thread-handling modes.
- The proxy can replace the response status with PS_STATUS_ERROR.
  The compute exits and no success marker arrives in either mode.
  These are disposable, newly created labs, with core dumps disabled.
- Before/after clean restarts, all four tables retain 250,000 rows and
  identical aggregates: SUM(id), SUM(k), SUM(CRC32(c)), SUM(CRC32(pad)).
  CHECK TABLE also passes. These are aggregate checks, not a proof of
  transaction-value equivalence under arbitrary crashes.
- The final version is not tested here with SIGKILL or host/power failure.
  The existing `tests/aurora.rs` performs SIGKILL and needs specific approval.
- No sysctl, CPU governor, host configuration or cryptographic transport
  settings were changed. No packages were installed.
- Binlog/2PC, compressed/encrypted pages, all buffer-pool sizes, sustained
  write-only OOM behavior and arbitrary network-failure recovery are not
  established by this workload. A full MariaDB MTR run is not performed.

One apparent restart corruption was a harness readiness bug: it tested
for a leftover socket path instead of a live Pageserver. Waiting for a
real PING response fixed the harness; the same retained lab then started.
No database files were removed or rewritten as a recovery workaround.

## Reproduction

Use a new label for a new lab; `--data-label` explicitly reuses a retained
lab. Reused labs accumulate page-version history, so do not silently mix
their results with fresh-lab controls. Following the cleanup, old labels
contain diagnostic artifacts only and cannot be reused as live labs.
Create a new label before using `--data-label` in a new experiment.

```sh
cd /git/mdb-13
LAB=.devin/aurora-perf-1229
python3 "$LAB/bench.py" new-aurora --binary "$PWD/$LAB/mariadbd-final" \
  --seconds 30 --repeats 3
python3 "$LAB/bench.py" new-innodb --binary "$PWD/$LAB/mariadbd-final" \
  --vanilla --seconds 30 --repeats 3
python3 "$LAB/bench.py" new-aurora-profile --data-label new-aurora \
  --binary "$PWD/$LAB/mariadbd-final" --profile --seconds 20
python3 "$LAB/bench.py" new-ack-one --ack-test
python3 "$LAB/bench.py" new-ack-pool --ack-test --handling pool-of-threads
python3 "$LAB/bench.py" new-aurora-restart --data-label new-aurora \
  --binary "$PWD/$LAB/mariadbd-final" --restart-check
```

The gate tools are `bench.py` and `wire_proxy.py`. Results and raw profiles
live beneath each data label, keyed by nanosecond timestamp; JSON records
also carry the requested result label. `mariadbd-a86`, `mariadbd-optimized`
(exclusive-latch intermediate), `mariadbd-u` and `mariadbd-final` preserve
exact executables.
