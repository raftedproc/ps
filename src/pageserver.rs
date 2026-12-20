mod protocol;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use protocol::{
    PS_MAGIC, PsOpCode, PsRequestHeader, PsResponseHeader, PsSpaceMetaPayload, PsStatus,
    REQ_HEADER_LEN, SPACE_META_LEN, SpaceSnapshot,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, IoSlice, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;

#[derive(Parser, Debug)]
#[command(name = "mdb_pageserver", version, about = "InnoDB Page Server for MariaDB branching")]
struct Cli {
    #[arg(long)]
    socket: PathBuf,
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    user: Option<String>,
}

#[derive(Debug, Clone)]
struct Timeline {
    ancestor_timeline_id: u64,
    ancestor_lsn: u64,
    max_lsn: u64,
    retain_lsns: Vec<u64>,
    pages: BTreeMap<(u32, u32), BTreeMap<u64, Vec<u8>>>,
    space_meta: BTreeMap<u32, BTreeMap<u64, PsSpaceMetaPayload>>,
}

impl Timeline {
    fn new(_timeline_id: u64, ancestor_timeline_id: u64, ancestor_lsn: u64) -> Self {
        Self {
            ancestor_timeline_id,
            ancestor_lsn,
            max_lsn: ancestor_lsn.max(1),
            retain_lsns: Vec::new(),
            pages: BTreeMap::new(),
            space_meta: BTreeMap::new(),
        }
    }
}

struct PageStore {
    timelines: RwLock<BTreeMap<u64, Timeline>>,
    wal: Mutex<BufWriter<File>>,
}

const WAL_MAGIC: u32 = 0x5053_574C; // "PSWL"
const WAL_REC_PUT_PAGE: u8 = 1;
const WAL_REC_BRANCH: u8 = 2;
const WAL_REC_SPACE_META: u8 = 3;

impl PageStore {
    fn open(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)
            .with_context(|| format!("create pageserver data_dir {}", data_dir.display()))?;
        let wal_path = data_dir.join("pageserver.wal");
        let mut timelines = BTreeMap::new();
        timelines.insert(1, Timeline::new(1, 0, 0));

        if wal_path.exists() {
            let mut file = File::open(&wal_path)
                .with_context(|| format!("open {}", wal_path.display()))?;
            Self::replay_wal(&mut file, &mut timelines)?;
        }

        let wal = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&wal_path)
            .with_context(|| format!("open {} for append", wal_path.display()))?;

        Ok(Self {
            timelines: RwLock::new(timelines),
            wal: Mutex::new(BufWriter::with_capacity(256 * 1024, wal)),
        })
    }

    fn flush_wal(&self) -> Result<()> {
        let mut wal = self.wal.lock().unwrap();
        wal.flush()?;
        wal.get_ref().sync_data()?;
        Ok(())
    }
}

impl Drop for PageStore {
    fn drop(&mut self) {
        let _ = self.flush_wal();
    }
}

impl PageStore {

