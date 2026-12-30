//! Read-only FAT32 filesystem support.
//!
//! The BPB is treated as untrusted input. Geometry is validated once at mount,
//! while every later device read is checked against both the mounted volume and
//! the device's current liveness. Directory walks and file-chain walks have
//! explicit work limits; no on-disk length controls an unbounded allocation.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::drivers::BlockDevice;
use crate::fs::FsError;
use crate::vfs::{FsStat, VfsError, VfsNode, VfsResult};

const BYTES_PER_DEVICE_SECTOR: u64 = 512;
const BOOT_SIGNATURE: u16 = 0xaa55;
const FIRST_DATA_CLUSTER: u32 = 2;
const FAT_MASK: u32 = 0x0fff_ffff;
const FAT_BAD_CLUSTER: u32 = 0x0fff_fff7;
const FAT_RESERVED_MIN: u32 = 0x0fff_fff0;
const FAT_EOC_MIN: u32 = 0x0fff_fff8;
const MAX_CLUSTER_BYTES: u64 = 64 * 1024;
const MAX_DIRECTORY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 4_096;
const MAX_DIRECTORY_NAME_BYTES: usize = 1024 * 1024;
const MAX_FILE_CHAIN_STEPS: u64 = 262_144;
const LFN_ENTRY_ATTR: u8 = 0x0f;
const LFN_MAX_ENTRIES: usize = 20;

type FsResult<T> = Result<T, FsError>;

#[derive(Clone, Copy)]
struct Geometry {
    cluster_size: u64,
    volume_bytes: u64,
    fat_offset_bytes: u64,
    fat_size_bytes: u64,
    data_offset_bytes: u64,
    cluster_count: u32,
    root_cluster: u32,
}

struct Fat32Fs {
    dev: Arc<dyn BlockDevice>,
    geometry: Geometry,
}

#[derive(Clone)]
struct Entry {
    name: String,
    short_name: String,
    cluster: u32,
    size: u64,
    attributes: u8,
    ino: u64,
    directory: bool,
}

struct Node {
    fs: Arc<Fat32Fs>,
    name: String,
    cluster: u32,
    size: u64,
    attributes: u8,
    ino: u64,
    directory: bool,
}

struct FatReader<'a> {
    dev: &'a dyn BlockDevice,
    geometry: Geometry,
    cached_offset: Option<u64>,
    cached_sector: [u8; (BYTES_PER_DEVICE_SECTOR * 2) as usize],
}

#[derive(Default)]
struct LfnState {
    units: Vec<u16>,
    expected_ordinal: u8,
    checksum: u8,
    valid: bool,
}

impl LfnState {
    fn clear(&mut self) {
        self.units.clear();
        self.expected_ordinal = 0;
        self.checksum = 0;
        self.valid = false;
    }

    fn accept(&mut self, record: &[u8]) {
        if record.len() != 32 || record[11] != LFN_ENTRY_ATTR || record[12] != 0 {
            self.clear();
            return;
        }
        let ordinal = record[0];
        let index = ordinal & 0x1f;
        let last = ordinal & 0x40 != 0;
        if ordinal & 0xa0 != 0
            || index == 0
            || index as usize > LFN_MAX_ENTRIES
            || u16_at(record, 26) != Some(0)
        {
            self.clear();
            return;
        }

        if last {
            self.clear();
            let units_len = index as usize * 13;
            if self.units.try_reserve_exact(units_len).is_err() {
                self.clear();
                return;
            }
            self.units.resize(units_len, 0xffff);
            self.expected_ordinal = index;
            self.checksum = record[13];
            self.valid = true;
        } else if !self.valid || self.expected_ordinal != index || record[13] != self.checksum {
            self.clear();
            return;
        }

        if !self.valid || self.expected_ordinal != index {
            self.clear();
            return;
        }
        let start = (index as usize - 1) * 13;
        let positions = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (unit, offset) in self.units[start..start + 13]
            .iter_mut()
            .zip(positions.iter().copied())
        {
            *unit = u16_at(record, offset).unwrap_or(0xffff);
        }
        self.expected_ordinal = index - 1;
    }

