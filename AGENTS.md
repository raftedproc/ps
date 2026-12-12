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
