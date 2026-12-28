use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Binaries {
    pub server: PathBuf,
    pub install_db: PathBuf,
    pub client: PathBuf,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    pub user: String,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub start_ticks: u64,
}

fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    cmd
}

fn executable(path: &Path) -> Result<PathBuf> {
    let path = fs::canonicalize(path).with_context(|| format!("resolve {}", path.display()))?;
    let metadata = fs::metadata(&path)?;
    ensure!(metadata.is_file() && metadata.mode() & 0o111 != 0 && metadata.uid() == 0 && metadata.mode() & 0o022 == 0, "executable must be root-owned and not group/world-writable: {}", path.display());
    Ok(path)
}

fn version(text: &str) -> Result<String> {
    ensure!(text.contains("MariaDB"), "binary is not MariaDB: {text}");
    for word in text.split_whitespace() {
        let candidate = word.trim_start_matches(|c: char| !c.is_ascii_digit());
        let number = candidate.split(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap_or("");
        let parts: Vec<_> = number.split('.').collect();
        if parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit())) {
            return Ok(number.to_owned());
        }
    }
    bail!("cannot parse MariaDB version: {text}")
}

impl Binaries {
    pub fn discover(server: &Path, install_db: &Path, client: &Path) -> Result<Self> {
        let server = executable(server)?;
        let install_db = executable(install_db)?;
        let client = executable(client)?;
        let read_version = |path: &Path| -> Result<String> {
            let output = command(path).args(["--no-defaults", "--version"]).output()?;
            ensure!(output.status.success(), "version command failed for {}", path.display());
            version(std::str::from_utf8(&output.stdout)?)
        };
        let version = read_version(&server)?;
        ensure!(version == read_version(&client)?, "MariaDB server/client versions differ");
        Ok(Self { server, install_db, client, version })
    }
}

impl Identity {
    pub fn lookup(user: &str) -> Result<Self> {
        ensure!(!user.is_empty() && user.len() <= 256 && user.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)) && !user.starts_with('-'), "invalid service username");
        let name = CString::new(user)?;
        let mut buffer = vec![0u8; 65536];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        let rc = unsafe { libc::getpwnam_r(name.as_ptr(), pwd.as_mut_ptr(), buffer.as_mut_ptr().cast(), buffer.len(), &mut found) };
        ensure!(rc == 0, "user lookup failed: {}", std::io::Error::from_raw_os_error(rc));
        ensure!(!found.is_null(), "unknown service user: {user}");
        let pwd = unsafe { pwd.assume_init() };
        ensure!(pwd.pw_uid != 0, "service user must not be root");
        Ok(Self { user: user.to_owned(), uid: pwd.pw_uid, gid: pwd.pw_gid })
    }
}

fn root() -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "manager must run as root");
    Ok(())
}