    fn finish(&self, short_name: &[u8]) -> Option<String> {
        if !self.valid
            || self.expected_ordinal != 0
            || short_name.len() != 11
            || lfn_checksum(short_name) != self.checksum
        {
            return None;
        }
        decode_lfn(&self.units)
    }
}

/// Монтирует проверенный FAT32-том и возвращает его корневой каталог.
pub fn mount(
    dev: alloc::sync::Arc<dyn crate::drivers::BlockDevice>,
) -> Result<alloc::sync::Arc<dyn crate::vfs::VfsNode>, crate::fs::FsError> {
    if dev.is_dead() {
        return Err(FsError::IoError);
    }
    let geometry = read_geometry(dev.as_ref())?;
    let fs = Arc::new(Fat32Fs { dev, geometry });
    let mut fat = FatReader::new(&fs);
    // Root must be allocated, and its first FAT link must be either a valid
    // data cluster or EOC. This catches malformed volumes before exposing VFS.
    fat.next(geometry.root_cluster)?;
    Ok(Arc::new(Node {
        fs,
        name: String::from("/"),
        cluster: geometry.root_cluster,
        size: 0,
        attributes: 0x10,
        ino: 1,
        directory: true,
    }))
}

/// Распознаёт только структурно согласованный FAT32 BPB. Функция не пишет.
pub fn probe(dev: &dyn crate::drivers::BlockDevice) -> bool {
    if dev.is_dead() {
        return false;
    }
    let Ok(geometry) = read_geometry(dev) else {
        return false;
    };
    let mut fat = FatReader::from_parts(dev, geometry);
    fat.next(geometry.root_cluster).is_ok()
}

impl Fat32Fs {
    fn read(&self, offset: u64, dst: &mut [u8]) -> FsResult<()> {
        if self.dev.is_dead() {
            return Err(FsError::IoError);
        }
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or(FsError::Corrupt)?;
        if end > self.geometry.volume_bytes {
            return Err(FsError::Corrupt);
        }
        crate::fs::device::read_bytes(self.dev.as_ref(), offset, dst)
    }

    fn cluster_offset(&self, cluster: u32) -> FsResult<u64> {
        if cluster < FIRST_DATA_CLUSTER || cluster > self.geometry.cluster_count + 1 {
            return Err(FsError::Corrupt);
        }
        let index = (cluster - FIRST_DATA_CLUSTER) as u64;
        let offset = index
            .checked_mul(self.geometry.cluster_size)
            .and_then(|relative| self.geometry.data_offset_bytes.checked_add(relative))
            .ok_or(FsError::Corrupt)?;
        let end = offset
            .checked_add(self.geometry.cluster_size)
            .ok_or(FsError::Corrupt)?;
        if end > self.geometry.volume_bytes {
            return Err(FsError::Corrupt);
        }
        Ok(offset)
    }

