mod protocol;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use protocol::{
    FRM_META_HEADER_LEN, FrmSnapshot, POLL_UPDATES_HEADER_LEN, PS_MAGIC, PS_PHYS_INIT_PAGE,
    PS_PHYS_MEMMOVE, PS_PHYS_MEMSET, PS_PHYS_WRITE, PS_REDO_REC_OPS, PUT_REDO_HEADER_LEN,
    PsOpCode, PsRedoPageRecord, PsRequestHeader, PsResponseHeader, PsSpaceMetaPayload, PsStatus,
    REDO_PAGE_REC_HEADER_LEN, REQ_HEADER_LEN, SPACE_META_LEN, SpaceSnapshot,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, IoSlice, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;

#[derive(Parser, Debug)]
#[command(name = "mdb_pageserver", version, about = "InnoDB Page Server for MariaDB branching (MVP-2 & Aurora MVP-3)")]
struct Cli {
    #[arg(long)]
    socket: PathBuf,
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    user: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SliceKind {
    FullImage,
    ByteDelta,
    RedoOps,
}

#[derive(Debug, Clone, Copy)]
struct PageSlice {
    wal_offset: u64,
    len: u32,
    kind: SliceKind,
    chain_depth: u8,
}

#[derive(Debug, Clone)]
struct Timeline {
    ancestor_timeline_id: u64,
    ancestor_lsn: u64,
    max_lsn: u64,
    retain_lsns: Vec<u64>,
    pages: BTreeMap<(u32, u32), BTreeMap<u64, PageSlice>>,
    space_meta: BTreeMap<u32, BTreeMap<u64, PsSpaceMetaPayload>>,
    frm_meta: BTreeMap<String, BTreeMap<u64, FrmSnapshot>>,
    max_trx_id: u64,
    up_limit_id: u64,
    active_trx_ids: Vec<u64>,
    invalidation_log: BTreeMap<u64, Vec<(u32, u32)>>,
    replica_leases: BTreeMap<u32, u64>,
    put_redo_records: u64,
    put_page_calls: u64,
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
            frm_meta: BTreeMap::new(),
            max_trx_id: 0,
            up_limit_id: 0,
            active_trx_ids: Vec::new(),
            invalidation_log: BTreeMap::new(),
            replica_leases: BTreeMap::new(),
            put_redo_records: 0,
            put_page_calls: 0,
        }
    }
}

struct WalWriter {
    writer: BufWriter<File>,
    pos: u64,
}

struct PageStore {
    timelines: RwLock<BTreeMap<u64, Timeline>>,
    wal_writer: Mutex<WalWriter>,
    wal_reader: File,
}

const WAL_MAGIC: u32 = 0x5053_574C; // "PSWL"
const WAL_REC_PUT_PAGE: u8 = 1;
const WAL_REC_BRANCH: u8 = 2;
const WAL_REC_SPACE_META: u8 = 3;
const WAL_REC_PUT_PAGE_DELTA: u8 = 4;
const WAL_REC_FRM: u8 = 5;
const WAL_REC_PUT_REDO_OPS: u8 = 6;
const MAX_DELTA_DEPTH: u8 = 64;

fn normalize_rel_path(rel_path: &str) -> String {
    let trimmed = rel_path.trim_start_matches(['.', '/']);
    format!("./{trimmed}")
}