fn as_identity(cmd: &mut Command, identity: &Identity) -> Result<()> {
    root()?;
    let actual = Identity::lookup(&identity.user)?;
    ensure!(actual.uid == identity.uid && actual.gid == identity.gid, "service identity changed");
    let uid = identity.uid;
    let gid = identity.gid;
    unsafe {
        cmd.pre_exec(move || {
            if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.current_dir("/");
    Ok(())
}

fn directory(path: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    ensure!(meta.is_dir() && !meta.file_type().is_symlink(), "not a real directory: {}", path.display());
    let path = fs::canonicalize(path)?;
    quoted(&path)?;
    Ok(path)
}

fn quoted(path: &Path) -> Result<String> {
    let text = path.to_str().context("paths must be UTF-8")?;
    ensure!(!text.chars().any(|c| c.is_control()), "control character in path");
    Ok(format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"")))
}

fn paths(datadir: &Path, runtime: &Path) -> Result<(PathBuf, PathBuf)> {
    let datadir = directory(datadir)?;
    let runtime = directory(runtime)?;
    ensure!(datadir != runtime && !runtime.starts_with(&datadir) && !datadir.starts_with(&runtime), "datadir and runtime must be separate directories");
    ensure!(runtime.join("server.sock").as_os_str().as_bytes().len() < 100, "Unix socket path is too long");
    Ok((datadir, runtime))
}

fn build_srcdir(server: &Path) -> Option<(PathBuf, PathBuf)> {
    let builddir = server.parent()?.parent()?;
    let cache = fs::read_to_string(builddir.join("CMakeCache.txt")).ok()?;
    for line in cache.lines() {
        if let Some(src) = line.strip_prefix("CMAKE_HOME_DIRECTORY:INTERNAL=") {
            return Some((PathBuf::from(src.trim()), builddir.to_path_buf()));
        }
    }
    None
}

fn config(datadir: &Path, runtime: &Path) -> Result<String> {
    config_with_ps(datadir, runtime, None, None, None, false)
}

fn config_with_ps(
    datadir: &Path,
    runtime: &Path,
    server: Option<&Path>,
    ps_socket: Option<&Path>,
    timeline_id: Option<u64>,
    replica: bool,
) -> Result<String> {
    let mut cfg = format!(
        "[mariadbd]\ndatadir={}\nsocket={}\npid-file={}\nlog-error={}\ntmpdir={}\ninnodb-buffer-pool-size=64M\ninnodb-log-file-size=32M\nskip-networking\nskip-log-bin\nskip-slave-start\nevent-scheduler=OFF\nloose-wsrep-on=OFF\n",
        quoted(datadir)?,
        quoted(&runtime.join("server.sock"))?,
        quoted(&runtime.join("server.pid"))?,
        quoted(&runtime.join("server.err"))?,
        quoted(&runtime.join("tmp"))?
    );
    if let Some(srv) = server {
        if let Some((_, builddir)) = build_srcdir(srv) {
            cfg.push_str(&format!(
                "lc-messages-dir={}\n",
                quoted(&builddir.join("sql/share"))?
            ));
        }
    }
    if let (Some(sock), Some(tl)) = (ps_socket, timeline_id) {
        cfg.push_str(&format!(
            "innodb-pageserver-socket={}\ninnodb-timeline-id={tl}\ninnodb-pageserver-aurora=1\n",
            quoted(sock)?
        ));
        if replica {
            cfg.push_str("read-only=1\ninnodb-pageserver-replica=1\ninnodb-adaptive-hash-index=0\n");
        }
    }
    Ok(cfg)
}

fn secure_directory(path: &Path, identity: &Identity) -> Result<()> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)?;
    ensure!(unsafe { libc::fchown(file.as_raw_fd(), identity.uid, identity.gid) } == 0, "chown {}: {}", path.display(), std::io::Error::last_os_error());
    file.set_permissions(fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn log_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new().create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?;
    ensure!(file.metadata()?.is_file() && file.metadata()?.nlink() == 1, "log must be a singly linked regular file");
    Ok(file)
}

fn existing_pid(runtime: &Path) -> Result<()> {
    let text = match fs::read_to_string(runtime.join("server.pid")) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let pid: u32 = text.trim().parse().context("invalid existing server.pid")?;
    ensure!(pid > 0 && pid <= i32::MAX as u32, "invalid existing server PID");
    if let Some((_, state)) = proc_stat(pid)? {
        ensure!(state == 'Z' || state == 'X', "runtime already references live PID {pid}");
    }
    Ok(())
}

pub fn configure(bins: &Binaries, datadir: &Path, runtime: &Path, identity: &Identity) -> Result<()> {
    configure_with_ps(bins, datadir, runtime, identity, None, None, false)
}

pub fn configure_with_ps(
    bins: &Binaries,
    datadir: &Path,
    runtime: &Path,
    identity: &Identity,
    ps_socket: Option<&Path>,
    timeline_id: Option<u64>,
    replica: bool,
) -> Result<()> {
    root()?;
    let actual = Identity::lookup(&identity.user)?;
    ensure!(actual.uid == identity.uid && actual.gid == identity.gid, "service identity changed");
    let (datadir, runtime) = paths(datadir, runtime)?;
    existing_pid(&runtime)?;
    let tmp = runtime.join("tmp");
    match fs::create_dir(&tmp) {
        Ok(()) => (),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => { directory(&tmp)?; }
        Err(err) => return Err(err.into()),
    }
    for path in [&datadir, &runtime, &tmp] {
        secure_directory(path, identity)?;
    }
    let mut file = OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(runtime.join("server.cnf"))?;
    ensure!(file.metadata()?.is_file() && file.metadata()?.nlink() == 1, "config must be a singly linked regular file");
    file.set_len(0)?;
    file.write_all(config_with_ps(&datadir, &runtime, Some(&bins.server), ps_socket, timeline_id, replica)?.as_bytes())?;
    ensure!(unsafe { libc::fchown(file.as_raw_fd(), identity.uid, identity.gid) } == 0, "chown config: {}", std::io::Error::last_os_error());
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.sync_all()?;
    File::open(&runtime)?.sync_all()?;
    Ok(())
}