    fn read_directory(&self, first_cluster: u32) -> FsResult<Vec<Entry>> {
        if first_cluster < FIRST_DATA_CLUSTER || first_cluster > self.geometry.cluster_count + 1 {
            return Err(FsError::Corrupt);
        }
        if self.geometry.cluster_size > MAX_DIRECTORY_BYTES {
            return Err(FsError::Unsupported);
        }
        let max_clusters = (MAX_DIRECTORY_BYTES / self.geometry.cluster_size).max(1);

        let mut cluster_buf = allocate_zeroed(self.geometry.cluster_size)?;
        let mut entries = Vec::new();
        let mut lfn = LfnState::default();
        let mut fat = FatReader::new(self);
        let mut current = first_cluster;
        let mut slow = Some(first_cluster);
        let mut fast = Some(first_cluster);
        let mut visited = 0u64;
        let mut name_bytes = 0usize;

        loop {
            visited = visited.checked_add(1).ok_or(FsError::Corrupt)?;
            if visited > max_clusters {
                return Err(FsError::Unsupported);
            }
            let data_offset = self.cluster_offset(current)?;
            self.read(data_offset, &mut cluster_buf)?;
            for (slot_index, record) in cluster_buf.chunks_exact(32).enumerate() {
                match record[0] {
                    0x00 => return Ok(entries),
                    0xe5 => {
                        lfn.clear();
                        continue;
                    }
                    _ => (),
                }
                if record[11] == LFN_ENTRY_ATTR {
                    lfn.accept(record);
                    continue;
                }

                let name_raw = record.get(..11).ok_or(FsError::Corrupt)?;
                let short_name = decode_short_name(record).ok_or(FsError::Corrupt)?;
                let name = lfn.finish(name_raw).unwrap_or_else(|| short_name.clone());
                lfn.clear();

                let attributes = record[11];
                if attributes & !0x3f != 0 {
                    return Err(FsError::Corrupt);
                }
                if attributes & 0x08 != 0 {
                    continue;
                }
                if name == "." || name == ".." {
                    continue;
                }
                if entries.len() >= MAX_DIRECTORY_ENTRIES {
                    return Err(FsError::Unsupported);
                }
                name_bytes = name_bytes
                    .checked_add(name.len())
                    .filter(|total| *total <= MAX_DIRECTORY_NAME_BYTES)
                    .ok_or(FsError::Unsupported)?;

                let directory = attributes & 0x10 != 0;
                let cluster_high = u16_at(record, 20).ok_or(FsError::Corrupt)? as u32;
                let cluster_low = u16_at(record, 26).ok_or(FsError::Corrupt)? as u32;
                let cluster = (cluster_high << 16) | cluster_low;
                let size = u32_at(record, 28).ok_or(FsError::Corrupt)? as u64;
                let max_file_size = (self.geometry.cluster_count as u64)
                    .checked_mul(self.geometry.cluster_size)
                    .ok_or(FsError::Corrupt)?;
                if size > max_file_size {
                    return Err(FsError::Corrupt);
                }
                if directory {
                    if cluster < FIRST_DATA_CLUSTER
                        || cluster > self.geometry.cluster_count + 1
                        || size != 0
                    {
                        return Err(FsError::Corrupt);
                    }
                } else if size != 0
                    && (cluster < FIRST_DATA_CLUSTER || cluster > self.geometry.cluster_count + 1)
                {
                    return Err(FsError::Corrupt);
                }
                let slot_offset = (slot_index as u64)
                    .checked_mul(32)
                    .and_then(|within| data_offset.checked_add(within))
                    .ok_or(FsError::Corrupt)?;
                let ino = slot_offset.checked_add(2).ok_or(FsError::Corrupt)?;
                entries.try_reserve(1).map_err(|_| FsError::OutOfSpace)?;
                entries.push(Entry {
                    name,
                    short_name,
                    cluster,
                    size,
                    attributes,
                    ino,
                    directory,
                });
            }

            match fat.next(current)? {
                Some(next) => current = next,
                None => return Ok(entries),
            }
            slow = advance_chain(&mut fat, slow)?;
            let fast_once = advance_chain(&mut fat, fast)?;
            fast = advance_chain(&mut fat, fast_once)?;
            if slow.is_some() && slow == fast {
                return Err(FsError::Corrupt);
            }
        }
    }

