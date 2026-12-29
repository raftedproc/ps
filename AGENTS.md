# MariaDB Branching

Standalone Rust CLI `branchctl` for isolated, local MariaDB branches. It uses a newly allocated image file, a loop device, Btrfs subvolumes and separate unprivileged `mariadbd` processes. Offline branching remains the default; explicit `--online` takes a crash-consistent snapshot without restarting the source. It does not implement a MariaDB plugin, embedded server, pageserver or arbitrary-LSN branching.

The development skill is `/git/duckdb-engine/.devin/skills/mariadb-branching/SKILL.md`. Read it before changing storage or lifecycle behavior.

## Build and verification

- `cargo build --locked`
- `cargo test --locked` runs unit and nonprivileged CLI safety tests; live acceptance tests are ignored by default.
- `cargo test --locked --test offline -- --ignored --nocapture` runs the root-only offline Btrfs/MariaDB acceptance test.
- `cargo test --locked --test online -- --ignored --nocapture` runs the root-only online acceptance test with open transactions, concurrent DML/DDL, branch-from-branch, recovery, backup-lock contention and storage-failure cleanup.
- Run live tests sequentially. Each needs `btrfs-progs`, util-linux, a free accessible loop device, at least 2 GiB plus headroom and installed matching MariaDB server/client/bootstrap tools. Tests retain images/logs under `/tmp/mb-it-*` or `/tmp/mb-on-*`, gracefully stop their own servers and unmount their own image. They do not stop system MariaDB.
- `RUSTFLAGS='-D warnings' cargo test --locked` checks compilation without warnings.
- `cargo fmt --check` and `cargo clippy --locked --all-targets -- -D warnings` require the corresponding Rust components. They were absent from the initial environment; do not claim these checks passed unless actually run.

## Runtime contract

The initial environment has MariaDB 13.2.2 at `/usr/sbin/mariadbd`, `/usr/bin/mariadb-install-db` and `/usr/bin/mariadb`. Defaults use existing non-root service account `mysql`. The manager requires root; children drop supplementary groups, GID and UID. Authentication uses Unix sockets, not empty-password accounts or disabled grant checks. A lab is not a security boundary against the service account or a privileged adversary.

`--root` is an explicit new absolute lab path, at most 48 bytes to leave room for Unix sockets. `init --size-mib 2048` preallocates a nonsparse image. Never use an existing image or directory for init. All database files must be internal to the lab; external tablespaces and symlinks are unsupported. Source and clones use the same server/client version.

Commands include `init`, `start NAME`, `stop NAME`, `snapshot NAME --from main [--online]`, `branch create NAME --from main [--online]`, `list`, `status`, `mount` and `unmount`. Runtime files live at `ROOT/run/NAME/`, including `server.sock`, `server.cnf`, `server.err` and bootstrap logs. Storage lives under `ROOT/fs/instances/` and `ROOT/fs/snapshots/`; the image, lock and durable manifest are outside the mount.

Offline capture performs a clean source shutdown, creates and synchronizes a read-only snapshot and restarts the source if previously running. Branch creation then creates and starts a writable clone. This is a full offline pause, not online stop-the-world latency.

Online capture is currently restricted to verified MariaDB 13.2.2 with `innodb_flush_log_at_trx_commit=1`, binary logging disabled, no installed plugins and persistent table engines InnoDB/Aria/MyISAM/CSV. Use one persistent CLI connection for `BACKUP STAGE START; BACKUP STAGE BLOCK_COMMIT;`, snapshot plus Btrfs sync, and `BACKUP STAGE END;`. MariaDB runs the intermediate FLUSH/BLOCK_DDL stages automatically. Do not replace this with one-shot SQL invocations, FTWRL or DISABLE CHECKPOINT. The latter's inspected InnoDB hook is SST-only. Reference: https://mariadb.com/docs/server/reference/sql-statements/administrative-sql-statements/backup-commands/storage-snapshots-and-backup-stage-commands