pub fn initialize(bins: &Binaries, datadir: &Path, runtime: &Path, identity: &Identity) -> Result<()> {
    initialize_with_ps(bins, datadir, runtime, identity, None, None)
}

pub fn initialize_with_ps(
    bins: &Binaries,
    datadir: &Path,
    runtime: &Path,
    identity: &Identity,
    ps_socket: Option<&Path>,
    timeline_id: Option<u64>,
) -> Result<()> {
    root()?;
    let (datadir, runtime) = paths(datadir, runtime)?;
    existing_pid(&runtime)?;
    let basedir = bins.server.parent().and_then(Path::parent).context("server has no basedir")?;
    let log = log_file(&runtime.join("bootstrap.log"))?;
    let mut cmd = command(&bins.install_db);
    cmd.arg("--no-defaults")
        .arg(format!("--datadir={}", datadir.display()));
    if let Some((srcdir, builddir)) = build_srcdir(&bins.server) {
        cmd.arg(format!("--srcdir={}", srcdir.display()))
            .arg(format!("--builddir={}", builddir.display()));
    } else {
        cmd.arg(format!("--basedir={}", basedir.display()));
    }
    cmd.arg("--auth-root-authentication-method=socket")
        .arg(format!("--auth-root-socket-user={}", identity.user))
        .arg("--skip-test-db");
    if let (Some(sock), Some(tl)) = (ps_socket, timeline_id) {
        cmd.arg(format!("--innodb-pageserver-socket={}", sock.display()))
            .arg(format!("--innodb-timeline-id={tl}"));
    }
    cmd.stdout(log.try_clone()?).stderr(log);
    as_identity(&mut cmd, identity)?;
    let status = cmd.status().context("spawn mariadb-install-db")?;
    ensure!(status.success(), "bootstrap failed ({status}); see {}", runtime.join("bootstrap.log").display());
    Ok(())
}

fn verify_config(datadir: &Path, runtime: &Path) -> Result<()> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(runtime.join("server.cnf"))?;
    let mut text = String::new();
    file.take(65537).read_to_string(&mut text)?;
    let base = config(datadir, runtime)?;
    ensure!(
        text == base || text.starts_with(&base),
        "server configuration differs from isolated lab configuration"
    );
    Ok(())
}

pub fn start(bins: &Binaries, datadir: &Path, runtime: &Path, identity: &Identity) -> Result<Process> {
    root()?;
    let (datadir, runtime) = paths(datadir, runtime)?;
    existing_pid(&runtime)?;
    verify_config(&datadir, &runtime)?;
    let log = log_file(&runtime.join("server-console.log"))?;
    let mut cmd = command(&bins.server);
    cmd.arg(format!("--defaults-file={}", runtime.join("server.cnf").display()))
        .stdout(log.try_clone()?).stderr(log);
    as_identity(&mut cmd, identity)?;
    let mut child = cmd.spawn().context("spawn isolated MariaDB")?;
    let pid = child.id();
    let (start_ticks, state) = proc_stat(pid)?.context("MariaDB exited before process identity was recorded; inspect server logs")?;
    if state == 'Z' || state == 'X' || child.try_wait()?.is_some() {
        let _ = child.try_wait();
        bail!("MariaDB exited during startup; inspect server logs");
    }
    Ok(Process { pid, start_ticks })
}

fn parse_stat(text: &str) -> Result<(u64, char)> {
    let (_, tail) = text.rsplit_once(')').context("malformed /proc stat command")?;
    let fields: Vec<_> = tail.split_whitespace().collect();
    ensure!(fields.len() >= 20, "truncated /proc stat");
    let state = fields[0].chars().next().context("missing process state")?;
    Ok((fields[19].parse().context("invalid process start ticks")?, state))
}

