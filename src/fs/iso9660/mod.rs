//! ISO9660 только для чтения: PVD, Joliet и ограниченный Rock Ridge.

mod susp;

use crate::drivers::BlockDevice;
use crate::fs::{device::read_bytes, FsError};
use crate::vfs::{FsStat, VfsError, VfsNode, VfsResult};
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

const BLOCK: u64 = 2048;
const MAX_DIRECTORY: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 1024;

pub(super) fn both32(b: &[u8]) -> Result<u32, FsError> {
    if b.len() < 8 {
        return Err(FsError::Corrupt);
    }
    let le = u32::from_le_bytes(b[..4].try_into().unwrap());
    let be = u32::from_be_bytes(b[4..8].try_into().unwrap());
    if le != be {
        return Err(FsError::Corrupt);
    }
    Ok(le)
}

fn both16(b: &[u8]) -> Result<u16, FsError> {
    if b.len() < 4 {
        return Err(FsError::Corrupt);
    }
    let le = u16::from_le_bytes(b[..2].try_into().unwrap());
    if le != u16::from_be_bytes(b[2..4].try_into().unwrap()) {
        return Err(FsError::Corrupt);
    }
    Ok(le)
}

#[derive(Clone)]
struct Record {
    extent: u32,
    len: u64,
    directory: bool,
    ino: u64,
    name: String,
    rr: susp::Metadata,
}

struct Volume {
    dev: Arc<dyn BlockDevice>,
    bytes: u64,
    data_start: u64,
    joliet: bool,
    susp_skip: Option<usize>,
}

impl Volume {
    fn read(&self, offset: u64, dst: &mut [u8]) -> Result<(), FsError> {
        if offset
            .checked_add(dst.len() as u64)
            .filter(|end| *end <= self.bytes)
            .is_none()
        {
            return Err(FsError::Corrupt);
        }
        read_bytes(self.dev.as_ref(), offset, dst)
    }

    fn record(&self, raw: &[u8], position: u64, root: bool) -> Result<Record, FsError> {
        if raw.len() < 34 || raw[0] as usize != raw.len() || raw[32] == 0 {
            return Err(FsError::Corrupt);
        }
        let n = raw[32] as usize;
        let su = 33 + n + usize::from(n % 2 == 0);
        if su > raw.len() {
            return Err(FsError::Corrupt);
        }
        if raw[1] != 0 || raw[25] & !3 != 0 || raw[26] != 0 || raw[27] != 0 {
            return Err(FsError::Unsupported);
        }
        if both16(&raw[28..32])? != 1 {
            return Err(FsError::Unsupported);
        }
        let extent = both32(&raw[2..10])?;
        let len = both32(&raw[10..18])? as u64;
        let start = extent as u64 * BLOCK;
        if len != 0 && start < self.data_start {
            return Err(FsError::Corrupt);
        }
        if start
            .checked_add(len)
            .filter(|end| *end <= self.bytes)
            .is_none()
        {
            return Err(FsError::Corrupt);
        }
        let directory = raw[25] & 2 != 0;
        if directory && (len == 0 || len > MAX_DIRECTORY) {
            return Err(FsError::Unsupported);
        }
        let special = n == 1 && raw[33] <= 1;
        let mut rr = susp::Metadata::default();
        if let Some(skip) = self.susp_skip {
            let area = &raw[su..];
            if !area.is_empty() {
                let area = area.get(skip..).ok_or(FsError::Corrupt)?;
                rr = susp::parse(self, area)?;
            }
        }
        rr.validate(directory)?;
        let name = if root {
            String::from("/")
        } else if special {
            String::from(if raw[33] == 0 { "." } else { ".." })
        } else if let Some(name) = &rr.name {
            name.clone()
        } else {
            decode_name(&raw[33..33 + n], self.joliet)?
        };
        if !special && !root {
            validate_name(&name)?;
        }
        // Directories are identified by their data extent, files by their record
        // position (empty files may legitimately share an extent).
        let ino = if let Some(serial) = rr.serial {
            (1u64 << 61) | serial as u64
        } else if directory {
            (1u64 << 62) | start
        } else {
            position + 1
        };
        Ok(Record {
            extent,
            len,
            directory,
            ino,
            name,
            rr,
        })
    }

