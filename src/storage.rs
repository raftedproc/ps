use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C");
    cmd
}

pub fn output(cmd: &mut Command) -> Result<String> {
    let result = cmd.output().with_context(|| format!("execute {:?}", cmd.get_program()))?;
    ensure!(
        result.status.success(),
        "{:?} failed ({}): {}",
        cmd.get_program(),
        result.status,
        String::from_utf8_lossy(&result.stderr[..result.stderr.len().min(4096)])
    );
    Ok(String::from_utf8(result.stdout)
        .context("command stdout is not UTF-8")?
        .trim()
        .to_owned())
}

pub fn validate_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    ensure!(
        (1..=32).contains(&bytes.len())
            && bytes[0].is_ascii_lowercase()
            && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_'),
        "invalid name: expected 1..32 lowercase ASCII letters, digits, '-' or '_', starting with a letter"
    );
    Ok(())
}

pub fn create_dir(path: &Path, mode: u32) -> Result<()> {
    fs::create_dir(path).with_context(|| format!("create directory {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("set directory permissions {}", path.display()))
}

pub fn sync_dir(path: &Path) -> Result<()> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("open directory {}", path.display()))?
        .sync_all()
        .with_context(|| format!("sync directory {}", path.display()))
}

fn parent(path: &Path) -> Result<&Path> {
    ensure!(path.file_name().is_some(), "path has no file name");
    Ok(path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))
}

fn regular_or_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(meta.is_file(), "refusing nonregular target {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
    }
    Ok(())
}

pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    regular_or_absent(path)?;
    let dir = parent(path)?;
    let mut random = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let suffix = random.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let temp = dir.join(format!(".atomic-{}-{suffix}", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temp)
        .with_context(|| format!("create temporary file {}", temp.display()))?;
    let result = (|| -> Result<()> {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(data)?;
        file.sync_all()?;
        regular_or_absent(path)?;
        fs::rename(&temp, path)?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("atomic write {}", path.display()))
}

pub fn allocate_image(path: &Path, size_bytes: u64) -> Result<()> {
    ensure!(size_bytes >= 1024 * 1024 * 1024, "image must be at least 1 GiB");
    let length = libc::off_t::try_from(size_bytes).context("image size exceeds off_t")?;
    let dir = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(parent(path)?)?;
    let mut space = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    ensure!(unsafe { libc::fstatvfs(dir.as_raw_fd(), space.as_mut_ptr()) } == 0,
        "statvfs failed: {}", std::io::Error::last_os_error());
    let space = unsafe { space.assume_init() };
    let available = u128::from(space.f_bavail) * u128::from(space.f_frsize);
    ensure!(available >= u128::from(size_bytes) + 256 * 1024 * 1024, "insufficient free space: require image plus 256 MiB reserve");
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600)
        .open(path).with_context(|| format!("create image {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let rc = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, length) };
    ensure!(rc == 0, "posix_fallocate failed: {}", std::io::Error::from_raw_os_error(rc));
    file.sync_all()?;
    sync_dir(parent(path)?)
}

fn image_file(path: &Path) -> Result<(PathBuf, File)> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file() && meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() },
        "image must be a regular, singly linked file owned by the effective uid");
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)?;
    let opened = file.metadata()?;
    ensure!(meta.dev() == opened.dev() && meta.ino() == opened.ino(), "image changed while opening");
    let canonical = fs::canonicalize(path)?;
    let current = fs::metadata(&canonical)?;
    ensure!(current.dev() == opened.dev() && current.ino() == opened.ino(), "image path changed");
    Ok((canonical, file))
}

pub fn format_image(path: &Path) -> Result<String> {
    let (path, _file) = image_file(path)?;
    let probe = command("blkid").args(["--probe", "--output", "export"]).arg(&path).output()?;
    ensure!(probe.status.code() == Some(2) && probe.stdout.is_empty(),
        "refusing to format: blkid recognized a signature or could not safely probe image ({}): {}",
        probe.status, String::from_utf8_lossy(&probe.stderr[..probe.stderr.len().min(4096)]));
    output(command("mkfs.btrfs").arg(&path))?;
    let uuid = output(command("blkid").args(["--probe", "--match-tag", "UUID", "--output", "value"]).arg(&path))?;
    ensure!(valid_uuid(&uuid), "invalid Btrfs UUID returned by blkid");
    Ok(uuid)
}