fn encode_page_delta(base: &[u8], new_page: &[u8]) -> Option<Vec<u8>> {
    if base.len() != new_page.len() || new_page.is_empty() || new_page.len() > 65536 {
        return None;
    }
    let page_len = new_page.len();
    let mut delta = Vec::with_capacity(256);
    delta.extend_from_slice(&(page_len as u32).to_le_bytes());

    let mut i = 0usize;
    while i < page_len {
        if base[i] == new_page[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < page_len {
            let mut same_run = 0usize;
            while i + same_run < page_len
                && base[i + same_run] == new_page[i + same_run]
                && same_run < 8
            {
                same_run += 1;
            }
            if same_run >= 8 || (i - start) >= 32768 {
                break;
            }
            i += same_run.max(1);
        }
        let chunk_len = i - start;
        if start > u16::MAX as usize || chunk_len > u16::MAX as usize {
            return None;
        }
        delta.extend_from_slice(&(start as u16).to_le_bytes());
        delta.extend_from_slice(&(chunk_len as u16).to_le_bytes());
        delta.extend_from_slice(&new_page[start..start + chunk_len]);
        if delta.len() >= page_len / 2 {
            return None;
        }
    }
    Some(delta)
}

fn apply_page_delta(base: &mut Vec<u8>, delta: &[u8]) -> Result<()> {
    ensure!(delta.len() >= 4, "truncated delta header");
    let expected_len = u32::from_le_bytes(delta[0..4].try_into().unwrap()) as usize;
    if base.len() != expected_len {
        base.resize(expected_len, 0);
    }
    let mut off = 4usize;
    while off < delta.len() {
        ensure!(off + 4 <= delta.len(), "truncated delta chunk header");
        let start = u16::from_le_bytes(delta[off..off + 2].try_into().unwrap()) as usize;
        let len = u16::from_le_bytes(delta[off + 2..off + 4].try_into().unwrap()) as usize;
        off += 4;
        ensure!(
            off + len <= delta.len() && start + len <= base.len(),
            "corrupted delta chunk bounds"
        );
        base[start..start + len].copy_from_slice(&delta[off..off + len]);
        off += len;
    }
    Ok(())
}

fn apply_redo_ops(
    base: &mut Vec<u8>,
    space_id: u32,
    page_no: u32,
    ops: &[u8],
) -> Result<()> {
    if base.is_empty() {
        base.resize(16384, 0);
    }
    let mut off = 0usize;
    while off < ops.len() {
        let op = ops[off];
        off += 1;
        match op {
            PS_PHYS_INIT_PAGE => {
                ensure!(off + 4 <= ops.len(), "truncated INIT_PAGE op");
                let page_sz = u32::from_le_bytes(ops[off..off + 4].try_into().unwrap()) as usize;
                off += 4;
                base.clear();
                base.resize(page_sz, 0);
                if page_sz >= 38 {
                    base[4..8].copy_from_slice(&page_no.to_be_bytes());
                    base[8..16].fill(0xFF);
                    base[34..38].copy_from_slice(&space_id.to_be_bytes());
                }
            }
            PS_PHYS_WRITE => {
                ensure!(off + 4 <= ops.len(), "truncated WRITE op header");
                let start = u16::from_le_bytes(ops[off..off + 2].try_into().unwrap()) as usize;
                let len = u16::from_le_bytes(ops[off + 2..off + 4].try_into().unwrap()) as usize;
                off += 4;
                ensure!(
                    off + len <= ops.len() && start + len <= base.len(),
                    "corrupted WRITE op bounds"
                );
                base[start..start + len].copy_from_slice(&ops[off..off + len]);
                off += len;
            }
            PS_PHYS_MEMSET => {
                ensure!(off + 5 <= ops.len(), "truncated MEMSET op header");
                let start = u16::from_le_bytes(ops[off..off + 2].try_into().unwrap()) as usize;
                let len = u16::from_le_bytes(ops[off + 2..off + 4].try_into().unwrap()) as usize;
                let val = ops[off + 4];
                off += 5;
                ensure!(start + len <= base.len(), "corrupted MEMSET op bounds");
                base[start..start + len].fill(val);
            }
            PS_PHYS_MEMMOVE => {
                ensure!(off + 6 <= ops.len(), "truncated MEMMOVE op header");
                let dst = u16::from_le_bytes(ops[off..off + 2].try_into().unwrap()) as usize;
                let src = u16::from_le_bytes(ops[off + 2..off + 4].try_into().unwrap()) as usize;
                let len = u16::from_le_bytes(ops[off + 4..off + 6].try_into().unwrap()) as usize;
                off += 6;
                ensure!(
                    dst + len <= base.len() && src + len <= base.len(),
                    "corrupted MEMMOVE op bounds"
                );
                base.copy_within(src..src + len, dst);
            }
            other => bail!("unknown physical redo opcode 0x{other:02x}"),
        }
    }
    Ok(())
}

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

        let mut wal_append = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&wal_path)
            .with_context(|| format!("open {} for append", wal_path.display()))?;
        let pos = wal_append.seek(SeekFrom::End(0))?;
        let wal_reader = File::open(&wal_path)
            .with_context(|| format!("open {} for pread", wal_path.display()))?;

        Ok(Self {
            timelines: RwLock::new(timelines),
            wal_writer: Mutex::new(WalWriter {
                writer: BufWriter::with_capacity(256 * 1024, wal_append),
                pos,
            }),
            wal_reader,
        })
    }

    fn flush_wal(&self) -> Result<()> {
        let mut w = self.wal_writer.lock().unwrap();
        w.writer.flush()?;
        w.writer.get_ref().sync_data()?;
        Ok(())
    }

    fn flush_wal_buffer_only(&self) -> Result<()> {
        let mut w = self.wal_writer.lock().unwrap();
        w.writer.flush()?;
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
        let mut pos = 0u64;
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
            pos += 5;
            match rec_type {
                WAL_REC_PUT_PAGE | WAL_REC_PUT_PAGE_DELTA | WAL_REC_PUT_REDO_OPS => {
                    let kind = match rec_type {
                        WAL_REC_PUT_PAGE => SliceKind::FullImage,
                        WAL_REC_PUT_PAGE_DELTA => SliceKind::ByteDelta,
                        _ => SliceKind::RedoOps,
                    };
                    let mut meta = [0u8; 28];
                    file.read_exact(&mut meta).context("read WAL PUT_PAGE meta")?;
                    pos += 28;
                    let timeline_id = u64::from_le_bytes(meta[0..8].try_into().unwrap());
                    let space_id = u32::from_le_bytes(meta[8..12].try_into().unwrap());
                    let page_no = u32::from_le_bytes(meta[12..16].try_into().unwrap());
                    let lsn = u64::from_le_bytes(meta[16..24].try_into().unwrap());
                    let len = u32::from_le_bytes(meta[24..28].try_into().unwrap());
                    let payload_offset = pos;
                    file.seek(SeekFrom::Current(i64::from(len)))
                        .context("seek past WAL PUT_PAGE payload")?;
                    pos += u64::from(len);
                    Self::apply_put_page_slice(
                        timelines,
                        timeline_id,
                        space_id,
                        page_no,
                        lsn,
                        payload_offset,
                        len,
                        kind,
                    )?;
                }
                WAL_REC_BRANCH => {
                    let mut meta = [0u8; 24];
                    file.read_exact(&mut meta).context("read WAL BRANCH meta")?;
                    pos += 24;
                    let src_id = u64::from_le_bytes(meta[0..8].try_into().unwrap());
                    let dst_id = u64::from_le_bytes(meta[8..16].try_into().unwrap());
                    let branch_lsn = u64::from_le_bytes(meta[16..24].try_into().unwrap());
                    Self::apply_branch(timelines, src_id, dst_id, branch_lsn)?;
                }
                WAL_REC_SPACE_META => {
                    let mut meta = [0u8; 16 + SPACE_META_LEN];
                    file.read_exact(&mut meta).context("read WAL SPACE_META")?;
                    pos += (16 + SPACE_META_LEN) as u64;
                    let timeline_id = u64::from_le_bytes(meta[0..8].try_into().unwrap());
                    let lsn = u64::from_le_bytes(meta[8..16].try_into().unwrap());
                    let payload_bytes: &[u8; SPACE_META_LEN] =
                        meta[16..16 + SPACE_META_LEN].try_into().unwrap();
                    let payload = PsSpaceMetaPayload::from_bytes(payload_bytes)?;
                    Self::apply_space_meta(timelines, timeline_id, lsn, payload)?;
                }
                WAL_REC_FRM => {
                    let mut meta = [0u8; 16 + FRM_META_HEADER_LEN];
                    file.read_exact(&mut meta).context("read WAL FRM header")?;
                    pos += (16 + FRM_META_HEADER_LEN) as u64;
                    let timeline_id = u64::from_le_bytes(meta[0..8].try_into().unwrap());
                    let lsn = u64::from_le_bytes(meta[8..16].try_into().unwrap());
                    let hdr_bytes: &[u8; FRM_META_HEADER_LEN] =
                        meta[16..16 + FRM_META_HEADER_LEN].try_into().unwrap();
                    let (deleted, frm_len, rel_path) = FrmSnapshot::decode_header(hdr_bytes)?;
                    let mut data = vec![0u8; frm_len as usize];
                    if frm_len > 0 {
                        file.read_exact(&mut data).context("read WAL FRM payload")?;
                        pos += u64::from(frm_len);
                    }
                    Self::apply_frm(
                        timelines,
                        timeline_id,
                        lsn,
                        FrmSnapshot {
                            rel_path,
                            deleted,
                            data,
                        },
                    )?;
                }
                other => bail!("unknown WAL record type {other}"),
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_put_page_slice(
        timelines: &mut BTreeMap<u64, Timeline>,
        timeline_id: u64,
        space_id: u32,
        page_no: u32,
        lsn: u64,
        wal_offset: u64,
        len: u32,
        kind: SliceKind,
    ) -> Result<u64> {
        let tl = timelines
            .get_mut(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        let eff_lsn = if lsn == 0 { tl.max_lsn.max(1) } else { lsn };
        tl.max_lsn = tl.max_lsn.max(eff_lsn);
        if kind == SliceKind::RedoOps {
            tl.put_redo_records += 1;
        } else {
            tl.put_page_calls += 1;
        }
        tl.invalidation_log
            .entry(eff_lsn)
            .or_default()
            .push((space_id, page_no));
        let versions = tl.pages.entry((space_id, page_no)).or_default();
        let prev_depth = versions
            .range(..eff_lsn)
            .next_back()
            .map_or(0, |(_, s)| s.chain_depth);
        let chain_depth = if kind != SliceKind::FullImage {
            prev_depth.saturating_add(1)
        } else {
            0
        };
        versions.insert(
            eff_lsn,
            PageSlice {
                wal_offset,
                len,
                kind,
                chain_depth,
            },
        );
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

    fn apply_frm(
        timelines: &mut BTreeMap<u64, Timeline>,
        timeline_id: u64,
        lsn: u64,
        mut frm: FrmSnapshot,
    ) -> Result<u64> {
        let tl = timelines
            .get_mut(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        let eff_lsn = if lsn == 0 { tl.max_lsn.max(1) } else { lsn };
        tl.max_lsn = tl.max_lsn.max(eff_lsn);
        frm.rel_path = normalize_rel_path(&frm.rel_path);
        tl.frm_meta
            .entry(frm.rel_path.clone())
            .or_default()
            .insert(eff_lsn, frm);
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

    fn read_slice(&self, slice: PageSlice) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; slice.len as usize];
        if let Err(err) = self.wal_reader.read_exact_at(&mut buf, slice.wal_offset) {
            if err.kind() == ErrorKind::UnexpectedEof {
                self.flush_wal_buffer_only()?;
                self.wal_reader
                    .read_exact_at(&mut buf, slice.wal_offset)
                    .context("pread WAL slice after flush")?;
            } else {
                return Err(err).context("pread WAL slice");
            }
        }
        Ok(buf)
    }

    fn reconstruct_from_map(
        &self,
        timelines: &BTreeMap<u64, Timeline>,
        timeline_id: u64,
        space_id: u32,
        page_no: u32,
        req_lsn: u64,
    ) -> Result<Option<(u64, Vec<u8>)>> {
        let mut cur_id = timeline_id;
        let mut upper_lsn = if req_lsn == 0 { u64::MAX } else { req_lsn };
        let mut chain_slices = Vec::new();
        let mut top_lsn = 0u64;

        loop {
            let tl = timelines
                .get(&cur_id)
                .with_context(|| format!("unknown timeline {cur_id}"))?;
            if let Some(versions) = tl.pages.get(&(space_id, page_no)) {
                for (&ver_lsn, &slice) in versions.range(..=upper_lsn).rev() {
                    if top_lsn == 0 {
                        top_lsn = ver_lsn;
                    }
                    chain_slices.push(slice);
                    if slice.kind == SliceKind::FullImage {
                        return self.materialize_slice_chain(space_id, page_no, top_lsn, &chain_slices);
                    }
                }
            }
            if tl.ancestor_timeline_id == 0 {
                break;
            }
            upper_lsn = upper_lsn.min(tl.ancestor_lsn);
            cur_id = tl.ancestor_timeline_id;
        }

        if chain_slices.is_empty() {
            return Ok(None);
        }
        self.materialize_slice_chain(space_id, page_no, top_lsn, &chain_slices)
    }

    fn materialize_slice_chain(
        &self,
        space_id: u32,
        page_no: u32,
        top_lsn: u64,
        chain_slices: &[PageSlice],
    ) -> Result<Option<(u64, Vec<u8>)>> {
        let mut page = Vec::new();
        for slice in chain_slices.iter().rev() {
            let raw = self.read_slice(*slice)?;
            match slice.kind {
                SliceKind::FullImage => {
                    page = raw;
                }
                SliceKind::ByteDelta => {
                    apply_page_delta(&mut page, &raw)?;
                }
                SliceKind::RedoOps => {
                    apply_redo_ops(&mut page, space_id, page_no, &raw)?;
                }
            }
        }
        Ok(Some((top_lsn, page)))
    }

    fn put_page(
        &self,
        timeline_id: u64,
        space_id: u32,
        page_no: u32,
        lsn: u64,
        data: Vec<u8>,
    ) -> Result<u64> {
        let (eff_lsn, prev_page) = {
            let timelines = self.timelines.read().unwrap();
            let tl = timelines
                .get(&timeline_id)
                .with_context(|| format!("unknown timeline {timeline_id}"))?;
            let eff = if lsn == 0 { tl.max_lsn.max(1) } else { lsn };
            let can_delta = tl
                .pages
                .get(&(space_id, page_no))
                .and_then(|v| v.range(..=eff).next_back())
                .is_some_and(|(&prev_lsn, s)| prev_lsn < eff && s.chain_depth < MAX_DELTA_DEPTH);
            let base = if can_delta {
                self.reconstruct_from_map(&timelines, timeline_id, space_id, page_no, eff.saturating_sub(1))?
                    .map(|(_, b)| b)
            } else {
                None
            };
            (eff, base)
        };

        let (is_delta, payload) = if let Some(ref base) = prev_page {
            if let Some(delta_bytes) = encode_page_delta(base, &data) {
                (true, delta_bytes)
            } else {
                (false, data)
            }
        } else {
            (false, data)
        };

        let payload_len = payload.len() as u32;
        let wal_offset = {
            let mut w = self.wal_writer.lock().unwrap();
            let rec_type = if is_delta {
                WAL_REC_PUT_PAGE_DELTA
            } else {
                WAL_REC_PUT_PAGE
            };
            let mut hdr = [0u8; 5 + 28];
            hdr[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
            hdr[4] = rec_type;
            hdr[5..13].copy_from_slice(&timeline_id.to_le_bytes());
            hdr[13..17].copy_from_slice(&space_id.to_le_bytes());
            hdr[17..21].copy_from_slice(&page_no.to_le_bytes());
            hdr[21..29].copy_from_slice(&eff_lsn.to_le_bytes());
            hdr[29..33].copy_from_slice(&payload_len.to_le_bytes());
            w.writer.write_all(&hdr)?;
            let data_off = w.pos + 33;
            w.writer.write_all(&payload)?;
            w.pos += 33 + u64::from(payload_len);
            data_off
        };

        let mut timelines = self.timelines.write().unwrap();
        Self::apply_put_page_slice(
            &mut timelines,
            timeline_id,
            space_id,
            page_no,
            eff_lsn,
            wal_offset,
            payload_len,
            if is_delta { SliceKind::ByteDelta } else { SliceKind::FullImage },
        )
    }

    fn put_redo(
        &self,
        timeline_id: u64,
        cpl_lsn: u64,
        max_trx_id: u64,
        up_limit_id: u64,
        active_trx_ids: Vec<u64>,
        records: Vec<PsRedoPageRecord>,
    ) -> Result<(u64, u64)> {
        let mut staged_slices = Vec::with_capacity(records.len());
        let mut pre_materialized: Vec<Option<Vec<u8>>> = vec![None; records.len()];
        {
            let timelines = self.timelines.read().unwrap();
            if let Some(tl) = timelines.get(&timeline_id) {
                for (idx, rec) in records.iter().enumerate() {
                    if rec.rec_kind == PS_REDO_REC_OPS {
                        let depth = tl
                            .pages
                            .get(&(rec.space_id, rec.page_no))
                            .and_then(|v| v.range(..=rec.lsn).next_back())
                            .map_or(0, |(_, s)| s.chain_depth);
                        if depth >= MAX_DELTA_DEPTH {
                            if let Ok(Some((_, mut base))) = self.reconstruct_from_map(
                                &timelines,
                                timeline_id,
                                rec.space_id,
                                rec.page_no,
                                rec.lsn.saturating_sub(1),
                            ) {
                                if apply_redo_ops(&mut base, rec.space_id, rec.page_no, &rec.data).is_ok() {
                                    pre_materialized[idx] = Some(base);
                                }
                            }
                        }
                    }
                }
            }
        }
        {
            let mut w = self.wal_writer.lock().unwrap();
            for (idx, rec) in records.iter().enumerate() {
                let (rec_type, kind, payload_ref): (u8, SliceKind, &[u8]) =
                    if let Some(ref full) = pre_materialized[idx] {
                        (WAL_REC_PUT_PAGE, SliceKind::FullImage, full.as_slice())
                    } else if rec.rec_kind == PS_REDO_REC_OPS {
                        (WAL_REC_PUT_REDO_OPS, SliceKind::RedoOps, rec.data.as_slice())
                    } else {
                        (WAL_REC_PUT_PAGE, SliceKind::FullImage, rec.data.as_slice())
                    };
                let payload_len = payload_ref.len() as u32;
                let mut hdr = [0u8; 5 + 28];
                hdr[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
                hdr[4] = rec_type;
                hdr[5..13].copy_from_slice(&timeline_id.to_le_bytes());
                hdr[13..17].copy_from_slice(&rec.space_id.to_le_bytes());
                hdr[17..21].copy_from_slice(&rec.page_no.to_le_bytes());
                hdr[21..29].copy_from_slice(&rec.lsn.to_le_bytes());
                hdr[29..33].copy_from_slice(&payload_len.to_le_bytes());
                w.writer.write_all(&hdr)?;
                let data_off = w.pos + 33;
                w.writer.write_all(payload_ref)?;
                w.pos += 33 + u64::from(payload_len);
                staged_slices.push((
                    rec.space_id,
                    rec.page_no,
                    rec.lsn,
                    data_off,
                    payload_len,
                    kind,
                    rec.rec_kind == PS_REDO_REC_OPS,
                ));
            }
            w.writer.flush()?;
        }

        let mut timelines = self.timelines.write().unwrap();
        for (space_id, page_no, lsn, wal_offset, len, kind, was_redo_op) in staged_slices {
            Self::apply_put_page_slice(
                &mut timelines,
                timeline_id,
                space_id,
                page_no,
                lsn,
                wal_offset,
                len,
                kind,
            )?;
            if was_redo_op && kind == SliceKind::FullImage {
                if let Some(tl) = timelines.get_mut(&timeline_id) {
                    tl.put_page_calls = tl.put_page_calls.saturating_sub(1);
                    tl.put_redo_records += 1;
                }
            }
        }
        let tl = timelines
            .get_mut(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        if cpl_lsn > 0 {
            tl.max_lsn = tl.max_lsn.max(cpl_lsn);
        }
        if max_trx_id > 0 {
            tl.max_trx_id = max_trx_id;
        }
        if up_limit_id > 0 {
            tl.up_limit_id = up_limit_id;
        }
        tl.active_trx_ids = active_trx_ids;
        let min_replica_trx = tl
            .replica_leases
            .values()
            .copied()
            .filter(|&v| v > 0)
            .min()
            .unwrap_or(0);
        Ok((tl.max_lsn, min_replica_trx))
    }

    fn poll_updates(
        &self,
        timeline_id: u64,
        replica_id: u32,
        since_lsn: u64,
        oldest_view_trx_id: u64,
    ) -> Result<(u64, u64, u64, Vec<u64>, Vec<(u32, u32)>)> {
        let mut timelines = self.timelines.write().unwrap();
        let tl = timelines
            .get_mut(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        if replica_id > 0 {
            if oldest_view_trx_id > 0 {
                tl.replica_leases.insert(replica_id, oldest_view_trx_id);
            } else {
                tl.replica_leases.remove(&replica_id);
            }
        }
        let mut uniq_pages = BTreeSet::new();
        for (_, pages) in tl
            .invalidation_log
            .range((std::ops::Bound::Excluded(since_lsn), std::ops::Bound::Unbounded))
        {
            for &(sid, pno) in pages {
                uniq_pages.insert((sid, pno));
            }
        }
        Ok((
            tl.max_lsn,
            tl.max_trx_id,
            tl.up_limit_id,
            tl.active_trx_ids.clone(),
            uniq_pages.into_iter().collect(),
        ))
    }

    fn timeline_stats(&self, timeline_id: u64) -> Result<(u64, u64, u64)> {
        let timelines = self.timelines.read().unwrap();
        let tl = timelines
            .get(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        Ok((tl.max_lsn, tl.put_redo_records, tl.put_page_calls))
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
            let mut w = self.wal_writer.lock().unwrap();
            let mut rec = [0u8; 5 + 16 + SPACE_META_LEN];
            rec[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
            rec[4] = WAL_REC_SPACE_META;
            rec[5..13].copy_from_slice(&timeline_id.to_le_bytes());
            rec[13..21].copy_from_slice(&eff_lsn.to_le_bytes());
            rec[21..21 + SPACE_META_LEN].copy_from_slice(&payload.to_bytes());
            w.writer.write_all(&rec)?;
            w.pos += rec.len() as u64;
        }
        Self::apply_space_meta(&mut timelines, timeline_id, eff_lsn, payload)
    }

    fn put_frm(&self, timeline_id: u64, lsn: u64, frm: FrmSnapshot) -> Result<u64> {
        let mut timelines = self.timelines.write().unwrap();
        let eff_lsn = {
            let tl = timelines
                .get(&timeline_id)
                .with_context(|| format!("unknown timeline {timeline_id}"))?;
            if lsn == 0 { tl.max_lsn.max(1) } else { lsn }
        };
        {
            let mut w = self.wal_writer.lock().unwrap();
            let mut hdr = [0u8; 5 + 16 + FRM_META_HEADER_LEN];
            hdr[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
            hdr[4] = WAL_REC_FRM;
            hdr[5..13].copy_from_slice(&timeline_id.to_le_bytes());
            hdr[13..21].copy_from_slice(&eff_lsn.to_le_bytes());
            hdr[21..21 + FRM_META_HEADER_LEN].copy_from_slice(&frm.encode_header());
            w.writer.write_all(&hdr)?;
            if !frm.data.is_empty() {
                w.writer.write_all(&frm.data)?;
            }
            w.pos += (hdr.len() + frm.data.len()) as u64;
        }
        Self::apply_frm(&mut timelines, timeline_id, eff_lsn, frm)
    }

    fn branch_create(&self, src_id: u64, dst_id: u64, req_lsn: u64) -> Result<u64> {
        let mut timelines = self.timelines.write().unwrap();
        let branch_lsn = Self::apply_branch(&mut timelines, src_id, dst_id, req_lsn)?;
        {
            let mut w = self.wal_writer.lock().unwrap();
            let mut rec = [0u8; 5 + 24];
            rec[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
            rec[4] = WAL_REC_BRANCH;
            rec[5..13].copy_from_slice(&src_id.to_le_bytes());
            rec[13..21].copy_from_slice(&dst_id.to_le_bytes());
            rec[21..29].copy_from_slice(&branch_lsn.to_le_bytes());
            w.writer.write_all(&rec)?;
            w.pos += rec.len() as u64;
            w.writer.flush()?;
            w.writer.get_ref().sync_data()?;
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
        self.flush_wal_buffer_only()?;
        let timelines = self.timelines.read().unwrap();
        self.reconstruct_from_map(&timelines, timeline_id, space_id, page_no, req_lsn)
    }

    fn timeline_info(&self, timeline_id: u64) -> Result<u64> {
        let timelines = self.timelines.read().unwrap();
        let tl = timelines
            .get(&timeline_id)
            .with_context(|| format!("unknown timeline {timeline_id}"))?;
        Ok(tl.max_lsn)
    }

    fn compact(&self, timeline_id: u64) -> Result<u64> {
        self.flush_wal_buffer_only()?;
        let to_materialize: Vec<((u32, u32), u64, Vec<u8>, Vec<u64>)> = {
            let timelines = self.timelines.read().unwrap();
            let tl = timelines
                .get(&timeline_id)
                .with_context(|| format!("unknown timeline {timeline_id}"))?;
            let retain = tl.retain_lsns.clone();
            let mut items = Vec::new();
            for (&(space_id, page_no), versions) in &tl.pages {
                if let Some((&latest_lsn, &latest_slice)) = versions.iter().next_back() {
                    if latest_slice.kind != SliceKind::FullImage {
                        if let Some((_, full_bytes)) =
                            self.reconstruct_from_map(&timelines, timeline_id, space_id, page_no, latest_lsn)?
                        {
                            items.push(((space_id, page_no), latest_lsn, full_bytes, retain.clone()));
                        }
                    }
                }
            }
            items
        };

        for ((space_id, page_no), latest_lsn, full_bytes, retain) in to_materialize {
            let payload_len = full_bytes.len() as u32;
            let wal_offset = {
                let mut w = self.wal_writer.lock().unwrap();
                let mut hdr = [0u8; 5 + 28];
                hdr[0..4].copy_from_slice(&WAL_MAGIC.to_le_bytes());
                hdr[4] = WAL_REC_PUT_PAGE;
                hdr[5..13].copy_from_slice(&timeline_id.to_le_bytes());
                hdr[13..17].copy_from_slice(&space_id.to_le_bytes());
                hdr[17..21].copy_from_slice(&page_no.to_le_bytes());
                hdr[21..29].copy_from_slice(&latest_lsn.to_le_bytes());
                hdr[29..33].copy_from_slice(&payload_len.to_le_bytes());
                w.writer.write_all(&hdr)?;
                let data_off = w.pos + 33;
                w.writer.write_all(&full_bytes)?;
                w.pos += 33 + u64::from(payload_len);
                data_off
            };

            let mut timelines = self.timelines.write().unwrap();
            if let Some(tl) = timelines.get_mut(&timeline_id) {
                if let Some(versions) = tl.pages.get_mut(&(space_id, page_no)) {
                    versions.insert(
                        latest_lsn,
                        PageSlice {
                            wal_offset,
                            len: payload_len,
                            kind: SliceKind::FullImage,
                            chain_depth: 0,
                        },
                    );
                    if retain.is_empty() {
                        versions.retain(|&lsn, _| lsn == latest_lsn);
                    }
                }
            }
        }
        self.flush_wal()?;
        self.timeline_info(timeline_id)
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
                self.reconstruct_from_map(&timelines, timeline_id, space_id, 0, resolved_lsn)?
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

    fn list_frms(&self, timeline_id: u64, req_lsn: u64) -> Result<(u64, Vec<FrmSnapshot>)> {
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

        let mut all_paths = BTreeSet::new();
        for (tl, _) in &chain {
            for path in tl.frm_meta.keys() {
                all_paths.insert(path.clone());
            }
        }

        let mut result = Vec::new();
        for path in all_paths {
            for (tl, bound_lsn) in &chain {
                if let Some(versions) = tl.frm_meta.get(&path) {
                    if let Some((_, frm)) = versions.range(..=*bound_lsn).next_back() {
                        if !frm.deleted {
                            result.push(frm.clone());
                        }
                        break;
                    }
                }
            }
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
                if req.page_no == 1 {
                    match store.timeline_stats(req.timeline_id) {
                        Ok((max_lsn, redo_cnt, page_cnt)) => {
                            let mut payload = [0u8; 16];
                            payload[0..8].copy_from_slice(&redo_cnt.to_le_bytes());
                            payload[8..16].copy_from_slice(&page_cnt.to_le_bytes());
                            let resp = PsResponseHeader::new(PsStatus::Ok, max_lsn, 16);
                            stream.write_all(&resp.to_bytes())?;
                            stream.write_all(&payload)?;
                        }
                        Err(_) => {
                            let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                            stream.write_all(&resp.to_bytes())?;
                        }
                    }
                } else {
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
            PsOpCode::PutFrm => {
                ensure!(
                    (req.payload_len as usize) >= FRM_META_HEADER_LEN,
                    "invalid PUT_FRM payload length {}",
                    req.payload_len
                );
                let mut hdr_buf = [0u8; FRM_META_HEADER_LEN];
                stream.read_exact(&mut hdr_buf).context("read PUT_FRM header")?;
                let (deleted, frm_len, rel_path) = FrmSnapshot::decode_header(&hdr_buf)?;
                ensure!(
                    FRM_META_HEADER_LEN + (frm_len as usize) == req.payload_len as usize,
                    "PUT_FRM length mismatch"
                );
                let mut data = vec![0u8; frm_len as usize];
                if frm_len > 0 {
                    stream.read_exact(&mut data).context("read PUT_FRM payload")?;
                }
                match store.put_frm(
                    req.timeline_id,
                    req.lsn,
                    FrmSnapshot {
                        rel_path,
                        deleted,
                        data,
                    },
                ) {
                    Ok(lsn) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver PUT_FRM error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::ListFrms => {
                match store.list_frms(req.timeline_id, req.lsn) {
                    Ok((lsn, frms)) => {
                        let mut payload = Vec::new();
                        for f in &frms {
                            payload.extend_from_slice(&f.encode_header());
                            payload.extend_from_slice(&f.data);
                        }
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, payload.len() as u32);
                        stream.write_all(&resp.to_bytes())?;
                        if !payload.is_empty() {
                            stream.write_all(&payload)?;
                        }
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver LIST_FRMS error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::Compact => {
                match store.compact(req.timeline_id) {
                    Ok(lsn) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver COMPACT error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::PutRedo => {
                ensure!(
                    (req.payload_len as usize) >= PUT_REDO_HEADER_LEN,
                    "invalid PUT_REDO payload length {}",
                    req.payload_len
                );
                let mut payload = vec![0u8; req.payload_len as usize];
                stream.read_exact(&mut payload).context("read PUT_REDO payload")?;
                let max_trx_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                let up_limit_id = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                let n_active = u32::from_le_bytes(payload[16..20].try_into().unwrap()) as usize;
                let n_recs = u32::from_le_bytes(payload[20..24].try_into().unwrap()) as usize;
                let mut off = PUT_REDO_HEADER_LEN;
                ensure!(off + n_active * 8 <= payload.len(), "truncated PUT_REDO active_trx_ids");
                let mut active_trx_ids = Vec::with_capacity(n_active);
                for _ in 0..n_active {
                    active_trx_ids.push(u64::from_le_bytes(payload[off..off + 8].try_into().unwrap()));
                    off += 8;
                }
                let mut records = Vec::with_capacity(n_recs);
                for _ in 0..n_recs {
                    ensure!(
                        off + REDO_PAGE_REC_HEADER_LEN <= payload.len(),
                        "truncated PsRedoPageRecordHeader"
                    );
                    let hdr_bytes: &[u8; REDO_PAGE_REC_HEADER_LEN] =
                        payload[off..off + REDO_PAGE_REC_HEADER_LEN].try_into().unwrap();
                    let (space_id, page_no, lsn, rec_kind, data_len) =
                        PsRedoPageRecord::decode_header(hdr_bytes);
                    off += REDO_PAGE_REC_HEADER_LEN;
                    let dlen = data_len as usize;
                    ensure!(off + dlen <= payload.len(), "truncated PsRedoPageRecord data");
                    let data = payload[off..off + dlen].to_vec();
                    off += dlen;
                    records.push(PsRedoPageRecord {
                        space_id,
                        page_no,
                        lsn,
                        rec_kind,
                        data,
                    });
                }
                match store.put_redo(
                    req.timeline_id,
                    req.lsn,
                    max_trx_id,
                    up_limit_id,
                    active_trx_ids,
                    records,
                ) {
                    Ok((lsn, min_replica_trx)) => {
                        let resp = PsResponseHeader::new(PsStatus::Ok, lsn, 8);
                        stream.write_all(&resp.to_bytes())?;
                        stream.write_all(&min_replica_trx.to_le_bytes())?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver PUT_REDO error: {err:#}");
                        let resp = PsResponseHeader::new(PsStatus::Error, 0, 0);
                        stream.write_all(&resp.to_bytes())?;
                    }
                }
            }
            PsOpCode::PollUpdates => {
                let mut oldest_trx = 0u64;
                if req.payload_len >= 8 {
                    let mut buf = vec![0u8; req.payload_len as usize];
                    stream.read_exact(&mut buf).context("read POLL_UPDATES payload")?;
                    oldest_trx = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                }
                match store.poll_updates(req.timeline_id, req.page_no, req.lsn, oldest_trx) {
                    Ok((cpl_lsn, max_trx_id, up_limit_id, active_trx_ids, inv_pages)) => {
                        let mut out = Vec::with_capacity(
                            POLL_UPDATES_HEADER_LEN + active_trx_ids.len() * 8 + inv_pages.len() * 8,
                        );
                        out.extend_from_slice(&cpl_lsn.to_le_bytes());
                        out.extend_from_slice(&max_trx_id.to_le_bytes());
                        out.extend_from_slice(&up_limit_id.to_le_bytes());
                        out.extend_from_slice(&(active_trx_ids.len() as u32).to_le_bytes());
                        out.extend_from_slice(&(inv_pages.len() as u32).to_le_bytes());
                        for tid in active_trx_ids {
                            out.extend_from_slice(&tid.to_le_bytes());
                        }
                        for (sid, pno) in inv_pages {
                            out.extend_from_slice(&sid.to_le_bytes());
                            out.extend_from_slice(&pno.to_le_bytes());
                        }
                        let resp = PsResponseHeader::new(PsStatus::Ok, cpl_lsn, out.len() as u32);
                        stream.write_all(&resp.to_bytes())?;
                        stream.write_all(&out)?;
                    }
                    Err(err) => {
                        eprintln!("mdb_pageserver POLL_UPDATES error: {err:#}");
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
        FRM_META_HEADER_LEN, RESP_HEADER_LEN, SPACE_LIST_ENTRY_LEN, branch_create, compact,
        get_page, list_frms, list_spaces, ping, put_frm, put_page, send_space_meta, timeline_info,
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
        assert_eq!(FRM_META_HEADER_LEN, 261);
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

        assert_eq!(branch_create(&srv.socket, 1, 2, 100).unwrap(), 100);
        assert_eq!(branch_create(&srv.socket, 1, 3, 0).unwrap(), 200);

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

        let p2_t2_v250 = vec![0x55u8; 16384];
        put_page(&srv.socket, 2, 5, 2, 250, &p2_t2_v250).unwrap();
        assert_eq!(branch_create(&srv.socket, 2, 4, 0).unwrap(), 250);

        send_space_meta(&srv.socket, 3, 5, 4, true, "./test/t1.ibd", 260).unwrap();
        assert!(list_spaces(&srv.socket, 3, u64::MAX).unwrap().is_empty());

        let spaces_t4 = list_spaces(&srv.socket, 4, u64::MAX).unwrap();
        assert_eq!(spaces_t4.len(), 1);
        assert_eq!(spaces_t4[0].space_id, 5);
        assert_eq!(spaces_t4[0].size_in_pages, 4);
        assert_eq!(spaces_t4[0].rel_path, "./test/t1.ibd");
        assert_eq!(spaces_t4[0].page0, p0_v100);

        let reopened = PageStore::open(&srv.dir).unwrap();
        let (re_lsn, re_bytes) = reopened.get_page(4, 5, 2, u64::MAX).unwrap().unwrap();
        assert_eq!(re_lsn, 250);
        assert_eq!(re_bytes, p2_t2_v250);
        assert!(reopened.list_spaces(3, u64::MAX).unwrap().1.is_empty());
        assert_eq!(reopened.list_spaces(4, u64::MAX).unwrap().1.len(), 1);
    }

    #[test]
    fn delta_compression_frm_versioning_and_compaction() {
        let srv = TestServer::new("delta-frm");
        srv.spawn().unwrap();

        let base_page = vec![0xAAu8; 16384];
        put_page(&srv.socket, 1, 7, 1, 100, &base_page).unwrap();

        let mut mod_page_1 = base_page.clone();
        mod_page_1[128..148].copy_from_slice(b"row-update-version-1");
        put_page(&srv.socket, 1, 7, 1, 110, &mod_page_1).unwrap();

        let mut mod_page_2 = mod_page_1.clone();
        mod_page_2[4096..4116].copy_from_slice(b"row-update-version-2");
        put_page(&srv.socket, 1, 7, 1, 120, &mod_page_2).unwrap();

        // Check that delta encoding saved space in pageserver.wal (1 base 16KB + 2 tiny deltas < 20KB total)
        let (_, reconstructed) = get_page(&srv.socket, 1, 7, 1, u64::MAX).unwrap().unwrap();
        assert_eq!(reconstructed, mod_page_2);
        let wal_len = fs::metadata(srv.dir.join("pageserver.wal")).unwrap().len();
        assert!(wal_len < 18000, "expected delta compression in WAL, got {wal_len} bytes");

        // Versioned .frm lifecycle across LSNs
        put_frm(&srv.socket, 1, "./demo/t1.frm", false, 100, b"frm-v1").unwrap();
        put_frm(&srv.socket, 1, "./demo/t1.frm", false, 120, b"frm-v2-altered").unwrap();
        put_frm(&srv.socket, 1, "./demo/t1.frm", true, 150, b"").unwrap();

        let frms_100 = list_frms(&srv.socket, 1, 100).unwrap();
        assert_eq!(frms_100.len(), 1);
        assert_eq!(frms_100[0].data, b"frm-v1");

        let frms_130 = list_frms(&srv.socket, 1, 130).unwrap();
        assert_eq!(frms_130.len(), 1);
        assert_eq!(frms_130[0].data, b"frm-v2-altered");

        let frms_160 = list_frms(&srv.socket, 1, 160).unwrap();
        assert!(frms_160.is_empty());

        // Branch at historical LSN 110 before compaction
        assert_eq!(branch_create(&srv.socket, 1, 2, 110).unwrap(), 110);
        compact(&srv.socket, 1).unwrap();

        // Both historical branch (LSN 110) and head of timeline 1 (LSN 120) must remain intact
        let (_, branch_page) = get_page(&srv.socket, 2, 7, 1, u64::MAX).unwrap().unwrap();
        assert_eq!(branch_page, mod_page_1);
        let (_, head_page) = get_page(&srv.socket, 1, 7, 1, u64::MAX).unwrap().unwrap();
        assert_eq!(head_page, mod_page_2);
    }

    #[test]
    fn aurora_redo_applier_and_replica_poll_updates() {
        use protocol::{poll_updates, put_redo, timeline_stats};

        let srv = TestServer::new("aurora-redo");
        srv.spawn().unwrap();

        // Batch 1 (LSN 500): INIT_PAGE + WRITE + MEMSET on (space=9, page=3)
        let mut ops1 = Vec::new();
        ops1.push(PS_PHYS_INIT_PAGE);
        ops1.extend_from_slice(&16384u32.to_le_bytes());
        ops1.push(PS_PHYS_WRITE);
        ops1.extend_from_slice(&100u16.to_le_bytes());
        ops1.extend_from_slice(&12u16.to_le_bytes());
        ops1.extend_from_slice(b"aurora-row-1");
        ops1.push(PS_PHYS_MEMSET);
        ops1.extend_from_slice(&200u16.to_le_bytes());
        ops1.extend_from_slice(&16u16.to_le_bytes());
        ops1.push(0x7F);

        let rec1 = PsRedoPageRecord {
            space_id: 9,
            page_no: 3,
            lsn: 500,
            rec_kind: PS_REDO_REC_OPS,
            data: ops1,
        };
        let (lsn1, min_trx1) = put_redo(&srv.socket, 1, 500, 42, 40, &[40, 41], &[rec1]).unwrap();
        assert_eq!(lsn1, 500);
        assert_eq!(min_trx1, 0);

        // Batch 2 (LSN 600): MEMMOVE + WRITE on (space=9, page=3)
        let mut ops2 = Vec::new();
        ops2.push(PS_PHYS_MEMMOVE);
        ops2.extend_from_slice(&300u16.to_le_bytes()); // dst
        ops2.extend_from_slice(&100u16.to_le_bytes()); // src
        ops2.extend_from_slice(&12u16.to_le_bytes());  // len
        ops2.push(PS_PHYS_WRITE);
        ops2.extend_from_slice(&100u16.to_le_bytes());
        ops2.extend_from_slice(&12u16.to_le_bytes());
        ops2.extend_from_slice(b"aurora-row-2");

        let rec2 = PsRedoPageRecord {
            space_id: 9,
            page_no: 3,
            lsn: 600,
            rec_kind: PS_REDO_REC_OPS,
            data: ops2,
        };
        put_redo(&srv.socket, 1, 600, 45, 44, &[44], &[rec2]).unwrap();

        // Verify PITR reconstruction at LSN 500 vs LSN 600
        let (_, page_500) = get_page(&srv.socket, 1, 9, 3, 500).unwrap().unwrap();
        assert_eq!(&page_500[4..8], &3u32.to_be_bytes());
        assert_eq!(&page_500[34..38], &9u32.to_be_bytes());
        assert_eq!(&page_500[100..112], b"aurora-row-1");
        assert!(page_500[200..216].iter().all(|&b| b == 0x7F));

        let (_, page_600) = get_page(&srv.socket, 1, 9, 3, 600).unwrap().unwrap();
        assert_eq!(&page_600[100..112], b"aurora-row-2");
        assert_eq!(&page_600[300..312], b"aurora-row-1");

        // Verify Read Replica poll_updates and Undo Retention Lease feedback
        let poll = poll_updates(&srv.socket, 1, 1, 0, 38).unwrap();
        assert_eq!(poll.cpl_lsn, 600);
        assert_eq!(poll.max_trx_id, 45);
        assert_eq!(poll.up_limit_id, 44);
        assert_eq!(poll.active_trx_ids, vec![44]);
        assert_eq!(poll.invalidated_pages, vec![(9, 3)]);

        let (_, min_trx2) = put_redo(&srv.socket, 1, 610, 46, 46, &[], &[]).unwrap();
        assert_eq!(min_trx2, 38);

        let (max_lsn, redo_cnt, page_cnt) = timeline_stats(&srv.socket, 1).unwrap();
        assert_eq!(max_lsn, 610);
        assert_eq!(redo_cnt, 2);
        assert_eq!(page_cnt, 0);
    }
}
