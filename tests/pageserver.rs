use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NAMES: [&str; 5] = ["main", "a", "b", "grandchild", "pitr"];
const ROWS: &str = "SELECT id,label,qty FROM demo.items WHERE id <= 3 ORDER BY id";
const BASELINE: &str = "1\tbaseline-one\t10\n2\tbaseline-two\t20\n3\tbaseline-three\t30";
const INDEXES: &str = "SELECT INDEX_NAME,NON_UNIQUE,SEQ_IN_INDEX,COLUMN_NAME,INDEX_TYPE FROM information_schema.statistics WHERE TABLE_SCHEMA='demo' AND TABLE_NAME='items' ORDER BY INDEX_NAME,SEQ_IN_INDEX";

const SERVER_BIN: &str = "/git/BuildOf_mdb-13/sql/mariadbd";
const INSTALL_DB_BIN: &str = "/git/BuildOf_mdb-13/scripts/mariadb-install-db";
const CLIENT_BIN: &str = "/git/BuildOf_mdb-13/client/mariadb";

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
    ensure!(
        output.status.success(),
        "{operation} failed ({}): stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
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
        for fd in [
            client.child.stdout.as_ref().context("stdout")?.as_raw_fd(),
            client.child.stderr.as_ref().context("stderr")?.as_raw_fd(),
        ] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            ensure!(
                flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0,
                "nonblocking client pipe: {}",
                std::io::Error::last_os_error()
            );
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
            ensure!(
                self.child.try_wait()?.is_none(),
                "client exited before {marker}: stdout={} stderr={}",
                String::from_utf8_lossy(&self.stdout),
                String::from_utf8_lossy(&self.stderr)
            );
            ensure!(
                Instant::now() < deadline,
                "client acknowledgement timed out: {marker}; stderr={}",
                String::from_utf8_lossy(&self.stderr)
            );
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
                return Ok(Output {
                    status,
                    stdout: std::mem::take(&mut self.stdout),
                    stderr: std::mem::take(&mut self.stderr),
                });
            }
            ensure!(
                Instant::now() < deadline,
                "client {} timed out; stdout={} stderr={}",
                self.child.id(),
                String::from_utf8_lossy(&self.stdout),
                String::from_utf8_lossy(&self.stderr)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.child.stdin.take();
        let _ = self.finish(10);
    }
}

struct Lab {
    root: PathBuf,
    cleaned: bool,
}

