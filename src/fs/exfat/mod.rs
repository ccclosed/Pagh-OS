//! Read-only exFAT implementation for block devices.
//!
//! The module intentionally exposes only `mount` and `probe`. All on-disk
//! arithmetic is checked before it is used for I/O, and data clusters are
//! checked against the active allocation bitmap before they are returned.

#![allow(dead_code)]

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::drivers::BlockDevice;
use crate::fs::FsError;
use crate::vfs::{FsStat, VfsError, VfsNode, VfsResult};

const EXFAT_MAGIC: i64 = 0x2011_bab0;
const MAIN_BOOT_SECTORS: u64 = 12;
const FIRST_CLUSTER: u32 = 2;
const FAT_EOC_MIN: u32 = 0xffff_fff8;
const FAT_RESERVED_MIN: u32 = 0xffff_fff0;
const BITMAP_CACHE_BYTES: usize = 512;
const UPCASE_ENTRIES: usize = 1 << 16;
const MAX_UPCASE_BYTES: u64 = (UPCASE_ENTRIES * 2) as u64;
const MAX_CHAIN_CLUSTERS: u64 = 262_144;
const MAX_DIRECTORY_ENTRIES: u64 = 65_536;

type FsResult<T> = Result<T, FsError>;

#[derive(Clone, Copy)]
struct Geometry {
    bytes_per_sector: u64,
    cluster_size: u64,
    volume_bytes: u64,
    fat_offset_bytes: u64,
    fat_length_bytes: u64,
    heap_offset_bytes: u64,
    cluster_count: u32,
    root_cluster: u32,
    active_fat: u8,
    number_of_fats: u8,
}

#[derive(Clone, Copy)]
struct Stream {
    first_cluster: u32,
    data_length: u64,
    valid_data_length: u64,
    no_fat_chain: bool,
}

#[derive(Clone, Copy)]
struct SystemStream {
    first_cluster: u32,
    data_length: u64,
}

#[derive(Clone, Copy)]
struct BitmapEntry {
    id: u8,
    stream: SystemStream,
}

struct RootMetadata {
    bitmaps: [Option<SystemStream>; 2],
    upcase: Option<(SystemStream, u32)>,
    root_clusters: u64,
}

struct ExfatFs {
    dev: Arc<dyn BlockDevice>,
    geometry: Geometry,
    bitmap: SystemStream,
    upcase: Vec<u16>,
    root: Stream,
    free_clusters: u64,
}

#[derive(Clone)]
struct FileEntry {
    name: String,
    stream: Stream,
    attributes: u16,
    ino: u64,
}

/// Монтирует проверенный том exFAT и возвращает его корневой каталог.
pub fn mount(
    dev: alloc::sync::Arc<dyn crate::drivers::BlockDevice>,
) -> Result<alloc::sync::Arc<dyn crate::vfs::VfsNode>, crate::fs::FsError> {
    let geometry = read_geometry(&*dev)?;
    let metadata = scan_root_metadata(&*dev, &geometry)?;

    let active_bitmap = if geometry.active_fat == 0 {
        metadata.bitmaps[0]
    } else {
        metadata.bitmaps[1]
    }
    .ok_or(FsError::Corrupt)?;

    let bitmap_bytes = (geometry.cluster_count as u64 + 7) / 8;
    if active_bitmap.data_length != bitmap_bytes {
        return Err(FsError::Corrupt);
    }
    let bitmap_stream = SystemStream {
        first_cluster: active_bitmap.first_cluster,
        data_length: active_bitmap.data_length,
    };
    validate_system_stream(&*dev, &geometry, bitmap_stream)?;

    for entry in metadata.bitmaps.iter().flatten() {
        validate_system_stream(&*dev, &geometry, *entry)?;
    }

    let (upcase_stream, upcase_checksum) = metadata.upcase.ok_or(FsError::Corrupt)?;
    if upcase_stream.data_length == 0 || upcase_stream.data_length > MAX_UPCASE_BYTES {
        return Err(FsError::Corrupt);
    }
    validate_system_stream(&*dev, &geometry, upcase_stream)?;

    let mut fs = ExfatFs {
        dev,
        geometry,
        bitmap: bitmap_stream,
        upcase: Vec::new(),
        root: Stream {
            first_cluster: geometry.root_cluster,
            data_length: metadata
                .root_clusters
                .checked_mul(geometry.cluster_size)
                .ok_or(FsError::Corrupt)?,
            valid_data_length: metadata
                .root_clusters
                .checked_mul(geometry.cluster_size)
                .ok_or(FsError::Corrupt)?,
            no_fat_chain: false,
        },
        free_clusters: 0,
    };

    validate_stream_fields(&fs.geometry, fs.root)?;
    validate_allocated_stream(&fs, fs.root)?;
    for entry in metadata.bitmaps.iter().flatten() {
        validate_allocated_system_stream(&fs, *entry)?;
    }
    validate_allocated_system_stream(&fs, bitmap_stream)?;
    validate_allocated_system_stream(&fs, upcase_stream)?;
    fs.free_clusters = count_free_clusters(&fs)?;
    fs.upcase = load_upcase_table(&fs, upcase_stream, upcase_checksum)?;

    let root = Arc::new(ExfatNode::root(Arc::new(fs))) as Arc<dyn VfsNode>;
    Ok(root)
}

/// Быстро проверяет VBR, геометрию и checksum основной boot region.
pub fn probe(dev: &dyn crate::drivers::BlockDevice) -> bool {
    read_geometry(dev).is_ok()
}