fn valid_uuid(uuid: &str) -> bool {
    uuid.len() == 36 && uuid.bytes().enumerate().all(|(i, b)| {
        if [8, 13, 18, 23].contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() }
    })
}

fn loop_name(device: &Path) -> Result<()> {
    let name = device.to_str().context("loop device is not UTF-8")?;
    let number = name.strip_prefix("/dev/loop").context("not a loop device path")?;
    ensure!(!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()), "invalid loop device path");
    Ok(())
}

pub fn attach_image(path: &Path) -> Result<PathBuf> {
    let (path, _file) = image_file(path)?;
    let associated = output(command("losetup").arg("--associated").arg(&path))?;
    ensure!(associated.is_empty(), "image already has an associated loop device");
    let device = PathBuf::from(output(command("losetup").args(["--find", "--show", "--nooverlap"]).arg(&path))?);
    loop_name(&device)?;
    check_loop(&device, &path)?;
    Ok(device)
}

pub fn check_loop(device: &Path, image: &Path) -> Result<()> {
    loop_name(device)?;
    let (image, file) = image_file(image)?;
    let text = output(command("losetup").args(["--json", "--list", "--output", "NAME,BACK-FILE,BACK-INO,BACK-MAJ:MIN"]).arg(device))?;
    verify_loop(&serde_json::from_str(&text)?, device, &image, &file.metadata()?)
}

fn verify_loop(value: &Value, device: &Path, image: &Path, meta: &fs::Metadata) -> Result<()> {
    let rows = value["loopdevices"].as_array().context("missing loopdevices array")?;
    ensure!(rows.len() == 1, "expected exactly one loop device");
    let row = &rows[0];
    ensure!(row["name"].as_str().map(Path::new) == Some(device), "loop device name mismatch");
    let back = row["back-file"].as_str().context("missing loop backing file")?;
    ensure!(Path::new(back) == image, "loop backing path mismatch");
    let inode = row["back-ino"].as_u64().or_else(|| row["back-ino"].as_str()?.parse().ok());
    ensure!(inode == Some(meta.ino()), "loop backing inode mismatch");
    let expected = format!("{}:{}", libc::major(meta.dev()), libc::minor(meta.dev()));
    ensure!(row["back-maj:min"].as_str() == Some(&expected), "loop backing filesystem device mismatch");
    Ok(())
}

pub fn is_mounted(mountpoint: &Path) -> Result<bool> {
    let probe = command("findmnt").args(["--json", "--mountpoint"]).arg(mountpoint).args(["--output", "TARGET"]).output()?;
    if probe.status.success() { return Ok(true); }
    ensure!(probe.status.code() == Some(1) && probe.stderr.is_empty(), "findmnt could not verify mount state");
    Ok(false)
}

pub fn mount_image(device: &Path, mountpoint: &Path) -> Result<()> {
    loop_name(device)?;
    let meta = fs::symlink_metadata(mountpoint)?;
    ensure!(meta.is_dir(), "mountpoint must be a directory, not a symlink");
    let mountpoint = fs::canonicalize(mountpoint)?;
    let probe = command("findmnt").args(["--json", "--mountpoint"]).arg(&mountpoint).args(["--output", "TARGET"]).output()?;
    ensure!(probe.status.code() == Some(1) && probe.stderr.is_empty(),
        "mountpoint is already mounted or findmnt could not verify it");
    ensure!(fs::read_dir(&mountpoint)?.next().is_none(), "mountpoint must be empty");
    output(command("mount").args(["-t", "btrfs", "-o", "nosuid,nodev"]).arg(device).arg(&mountpoint))?;
    Ok(())
}

pub fn check_mount(mountpoint: &Path, uuid: &str) -> Result<()> {
    ensure!(valid_uuid(uuid), "invalid saved filesystem UUID");
    let mountpoint = fs::canonicalize(mountpoint)?;
    let text = output(command("findmnt").args(["--json", "--mountpoint"]).arg(&mountpoint).args(["--output", "TARGET,FSTYPE,UUID,OPTIONS"]))?;
    verify_mount(&serde_json::from_str(&text)?, &mountpoint, uuid)
}

