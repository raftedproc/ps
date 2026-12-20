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