The backup client disables auto-reconnect, confirms the datadir/lineage marker, uses fresh acknowledgments, and has session lock/statement/idle timeouts of 3/5/15 seconds. Connection loss or an idle period exceeding 15 seconds invalidates the attempt; no snapshot is published ready unless checks before/after the snapshot and the explicit END succeed. The watchdog bounds an abandoned session's idle lifetime, not the duration of arbitrary kernel I/O or every backup stage. Do not claim a fixed maximum source pause. Guard cleanup uses EOF and bounded reaping, then SIGTERM only to its own helper, never forced server termination.

Online snapshots include redo/undo/Aria logs and require ordinary engine crash recovery on first clone startup. They are not clean shutdowns. InnoDB background work and uncommitted transactional DML may continue while commits and DDL are blocked. Tests verify the original PID/start ticks remain unchanged and uncommitted data is rolled back in the clone while the original transaction can later commit in the source. Snapshot metadata records `online`, `lock_wait_ms` and `lock_held_ms`; these are CLI wall-clock diagnostics, not precise server-internal lock timings or a benchmark. Old snapshot records default to offline. A `cloned` instance has not yet completed its first recovery and must be started before it can be used as a snapshot source.

## Safety

Never touch the system MariaDB service, host config, existing disks, unrelated mounts, loops or processes. Never auto-create device nodes, force-kill a server, force-unmount, delete a branch/image, reformat, or roll back storage without specific approval. Failed operations retain resources and report their state. Explicit `mount`/`unmount` retries reconcile recorded loop/mount progress; a failed server startup may be retried after its cause is fixed and no matching server is alive. Interrupted init or cloning still requires manual inspection; do not overwrite manifests to hide failures. Do not install packages/components without approval. Do not add or remove code comments unless requested.

Btrfs snapshots are not backups. Monitor both outer filesystem space and inner Btrfs data/metadata usage. Loop-backed tests establish functionality, not production performance or power-loss durability. Tests must distinguish clean shutdown, process crash recovery and actual host/power failure. Mid-snapshot manager/client failure, END failure, destructive disk exhaustion, power-loss durability and general automatic reconciliation of interrupted setup are not established by the current acceptance tests. Online snapshot errors must release the backup session, preserve failed artifacts and leave the source running; never silently fall back to offline restart.

## Pageserver backend (`--pageserver`, MVP-1 & MVP-2)

- **Binaries**: `Cargo.toml` builds both `branchctl` (`src/main.rs`) and `mdb_pageserver` (`src/pageserver.rs`), sharing the little-endian wire protocol in `src/protocol.rs` and `/git/mdb-13/storage/innobase/include/pageserver_protocol.h`.
- **Patched MariaDB 13.2 (`/git/mdb-13` / `/git/BuildOf_mdb-13`)**:
  - InnoDB hooks live in `storage/innobase/{include/pageserver_protocol.h,include/ps0client.h,os/ps0client.cc,buf/buf0flu.cc,fil/fil0fil.cc,fsp/fsp0file.cc,fsp/fsp0sysspace.cc,log/log0log.cc,mtr/mtr0mtr.cc,os/os0file.cc,read/read0read.cc,srv/srv0srv.cc,srv/srv0start.cc,trx/trx0trx.cc,handler/ha_innodb.cc}`.
  - Startup options: `--innodb-pageserver-socket=<path>`, `--innodb-timeline-id=<u64>`, `--innodb-read-lsn=<u64>`, `--innodb-pageserver-aurora=<0|1>`, `--innodb-pageserver-replica=<0|1>`, `--innodb-pageserver-staged-pages=<ulong>`.
  - Local `.ibd`, `ibdata1`, and `undo*` files are created/extended as `ftruncate` sparse stubs containing only page 0 (`FSP_HDR`, 16 KiB); pages `> 0` are served from and flushed to `mdb_pageserver`.
  - Fast incremental rebuild of patched `mariadbd` in `/git/BuildOf_mdb-13` (without full CMake reconfiguration): compile only modified `.cc` files in `storage/innobase/` using the flags in `/git/BuildOf_mdb-13/storage/innobase/CMakeFiles/innobase.dir/flags.make`, update `libinnobase.a` with `ar r` + `ranlib`, and run `(cd /git/BuildOf_mdb-13/sql && sh CMakeFiles/mariadbd.dir/link.txt)`.
