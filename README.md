# MariaDB Branching

A Rust prototype for local MariaDB branching using Btrfs copy-on-write snapshots and a separate `mariadbd` process for each branch.

A branch starts from a captured database state and accepts independent data and schema changes. Unchanged file extents are shared by the filesystem instead of being physically copied in full at branch creation. Branches do not continue replicating from their parent, and there is no merge operation.

**This is an experimental tool for isolated local environments, not a production backup or multi-tenant service.** Tests currently use small datasets. Measurements on populated 20 GB and 100 GB databases are planned, not completed.

See [the blog post](BLOG_POST.md) for the design, consistency model, measured demonstration and planned larger-data experiments.

## Requirements

| Component | Requirement |
|---|---|
| Operating system | Linux with Btrfs, loop devices, `/proc` and pidfd support |
| Build tools | Rust 1.89 or newer, Cargo and a C linker |
| Filesystem tools | `btrfs-progs` (`btrfs`, `mkfs.btrfs`) and util-linux (`losetup`, `mount`, `umount`, `findmnt`, `blkid`) |
| Database tools | Matching MariaDB server, client and `mariadb-install-db`; online mode currently requires exactly **13.2.2** |
| Service account | An existing non-root account; the default is `mysql` |
| Permissions | Root for the manager and permission to attach loop devices and mount Btrfs; MariaDB and its SQL clients drop privileges to the service account |
| Storage | Space for the preallocated image, at least 256 MiB of outer-filesystem reserve, and additional operating headroom |

The data image contains its own Btrfs filesystem. The host filesystem does not have to be Btrfs, and no existing partition needs to be formatted.

In a container, root alone may not be sufficient: the required mount/device permissions, `/dev/loop-control` and an available `/dev/loopN` device node must be provided by the environment. The utility does not create device nodes or change host configuration automatically.

The MariaDB executables must be root-owned and not writable by group or others. The current defaults are:

```text
/usr/sbin/mariadbd
/usr/bin/mariadb-install-db
/usr/bin/mariadb
```

For online snapshots, the source must have:

- `innodb_flush_log_at_trx_commit=1`;
- binary logging disabled;
- no additional plugins registered in `mysql.plugin`;
- persistent base-table engines limited to InnoDB, Aria, MyISAM and CSV.

The generated configuration uses durable log-flush defaults, disables binary logging, TCP networking, automatic replication startup and the event scheduler. Keep the database within the managed data directory: external tablespaces, symbolic links and nested subvolumes are unsupported.

Installing the default MariaDB package from a distribution does not necessarily provide version 13.2.2. Check the actual server and client versions before using online mode.

## Build

```bash
git clone https://github.com/drrtuy/mdb-branching.git
cd mdb-branching
cargo build --release --locked
cargo test --locked
```

The executable is `target/release/branchctl`. `cargo test` does not run the privileged storage tests unless explicitly requested.

```bash
./target/release/branchctl --help
```

## Quick start

The following Bash examples create a new laboratory database. They do not attach to or clone the system MariaDB data directory.

The examples use `sudo`. If already running as root, omit `sudo` from manager commands and replace `sudo -u mysql` with `runuser -u mysql --` in the SQL helper below.

### 1. Initialize and start the source

Run these commands from the repository root and keep the same shell for the rest of the walkthrough:

```bash
BIN="$(pwd)/target/release/branchctl"
CLIENT=/usr/bin/mariadb
LAB=/var/tmp/mb-demo

sudo "$BIN" --root "$LAB" init --size-mib 4096
sudo "$BIN" --root "$LAB" status
```

**Do not create `$LAB` beforehand.** It must be a new absolute path whose parent exists. The utility refuses to initialize an existing directory or image. Use a short path: the current limit is 48 bytes to leave room for Unix socket names.

`init` allocates a nonsparse **4 GiB** image, formats that new file as Btrfs, attaches and mounts it, initializes the database, and starts `main`. A successful status contains `phase: "ready"` and `running: true` for `main`.

