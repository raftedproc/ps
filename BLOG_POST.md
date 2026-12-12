# An Experiment in Local MariaDB Branching with Filesystem Copy-on-Write

I decided to try implementing local database branching using the copy-on-write capabilities of a filesystem.

The idea is straightforward: take a consistent snapshot of a MariaDB data directory, create a writable clone, and start a separate MariaDB instance against it. The original instance and the branch should then accept independent changes without requiring a full physical copy of the database at branch creation.

I now have a working prototype built around Btrfs and a small external utility written in Rust. The first functional tests are encouraging, but they use small datasets. My next step is to measure how the same approach behaves with substantially more data, starting with 20 GB and then 100 GB.

This post describes the experiment so far, including what it does not prove.

## Why try this approach?

A separate database copy is useful for testing schema changes, reproducing a problem, or running an experiment without modifying the original data. A conventional physical copy requires reading and writing the database files. A logical export followed by an import adds another set of costs.

I wanted to test whether filesystem snapshots could make these local copies less expensive to create.

This is a narrower problem than building a distributed branching platform. I am not separating compute from storage, introducing a page server, or implementing a new storage engine. I am keeping MariaDB responsible for SQL execution, transactions, and recovery, while asking the filesystem to share unchanged data between instances.

The question is not whether CoW can share blocks. It can. The more interesting question is whether the complete process remains practical once database consistency, recovery, process management, and ongoing writes are included.

## The basic design

The prototype uses the following structure:

```text
Preallocated image file
    |
    +-- Loop device
          |
          +-- Btrfs filesystem
                |
                +-- instances/main
                +-- snapshots/<snapshot-id>    [read-only]
                +-- instances/feature-a        [writable]
```

Each instance data directory is a Btrfs subvolume. A read-only snapshot preserves the source state, and a writable snapshot of that base becomes the branch.

At creation, the source, snapshot, and branch share existing file extents. They do not contain three independent physical copies of all the data. Subsequent writes to shared regions allocate private storage so that one instance does not overwrite the data visible to another.

There is still a cost: snapshot metadata, later CoW writes, and retained old blocks all require space. Cheap creation does not mean that active branches remain free to store.

For the experiment, Btrfs lives inside an ordinary image file rather than on a dedicated partition. This makes it possible to create an isolated test environment without reformatting an existing disk. It still requires permission to configure loop devices and mount the filesystem.

I treat this file-backed setup as a functional test environment, not as evidence of production storage performance.

## One MariaDB process per branch

A branch is a separate `mariadbd` process with its own data directory, Unix socket, PID file, logs, and temporary directory.

I chose separate processes rather than trying to embed another server inside the original MariaDB process. This gives each instance its own buffer pool and transaction state without requiring a new multi-instance API inside MariaDB.

The external utility, `branchctl`, manages the lifecycle. In the current prototype, the manager runs as root for storage operations, while the database processes run under an unprivileged service account. TCP networking is disabled by default, and SQL connections use Unix sockets.

This provides independent database instances, but it is not a security boundary for mutually untrusted tenants. The prototype uses a shared service account and is deliberately limited to local experiments.

## A filesystem snapshot is only part of the problem

I first implemented an offline reference path:

```text
Cleanly stop the source
    -> create a read-only snapshot
    -> restart the source
    -> create and start a writable branch
```

That established the basic storage and process-management behavior. The next step was to create a branch without restarting the source.

For online snapshots, the prototype uses MariaDB's backup-stage commands in one persistent SQL connection:

```sql
BACKUP STAGE START;
BACKUP STAGE BLOCK_COMMIT;
```

While that connection holds the backup stage, the utility creates the Btrfs snapshot and synchronizes the filesystem. It then executes:

```sql
BACKUP STAGE END;
```

MariaDB automatically passes through the intermediate flush and DDL-blocking stages. The commands therefore coordinate nontransactional table flushing, DDL, and commits around the storage snapshot.

This does not stop every InnoDB background operation or every modification inside an uncommitted transaction. The result is a **crash-consistent image**, not a cleanly shut down database. Starting the writable clone requires normal engine recovery, including redo processing and rollback of unfinished transactions.

The full recovery state must be present in the snapshot. The prototype keeps the database files, redo, undo, and Aria logs inside the same subvolume. External tablespaces, symbolic links, and nested subvolumes are not supported by this path.

The connection lifetime is also important. Issuing each backup command through a separate short-lived client would not preserve the required session state. The utility keeps one client connected, disables automatic reconnection, checks the session around snapshot creation, and requires a confirmed release before marking the snapshot ready. A lost session is an error, not permission to continue silently.

## A small demonstration

The following example starts with an initialized test environment and a running `main` instance. The manager command is run as root.

I create a table with two stored columns, `id` and `price`, and insert two rows:

```sql
CREATE DATABASE demo;
CREATE TABLE demo.products (
    id INT PRIMARY KEY,
    price INT
) ENGINE=InnoDB;
INSERT INTO demo.products VALUES (1, 100), (2, 200);

SELECT 'main' AS instance, id, price
FROM demo.products ORDER BY id;
```

The `instance` column in the output is a label added by the `SELECT`, not a stored column. Queries against the branch use `'feature-a'` as that label.