fn read_geometry(dev: &dyn BlockDevice) -> FsResult<Geometry> {
    let mut first_sector = [0u8; 512];
    crate::fs::device::read_bytes(dev, 0, &mut first_sector).map_err(|_| FsError::IoError)?;

    if first_sector.get(3..11) != Some(b"EXFAT   ")
        || !matches!(first_sector.first(), Some(0xeb | 0xe9))
        || first_sector
            .get(11..64)
            .map_or(true, |reserved| reserved.iter().any(|b| *b != 0))
        || first_sector
            .get(114..120)
            .map_or(true, |reserved| reserved.iter().any(|b| *b != 0))
    {
        return Err(FsError::BadSuperBlock);
    }

    let sector_shift = *first_sector.get(108).ok_or(FsError::BadSuperBlock)?;
    if !(9..=12).contains(&sector_shift) {
        return Err(FsError::Unsupported);
    }
    let bytes_per_sector = 1u64 << sector_shift;
    let region_bytes = MAIN_BOOT_SECTORS
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let mut region = allocate_zeroed(region_bytes as usize)?;
    crate::fs::device::read_bytes(dev, 0, &mut region).map_err(|_| FsError::IoError)?;
    validate_boot_region(&region, bytes_per_sector)?;

    let revision = read_u16(&region, 104).ok_or(FsError::BadSuperBlock)?;
    if revision != 0x0100 {
        return Err(FsError::Unsupported);
    }

    let volume_length = read_u64(&region, 72).ok_or(FsError::BadSuperBlock)?;
    let fat_offset = read_u32(&region, 80).ok_or(FsError::BadSuperBlock)? as u64;
    let fat_length = read_u32(&region, 84).ok_or(FsError::BadSuperBlock)? as u64;
    let heap_offset = read_u32(&region, 88).ok_or(FsError::BadSuperBlock)? as u64;
    let cluster_count = read_u32(&region, 92).ok_or(FsError::BadSuperBlock)?;
    let root_cluster = read_u32(&region, 96).ok_or(FsError::BadSuperBlock)?;
    let volume_flags = read_u16(&region, 106).ok_or(FsError::BadSuperBlock)?;
    let sectors_per_cluster_shift = *region.get(109).ok_or(FsError::BadSuperBlock)?;
    let number_of_fats = *region.get(110).ok_or(FsError::BadSuperBlock)?;
    let percent_in_use = *region.get(112).ok_or(FsError::BadSuperBlock)?;

    if volume_flags & !0x000f != 0
        || volume_flags & !0x0007 != 0
        || !matches!(number_of_fats, 1 | 2)
        || (number_of_fats == 1 && volume_flags & 0x0001 != 0)
        || (percent_in_use > 100 && percent_in_use != 0xff)
    {
        return Err(FsError::BadSuperBlock);
    }
    let active_fat = if number_of_fats == 2 {
        (volume_flags & 1) as u8
    } else {
        0
    };
    if cluster_count == 0
        || cluster_count > 0xffff_fff5
        || root_cluster < FIRST_CLUSTER
        || root_cluster > cluster_count.saturating_add(1)
        || sector_shift as u16 + sectors_per_cluster_shift as u16 > 25
        || volume_length < MAIN_BOOT_SECTORS * 2
        || fat_length == 0
        || fat_offset < MAIN_BOOT_SECTORS * 2
    {
        return Err(FsError::BadSuperBlock);
    }

    let sectors_per_cluster = 1u64
        .checked_shl(sectors_per_cluster_shift as u32)
        .ok_or(FsError::BadSuperBlock)?;
    let cluster_size = bytes_per_sector
        .checked_mul(sectors_per_cluster)
        .ok_or(FsError::BadSuperBlock)?;
    let volume_bytes = volume_length
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let device_bytes = dev
        .sector_count()
        .checked_mul(512)
        .ok_or(FsError::BadSuperBlock)?;
    let all_fats_sectors = fat_length
        .checked_mul(number_of_fats as u64)
        .ok_or(FsError::BadSuperBlock)?;
    let fat_end = fat_offset
        .checked_add(all_fats_sectors)
        .ok_or(FsError::BadSuperBlock)?;
    let heap_end = heap_offset
        .checked_add(
            (cluster_count as u64)
                .checked_mul(sectors_per_cluster)
                .ok_or(FsError::BadSuperBlock)?,
        )
        .ok_or(FsError::BadSuperBlock)?;
    let fat_bytes = fat_length
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let required_fat_bytes = (cluster_count as u64 + 2)
        .checked_mul(4)
        .ok_or(FsError::BadSuperBlock)?;
    if volume_bytes > device_bytes
        || volume_length > device_bytes / bytes_per_sector
        || fat_end > volume_length
        || heap_offset < fat_end
        || heap_end > volume_length
        || fat_bytes < required_fat_bytes
    {
        return Err(FsError::BadSuperBlock);
    }

    let backup_offset = MAIN_BOOT_SECTORS
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)?;
    let mut backup = allocate_zeroed(region_bytes as usize)?;
    crate::fs::device::read_bytes(dev, backup_offset, &mut backup).map_err(|_| FsError::IoError)?;
    validate_boot_region(&backup, bytes_per_sector)?;
    for (offset, length) in [(3usize, 8usize), (64, 40), (104, 2), (108, 4)] {
        if region[offset..offset + length] != backup[offset..offset + length] {
            return Err(FsError::BadSuperBlock);
        }
    }

    Ok(Geometry {
        bytes_per_sector,
        cluster_size,
        volume_bytes,
        fat_offset_bytes: fat_offset
            .checked_mul(bytes_per_sector)
            .ok_or(FsError::BadSuperBlock)?,
        fat_length_bytes: fat_bytes,
        heap_offset_bytes: heap_offset
            .checked_mul(bytes_per_sector)
            .ok_or(FsError::BadSuperBlock)?,
        cluster_count,
        root_cluster,
        active_fat,
        number_of_fats,
    })
}

fn validate_boot_region(region: &[u8], bytes_per_sector: u64) -> FsResult<()> {
    let boot_sectors_bytes = (MAIN_BOOT_SECTORS - 1)
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)? as usize;
    let expected_region_bytes = MAIN_BOOT_SECTORS
        .checked_mul(bytes_per_sector)
        .ok_or(FsError::BadSuperBlock)? as usize;
    if region.len() != expected_region_bytes {
        return Err(FsError::BadSuperBlock);
    }
    if read_u16(region, bytes_per_sector as usize - 2) != Some(0xaa55) {
        return Err(FsError::BadSuperBlock);
    }
    for sector in 1..=8usize {
        let offset = sector * bytes_per_sector as usize;
        if read_u16(region, offset + bytes_per_sector as usize - 2) != Some(0xaa55) {
            return Err(FsError::BadSuperBlock);
        }
    }

    let mut checksum = 0u32;
    for (index, byte) in region[..boot_sectors_bytes].iter().copied().enumerate() {
        if matches!(index, 106 | 107 | 112) {
            continue;
        }
        checksum = checksum.rotate_right(1).wrapping_add(byte as u32);
    }
    let checksum_offset = boot_sectors_bytes;
    for word in 0..(bytes_per_sector as usize / 4) {
        if read_u32(region, checksum_offset + word * 4) != Some(checksum) {
            return Err(FsError::BadSuperBlock);
        }
    }
    Ok(())
}

