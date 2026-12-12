use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NAMES: [&str; 4] = ["main", "feature-a", "feature-b", "grandchild"];
const ROWS: &str = "SELECT id, label, qty FROM demo.items ORDER BY id";
const INDEXES: &str = "SELECT INDEX_NAME, NON_UNIQUE, SEQ_IN_INDEX, COLUMN_NAME, INDEX_TYPE FROM information_schema.statistics WHERE TABLE_SCHEMA='demo' AND TABLE_NAME='items' ORDER BY INDEX_NAME, SEQ_IN_INDEX";
const BASELINE: &str = "1\tbaseline-one\t10\n2\tbaseline-two\t20\n3\tbaseline-three\t30";

fn command(executable: impl AsRef<Path>) -> Command {
    let mut command = Command::new(executable.as_ref());
    command
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null());
    command
}

fn checked(output: Output, operation: &str) -> Result<String> {
    ensure!(
        output.status.success(),
        "{operation} failed ({}): stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct Lab {
    root: PathBuf,
    cleaned: bool,
}

impl Lab {
    fn cli(&self, args: &[&str]) -> Result<Output> {
        command(env!("CARGO_BIN_EXE_branchctl"))
            .arg("--root")
            .arg(&self.root)
            .args(args)
            .output()
            .with_context(|| format!("branchctl {args:?}; artifacts: {}", self.root.display()))
    }

    fn ok(&self, args: &[&str]) -> Result<Value> {
        let text = checked(self.cli(args)?, &format!("branchctl {args:?}"))?;
        serde_json::from_str(&text).context("CLI did not return JSON")
    }

    fn state(&self) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(self.root.join("state.json"))?)?)
    }

    fn sql_command(&self, name: &str, query: &str) -> Result<Command> {
        let state = self.state()?;
        let uid = u32::try_from(state["identity"]["uid"].as_u64().context("missing UID")?)?;
        let gid = u32::try_from(state["identity"]["gid"].as_u64().context("missing GID")?)?;
        ensure!(state["identity"]["user"] == "mysql" && uid != 0 && gid != 0);
        let mut client = command("/usr/bin/mariadb");
        client
            .args(["--no-defaults", "--protocol=SOCKET"])
            .arg(format!("--socket={}/run/{name}/server.sock", self.root.display()))
            .args([
                "--user=mysql", "--batch", "--raw", "--skip-column-names",
                "--skip-reconnect", "--connect-timeout=5", "-e", query,
            ]);
        unsafe {
            client.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setgid(gid) != 0
                    || libc::setuid(uid) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(client)
    }

    fn sql(&self, name: &str, query: &str) -> Result<String> {
        checked(self.sql_command(name, query)?.output()?, &format!("SQL on {name}: {query}"))
    }

    fn assert_isolated(&self, name: &str) -> Result<()> {
        let state = self.state()?;
        let status = self.ok(&["status"])?;
        let instance = &status["instances"][name];
        ensure!(instance["phase"] == "ready" && instance["running"] == true, "{name}: {instance}");
        ensure!(status["storage_error"].is_null());
        let datadir = self.root.join("fs/instances").join(name);
        let socket = self.root.join("run").join(name).join("server.sock");
        ensure!(instance["datadir"].as_str() == datadir.to_str());
        ensure!(instance["socket"].as_str() == socket.to_str());
        ensure!(socket.exists());
        ensure!(fs::canonicalize(self.sql(name, "SELECT @@datadir")?)? == datadir);
        ensure!(self.sql(name, "SELECT @@socket")? == socket.to_string_lossy());
        ensure!(self.sql(name, "SELECT @@skip_networking")? == "1");
        let config = fs::read_to_string(self.root.join("run").join(name).join("server.cnf"))?;
        ensure!(config.lines().any(|line| line == "skip-networking"));
        ensure!(
            self.sql(name, "SELECT id FROM branchctl_meta.identity")?
                == state["instances"][name]["marker"].as_str().context("missing marker")?
        );
        let pid = instance["pid"].as_u64().context("missing server PID")?;
        let proc_status = fs::read_to_string(format!("/proc/{pid}/status"))?;
        for (field, expected) in [("Uid:", "uid"), ("Gid:", "gid")] {
            let ids: Vec<u64> = proc_status.lines()
                .find(|line| line.starts_with(field)).context("missing process identity")?
                .split_whitespace().skip(1).map(str::parse).collect::<std::result::Result<_, _>>()?;
            let expected = state["identity"][expected].as_u64().context("missing service identity")?;
            ensure!(expected != 0 && ids.len() == 4 && ids.iter().all(|id| *id == expected), "root or unexpected identity for {name}: {ids:?}");
        }
        Ok(())
    }

    fn reject_unchanged(&self, args: &[&str]) -> Result<()> {
        let before = fs::read(self.root.join("state.json"))?;
        let rows = self.sql("main", ROWS)?;
        let pid = self.ok(&["status"])?["instances"]["main"]["pid"].clone();
        let output = self.cli(args)?;
        ensure!(!output.status.success(), "unexpected success: {args:?}");
        ensure!(before == fs::read(self.root.join("state.json"))?, "rejected operation changed state");
        ensure!(self.sql("main", ROWS)? == rows, "rejected operation changed source data");
        ensure!(self.ok(&["status"])?["instances"]["main"]["pid"] == pid, "rejected operation restarted source");
        ensure!(self.sql("main", "SELECT 42")? == "42");
        Ok(())
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        eprintln!("Offline acceptance artifacts retained at {}", self.root.display());
        if self.cleaned || !self.root.join("state.json").exists() {
            return;
        }
        if let Ok(state) = self.state() {
            for name in NAMES.into_iter().rev() {
                if state["instances"].get(name).is_some() {
                    match self.cli(&["stop", name]).and_then(|output| checked(output, "cleanup stop")) {
                        Ok(_) => (),
                        Err(error) => eprintln!("Graceful cleanup stop {name}: {error:#}"),
                    }
                }
            }
        }
        if let Err(error) = self.cli(&["unmount"]).and_then(|output| checked(output, "cleanup unmount")) {
            eprintln!("Graceful cleanup unmount: {error:#}; inspect retained resources manually");
        }
    }
}

