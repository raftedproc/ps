mod protocol;
mod server;
mod storage;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use server::{Binaries, Identity, Process};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

#[derive(Parser)]
#[command(name = "branchctl", version, about = "Isolated MariaDB offline and online branching on file-backed Btrfs")]
struct Cli {
    #[arg(long)]
    root: PathBuf,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    Init {
        #[arg(long, required_unless_present = "pageserver", value_parser = clap::value_parser!(u64).range(1024..=1048576))]
        size_mib: Option<u64>,
        #[arg(long, help = "Use InnoDB Pageserver backend instead of loop-backed Btrfs")]
        pageserver: bool,
        #[arg(long, default_value = "mysql")]
        user: String,
        #[arg(long, default_value = "/usr/sbin/mariadbd")]
        server: PathBuf,
        #[arg(long, default_value = "/usr/bin/mariadb-install-db")]
        install_db: PathBuf,
        #[arg(long, default_value = "/usr/bin/mariadb")]
        client: PathBuf,
    },
    Start { #[arg(value_parser = parse_name)] name: String },
    Stop { #[arg(value_parser = parse_name)] name: String },
    Snapshot {
        #[arg(value_parser = parse_name)] name: String,
        #[arg(long, default_value = "main", value_parser = parse_name)] from: String,
        #[arg(long, help = "Take a crash-consistent snapshot without restarting the source")]
        online: bool,
        #[arg(long, help = "Branch/snapshot at a specific historical LSN (Pageserver backend only)")]
        lsn: Option<u64>,
    },
    Branch { #[command(subcommand)] action: BranchAction },
    Replica { #[command(subcommand)] action: ReplicaAction },
    Sql {
        #[arg(value_parser = parse_name)]
        name: String,
        query: String,
    },
    Compact,
    List,
    Status,
    Mount,
    Unmount,
}

#[derive(Subcommand)]
enum BranchAction {
    Create {
        #[arg(value_parser = parse_name)] name: String,
        #[arg(long, default_value = "main", value_parser = parse_name)] from: String,
        #[arg(long, help = "Take a crash-consistent snapshot without restarting the source")]
        online: bool,
        #[arg(long, help = "Branch/snapshot at a specific historical LSN (Pageserver backend only)")]
        lsn: Option<u64>,
    },
}

#[derive(Subcommand)]
enum ReplicaAction {
    Create {
        #[arg(value_parser = parse_name)] name: String,
        #[arg(long, default_value = "main", value_parser = parse_name)] of: String,
    },
}

fn parse_name(value: &str) -> std::result::Result<String, String> {
    storage::validate_name(value).map_err(|e| e.to_string())?;
    Ok(value.to_owned())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lab {
    format: u32,
    root: PathBuf,
    phase: String,
    #[serde(default)]
    pageserver: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pageserver_process: Option<Process>,
    #[serde(default)]
    next_timeline_id: u64,
    image_inode: u64,
    image_device: u64,
    filesystem_uuid: Option<String>,
    loop_device: Option<PathBuf>,
    binaries: Binaries,
    identity: Identity,
    instances: BTreeMap<String, Instance>,
    snapshots: BTreeMap<String, Snapshot>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    marker: String,
    phase: String,
    process: Option<Process>,
    origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeline_id: Option<u64>,
    #[serde(default)]
    replica: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    source: String,
    marker: String,
    phase: String,
    #[serde(default)]
    online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock_wait_ms: Option<u128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock_held_ms: Option<u128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeline_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch_lsn: Option<u64>,
}

struct LockedLab {
    state: Lab,
    _lock: File,
}

impl Lab {
    fn mountpoint(&self) -> PathBuf { self.root.join("fs") }
    fn ps_socket(&self) -> PathBuf { self.root.join("run/ps.sock") }
    fn ps_data_dir(&self) -> PathBuf { self.mountpoint().join("ps_data") }
    fn datadir(&self, name: &str) -> PathBuf { self.mountpoint().join("instances").join(name) }
    fn runtime(&self, name: &str) -> PathBuf { self.root.join("run").join(name) }
    fn snapshot_path(&self, name: &str) -> PathBuf { self.mountpoint().join("snapshots").join(name) }
    fn save(&self) -> Result<()> {
        storage::atomic_write(&self.root.join("state.json"), &serde_json::to_vec_pretty(self)?, 0o600)
    }
    fn verify_storage(&self) -> Result<()> {
        ensure!(self.phase == "ready", "lab is not ready ({}); resources are retained for inspection", self.phase);
        if self.pageserver {
            let proc = self.pageserver_process.as_ref().context("pageserver process not recorded")?;
            ensure!(server::is_pageserver_alive(proc)?, "mdb_pageserver is not alive");
            protocol::ping(&self.ps_socket())?;
            return Ok(());
        }
        self.verify_mount()
    }
    fn verify_mount(&self) -> Result<()> {
        let image = self.root.join("disk.img");
        let meta = fs::symlink_metadata(&image)?;
        ensure!(meta.is_file() && meta.nlink() == 1 && meta.ino() == self.image_inode && meta.dev() == self.image_device,
            "image identity changed; refusing operation");
        storage::check_loop(self.loop_device.as_deref().context("loop device not recorded")?, &image)?;
        storage::check_mount(&self.mountpoint(), self.filesystem_uuid.as_deref().context("filesystem UUID not recorded")?)
    }
    fn verify_binaries(&self) -> Result<()> {
        let current = Binaries::discover(&self.binaries.server, &self.binaries.install_db, &self.binaries.client)?;
        ensure!(current.version == self.binaries.version, "MariaDB version changed; refusing implicit upgrade");
        Ok(())
    }
    fn alive(&self, name: &str) -> Result<bool> {
        let entry = self.instances.get(name).context("unknown instance")?;
        match &entry.process {
            Some(process) => server::is_alive(process, &self.binaries, &self.datadir(name), &self.runtime(name)),
            None => Ok(false),
        }
    }
    fn start(&mut self, name: &str) -> Result<()> {
        self.verify_storage()?;
        self.verify_binaries()?;
        let entry = self.instances.get(name).context("unknown instance")?;
        ensure!(matches!(entry.phase.as_str(), "stopped" | "cloned" | "ready" | "starting"), "instance is {}; inspect retained resources before recovery", entry.phase);
        ensure!(!self.alive(name)?, "instance is already running");
        let crashed = entry.process.is_some();
        let is_replica = entry.replica;
        validate_datadir(&self.datadir(name))?;
        if self.pageserver && crashed {
            let log_path = self.datadir(name).join("ib_logfile0");
            if log_path.exists() {
                let f = OpenOptions::new().write(true).truncate(true).custom_flags(libc::O_NOFOLLOW).open(&log_path)?;
                f.sync_all()?;
            }
        }
        let tl_id = self.instances[name].timeline_id;
        let ps_sock = self.pageserver.then(|| self.ps_socket());
        server::configure_with_ps(&self.binaries, &self.datadir(name), &self.runtime(name), &self.identity, ps_sock.as_deref(), tl_id, is_replica)?;
        let entry = self.instances.get_mut(name).unwrap();
        entry.phase = "starting".into();
        entry.process = None;
        self.save()?;
        let process = server::start(&self.binaries, &self.datadir(name), &self.runtime(name), &self.identity)?;
        self.instances.get_mut(name).unwrap().process = Some(process);
        self.save()?;
        let process = self.instances[name].process.as_ref().unwrap();
        server::wait_ready(process, &self.binaries, &self.datadir(name), &self.runtime(name), &self.identity)?;
        let marker = server::sql(&self.binaries, &self.runtime(name), &self.identity,
            "SELECT id FROM branchctl_meta.identity")?;
        ensure!(marker.trim() == self.instances[name].marker, "database identity marker mismatch");
        let plugins = server::sql(&self.binaries, &self.runtime(name), &self.identity, "SELECT COUNT(*) FROM mysql.plugin")?;
        ensure!(plugins.trim() == "0", "installed plugins are unsupported in the isolated MVP");
        self.instances.get_mut(name).unwrap().phase = "ready".into();
        self.save()
    }
    fn stop(&mut self, name: &str) -> Result<()> {
        self.verify_storage()?;
        let entry = self.instances.get(name).context("unknown instance")?;
        if let Some(process) = &entry.process {
            ensure!(self.alive(name)?, "instance already exited unexpectedly; start it to recover before a clean shutdown");
            server::stop(process, &self.binaries, &self.datadir(name), &self.runtime(name))?;
        } else {
            ensure!(entry.phase == "stopped", "no recorded process for {}; inspect its PID file before recovery", entry.phase);
        }
        let entry = self.instances.get_mut(name).unwrap();
        entry.process = None;
        entry.phase = "stopped".into();
        self.save()
    }
    fn capture(&mut self, name: &str, source: &str, online: bool, target_lsn: Option<u64>) -> Result<()> {
        self.verify_storage()?;
        if target_lsn.is_some() {
            ensure!(self.pageserver, "--lsn is only supported on the Pageserver backend");
        }
        if let Some(existing) = self.snapshots.get(name) {
            bail!("snapshot {name} already exists in phase {}; retained for inspection", existing.phase);
        }
        ensure!(!self.snapshot_path(name).exists(), "snapshot path already exists; retained for inspection");
        if !online { validate_datadir(&self.datadir(source))?; }
        let entry = self.instances.get(source).context("unknown source instance")?;
        ensure!(matches!(entry.phase.as_str(), "stopped" | "ready"), "source is not in a stable managed state");
        let marker = entry.marker.clone();
        if online { return self.capture_online(name, source, marker, target_lsn); }
        let was_running = self.alive(source)?;
        ensure!(was_running || entry.phase == "stopped", "source exited unexpectedly; start it to recover before an offline snapshot");
        let started = Instant::now();
        if was_running { self.stop(source)?; }
        let result = (|| -> Result<()> {
            validate_datadir(&self.datadir(source))?;
            if self.pageserver {
                let src_tl = self.instances[source].timeline_id.context("missing source timeline_id")?;
                let snap_tl = self.next_timeline_id;
                self.next_timeline_id += 1;
                self.snapshots.insert(name.into(), Snapshot { source: source.into(), marker, phase: "creating".into(), online: false, lock_wait_ms: None, lock_held_ms: None, timeline_id: Some(snap_tl), branch_lsn: None });
                self.save()?;
                let branch_lsn = protocol::branch_create(&self.ps_socket(), src_tl, snap_tl, target_lsn.unwrap_or(0))?;
                let spaces = protocol::list_spaces(&self.ps_socket(), snap_tl, branch_lsn)?;
                let frms = protocol::list_frms(&self.ps_socket(), snap_tl, branch_lsn)?;
                storage::materialize_pageserver_dir(&self.datadir(source), &self.snapshot_path(name), &spaces, &frms, target_lsn.is_some(), self.identity.uid, self.identity.gid)?;
                let snap = self.snapshots.get_mut(name).unwrap();
                snap.branch_lsn = Some(branch_lsn);
                snap.phase = "ready".into();
                self.save()
            } else {
                self.snapshots.insert(name.into(), Snapshot { source: source.into(), marker, phase: "creating".into(), online: false, lock_wait_ms: None, lock_held_ms: None, timeline_id: None, branch_lsn: None });
                self.save()?;
                storage::snapshot(&self.datadir(source), &self.snapshot_path(name), true)?;
                self.snapshots.get_mut(name).unwrap().phase = "ready".into();
                self.save()
            }
        })();
        let restart = if was_running { self.start(source) } else { Ok(()) };
        eprintln!("offline shutdown/snapshot/restart: {} ms", started.elapsed().as_millis());
        match (result, restart) {
            (Err(snapshot), Err(restart)) => bail!("snapshot failed: {snapshot:#}; source restart also failed: {restart:#}"),
            (Err(error), _) => Err(error),
            (_, Err(error)) => Err(error.context("snapshot retained, but source restart failed")),
            _ => Ok(()),
        }
    }
    fn capture_online(&mut self, name: &str, source: &str, marker: String, target_lsn: Option<u64>) -> Result<()> {
        self.verify_binaries()?;
        ensure!(self.binaries.version == "13.2.2", "online snapshots are currently supported only for the verified MariaDB 13.2.2 version");
        ensure!(self.instances[source].phase == "ready" && self.alive(source)?, "online snapshot requires a running ready source");
        if self.pageserver {
            validate_datadir(&self.datadir(source))?;
            let src_tl = self.instances[source].timeline_id.context("missing source timeline_id")?;
            let snap_tl = self.next_timeline_id;
            self.next_timeline_id += 1;
            self.snapshots.insert(name.into(), Snapshot { source: source.into(), marker, phase: "creating".into(), online: true, lock_wait_ms: Some(0), lock_held_ms: Some(0), timeline_id: Some(snap_tl), branch_lsn: None });
            self.save()?;
            let branch_lsn = protocol::branch_create(&self.ps_socket(), src_tl, snap_tl, target_lsn.unwrap_or(0))?;
            let spaces = protocol::list_spaces(&self.ps_socket(), snap_tl, branch_lsn)?;
            let frms = protocol::list_frms(&self.ps_socket(), snap_tl, branch_lsn)?;
            storage::materialize_pageserver_dir(&self.datadir(source), &self.snapshot_path(name), &spaces, &frms, target_lsn.is_some(), self.identity.uid, self.identity.gid)?;
            let snap = self.snapshots.get_mut(name).unwrap();
            snap.branch_lsn = Some(branch_lsn);
            snap.phase = "ready".into();
            return self.save();
        }
        let mut guard = server::BackupLock::acquire(&self.binaries, &self.runtime(source), &self.identity, &self.datadir(source), &marker)?;
        let held = Instant::now();
        let wait_ms = guard.wait_ms;
        let operation = (|| -> Result<()> {
            let settings = server::sql(&self.binaries, &self.runtime(source), &self.identity,
                "SELECT @@global.innodb_flush_log_at_trx_commit, @@global.log_bin")?;
            ensure!(settings.trim() == "1\t0", "online snapshot requires innodb_flush_log_at_trx_commit=1 and binary logging disabled");
            let plugins = server::sql(&self.binaries, &self.runtime(source), &self.identity, "SELECT COUNT(*) FROM mysql.plugin")?;
            ensure!(plugins.trim() == "0", "online snapshot does not support installed plugins");
            let engines = server::sql(&self.binaries, &self.runtime(source), &self.identity,
                "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA NOT IN ('information_schema','performance_schema','sys') AND TABLE_TYPE='BASE TABLE' AND ENGINE NOT IN ('InnoDB','Aria','MyISAM','CSV')")?;
            ensure!(engines.trim() == "0", "online snapshot contains an unsupported storage engine");
            validate_datadir(&self.datadir(source))?;
            if self.pageserver {
                server::flush_innodb_dirty_pages(&self.binaries, &self.runtime(source), &self.identity)?;
                let src_tl = self.instances[source].timeline_id.context("missing source timeline_id")?;
                let snap_tl = self.next_timeline_id;
                self.next_timeline_id += 1;
                self.snapshots.insert(name.into(), Snapshot { source: source.into(), marker, phase: "creating".into(), online: true, lock_wait_ms: Some(wait_ms), lock_held_ms: None, timeline_id: Some(snap_tl), branch_lsn: None });
                self.save()?;
                guard.check_held()?;
                let branch_lsn = protocol::branch_create(&self.ps_socket(), src_tl, snap_tl, target_lsn.unwrap_or(0))?;
                let spaces = protocol::list_spaces(&self.ps_socket(), snap_tl, branch_lsn)?;
                let frms = protocol::list_frms(&self.ps_socket(), snap_tl, branch_lsn)?;
                storage::materialize_pageserver_dir(&self.datadir(source), &self.snapshot_path(name), &spaces, &frms, target_lsn.is_some(), self.identity.uid, self.identity.gid)?;
                self.snapshots.get_mut(name).unwrap().branch_lsn = Some(branch_lsn);
                guard.check_held()?;
            } else {
                self.snapshots.insert(name.into(), Snapshot { source: source.into(), marker, phase: "creating".into(), online: true, lock_wait_ms: Some(wait_ms), lock_held_ms: None, timeline_id: None, branch_lsn: None });
                self.save()?;
                guard.check_held()?;
                storage::snapshot(&self.datadir(source), &self.snapshot_path(name), true)?;
                guard.check_held()?;
            }
            ensure!(self.alive(source)?, "source exited during online snapshot");
            Ok(())
        })();
        let released = guard.release();
        let held_ms = held.elapsed().as_millis();
        let ready = operation.is_ok() && released.is_ok();
        if let Some(snapshot) = self.snapshots.get_mut(name) {
            snapshot.phase = if ready { "ready" } else { "failed" }.into();
            snapshot.lock_held_ms = Some(held_ms);
            self.save().with_context(|| format!("persist online snapshot outcome; snapshot result: {operation:?}; release result: {released:?}"))?;
        }
        eprintln!("online backup lock wait: {wait_ms} ms; held through snapshot/release: {held_ms} ms");
        match (operation, released) {
            (Err(snapshot), Err(release)) => bail!("online snapshot failed: {snapshot:#}; backup session release also failed: {release:#}"),
            (Err(error), _) => Err(error),
            (_, Err(error)) => Err(error.context("snapshot not published because backup-session release could not be confirmed")),
            _ => Ok(()),
        }
    }
    fn branch(&mut self, name: &str, source: &str, online: bool, target_lsn: Option<u64>) -> Result<()> {
        self.verify_storage()?;
        ensure!(!self.instances.contains_key(name) && !self.datadir(name).exists() && !self.runtime(name).exists(), "branch already exists");
        let snapshot_name = format!("s{}", fresh_id()?.replace('-', "").get(..24).unwrap());
        storage::validate_name(&snapshot_name)?;
        self.capture(&snapshot_name, source, online, target_lsn)?;
        let marker = self.snapshots[&snapshot_name].marker.clone();
        if self.pageserver {
            let snap_tl = self.snapshots[&snapshot_name].timeline_id.context("missing snapshot timeline_id")?;
            let branch_tl = self.next_timeline_id;
            self.next_timeline_id += 1;
            self.instances.insert(name.into(), Instance { marker, phase: "cloning".into(), process: None, origin: Some(snapshot_name.clone()), timeline_id: Some(branch_tl), replica: false });
            self.save()?;
            let branch_lsn = protocol::branch_create(&self.ps_socket(), snap_tl, branch_tl, 0)?;
            let spaces = protocol::list_spaces(&self.ps_socket(), branch_tl, branch_lsn)?;
            let frms = protocol::list_frms(&self.ps_socket(), branch_tl, branch_lsn)?;
            storage::materialize_pageserver_dir(&self.snapshot_path(&snapshot_name), &self.datadir(name), &spaces, &frms, target_lsn.is_some(), self.identity.uid, self.identity.gid)?;
            storage::create_dir(&self.runtime(name), 0o700)?;
            server::configure_with_ps(&self.binaries, &self.datadir(name), &self.runtime(name), &self.identity, Some(&self.ps_socket()), Some(branch_tl), false)?;
        } else {
            self.instances.insert(name.into(), Instance { marker, phase: "cloning".into(), process: None, origin: Some(snapshot_name.clone()), timeline_id: None, replica: false });
            self.save()?;
            storage::snapshot(&self.snapshot_path(&snapshot_name), &self.datadir(name), false)?;
            storage::create_dir(&self.runtime(name), 0o700)?;
            server::configure(&self.binaries, &self.datadir(name), &self.runtime(name), &self.identity)?;
        }
        self.instances.get_mut(name).unwrap().phase = "cloned".into();
        self.save()?;
        self.start(name)
    }
    fn replica_create(&mut self, name: &str, primary: &str) -> Result<()> {
        self.verify_storage()?;
        ensure!(self.pageserver, "replica create is only supported on the Pageserver backend");
        ensure!(!self.instances.contains_key(name) && !self.datadir(name).exists() && !self.runtime(name).exists(), "instance {name} already exists");
        let src_entry = self.instances.get(primary).context("unknown primary instance")?;
        let src_tl = src_entry.timeline_id.context("missing primary timeline_id")?;
        let marker = src_entry.marker.clone();
        self.instances.insert(name.into(), Instance {
            marker,
            phase: "cloning".into(),
            process: None,
            origin: Some(primary.to_owned()),
            timeline_id: Some(src_tl),
            replica: true,
        });
        self.save()?;
        let spaces = protocol::list_spaces(&self.ps_socket(), src_tl, 0)?;
        let frms = protocol::list_frms(&self.ps_socket(), src_tl, 0)?;
        storage::materialize_pageserver_dir(&self.datadir(primary), &self.datadir(name), &spaces, &frms, true, self.identity.uid, self.identity.gid)?;
        storage::create_dir(&self.runtime(name), 0o700)?;
        server::configure_with_ps(&self.binaries, &self.datadir(name), &self.runtime(name), &self.identity, Some(&self.ps_socket()), Some(src_tl), true)?;
        self.instances.get_mut(name).unwrap().phase = "cloned".into();
        self.save()?;
        self.start(name)
    }
    fn compact(&mut self) -> Result<()> {
        self.verify_storage()?;
        ensure!(self.pageserver, "compact is only supported on the Pageserver backend");
        for instance in self.instances.values() {
            if let Some(tl) = instance.timeline_id {
                protocol::compact(&self.ps_socket(), tl)?;
            }
        }
        Ok(())
    }
    fn status(&self) -> Result<serde_json::Value> {
        let storage_error = if self.phase == "unmounted" { None } else { self.verify_storage().err().map(|e| format!("{e:#}")) };
        let mut instances = serde_json::Map::new();
        for (name, instance) in &self.instances {
            let alive = self.alive(name);
            let (max_lsn, put_redo_records, put_page_calls) = if self.pageserver && self.phase == "ready" {
                instance
                    .timeline_id
                    .and_then(|tl| protocol::timeline_stats(&self.ps_socket(), tl).ok())
                    .map_or((None, None, None), |(l, r, p)| (Some(l), Some(r), Some(p)))
            } else {
                (None, None, None)
            };
            instances.insert(name.clone(), serde_json::json!({
                "phase": instance.phase, "running": alive.as_ref().ok(),
                "process_error": alive.err().map(|e| format!("{e:#}")),
                "pid": instance.process.as_ref().map(|p| p.pid), "datadir": self.datadir(name),
                "socket": self.runtime(name).join("server.sock"), "origin": instance.origin,
                "timeline_id": instance.timeline_id, "replica": instance.replica,
                "max_lsn": max_lsn, "put_redo_records": put_redo_records, "put_page_calls": put_page_calls,
            }));
        }
        Ok(serde_json::json!({ "root": self.root, "phase": self.phase,
            "filesystem_uuid": self.filesystem_uuid, "loop_device": self.loop_device,
            "storage_error": storage_error, "mariadb_version": self.binaries.version,
            "instances": instances, "snapshots": self.snapshots }))
    }
    fn mount(&mut self) -> Result<()> {
        ensure!(matches!(self.phase.as_str(), "unmounted" | "mounting"), "explicit mount requires an unmounted or interrupted-mount lab");
        if self.pageserver {
            ensure!(self.instances.values().all(|instance| instance.phase == "stopped" && instance.process.is_none()), "lab has unresolved process state");
            let ps_bin = pageserver_binary()?;
            let ps_proc = server::start_pageserver(&ps_bin, &self.ps_socket(), &self.ps_data_dir(), &self.root.join("run"), &self.identity)?;
            self.pageserver_process = Some(ps_proc);
            self.phase = "ready".into();
            return self.save();
        }
        let image = self.root.join("disk.img");
        let meta = fs::symlink_metadata(&image)?;
        ensure!(meta.is_file() && meta.nlink() == 1 && meta.ino() == self.image_inode && meta.dev() == self.image_device, "image identity changed");
        ensure!(self.instances.values().all(|instance| instance.phase == "stopped" && instance.process.is_none()), "lab has unresolved process state");
        if self.phase == "unmounted" { self.loop_device = None; }
        self.phase = "mounting".into();
        self.save()?;
        if self.loop_device.is_none() {
            self.loop_device = Some(storage::attach_image(&image)?);
            self.save()?;
        }
        storage::check_loop(self.loop_device.as_deref().unwrap(), &image)?;
        if !storage::is_mounted(&self.mountpoint())? {
            storage::mount_image(self.loop_device.as_deref().unwrap(), &self.mountpoint())?;
        }
        self.verify_mount()?;
        self.phase = "ready".into();
        self.save()
    }
    fn unmount(&mut self) -> Result<()> {
        ensure!(matches!(self.phase.as_str(), "ready" | "unmounting"), "explicit unmount requires a ready or interrupted-unmount lab");
        for (name, instance) in &self.instances {
            ensure!(instance.phase == "stopped" && !self.alive(name)?, "stop instance {name} before unmounting");
            ensure!(!self.runtime(name).join("server.sock").exists(), "socket still exists for {name}; inspect before unmounting");
        }
        if self.pageserver {
            if let Some(ref proc) = self.pageserver_process {
                server::stop_pageserver(proc, &self.ps_socket())?;
            }
            self.pageserver_process = None;
            self.phase = "unmounted".into();
            return self.save();
        }
        if storage::is_mounted(&self.mountpoint())? {
            self.verify_mount()?;
            storage::output(storage::command("btrfs").arg("filesystem").arg("sync").arg(self.mountpoint()))?;
            self.phase = "unmounting".into();
            self.save()?;
            storage::output(storage::command("umount").arg(self.mountpoint()))?;
        }
        ensure!(self.phase == "unmounting", "mount unexpectedly disappeared; inspect lab before detaching");
        let image = self.root.join("disk.img");
        let associated = storage::output(storage::command("losetup").arg("--associated").arg(&image))?;
        if !associated.is_empty() {
            storage::check_loop(self.loop_device.as_deref().context("loop device not recorded")?, &image)?;
            storage::output(storage::command("losetup").arg("--detach").arg(self.loop_device.as_ref().unwrap()))?;
        }
        self.loop_device = None;
        self.phase = "unmounted".into();
        self.save()
    }
}

fn fresh_id() -> Result<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/uuid")?.trim().to_owned();
    ensure!(id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'), "invalid UUID source");
    Ok(id)
}

fn validate_datadir(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_dir() && !metadata.file_type().is_symlink(), "datadir must be an ordinary directory");
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        ensure!(!metadata.file_type().is_symlink(), "symlink in datadir is unsupported: {}", entry.path().display());
        ensure!(entry.path().extension().is_none_or(|extension| extension != "isl"), "external tablespace link is unsupported");
        if metadata.is_dir() { validate_datadir(&entry.path())?; }
        else { ensure!(metadata.is_file(), "nonregular datadir entry: {}", entry.path().display()); }
    }
    Ok(())
}

fn canonical_new_root(root: &Path) -> Result<PathBuf> {
    ensure!(root.is_absolute(), "--root must be absolute");
    ensure!(root.components().all(|part| matches!(part, Component::RootDir | Component::Normal(_))), "--root must not contain traversal components");
    let parent = root.parent().context("invalid lab root")?.canonicalize()?;
    let root = parent.join(root.file_name().context("invalid lab root")?);
    ensure!(!root.try_exists()? && fs::symlink_metadata(&root).is_err(), "lab root already exists; refusing to modify it");
    ensure!(root.as_os_str().as_encoded_bytes().len() <= 48, "lab root is too long for Unix sockets (maximum 48 bytes)");
    Ok(root)
}

fn open_lock(root: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(root.join("lock"))?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.uid() == 0 && meta.nlink() == 1, "invalid lab lock");
    file.try_lock().map_err(|e| anyhow::anyhow!("lab is busy or cannot be locked: {e}"))?;
    Ok(file)
}

fn load(root: &Path) -> Result<LockedLab> {
    ensure!(root.is_absolute(), "--root must be absolute");
    let root_meta = fs::symlink_metadata(root).context("lab does not exist")?;
    ensure!(root_meta.is_dir() && !root_meta.file_type().is_symlink() && root_meta.uid() == 0 && root_meta.mode() & 0o022 == 0, "untrusted lab root");
    let root = root.canonicalize()?;
    let lock = open_lock(&root)?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(root.join("state.json"))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o077 == 0 && metadata.len() < 1024 * 1024, "untrusted lab manifest");
    let state: Lab = serde_json::from_reader(file)?;
    ensure!(state.format == 1 && state.root == root, "manifest format/root mismatch");
    ensure!(state.identity.uid != 0, "server user must not be root");
    for name in state.instances.keys().chain(state.snapshots.keys()) { storage::validate_name(name)?; }
    for relative in ["run", "fs"] {
        let path = root.join(relative);
        ensure!(fs::symlink_metadata(&path)?.is_dir() && path.canonicalize()? == path, "lab directory replaced");
    }
    Ok(LockedLab { state, _lock: lock })
}

fn pageserver_binary() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("mdb_pageserver");
            if candidate.exists() {
                return Ok(candidate);
            }
            if let Some(parent) = dir.parent() {
                let candidate2 = parent.join("mdb_pageserver");
                if candidate2.exists() {
                    return Ok(candidate2);
                }
            }
        }
    }
    let fallback = PathBuf::from("/git/mdb-13/tools/pageserver/mdb_pageserver");
    ensure!(fallback.exists(), "mdb_pageserver binary not found");
    Ok(fallback)
}