fn scan_root_metadata(dev: &dyn BlockDevice, geometry: &Geometry) -> FsResult<RootMetadata> {
    let mut cursor = RawRootCursor::new(dev, geometry)?;
    let mut bitmaps: [Option<SystemStream>; 2] = [None, None];
    let mut upcase = None;
    let mut end_marker = false;

    while let Some((entry, _)) = cursor.next_entry()? {
        let entry_type = entry[0];
        if entry_type == 0 {
            end_marker = true;
            break;
        }
        if entry_type & 0x80 == 0 {
            continue;
        }
        match entry_type {
            0x81 => {
                let bitmap = parse_bitmap_entry(&entry)?;
                if bitmap.id > 1 || bitmaps[bitmap.id as usize].replace(bitmap.stream).is_some() {
                    return Err(FsError::Corrupt);
                }
            }
            0x82 => {
                if upcase.is_some() {
                    return Err(FsError::Corrupt);
                }
                let checksum = read_u32(&entry, 4).ok_or(FsError::Corrupt)?;
                if entry[1..4].iter().any(|byte| *byte != 0)
                    || entry[8..20].iter().any(|byte| *byte != 0)
                {
                    return Err(FsError::Corrupt);
                }
                upcase = Some((parse_system_stream(&entry)?, checksum));
            }
            0x83 => {}
            0x85 => {
                let secondary_count = entry[1] as usize;
                if !(2..=18).contains(&secondary_count) {
                    return Err(FsError::Corrupt);
                }
                for _ in 0..secondary_count {
                    if cursor.next_entry()?.is_none() {
                        return Err(FsError::Corrupt);
                    }
                }
            }
            _ if entry_type & 0x20 != 0 => return Err(FsError::Unsupported),
            _ => {}
        }
    }
    if !end_marker {
        return Err(FsError::Corrupt);
    }
    let root_clusters = cursor.clusters_seen;
    if root_clusters == 0 {
        return Err(FsError::Corrupt);
    }

    if bitmaps[0].is_none() || (geometry.number_of_fats == 2 && bitmaps[1].is_none()) {
        return Err(FsError::Corrupt);
    }
    if geometry.number_of_fats == 1 && bitmaps[1].is_some() {
        return Err(FsError::Corrupt);
    }

    Ok(RootMetadata {
        bitmaps,
        upcase,
        root_clusters,
    })
}

fn parse_bitmap_entry(entry: &[u8; 32]) -> FsResult<BitmapEntry> {
    if entry[1] & !1 != 0 || entry[2..20].iter().any(|byte| *byte != 0) {
        return Err(FsError::Corrupt);
    }
    Ok(BitmapEntry {
        id: entry[1] & 1,
        stream: parse_system_stream(entry)?,
    })
}

fn parse_system_stream(entry: &[u8; 32]) -> FsResult<SystemStream> {
    let stream = SystemStream {
        first_cluster: read_u32(entry, 20).ok_or(FsError::Corrupt)?,
        data_length: read_u64(entry, 24).ok_or(FsError::Corrupt)?,
    };
    if stream.data_length == 0 {
        return Err(FsError::Corrupt);
    }
    Ok(stream)
}

struct RawRootCursor<'a> {
    dev: &'a dyn BlockDevice,
    geometry: &'a Geometry,
    current: u32,
    within_cluster: u64,
    clusters_seen: u64,
    entries_seen: u64,
    chain: FatChainWalker<'a>,
}

impl<'a> RawRootCursor<'a> {
    fn new(dev: &'a dyn BlockDevice, geometry: &'a Geometry) -> FsResult<Self> {
        validate_cluster(geometry, geometry.root_cluster)?;
        Ok(Self {
            dev,
            geometry,
            current: geometry.root_cluster,
            within_cluster: 0,
            clusters_seen: 1,
            entries_seen: 0,
            chain: FatChainWalker::new(dev, geometry, geometry.root_cluster),
        })
    }

    fn next_entry(&mut self) -> FsResult<Option<([u8; 32], u64)>> {
        self.entries_seen = self.entries_seen.checked_add(1).ok_or(FsError::Corrupt)?;
        if self.entries_seen > MAX_DIRECTORY_ENTRIES {
            return Err(FsError::Unsupported);
        }
        if self.within_cluster == self.geometry.cluster_size {
            let Some(next) = self.chain.next_cluster()? else {
                return Ok(None);
            };
            self.current = next;
            self.within_cluster = 0;
            self.clusters_seen += 1;
            if self.clusters_seen > self.geometry.cluster_count as u64 {
                return Err(FsError::Corrupt);
            }
        }
        let physical = cluster_byte_offset(self.geometry, self.current)?
            .checked_add(self.within_cluster)
            .ok_or(FsError::Corrupt)?;
        let mut entry = [0u8; 32];
        crate::fs::device::read_bytes(self.dev, physical, &mut entry)
            .map_err(|_| FsError::IoError)?;
        self.within_cluster += 32;
        Ok(Some((entry, physical)))
    }
    fn finish_chain(&mut self) -> FsResult<u64> {
        if self.clusters_seen > MAX_CHAIN_CLUSTERS {
            return Err(FsError::Unsupported);
        }
        while self.chain.next_cluster()?.is_some() {
            self.clusters_seen = self.clusters_seen.checked_add(1).ok_or(FsError::Corrupt)?;
            if self.clusters_seen > MAX_CHAIN_CLUSTERS {
                return Err(FsError::Unsupported);
            }
        }
        Ok(self.clusters_seen)
    }
}

struct FatChainWalker<'a> {
    dev: &'a dyn BlockDevice,
    geometry: &'a Geometry,
    current: u32,
    slow: Option<u32>,
    fast: Option<u32>,
}

impl<'a> FatChainWalker<'a> {
    fn new(dev: &'a dyn BlockDevice, geometry: &'a Geometry, first: u32) -> Self {
        Self {
            dev,
            geometry,
            current: first,
            slow: Some(first),
            fast: Some(first),
        }
    }