fn proc_stat(pid: u32) -> Result<Option<(u64, char)>> {
    ensure!(pid > 0 && pid <= i32::MAX as u32, "invalid PID");
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => Ok(Some(parse_stat(&text)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn is_alive(process: &Process, bins: &Binaries, datadir: &Path, runtime: &Path) -> Result<bool> {
    root()?;
    let Some((ticks, state)) = proc_stat(process.pid)? else { return Ok(false); };
    if ticks != process.start_ticks || state == 'Z' || state == 'X' {
        return Ok(false);
    }
    let check = || -> Result<()> {
        let (datadir, runtime) = paths(datadir, runtime)?;
        let owner = fs::metadata(&datadir)?.uid();
        ensure!(owner != 0, "datadir must have a nonroot owner");
        let status = fs::read_to_string(format!("/proc/{}/status", process.pid))?;
        let uids = status.lines().find(|line| line.starts_with("Uid:")).context("missing process UID")?;
        let uids: Vec<u32> = uids.split_whitespace().skip(1).map(str::parse).collect::<std::result::Result<_, _>>()?;
        ensure!(uids.len() == 4 && uids.iter().all(|uid| *uid == owner), "process UID does not match the instance owner");
        let exe = fs::read_link(format!("/proc/{}/exe", process.pid))?;
        ensure!(exe == bins.server, "PID {} has an unrelated executable", process.pid);
        let cmdline = fs::read(format!("/proc/{}/cmdline", process.pid))?;
        let args: Vec<_> = cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()).collect();
        let expected = format!("--defaults-file={}", runtime.join("server.cnf").display());
        ensure!(args.len() == 2 && args[1] == expected.as_bytes(), "PID {} has unrelated arguments", process.pid);
        verify_config(&datadir, &runtime)
    };
    let checked = check();
    let Some((ticks, state)) = proc_stat(process.pid)? else { return Ok(false); };
    if ticks != process.start_ticks || state == 'Z' || state == 'X' {
        return Ok(false);
    }
    checked?;
    Ok(true)
}

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn capture_file(runtime: &Path) -> Result<File> {
    let path = runtime.join(format!(".client-{}-{}", std::process::id(), TEMP_ID.fetch_add(1, Ordering::Relaxed)));
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&path)?;
    fs::remove_file(path)?;
    Ok(file)
}

fn sql_timeout(bins: &Binaries, runtime: &Path, identity: &Identity, query: &str, timeout: Duration) -> Result<String> {
    root()?;
    let runtime = directory(runtime)?;
    let socket = runtime.join("server.sock");
    ensure!(socket.as_os_str().as_bytes().len() < 100, "Unix socket path is too long");
    let mut stdout = capture_file(&runtime)?;
    let mut stderr = capture_file(&runtime)?;
    let mut cmd = command(&bins.client);
    cmd.args(["--no-defaults", "--protocol=SOCKET"])
        .arg(format!("--socket={}", socket.display()))
        .arg(format!("--user={}", identity.user))
        .args(["--batch", "--raw", "--skip-column-names", "--skip-reconnect", "--connect-timeout=2", "-e", query])
        .stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    as_identity(&mut cmd, identity)?;
    let mut child = cmd.spawn().context("spawn MariaDB client")?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? { break status; }
        if Instant::now() >= deadline {
            let rc = unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            ensure!(rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH), "cannot terminate timed-out client");
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                if child.try_wait()?.is_some() { break; }
                thread::sleep(Duration::from_millis(10));
            }
            bail!("MariaDB client timed out; SIGTERM sent, no forced termination");
        }
        thread::sleep(Duration::from_millis(20));
    };
    stdout.seek(SeekFrom::Start(0))?;
    stderr.seek(SeekFrom::Start(0))?;
    let mut output = String::new();
    let mut errors = String::new();
    stdout.take(8 * 1024 * 1024 + 1).read_to_string(&mut output)?;
    stderr.take(65536).read_to_string(&mut errors)?;
    ensure!(status.success(), "MariaDB client failed ({status}): {}", errors.trim());
    ensure!(output.len() <= 8 * 1024 * 1024, "SQL output exceeds 8 MiB limit");
    Ok(output)
}

pub struct BackupLock {
    pub wait_ms: u128,
    child: Child,
    stderr: File,
    held: bool,
    cleaned: bool,
}

fn lock_uuid(value: &str) -> Result<()> {
    ensure!(value.len() == 36 && value.bytes().enumerate().all(|(i, b)| {
        if [8, 13, 18, 23].contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() }
    }), "invalid backup-lock UUID");
    Ok(())
}

fn lock_token() -> Result<String> {
    let token = fs::read_to_string("/proc/sys/kernel/random/uuid")?.trim().to_owned();
    lock_uuid(&token)?;
    Ok(token)
}