    fn read_file(
        &self,
        first_cluster: u32,
        size: u64,
        offset: u64,
        dst: &mut [u8],
    ) -> FsResult<usize> {
        if dst.is_empty() || offset >= size {
            return Ok(0);
        }
        if self.dev.is_dead() {
            return Err(FsError::IoError);
        }
        let count = core::cmp::min(size - offset, dst.len() as u64) as usize;
        let cluster_size = self.geometry.cluster_size;
        let last_cluster = (offset + count as u64 - 1) / cluster_size;
        if last_cluster >= MAX_FILE_CHAIN_STEPS {
            return Err(FsError::Unsupported);
        }
        if first_cluster < FIRST_DATA_CLUSTER || first_cluster > self.geometry.cluster_count + 1 {
            return Err(FsError::Corrupt);
        }

        let mut fat = FatReader::new(self);
        let mut current = first_cluster;
        let mut slow = Some(first_cluster);
        let mut fast = Some(first_cluster);
        let mut chain_index = 0u64;
        let mut copied = 0usize;
        while chain_index <= last_cluster {
            let cluster_start = chain_index
                .checked_mul(cluster_size)
                .ok_or(FsError::Corrupt)?;
            let requested_start = offset.max(cluster_start);
            let read_end = offset.checked_add(count as u64).ok_or(FsError::Corrupt)?;
            let cluster_end = cluster_start
                .checked_add(cluster_size)
                .ok_or(FsError::Corrupt)?;
            let requested_end = read_end.min(cluster_end);
            if requested_end > requested_start {
                let within = requested_start - cluster_start;
                let len = (requested_end - requested_start) as usize;
                let data_offset = self
                    .cluster_offset(current)?
                    .checked_add(within)
                    .ok_or(FsError::Corrupt)?;
                let end = copied.checked_add(len).ok_or(FsError::Corrupt)?;
                self.read(data_offset, &mut dst[copied..end])?;
                copied = end;
            }
            if chain_index == last_cluster {
                break;
            }

            current = fat.next(current)?.ok_or(FsError::Corrupt)?;
            chain_index += 1;
            slow = advance_chain(&mut fat, slow)?;
            let fast_once = advance_chain(&mut fat, fast)?;
            fast = advance_chain(&mut fat, fast_once)?;
            if slow.is_some() && slow == fast {
                return Err(FsError::Corrupt);
            }
        }
        if copied != count {
            return Err(FsError::Corrupt);
        }
        Ok(count)
    }
}

impl<'a> FatReader<'a> {
    fn new(fs: &'a Fat32Fs) -> Self {
        Self::from_parts(fs.dev.as_ref(), fs.geometry)
    }

    fn from_parts(dev: &'a dyn BlockDevice, geometry: Geometry) -> Self {
        Self {
            dev,
            geometry,
            cached_offset: None,
            cached_sector: [0; (BYTES_PER_DEVICE_SECTOR * 2) as usize],
        }
    }

    fn next(&mut self, cluster: u32) -> FsResult<Option<u32>> {
        if cluster < FIRST_DATA_CLUSTER || cluster > self.geometry.cluster_count + 1 {
            return Err(FsError::Corrupt);
        }
        let entry_offset = (cluster as u64).checked_mul(4).ok_or(FsError::Corrupt)?;
        if entry_offset
            .checked_add(4)
            .filter(|end| *end <= self.geometry.fat_size_bytes)
            .is_none()
        {
            return Err(FsError::Corrupt);
        }
        let fat_byte_offset = self
            .geometry
            .fat_offset_bytes
            .checked_add(entry_offset)
            .ok_or(FsError::Corrupt)?;
        let sector_offset = fat_byte_offset / BYTES_PER_DEVICE_SECTOR * BYTES_PER_DEVICE_SECTOR;
        if self.cached_offset != Some(sector_offset) {
            if self.dev.is_dead() {
                return Err(FsError::IoError);
            }
            let end = sector_offset
                .checked_add(self.cached_sector.len() as u64)
                .ok_or(FsError::Corrupt)?;
            if end > self.geometry.volume_bytes {
                return Err(FsError::Corrupt);
            }
            crate::fs::device::read_bytes(self.dev, sector_offset, &mut self.cached_sector)?;
            self.cached_offset = Some(sector_offset);
        }
        let in_sector = (fat_byte_offset - sector_offset) as usize;
        let value = u32::from_le_bytes([
            self.cached_sector[in_sector],
            self.cached_sector[in_sector + 1],
            self.cached_sector[in_sector + 2],
            self.cached_sector[in_sector + 3],
        ]) & FAT_MASK;
        validate_fat_link(value, self.geometry.cluster_count)
    }
}