    fn next_cluster(&mut self) -> FsResult<Option<u32>> {
        let Some(next_current) = fat_next(self.dev, self.geometry, self.current)? else {
            return Ok(None);
        };
        let slow = match self.slow {
            Some(cluster) => fat_next(self.dev, self.geometry, cluster)?,
            None => None,
        };
        let fast_once = match self.fast {
            Some(cluster) => fat_next(self.dev, self.geometry, cluster)?,
            None => None,
        };
        let fast = match fast_once {
            Some(cluster) => fat_next(self.dev, self.geometry, cluster)?,
            None => None,
        };
        if slow.is_some() && slow == fast {
            return Err(FsError::Corrupt);
        }
        self.current = next_current;
        self.slow = slow;
        self.fast = fast;
        Ok(Some(next_current))
    }
}

fn fat_next(dev: &dyn BlockDevice, geometry: &Geometry, cluster: u32) -> FsResult<Option<u32>> {
    validate_cluster(geometry, cluster)?;
    let fat_start = geometry
        .fat_offset_bytes
        .checked_add(
            (geometry.active_fat as u64)
                .checked_mul(geometry.fat_length_bytes)
                .ok_or(FsError::Corrupt)?,
        )
        .ok_or(FsError::Corrupt)?;
    let entry_offset = (cluster as u64).checked_mul(4).ok_or(FsError::Corrupt)?;
    if entry_offset.checked_add(4).ok_or(FsError::Corrupt)? > geometry.fat_length_bytes {
        return Err(FsError::Corrupt);
    }
    let mut bytes = [0u8; 4];
    crate::fs::device::read_bytes(
        dev,
        fat_start
            .checked_add(entry_offset)
            .ok_or(FsError::Corrupt)?,
        &mut bytes,
    )
    .map_err(|_| FsError::IoError)?;
    let value = u32::from_le_bytes(bytes);
    if value >= FAT_EOC_MIN {
        Ok(None)
    } else if value >= FAT_RESERVED_MIN {
        Err(FsError::Corrupt)
    } else {
        validate_cluster(geometry, value)?;
        Ok(Some(value))
    }
}

fn validate_cluster(geometry: &Geometry, cluster: u32) -> FsResult<()> {
    if cluster < FIRST_CLUSTER || cluster > geometry.cluster_count.saturating_add(1) {
        return Err(FsError::Corrupt);
    }
    Ok(())
}

fn cluster_byte_offset(geometry: &Geometry, cluster: u32) -> FsResult<u64> {
    validate_cluster(geometry, cluster)?;
    let index = (cluster - FIRST_CLUSTER) as u64;
    let offset = geometry
        .heap_offset_bytes
        .checked_add(
            index
                .checked_mul(geometry.cluster_size)
                .ok_or(FsError::Corrupt)?,
        )
        .ok_or(FsError::Corrupt)?;
    let end = offset
        .checked_add(geometry.cluster_size)
        .ok_or(FsError::Corrupt)?;
    if end > geometry.volume_bytes {
        return Err(FsError::Corrupt);
    }
    Ok(offset)
}

fn validate_system_stream(
    dev: &dyn BlockDevice,
    geometry: &Geometry,
    stream: SystemStream,
) -> FsResult<()> {
    let length_limit = (geometry.cluster_count as u64)
        .checked_mul(geometry.cluster_size)
        .ok_or(FsError::Corrupt)?;
    let needed = div_ceil(stream.data_length, geometry.cluster_size)?;
    if stream.data_length == 0
        || stream.data_length > length_limit
        || needed == 0
        || needed > geometry.cluster_count as u64
        || needed > MAX_CHAIN_CLUSTERS
    {
        return Err(FsError::Corrupt);
    }
    validate_cluster(geometry, stream.first_cluster)?;
    let mut walker = FatChainWalker::new(dev, geometry, stream.first_cluster);
    for _ in 1..needed {
        if walker.next_cluster()?.is_none() {
            return Err(FsError::Corrupt);
        }
    }
    if walker.next_cluster()?.is_some() {
        return Err(FsError::Corrupt);
    }
    Ok(())
}

fn validate_stream_fields(geometry: &Geometry, stream: Stream) -> FsResult<u64> {
    if stream.valid_data_length > stream.data_length {
        return Err(FsError::Corrupt);
    }
    if stream.data_length == 0 {
        if stream.first_cluster != 0 || stream.valid_data_length != 0 {
            return Err(FsError::Corrupt);
        }
        return Ok(0);
    }
    let max_bytes = (geometry.cluster_count as u64)
        .checked_mul(geometry.cluster_size)
        .ok_or(FsError::Corrupt)?;
    let needed = div_ceil(stream.data_length, geometry.cluster_size)?;
    if stream.data_length > max_bytes
        || needed == 0
        || needed > geometry.cluster_count as u64
        || needed > MAX_CHAIN_CLUSTERS
    {
        return Err(FsError::Corrupt);
    }
    validate_cluster(geometry, stream.first_cluster)?;
    if stream.no_fat_chain {
        let last = (stream.first_cluster as u64)
            .checked_add(needed - 1)
            .ok_or(FsError::Corrupt)?;
        if last > geometry.cluster_count as u64 + 1 {
            return Err(FsError::Corrupt);
        }
    }
    Ok(needed)
}

fn validate_allocated_system_stream(fs: &ExfatFs, stream: SystemStream) -> FsResult<()> {
    let needed = div_ceil(stream.data_length, fs.geometry.cluster_size)?;
    let mut walker = FatChainWalker::new(&*fs.dev, &fs.geometry, stream.first_cluster);
    let mut cluster = stream.first_cluster;
    let mut cache = BitmapCache::new(fs)?;
    for index in 0..needed {
        if !cluster_is_allocated(fs, cluster, &mut cache)? {
            return Err(FsError::Corrupt);
        }
        if index + 1 < needed {
            cluster = walker.next_cluster()?.ok_or(FsError::Corrupt)?;
        }
    }
    if walker.next_cluster()?.is_some() {
        return Err(FsError::Corrupt);
    }
    Ok(())
}

fn validate_allocated_stream(fs: &ExfatFs, stream: Stream) -> FsResult<()> {
    let needed = validate_stream_fields(&fs.geometry, stream)?;
    if needed == 0 {
        return Ok(());
    }
    let mut cache = BitmapCache::new(fs)?;
    let mut cluster = stream.first_cluster;
    let mut walker = FatChainWalker::new(&*fs.dev, &fs.geometry, stream.first_cluster);
    for index in 0..needed {
        if !cluster_is_allocated(fs, cluster, &mut cache)? {
            return Err(FsError::Corrupt);
        }
        if index + 1 < needed {
            if stream.no_fat_chain {
                cluster = cluster.checked_add(1).ok_or(FsError::Corrupt)?;
            } else {
                cluster = walker.next_cluster()?.ok_or(FsError::Corrupt)?;
            }
        }
    }
    if !stream.no_fat_chain && walker.next_cluster()?.is_some() {
        return Err(FsError::Corrupt);
    }
    Ok(())
}