    fn entries(self: &Arc<Self>, dir: &Record) -> Result<Vec<Arc<dyn VfsNode>>, FsError> {
        if !dir.directory {
            return Err(FsError::Unsupported);
        }
        let mut out: Vec<Arc<dyn VfsNode>> = Vec::new();
        let mut names = BTreeSet::new();
        let base = dir.extent as u64 * BLOCK;
        let mut sector = [0u8; BLOCK as usize];
        let mut count = 0usize;
        for offset in (0..dir.len).step_by(BLOCK as usize) {
            sector.fill(0);
            let chunk = core::cmp::min(BLOCK, dir.len - offset) as usize;
            self.read(base + offset, &mut sector[..chunk])?;
            let mut at = 0;
            while at < chunk {
                let len = sector[at] as usize;
                if len == 0 {
                    if sector[at..chunk].iter().any(|byte| *byte != 0) {
                        return Err(FsError::Corrupt);
                    }
                    break;
                } // ISO sector tail padding, not EOF.
                if len < 34 || at + len > chunk {
                    return Err(FsError::Corrupt);
                }
                count += 1;
                if count > MAX_ENTRIES {
                    return Err(FsError::Unsupported);
                }
                let entry = self.record(&sector[at..at + len], base + offset + at as u64, false)?;
                at += len;
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                if !names.insert(entry.name.clone()) {
                    return Err(FsError::Corrupt);
                }
                out.push(Arc::new(Node {
                    volume: self.clone(),
                    record: entry,
                }));
            }
        }
        Ok(out)
    }

    fn find(
        self: &Arc<Self>,
        dir: &Record,
        name: &str,
    ) -> Result<Option<Arc<dyn VfsNode>>, FsError> {
        if !dir.directory {
            return Err(FsError::Unsupported);
        }
        let base = dir.extent as u64 * BLOCK;
        let mut sector = [0u8; BLOCK as usize];
        let mut count = 0usize;
        for offset in (0..dir.len).step_by(BLOCK as usize) {
            sector.fill(0);
            let chunk = core::cmp::min(BLOCK, dir.len - offset) as usize;
            self.read(base + offset, &mut sector[..chunk])?;
            let mut at = 0;
            while at < chunk {
                let len = sector[at] as usize;
                if len == 0 {
                    if sector[at..chunk].iter().any(|byte| *byte != 0) {
                        return Err(FsError::Corrupt);
                    }
                    break;
                }
                if len < 34 || at + len > chunk {
                    return Err(FsError::Corrupt);
                }
                count += 1;
                if count > MAX_ENTRIES {
                    return Err(FsError::Unsupported);
                }
                let entry = self.record(&sector[at..at + len], base + offset + at as u64, false)?;
                at += len;
                if entry.name == name {
                    return Ok(Some(Arc::new(Node {
                        volume: self.clone(),
                        record: entry,
                    })));
                }
            }
        }
        Ok(None)
    }
}

pub(super) fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\0')
    {
        return Err(FsError::Corrupt);
    }
    Ok(())
}

fn decode_name(raw: &[u8], joliet: bool) -> Result<String, FsError> {
    let mut name = String::new();
    if joliet {
        if raw.len() % 2 != 0 {
            return Err(FsError::Corrupt);
        }
        for pair in raw.chunks_exact(2) {
            let unit = u16::from_be_bytes([pair[0], pair[1]]);
            let ch = char::from_u32(unit as u32).ok_or(FsError::Corrupt)?;
            if unit == 0 {
                return Err(FsError::Corrupt);
            }
            name.push(ch);
        }
    } else {
        if !raw.is_ascii() {
            return Err(FsError::Unsupported);
        }
        name.push_str(core::str::from_utf8(raw).map_err(|_| FsError::Corrupt)?);
    }
    if let Some((stem, version)) = name.rsplit_once(';') {
        if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) {
            return Err(FsError::Corrupt);
        }
        name.truncate(stem.len());
    }
    if name.ends_with('.') {
        name.pop();
    }
    validate_name(&name)?;
    Ok(name)
}