// FAT-reader construction is centralized in `Fat32Fs` so the reader never
// fabricates references. The probe variant uses a stack-local `Fat32Fs` too.
fn advance_chain(fat: &mut FatReader<'_>, current: Option<u32>) -> FsResult<Option<u32>> {
    match current {
        Some(cluster) => fat.next(cluster),
        None => Ok(None),
    }
}

fn validate_fat_link(value: u32, cluster_count: u32) -> FsResult<Option<u32>> {
    match value {
        0 | 1 | FAT_BAD_CLUSTER => Err(FsError::Corrupt),
        FAT_RESERVED_MIN..FAT_EOC_MIN => Err(FsError::Corrupt),
        FAT_EOC_MIN..=FAT_MASK => Ok(None),
        next if next >= FIRST_DATA_CLUSTER && next <= cluster_count + 1 => Ok(Some(next)),
        _ => Err(FsError::Corrupt),
    }
}

fn read_geometry(dev: &dyn BlockDevice) -> FsResult<Geometry> {
    let mut first_sector = [0u8; 512];
    crate::fs::device::read_bytes(dev, 0, &mut first_sector)?;
    let bytes_per_sector = u16_at(&first_sector, 11).ok_or(FsError::BadSuperBlock)? as u64;
    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
        return Err(FsError::BadSuperBlock);
    }
    let mut boot_storage = [0u8; 4096];
    let boot_len = bytes_per_sector as usize;
    crate::fs::device::read_bytes(dev, 0, &mut boot_storage[..boot_len])?;
    let boot = &boot_storage[..boot_len];
    let jump_ok = (boot[0] == 0xeb && boot[2] == 0x90) || boot[0] == 0xe9;
    let sectors_per_cluster = boot[13] as u64;
    let reserved_sectors = u16_at(&boot, 14).ok_or(FsError::BadSuperBlock)? as u64;
    let fat_count = boot[16];
    let root_entries = u16_at(&boot, 17).ok_or(FsError::BadSuperBlock)?;
    let total_sectors_16 = u16_at(&boot, 19).ok_or(FsError::BadSuperBlock)? as u64;
    let media = boot[21];
    let fat_size_16 = u16_at(&boot, 22).ok_or(FsError::BadSuperBlock)?;
    let total_sectors_32 = u32_at(&boot, 32).ok_or(FsError::BadSuperBlock)? as u64;
    let fat_size_32 = u32_at(&boot, 36).ok_or(FsError::BadSuperBlock)? as u64;
    let flags = u16_at(&boot, 40).ok_or(FsError::BadSuperBlock)?;
    let version = u16_at(&boot, 42).ok_or(FsError::BadSuperBlock)?;
    let root_cluster_raw = u32_at(&boot, 44).ok_or(FsError::BadSuperBlock)?;
    if root_cluster_raw & 0xf000_0000 != 0 {
        return Err(FsError::BadSuperBlock);
    }
    let root_cluster = root_cluster_raw;
    let fsinfo_sector = u16_at(&boot, 48).ok_or(FsError::BadSuperBlock)? as u64;
    let backup_sector = u16_at(&boot, 50).ok_or(FsError::BadSuperBlock)? as u64;
    let extended_signature = boot[66];

    if !jump_ok
        || sectors_per_cluster == 0
        || !sectors_per_cluster.is_power_of_two()
        || reserved_sectors == 0
        || !matches!(fat_count, 1 | 2)
        || root_entries != 0
        || total_sectors_16 != 0
        || !(media == 0xf0 || (0xf8..=0xff).contains(&media))
        || fat_size_16 != 0
        || fat_size_32 == 0
        || flags & !0x008f != 0
        || version != 0
        || !matches!(extended_signature, 0x28 | 0x29)
        || boot[65] != 0
        || u16_at(boot, 510) != Some(BOOT_SIGNATURE)
        || boot.get(82..90) != Some(b"FAT32   ")
        || total_sectors_32 == 0
    {
        return Err(FsError::BadSuperBlock);
    }
    let total_sectors = total_sectors_32;
    if sectors_per_cluster
        .checked_mul(bytes_per_sector)
        .filter(|size| *size <= MAX_CLUSTER_BYTES)
        .is_none()
    {
        return Err(FsError::BadSuperBlock);
    }
    if (flags & 0x0080 == 0 && flags & 0x000f != 0)
        || (flags & 0x0080 != 0 && flags as u8 & 0x0f >= fat_count)
    {
        return Err(FsError::BadSuperBlock);
    }
    if (fsinfo_sector != 0xffff && fsinfo_sector >= reserved_sectors)
        || (backup_sector != 0 && backup_sector != 0xffff && backup_sector >= reserved_sectors)
        || (fsinfo_sector != 0xffff && backup_sector != 0 && fsinfo_sector == backup_sector)
    {
        return Err(FsError::BadSuperBlock);
    }

    let fat_span = fat_size_32
        .checked_mul(fat_count as u64)
        .ok_or(FsError::BadSuperBlock)?;
    let first_data_sector = reserved_sectors
        .checked_add(fat_span)
        .ok_or(FsError::BadSuperBlock)?;
    let data_sectors = total_sectors
        .checked_sub(first_data_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let cluster_count_u64 = data_sectors / sectors_per_cluster;
    if !(65_525..=0x0fff_fff5).contains(&cluster_count_u64) {
        return Err(FsError::BadSuperBlock);
    }
    let cluster_count = cluster_count_u64 as u32;
    if root_cluster < FIRST_DATA_CLUSTER || root_cluster > cluster_count + 1 {
        return Err(FsError::BadSuperBlock);
    }
    let fat_size_bytes = fat_size_32
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let entries_bytes = (cluster_count_u64 + FIRST_DATA_CLUSTER as u64)
        .checked_mul(4)
        .ok_or(FsError::BadSuperBlock)?;
    if fat_size_bytes < entries_bytes {
        return Err(FsError::BadSuperBlock);
    }
    let volume_bytes = total_sectors
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let device_bytes = dev
        .sector_count()
        .checked_mul(BYTES_PER_DEVICE_SECTOR)
        .ok_or(FsError::BadSuperBlock)?;
    if device_bytes == 0 || volume_bytes > device_bytes {
        return Err(FsError::BadSuperBlock);
    }
    let fat_offset_bytes = reserved_sectors
        .checked_mul(bytes_per_sector)
        .and_then(|offset| {
            let fat_index = if flags & 0x0080 != 0 {
                flags & 0x000f
            } else {
                0
            };
            (fat_index as u64)
                .checked_mul(fat_size_bytes)
                .and_then(|fat_offset| offset.checked_add(fat_offset))
        })
        .ok_or(FsError::BadSuperBlock)?;
    let data_offset_bytes = first_data_sector
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let cluster_size = sectors_per_cluster
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let geometry = Geometry {
        cluster_size,
        volume_bytes,
        fat_offset_bytes,
        fat_size_bytes,
        data_offset_bytes,
        cluster_count,
        root_cluster,
    };

    // Verify FAT[0]/FAT[1] reserved entries using a bounded stack read. This
    // also rejects a boot-sector lookalike with a FAT32 type string.
    let mut fat_head = [0u8; 8];
    crate::fs::device::read_bytes(dev, fat_offset_bytes, &mut fat_head)?;
    let fat0 = u32::from_le_bytes([fat_head[0], fat_head[1], fat_head[2], fat_head[3]]) & FAT_MASK;
    let fat1 = u32::from_le_bytes([fat_head[4], fat_head[5], fat_head[6], fat_head[7]]) & FAT_MASK;
    if fat0 & 0xff != media as u32 || fat0 & 0x0fff_ff00 != 0x0fff_ff00 || fat1 < FAT_EOC_MIN {
        return Err(FsError::BadSuperBlock);
    }
    let mut root_link = [0u8; 4];
    let root_entry_offset = fat_offset_bytes
        .checked_add(root_cluster as u64 * 4)
        .ok_or(FsError::BadSuperBlock)?;
    crate::fs::device::read_bytes(dev, root_entry_offset, &mut root_link)?;
    let root_link = u32::from_le_bytes(root_link) & FAT_MASK;
    validate_fat_link(root_link, cluster_count).map_err(|_| FsError::BadSuperBlock)?;

    Ok(geometry)
}

