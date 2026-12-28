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

const NAMES: [&str; 4] = ["main", "ro1", "b_live", "b_pitr"];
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
fn aurora_redo_shipping_read_replica_and_zero_pause_branching() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "run explicitly as root");
    let _ = Command::new("true").env("CARGO_BIN_EXE_mdb_pageserver", env!("CARGO_BIN_EXE_mdb_pageserver"));
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() % 1_000_000;
    let root = PathBuf::from(format!("/tmp/mb-au-{}-{timestamp}", std::process::id()));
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

    // 1. Verify Redo-Only Shipping (PS_OP_PUT_REDO > 0, PS_OP_PUT_PAGE == 0) and sparse .ibd
    lab.sql(
        "main",
        "CREATE DATABASE aurora_db; USE aurora_db; \
         CREATE TABLE aurora_db.orders (id INT PRIMARY KEY, customer VARCHAR(64) NOT NULL, amount INT NOT NULL, pad CHAR(200) NOT NULL DEFAULT '') ENGINE=InnoDB; \
         INSERT INTO aurora_db.orders (id, customer, amount, pad) SELECT seq, CONCAT('cust-', seq), seq * 100, REPEAT('z', 200) FROM seq_1_to_500;",
    )?;

    let status1 = lab.ok(&["status"])?;
    let redo_recs = status1["instances"]["main"]["put_redo_records"]
        .as_u64()
        .context("missing put_redo_records")?;
    let page_calls = status1["instances"]["main"]["put_page_calls"]
        .as_u64()
        .context("missing put_page_calls")?;
    ensure!(
        redo_recs > 20 && page_calls == 0,
        "expected Redo-Only shipping (redo_recs > 20, page_calls == 0), got redo_recs={redo_recs}, page_calls={page_calls}"
    );

    let ibd_meta = fs::metadata(lab.root.join("fs/instances/main/aurora_db/orders.ibd"))?;
    ensure!(ibd_meta.blocks() * 512 <= 65536, "orders.ibd is not sparse");

    // 2. Create an Aurora Read Replica (ro1) on the SAME timeline_id (timeline 1)
    let st_ro = lab.ok(&["replica", "create", "ro1", "--of", "main"])?;
    ensure!(st_ro["instances"]["ro1"]["timeline_id"] == 1);
    ensure!(st_ro["instances"]["ro1"]["replica"] == true);
    ensure!(lab.sql("ro1", "SELECT COUNT(*), SUM(amount) FROM aurora_db.orders")? == "500\t12525000");

    // 3. Live updates on Primary (main) immediately visible on Read Replica (ro1) without binlog,
    //    while uncommitted transactions on Primary remain invisible on Read Replica AND roll back on Zero-Pause Online Branch!
    lab.sql(
        "main",
        "UPDATE aurora_db.orders SET amount = 999999 WHERE id = 1; \
         INSERT INTO aurora_db.orders (id, customer, amount, pad) VALUES (501, 'live-committed', 777, 'c');",
    )?;

    // Read Replica immediately sees both the UPDATE on id=1 (which was already cached in ro1's buf_pool!) and INSERT id=501
    ensure!(lab.sql("ro1", "SELECT amount FROM aurora_db.orders WHERE id = 1")? == "999999");
    ensure!(lab.sql("ro1", "SELECT customer, amount FROM aurora_db.orders WHERE id = 501")? == "live-committed\t777");

    let pitr_lsn = lab.ok(&["status"])?["instances"]["main"]["max_lsn"]
        .as_u64()
        .context("missing max_lsn")?;

    // Open an uncommitted transaction on main (no FLUSH / no BACKUP STAGE!)
    let mut open_trx = lab.session("main")?;
    open_trx.send(
        "BEGIN; \
         INSERT INTO aurora_db.orders (id, customer, amount, pad) VALUES (9999, 'uncommitted-row', 12345, 'u'); \
         UPDATE aurora_db.orders SET amount = 0 WHERE id = 2; \
         SELECT 'uncommitted-staged';",
    )?;
    open_trx.ack("uncommitted-staged")?;

    // Read Replica (ro1) must NOT see uncommitted-row (id=9999) and must still see id=2 with amount=200 via MVCC ReadView + Undo!
    ensure!(lab.sql("ro1", "SELECT COUNT(*) FROM aurora_db.orders WHERE id = 9999")? == "0");
    ensure!(lab.sql("ro1", "SELECT amount FROM aurora_db.orders WHERE id = 2")? == "200");

    // Create Zero-Pause Online Branch (b_live) while open_trx is still uncommitted on main (0 ms lock_wait_ms, no BACKUP STAGE!)
    let st_branch = lab.ok(&["branch", "create", "b_live", "--from", "main", "--online"])?;
    ensure!(open_trx.child.try_wait()?.is_none(), "open_trx on main was interrupted");
    let snap_map = st_branch["snapshots"].as_object().context("missing snapshots")?;
    for (_, snap) in snap_map {
        ensure!(snap["lock_wait_ms"] == 0 && snap["lock_held_ms"] == 0, "expected 0ms zero-pause snapshot");
    }

    // On b_live, the uncommitted transaction was rolled back automatically via Undo from mdb_pageserver
    ensure!(lab.sql("b_live", "SELECT COUNT(*) FROM aurora_db.orders WHERE id = 9999")? == "0");
    ensure!(lab.sql("b_live", "SELECT amount FROM aurora_db.orders WHERE id = 2")? == "200");

    // Now commit open_trx on main -> ro1 immediately sees id=9999 and id=2 amount=0, while b_live stays isolated!
    open_trx.send("COMMIT; SELECT 'committed-ack';")?;
    open_trx.ack("committed-ack")?;
    checked(open_trx.finish(10)?, "commit open_trx")?;

    ensure!(lab.sql("ro1", "SELECT customer, amount FROM aurora_db.orders WHERE id = 9999")? == "uncommitted-row\t12345");
    ensure!(lab.sql("ro1", "SELECT amount FROM aurora_db.orders WHERE id = 2")? == "0");
    ensure!(lab.sql("b_live", "SELECT COUNT(*) FROM aurora_db.orders WHERE id = 9999")? == "0");

    // 4. Per-transaction PITR branch (--lsn <pitr_lsn>) before open_trx even started
    lab.ok(&[
        "branch",
        "create",
        "b_pitr",
        "--from",
        "main",
        "--online",
        "--lsn",
        &pitr_lsn.to_string(),
    ])?;
    ensure!(lab.sql("b_pitr", "SELECT COUNT(*) FROM aurora_db.orders")? == "501");
    ensure!(lab.sql("b_pitr", "SELECT amount FROM aurora_db.orders WHERE id = 2")? == "200");

    // 5. Instant Crash Recovery (SIGKILL on Primary main immediately after COMMIT without page flush)
    lab.sql(
        "main",
        "INSERT INTO aurora_db.orders (id, customer, amount, pad) VALUES (77777, 'survived-sigkill', 55555, 'k');",
    )?;
    let main_pid = lab.state()?["instances"]["main"]["process"]["pid"]
        .as_u64()
        .context("missing main pid")? as i32;
    unsafe {
        libc::kill(main_pid, libc::SIGKILL);
    }
    thread::sleep(Duration::from_millis(200));

    // Restart main -> 0-second Redo recovery from mdb_pageserver (ib_logfile0 truncated automatically)
    lab.ok(&["start", "main"])?;
    ensure!(
        lab.sql("main", "SELECT customer, amount FROM aurora_db.orders WHERE id = 77777")?
            == "survived-sigkill\t55555"
    );

    for name in NAMES.into_iter().rev() {
        lab.ok(&["stop", name])?;
    }
    lab.ok(&["unmount"])?;
    lab.cleaned = true;
    fs::remove_dir_all(&lab.root)?;
    Ok(())
}