fn verify_mount(value: &Value, mountpoint: &Path, uuid: &str) -> Result<()> {
    let rows = value["filesystems"].as_array().context("missing filesystems array")?;
    ensure!(rows.len() == 1, "expected exactly one mount");
    let row = &rows[0];
    ensure!(row["target"].as_str().map(Path::new) == Some(mountpoint), "mount target mismatch");
    ensure!(row["fstype"].as_str() == Some("btrfs"), "mount is not Btrfs");
    ensure!(row["uuid"].as_str() == Some(uuid), "mount UUID mismatch");
    let options = row["options"].as_str().context("missing mount options")?;
    ensure!(options.split(',').any(|o| o == "rw") && !options.split(',').any(|o| o == "ro"), "mount is not writable");
    Ok(())
}

pub fn snapshot(source: &Path, dest: &Path, read_only: bool) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(_) => bail!("snapshot destination already exists"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    ensure!(fs::symlink_metadata(source)?.is_dir(), "snapshot source must be a directory, not a symlink");
    let source = fs::canonicalize(source)?;
    let dest = fs::canonicalize(parent(dest)?)?.join(dest.file_name().context("missing destination name")?);
    output(command("btrfs").args(["subvolume", "show"]).arg(&source))?;
    let nested = output(command("btrfs").args(["subvolume", "list", "-o"]).arg(&source))?;
    ensure!(nested.is_empty(), "snapshot source contains nested subvolumes");
    let mut cmd = command("btrfs");
    cmd.args(["subvolume", "snapshot"]);
    if read_only { cmd.arg("-r"); }
    output(cmd.arg(&source).arg(&dest))?;
    output(command("btrfs").args(["filesystem", "sync"]).arg(parent(&dest)?))?;
    Ok(())
}

fn chown_path(path: &Path, uid: u32, gid: u32) -> Result<()> {
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let rc = unsafe { libc::lchown(cpath.as_ptr(), uid, gid) };
    ensure!(
        rc == 0,
        "chown {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn is_system_schema(dir_name: &str) -> bool {
    matches!(
        dir_name,
        "mysql" | "performance_schema" | "sys" | "branchctl_meta"
    )
}

fn copy_thin_tree(
    src: &Path,
    dst: &Path,
    uid: u32,
    gid: u32,
    in_user_schema: bool,
    use_versioned_frms: bool,
    historical_lsn: bool,
) -> Result<()> {
    create_dir(dst, 0o700)?;
    chown_path(dst, uid, gid)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        ensure!(
            !meta.file_type().is_symlink(),
            "symlink in datadir is unsupported: {}",
            entry.path().display()
        );
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let dst_path = dst.join(&name);
        if meta.is_dir() {
            let child_is_user_schema = in_user_schema || !is_system_schema(&name_str);
            copy_thin_tree(
                &entry.path(),
                &dst_path,
                uid,
                gid,
                child_is_user_schema,
                use_versioned_frms,
                historical_lsn,
            )?;
        } else if meta.is_file() {
            if name_str == "ibdata1"
                || name_str == "ib_buffer_pool"
                || name_str.starts_with("undo")
                || name_str.ends_with(".ibd")
            {
                continue;
            }
            if historical_lsn && name_str == "ib_logfile0" {
                let f = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o660)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&dst_path)?;
                f.sync_all()?;
                chown_path(&dst_path, uid, gid)?;
                continue;
            }
            if use_versioned_frms && in_user_schema && name_str.ends_with(".frm") {
                continue;
            }
            fs::copy(entry.path(), &dst_path)
                .with_context(|| format!("copy {} to {}", entry.path().display(), dst_path.display()))?;
            fs::set_permissions(&dst_path, fs::Permissions::from_mode(meta.mode() & 0o777))?;
            chown_path(&dst_path, uid, gid)?;
        }
    }
    sync_dir(dst)
}