struct BitmapCache<'a> {
    start: Option<u64>,
    bytes: [u8; BITMAP_CACHE_BYTES],
    cursor: RawStreamCursor<'a>,
}

impl<'a> BitmapCache<'a> {
    fn new(fs: &'a ExfatFs) -> FsResult<Self> {
        Ok(Self {
            start: None,
            bytes: [0; BITMAP_CACHE_BYTES],
            cursor: RawStreamCursor::new(&*fs.dev, &fs.geometry, fs.bitmap)?,
        })
    }
}

fn cluster_is_allocated(fs: &ExfatFs, cluster: u32, cache: &mut BitmapCache<'_>) -> FsResult<bool> {
    validate_cluster(&fs.geometry, cluster)?;
    let bit = (cluster - FIRST_CLUSTER) as u64;
    let byte_offset = bit / 8;
    if byte_offset >= fs.bitmap.data_length {
        return Err(FsError::Corrupt);
    }
    let window_start = byte_offset & !((BITMAP_CACHE_BYTES as u64) - 1);
    if cache.start != Some(window_start) {
        cache.bytes.fill(0);
        let bytes_to_read = core::cmp::min(
            BITMAP_CACHE_BYTES as u64,
            fs.bitmap.data_length - window_start,
        ) as usize;
        cache.cursor.seek(window_start)?;
        cache.cursor.read(&mut cache.bytes[..bytes_to_read])?;
        cache.start = Some(window_start);
    }
    let byte = cache.bytes[(byte_offset - window_start) as usize];
    Ok(byte & (1 << (bit & 7)) != 0)
}

fn count_free_clusters(fs: &ExfatFs) -> FsResult<u64> {
    let required_bytes = (fs.geometry.cluster_count as u64 + 7) / 8;
    let mut cursor = RawStreamCursor::new(&*fs.dev, &fs.geometry, fs.bitmap)?;
    let mut remaining = required_bytes;
    let mut buffer = [0u8; 4096];
    let mut allocated = 0u64;
    while remaining != 0 {
        let take = core::cmp::min(remaining, buffer.len() as u64) as usize;
        cursor.read(&mut buffer[..take])?;
        let full_bytes = if remaining == take as u64 && fs.geometry.cluster_count & 7 != 0 {
            take.saturating_sub(1)
        } else {
            take
        };
        allocated += buffer[..full_bytes]
            .iter()
            .map(|byte| byte.count_ones() as u64)
            .sum::<u64>();
        if full_bytes != take {
            let valid = (fs.geometry.cluster_count & 7) as u8;
            let mask = (1u8 << valid) - 1;
            allocated += (buffer[take - 1] & mask).count_ones() as u64;
        }
        remaining -= take as u64;
    }
    Ok(fs.geometry.cluster_count as u64 - allocated.min(fs.geometry.cluster_count as u64))
}

fn load_upcase_table(
    fs: &ExfatFs,
    stream: SystemStream,
    expected_checksum: u32,
) -> FsResult<Vec<u16>> {
    if stream.data_length & 1 != 0 {
        return Err(FsError::Corrupt);
    }
    let byte_len = usize::try_from(stream.data_length).map_err(|_| FsError::Corrupt)?;
    let mut encoded = allocate_zeroed(byte_len)?;
    read_system_stream(&*fs.dev, &fs.geometry, stream, 0, &mut encoded)?;
    if exfat_checksum(&encoded) != expected_checksum {
        return Err(FsError::Corrupt);
    }

    let mut table = Vec::new();
    table
        .try_reserve_exact(UPCASE_ENTRIES)
        .map_err(|_| FsError::OutOfSpace)?;
    let mut cursor = 0usize;
    while cursor + 2 <= encoded.len() && table.len() < UPCASE_ENTRIES {
        let word = u16::from_le_bytes([encoded[cursor], encoded[cursor + 1]]);
        cursor += 2;
        let codepoint = table.len() as u16;
        if word == codepoint {
            // An identity mapping takes precedence over the compressed-run
            // marker, including the final U+FFFF -> U+FFFF entry.
            table.push(word);
        } else if word == u16::MAX {
            if cursor + 2 > encoded.len() {
                return Err(FsError::Corrupt);
            }
            let run = u16::from_le_bytes([encoded[cursor], encoded[cursor + 1]]) as usize;
            cursor += 2;
            if run == 0 || table.len().checked_add(run).ok_or(FsError::Corrupt)? > UPCASE_ENTRIES {
                return Err(FsError::Corrupt);
            }
            let start = table.len();
            table.extend((start..start + run).map(|codepoint| codepoint as u16));
        } else {
            table.push(word);
        }
    }
    if table.len() != UPCASE_ENTRIES || cursor != encoded.len() {
        return Err(FsError::Corrupt);
    }
    Ok(table)
}

fn exfat_checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |checksum, byte| {
        checksum.rotate_right(1).wrapping_add(*byte as u32)
    })
}

struct RawStreamCursor<'a> {
    dev: &'a dyn BlockDevice,
    geometry: &'a Geometry,
    stream: SystemStream,
    offset: u64,
    current_cluster: u32,
    cluster_index: u64,
    within_cluster: u64,
    chain: FatChainWalker<'a>,
}

impl<'a> RawStreamCursor<'a> {
    fn new(
        dev: &'a dyn BlockDevice,
        geometry: &'a Geometry,
        stream: SystemStream,
    ) -> FsResult<Self> {
        validate_cluster(geometry, stream.first_cluster)?;
        Ok(Self {
            dev,
            geometry,
            stream,
            offset: 0,
            current_cluster: stream.first_cluster,
            cluster_index: 0,
            within_cluster: 0,
            chain: FatChainWalker::new(dev, geometry, stream.first_cluster),
        })
    }

