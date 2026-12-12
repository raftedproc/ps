use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NAMES: [&str; 4] = ["main", "a", "b", "grandchild"];
const ROWS: &str = "SELECT id,label,qty FROM demo.items ORDER BY id";
const BASELINE: &str = "1\tbaseline-one\t10\n2\tbaseline-two\t20\n3\tbaseline-three\t30";
const INDEXES: &str = "SELECT INDEX_NAME,NON_UNIQUE,SEQ_IN_INDEX,COLUMN_NAME,INDEX_TYPE FROM information_schema.statistics WHERE TABLE_SCHEMA='demo' AND TABLE_NAME='items' ORDER BY INDEX_NAME,SEQ_IN_INDEX";

fn command(executable: impl AsRef<Path>) -> Command {
    let mut cmd = Command::new(executable.as_ref());
    cmd.env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null());
    cmd
}

fn checked(output: Output, operation: &str) -> Result<String> {
    ensure!(output.status.success(), "{operation} failed ({}): stdout={} stderr={}",
        output.status, String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct Client {
    child: Child,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Client {
    fn spawn(cmd: &mut Command) -> Result<Self> {
        let client = Self {
            child: cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        for fd in [client.child.stdout.as_ref().context("stdout")?.as_raw_fd(),
            client.child.stderr.as_ref().context("stderr")?.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            ensure!(flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0,
                "nonblocking client pipe: {}", std::io::Error::last_os_error());
        }
        Ok(client)
    }

    fn send(&mut self, sql: &str) -> Result<()> {
        let input = self.child.stdin.as_mut().context("client stdin closed")?;
        input.write_all(sql.as_bytes())?;
        input.write_all(b"\n")?;
        input.flush()?;
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        fn read(pipe: &mut impl Read, bytes: &mut Vec<u8>) -> Result<()> {
            let mut buffer = [0u8; 4096];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => return Ok(()),
                    Ok(n) => bytes.extend_from_slice(&buffer[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        read(self.child.stdout.as_mut().context("stdout")?, &mut self.stdout)?;
        read(self.child.stderr.as_mut().context("stderr")?, &mut self.stderr)
    }

    fn ack(&mut self, marker: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.drain()?;
            if String::from_utf8_lossy(&self.stdout).lines().any(|line| line == marker) {
                return Ok(());
            }
            ensure!(self.child.try_wait()?.is_none(), "client exited before {marker}: stdout={} stderr={}",
                String::from_utf8_lossy(&self.stdout), String::from_utf8_lossy(&self.stderr));
            ensure!(Instant::now() < deadline, "client acknowledgement timed out: {marker}; stderr={}", String::from_utf8_lossy(&self.stderr));
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(&mut self, seconds: u64) -> Result<Output> {
        self.child.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            self.drain()?;
            if let Some(status) = self.child.try_wait()? {
                self.drain()?;
                return Ok(Output { status, stdout: std::mem::take(&mut self.stdout), stderr: std::mem::take(&mut self.stderr) });
            }
            ensure!(Instant::now() < deadline, "client {} timed out; stdout={} stderr={}",
                self.child.id(), String::from_utf8_lossy(&self.stdout), String::from_utf8_lossy(&self.stderr));
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.child.stdin.take();
        if let Err(error) = self.finish(30) {
            eprintln!("Client cleanup without signals: {error:#}; inspect owned PID {}", self.child.id());
        }
    }
}

struct Lab {
    root: PathBuf,
    cleaned: bool,
}

impl Lab {
    fn cli(&self, args: &[&str]) -> Result<Output> {
        self.cli_timeout(args, 120)
    }

    fn cli_timeout(&self, args: &[&str], seconds: u64) -> Result<Output> {
        let mut cmd = command(env!("CARGO_BIN_EXE_branchctl"));
        cmd.arg("--root").arg(&self.root).args(args);
        Client::spawn(&mut cmd)?.finish(seconds)
            .with_context(|| format!("branchctl {args:?}; artifacts: {}", self.root.display()))
    }

    fn ok(&self, args: &[&str]) -> Result<Value> {
        serde_json::from_str(&checked(self.cli(args)?, &format!("branchctl {args:?}"))?)
            .context("CLI did not return JSON")
    }

    fn state(&self) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(self.root.join("state.json"))?)?)
    }

    fn sql_command(&self, name: &str) -> Result<Command> {
        let state = self.state()?;
        let uid = u32::try_from(state["identity"]["uid"].as_u64().context("missing UID")?)?;
        let gid = u32::try_from(state["identity"]["gid"].as_u64().context("missing GID")?)?;
        let user = state["identity"]["user"].as_str().context("missing service user")?;
        ensure!(uid != 0 && gid != 0);
        let mut cmd = command("/usr/bin/mariadb");
        cmd.args(["--no-defaults", "--protocol=SOCKET"])
            .arg(format!("--socket={}/run/{name}/server.sock", self.root.display()))
            .arg(format!("--user={user}"))
            .args(["--batch", "--raw", "--unbuffered", "--skip-column-names", "--skip-reconnect", "--connect-timeout=5"]);
        unsafe {
            cmd.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(cmd)
    }

    fn sql(&self, name: &str, query: &str) -> Result<String> {
        let mut cmd = self.sql_command(name)?;
        cmd.args(["-e", &format!("SET SESSION max_statement_time=8; {query}")]);
        checked(Client::spawn(&mut cmd)?.finish(20)?, &format!("SQL on {name}: {query}"))
    }

    fn session(&self, name: &str) -> Result<Client> {
        let mut cmd = self.sql_command(name)?;
        cmd.stdin(Stdio::piped());
        let mut client = Client::spawn(&mut cmd)?;
        client.send("SET SESSION max_statement_time=8, wait_timeout=120;")?;
        Ok(client)
    }

    fn process(&self, name: &str) -> Result<Value> {
        let process = self.state()?["instances"][name]["process"].clone();
        ensure!(process["pid"].as_u64().is_some() && process["start_ticks"].as_u64().is_some(), "missing process identity: {process}");
        Ok(process)
    }

    fn unchanged(&self, name: &str, original: &Value) -> Result<()> {
        ensure!(self.process(name)? == *original, "{name} PID/start_ticks changed");
        let pid = original["pid"].as_u64().context("PID")?;
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let fields: Vec<_> = stat.rsplit_once(") ").context("process stat")?.1.split_whitespace().collect();
        ensure!(fields[0] != "Z" && fields[0] != "X");
        ensure!(fields[19].parse::<u64>()? == original["start_ticks"].as_u64().context("start_ticks")?);
        let status = self.ok(&["status"])?;
        ensure!(status["instances"][name]["running"] == true && status["storage_error"].is_null());
        Ok(())
    }

    fn usable(&self, name: &str, schema: &str, indexes: &str) -> Result<()> {
        ensure!(self.sql(name, "SHOW CREATE TABLE demo.items")? == schema, "schema mismatch: {name}");
        ensure!(self.sql(name, INDEXES)? == indexes, "indexes mismatch: {name}");
        ensure!(self.sql(name, "SELECT id,label FROM demo.aria_rows ORDER BY id")? == "1\taria-baseline");
        ensure!(self.sql(name, "SELECT SUM(balance),COUNT(*) FROM demo.accounts")? == "200\t2", "torn transaction: {name}");
        let datadir = self.root.join("fs/instances").join(name);
        ensure!(fs::canonicalize(self.sql(name, "SELECT @@datadir")?)? == datadir);
        ensure!(self.sql(name, "SELECT @@skip_networking")? == "1");
        Ok(())
    }

    fn not_ready(&self, name: &str) -> Result<()> {
        ensure!(self.state()?["snapshots"][name]["phase"] != "ready", "failed snapshot published ready: {name}");
        ensure!(!self.root.join("fs/snapshots").join(name).exists(), "failed snapshot has a physical destination: {name}");
        Ok(())
    }

    fn writable(&self, id: u32) -> Result<()> {
        let started = Instant::now();
        self.sql("main", &format!("BEGIN; INSERT INTO demo.items VALUES ({id},'write-probe-{id}',{id}); COMMIT"))?;
        ensure!(started.elapsed() < Duration::from_secs(8), "source write remained blocked after online operation");
        Ok(())
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        eprintln!("Online acceptance artifacts retained at {}", self.root.display());
        if self.cleaned || !self.root.join("state.json").exists() {
            return;
        }
        if let Ok(state) = self.state() {
            for name in NAMES.into_iter().rev() {
                if state["instances"].get(name).is_some() {
                    if let Err(error) = self.cli(&["stop", name]).and_then(|out| checked(out, "cleanup stop")) {
                        eprintln!("Graceful cleanup stop {name}: {error:#}");
                    }
                }
            }
        }
        if let Err(error) = self.cli(&["unmount"]).and_then(|out| checked(out, "cleanup unmount")) {
            eprintln!("Graceful cleanup unmount: {error:#}; inspect retained resources manually");
        }
    }
}

#[test]
#[ignore = "requires root, Btrfs tools, free /dev/loop device and 2 GiB image"]
fn online_acceptance() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "run explicitly as root on a Btrfs-capable host");
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros();
    let root = PathBuf::from(format!("/tmp/mb-on-{}-{timestamp}", std::process::id()));
    ensure!(!root.exists() && root.as_os_str().len() <= 48);
    let mut lab = Lab { root, cleaned: false };
    eprintln!("Online crash-consistent snapshot acceptance lab: {}; no power-loss or SIGKILL coverage", lab.root.display());
    lab.ok(&["init", "--size-mib", "2048"])?;
    let initial_state = lab.state()?;
    ensure!(initial_state["phase"] == "ready" && initial_state["root"].as_str() == lab.root.to_str());
    ensure!(initial_state["loop_device"].as_str().context("loop device")?.starts_with("/dev/loop"));
    ensure!(fs::metadata(lab.root.join("disk.img"))?.len() == 2048 * 1024 * 1024);
    ensure!(lab.sql("main", "SELECT VERSION()")?.starts_with("13.2.2"));
    let main_process = lab.process("main")?;
    lab.sql("main", "CREATE DATABASE demo; CREATE TABLE demo.items (id INT PRIMARY KEY, label VARCHAR(64) NOT NULL, qty INT NOT NULL, UNIQUE KEY label_unique(label), KEY qty_idx(qty)) ENGINE=InnoDB; INSERT INTO demo.items VALUES (1,'baseline-one',10),(2,'baseline-two',20),(3,'baseline-three',30); CREATE TABLE demo.accounts (id INT PRIMARY KEY,balance INT NOT NULL) ENGINE=InnoDB; INSERT INTO demo.accounts VALUES (1,100),(2,100); CREATE TABLE demo.aria_rows (id INT PRIMARY KEY,label VARCHAR(64),KEY label_idx(label)) ENGINE=Aria; INSERT INTO demo.aria_rows VALUES (1,'aria-baseline')")?;
    let schema = lab.sql("main", "SHOW CREATE TABLE demo.items")?;
    let indexes = lab.sql("main", INDEXES)?;
    ensure!(indexes.contains("PRIMARY") && indexes.contains("label_unique") && indexes.contains("qty_idx"));

    let mut transaction = lab.session("main")?;
    transaction.send("BEGIN; INSERT INTO demo.items VALUES (900001,'uncommitted-online',900001); SELECT 'online-open-transaction-ack-900001';")?;
    transaction.ack("online-open-transaction-ack-900001")?;
    ensure!(lab.sql("main", "SELECT COUNT(*) FROM demo.items WHERE id=900001")? == "0");
    lab.ok(&["branch", "create", "a", "--from", "main", "--online"])?;
    ensure!(transaction.child.try_wait()?.is_none(), "online branching disconnected the original transaction");
    lab.unchanged("main", &main_process)?;
    lab.usable("a", &schema, &indexes)?;
    ensure!(lab.sql("a", ROWS)? == BASELINE);
    ensure!(lab.sql("main", ROWS)? == BASELINE);
    let recovery_log = fs::read_to_string(lab.root.join("run/a/server.err"))?;
    ensure!(recovery_log.to_ascii_lowercase().contains("crash recovery"), "child did not report normal InnoDB crash recovery: {recovery_log}");
    transaction.send("COMMIT; SELECT 'online-original-commit-ack-900001';")?;
    transaction.ack("online-original-commit-ack-900001")?;
    checked(transaction.finish(10)?, "original transaction commit")?;
    ensure!(lab.sql("main", "SELECT label FROM demo.items WHERE id=900001")? == "uncommitted-online");
    ensure!(lab.sql("a", "SELECT COUNT(*) FROM demo.items WHERE id=900001")? == "0");
    lab.unchanged("main", &main_process)?;

    let mut dml = lab.session("main")?;
    let mut ddl = lab.session("main")?;
    let mut updates = String::new();
    let mut alterations = String::new();
    for i in 0..20 {
        updates.push_str("BEGIN; UPDATE demo.accounts SET balance=balance-1 WHERE id=1;");
        if i == 0 { updates.push_str("SELECT 'online-dml-active';"); }
        updates.push_str("DO SLEEP(0.1); UPDATE demo.accounts SET balance=balance+1 WHERE id=2; COMMIT;\n");
        alterations.push_str("CREATE TABLE demo.disposable (id INT PRIMARY KEY) ENGINE=InnoDB;");
        if i == 0 { alterations.push_str("SELECT 'online-ddl-active';"); }
        alterations.push_str("ALTER TABLE demo.disposable ADD COLUMN value INT; RENAME TABLE demo.disposable TO demo.disposable_renamed; DO SLEEP(0.1); DROP TABLE demo.disposable_renamed;\n");
    }
    updates.push_str("SELECT 'online-dml-done';");
    alterations.push_str("SELECT 'online-ddl-done';");
    dml.send(&updates)?;
    ddl.send(&alterations)?;
    dml.child.stdin.take();
    ddl.child.stdin.take();
    dml.ack("online-dml-active")?;
    ddl.ack("online-ddl-active")?;
    ensure!(dml.child.try_wait()?.is_none() && ddl.child.try_wait()?.is_none());
    lab.ok(&["branch", "create", "b", "--from", "main", "--online"])?;
    lab.unchanged("main", &main_process)?;
    ensure!(checked(dml.finish(30)?, "concurrent DML")?.contains("online-dml-done"));
    ensure!(checked(ddl.finish(30)?, "concurrent DDL")?.contains("online-ddl-done"));
    ensure!(lab.sql("main", "SELECT id,balance FROM demo.accounts ORDER BY id")? == "1\t80\n2\t120");
    ensure!(lab.sql("main", "SELECT COUNT(*) FROM information_schema.tables WHERE TABLE_SCHEMA='demo' AND TABLE_NAME IN ('disposable','disposable_renamed')")? == "0");
    for name in &NAMES[..3] {
        lab.usable(name, &schema, &indexes)?;
    }
    for table in lab.sql("b", "SHOW TABLES FROM demo")?.lines() {
        ensure!(table.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));
        let checked_table = lab.sql("b", &format!("CHECK TABLE demo.`{table}`"))?;
        ensure!(checked_table.lines().any(|line| line.ends_with("\tstatus\tOK")), "snapshot table did not pass CHECK TABLE: {checked_table}");
    }
    let a_process = lab.process("a")?;
    let b_process = lab.process("b")?;
    for (name, id) in [("main", 10), ("a", 11), ("b", 12)] {
        lab.sql(name, &format!("UPDATE demo.items SET qty={id} WHERE id=1; DELETE FROM demo.items WHERE id=2; INSERT INTO demo.items VALUES ({id},'{name}-only',{id}); CREATE TABLE demo.{name}_only (id INT PRIMARY KEY) ENGINE=InnoDB; ALTER TABLE demo.{name}_only ADD COLUMN value INT; INSERT INTO demo.{name}_only VALUES ({id},{id})"))?;
    }
    for (name, id) in [("main", 10), ("a", 11), ("b", 12)] {
        ensure!(lab.sql(name, "SELECT qty FROM demo.items WHERE id=1")? == id.to_string());
        ensure!(lab.sql(name, "SELECT COUNT(*) FROM demo.items WHERE id=2")? == "0");
        ensure!(lab.sql(name, "SELECT id FROM demo.items WHERE id BETWEEN 10 AND 12 ORDER BY id")? == id.to_string());
        ensure!(lab.sql(name, "SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='demo' AND TABLE_NAME IN ('main_only','a_only','b_only') ORDER BY TABLE_NAME")? == format!("{name}_only"));
    }
    lab.ok(&["branch", "create", "grandchild", "--from", "a", "--online"])?;
    lab.unchanged("a", &a_process)?;
    lab.unchanged("main", &main_process)?;
    lab.unchanged("b", &b_process)?;
    ensure!(lab.sql("grandchild", ROWS)? == lab.sql("a", ROWS)?);
    ensure!(lab.sql("grandchild", "SELECT * FROM demo.a_only")? == "11\t11");
    lab.sql("grandchild", "INSERT INTO demo.items VALUES (13,'grandchild-only',13); CREATE TABLE demo.grandchild_only (id INT PRIMARY KEY) ENGINE=InnoDB")?;
    for name in &NAMES[..3] {
        ensure!(lab.sql(name, "SELECT COUNT(*) FROM demo.items WHERE id=13")? == "0");
        ensure!(lab.sql(name, "SELECT COUNT(*) FROM information_schema.tables WHERE TABLE_SCHEMA='demo' AND TABLE_NAME='grandchild_only'")? == "0");
    }

    let timeout_ddl_query = "CREATE TABLE demo.timeout_ddl ENGINE=InnoDB AS SELECT SLEEP(6) AS pause";
    let mut timeout_ddl = lab.session("main")?;
    timeout_ddl.send(&format!("SELECT 'online-timeout-ddl-start'; {timeout_ddl_query};"))?;
    timeout_ddl.child.stdin.take();
    timeout_ddl.ack("online-timeout-ddl-start")?;
    let observe_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if lab.sql("main", &format!("SELECT COUNT(*) FROM information_schema.processlist WHERE ID<>CONNECTION_ID() AND INFO='{timeout_ddl_query}' AND STATE='User sleep'"))? == "1" {
            break;
        }
        ensure!(timeout_ddl.child.try_wait()?.is_none() && Instant::now() < observe_deadline, "did not observe own sleeping DDL holding its backup lock");
        thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    let timeout = lab.cli_timeout(&["snapshot", "lock-timeout", "--from", "main", "--online"], 7)?;
    ensure!(!timeout.status.success(), "backup stage unexpectedly succeeded while own DDL held its backup lock");
    ensure!(started.elapsed() < Duration::from_secs(6), "online backup-lock acquisition exceeded its 3s lock/5s statement timeout: {:?}", started.elapsed());
    let error = String::from_utf8_lossy(&timeout.stderr).to_ascii_lowercase();
    ensure!(error.contains("1205") || error.contains("lock wait timeout"), "expected backup-lock wait timeout, got: {error}");
    ensure!(timeout_ddl.child.try_wait()?.is_none(), "backup-lock failure was not observed before own DDL naturally completed");
    lab.unchanged("main", &main_process)?;
    lab.not_ready("lock-timeout")?;
    checked(timeout_ddl.finish(10)?, "natural backup-lock-holding DDL completion")?;
    ensure!(lab.sql("main", "SELECT pause FROM demo.timeout_ddl")? == "0");
    lab.writable(800001)?;
    lab.sql("main", "SET SESSION lock_wait_timeout=3, max_statement_time=5, wait_timeout=15; BACKUP STAGE START; BACKUP STAGE BLOCK_COMMIT; BACKUP STAGE END")?;
    lab.unchanged("main", &main_process)?;

    let dummy = lab.root.join("fs/instances/main/online-empty-dummy");
    ensure!(!dummy.exists());
    checked(command("/usr/bin/btrfs").args(["subvolume", "create"]).arg(&dummy).output()?, "create owned empty nested subvolume")?;
    ensure!(fs::read_dir(&dummy)?.next().is_none());
    let failed_snapshot = lab.cli(&["snapshot", "nested-failure", "--from", "main", "--online"]);
    let result = (|| -> Result<()> {
        let failed_snapshot = failed_snapshot?;
        ensure!(!failed_snapshot.status.success(), "online snapshot accepted nested subvolume");
        ensure!(String::from_utf8_lossy(&failed_snapshot.stderr).contains("snapshot source contains nested subvolumes"), "unexpected storage failure: {}", String::from_utf8_lossy(&failed_snapshot.stderr));
        lab.unchanged("main", &main_process)?;
        lab.writable(800002)?;
        lab.not_ready("nested-failure")
    })();
    ensure!(fs::read_dir(&dummy)?.next().is_none(), "refusing to delete nonempty dummy subvolume");
    let deletion = checked(command("/usr/bin/btrfs").args(["subvolume", "delete"]).arg(&dummy).output()?, "delete only owned empty dummy subvolume");
    result?;
    deletion?;
    let retained_failure = lab.cli(&["snapshot", "nested-failure", "--from", "main", "--online"])?;
    ensure!(!retained_failure.status.success());
    ensure!(String::from_utf8_lossy(&retained_failure.stderr).contains("already exists in phase failed"));
    lab.unchanged("main", &main_process)?;

    let mut competing = lab.session("main")?;
    competing.send("BACKUP STAGE START; BACKUP STAGE BLOCK_COMMIT; SELECT 'online-competing-backup-held';")?;
    competing.ack("online-competing-backup-held")?;
    let conflict = lab.cli_timeout(&["snapshot", "competing-backup", "--from", "main", "--online"], 7)?;
    let released_competitor = competing.send("BACKUP STAGE END; SELECT 'online-competing-backup-ended';");
    ensure!(!conflict.status.success(), "concurrent backup session was ignored");
    released_competitor?;
    competing.ack("online-competing-backup-ended")?;
    checked(competing.finish(10)?, "competing backup release")?;
    lab.not_ready("competing-backup")?;
    lab.writable(800005)?;
    lab.unchanged("main", &main_process)?;

    lab.sql("main", "SET GLOBAL innodb_flush_log_at_trx_commit=2")?;
    let unsafe_settings = lab.cli(&["snapshot", "unsafe-settings", "--from", "main", "--online"]);
    lab.sql("main", "SET GLOBAL innodb_flush_log_at_trx_commit=1")?;
    let unsafe_settings = unsafe_settings?;
    ensure!(!unsafe_settings.status.success());
    ensure!(String::from_utf8_lossy(&unsafe_settings.stderr).contains("innodb_flush_log_at_trx_commit=1"));
    lab.not_ready("unsafe-settings")?;
    lab.writable(800004)?;
    lab.unchanged("main", &main_process)?;

    lab.ok(&["snapshot", "online-final", "--from", "main", "--online"])?;
    lab.unchanged("main", &main_process)?;
    lab.writable(800003)?;
    let snapshot = lab.root.join("fs/snapshots/online-final");
    ensure!(checked(command("/usr/bin/btrfs").args(["property", "get", "-ts"]).arg(&snapshot).arg("ro").output()?, "read-only snapshot property")? == "ro=true");
    ensure!(lab.state()?["snapshots"]["online-final"]["phase"] == "ready");
    ensure!(lab.state()?["snapshots"]["online-final"]["source"] == "main");
    ensure!(lab.state()?["snapshots"]["online-final"]["online"] == true);
    ensure!(lab.state()?["snapshots"]["online-final"]["lock_wait_ms"].as_u64().is_some());
    ensure!(lab.state()?["snapshots"]["online-final"]["lock_held_ms"].as_u64().is_some());
    for file in ["ibdata1", "ib_logfile0", "aria_log_control", "demo/items.ibd", "demo/aria_rows.MAD", "demo/aria_rows.MAI"] {
        ensure!(snapshot.join(file).is_file(), "full datadir snapshot missing {file}");
    }
    let mut shared = false;
    for file in ["demo/items.ibd", "ibdata1"] {
        let usage = checked(command("/usr/bin/btrfs").args(["filesystem", "du", "-s", "--raw"]).arg(snapshot.join(file)).output()?, "Btrfs shared extents")?;
        eprintln!("{usage}");
        let columns: Vec<_> = usage.lines().last().context("Btrfs du row")?.split_whitespace().collect();
        ensure!(columns.len() >= 4, "unexpected Btrfs du output: {usage}");
        shared |= columns[0].parse::<u64>()? > 0 && columns[2].parse::<u64>()? > 0;
    }
    ensure!(shared, "read-only base has no nonzero shared extents");
    let persisted_rows = lab.sql("a", ROWS)?;
    lab.ok(&["stop", "a"])?;
    lab.ok(&["start", "a"])?;
    ensure!(lab.sql("a", ROWS)? == persisted_rows);
    ensure!(lab.sql("a", "SELECT * FROM demo.a_only")? == "11\t11");
    lab.unchanged("main", &main_process)?;
    lab.unchanged("b", &b_process)?;
    lab.ok(&["stop", "grandchild"])?;
    let stopped_source = lab.cli(&["snapshot", "stopped-source", "--from", "grandchild", "--online"])?;
    ensure!(!stopped_source.status.success());
    ensure!(String::from_utf8_lossy(&stopped_source.stderr).contains("online snapshot requires a running ready source"));
    lab.not_ready("stopped-source")?;
    lab.unchanged("main", &main_process)?;
    for name in NAMES.into_iter().rev() {
        lab.ok(&["stop", name])?;
    }
    let stopped = lab.ok(&["status"])?;
    for name in NAMES {
        ensure!(stopped["instances"][name]["phase"] == "stopped" && stopped["instances"][name]["running"] == false);
        ensure!(!lab.root.join("run").join(name).join("server.sock").exists());
    }
    let unmounted = lab.ok(&["unmount"])?;
    ensure!(unmounted["phase"] == "unmounted" && unmounted["loop_device"].is_null());
    ensure!(lab.root.join("disk.img").is_file());
    ensure!(fs::read_dir(lab.root.join("fs"))?.next().is_none());
    let loop_name = Path::new(initial_state["loop_device"].as_str().context("loop device")?).file_name().context("loop name")?;
    let backing_file = Path::new("/sys/class/block").join(loop_name).join("loop/backing_file");
    if backing_file.exists() {
        ensure!(fs::read_to_string(backing_file)?.trim().is_empty(), "owned loop device remains attached");
    }
    lab.cleaned = true;
    Ok(())
}