```text
+----------+----+-------+
| instance | id | price |
+----------+----+-------+
| main     |  1 |   100 |
| main     |  2 |   200 |
+----------+----+-------+
```

I create an online branch with:

```bash
branchctl --root /tmp/mb-console-01 \
  branch create feature-a --from main --online
```

In the branch, I change one price and insert another product:

```sql
UPDATE demo.products SET price = 777 WHERE id = 1;
INSERT INTO demo.products VALUES (3, 300);
```

In the parent, I independently change the second price:

```sql
UPDATE demo.products SET price = 250 WHERE id = 2;
```

The resulting data is different in each instance:

```text
Parent main:
+----------+----+-------+
| instance | id | price |
+----------+----+-------+
| main     |  1 |   100 |
| main     |  2 |   250 |
+----------+----+-------+

Branch feature-a:
+-----------+----+-------+
| instance  | id | price |
+-----------+----+-------+
| feature-a |  1 |   777 |
| feature-a |  2 |   200 |
| feature-a |  3 |   300 |
+-----------+----+-------+
```

The parent's PID remained unchanged during branch creation. The branch is also not a replica that continues to follow its parent: it starts from the captured state and then develops independently. There is no automatic merge operation.

## What the initial timings mean

In that small demonstration, the utility reported:

```text
online backup lock wait: 15 ms; held through snapshot/release: 150 ms
```

A separate shell measurement recorded **1.725 seconds** for the complete branch-creation command, including creation of the writable clone, database startup, and readiness checks.

These measurements describe different intervals:

| Measurement | Observed value | What it includes |
|---|---:|---|
| Backup-stage acquisition | 15 ms | Time to obtain the required backup stage after connection setup |
| Measured lock-holding window | 150 ms | Validation, snapshot creation, filesystem synchronization, and session release |
| Complete branch command | 1.725 s | The snapshot workflow, writable clone, server startup, and readiness checks |

The 150 ms value is not a measurement of the snapshot operation alone. It is a client-side interval, not a precise server-internal lock trace.

The test environment used a 2 GiB image, but the database occupied only a small part of it. These results are not measurements for a 2 GiB populated database, and certainly not for a 20 GB or 100 GB database. They show that the workflow functions; they do not establish its scaling behavior.

## What I have checked so far

The tests go beyond comparing two `SELECT` results. They cover:

- Independent data and schema changes in the parent and multiple branches.
- Creating a branch from another branch.
- Restarting a branch and checking that its changes persist.
- Concurrent DML and DDL during online branch creation.
- An open transaction that survives in the source but is rolled back during recovery in the branch. Committing it later changes only the source.
- Backup-lock contention and acquisition timeouts.
- A storage-level snapshot failure followed by successful writes to the still-running source.
- Shared extents reported by Btrfs, rather than assuming that a small apparent copy time proves CoW.

The current online path is restricted to the tested MariaDB 13.2.2 version, with binary logging disabled and `innodb_flush_log_at_trx_commit=1`. It also rejects additional plugins registered in `mysql.plugin` and storage configurations outside its supported scope.

This remains a prototype. The tests do not establish behavior under power loss, disk exhaustion, or a manager failure in the middle of snapshot creation. Snapshots also share the underlying storage with their source, so they are not a substitute for an independent backup.

## The next step: larger datasets

The next part of the experiment is to replace the small functional dataset with populated databases of 20 GB and 100 GB.

I do not expect snapshot creation to behave like copying every byte of those databases. However, that is only one component of branching. The implementation traverses the data directory, filesystem synchronization may take time, and the new server still needs to recover and become ready.

I plan to measure the stages separately:

1. **Backup-stage acquisition:** how existing work and concurrent DDL affect the wait.
2. **The commit-blocking window:** how long the source is affected while the snapshot is prepared and synchronized.
3. **Snapshot and clone operations:** their individual costs, separated from validation and process startup.
4. **Database recovery and SQL readiness:** including different amounts of redo and unfinished transactional work.
5. **The first queries:** because accepting SQL does not mean the branch has a warm buffer pool.
6. **Storage growth and write performance:** how quickly the parent and branches allocate private blocks as their data diverges.

I also want to compare a small number of large tables with a much larger number of small tables, and repeat the experiment with an idle source and an actively written source. Total data size alone may hide the more important variables: file count, extent layout, pending I/O, and recovery work.

Repeated measurements and latency distributions will be more useful than one successful run. I want to understand both the typical cost and the slower cases before making practical claims about this approach.

## Where the experiment stands

So far, I have a local branching prototype that combines Btrfs snapshots, MariaDB's backup stages, and independent database processes. It can create a writable branch without restarting the source, and the initial tests confirm that the instances can change independently.

The remaining question is how useful this becomes as the dataset and write workload grow.

That is what I plan to investigate next. The small demonstration is a starting point, not the conclusion.

## References

- [Btrfs subvolumes and snapshots](https://btrfs.readthedocs.io/en/stable/btrfs-subvolume.html)
- [MariaDB: Storage Snapshots and BACKUP STAGE Statements](https://mariadb.com/docs/server/reference/sql-statements/administrative-sql-statements/backup-commands/storage-snapshots-and-backup-stage-commands)