fn lock_row(buffer: &mut Vec<u8>, bytes: &[u8], token: &str, columns: usize) -> Result<Option<Vec<String>>> {
    ensure!(buffer.len() + bytes.len() <= 8192, "backup-lock response exceeds 8 KiB");
    buffer.extend_from_slice(bytes);
    let Some(end) = buffer.iter().position(|b| *b == b'\n') else { return Ok(None); };
    ensure!(end + 1 == buffer.len(), "extra backup-lock response rows");
    let row = std::str::from_utf8(&buffer[..end])?;
    ensure!(!row.chars().any(|c| c.is_control() && c != '\t'), "invalid backup-lock response delimiter");
    let fields: Vec<String> = row.split('\t').map(str::to_owned).collect();
    ensure!(fields.len() == columns && fields.first().map(String::as_str) == Some(token), "unexpected backup-lock acknowledgment");
    Ok(Some(fields))
}

impl BackupLock {
    pub fn acquire(bins: &Binaries, runtime: &Path, identity: &Identity, datadir: &Path, marker: &str) -> Result<Self> {
        root()?;
        lock_uuid(marker)?;
        let (expected, runtime) = paths(datadir, runtime)?;
        let stderr = capture_file(&runtime)?;
        let mut cmd = command(&bins.client);
        cmd.args(["--no-defaults", "--protocol=SOCKET"])
            .arg(format!("--socket={}", runtime.join("server.sock").display()))
            .arg(format!("--user={}", identity.user))
            .args(["--batch", "--raw", "--skip-column-names", "--skip-reconnect", "--skip-force", "--unbuffered", "--silent", "--connect-timeout=2"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr.try_clone()?);
        as_identity(&mut cmd, identity)?;
        let child = cmd.spawn().context("spawn backup-lock MariaDB client")?;
        let mut guard = Self { wait_ms: 0, child, stderr, held: false, cleaned: false };
        let setup = (|| -> Result<()> {
            let fd = guard.child.stdout.as_ref().context("missing backup-lock stdout")?.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            ensure!(flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0,
                "make backup-lock stdout nonblocking: {}", std::io::Error::last_os_error());
            let token = lock_token()?;
            let query = format!("SET SESSION lock_wait_timeout=3;\nSET SESSION max_statement_time=5;\nSET SESSION wait_timeout=15;\nSELECT '{token}', @@datadir, (SELECT id FROM branchctl_meta.identity);\n");
            let row = guard.exchange(&query, &token, 3)?;
            let reported = Path::new(&row[1]);
            ensure!(reported.is_absolute() && fs::canonicalize(reported)? == expected, "backup-lock server has an unexpected datadir");
            ensure!(row[2] == marker, "backup-lock server identity marker mismatch");
            let token = lock_token()?;
            let started = Instant::now();
            guard.exchange(&format!("BACKUP STAGE START;\nBACKUP STAGE BLOCK_COMMIT;\nSELECT '{token}';\n"), &token, 1)?;
            guard.wait_ms = started.elapsed().as_millis();
            guard.held = true;
            Ok(())
        })();
        setup?;
        Ok(guard)
    }

    fn errors(&mut self) -> String {
        let read = (|| -> std::io::Result<String> {
            self.stderr.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            (&mut self.stderr).take(65536).read_to_end(&mut bytes)?;
            Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
        })();
        read.unwrap_or_else(|error| format!("cannot read client stderr: {error}"))
    }

    fn exchange(&mut self, query: &str, token: &str, columns: usize) -> Result<Vec<String>> {
        let result = (|| -> Result<Vec<String>> {
            ensure!(self.child.try_wait()?.is_none(), "backup-lock client already exited");
            let stdin = self.child.stdin.as_mut().context("backup-lock stdin closed")?;
            stdin.write_all(query.as_bytes()).context("write backup-lock SQL")?;
            stdin.flush()?;
            let deadline = Instant::now() + Duration::from_secs(7);
            let mut buffer = Vec::new();
            loop {
                ensure!(self.child.try_wait()?.is_none(), "backup-lock client exited before acknowledgment");
                let remaining = deadline.saturating_duration_since(Instant::now());
                ensure!(!remaining.is_zero(), "backup-lock acknowledgment timed out");
                let fd = self.child.stdout.as_ref().context("missing backup-lock stdout")?.as_raw_fd();
                let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                let rc = unsafe { libc::poll(&mut poll, 1, remaining.as_millis().min(50) as i32) };
                if rc < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted { continue; }
                    return Err(error).context("poll backup-lock client");
                }
                if rc == 0 { continue; }
                let mut bytes = [0u8; 1024];
                let count = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
                if count < 0 {
                    let error = std::io::Error::last_os_error();
                    if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) { continue; }
                    return Err(error).context("read backup-lock client");
                }
                ensure!(count > 0, "backup-lock client closed stdout before acknowledgment");
                if let Some(row) = lock_row(&mut buffer, &bytes[..count as usize], token, columns)? {
                    ensure!(self.child.try_wait()?.is_none(), "backup-lock client exited at acknowledgment");
                    return Ok(row);
                }
            }
        })();
        result.with_context(|| format!("backup-lock session failed; client stderr: {}", self.errors()))
    }

    pub fn check_held(&mut self) -> Result<()> {
        ensure!(self.held, "backup-lock session is not confirmed held");
        self.held = false;
        let token = lock_token()?;
        self.exchange(&format!("SELECT '{token}';\n"), &token, 1)?;
        self.held = true;
        Ok(())
    }

    fn wait_exit(&mut self, timeout: Duration) -> Result<Option<ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? { return Ok(Some(status)); }
            if Instant::now() >= deadline { return Ok(None); }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn close(&mut self) -> Result<()> {
        self.cleaned = true;
        self.held = false;
        self.child.stdin.take();
        if let Some(status) = self.wait_exit(Duration::from_secs(6))? {
            ensure!(status.success(), "backup-lock client failed ({status}): {}", self.errors());
            return Ok(());
        }
        if self.child.try_wait()?.is_none() {
            let rc = unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            ensure!(rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH), "cannot SIGTERM backup-lock client PID {}", self.child.id());
        }
        let exited = self.wait_exit(Duration::from_millis(500))?.is_some();
        ensure!(exited, "backup-lock helper PID {} will not exit; no forced termination attempted", self.child.id());
        bail!("backup-lock helper PID {} required SIGTERM after EOF", self.child.id())
    }

    pub fn release(mut self) -> Result<()> {
        let result = (|| -> Result<()> {
            ensure!(self.held, "backup-lock session is not confirmed held");
            self.held = false;
            let token = lock_token()?;
            self.exchange(&format!("BACKUP STAGE END;\nSELECT '{token}';\n"), &token, 1)?;
            Ok(())
        })();
        let closed = self.close();
        if let Err(error) = &closed { eprintln!("warning: {error:#}"); }
        result.and(closed)
    }
}

