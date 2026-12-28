#![allow(dead_code)]

use anyhow::{Context, Result, bail, ensure};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

pub const PS_MAGIC: u32 = 0x4D44_4250;
pub const PS_MAX_PATH_LEN: usize = 256;
pub const REQ_HEADER_LEN: usize = 44;
pub const RESP_HEADER_LEN: usize = 20;
pub const SPACE_META_LEN: usize = 265;
pub const SPACE_LIST_ENTRY_LEN: usize = 276;
pub const FRM_META_HEADER_LEN: usize = 261;
pub const PUT_REDO_HEADER_LEN: usize = 24;
pub const REDO_PAGE_REC_HEADER_LEN: usize = 24;
pub const POLL_UPDATES_HEADER_LEN: usize = 32;

pub const PS_REDO_REC_FULL_INIT: u8 = 0;
pub const PS_REDO_REC_OPS: u8 = 1;

pub const PS_PHYS_INIT_PAGE: u8 = 0x10;
pub const PS_PHYS_WRITE: u8 = 0x30;
pub const PS_PHYS_MEMSET: u8 = 0x40;
pub const PS_PHYS_MEMMOVE: u8 = 0x50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PsOpCode {
    Ping = 1,
    GetPage = 2,
    PutPage = 3,
    BranchCreate = 4,
    TimelineInfo = 5,
    ListSpaces = 6,
    SpaceMeta = 7,
    PutFrm = 8,
    ListFrms = 9,
    Compact = 10,
    PutRedo = 11,
    PollUpdates = 12,
}