    fn seek(&mut self, offset: u64) -> FsResult<()> {
        if offset > self.stream.data_length {
            return Err(FsError::Corrupt);
        }
        if offset < self.offset {
            self.offset = 0;
            self.current_cluster = self.stream.first_cluster;
            self.cluster_index = 0;
            self.within_cluster = 0;
            self.chain = FatChainWalker::new(self.dev, self.geometry, self.stream.first_cluster);
        }
        while self.offset < offset {
            let cluster_left = self.geometry.cluster_size - self.within_cluster;
            let step = core::cmp::min(cluster_left, offset - self.offset);
            self.offset += step;
            self.within_cluster += step;
            if self.within_cluster == self.geometry.cluster_size && self.offset < offset {
                self.advance_cluster()?;
            }
        }
        Ok(())
    }

    fn advance_cluster(&mut self) -> FsResult<()> {
        let Some(next) = self.chain.next_cluster()? else {
            return Err(FsError::Corrupt);
        };
        self.current_cluster = next;
        self.cluster_index += 1;
        if self.cluster_index >= self.geometry.cluster_count as u64 {
            return Err(FsError::Corrupt);
        }
        self.within_cluster = 0;
        Ok(())
    }

    fn read(&mut self, dst: &mut [u8]) -> FsResult<()> {
        let end = self
            .offset
            .checked_add(dst.len() as u64)
            .ok_or(FsError::Corrupt)?;
        if end > self.stream.data_length {
            return Err(FsError::Corrupt);
        }
        let mut copied = 0usize;
        while copied < dst.len() {
            if self.within_cluster == self.geometry.cluster_size {
                self.advance_cluster()?;
            }
            let available = (self.geometry.cluster_size - self.within_cluster) as usize;
            let count = core::cmp::min(dst.len() - copied, available);
            let physical = cluster_byte_offset(self.geometry, self.current_cluster)?
                .checked_add(self.within_cluster)
                .ok_or(FsError::Corrupt)?;
            crate::fs::device::read_bytes(self.dev, physical, &mut dst[copied..copied + count])
                .map_err(|_| FsError::IoError)?;
            copied += count;
            self.offset += count as u64;
            self.within_cluster += count as u64;
        }
        Ok(())
    }
}

fn read_system_stream(
    dev: &dyn BlockDevice,
    geometry: &Geometry,
    stream: SystemStream,
    offset: u64,
    dst: &mut [u8],
) -> FsResult<()> {
    let end = offset
        .checked_add(dst.len() as u64)
        .ok_or(FsError::Corrupt)?;
    if end > stream.data_length {
        return Err(FsError::Corrupt);
    }
    let mut cursor = RawStreamCursor::new(dev, geometry, stream)?;
    cursor.seek(offset)?;
    cursor.read(dst)
}

#[derive(Clone)]
struct NodeInfo {
    name: String,
    stream: Stream,
    attributes: u16,
    ino: u64,
    parent: Option<Arc<NodeInfo>>,
}

struct ExfatNode {
    fs: Arc<ExfatFs>,
    info: NodeInfo,
}

impl ExfatNode {
    fn root(fs: Arc<ExfatFs>) -> Self {
        Self {
            info: NodeInfo {
                name: String::from("/"),
                stream: fs.root,
                attributes: 0x10,
                ino: 1,
                parent: None,
            },
            fs,
        }
    }

    fn new(fs: Arc<ExfatFs>, info: NodeInfo) -> Self {
        Self { fs, info }
    }

    fn stat(&self) -> FsStat {
        FsStat {
            block_size: self.fs.geometry.cluster_size,
            blocks_total: self.fs.geometry.cluster_count as u64,
            blocks_free: self.fs.free_clusters,
            inodes_total: 0,
            inodes_free: 0,
        }
    }

    fn child(&self, entry: FileEntry) -> Arc<dyn VfsNode> {
        let parent = Arc::new(self.info.clone());
        let info = NodeInfo {
            name: entry.name,
            stream: entry.stream,
            attributes: entry.attributes,
            ino: entry.ino,
            parent: Some(parent),
        };
        Arc::new(Self::new(Arc::clone(&self.fs), info))
    }

    fn entries(&self) -> VfsResult<Vec<FileEntry>> {
        if !self.is_directory() {
            return Err(VfsError::NotFound);
        }
        if self.info.stream.valid_data_length != self.info.stream.data_length
            || self.info.stream.data_length & 31 != 0
        {
            return Err(VfsError::IoError);
        }
        let mut cursor = DataStreamCursor::new(&self.fs, self.info.stream).map_err(fs_to_vfs)?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(4096)
            .map_err(|_| VfsError::IoError)?;
        let mut ended = false;
        while cursor.offset < self.info.stream.data_length {
            let mut bytes = [0u8; 32];
            let entry_offset = cursor.offset;
            cursor.read(&mut bytes).map_err(fs_to_vfs)?;
            if bytes[0] == 0 {
                ended = true;
                break;
            }
            if bytes[0] & 0x80 == 0 {
                continue;
            }
            match bytes[0] {
                0x85 => {
                    let parsed = parse_file_set(
                        &self.fs,
                        &mut cursor,
                        bytes,
                        self.info.stream.first_cluster,
                        entry_offset,
                    )?;
                    if let Some(entry) = parsed {
                        if entries.len() >= 4096 {
                            return Err(VfsError::IoError);
                        }
                        entries.push(entry);
                    }
                }
                0x83 | 0x81 | 0x82 => continue,
                _ if bytes[0] & 0x20 != 0 => return Err(VfsError::IoError),
                _ => {
                    let count = bytes[1] as usize;
                    if count > 18 {
                        return Err(VfsError::IoError);
                    }
                    for _ in 0..count {
                        let mut ignored = [0u8; 32];
                        cursor.read(&mut ignored).map_err(fs_to_vfs)?;
                    }
                    continue;
                }
            }
        }
        if !ended {
            return Err(VfsError::IoError);
        }
        Ok(entries)
    }

    fn lookup_entry(&self, query: &str) -> VfsResult<FileEntry> {
        if query.is_empty() || query.len() > 510 {
            return Err(VfsError::NotFound);
        }
        let mut query_units = Vec::new();
        query_units
            .try_reserve_exact(query.len())
            .map_err(|_| VfsError::IoError)?;
        query_units.extend(query.encode_utf16());
        if query_units.is_empty() || query_units.len() > 255 {
            return Err(VfsError::NotFound);
        }
        let query_folded = fold_name(&self.fs.upcase, &query_units).map_err(fs_to_vfs)?;
        for entry in self.entries()? {
            let mut units = Vec::new();
            units
                .try_reserve_exact(entry.name.len())
                .map_err(|_| VfsError::IoError)?;
            units.extend(entry.name.encode_utf16());
            let folded = fold_name(&self.fs.upcase, &units).map_err(fs_to_vfs)?;
            if folded == query_folded {
                return Ok(entry);
            }
        }
        Err(VfsError::NotFound)
    }
}