- **MVP-2 features**:
  - `mdb_pageserver` keeps 16-byte `PageSlice` descriptors in memory and reads payloads from `<root>/fs/ps_data/pageserver.wal` via `FileExt::read_exact_at` (`pread`).
  - Modified pages on the same timeline are stored as byte-range deltas (`WAL_REC_PUT_PAGE_DELTA`) when `< 50%` of page size and chain depth `< 8`.
  - InnoDB DDL (`create`, `delete_table`, `rename_table`, `innodb_notify_tabledef_changed`) versions `.frm` schemas in `mdb_pageserver` (`PS_OP_PUT_FRM` / `PS_OP_LIST_FRMS`).
  - `branchctl` supports `--pageserver` on `init`, `--lsn <u64>` on `snapshot` and `branch create` for Point-in-Time branching across DML/DDL, `branchctl compact` (`PS_OP_COMPACT`), and exposes `timeline_id` + `max_lsn` in `branchctl status`.
- **Aurora mode (MVP-3)**:
  - Enabled by default on `--pageserver` (`--innodb-pageserver-aurora=1`): `mtr_t::commit_log` stages physical redo operations (`PS_PHYS_INIT_PAGE`, `PS_PHYS_WRITE`, `PS_PHYS_MEMSET`, `PS_PHYS_MEMMOVE`) and flushes them along with the active `trx_sys` `ReadView` snapshot via `PS_OP_PUT_REDO`, while `fil_space_t::io` performs Virtual Clean Release (`put_page_calls == 0` for dirty buffer pool pages).
  - Online branching on `--pageserver` executes directly against `mdb_pageserver` (`0 ms` lock wait, no `BACKUP STAGE`), and crashed instances or new branches recover in `0 ms` of Redo scan via a 0-byte `ib_logfile0` and Undo rollback (`trx_rollback_active`).
  - `branchctl replica create <NAME> --of <PRIMARY>` launches an Aurora Read Replica (`--read-only=1 --innodb-pageserver-replica=1`) sharing the primary's `timeline_id`, polling page invalidations and `ReadView` updates via `PS_OP_POLL_UPDATES`.
- **Verification**:
  - `export PATH="/root/.cargo/bin:$PATH" && RUSTFLAGS='-D warnings' cargo test --locked`
  - `export PATH="/root/.cargo/bin:$PATH" && cargo test --locked --test pageserver -- --ignored --nocapture`
  - `export PATH="/root/.cargo/bin:$PATH" && cargo test --locked --test aurora -- --ignored --nocapture`

### Commit ACK and profiling notes (2026-12-29)

- `trx_t::commit_in_memory()` in `storage/innobase/trx/trx0trx.cc` must respect `flush_log_later`: the deferred commit is submitted by `trx_flush_log_if_needed()` from `trx_commit_complete_for_mysql()`, rather than doing an additional synchronous Pageserver RPC inside ordered commit.
- `ps_mark_page_dirty()` in `storage/innobase/os/ps0client.cc` retains a buffer fix. `ps_flush_redo_up_to()` takes the page update latch while copying, then releases the fix. This excludes X/SX modifiers without blocking S-latched readers; an unpinned live-frame pointer is not a stable page snapshot.
- Shadow storage is bounded independently of buffer-pool size: for ordinary 16 KiB pages the per-shard limit is 8 MiB, 512 MiB across 64 shards, excluding allocator/map overhead. This is a shadow-cache limit, not a hard process RSS or outgoing-batch limit.
- A failed redo submission is fatal: detached frames and advanced shadow bases cannot safely be discarded while completing pending client operations.
- `PageStore::put_redo()` in `src/pageserver.rs` still acknowledges after `BufWriter::flush()`, **not** `sync_data()`. SQL `innodb_flush_log_at_trx_commit=1` does not give the same host/power-failure guarantee as local InnoDB in this mode.
- Profiles, repeat-level results, ACK delay/error injection and clean-restart validation are documented in `aurora_design/AURORA_OLTP_PROFILE_2026_12_29.md`. The Aurora live test includes SIGKILL; obtain specific approval before running it.