/// Распознаёт ISO по ограниченному скану дескрипторов; ничего не записывает.
pub fn probe(dev: &dyn BlockDevice) -> bool {
    descriptors(dev)
        .and_then(|(pvd, _, terminator)| {
            let bytes = descriptor_size(&pvd, dev)?;
            if (terminator + 1) * BLOCK > bytes {
                return Err(FsError::Corrupt);
            }
            Ok(bytes)
        })
        .is_ok()
}

fn descriptors(dev: &dyn BlockDevice) -> Result<([u8; 2048], Option<[u8; 2048]>, u64), FsError> {
    let mut primary = None;
    let mut joliet = None;
    let mut level = 0;
    for block in 16..80 {
        let mut d = [0u8; 2048];
        read_bytes(dev, block * BLOCK, &mut d)?;
        if &d[1..6] != b"CD001" || d[6] != 1 {
            return Err(FsError::BadSuperBlock);
        }
        match d[0] {
            1 => {
                if primary.is_some() {
                    return Err(FsError::Corrupt);
                }
                primary = Some(d);
            }
            2 if &d[88..90] == b"%/" => {
                let next = match d[90] {
                    b'@' => 1,
                    b'C' => 2,
                    b'E' => 3,
                    _ => 0,
                };
                if next > level {
                    level = next;
                    joliet = Some(d);
                }
            }
            255 => return Ok((primary.ok_or(FsError::BadSuperBlock)?, joliet, block)),
            0 | 2 | 3 => (),
            _ => return Err(FsError::Unsupported),
        }
    }
    Err(FsError::Unsupported)
}

fn descriptor_size(d: &[u8; 2048], dev: &dyn BlockDevice) -> Result<u64, FsError> {
    if d[881] != 1
        || both16(&d[128..132])? != BLOCK as u16
        || both16(&d[120..124])? != 1
        || both16(&d[124..128])? != 1
    {
        return Err(FsError::Unsupported);
    }
    let bytes = both32(&d[80..88])? as u64 * BLOCK;
    let capacity = dev
        .sector_count()
        .checked_mul(512)
        .ok_or(FsError::Corrupt)?;
    if bytes < 18 * BLOCK || (capacity != 0 && bytes > capacity) {
        return Err(FsError::Corrupt);
    }
    Ok(bytes)
}

/// Создаёт неизменяемое VFS-дерево. Скан всего дерева на mount не выполняется.
pub fn mount(dev: Arc<dyn BlockDevice>) -> Result<Arc<dyn VfsNode>, FsError> {
    let (pvd, joliet, terminator) = descriptors(dev.as_ref())?;
    let bytes = descriptor_size(&pvd, dev.as_ref())?;
    if (terminator + 1) * BLOCK > bytes {
        return Err(FsError::Corrupt);
    }
    let data_start = (terminator + 1) * BLOCK;
    let mut volume = Volume {
        dev,
        bytes,
        data_start,
        joliet: false,
        susp_skip: None,
    };
    let root_len = pvd[156] as usize;
    let root = volume.record(
        pvd.get(156..156 + root_len).ok_or(FsError::Corrupt)?,
        156,
        true,
    )?;
    if !root.directory {
        return Err(FsError::Corrupt);
    }
    let mut dot = [0u8; 256];
    let dot_read = core::cmp::min(root.len, dot.len() as u64) as usize;
    volume.read(root.extent as u64 * BLOCK, &mut dot[..dot_read])?;
    let dot_len = dot[0] as usize;
    if dot_len < 34 || dot_len > dot_read || dot[32] != 1 || dot[33] != 0 {
        return Err(FsError::Corrupt);
    }
    let area = &dot[34..dot_len];
    let skip = if area.starts_with(b"SP") {
        if area.len() < 7 || area[..6] != [b'S', b'P', 7, 1, 0xbe, 0xef] {
            return Err(FsError::Corrupt);
        }
        let skip = area[6] as usize;
        if skip != 0 {
            return Err(FsError::Unsupported);
        }
        Some(skip)
    } else {
        None
    };
    let root_node = if let Some(skip) = skip {
        volume.susp_skip = Some(skip);
        // Root PX metadata lives in '.', not in the descriptor's root record.
        let mut root_dot = volume.record(&dot[..dot_len], root.extent as u64 * BLOCK, true)?;
        if root_dot.extent != root.extent || root_dot.len != root.len || !root_dot.directory {
            return Err(FsError::Corrupt);
        }
        root_dot.name = String::from("/");
        root_dot
    } else if let Some(svd) = joliet {
        if descriptor_size(&svd, volume.dev.as_ref())? != bytes {
            return Err(FsError::Corrupt);
        }
        volume.joliet = true;
        let len = svd[156] as usize;
        let root = volume.record(svd.get(156..156 + len).ok_or(FsError::Corrupt)?, 156, true)?;
        if !root.directory {
            return Err(FsError::Corrupt);
        }
        root
    } else {
        root
    };
    Ok(Arc::new(Node {
        volume: Arc::new(volume),
        record: root_node,
    }))
}