pub fn materialize_pageserver_dir(
    source: &Path,
    dest: &Path,
    spaces: &[crate::protocol::SpaceSnapshot],
    frms: &[crate::protocol::FrmSnapshot],
    historical_lsn: bool,
    uid: u32,
    gid: u32,
) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(_) => bail!("destination already exists: {}", dest.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let use_versioned_frms = !frms.is_empty();
    copy_thin_tree(
        source,
        dest,
        uid,
        gid,
        false,
        use_versioned_frms,
        historical_lsn,
    )?;
    for frm in frms {
        if frm.deleted {
            continue;
        }
        let rel = frm.rel_path.trim_start_matches(['.', '/']);
        if rel.is_empty() {
            continue;
        }
        let rel_path = Path::new(rel);
        ensure!(
            rel_path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "unsafe frm relative path: {}",
            frm.rel_path
        );
        if let Some(first_comp) = rel_path.components().next() {
            if is_system_schema(&first_comp.as_os_str().to_string_lossy()) {
                continue;
            }
        }
        let target = dest.join(rel_path);
        if let Some(parent_dir) = target.parent() {
            if !parent_dir.exists() {
                create_dir(parent_dir, 0o700)?;
                chown_path(parent_dir, uid, gid)?;
            }
            let db_opt = parent_dir.join("db.opt");
            if !db_opt.exists() {
                let mut opt_file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o660)
                    .open(&db_opt)?;
                opt_file.write_all(b"default-character-set=utf8mb4\ndefault-collation=utf8mb4_uca1400_ai_ci\n")?;
                opt_file.sync_all()?;
                chown_path(&db_opt, uid, gid)?;
            }
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o660)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&target)
            .with_context(|| format!("write versioned frm {}", target.display()))?;
        file.write_all(&frm.data)?;
        let rc = unsafe { libc::fchown(file.as_raw_fd(), uid, gid) };
        ensure!(
            rc == 0,
            "fchown {}: {}",
            target.display(),
            std::io::Error::last_os_error()
        );
        file.sync_all()?;
    }
    for sp in spaces {
        let rel = sp.rel_path.trim_start_matches(['.', '/']);
        ensure!(!rel.is_empty(), "empty tablespace relative path");
        let rel_path = Path::new(rel);
        ensure!(
            rel_path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "unsafe tablespace relative path: {}",
            sp.rel_path
        );
        let target = dest.join(rel_path);
        if let Some(parent_dir) = target.parent() {
            if !parent_dir.exists() {
                create_dir(parent_dir, 0o700)?;
                chown_path(parent_dir, uid, gid)?;
            }
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o660)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&target)
            .with_context(|| format!("create sparse stub {}", target.display()))?;
        file.write_all(&sp.page0)?;
        let min_bytes = if sp.space_id == 0 {
            12 * 1024 * 1024
        } else {
            16384
        };
        let size_bytes = (u64::from(sp.size_in_pages) * 16384).max(min_bytes);
        let rc = unsafe { libc::ftruncate(file.as_raw_fd(), libc::off_t::try_from(size_bytes)?) };
        ensure!(
            rc == 0,
            "ftruncate {}: {}",
            target.display(),
            std::io::Error::last_os_error()
        );
        let rc = unsafe { libc::fchown(file.as_raw_fd(), uid, gid) };
        ensure!(
            rc == 0,
            "fchown {}: {}",
            target.display(),
            std::io::Error::last_os_error()
        );
        file.sync_all()?;
    }
    sync_dir(dest)?;
    sync_dir(parent(dest)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::fs::symlink;

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let mut bytes = [0u8; 16];
            File::open("/dev/urandom").unwrap().read_exact(&mut bytes).unwrap();
            let name = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
            let path = PathBuf::from(format!("/tmp/mariadb-storage-test-{name}"));
            create_dir(&path, 0o700).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
    }

    #[test]
    fn names_are_strict() {
        for name in ["a", "main", "feature-1_a", &"a".repeat(32)] { validate_name(name).unwrap(); }
        for name in ["", ".", "..", "a/b", "/a", "A", "1a", "-a", "_a", "a b", "a;id", "a\n", "a\0", "é", &"a".repeat(33)] {
            assert!(validate_name(name).is_err(), "accepted {name:?}");
        }
    }

    #[test]
    fn command_environment_is_cleared() {
        let cmd = command("true");
        let vars = cmd.get_envs().collect::<Vec<_>>();
        assert_eq!(vars.len(), 2);
        assert!(vars.contains(&(OsStr::new("LC_ALL"), Some(OsStr::new("C")))));
        assert!(vars.contains(&(OsStr::new("PATH"), Some(OsStr::new("/usr/sbin:/usr/bin:/sbin:/bin")))));
        assert_eq!(output(&mut command("printenv")).unwrap().lines().count(), 2);
    }

    #[test]
    fn output_checks_status_and_utf8() {
        assert_eq!(output(command("printf").arg("  hello\n")).unwrap(), "hello");
        assert!(output(&mut command("false")).is_err());
        assert!(output(command("printf").arg("\\377")).is_err());
    }

    #[test]
    fn atomic_write_replaces_and_sets_mode() {
        let dir = Temp::new();
        let path = dir.0.join("state");
        atomic_write(&path, b"first", 0o600).unwrap();
        atomic_write(&path, b"second", 0o640).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_rejects_symlinks_and_directories() {
        let dir = Temp::new();
        let target = dir.0.join("target");
        fs::write(&target, b"untouched").unwrap();
        let link = dir.0.join("link");
        symlink(&target, &link).unwrap();
        assert!(atomic_write(&link, b"overwrite", 0o600).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let dangling = dir.0.join("dangling");
        symlink(dir.0.join("absent"), &dangling).unwrap();
        assert!(atomic_write(&dangling, b"bad", 0o600).is_err());
        assert!(atomic_write(&dir.0, b"bad", 0o600).is_err());
    }

    #[test]
    fn directory_creation_is_exclusive() {
        let dir = Temp::new();
        let path = dir.0.join("private");
        create_dir(&path, 0o750).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o750);
        assert!(create_dir(&path, 0o777).is_err());
        sync_dir(&path).unwrap();
    }

    #[test]
    fn unsafe_image_paths_are_rejected_without_commands() {
        let dir = Temp::new();
        let path = dir.0.join("image");
        fs::write(&path, b"not an image").unwrap();
        let link = dir.0.join("link");
        symlink(&path, &link).unwrap();
        assert!(image_file(&link).is_err());
        fs::hard_link(&path, dir.0.join("hardlink")).unwrap();
        assert!(image_file(&path).is_err());
        assert!(allocate_image(&path, 1024).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"not an image");
    }

    #[test]
    fn loop_identity_checks_all_fields() {
        let dir = Temp::new();
        let path = dir.0.join("image");
        fs::write(&path, b"test").unwrap();
        let meta = fs::metadata(&path).unwrap();
        let device = Path::new("/dev/loop7");
        let mut value = serde_json::json!({"loopdevices": [{"name": "/dev/loop7", "back-file": path.to_str().unwrap(), "back-ino": meta.ino(), "back-maj:min": format!("{}:{}", libc::major(meta.dev()), libc::minor(meta.dev()))}]});
        verify_loop(&value, device, &path, &meta).unwrap();
        value["loopdevices"][0]["back-ino"] = Value::from(meta.ino() + 1);
        assert!(verify_loop(&value, device, &path, &meta).is_err());
        for invalid in ["/dev/sda", "/dev/loop", "/dev/loop1/../sda", "loop1", "/dev/loop1\n"] {
            assert!(loop_name(Path::new(invalid)).is_err());
        }
    }

    #[test]
    fn mount_identity_requires_uuid_type_target_and_rw() {
        let uuid = "01234567-89ab-cdef-0123-456789abcdef";
        let value = serde_json::json!({"filesystems": [{"target": "/tmp/lab", "fstype": "btrfs", "uuid": uuid, "options": "rw,nosuid,nodev"}]});
        verify_mount(&value, Path::new("/tmp/lab"), uuid).unwrap();
        for (key, bad) in [("target", "/tmp/other"), ("fstype", "ext4"), ("uuid", "wrong"), ("options", "ro,nosuid"), ("options", "errors=remount-rw")] {
            let mut changed = value.clone();
            changed["filesystems"][0][key] = Value::from(bad);
            assert!(verify_mount(&changed, Path::new("/tmp/lab"), uuid).is_err());
        }
    }
}