#[test]
#[ignore = "requires root, Btrfs tools, free /dev/loop device and 2 GiB image"]
fn offline_acceptance() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "run explicitly as root on a Btrfs-capable host");
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros();
    let root = PathBuf::from(format!("/tmp/mb-it-{}-{timestamp}", std::process::id()));
    ensure!(!root.exists() && root.as_os_str().len() <= 48);
    let mut lab = Lab { root, cleaned: false };
    eprintln!("Offline acceptance lab: {}", lab.root.display());
    let init = lab.ok(&["init", "--size-mib", "2048"])?;
    ensure!(init["phase"] == "ready" && init["instances"].as_object().context("instances")?.len() == 1);
    let state = lab.state()?;
    ensure!(state["format"] == 1 && state["phase"] == "ready");
    ensure!(state["root"].as_str() == lab.root.to_str());
    ensure!(state["loop_device"].as_str().context("loop device")?.starts_with("/dev/loop"));
    ensure!(fs::metadata(lab.root.join("disk.img"))?.len() == 2048 * 1024 * 1024);
    lab.assert_isolated("main")?;
    ensure!(lab.sql("main", "SELECT COUNT(*) FROM mysql.user")?.parse::<u64>()? > 0);
    ensure!(lab.sql("main", "SELECT COUNT(*) FROM mysql.plugin")? == "0");
    lab.sql("main", "CREATE DATABASE demo; CREATE TABLE demo.items (id INT PRIMARY KEY, label VARCHAR(64) NOT NULL, qty INT NOT NULL, UNIQUE KEY label_unique(label), KEY qty_idx(qty)) ENGINE=InnoDB; INSERT INTO demo.items VALUES (1,'baseline-one',10),(2,'baseline-two',20),(3,'baseline-three',30)")?;
    let schema = lab.sql("main", "SHOW CREATE TABLE demo.items")?;
    let indexes = lab.sql("main", INDEXES)?;
    ensure!(indexes.contains("label_unique") && indexes.contains("qty_idx") && indexes.contains("PRIMARY"));

    let mut transaction = lab.sql_command("main", "BEGIN; INSERT INTO demo.items VALUES (900001,'uncommitted-offline',900001); SELECT SLEEP(30)")?
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let active = lab.sql("main", "SELECT COUNT(*) FROM information_schema.innodb_trx t JOIN information_schema.processlist p ON t.trx_mysql_thread_id=p.ID WHERE t.trx_rows_modified > 0 AND p.INFO LIKE 'SELECT SLEEP(30)%'")?;
        if active == "1" {
            break;
        }
        ensure!(transaction.try_wait()?.is_none(), "transaction client exited before the open transaction was observed");
        ensure!(Instant::now() < deadline, "did not observe the uncommitted sleeping transaction");
        thread::sleep(Duration::from_millis(100));
    }
    ensure!(lab.sql("main", "SELECT COUNT(*) FROM demo.items WHERE id=900001")? == "0");
    lab.ok(&["branch", "create", "feature-a", "--from", "main"])?;
    let output = transaction.wait_with_output()?;
    ensure!(!output.status.success(), "offline source shutdown did not abort the transaction client");
    ensure!(lab.sql("main", ROWS)? == BASELINE);
    lab.ok(&["branch", "create", "feature-b", "--from", "main"])?;
    for name in &NAMES[..3] {
        lab.assert_isolated(name)?;
        ensure!(lab.sql(name, ROWS)? == BASELINE, "baseline/rollback mismatch: {name}");
        ensure!(lab.sql(name, "SHOW CREATE TABLE demo.items")? == schema, "schema mismatch: {name}");
        ensure!(lab.sql(name, INDEXES)? == indexes, "index mismatch: {name}");
    }
    for (name, id, label) in [("main", 10, "parent"), ("feature-a", 11, "feature-a"), ("feature-b", 12, "feature-b")] {
        lab.sql(name, &format!("UPDATE demo.items SET label='{label}-one',qty={id} WHERE id=1; DELETE FROM demo.items WHERE id=2; INSERT INTO demo.items VALUES ({id},'{label}-only',{id}); CREATE TABLE demo.{}_only (id INT PRIMARY KEY) ENGINE=InnoDB; INSERT INTO demo.{}_only VALUES ({id})", label.replace('-', "_"), label.replace('-', "_")))?;
    }
    let expected = [
        ("main", "1\tparent-one\t10\n3\tbaseline-three\t30\n10\tparent-only\t10", "items\nparent_only"),
        ("feature-a", "1\tfeature-a-one\t11\n3\tbaseline-three\t30\n11\tfeature-a-only\t11", "feature_a_only\nitems"),
        ("feature-b", "1\tfeature-b-one\t12\n3\tbaseline-three\t30\n12\tfeature-b-only\t12", "feature_b_only\nitems"),
    ];
    for (name, rows, tables) in expected {
        ensure!(lab.sql(name, ROWS)? == rows, "cross-branch row contamination: {name}");
        ensure!(lab.sql(name, "SHOW TABLES FROM demo")? == tables, "cross-branch DDL contamination: {name}");
    }
    for (name, table, id) in [("main", "parent_only", "10"), ("feature-a", "feature_a_only", "11"), ("feature-b", "feature_b_only", "12")] {
        ensure!(lab.sql(name, &format!("SELECT id FROM demo.{table}"))? == id);
    }
    lab.ok(&["stop", "feature-a"])?;
    let stopped = lab.ok(&["status"])?;
    ensure!(stopped["instances"]["feature-a"]["phase"] == "stopped");
    ensure!(stopped["instances"]["feature-a"]["running"] == false);
    lab.ok(&["start", "feature-a"])?;
    lab.assert_isolated("feature-a")?;
    ensure!(lab.sql("feature-a", ROWS)? == expected[1].1);
    ensure!(lab.sql("feature-a", "SELECT id FROM demo.feature_a_only")? == "11");
    lab.ok(&["branch", "create", "grandchild", "--from", "feature-a"])?;
    lab.assert_isolated("grandchild")?;
    ensure!(lab.sql("grandchild", ROWS)? == expected[1].1);
    ensure!(lab.sql("grandchild", "SHOW TABLES FROM demo")? == expected[1].2);
    ensure!(lab.sql("grandchild", "SELECT id FROM demo.feature_a_only")? == "11");
    lab.sql("grandchild", "INSERT INTO demo.items VALUES (13,'grandchild-only',13); CREATE TABLE demo.grandchild_only (id INT PRIMARY KEY) ENGINE=InnoDB")?;
    for (name, rows, tables) in expected {
        ensure!(lab.sql(name, ROWS)? == rows);
        ensure!(lab.sql(name, "SHOW TABLES FROM demo")? == tables);
    }

    lab.ok(&["stop", "feature-b"])?;
    let ibdata = lab.root.join("fs/instances/feature-b/ibdata1");
    let original_permissions = fs::metadata(&ibdata)?.permissions();
    fs::set_permissions(&ibdata, fs::Permissions::from_mode(0))?;
    let failed_start = lab.cli(&["start", "feature-b"]);
    fs::set_permissions(&ibdata, original_permissions)?;
    ensure!(!failed_start?.status.success(), "startup unexpectedly succeeded with inaccessible ibdata1");
    lab.ok(&["start", "feature-b"])?;
    lab.assert_isolated("feature-b")?;
    ensure!(lab.sql("feature-b", ROWS)? == expected[2].1);

    lab.reject_unchanged(&["branch", "create", "../escape", "--from", "main"])?;
    lab.reject_unchanged(&["branch", "create", "feature-a", "--from", "main"])?;
    let link = lab.root.join("fs/instances/main/unsupported-link");
    symlink(lab.root.join("state.json"), &link)?;
    let rejected_link = lab.reject_unchanged(&["snapshot", "unsafe-source", "--from", "main"]);
    fs::remove_file(link)?;
    rejected_link?;
    let lock = OpenOptions::new().read(true).write(true).open(lab.root.join("lock"))?;
    lock.try_lock().context("acquire concurrent-manager test lock")?;
    let locked = lab.cli(&["status"])?;
    ensure!(!locked.status.success(), "manager ignored an exclusive lock");
    ensure!(String::from_utf8_lossy(&locked.stderr).contains("lab is busy"), "unexpected lock rejection: {}", String::from_utf8_lossy(&locked.stderr));
    drop(lock);
    let listed = lab.ok(&["list"])?;
    ensure!(listed["instances"].as_object().context("list instances")?.len() == NAMES.len());
    for name in NAMES {
        lab.assert_isolated(name)?;
    }
    for (name, rows, _) in expected {
        ensure!(lab.sql(name, ROWS)? == rows);
    }

    lab.ok(&["stop", "main"])?;
    lab.ok(&["snapshot", "acceptance-ro", "--from", "main"])?;
    let snapshot = lab.root.join("fs/snapshots/acceptance-ro");
    let property = checked(command("/usr/bin/btrfs").args(["property", "get", "-ts"]).arg(&snapshot).arg("ro").output()?, "snapshot read-only property")?;
    ensure!(property == "ro=true", "snapshot is writable: {property}");
    let snapshot_state = lab.state()?;
    ensure!(snapshot_state["snapshots"]["acceptance-ro"]["phase"] == "ready");
    ensure!(snapshot_state["snapshots"]["acceptance-ro"]["source"] == "main");
    ensure!(snapshot_state["instances"]["main"]["phase"] == "stopped");
    let mut shared = false;
    for file in ["demo/items.ibd", "ibdata1"] {
        let path = snapshot.join(file);
        ensure!(path.is_file(), "missing snapshot file: {}", path.display());
        let usage = checked(command("/usr/bin/btrfs").args(["filesystem", "du", "-s", "--raw"]).arg(&path).output()?, "Btrfs shared extents")?;
        eprintln!("{usage}");
        let columns: Vec<_> = usage.lines().last().context("missing Btrfs du row")?.split_whitespace().collect();
        ensure!(columns.len() >= 4, "unexpected Btrfs du output: {usage}");
        let total = columns[0].parse::<u64>().context("Btrfs total bytes")?;
        let set_shared = columns[2].parse::<u64>().context("Btrfs set-shared bytes")?;
        shared |= total > 0 && set_shared > 0;
    }
    ensure!(shared, "no nonzero Btrfs shared extents found in snapshot files");
    for name in NAMES {
        lab.ok(&["stop", name])?;
    }
    let stopped = lab.ok(&["status"])?;
    for name in NAMES {
        ensure!(stopped["instances"][name]["phase"] == "stopped");
        ensure!(stopped["instances"][name]["running"] == false);
        ensure!(!lab.root.join("run").join(name).join("server.sock").exists());
    }
    let held_mount = std::fs::File::open(lab.root.join("fs"))?;
    let busy_unmount = lab.cli(&["unmount"]);
    drop(held_mount);
    ensure!(!busy_unmount?.status.success(), "unmount ignored an open mount reference");
    ensure!(lab.state()?["phase"] == "unmounting");
    let unmounted = lab.ok(&["unmount"])?;
    ensure!(unmounted["phase"] == "unmounted");
    ensure!(lab.state()?["phase"] == "unmounted");
    ensure!(lab.root.join("disk.img").is_file());
    let loop_device = state["loop_device"].as_str().context("recorded loop device")?;
    let loop_name = Path::new(loop_device).file_name().context("loop device name")?;
    let backing_file = Path::new("/sys/class/block").join(loop_name).join("loop/backing_file");
    if backing_file.exists() {
        ensure!(fs::read_to_string(backing_file)?.trim().is_empty(), "loop device remains attached");
    }
    ensure!(fs::read_dir(lab.root.join("fs"))?.next().is_none(), "filesystem still mounted or mountpoint not empty");
    let mount_obstacle = lab.root.join("fs/obstacle");
    fs::write(&mount_obstacle, b"owned test obstacle")?;
    let failed_mount = lab.cli(&["mount"]);
    fs::remove_file(&mount_obstacle)?;
    ensure!(!failed_mount?.status.success(), "mount accepted a nonempty mountpoint");
    ensure!(lab.state()?["phase"] == "mounting");
    lab.ok(&["mount"])?;
    lab.ok(&["start", "main"])?;
    lab.assert_isolated("main")?;
    ensure!(lab.sql("main", ROWS)? == expected[0].1, "data changed after image remount");
    lab.ok(&["stop", "main"])?;
    let final_state = lab.ok(&["unmount"])?;
    ensure!(final_state["phase"] == "unmounted" && final_state["loop_device"].is_null());
    lab.cleaned = true;
    Ok(())
}