impl PsOpCode {
    pub fn from_u8(val: u8) -> Result<Self> {
        match val {
            1 => Ok(Self::Ping),
            2 => Ok(Self::GetPage),
            3 => Ok(Self::PutPage),
            4 => Ok(Self::BranchCreate),
            5 => Ok(Self::TimelineInfo),
            6 => Ok(Self::ListSpaces),
            7 => Ok(Self::SpaceMeta),
            8 => Ok(Self::PutFrm),
            9 => Ok(Self::ListFrms),
            10 => Ok(Self::Compact),
            11 => Ok(Self::PutRedo),
            12 => Ok(Self::PollUpdates),
            other => bail!("unknown pageserver opcode {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PsStatus {
    Ok = 0,
    NotFound = 1,
    Error = 2,
}

impl PsStatus {
    pub fn from_u8(val: u8) -> Result<Self> {
        match val {
            0 => Ok(Self::Ok),
            1 => Ok(Self::NotFound),
            2 => Ok(Self::Error),
            other => bail!("unknown pageserver status {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PsRequestHeader {
    pub magic: u32,
    pub op: u8,
    pub timeline_id: u64,
    pub dst_timeline_id: u64,
    pub space_id: u32,
    pub page_no: u32,
    pub lsn: u64,
    pub payload_len: u32,
}

impl PsRequestHeader {
    pub fn new(op: PsOpCode, timeline_id: u64) -> Self {
        Self {
            magic: PS_MAGIC,
            op: op as u8,
            timeline_id,
            dst_timeline_id: 0,
            space_id: 0,
            page_no: 0,
            lsn: 0,
            payload_len: 0,
        }
    }

    pub fn to_bytes(self) -> [u8; REQ_HEADER_LEN] {
        let mut buf = [0u8; REQ_HEADER_LEN];
        buf[0..4].copy_from_slice(&self.magic.to_le_bytes());
        buf[4] = self.op;
        buf[8..16].copy_from_slice(&self.timeline_id.to_le_bytes());
        buf[16..24].copy_from_slice(&self.dst_timeline_id.to_le_bytes());
        buf[24..28].copy_from_slice(&self.space_id.to_le_bytes());
        buf[28..32].copy_from_slice(&self.page_no.to_le_bytes());
        buf[32..40].copy_from_slice(&self.lsn.to_le_bytes());
        buf[40..44].copy_from_slice(&self.payload_len.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8; REQ_HEADER_LEN]) -> Result<Self> {
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        ensure!(magic == PS_MAGIC, "invalid request magic 0x{magic:08x}");
        Ok(Self {
            magic,
            op: buf[4],
            timeline_id: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            dst_timeline_id: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            space_id: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            page_no: u32::from_le_bytes(buf[28..32].try_into().unwrap()),
            lsn: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
            payload_len: u32::from_le_bytes(buf[40..44].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PsResponseHeader {
    pub magic: u32,
    pub status: u8,
    pub lsn: u64,
    pub payload_len: u32,
}

impl PsResponseHeader {
    pub fn new(status: PsStatus, lsn: u64, payload_len: u32) -> Self {
        Self {
            magic: PS_MAGIC,
            status: status as u8,
            lsn,
            payload_len,
        }
    }

    pub fn to_bytes(self) -> [u8; RESP_HEADER_LEN] {
        let mut buf = [0u8; RESP_HEADER_LEN];
        buf[0..4].copy_from_slice(&self.magic.to_le_bytes());
        buf[4] = self.status;
        buf[8..16].copy_from_slice(&self.lsn.to_le_bytes());
        buf[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8; RESP_HEADER_LEN]) -> Result<Self> {
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        ensure!(magic == PS_MAGIC, "invalid response magic 0x{magic:08x}");
        Ok(Self {
            magic,
            status: buf[4],
            lsn: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            payload_len: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsSpaceMetaPayload {
    pub space_id: u32,
    pub size_in_pages: u32,
    pub deleted: bool,
    pub rel_path: String,
}

impl PsSpaceMetaPayload {
    pub fn to_bytes(&self) -> [u8; SPACE_META_LEN] {
        let mut buf = [0u8; SPACE_META_LEN];
        buf[0..4].copy_from_slice(&self.space_id.to_le_bytes());
        buf[4..8].copy_from_slice(&self.size_in_pages.to_le_bytes());
        buf[8] = u8::from(self.deleted);
        let bytes = self.rel_path.as_bytes();
        let copy_len = bytes.len().min(PS_MAX_PATH_LEN - 1);
        buf[9..9 + copy_len].copy_from_slice(&bytes[..copy_len]);
        buf
    }

    pub fn from_bytes(buf: &[u8; SPACE_META_LEN]) -> Result<Self> {
        let space_id = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let size_in_pages = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let deleted = buf[8] != 0;
        let path_slice = &buf[9..9 + PS_MAX_PATH_LEN];
        let end = path_slice.iter().position(|&b| b == 0).unwrap_or(PS_MAX_PATH_LEN);
        let rel_path = std::str::from_utf8(&path_slice[..end])
            .context("invalid UTF-8 in PsSpaceMetaPayload::rel_path")?
            .to_owned();
        Ok(Self {
            space_id,
            size_in_pages,
            deleted,
            rel_path,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceSnapshot {
    pub space_id: u32,
    pub size_in_pages: u32,
    pub page0_lsn: u64,
    pub rel_path: String,
    pub page0: Vec<u8>,
}

impl SpaceSnapshot {
    pub fn encode_entry(&self) -> [u8; SPACE_LIST_ENTRY_LEN] {
        let mut buf = [0u8; SPACE_LIST_ENTRY_LEN];
        buf[0..4].copy_from_slice(&self.space_id.to_le_bytes());
        buf[4..8].copy_from_slice(&self.size_in_pages.to_le_bytes());
        buf[8..16].copy_from_slice(&self.page0_lsn.to_le_bytes());
        buf[16..20].copy_from_slice(&(self.page0.len() as u32).to_le_bytes());
        let bytes = self.rel_path.as_bytes();
        let copy_len = bytes.len().min(PS_MAX_PATH_LEN - 1);
        buf[20..20 + copy_len].copy_from_slice(&bytes[..copy_len]);
        buf
    }

    pub fn decode_entry(buf: &[u8; SPACE_LIST_ENTRY_LEN]) -> Result<(u32, u32, u64, u32, String)> {
        let space_id = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let size_in_pages = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let page0_lsn = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let page0_len = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        let path_slice = &buf[20..20 + PS_MAX_PATH_LEN];
        let end = path_slice.iter().position(|&b| b == 0).unwrap_or(PS_MAX_PATH_LEN);
        let rel_path = std::str::from_utf8(&path_slice[..end])
            .context("invalid UTF-8 in PsSpaceListEntry::rel_path")?
            .to_owned();
        Ok((space_id, size_in_pages, page0_lsn, page0_len, rel_path))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrmSnapshot {
    pub rel_path: String,
    pub deleted: bool,
    pub data: Vec<u8>,
}

impl FrmSnapshot {
    pub fn encode_header(&self) -> [u8; FRM_META_HEADER_LEN] {
        let mut buf = [0u8; FRM_META_HEADER_LEN];
        buf[0] = u8::from(self.deleted);
        buf[1..5].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        let bytes = self.rel_path.as_bytes();
        let copy_len = bytes.len().min(PS_MAX_PATH_LEN - 1);
        buf[5..5 + copy_len].copy_from_slice(&bytes[..copy_len]);
        buf
    }

    pub fn decode_header(buf: &[u8; FRM_META_HEADER_LEN]) -> Result<(bool, u32, String)> {
        let deleted = buf[0] != 0;
        let frm_len = u32::from_le_bytes(buf[1..5].try_into().unwrap());
        let path_slice = &buf[5..5 + PS_MAX_PATH_LEN];
        let end = path_slice.iter().position(|&b| b == 0).unwrap_or(PS_MAX_PATH_LEN);
        let rel_path = std::str::from_utf8(&path_slice[..end])
            .context("invalid UTF-8 in PsFrmMetaHeader::rel_path")?
            .to_owned();
        Ok((deleted, frm_len, rel_path))
    }
}

fn connect(socket: &Path) -> Result<UnixStream> {
    UnixStream::connect(socket).with_context(|| format!("connect to pageserver {}", socket.display()))
}

fn read_response(stream: &mut UnixStream) -> Result<(PsResponseHeader, Vec<u8>)> {
    let mut hdr_buf = [0u8; RESP_HEADER_LEN];
    stream.read_exact(&mut hdr_buf).context("read pageserver response header")?;
    let hdr = PsResponseHeader::from_bytes(&hdr_buf)?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    if hdr.payload_len > 0 {
        stream.read_exact(&mut payload).context("read pageserver response payload")?;
    }
    Ok((hdr, payload))
}

pub fn ping(socket: &Path) -> Result<()> {
    let mut stream = connect(socket)?;
    let req = PsRequestHeader::new(PsOpCode::Ping, 1);
    stream.write_all(&req.to_bytes())?;
    let (resp, _) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "ping failed with status {}", resp.status);
    Ok(())
}

pub fn put_page(
    socket: &Path,
    timeline_id: u64,
    space_id: u32,
    page_no: u32,
    lsn: u64,
    page: &[u8],
) -> Result<u64> {
    let mut stream = connect(socket)?;
    let mut req = PsRequestHeader::new(PsOpCode::PutPage, timeline_id);
    req.space_id = space_id;
    req.page_no = page_no;
    req.lsn = lsn;
    req.payload_len = page.len() as u32;
    stream.write_all(&req.to_bytes())?;
    stream.write_all(page)?;
    let (resp, _) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "put_page failed with status {}", resp.status);
    Ok(resp.lsn)
}

pub fn get_page(
    socket: &Path,
    timeline_id: u64,
    space_id: u32,
    page_no: u32,
    req_lsn: u64,
) -> Result<Option<(u64, Vec<u8>)>> {
    let mut stream = connect(socket)?;
    let mut req = PsRequestHeader::new(PsOpCode::GetPage, timeline_id);
    req.space_id = space_id;
    req.page_no = page_no;
    req.lsn = req_lsn;
    req.payload_len = 16384;
    stream.write_all(&req.to_bytes())?;
    let (resp, payload) = read_response(&mut stream)?;
    match PsStatus::from_u8(resp.status)? {
        PsStatus::Ok => Ok(Some((resp.lsn, payload))),
        PsStatus::NotFound => Ok(None),
        PsStatus::Error => bail!("get_page returned error status"),
    }
}

pub fn send_space_meta(
    socket: &Path,
    timeline_id: u64,
    space_id: u32,
    size_in_pages: u32,
    deleted: bool,
    rel_path: &str,
    lsn: u64,
) -> Result<u64> {
    let mut stream = connect(socket)?;
    let meta = PsSpaceMetaPayload {
        space_id,
        size_in_pages,
        deleted,
        rel_path: rel_path.to_owned(),
    };
    let meta_bytes = meta.to_bytes();
    let mut req = PsRequestHeader::new(PsOpCode::SpaceMeta, timeline_id);
    req.space_id = space_id;
    req.lsn = lsn;
    req.payload_len = meta_bytes.len() as u32;
    stream.write_all(&req.to_bytes())?;
    stream.write_all(&meta_bytes)?;
    let (resp, _) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "send_space_meta failed with status {}", resp.status);
    Ok(resp.lsn)
}

pub fn branch_create(
    socket: &Path,
    src_timeline_id: u64,
    dst_timeline_id: u64,
    req_lsn: u64,
) -> Result<u64> {
    let mut stream = connect(socket)?;
    let mut req = PsRequestHeader::new(PsOpCode::BranchCreate, src_timeline_id);
    req.dst_timeline_id = dst_timeline_id;
    req.lsn = req_lsn;
    stream.write_all(&req.to_bytes())?;
    let (resp, _) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "branch_create failed with status {}", resp.status);
    Ok(resp.lsn)
}

pub fn timeline_info(socket: &Path, timeline_id: u64) -> Result<u64> {
    let mut stream = connect(socket)?;
    let req = PsRequestHeader::new(PsOpCode::TimelineInfo, timeline_id);
    stream.write_all(&req.to_bytes())?;
    let (resp, _) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "timeline_info failed with status {}", resp.status);
    Ok(resp.lsn)
}

pub fn list_spaces(
    socket: &Path,
    timeline_id: u64,
    req_lsn: u64,
) -> Result<Vec<SpaceSnapshot>> {
    let mut stream = connect(socket)?;
    let mut req = PsRequestHeader::new(PsOpCode::ListSpaces, timeline_id);
    req.lsn = req_lsn;
    stream.write_all(&req.to_bytes())?;
    let (resp, payload) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "list_spaces failed with status {}", resp.status);
    let mut offset = 0usize;
    let mut spaces = Vec::new();
    while offset < payload.len() {
        ensure!(offset + SPACE_LIST_ENTRY_LEN <= payload.len(), "truncated PsSpaceListEntry");
        let entry_bytes: &[u8; SPACE_LIST_ENTRY_LEN] =
            payload[offset..offset + SPACE_LIST_ENTRY_LEN].try_into().unwrap();
        let (space_id, size_in_pages, page0_lsn, page0_len, rel_path) =
            SpaceSnapshot::decode_entry(entry_bytes)?;
        offset += SPACE_LIST_ENTRY_LEN;
        let len = page0_len as usize;
        ensure!(offset + len <= payload.len(), "truncated page0 in list_spaces");
        let page0 = payload[offset..offset + len].to_vec();
        offset += len;
        spaces.push(SpaceSnapshot {
            space_id,
            size_in_pages,
            page0_lsn,
            rel_path,
            page0,
        });
    }
    Ok(spaces)
}

pub fn put_frm(
    socket: &Path,
    timeline_id: u64,
    rel_path: &str,
    deleted: bool,
    lsn: u64,
    frm_data: &[u8],
) -> Result<u64> {
    let mut stream = connect(socket)?;
    let snap = FrmSnapshot {
        rel_path: rel_path.to_owned(),
        deleted,
        data: frm_data.to_vec(),
    };
    let hdr_bytes = snap.encode_header();
    let mut req = PsRequestHeader::new(PsOpCode::PutFrm, timeline_id);
    req.lsn = lsn;
    req.payload_len = (hdr_bytes.len() + frm_data.len()) as u32;
    stream.write_all(&req.to_bytes())?;
    stream.write_all(&hdr_bytes)?;
    if !frm_data.is_empty() {
        stream.write_all(frm_data)?;
    }
    let (resp, _) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "put_frm failed with status {}", resp.status);
    Ok(resp.lsn)
}

pub fn list_frms(
    socket: &Path,
    timeline_id: u64,
    req_lsn: u64,
) -> Result<Vec<FrmSnapshot>> {
    let mut stream = connect(socket)?;
    let mut req = PsRequestHeader::new(PsOpCode::ListFrms, timeline_id);
    req.lsn = req_lsn;
    stream.write_all(&req.to_bytes())?;
    let (resp, payload) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "list_frms failed with status {}", resp.status);
    let mut offset = 0usize;
    let mut frms = Vec::new();
    while offset < payload.len() {
        ensure!(offset + FRM_META_HEADER_LEN <= payload.len(), "truncated PsFrmMetaHeader");
        let hdr_bytes: &[u8; FRM_META_HEADER_LEN] =
            payload[offset..offset + FRM_META_HEADER_LEN].try_into().unwrap();
        let (deleted, frm_len, rel_path) = FrmSnapshot::decode_header(hdr_bytes)?;
        offset += FRM_META_HEADER_LEN;
        let len = frm_len as usize;
        ensure!(offset + len <= payload.len(), "truncated frm payload in list_frms");
        let data = payload[offset..offset + len].to_vec();
        offset += len;
        frms.push(FrmSnapshot {
            rel_path,
            deleted,
            data,
        });
    }
    Ok(frms)
}

pub fn compact(socket: &Path, timeline_id: u64) -> Result<u64> {
    let mut stream = connect(socket)?;
    let req = PsRequestHeader::new(PsOpCode::Compact, timeline_id);
    stream.write_all(&req.to_bytes())?;
    let (resp, _) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "compact failed with status {}", resp.status);
    Ok(resp.lsn)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsRedoPageRecord {
    pub space_id: u32,
    pub page_no: u32,
    pub lsn: u64,
    pub rec_kind: u8,
    pub data: Vec<u8>,
}

impl PsRedoPageRecord {
    pub fn encode_header(&self) -> [u8; REDO_PAGE_REC_HEADER_LEN] {
        let mut buf = [0u8; REDO_PAGE_REC_HEADER_LEN];
        buf[0..4].copy_from_slice(&self.space_id.to_le_bytes());
        buf[4..8].copy_from_slice(&self.page_no.to_le_bytes());
        buf[8..16].copy_from_slice(&self.lsn.to_le_bytes());
        buf[16] = self.rec_kind;
        buf[20..24].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        buf
    }

    pub fn decode_header(buf: &[u8; REDO_PAGE_REC_HEADER_LEN]) -> (u32, u32, u64, u8, u32) {
        let space_id = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let page_no = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let lsn = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let rec_kind = buf[16];
        let data_len = u32::from_le_bytes(buf[20..24].try_into().unwrap());
        (space_id, page_no, lsn, rec_kind, data_len)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsPollUpdatesResult {
    pub cpl_lsn: u64,
    pub max_trx_id: u64,
    pub up_limit_id: u64,
    pub active_trx_ids: Vec<u64>,
    pub invalidated_pages: Vec<(u32, u32)>,
}

pub fn put_redo(
    socket: &Path,
    timeline_id: u64,
    cpl_lsn: u64,
    max_trx_id: u64,
    up_limit_id: u64,
    active_trx_ids: &[u64],
    records: &[PsRedoPageRecord],
) -> Result<(u64, u64)> {
    let mut stream = connect(socket)?;
    let mut payload = Vec::new();
    let mut hdr = [0u8; PUT_REDO_HEADER_LEN];
    hdr[0..8].copy_from_slice(&max_trx_id.to_le_bytes());
    hdr[8..16].copy_from_slice(&up_limit_id.to_le_bytes());
    hdr[16..20].copy_from_slice(&(active_trx_ids.len() as u32).to_le_bytes());
    hdr[20..24].copy_from_slice(&(records.len() as u32).to_le_bytes());
    payload.extend_from_slice(&hdr);
    for &tid in active_trx_ids {
        payload.extend_from_slice(&tid.to_le_bytes());
    }
    for rec in records {
        payload.extend_from_slice(&rec.encode_header());
        payload.extend_from_slice(&rec.data);
    }

    let mut req = PsRequestHeader::new(PsOpCode::PutRedo, timeline_id);
    req.lsn = cpl_lsn;
    req.payload_len = payload.len() as u32;
    stream.write_all(&req.to_bytes())?;
    stream.write_all(&payload)?;
    let (resp, resp_payload) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "put_redo failed with status {}", resp.status);
    let min_replica_trx = if resp_payload.len() >= 8 {
        u64::from_le_bytes(resp_payload[0..8].try_into().unwrap())
    } else {
        0
    };
    Ok((resp.lsn, min_replica_trx))
}

pub fn poll_updates(
    socket: &Path,
    timeline_id: u64,
    replica_id: u32,
    since_lsn: u64,
    oldest_view_trx_id: u64,
) -> Result<PsPollUpdatesResult> {
    let mut stream = connect(socket)?;
    let mut req = PsRequestHeader::new(PsOpCode::PollUpdates, timeline_id);
    req.page_no = replica_id;
    req.lsn = since_lsn;
    req.payload_len = 8;
    stream.write_all(&req.to_bytes())?;
    stream.write_all(&oldest_view_trx_id.to_le_bytes())?;
    let (resp, payload) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "poll_updates failed with status {}", resp.status);
    ensure!(payload.len() >= POLL_UPDATES_HEADER_LEN, "truncated poll_updates payload");
    let cpl_lsn = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let max_trx_id = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    let up_limit_id = u64::from_le_bytes(payload[16..24].try_into().unwrap());
    let n_active = u32::from_le_bytes(payload[24..28].try_into().unwrap()) as usize;
    let n_inv = u32::from_le_bytes(payload[28..32].try_into().unwrap()) as usize;
    let expected = POLL_UPDATES_HEADER_LEN + n_active * 8 + n_inv * 8;
    ensure!(payload.len() >= expected, "truncated poll_updates arrays");
    let mut off = POLL_UPDATES_HEADER_LEN;
    let mut active_trx_ids = Vec::with_capacity(n_active);
    for _ in 0..n_active {
        active_trx_ids.push(u64::from_le_bytes(payload[off..off + 8].try_into().unwrap()));
        off += 8;
    }
    let mut invalidated_pages = Vec::with_capacity(n_inv);
    for _ in 0..n_inv {
        let sid = u32::from_le_bytes(payload[off..off + 4].try_into().unwrap());
        let pno = u32::from_le_bytes(payload[off + 4..off + 8].try_into().unwrap());
        invalidated_pages.push((sid, pno));
        off += 8;
    }
    Ok(PsPollUpdatesResult {
        cpl_lsn,
        max_trx_id,
        up_limit_id,
        active_trx_ids,
        invalidated_pages,
    })
}

pub fn timeline_stats(socket: &Path, timeline_id: u64) -> Result<(u64, u64, u64)> {
    let mut stream = connect(socket)?;
    let mut req = PsRequestHeader::new(PsOpCode::TimelineInfo, timeline_id);
    req.page_no = 1;
    stream.write_all(&req.to_bytes())?;
    let (resp, payload) = read_response(&mut stream)?;
    ensure!(PsStatus::from_u8(resp.status)? == PsStatus::Ok, "timeline_stats failed with status {}", resp.status);
    if payload.len() >= 16 {
        let redo_cnt = u64::from_le_bytes(payload[0..8].try_into().unwrap());
        let page_cnt = u64::from_le_bytes(payload[8..16].try_into().unwrap());
        Ok((resp.lsn, redo_cnt, page_cnt))
    } else {
        Ok((resp.lsn, 0, 0))
    }
}