struct InitOptions<'a> {
    root: &'a Path,
    size_mib: Option<u64>,
    pageserver: bool,
    user: &'a str,
    server: &'a Path,
    install_db: &'a Path,
    client: &'a Path,
}

fn init(options: InitOptions<'_>) -> Result<()> {
    let root = canonical_new_root(options.root)?;
    let binaries = Binaries::discover(options.server, options.install_db, options.client)?;
    let identity = Identity::lookup(options.user)?;
    if !options.pageserver {
        for program in ["btrfs", "mkfs.btrfs", "losetup", "mount", "findmnt", "blkid"] {
            storage::output(storage::command(program).arg("--version"))?;
        }
    }
    storage::create_dir(&root, 0o711)?;
    let lock = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(root.join("lock"))?;
    lock.try_lock().map_err(|e| anyhow::anyhow!("cannot lock new lab: {e}"))?;
    storage::create_dir(&root.join("run"), 0o711)?;
    storage::create_dir(&root.join("fs"), 0o711)?;

    if options.pageserver {
        let ps_bin = pageserver_binary()?;
        storage::create_dir(&root.join("fs/instances"), 0o711)?;
        storage::create_dir(&root.join("fs/snapshots"), 0o700)?;
        storage::create_dir(&root.join("fs/ps_data"), 0o700)?;
        storage::create_dir(&root.join("fs/instances/main"), 0o700)?;
        storage::create_dir(&root.join("run/main"), 0o700)?;
        let root_meta = fs::symlink_metadata(&root)?;
        let ps_proc = server::start_pageserver(&ps_bin, &root.join("run/ps.sock"), &root.join("fs/ps_data"), &root.join("run"), &identity)?;
        let mut state = Lab {
            format: 1,
            root: root.clone(),
            phase: "ready".into(),
            pageserver: true,
            pageserver_process: Some(ps_proc),
            next_timeline_id: 2,
            image_inode: root_meta.ino(),
            image_device: root_meta.dev(),
            filesystem_uuid: None,
            loop_device: None,
            binaries,
            identity,
            instances: BTreeMap::new(),
            snapshots: BTreeMap::new(),
        };
        let ps_sock = state.ps_socket();
        server::configure_with_ps(&state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity, Some(&ps_sock), Some(1), false)?;
        server::initialize_with_ps(&state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity, Some(&ps_sock), Some(1))?;
        let marker = fresh_id()?;
        state.instances.insert("main".into(), Instance { marker: marker.clone(), phase: "starting".into(), process: None, origin: None, timeline_id: Some(1), replica: false });
        state.save()?;
        let process = server::start(&state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity)?;
        state.instances.get_mut("main").unwrap().process = Some(process);
        state.save()?;
        server::wait_ready(state.instances["main"].process.as_ref().unwrap(), &state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity)?;
        server::sql(&state.binaries, &state.runtime("main"), &state.identity,
            &format!("CREATE DATABASE branchctl_meta; CREATE TABLE branchctl_meta.identity (id CHAR(36) PRIMARY KEY) ENGINE=InnoDB; INSERT INTO branchctl_meta.identity VALUES ('{marker}')"))?;
        server::flush_innodb_dirty_pages(&state.binaries, &state.runtime("main"), &state.identity)?;
        state.instances.get_mut("main").unwrap().phase = "ready".into();
        state.save()?;
        println!("{}", serde_json::to_string_pretty(&state.status()?)?);
        return Ok(());
    }

    let size_mib = options.size_mib.context("--size-mib is required for Btrfs backend")?;
    let image = root.join("disk.img");
    storage::allocate_image(&image, size_mib.checked_mul(1024 * 1024).context("image size overflow")?)?;
    let image_metadata = fs::symlink_metadata(&image)?;
    let mut state = Lab { format: 1, root: root.clone(), phase: "image-created".into(),
        pageserver: false, pageserver_process: None, next_timeline_id: 0,
        image_inode: image_metadata.ino(), image_device: image_metadata.dev(),
        filesystem_uuid: None, loop_device: None, binaries, identity,
        instances: BTreeMap::new(), snapshots: BTreeMap::new() };
    state.save()?;
    state.filesystem_uuid = Some(storage::format_image(&image)?);
    state.phase = "formatted".into();
    state.save()?;
    state.loop_device = Some(storage::attach_image(&image)?);
    state.phase = "attached".into();
    state.save()?;
    storage::mount_image(state.loop_device.as_deref().unwrap(), &state.mountpoint())?;
    state.verify_mount()?;
    fs::set_permissions(state.mountpoint(), fs::Permissions::from_mode(0o711))?;
    storage::create_dir(&state.mountpoint().join("instances"), 0o711)?;
    storage::create_dir(&state.mountpoint().join("snapshots"), 0o700)?;
    storage::output(storage::command("btrfs").arg("subvolume").arg("create").arg(state.datadir("main")))?;
    storage::create_dir(&state.runtime("main"), 0o700)?;
    server::configure(&state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity)?;
    server::initialize(&state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity)?;
    let marker = fresh_id()?;
    state.instances.insert("main".into(), Instance { marker: marker.clone(), phase: "starting".into(), process: None, origin: None, timeline_id: None, replica: false });
    state.phase = "ready".into();
    state.save()?;
    let process = server::start(&state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity)?;
    state.instances.get_mut("main").unwrap().process = Some(process);
    state.save()?;
    server::wait_ready(state.instances["main"].process.as_ref().unwrap(), &state.binaries, &state.datadir("main"), &state.runtime("main"), &state.identity)?;
    server::sql(&state.binaries, &state.runtime("main"), &state.identity,
        &format!("CREATE DATABASE branchctl_meta; CREATE TABLE branchctl_meta.identity (id CHAR(36) PRIMARY KEY) ENGINE=InnoDB; INSERT INTO branchctl_meta.identity VALUES ('{marker}')"))?;
    state.instances.get_mut("main").unwrap().phase = "ready".into();
    state.save()?;
    println!("{}", serde_json::to_string_pretty(&state.status()?)?);
    Ok(())
}