struct Node {
    volume: Arc<Volume>,
    record: Record,
}

fn vfs_error(error: FsError) -> VfsError {
    match error {
        FsError::NotFound => VfsError::NotFound,
        FsError::Unsupported => VfsError::NotSupported,
        FsError::IoError | FsError::Corrupt | FsError::BadSuperBlock | FsError::BadJournal => {
            VfsError::IoError
        }
        FsError::NameTooLong | FsError::FileTooBig => VfsError::InvalidArgument,
        FsError::OutOfSpace | FsError::AlreadyExists => VfsError::IoError,
    }
}

impl VfsNode for Node {
    fn name(&self) -> &str {
        &self.record.name
    }
    fn is_directory(&self) -> bool {
        self.record.directory
    }
    fn is_symlink(&self) -> bool {
        self.record.rr.target.is_some()
    }
    fn read_link(&self) -> Option<String> {
        self.record.rr.target.clone()
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn fs_magic(&self) -> Option<i64> {
        Some(0x9660)
    }
    fn fs_ino(&self) -> u64 {
        self.record.ino
    }
    fn size(&self) -> u64 {
        self.record
            .rr
            .target
            .as_ref()
            .map_or(self.record.len, |s| s.len() as u64)
    }
    fn mode(&self) -> u32 {
        self.record.rr.mode.unwrap_or(if self.record.directory {
            0o555
        } else if self.is_symlink() {
            0o777
        } else {
            0o444
        }) & 0o777
    }
    fn owner(&self) -> (u32, u32) {
        self.record.rr.owner.unwrap_or((0, 0))
    }
    fn nlink(&self) -> u64 {
        self.record.rr.links.unwrap_or(1) as u64
    }
    fn fs_stat(&self) -> Option<FsStat> {
        Some(FsStat {
            block_size: BLOCK,
            blocks_total: self.volume.bytes / BLOCK,
            blocks_free: 0,
            inodes_total: 0,
            inodes_free: 0,
        })
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        if self.is_directory() || self.is_symlink() {
            return Err(VfsError::NotSupported);
        }
        let count =
            core::cmp::min(self.record.len.saturating_sub(offset), buf.len() as u64) as usize;
        if count == 0 {
            return Ok(0);
        }
        self.volume
            .read(
                self.record.extent as u64 * BLOCK + offset,
                &mut buf[..count],
            )
            .map_err(vfs_error)?;
        Ok(count)
    }
    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        self.volume.entries(&self.record).map_err(vfs_error)
    }
    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        validate_name(name).map_err(|_| VfsError::InvalidArgument)?;
        self.volume
            .find(&self.record, name)
            .map_err(vfs_error)?
            .ok_or(VfsError::NotFound)
    }
    fn write(&self, _: u64, _: &[u8]) -> VfsResult<usize> {
        Err(VfsError::ReadOnly)
    }
    fn truncate(&self, _: u64) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }
    fn set_mode(&self, _: u32) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }
    fn set_owner(&self, _: u32, _: u32) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }
    fn create_dir(&self, _: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }
    fn create_file(&self, _: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }
    fn create_symlink(&self, _: &str, _: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }
    fn link(&self, _: &str, _: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }
    fn remove(&self, _: &str) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }
}