impl Drop for BackupLock {
    fn drop(&mut self) {
        if !self.cleaned {
            if let Err(error) = self.close() {
                eprintln!("warning: backup-lock client PID {} cleanup: {error:#}", self.child.id());
            }
        }
    }
}

pub fn sql(bins: &Binaries, runtime: &Path, identity: &Identity, query: &str) -> Result<String> {
    sql_timeout(bins, runtime, identity, query, Duration::from_secs(30))
}

pub fn flush_innodb_dirty_pages(bins: &Binaries, runtime: &Path, identity: &Identity) -> Result<()> {
    sql(bins, runtime, identity, "SET GLOBAL innodb_log_checkpoint_now = ON")?;
    Ok(())
}

pub fn start_pageserver(ps_bin: &Path, socket: &Path, data_dir: &Path, runtime: &Path, identity: &Identity) -> Result<Process> {
    root()?;
    let log = log_file(&runtime.join("pageserver.log"))?;
    let mut cmd = command(ps_bin);
    cmd.arg("--socket")
        .arg(socket)
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--user")
        .arg(&identity.user)
        .stdout(log.try_clone()?)
        .stderr(log);
    let mut child = cmd.spawn().context("spawn mdb_pageserver")?;
    let pid = child.id();
    let (start_ticks, state) = proc_stat(pid)?.context("mdb_pageserver exited immediately")?;
    if state == 'Z' || state == 'X' || child.try_wait()?.is_some() {
        let _ = child.try_wait();
        bail!("mdb_pageserver exited during startup");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if crate::protocol::ping(socket).is_ok() {
            return Ok(Process { pid, start_ticks });
        }
        ensure!(child.try_wait()?.is_none(), "mdb_pageserver exited before socket became ready");
        thread::sleep(Duration::from_millis(20));
    }
    bail!("mdb_pageserver readiness timed out")
}

pub fn is_pageserver_alive(process: &Process) -> Result<bool> {
    let Some((ticks, state)) = proc_stat(process.pid)? else { return Ok(false); };
    Ok(ticks == process.start_ticks && state != 'Z' && state != 'X')
}