fn execute(cli: Cli) -> Result<()> {
    ensure!(unsafe { libc::geteuid() } == 0, "the lab manager requires root for loop mounts; MariaDB runs as a separate unprivileged user");
    match cli.action {
        Action::Init { size_mib, pageserver, user, server, install_db, client } => init(InitOptions { root: &cli.root, size_mib, pageserver, user: &user, server: &server, install_db: &install_db, client: &client }),
        action => {
            let mut lab = load(&cli.root)?;
            match action {
                Action::Start { name } => lab.state.start(&name)?,
                Action::Stop { name } => lab.state.stop(&name)?,
                Action::Snapshot { name, from, online, lsn } => lab.state.capture(&name, &from, online, lsn)?,
                Action::Branch { action: BranchAction::Create { name, from, online, lsn } } => lab.state.branch(&name, &from, online, lsn)?,
                Action::Replica { action: ReplicaAction::Create { name, of } } => lab.state.replica_create(&name, &of)?,
                Action::Sql { name, query } => {
                    ensure!(lab.state.alive(&name)?, "instance {name} is not running");
                    let out = server::sql(&lab.state.binaries, &lab.state.runtime(&name), &lab.state.identity, &query)?;
                    if !out.is_empty() {
                        println!("{out}");
                    }
                    return Ok(());
                }
                Action::Compact => lab.state.compact()?,
                Action::Mount => lab.state.mount()?,
                Action::Unmount => lab.state.unmount()?,
                Action::List | Action::Status => {},
                Action::Init { .. } => unreachable!(),
            }
            println!("{}", serde_json::to_string_pretty(&lab.state.status()?)?);
            Ok(())
        }
    }
}

fn main() {
    if let Err(error) = execute(Cli::parse()) {
        eprintln!("branchctl: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_root_and_traversal_paths() {
        assert!(canonical_new_root(Path::new("/")).is_err());
        assert!(canonical_new_root(Path::new("relative")).is_err());
        assert!(canonical_new_root(Path::new("/tmp/../escape")).is_err());
    }
    #[test]
    fn old_snapshots_remain_offline() {
        let snapshot: Snapshot = serde_json::from_str(r#"{"source":"main","marker":"old","phase":"ready"}"#).unwrap();
        assert!(!snapshot.online);
        assert!(snapshot.lock_wait_ms.is_none());
        assert!(snapshot.lock_held_ms.is_none());
    }
    #[test]
    fn cli_requires_explicit_image_size() {
        assert!(Cli::try_parse_from(["branchctl", "--root", "/tmp/lab", "init"]).is_err());
        assert!(Cli::try_parse_from(["branchctl", "--root", "/tmp/lab", "init", "--size-mib", "1"]).is_err());
    }
}