impl VfsNode for Node {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_directory(&self) -> bool {
        self.directory
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn fs_magic(&self) -> Option<i64> {
        Some(0x4d44)
    }

    fn fs_ino(&self) -> u64 {
        self.ino
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn mode(&self) -> u32 {
        if self.directory {
            0o555
        } else if self.attributes & 0x01 != 0 {
            0o444
        } else {
            0o644
        }
    }

    fn fs_stat(&self) -> Option<FsStat> {
        Some(FsStat {
            block_size: self.fs.geometry.cluster_size,
            blocks_total: self.fs.geometry.cluster_count as u64,
            blocks_free: 0,
            inodes_total: 0,
            inodes_free: 0,
        })
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        if self.directory {
            return Err(VfsError::NotSupported);
        }
        self.fs
            .read_file(self.cluster, self.size, offset, buf)
            .map_err(fs_to_vfs)
    }

    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        if !self.directory {
            return Err(VfsError::NotSupported);
        }
        let entries = self.fs.read_directory(self.cluster).map_err(fs_to_vfs)?;
        let mut out: Vec<Arc<dyn VfsNode>> = Vec::new();
        out.try_reserve(entries.len())
            .map_err(|_| VfsError::IoError)?;
        for entry in entries {
            out.push(Arc::new(Node {
                fs: Arc::clone(&self.fs),
                name: entry.name,
                cluster: entry.cluster,
                size: entry.size,
                attributes: entry.attributes,
                ino: entry.ino,
                directory: entry.directory,
            }));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        if !self.directory {
            return Err(VfsError::NotFound);
        }
        let entries = self.fs.read_directory(self.cluster).map_err(fs_to_vfs)?;
        let entry = entries
            .into_iter()
            .find(|entry| {
                entry.name.eq_ignore_ascii_case(name) || entry.short_name.eq_ignore_ascii_case(name)
            })
            .ok_or(VfsError::NotFound)?;
        Ok(Arc::new(Node {
            fs: Arc::clone(&self.fs),
            name: entry.name,
            cluster: entry.cluster,
            size: entry.size,
            attributes: entry.attributes,
            ino: entry.ino,
            directory: entry.directory,
        }))
    }

    fn write(&self, _offset: u64, _buf: &[u8]) -> VfsResult<usize> {
        Err(VfsError::ReadOnly)
    }

    fn truncate(&self, _size: u64) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn set_mode(&self, _mode: u32) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn set_owner(&self, _uid: u32, _gid: u32) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn create_dir(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }

    fn create_file(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }

    fn create_symlink(&self, _name: &str, _target: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }

    fn link(&self, _name: &str, _target: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }

    fn remove(&self, _name: &str) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }
}

fn fs_to_vfs(error: FsError) -> VfsError {
    match error {
        FsError::NotFound => VfsError::NotFound,
        FsError::Unsupported => VfsError::NotSupported,
        FsError::AlreadyExists => VfsError::AlreadyExists,
        FsError::NameTooLong | FsError::BadSuperBlock => VfsError::InvalidArgument,
        _ => VfsError::IoError,
    }
}

fn allocate_zeroed(size: u64) -> FsResult<Vec<u8>> {
    let size = usize::try_from(size).map_err(|_| FsError::Unsupported)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| FsError::OutOfSpace)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let bytes = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let bytes = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn lfn_checksum(short_name: &[u8]) -> u8 {
    short_name
        .iter()
        .fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte))
}