impl VfsNode for ExfatNode {
    fn name(&self) -> &str {
        &self.info.name
    }

    fn is_directory(&self) -> bool {
        self.info.attributes & 0x10 != 0
    }

    fn fs_stat(&self) -> Option<FsStat> {
        Some(self.stat())
    }

    fn read(&self, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        if self.is_directory() {
            return Err(VfsError::NotSupported);
        }
        if dst.is_empty() || offset >= self.info.stream.data_length {
            return Ok(0);
        }
        let available = self.info.stream.data_length - offset;
        let count = core::cmp::min(dst.len() as u64, available) as usize;
        let initialized = if offset < self.info.stream.valid_data_length {
            core::cmp::min(count as u64, self.info.stream.valid_data_length - offset) as usize
        } else {
            0
        };
        if initialized != 0 {
            read_data_stream(&self.fs, self.info.stream, offset, &mut dst[..initialized])
                .map_err(fs_to_vfs)?;
        }
        dst[initialized..count].fill(0);
        Ok(count)
    }

    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        self.entries()
            .map(|entries| entries.into_iter().map(|entry| self.child(entry)).collect())
    }

    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        match name {
            "." => return Ok(Arc::new(Self::new(Arc::clone(&self.fs), self.info.clone()))),
            ".." => {
                let info = self.info.parent.as_deref().unwrap_or(&self.info).clone();
                return Ok(Arc::new(Self::new(Arc::clone(&self.fs), info)));
            }
            _ => {}
        }
        Ok(self.child(self.lookup_entry(name)?))
    }

    fn size(&self) -> u64 {
        self.info.stream.data_length
    }

    fn fs_ino(&self) -> u64 {
        self.info.ino
    }

    fn mode(&self) -> u32 {
        if self.is_directory() {
            0o555
        } else if self.info.attributes & 0x01 != 0 {
            0o444
        } else {
            0o644
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn fs_magic(&self) -> Option<i64> {
        Some(EXFAT_MAGIC)
    }

    fn set_mode(&self, _mode: u32) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn set_owner(&self, _uid: u32, _gid: u32) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn write(&self, _offset: u64, _buf: &[u8]) -> VfsResult<usize> {
        Err(VfsError::ReadOnly)
    }

    fn truncate(&self, _size: u64) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn create_dir(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }

    fn create_file(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }

    fn remove(&self, _name: &str) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn create_symlink(&self, _name: &str, _target: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }

    fn link(&self, _name: &str, _target: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::ReadOnly)
    }
}

fn parse_file_set(
    fs: &ExfatFs,
    cursor: &mut DataStreamCursor<'_>,
    primary: [u8; 32],
    parent_cluster: u32,
    primary_offset: u64,
) -> VfsResult<Option<FileEntry>> {
    let secondary_count = primary[1] as usize;
    if secondary_count < 2 || secondary_count > 18 {
        return Err(VfsError::IoError);
    }
    let mut secondaries = Vec::new();
    secondaries
        .try_reserve_exact(secondary_count)
        .map_err(|_| VfsError::IoError)?;
    for _ in 0..secondary_count {
        let mut entry = [0u8; 32];
        cursor.read(&mut entry).map_err(fs_to_vfs)?;
        secondaries.push(entry);
    }

    if file_set_checksum(&primary, &secondaries) != read_u16(&primary, 2).unwrap_or(0) {
        return Err(VfsError::IoError);
    }
    if primary[6..8].iter().any(|byte| *byte != 0) {
        return Err(VfsError::IoError);
    }
    let attributes = read_u16(&primary, 4).ok_or(VfsError::IoError)?;
    if attributes & !0x003f != 0 {
        return Err(VfsError::IoError);
    }
    if secondaries.first().map(|entry| entry[0]) != Some(0xc0) {
        return Err(VfsError::IoError);
    }
    let stream_entry = &secondaries[0];
    if stream_entry[1] & !0x03 != 0
        || stream_entry[2] != 0
        || stream_entry[6..8].iter().any(|byte| *byte != 0)
        || stream_entry[16..20].iter().any(|byte| *byte != 0)
    {
        return Err(VfsError::IoError);
    }
    let name_length = stream_entry[3] as usize;
    let expected_names = (name_length + 14) / 15;
    if name_length == 0 || name_length > 255 || secondary_count != expected_names + 1 {
        return Err(VfsError::IoError);
    }
    let valid_data_length = read_u64(stream_entry, 8).ok_or(VfsError::IoError)?;
    let first_cluster = read_u32(stream_entry, 20).ok_or(VfsError::IoError)?;
    let data_length = read_u64(stream_entry, 24).ok_or(VfsError::IoError)?;
    if attributes & 0x10 != 0 && data_length == 0 {
        return Err(VfsError::IoError);
    }
    let stream = Stream {
        first_cluster,
        data_length,
        valid_data_length,
        no_fat_chain: stream_entry[1] & 0x02 != 0,
    };
    if data_length != 0 && stream_entry[1] & 0x01 == 0 {
        return Err(VfsError::IoError);
    }
    let needed = validate_stream_fields(&fs.geometry, stream).map_err(fs_to_vfs)?;
    validate_allocated_stream(fs, stream).map_err(fs_to_vfs)?;

    let mut name_units = Vec::new();
    name_units
        .try_reserve_exact(name_length)
        .map_err(|_| VfsError::IoError)?;
    for entry in secondaries.iter().skip(1) {
        if entry[0] != 0xc1 || entry[1] != 0 {
            return Err(VfsError::IoError);
        }
        for word in entry[2..32].chunks_exact(2) {
            let unit = u16::from_le_bytes([word[0], word[1]]);
            if name_units.len() < name_length {
                if unit == 0 || unit == b'/' as u16 {
                    return Err(VfsError::IoError);
                }
                name_units.push(unit);
            } else if unit != 0 {
                return Err(VfsError::IoError);
            }
        }
    }
    if name_units.len() != name_length {
        return Err(VfsError::IoError);
    }
    let expected_hash = read_u16(stream_entry, 4).ok_or(VfsError::IoError)?;
    if name_hash(&fs.upcase, &name_units).map_err(fs_to_vfs)? != expected_hash {
        return Err(VfsError::IoError);
    }
    let mut name = String::new();
    name.try_reserve(name_units.len())
        .map_err(|_| VfsError::IoError)?;
    for character in char::decode_utf16(name_units.iter().copied()) {
        name.push(character.map_err(|_| VfsError::IoError)?);
    }
    let ino = (parent_cluster as u64)
        .checked_shl(32)
        .and_then(|base| base.checked_add(primary_offset / 32 + 1))
        .ok_or(VfsError::IoError)?;
    if ino == 0 || needed > fs.geometry.cluster_count as u64 {
        return Err(VfsError::IoError);
    }
    Ok(Some(FileEntry {
        name,
        stream,
        attributes,
        ino,
    }))
}