To use different installed binaries or an existing service account, supply the options during initialization instead:

```bash
sudo "$BIN" --root "$LAB" init --size-mib 4096 \
  --server /path/to/mariadbd \
  --install-db /path/to/mariadb-install-db \
  --client /path/to/mariadb \
  --user mysql
```

This is an alternative to the earlier `init`, not a second command for an already initialized lab. If the client path changes, also update `CLIENT`. If the service account changes, update both account names in the SQL helper.

### 2. Connect and create the example data

SQL authentication uses the service account and Unix socket authentication. Passwords are not required for this generated local setup; grant checks remain enabled.

Define a helper that connects to the selected instance:

```bash
sql() {
  local instance="$1"
  shift
  sudo -u mysql "$CLIENT" --no-defaults --protocol=SOCKET \
    --socket="$LAB/run/$instance/server.sock" \
    --user=mysql --table "$@"
}
```

Create the same two-column table used in the blog post:

```bash
sql main <<'SQL'
CREATE DATABASE demo;
CREATE TABLE demo.products (
    id INT PRIMARY KEY,
    price INT
) ENGINE=InnoDB;
INSERT INTO demo.products VALUES (1, 100), (2, 200);
SELECT 'main' AS instance, id, price FROM demo.products ORDER BY id;
SQL
```

Expected output:

```text
+----------+----+-------+
| instance | id | price |
+----------+----+-------+
| main     |  1 |   100 |
| main     |  2 |   200 |
+----------+----+-------+
```

`instance` is a label added by the query, not a stored column.

### 3. Create an online branch

```bash
sudo "$BIN" --root "$LAB" branch create feature-a --from main --online
sudo "$BIN" --root "$LAB" list
```

The source must already be running and ready. The command takes a read-only snapshot, creates a writable clone, and starts `feature-a`. It returns JSON with both instances running.

Online capture uses `BACKUP STAGE START`, `BACKUP STAGE BLOCK_COMMIT` and `BACKUP STAGE END` in one persistent connection. The source is not restarted, but commits and DDL can wait during the snapshot window. InnoDB background work and uncommitted transactional changes may continue. The clone starts from a crash-consistent image and performs ordinary engine recovery.

Without `--online`, the default offline mode cleanly stops the source, takes the snapshot and restarts it if it was previously running. It is not equivalent to a short online backup lock.

### 4. Verify independent changes

Change the branch:

```bash
sql feature-a <<'SQL'
UPDATE demo.products SET price = 777 WHERE id = 1;
INSERT INTO demo.products VALUES (3, 300);
SQL
```

Independently change the parent and inspect its rows:

```bash
sql main <<'SQL'
UPDATE demo.products SET price = 250 WHERE id = 2;
SELECT 'main' AS instance, id, price FROM demo.products ORDER BY id;
SQL
```

```text
+----------+----+-------+
| instance | id | price |
+----------+----+-------+
| main     |  1 |   100 |
| main     |  2 |   250 |
+----------+----+-------+
```

The branch keeps its own values:

```bash
sql feature-a -e "SELECT 'feature-a' AS instance, id, price FROM demo.products ORDER BY id;"
```

```text
+-----------+----+-------+
| instance  | id | price |
+-----------+----+-------+
| feature-a |  1 |   777 |
| feature-a |  2 |   200 |
| feature-a |  3 |   300 |
+-----------+----+-------+
```

### 5. Stop and disconnect the lab

For the two instances created in this walkthrough:

```bash
sudo "$BIN" --root "$LAB" stop feature-a
sudo "$BIN" --root "$LAB" stop main
sudo "$BIN" --root "$LAB" unmount
```

Stop any additional instances you created before unmounting. `unmount` disconnects the filesystem and loop device but retains the image, snapshots, data and logs. It does not delete the lab.

To resume it later:

```bash
sudo "$BIN" --root "$LAB" mount
sudo "$BIN" --root "$LAB" start main
sudo "$BIN" --root "$LAB" start feature-a
```