fn decode_lfn(units: &[u16]) -> Option<String> {
    let mut length = units.len();
    if let Some(terminator) = units.iter().position(|unit| *unit == 0) {
        if units[terminator + 1..].iter().any(|unit| *unit != 0xffff) {
            return None;
        }
        length = terminator;
    } else if let Some(padding) = units.iter().position(|unit| *unit == 0xffff) {
        if units[padding..].iter().any(|unit| *unit != 0xffff) {
            return None;
        }
        length = padding;
    }
    if length == 0 || length > 255 || units[..length].contains(&0xffff) {
        return None;
    }

    let mut name = String::new();
    name.try_reserve(length.checked_mul(4)?).ok()?;
    for decoded in core::char::decode_utf16(units[..length].iter().copied()) {
        let character = decoded.ok()?;
        if character == '\0'
            || character == '/'
            || character == '\\'
            || character.is_control()
            || matches!(character, ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            return None;
        }
        name.push(character);
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return None;
    }
    Some(name)
}

fn decode_short_name(record: &[u8]) -> Option<String> {
    if record.len() != 32 {
        return None;
    }
    let raw = record.get(..11)?;
    if record[12] & !0x18 != 0
        || raw.iter().copied().enumerate().any(|(index, byte)| {
            (byte < 0x20 && !(index == 0 && byte == 0x05))
                || byte == 0x7f
                || is_short_name_forbidden(byte)
        })
    {
        return None;
    }
    let mut name = String::new();
    let base_len = raw[..8]
        .iter()
        .rposition(|byte| *byte != b' ')
        .map_or(0, |i| i + 1);
    let ext_len = raw[8..11]
        .iter()
        .rposition(|byte| *byte != b' ')
        .map_or(0, |i| i + 1);
    if base_len == 0 {
        return None;
    }
    name.try_reserve(36).ok()?;
    for (index, byte) in raw[..base_len].iter().copied().enumerate() {
        let byte = if index == 0 && byte == 0x05 {
            0xe5
        } else {
            byte
        };
        let mut character = cp437(byte);
        if record[12] & 0x08 != 0 {
            character = character.to_ascii_lowercase();
        }
        name.push(character);
    }
    if ext_len != 0 {
        name.push('.');
        for byte in raw[8..8 + ext_len].iter().copied() {
            let mut character = cp437(byte);
            if record[12] & 0x10 != 0 {
                character = character.to_ascii_lowercase();
            }
            name.push(character);
        }
    }
    if name.chars().any(|character| {
        character.is_control()
            || matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
    }) {
        return None;
    }
    Some(name)
}

fn is_short_name_forbidden(byte: u8) -> bool {
    matches!(
        byte,
        b'"' | b'*'
            | b'+'
            | b','
            | b'/'
            | b':'
            | b';'
            | b'<'
            | b'='
            | b'>'
            | b'?'
            | b'['
            | b'\\'
            | b']'
            | b'|'
    )
}

fn cp437(byte: u8) -> char {
    const HIGH: [char; 128] = [
        'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ',
        'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú',
        'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡',
        '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟',
        '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘',
        '┌', '█', '▄', '▌', '▐', '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ',
        '∞', 'φ', 'ε', '∩', '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²',
        '■', '\u{00a0}',
    ];
    if byte < 0x80 {
        byte as char
    } else {
        HIGH[(byte - 0x80) as usize]
    }
}