    fn replay_wal(file: &mut File, timelines: &mut BTreeMap<u64, Timeline>) -> Result<()> {
        loop {
            let mut hdr = [0u8; 5];
            match file.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e).context("read WAL record header"),
            }
            let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            ensure!(magic == WAL_MAGIC, "corrupted WAL magic 0x{magic:08x}");
            let rec_type = hdr[4];
            match rec_type {
                WAL_REC_PUT_PAGE => {
                    let mut meta = [0u8; 28];
                    file.read_exact(&mut meta).context("read WAL PUT_PAGE meta")?;
                    let timeline_id = u64::from_le_bytes(meta[0..8].try_into().unwrap());
                    let space_id = u32::from_le_bytes(meta[8..12].try_into().unwrap());
                    let page_no = u32::from_le_bytes(meta[12..16].try_into().unwrap());
                    let lsn = u64::from_le_bytes(meta[16..24].try_into().unwrap());
                    let len = u32::from_le_bytes(meta[24..28].try_into().unwrap()) as usize;
                    let mut data = vec![0u8; len];
                    file.read_exact(&mut data).context("read WAL PUT_PAGE payload")?;
                    Self::apply_put_page(timelines, timeline_id, space_id, page_no, lsn, data)?;
                }
                WAL_REC_BRANCH => {
                    let mut meta = [0u8; 24];
                    file.read_exact(&mut meta).context("read WAL BRANCH meta")?;
                    let src_id = u64::from_le_bytes(meta[0..8].try_into().unwrap());
                    let dst_id = u64::from_le_bytes(meta[8..16].try_into().unwrap());
                    let branch_lsn = u64::from_le_bytes(meta[16..24].try_into().unwrap());
                    Self::apply_branch(timelines, src_id, dst_id, branch_lsn)?;
                }
                WAL_REC_SPACE_META => {
                    let mut meta = [0u8; 16 + SPACE_META_LEN];
                    file.read_exact(&mut meta).context("read WAL SPACE_META")?;
                    let timeline_id = u64::from_le_bytes(meta[0..8].try_into().unwrap());
                    let lsn = u64::from_le_bytes(meta[8..16].try_into().unwrap());
                    let payload_bytes: &[u8; SPACE_META_LEN] =
                        meta[16..16 + SPACE_META_LEN].try_into().unwrap();
                    let payload = PsSpaceMetaPayload::from_bytes(payload_bytes)?;
                    Self::apply_space_meta(timelines, timeline_id, lsn, payload)?;
                }
                other => bail!("unknown WAL record type {other}"),
            }
        }
        Ok(())
    }

    fn apply_put_page(
        timelines: &mut BTreeMap<u64, Timeline>,
        timeline_id: u64,
        space_id: u32,
        page_no: u32,
        lsn: u64,
        data: Vec<u8>,
    ) -> Result<u64> {
        let tl = timelines
            .get_mut(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        let eff_lsn = if lsn == 0 { tl.max_lsn.max(1) } else { lsn };
        tl.max_lsn = tl.max_lsn.max(eff_lsn);
        tl.pages
            .entry((space_id, page_no))
            .or_default()
            .insert(eff_lsn, data);
        if let Some(meta_versions) = tl.space_meta.get_mut(&space_id) {
            if let Some((_, latest)) = meta_versions.iter().next_back() {
                if !latest.deleted && page_no + 1 > latest.size_in_pages {
                    let mut updated = latest.clone();
                    updated.size_in_pages = page_no + 1;
                    meta_versions.insert(eff_lsn, updated);
                }
            }
        }
        Ok(eff_lsn)
    }

    fn apply_space_meta(
        timelines: &mut BTreeMap<u64, Timeline>,
        timeline_id: u64,
        lsn: u64,
        mut payload: PsSpaceMetaPayload,
    ) -> Result<u64> {
        let tl = timelines
            .get_mut(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        let eff_lsn = if lsn == 0 { tl.max_lsn.max(1) } else { lsn };
        tl.max_lsn = tl.max_lsn.max(eff_lsn);
        if payload.rel_path.is_empty() {
            if let Some(existing) = tl
                .space_meta
                .get(&payload.space_id)
                .and_then(|m| m.iter().next_back())
            {
                payload.rel_path = existing.1.rel_path.clone();
            }
        }
        tl.space_meta
            .entry(payload.space_id)
            .or_default()
            .insert(eff_lsn, payload);
        Ok(eff_lsn)
    }

    fn apply_branch(
        timelines: &mut BTreeMap<u64, Timeline>,
        src_id: u64,
        dst_id: u64,
        req_lsn: u64,
    ) -> Result<u64> {
        ensure!(src_id != dst_id, "source and destination timeline must differ");
        let branch_lsn = {
            let src = timelines
                .get_mut(&src_id)
                .with_context(|| format!("unknown source timeline {src_id}"))?;
            let resolved = if req_lsn == 0 || req_lsn == u64::MAX {
                src.max_lsn
            } else {
                req_lsn
            };
            if !src.retain_lsns.contains(&resolved) {
                src.retain_lsns.push(resolved);
            }
            resolved
        };
        if let Some(existing) = timelines.get(&dst_id) {
            ensure!(
                existing.ancestor_timeline_id == src_id && existing.ancestor_lsn == branch_lsn,
                "timeline {dst_id} already exists with different lineage"
            );
            return Ok(branch_lsn);
        }
        timelines.insert(dst_id, Timeline::new(dst_id, src_id, branch_lsn));
        Ok(branch_lsn)
    }

    fn put_page(
        &self,
        timeline_id: u64,
        space_id: u32,
        page_no: u32,
        lsn: u64,
        data: Vec<u8>,
    ) -> Result<u64> {
        let len = data.len() as u32;
        let resolved = {
            let mut timelines = self.timelines.write().unwrap();
            let tl = timelines
                .get(&timeline_id)
                .with_context(|| format!("unknown timeline {timeline_id}"))?;
            let eff = if lsn == 0 { tl.max_lsn.max(1) } else { lsn };
            Self::apply_put_page(&mut timelines, timeline_id, space_id, page_no, eff, data.clone())?
        };
        {
            let mut wal = self.wal.lock().unwrap();
            let mut hdr = [0u8; 5 + 28];
            hdr[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
            hdr[4] = WAL_REC_PUT_PAGE;
            hdr[5..13].copy_from_slice(&timeline_id.to_le_bytes());
            hdr[13..17].copy_from_slice(&space_id.to_le_bytes());
            hdr[17..21].copy_from_slice(&page_no.to_le_bytes());
            hdr[21..29].copy_from_slice(&resolved.to_le_bytes());
            hdr[29..33].copy_from_slice(&len.to_le_bytes());
            wal.write_all(&hdr)?;
            wal.write_all(&data)?;
        }
        Ok(resolved)
    }

    fn space_meta(
        &self,
        timeline_id: u64,
        lsn: u64,
        payload: PsSpaceMetaPayload,
    ) -> Result<u64> {
        let mut timelines = self.timelines.write().unwrap();
        let eff_lsn = {
            let tl = timelines
                .get(&timeline_id)
                .with_context(|| format!("unknown timeline {timeline_id}"))?;
            if lsn == 0 { tl.max_lsn.max(1) } else { lsn }
        };
        {
            let mut wal = self.wal.lock().unwrap();
            let mut rec = [0u8; 5 + 16 + SPACE_META_LEN];
            rec[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
            rec[4] = WAL_REC_SPACE_META;
            rec[5..13].copy_from_slice(&timeline_id.to_le_bytes());
            rec[13..21].copy_from_slice(&eff_lsn.to_le_bytes());
            rec[21..21 + SPACE_META_LEN].copy_from_slice(&payload.to_bytes());
            wal.write_all(&rec)?;
        }
        Self::apply_space_meta(&mut timelines, timeline_id, eff_lsn, payload)
    }

    fn branch_create(&self, src_id: u64, dst_id: u64, req_lsn: u64) -> Result<u64> {
        let mut timelines = self.timelines.write().unwrap();
        let branch_lsn = Self::apply_branch(&mut timelines, src_id, dst_id, req_lsn)?;
        {
            let mut wal = self.wal.lock().unwrap();
            let mut rec = [0u8; 5 + 24];
            rec[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
            rec[4] = WAL_REC_BRANCH;
            rec[5..13].copy_from_slice(&src_id.to_le_bytes());
            rec[13..21].copy_from_slice(&dst_id.to_le_bytes());
            rec[21..29].copy_from_slice(&branch_lsn.to_le_bytes());
            wal.write_all(&rec)?;
            wal.flush()?;
            wal.get_ref().sync_data()?;
        }
        Ok(branch_lsn)
    }

    fn get_page(
        &self,
        timeline_id: u64,
        space_id: u32,
        page_no: u32,
        req_lsn: u64,
    ) -> Result<Option<(u64, Vec<u8>)>> {
        let timelines = self.timelines.read().unwrap();
        Self::get_page_from_map(&timelines, timeline_id, space_id, page_no, req_lsn)
    }

    fn get_page_from_map(
        timelines: &BTreeMap<u64, Timeline>,
        timeline_id: u64,
        space_id: u32,
        page_no: u32,
        req_lsn: u64,
    ) -> Result<Option<(u64, Vec<u8>)>> {
        let mut cur_id = timeline_id;
        let mut upper_lsn = if req_lsn == 0 { u64::MAX } else { req_lsn };
        loop {
            let tl = timelines
                .get(&cur_id)
                .with_context(|| format!("unknown timeline {cur_id}"))?;
            if let Some(versions) = tl.pages.get(&(space_id, page_no)) {
                if let Some((&found_lsn, bytes)) = versions.range(..=upper_lsn).next_back() {
                    return Ok(Some((found_lsn, bytes.clone())));
                }
            }
            if tl.ancestor_timeline_id == 0 {
                return Ok(None);
            }
            upper_lsn = upper_lsn.min(tl.ancestor_lsn);
            cur_id = tl.ancestor_timeline_id;
        }
    }

    fn timeline_info(&self, timeline_id: u64) -> Result<u64> {
        let timelines = self.timelines.read().unwrap();
        let tl = timelines
            .get(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        Ok(tl.max_lsn)
    }

    fn list_spaces(&self, timeline_id: u64, req_lsn: u64) -> Result<(u64, Vec<SpaceSnapshot>)> {
        self.flush_wal()?;
        let timelines = self.timelines.read().unwrap();
        let base_tl = timelines
            .get(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        let resolved_lsn = if req_lsn == 0 || req_lsn == u64::MAX {
            base_tl.max_lsn
        } else {
            req_lsn
        };

        let mut chain = Vec::new();
        let mut cur_id = timeline_id;
        let mut upper_lsn = resolved_lsn;
        loop {
            let tl = timelines
                .get(&cur_id)
                .with_context(|| format!("unknown timeline {cur_id}"))?;
            chain.push((tl, upper_lsn));
            if tl.ancestor_timeline_id == 0 {
                break;
            }
            upper_lsn = upper_lsn.min(tl.ancestor_lsn);
            cur_id = tl.ancestor_timeline_id;
        }

        let mut all_spaces = BTreeSet::new();
        for (tl, _) in &chain {
            for &space_id in tl.space_meta.keys() {
                all_spaces.insert(space_id);
            }
            for &(space_id, _) in tl.pages.keys() {
                all_spaces.insert(space_id);
            }
        }

        let mut result = Vec::new();
        for space_id in all_spaces {
            let mut latest_meta: Option<PsSpaceMetaPayload> = None;
            for (tl, bound_lsn) in &chain {
                if let Some(versions) = tl.space_meta.get(&space_id) {
                    if let Some((_, meta)) = versions.range(..=*bound_lsn).next_back() {
                        latest_meta = Some(meta.clone());
                        break;
                    }
                }
            }
            if let Some(ref meta) = latest_meta {
                if meta.deleted {
                    continue;
                }
            }

            let Some((page0_lsn, page0)) =
                Self::get_page_from_map(&timelines, timeline_id, space_id, 0, resolved_lsn)?
            else {
                continue;
            };

            let mut max_page_plus_one = latest_meta.as_ref().map_or(0, |m| m.size_in_pages);
            for (tl, bound_lsn) in &chain {
                for (&(sid, pno), versions) in tl.pages.range((space_id, 0)..=(space_id, u32::MAX)) {
                    if sid == space_id && versions.range(..=*bound_lsn).next_back().is_some() {
                        max_page_plus_one = max_page_plus_one.max(pno + 1);
                    }
                }
            }
            let rel_path = latest_meta
                .map(|m| m.rel_path)
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| {
                    if space_id == 0 {
                        "./ibdata1".to_owned()
                    } else {
                        format!("./space_{space_id}.ibd")
                    }
                });

            result.push(SpaceSnapshot {
                space_id,
                size_in_pages: max_page_plus_one.max(1),
                page0_lsn,
                rel_path,
                page0,
            });
        }
        Ok((resolved_lsn, result))
    }
}

fn write_vectored_all(stream: &mut UnixStream, a: &[u8], b: &[u8]) -> Result<()> {
    let iov = [IoSlice::new(a), IoSlice::new(b)];
    let n = stream.write_vectored(&iov)?;
    if n == a.len() + b.len() {
        return Ok(());
    }
    if n < a.len() {
        stream.write_all(&a[n..])?;
        stream.write_all(b)?;
    } else {
        stream.write_all(&b[n - a.len()..])?;
    }
    Ok(())
}

fn handle_client(mut stream: UnixStream, store: Arc<PageStore>) -> Result<()> {
    loop {
        let mut req_buf = [0u8; REQ_HEADER_LEN];
        match stream.read_exact(&mut req_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e).context("read request header"),
        }
        let req = PsRequestHeader::from_bytes(&req_buf)?;
        let op = PsOpCode::from_u8(req.op)?;
        match op {
            PsOpCode::Ping => {
                let resp = PsResponseHeader::new(PsStatus::Ok, 0, 0);
                stream.write_all(&resp.to_bytes())?;
            }
            PsOpCode::PutPage => {
                let mut page = vec![0u8; req.payload_len as usize];
                stream.read_exact(&mut page).context("read PUT_PAGE payload")?;
                match store.put_page(req.timeline_id, req.space_id, req.page_no, req.lsn, page) {
                    Ok(lsn) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver PUT_PAGE error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::GetPage => {
                match store.get_page(req.timeline_id, req.space_id, req.page_no, req.lsn) {
                    Ok(Some((lsn, bytes))) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, bytes.len() as u32);
                        let hdr_bytes = resp.to_bytes();
                        write_vectored_all(&mut stream, &hdr_bytes, &bytes)?;
                    }
                    Ok(None) => {
                        let resp = PsResponseHeader::new(PsStatus::NotFound, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver GET_PAGE error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::SpaceMeta => {
                ensure!(
                    req.payload_len as usize == SPACE_META_LEN,
                    "invalid SPACE_META payload length {}",
                    req.payload_len
                );
                let mut meta_buf = [0u8; SPACE_META_LEN];
                stream.read_exact(&mut meta_buf).context("read SPACE_META payload")?;
                let payload = PsSpaceMetaPayload::from_bytes(&meta_buf)?;
                match store.space_meta(req.timeline_id, req.lsn, payload) {
                    Ok(lsn) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver SPACE_META error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::BranchCreate => {
                match store.branch_create(req.timeline_id, req.dst_timeline_id, req.lsn) {
                    Ok(branch_lsn) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, branch_lsn, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver BRANCH_CREATE error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::TimelineInfo => {
                match store.timeline_info(req.timeline_id) {
                    Ok(max_lsn) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, max_lsn, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                    Err(_) => {
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::ListSpaces => {
                match store.list_spaces(req.timeline_id, req.lsn) {
                    Ok((lsn, spaces)) => {
                        let mut payload = Vec::new();
                        for sp in &spaces {
                            payload.extend_from_slice(&sp.encode_entry());
                            payload.extend_from_slice(&sp.page0);
                        }
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, payload.len() as u32);
                        stream.write_all(&resp.to_bytes())?;
                        if !payload.is_empty() {
                            stream.write_all(&payload)?;
                        }
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver LIST_SPACES error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
        }
        if PS_MAGIC == 0 {
            break;
        }
    }
    Ok(())
}

fn chown_for_user(path: &Path, user: &str) -> Result<()> {
    let name = std::ffi::CString::new(user)?;
    let mut buffer = vec![0u8; 65536];
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            pwd.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    ensure!(rc == 0 && !found.is_null(), "lookup user {user} failed");
    let pwd = unsafe { pwd.assume_init() };
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let rc = unsafe { libc::chown(cpath.as_ptr(), pwd.pw_uid, pwd.pw_gid) };
    ensure!(
        rc == 0,
        "chown {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let store = Arc::new(PageStore::open(&cli.data_dir)?);
    if cli.socket.exists() {
        fs::remove_file(&cli.socket)?;
    }
    if let Some(parent) = cli.socket.parent() {
        fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(&cli.socket)
        .with_context(|| format!("bind unix socket {}", cli.socket.display()))?;
    fs::set_permissions(&cli.socket, fs::Permissions::from_mode(0o660))?;
    if let Some(ref user) = cli.user {
        if unsafe { libc::geteuid() } == 0 {
            chown_for_user(&cli.socket, user)?;
        }
    }

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let store_clone = Arc::clone(&store);
                thread::spawn(move || {
                    if let Err(err) = handle_client(stream, store_clone) {
                        eprintln!("mdb_pageserver client error: {err:#}");
                    }
                });
            }
            Err(err) => {
                eprintln!("mdb_pageserver accept error: {err}");
            }
        }
    }
    Ok(())
}

fn main() {
    if let Err(err) = run(Cli::parse()) {
        eprintln!("mdb_pageserver: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{
        RESP_HEADER_LEN, SPACE_LIST_ENTRY_LEN, branch_create, get_page, list_spaces, ping,
        put_page, send_space_meta, timeline_info,
    };
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct TestServer {
        dir: PathBuf,
        socket: PathBuf,
    }

    impl TestServer {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = PathBuf::from(format!("/tmp/mdb-ps-test-{tag}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let socket = dir.join("ps.sock");
            Self { dir, socket }
        }

        fn spawn(&self) -> Result<()> {
            let store = Arc::new(PageStore::open(&self.dir)?);
            if self.socket.exists() {
                fs::remove_file(&self.socket)?;
            }
            let listener = UnixListener::bind(&self.socket)?;
            thread::spawn(move || {
                for incoming in listener.incoming().flatten() {
                    let s = Arc::clone(&store);
                    thread::spawn(move || {
                        let _ = handle_client(incoming, s);
                    });
                }
            });
            for _ in 0..50 {
                if ping(&self.socket).is_ok() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(10));
            }
            bail!("pageserver failed to start listening")
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn protocol_sizes_match_c_abi() {
        assert_eq!(REQ_HEADER_LEN, 44);
        assert_eq!(RESP_HEADER_LEN, 20);
        assert_eq!(SPACE_META_LEN, 265);
        assert_eq!(SPACE_LIST_ENTRY_LEN, 276);
    }

    #[test]
    fn branching_cow_isolation_and_wal_recovery() {
        let srv = TestServer::new("cow");
        srv.spawn().unwrap();

        assert!(get_page(&srv.socket, 1, 5, 0, u64::MAX).unwrap().is_none());

        let mut p0_v100 = vec![0x11u8; 16384];
        p0_v100[0..4].copy_from_slice(&100u32.to_le_bytes());
        let mut p2_v100 = vec![0x22u8; 16384];
        p2_v100[0..4].copy_from_slice(&100u32.to_le_bytes());

        put_page(&srv.socket, 1, 5, 0, 100, &p0_v100).unwrap();
        put_page(&srv.socket, 1, 5, 2, 100, &p2_v100).unwrap();
        send_space_meta(&srv.socket, 1, 5, 4, false, "./test/t1.ibd", 100).unwrap();

        let mut p2_v200 = vec![0x33u8; 16384];
        p2_v200[0..4].copy_from_slice(&200u32.to_le_bytes());
        put_page(&srv.socket, 1, 5, 2, 200, &p2_v200).unwrap();

        // Branch timeline 2 at historical LSN 100, timeline 3 at latest LSN (200)
        assert_eq!(branch_create(&srv.socket, 1, 2, 100).unwrap(), 100);
        assert_eq!(branch_create(&srv.socket, 1, 3, 0).unwrap(), 200);

        // Mutate timeline 1 at LSN 300: must not be visible to timeline 2 or 3
        let p2_v300 = vec![0x44u8; 16384];
        put_page(&srv.socket, 1, 5, 2, 300, &p2_v300).unwrap();
        assert_eq!(timeline_info(&srv.socket, 1).unwrap(), 300);

        let (lsn_t1, bytes_t1) = get_page(&srv.socket, 1, 5, 2, u64::MAX).unwrap().unwrap();
        assert_eq!(lsn_t1, 300);
        assert_eq!(bytes_t1, p2_v300);

        let (lsn_t2, bytes_t2) = get_page(&srv.socket, 2, 5, 2, u64::MAX).unwrap().unwrap();
        assert_eq!(lsn_t2, 100);
        assert_eq!(bytes_t2, p2_v100);

        let (lsn_t3, bytes_t3) = get_page(&srv.socket, 3, 5, 2, u64::MAX).unwrap().unwrap();
        assert_eq!(lsn_t3, 200);
        assert_eq!(bytes_t3, p2_v200);

        // Mutate timeline 2 at LSN 250 and create cascade branch timeline 4 from timeline 2
        let p2_t2_v250 = vec![0x55u8; 16384];
        put_page(&srv.socket, 2, 5, 2, 250, &p2_t2_v250).unwrap();
        assert_eq!(branch_create(&srv.socket, 2, 4, 0).unwrap(), 250);

        // Drop space 5 in timeline 3 at LSN 260
        send_space_meta(&srv.socket, 3, 5, 4, true, "./test/t1.ibd", 260).unwrap();
        assert!(list_spaces(&srv.socket, 3, u64::MAX).unwrap().is_empty());

        let spaces_t4 = list_spaces(&srv.socket, 4, u64::MAX).unwrap();
        assert_eq!(spaces_t4.len(), 1);
        assert_eq!(spaces_t4[0].space_id, 5);
        assert_eq!(spaces_t4[0].size_in_pages, 4);
        assert_eq!(spaces_t4[0].rel_path, "./test/t1.ibd");
        assert_eq!(spaces_t4[0].page0, p0_v100);

        // Verify WAL persistence by reopening PageStore from disk
        let reopened = PageStore::open(&srv.dir).unwrap();
        let (re_lsn, re_bytes) = reopened.get_page(4, 5, 2, u64::MAX).unwrap().unwrap();
        assert_eq!(re_lsn, 250);
        assert_eq!(re_bytes, p2_t2_v250);
        assert!(reopened.list_spaces(3, u64::MAX).unwrap().1.is_empty());
        assert_eq!(reopened.list_spaces(4, u64::MAX).unwrap().1.len(), 1);
    }
}