Do not run `init` again for an existing lab. After reboot or an interrupted operation, inspect the recorded state first; the prototype does not automatically reconcile every possible failure.

## Other operations

These examples assume the lab is mounted and the indicated source is running:

| Operation | Command |
|---|---|
| View state | `sudo "$BIN" --root "$LAB" status` |
| List instances and snapshots | `sudo "$BIN" --root "$LAB" list` |
| Capture a read-only base | `sudo "$BIN" --root "$LAB" snapshot before-change --from main --online` |
| Branch from a branch | `sudo "$BIN" --root "$LAB" branch create experiment --from feature-a --online` |
| Create an offline branch | `sudo "$BIN" --root "$LAB" branch create offline-copy --from main` |

A standalone `snapshot` does not start another server. `branch create --from` selects a managed instance, not the name of a saved snapshot. There is currently no branch-deletion command.

## Layout and diagnostics

```text
LAB/
  disk.img
  state.json
  lock
  run/
    main/
      server.cnf
      server.sock
      server.pid
      server.err
      server-console.log
      bootstrap.log
    feature-a/
      ...
  fs/                              [Btrfs mountpoint]
    instances/
      main/                        [subvolume]
      feature-a/                   [writable subvolume]
    snapshots/
      <snapshot-id>/               [read-only subvolume]
```

Use `status` to inspect phases, PIDs and storage errors. Runtime files such as sockets and PID files are present only when applicable. For startup diagnostics:

```bash
sudo tail -n 60 "$LAB/run/feature-a/server.err"
sudo tail -n 60 "$LAB/run/feature-a/server-console.log"
```

If loop attachment or mounting fails, check the device exposure and privileges of the environment. Do not format an existing device or create arbitrary loop nodes as a workaround. Failed operations preserve resources for inspection; do not delete redo files or edit the manifest to make a failed operation appear successful.

## Tests

Run the normal test suite without creating a database image:

```bash
cargo test --locked
```

For real storage acceptance tests, build the test executables and run them as root. In a root shell:

```bash
cargo test --locked --test offline -- --ignored --nocapture
cargo test --locked --test online -- --ignored --nocapture
```

Alternatively, avoid running Cargo as root by building as your regular user, then executing the resulting test binary as root:

```bash
cargo test --locked --test online --no-run
```

Cargo prints the test executable path. Run that exact executable with `sudo`, passing `--ignored --nocapture`.

Run the live tests sequentially, not concurrently. Each allocates a new 2 GiB image, requires an accessible free loop device and the default MariaDB tools/service account, and retains its image and logs under `/tmp/mb-it-*` or `/tmp/mb-on-*`. The tests gracefully stop their own servers and unmount their own filesystem. They do not use the system MariaDB service.

The live tests cover independent DML/DDL, branch-from-branch, restart persistence, open transactions, concurrent DML/DDL, backup-lock contention, shared extents, and selected startup/storage failures. They do not establish power-loss durability or all interrupted-operation recovery paths.

## Current limitations

- Only newly created, tool-managed local labs are supported; importing an existing production datadir is not implemented.
- Online mode is restricted to MariaDB 13.2.2 and the settings listed above. Other versions have not been established as supported online targets.
- All instances use the same configured service account. They are not isolated from a hostile process running under that account or from root.
- CoW shares unchanged data, but writes and retained snapshots consume additional space. Monitor both outer filesystem capacity and inner Btrfs data/metadata usage.
- The backup helper has lock/statement/idle timeouts of 3/5/15 seconds. An expired or lost session invalidates the attempt. These settings do not guarantee a fixed maximum source pause or bound arbitrary kernel I/O.
- There is no automatic merge, historical-LSN branching, image resizing or general garbage-collection workflow.
- Snapshots are not independent backups, and loop-backed functional tests are not production performance benchmarks.

The blog demonstration recorded 15 ms of backup-stage acquisition, a 150 ms client-measured lock-holding interval, and 1.725 seconds for the complete branch command. Those are observations from one small-data run, not measurements for populated 20 GB or 100 GB databases and not a latency guarantee.