pub fn stop_pageserver(process: &Process, socket: &Path) -> Result<()> {
    if !is_pageserver_alive(process)? {
        return Ok(());
    }
    let rc = unsafe { libc::kill(process.pid as i32, libc::SIGTERM) };
    ensure!(rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH), "failed to SIGTERM mdb_pageserver");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !is_pageserver_alive(process)? {
            reap(process)?;
            let _ = fs::remove_file(socket);
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    bail!("mdb_pageserver did not stop within 10 seconds")
}

pub fn wait_ready(process: &Process, bins: &Binaries, datadir: &Path, runtime: &Path, identity: &Identity) -> Result<()> {
    root()?;
    let expected = directory(datadir)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_error = String::from("no successful SQL response");
    loop {
        ensure!(is_alive(process, bins, datadir, runtime)?, "MariaDB exited before readiness; inspect server logs");
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { bail!("MariaDB readiness timed out: {last_error}"); }
        match sql_timeout(bins, runtime, identity, "SELECT @@datadir", remaining.min(Duration::from_secs(3))) {
            Ok(output) => {
                let reported = Path::new(output.trim_end_matches(['\r', '\n']));
                ensure!(reported.is_absolute(), "server returned a non-absolute datadir");
                ensure!(fs::canonicalize(reported)? == expected, "connected server has an unexpected datadir");
                ensure!(is_alive(process, bins, datadir, runtime)?, "MariaDB exited during readiness");
                return Ok(());
            }
            Err(error) => last_error = error.to_string(),
        }
        thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn reap(process: &Process) -> Result<()> {
    let Some((ticks, state)) = proc_stat(process.pid)? else { return Ok(()); };
    if ticks != process.start_ticks || (state != 'Z' && state != 'X') {
        return Ok(());
    }
    let rc = unsafe { libc::waitpid(process.pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
    if rc == -1 {
        let err = std::io::Error::last_os_error();
        ensure!(err.raw_os_error() == Some(libc::ECHILD), "waitpid failed: {err}");
    }
    Ok(())
}

pub fn stop(process: &Process, bins: &Binaries, datadir: &Path, runtime: &Path) -> Result<()> {
    root()?;
    ensure!(is_alive(process, bins, datadir, runtime)?, "server already exited; a clean shutdown cannot be confirmed");
    let mut log = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(runtime.join("server.err"))?;
    ensure!(log.metadata()?.is_file(), "error log must be a regular file");
    let offset = log.seek(SeekFrom::End(0))?;
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, process.pid, 0u32) };
    if raw < 0 {
        let error = std::io::Error::last_os_error();
        return Err(error).context("pidfd_open required for confirmed safe shutdown");
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    ensure!(is_alive(process, bins, datadir, runtime)?, "server exited before graceful shutdown could be requested");
    let rc = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), libc::SIGTERM, std::ptr::null::<libc::siginfo_t>(), 0u32) };
    if rc < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) { return Err(error).context("send graceful MariaDB shutdown"); }
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if !is_alive(process, bins, datadir, runtime)? {
            reap(process)?;
            log.seek(SeekFrom::Start(offset))?;
            let mut shutdown = String::new();
            log.take(1024 * 1024).read_to_string(&mut shutdown)?;
            ensure!(shutdown.lines().any(|line| line.ends_with(": Shutdown complete")), "server exited without a new clean-shutdown marker; resources retained for inspection");
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "MariaDB did not stop within 60 seconds; no forced termination attempted");
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_backup_lock_acknowledgments_in_fragments() {
        let mut buffer = Vec::new();
        assert!(lock_row(&mut buffer, b"fresh", "fresh-token", 1).unwrap().is_none());
        assert_eq!(lock_row(&mut buffer, b"-token\n", "fresh-token", 1).unwrap().unwrap(), ["fresh-token"]);
        let row = lock_row(&mut Vec::new(), b"ack\t/lab/data/\t01234567-89ab-cdef-0123-456789abcdef\n", "ack", 3).unwrap().unwrap();
        assert_eq!(row[1], "/lab/data/");
        assert_eq!(row[2], "01234567-89ab-cdef-0123-456789abcdef");
    }

    #[test]
    fn rejects_malformed_backup_lock_acknowledgments() {
        for bytes in [b"old\n".as_slice(), b"ack\r\n", b"ack\tother\n", b"\n", b"ack\nack\n", b"ack\ntrailing", b"ack\0\n", b"ack\xff\n"] {
            assert!(lock_row(&mut Vec::new(), bytes, "ack", 1).is_err(), "{bytes:?}");
        }
        assert!(lock_row(&mut Vec::new(), b"ack\t/data\n", "ack", 3).is_err());
        assert!(lock_row(&mut Vec::new(), b"ack\t/data\tmarker\textra\n", "ack", 3).is_err());
    }

    #[test]
    fn bounds_backup_lock_response_buffers() {
        let mut buffer = Vec::new();
        assert!(lock_row(&mut buffer, &vec![b'a'; 8192], "ack", 1).unwrap().is_none());
        assert!(lock_row(&mut buffer, b"\n", "ack", 1).is_err());
        assert!(lock_row(&mut Vec::new(), &vec![b'a'; 8193], "ack", 1).is_err());
        let token = "a".repeat(8191);
        assert!(lock_row(&mut Vec::new(), format!("{token}\n").as_bytes(), &token, 1).unwrap().is_some());
    }

    #[test]
    fn backup_lock_fails_closed_after_client_exit() {
        let runtime = std::env::temp_dir().join(format!("backup-lock-test-{}", lock_token().unwrap()));
        fs::create_dir(&runtime).unwrap();
        let stderr = capture_file(&runtime).unwrap();
        let mut child = command(Path::new("/usr/bin/true")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr.try_clone().unwrap()).spawn().unwrap();
        assert!(child.wait().unwrap().success());
        let mut guard = BackupLock { wait_ms: 0, child, stderr, held: true, cleaned: false };
        assert!(guard.check_held().is_err());
        assert!(!guard.held);
        assert!(guard.release().is_err());
        fs::remove_dir(runtime).unwrap();
    }

    #[test]
    fn validates_backup_lock_uuid_markers() {
        assert!(lock_uuid("01234567-89ab-cdef-0123-456789ABCDEF").is_ok());
        for marker in ["", "0123456789ab-cdef-0123-456789abcdef", "01234567_89ab-cdef-0123-456789abcdef", "01234567-89ab-cdef-0123-456789abcdeg", "01234567-89ab-cdef-0123-456789abcde'", "'; UNLOCK TABLES; --", "01234567-89ab-cdef-0123-456789abcdef\n"] {
            assert!(lock_uuid(marker).is_err());
        }
    }

    #[test]
    fn parses_stat_with_spaces_and_parentheses() {
        let mut fields = vec!["S".to_owned()];
        fields.extend((4..=21).map(|n| n.to_string()));
        fields.push("987654".to_owned());
        fields.push("23".to_owned());
        let text = format!("321 (a strange ) process (name)) {}", fields.join(" "));
        assert_eq!(parse_stat(&text).unwrap(), (987654, 'S'));
        assert!(parse_stat("321 (truncated) S 1").is_err());
        assert!(parse_stat("no command delimiter").is_err());
    }

    #[test]
    fn escapes_option_paths_and_rejects_injection() {
        assert_eq!(quoted(Path::new("/a path/with\\slash/\"quote")).unwrap(), "\"/a path/with\\\\slash/\\\"quote\"");
        for path in ["/tmp/a\n[mariadbd]", "/tmp/a\rfoo", "/tmp/a\0foo", "/tmp/a\tfoo"] {
            assert!(quoted(Path::new(path)).is_err());
        }
        let text = config(Path::new("/lab/data"), Path::new("/lab/run")).unwrap();
        assert!(text.contains("skip-networking\n"));
        assert!(!text.contains("skip-grant-tables"));
        assert!(text.contains("datadir=\"/lab/data\"\n"));
    }

    #[test]
    fn refuses_root_unknown_and_invalid_users() {
        assert!(Identity::lookup("root").is_err());
        assert!(Identity::lookup("mariadb_branching_no_such_user_987654321").is_err());
        for name in ["", "-root", "a\nb", "a/b", "a\0b", "a b"] {
            assert!(Identity::lookup(name).is_err());
        }
    }

    #[test]
    fn parses_matching_mariadb_versions() {
        assert_eq!(version("mariadbd  Ver 13.2.2-MariaDB for debian-linux-gnu").unwrap(), "13.2.2");
        assert_eq!(version("mariadb from 13.2.2-MariaDB, client 15.2").unwrap(), "13.2.2");
        assert!(version("mysql Ver 8.0.1").is_err());
        assert!(version("MariaDB unknown").is_err());
    }
}