fn file_set_checksum(primary: &[u8; 32], secondaries: &[[u8; 32]]) -> u16 {
    let checksum = primary.iter().enumerate().fold(0u16, |sum, (index, byte)| {
        if index == 2 || index == 3 {
            sum
        } else {
            sum.rotate_right(1).wrapping_add(*byte as u16)
        }
    });
    secondaries.iter().fold(checksum, |sum, entry| {
        entry.iter().fold(sum, |value, byte| {
            value.rotate_right(1).wrapping_add(*byte as u16)
        })
    })
}

fn name_hash(upcase: &[u16], name: &[u16]) -> FsResult<u16> {
    let mut hash = 0u16;
    for unit in name {
        let folded = *upcase.get(*unit as usize).ok_or(FsError::Corrupt)?;
        for byte in folded.to_le_bytes() {
            hash = hash.rotate_right(1).wrapping_add(byte as u16);
        }
    }
    Ok(hash)
}

fn fold_name(upcase: &[u16], name: &[u16]) -> FsResult<Vec<u16>> {
    let mut folded = Vec::new();
    folded
        .try_reserve_exact(name.len())
        .map_err(|_| FsError::OutOfSpace)?;
    for unit in name {
        folded.push(*upcase.get(*unit as usize).ok_or(FsError::Corrupt)?);
    }
    Ok(folded)
}

struct DataStreamCursor<'a> {
    fs: &'a ExfatFs,
    stream: Stream,
    offset: u64,
    current_cluster: u32,
    cluster_index: u64,
    within_cluster: u64,
    chain: FatChainWalker<'a>,
    bitmap_cache: BitmapCache<'a>,
}

impl<'a> DataStreamCursor<'a> {
    fn new(fs: &'a ExfatFs, stream: Stream) -> FsResult<Self> {
        validate_stream_fields(&fs.geometry, stream)?;
        if stream.data_length != 0 {
            validate_cluster(&fs.geometry, stream.first_cluster)?;
        }
        Ok(Self {
            fs,
            stream,
            offset: 0,
            current_cluster: stream.first_cluster,
            cluster_index: 0,
            within_cluster: 0,
            chain: FatChainWalker::new(&*fs.dev, &fs.geometry, stream.first_cluster),
            bitmap_cache: BitmapCache::new(fs)?,
        })
    }

    fn advance_cluster(&mut self) -> FsResult<()> {
        let next = if self.stream.no_fat_chain {
            self.current_cluster
                .checked_add(1)
                .ok_or(FsError::Corrupt)?
        } else {
            self.chain.next_cluster()?.ok_or(FsError::Corrupt)?
        };
        validate_cluster(&self.fs.geometry, next)?;
        self.cluster_index += 1;
        if self.cluster_index >= self.fs.geometry.cluster_count as u64 {
            return Err(FsError::Corrupt);
        }
        self.current_cluster = next;
        self.within_cluster = 0;
        Ok(())
    }

    fn read(&mut self, dst: &mut [u8]) -> FsResult<()> {
        let end = self
            .offset
            .checked_add(dst.len() as u64)
            .ok_or(FsError::Corrupt)?;
        if end > self.stream.data_length {
            return Err(FsError::Corrupt);
        }
        let mut copied = 0usize;
        while copied < dst.len() {
            if self.within_cluster == self.fs.geometry.cluster_size {
                self.advance_cluster()?;
            }
            if !cluster_is_allocated(&self.fs, self.current_cluster, &mut self.bitmap_cache)? {
                return Err(FsError::Corrupt);
            }
            let available = (self.fs.geometry.cluster_size - self.within_cluster) as usize;
            let count = core::cmp::min(dst.len() - copied, available);
            let physical = cluster_byte_offset(&self.fs.geometry, self.current_cluster)?
                .checked_add(self.within_cluster)
                .ok_or(FsError::Corrupt)?;
            crate::fs::device::read_bytes(
                &*self.fs.dev,
                physical,
                &mut dst[copied..copied + count],
            )
            .map_err(|_| FsError::IoError)?;
            copied += count;
            self.offset += count as u64;
            self.within_cluster += count as u64;
        }
        Ok(())
    }
}

fn read_data_stream(fs: &ExfatFs, stream: Stream, offset: u64, dst: &mut [u8]) -> FsResult<()> {
    let end = offset
        .checked_add(dst.len() as u64)
        .ok_or(FsError::Corrupt)?;
    if end > stream.valid_data_length {
        return Err(FsError::Corrupt);
    }
    let mut cursor = DataStreamCursor::new(fs, stream)?;
    let target_cluster = offset / fs.geometry.cluster_size;
    for _ in 0..target_cluster {
        cursor.advance_cluster()?;
    }
    cursor.offset = target_cluster * fs.geometry.cluster_size;
    cursor.within_cluster = offset % fs.geometry.cluster_size;
    cursor.offset = offset;
    cursor.read(dst)
}

fn fs_to_vfs(error: FsError) -> VfsError {
    match error {
        FsError::NotFound => VfsError::NotFound,
        FsError::AlreadyExists => VfsError::AlreadyExists,
        FsError::NameTooLong => VfsError::InvalidArgument,
        _ => VfsError::IoError,
    }
}

fn div_ceil(value: u64, divisor: u64) -> FsResult<u64> {
    if divisor == 0 {
        return Err(FsError::Corrupt);
    }
    value
        .checked_add(divisor - 1)
        .map(|rounded| rounded / divisor)
        .ok_or(FsError::Corrupt)
}

fn allocate_zeroed(size: usize) -> FsResult<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| FsError::OutOfSpace)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}