impl Lab {
    fn cli(&self, args: &[&str]) -> Result<Output> {
        let mut cmd = command(env!("CARGO_BIN_EXE_branchctl"));
        cmd.arg("--root").arg(&self.root).args(args);
        Client::spawn(&mut cmd)?
            .finish(120)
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
        let mut cmd = command(CLIENT_BIN);
        cmd.args(["--no-defaults", "--protocol=SOCKET"])
            .arg(format!("--socket={}/run/{name}/server.sock", self.root.display()))
            .arg(format!("--user={user}"))
            .args([
                "--batch",
                "--raw",
                "--unbuffered",
                "--skip-column-names",
                "--skip-reconnect",
                "--connect-timeout=5",
            ]);
        unsafe {
            cmd.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setgid(gid) != 0
                    || libc::setuid(uid) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(cmd)
    }

    fn sql(&self, name: &str, query: &str) -> Result<String> {
        let mut cmd = self.sql_command(name)?;
        cmd.args(["-e", &format!("SET SESSION max_statement_time=15; {query}")]);
        checked(Client::spawn(&mut cmd)?.finish(30)?, &format!("SQL on {name}: {query}"))
    }

    fn session(&self, name: &str) -> Result<Client> {
        let mut cmd = self.sql_command(name)?;
        cmd.stdin(Stdio::piped());
        let mut client = Client::spawn(&mut cmd)?;
        client.send("SET SESSION max_statement_time=15, wait_timeout=120;")?;
        Ok(client)
    }

    fn process(&self, name: &str) -> Result<Value> {
        let process = self.state()?["instances"][name]["process"].clone();
        ensure!(
            process["pid"].as_u64().is_some() && process["start_ticks"].as_u64().is_some(),
            "missing process identity: {process}"
        );
        Ok(process)
    }

    fn unchanged(&self, name: &str, original: &Value) -> Result<()> {
        ensure!(self.process(name)? == *original, "{name} PID/start_ticks changed");
        let status = self.ok(&["status"])?;
        ensure!(status["instances"][name]["running"] == true && status["storage_error"].is_null());
        Ok(())
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        if self.cleaned || !self.root.join("state.json").exists() {
            return;
        }
        if let Ok(state) = self.state() {
            for name in NAMES.into_iter().rev() {
                if state["instances"].get(name).is_some() {
                    let _ = self.cli(&["stop", name]);
                }
            }
        }
        let _ = self.cli(&["unmount"]);
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
#[ignore = "requires root and built /git/BuildOf_mdb-13/sql/mariadbd"]
fn pageserver_branching_acceptance() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "run explicitly as root");
    let _ = Command::new("true").env("CARGO_BIN_EXE_mdb_pageserver", env!("CARGO_BIN_EXE_mdb_pageserver"));
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() % 1_000_000;
    let root = PathBuf::from(format!("/tmp/mb-ps-{}-{timestamp}", std::process::id()));
    ensure!(!root.exists() && root.as_os_str().len() <= 48);
    let mut lab = Lab { root, cleaned: false };

    lab.ok(&[
        "init",
        "--pageserver",
        "--user",
        "ubuntu",
        "--server",
        SERVER_BIN,
        "--install-db",
        INSTALL_DB_BIN,
        "--client",
        CLIENT_BIN,
    ])?;

    let main_process = lab.process("main")?;
    lab.sql(
        "main",
        "CREATE DATABASE demo; USE demo; \
         CREATE TABLE demo.items (id INT PRIMARY KEY, label VARCHAR(64) NOT NULL, qty INT NOT NULL, pad CHAR(200) NOT NULL DEFAULT '', KEY qty_idx(qty)) ENGINE=InnoDB; \
         INSERT INTO demo.items (id,label,qty,pad) VALUES (1,'baseline-one',10,REPEAT('a',200)),(2,'baseline-two',20,REPEAT('b',200)),(3,'baseline-three',30,REPEAT('c',200)); \
         INSERT INTO demo.items (id,label,qty,pad) SELECT seq, CONCAT('bulk-', seq), seq * 10, REPEAT('x', 200) FROM seq_4_to_2000; \
         CREATE TABLE demo.ephemeral (id INT PRIMARY KEY, note VARCHAR(32)) ENGINE=InnoDB; \
         INSERT INTO demo.ephemeral VALUES (77, 'alive-at-pitr-lsn'); \
         SET GLOBAL innodb_log_checkpoint_now = ON;",
    )?;

    // 1. Verify sparse .ibd storage (only page 0 is physically allocated on disk)
    let ibd_meta = fs::metadata(lab.root.join("fs/instances/main/demo/items.ibd"))?;
    ensure!(ibd_meta.size() >= 6 * 16384, "unexpected logical size {}", ibd_meta.size());
    ensure!(
        ibd_meta.blocks() * 512 <= 65536,
        "items.ibd is not sparse: allocated {} bytes",
        ibd_meta.blocks() * 512
    );

    let indexes = lab.sql("main", INDEXES)?;
    ensure!(indexes.contains("PRIMARY") && indexes.contains("qty_idx"));

    // Record historical LSN before subsequent DML/DDL for PITR branching
    let status_before = lab.ok(&["status"])?;
    let pitr_lsn = status_before["instances"]["main"]["max_lsn"]
        .as_u64()
        .context("missing main max_lsn")?;
    ensure!(pitr_lsn > 0, "unexpected pitr_lsn 0");

    // 2. Online branch with open uncommitted transaction whose dirty pages were flushed to mdb_pageserver
    let mut trx = lab.session("main")?;
    trx.send("BEGIN; INSERT INTO demo.items (id,label,qty,pad) VALUES (900001,'uncommitted-online',900001,'u'); SELECT 'trx-open-ack';")?;
    trx.ack("trx-open-ack")?;
    lab.sql("main", "SET GLOBAL innodb_log_checkpoint_now = ON")?;

    lab.ok(&["branch", "create", "a", "--from", "main", "--online"])?;
    ensure!(trx.child.try_wait()?.is_none(), "online branching disconnected open transaction");
    lab.unchanged("main", &main_process)?;
    ensure!(lab.sql("a", ROWS)? == BASELINE);
    ensure!(lab.sql("a", "SELECT COUNT(*) FROM demo.items")? == "2000");

    trx.send("COMMIT; SELECT 'trx-commit-ack';")?;
    trx.ack("trx-commit-ack")?;
    checked(trx.finish(10)?, "commit original transaction")?;
    ensure!(lab.sql("main", "SELECT label FROM demo.items WHERE id=900001")? == "uncommitted-online");
    ensure!(lab.sql("a", "SELECT COUNT(*) FROM demo.items WHERE id=900001")? == "0");

    // 3. Second branch and divergent DML/DDL + cascade grandchild branch
    lab.ok(&["branch", "create", "b", "--from", "main", "--online"])?;
    for (name, val) in [("main", 100), ("a", 200), ("b", 300)] {
        lab.sql(
            name,
            &format!(
                "UPDATE demo.items SET qty={val} WHERE id=1; \
                 DELETE FROM demo.items WHERE id=2; \
                 CREATE TABLE demo.{name}_only (k INT PRIMARY KEY) ENGINE=InnoDB; \
                 INSERT INTO demo.{name}_only VALUES ({val});"
            ),
        )?;
    }
    for (name, val) in [("main", 100), ("a", 200), ("b", 300)] {
        ensure!(lab.sql(name, "SELECT qty FROM demo.items WHERE id=1")? == val.to_string());
        ensure!(lab.sql(name, "SELECT COUNT(*) FROM demo.items WHERE id=2")? == "0");
        ensure!(lab.sql(name, &format!("SELECT k FROM demo.{name}_only"))? == val.to_string());
    }

    lab.ok(&["branch", "create", "grandchild", "--from", "a", "--online"])?;
    ensure!(lab.sql("grandchild", "SELECT qty FROM demo.items WHERE id=1")? == "200");
    ensure!(lab.sql("grandchild", "SELECT k FROM demo.a_only")? == "200");

    lab.sql("main", "DROP TABLE demo.ephemeral; SET GLOBAL innodb_log_checkpoint_now = ON;")?;
    ensure!(
        lab.sql(
            "main",
            "SELECT COUNT(*) FROM information_schema.tables WHERE TABLE_SCHEMA='demo' AND TABLE_NAME='ephemeral'"
        )? == "0"
    );

    // 4. Point-in-Time Branching (--lsn <pitr_lsn>) and Compaction (MVP-2)
    lab.ok(&[
        "branch",
        "create",
        "pitr",
        "--from",
        "main",
        "--online",
        "--lsn",
        &pitr_lsn.to_string(),
    ])?;
    // At pitr_lsn, id=1 had qty=10, id=2 existed, demo.ephemeral existed, and main_only did not exist
    ensure!(lab.sql("pitr", ROWS)? == BASELINE);
    ensure!(lab.sql("pitr", "SELECT COUNT(*) FROM demo.items")? == "2000");
    ensure!(lab.sql("pitr", "SELECT id, note FROM demo.ephemeral")? == "77\talive-at-pitr-lsn");
    ensure!(
        lab.sql(
            "pitr",
            "SELECT COUNT(*) FROM information_schema.tables WHERE TABLE_SCHEMA='demo' AND TABLE_NAME='main_only'"
        )? == "0"
    );

    // Run compaction and verify all timelines still read their exact versions
    lab.ok(&["compact"])?;
    ensure!(lab.sql("pitr", ROWS)? == BASELINE);
    ensure!(lab.sql("main", "SELECT qty FROM demo.items WHERE id=1")? == "100");
    ensure!(lab.sql("grandchild", "SELECT qty FROM demo.items WHERE id=1")? == "200");

    // 5. Cold restart of branch 'a' and unmount/mount of mdb_pageserver
    lab.ok(&["stop", "a"])?;
    lab.ok(&["start", "a"])?;
    ensure!(lab.sql("a", "SELECT qty FROM demo.items WHERE id=1")? == "200");
    ensure!(lab.sql("a", "SELECT COUNT(*) FROM demo.items")? == "1999");

    for name in NAMES.into_iter().rev() {
        lab.ok(&["stop", name])?;
    }
    lab.ok(&["unmount"])?;
    lab.cleaned = true;
    fs::remove_dir_all(&lab.root)?;
    Ok(())
}
