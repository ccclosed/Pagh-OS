//! Integration tests for the real FAT32 reader.
//!
//! The kernel module is included directly so these tests exercise the exact
//! source compiled by the kernel. The small shims below model only the public
//! device, filesystem-error, and VFS contracts needed by the module.
#![allow(dead_code)]

extern crate alloc;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

mod drivers {
    pub trait BlockDevice: Send + Sync {
        fn name(&self) -> &str;
        fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()>;
        fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()>;
        fn sector_count(&self) -> u64;
        fn is_dead(&self) -> bool {
            false
        }
    }
}

mod fs {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FsError {
        BadSuperBlock,
        Unsupported,
        OutOfSpace,
        NotFound,
        AlreadyExists,
        IoError,
        NameTooLong,
        Corrupt,
        FileTooBig,
    }

    pub mod device {
        use super::FsError;
        use crate::drivers::BlockDevice;

        pub fn read_bytes(
            dev: &dyn BlockDevice,
            offset: u64,
            dst: &mut [u8],
        ) -> Result<(), FsError> {
            let end = offset
                .checked_add(dst.len() as u64)
                .ok_or(FsError::IoError)?;
            let capacity = dev
                .sector_count()
                .checked_mul(512)
                .ok_or(FsError::IoError)?;
            if end > capacity || dev.is_dead() {
                return Err(FsError::IoError);
            }
            let mut sector = [0u8; 512];
            let mut cursor = offset;
            let mut copied = 0usize;
            while copied < dst.len() {
                let block = cursor / 512;
                let within = (cursor % 512) as usize;
                dev.read_block(block, &mut sector)
                    .map_err(|_| FsError::IoError)?;
                let count = (512 - within).min(dst.len() - copied);
                dst[copied..copied + count].copy_from_slice(&sector[within..within + count]);
                copied += count;
                cursor += count as u64;
            }
            Ok(())
        }
    }
}

mod vfs {
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum VfsError {
        NotFound,
        NotSupported,
        InvalidArgument,
        IoError,
        ReadOnly,
        AlreadyExists,
    }

    pub type VfsResult<T> = Result<T, VfsError>;

    #[derive(Debug, Clone, Copy)]
    pub struct FsStat {
        pub block_size: u64,
        pub blocks_total: u64,
        pub blocks_free: u64,
        pub inodes_total: u64,
        pub inodes_free: u64,
    }

    pub trait VfsNode: Send + Sync {
        fn name(&self) -> &str;
        fn is_directory(&self) -> bool;
        fn is_read_only(&self) -> bool {
            false
        }
        fn fs_magic(&self) -> Option<i64> {
            None
        }
        fn fs_stat(&self) -> Option<FsStat> {
            None
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> VfsResult<usize> {
            Err(VfsError::NotSupported)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> VfsResult<usize> {
            Err(VfsError::NotSupported)
        }
        fn truncate(&self, _size: u64) -> VfsResult<()> {
            Err(VfsError::NotSupported)
        }
        fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
            Err(VfsError::NotSupported)
        }
        fn lookup(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotFound)
        }
        fn size(&self) -> u64 {
            0
        }
        fn fs_ino(&self) -> u64 {
            0
        }
        fn mode(&self) -> u32 {
            0
        }
        fn owner(&self) -> (u32, u32) {
            (0, 0)
        }
        fn set_mode(&self, _mode: u32) -> VfsResult<()> {
            Err(VfsError::NotSupported)
        }
        fn set_owner(&self, _uid: u32, _gid: u32) -> VfsResult<()> {
            Err(VfsError::NotSupported)
        }
        fn is_symlink(&self) -> bool {
            false
        }
        fn read_link(&self) -> Option<String> {
            None
        }
        fn nlink(&self) -> u64 {
            1
        }
        fn create_symlink(&self, _name: &str, _target: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn link(&self, _name: &str, _target: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn create_dir(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn create_file(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn remove(&self, _name: &str) -> VfsResult<()> {
            Err(VfsError::NotSupported)
        }
    }
}

#[path = "../../src/fs/readonly.rs"]
mod readonly;

#[path = "../../src/fs/fat32/mod.rs"]
mod fat32;

const SECTOR: usize = 512;
const RESERVED: u32 = 32;
const FAT_SECTORS: u32 = 512;
const FAT_COUNT: u32 = 2;
const CLUSTERS: u32 = 65_525;
const DATA_START: u32 = RESERVED + FAT_SECTORS * FAT_COUNT;
const TOTAL_SECTORS: u32 = DATA_START + CLUSTERS;

struct MemDisk {
    bytes: Mutex<Vec<u8>>,
    dead: AtomicBool,
    writes: AtomicUsize,
}

impl MemDisk {
    fn new() -> Self {
        Self {
            bytes: Mutex::new(vec![0; TOTAL_SECTORS as usize * SECTOR]),
            dead: AtomicBool::new(false),
            writes: AtomicUsize::new(0),
        }
    }

    fn set_dead(&self) {
        self.dead.store(true, Ordering::Release);
    }

    fn write_at(&self, offset: usize, bytes: &[u8]) {
        let mut image = self.bytes.lock().unwrap();
        image[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    fn fat_set(&self, cluster: u32, value: u32) {
        for copy in 0..FAT_COUNT {
            self.fat_set_copy(copy, cluster, value);
        }
    }

    fn fat_set_copy(&self, copy: u32, cluster: u32, value: u32) {
        let fat_start = RESERVED as usize + copy as usize * FAT_SECTORS as usize;
        self.write_at(
            fat_start * SECTOR + cluster as usize * 4,
            &value.to_le_bytes(),
        );
    }

    fn cluster_offset(cluster: u32) -> usize {
        (DATA_START as usize + (cluster - 2) as usize) * SECTOR
    }

    fn short_name(name: &str) -> [u8; 11] {
        let mut raw = [b' '; 11];
        let (base, ext) = name.split_once('.').unwrap_or((name, ""));
        raw[..base.len()].copy_from_slice(base.as_bytes());
        raw[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
        raw
    }

    fn lfn_checksum(short: &[u8; 11]) -> u8 {
        short
            .iter()
            .fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte))
    }

    fn lfn_record(ordinal: u8, checksum: u8, units: &[u16]) -> [u8; 32] {
        let mut record = [0xffu8; 32];
        record[0] = ordinal;
        record[11] = 0x0f;
        record[12] = 0;
        record[13] = checksum;
        record[26] = 0;
        record[27] = 0;
        let positions = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (slot, position) in positions.iter().copied().enumerate() {
            let value = units.get(slot).copied().unwrap_or(0xffff);
            record[position..position + 2].copy_from_slice(&value.to_le_bytes());
        }
        record
    }

    fn short_record(short: &[u8; 11], attributes: u8, cluster: u32, size: u32) -> [u8; 32] {
        let mut record = [0u8; 32];
        record[..11].copy_from_slice(short);
        record[11] = attributes;
        record[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        record[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        record[28..32].copy_from_slice(&size.to_le_bytes());
        record
    }

    fn add_entry(
        &self,
        slot: &mut usize,
        long_name: &str,
        short: &str,
        cluster: u32,
        size: u32,
        bad_lfn: bool,
    ) {
        let short = Self::short_name(short);
        let mut units: Vec<u16> = long_name.encode_utf16().collect();
        units.push(0);
        let count = units.len().div_ceil(13);
        let checksum = Self::lfn_checksum(&short).wrapping_add(u8::from(bad_lfn));
        for ordinal in (1..=count).rev() {
            let start = (ordinal - 1) * 13;
            let end = (start + 13).min(units.len());
            let last = if ordinal == count { 0x40 } else { 0 };
            let record = Self::lfn_record(ordinal as u8 | last, checksum, &units[start..end]);
            self.write_at(Self::cluster_offset(2) + *slot * 32, &record);
            *slot += 1;
        }
        let record = Self::short_record(&short, 0x20, cluster, size);
        self.write_at(Self::cluster_offset(2) + *slot * 32, &record);
        *slot += 1;
    }

    fn fixture() -> Arc<Self> {
        let disk = Arc::new(Self::new());
        let mut boot = [0u8; SECTOR];
        boot[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
        boot[3..11].copy_from_slice(b"PAGHFAT ");
        boot[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
        boot[13] = 1;
        boot[14..16].copy_from_slice(&(RESERVED as u16).to_le_bytes());
        boot[16] = FAT_COUNT as u8;
        boot[17..19].copy_from_slice(&0u16.to_le_bytes());
        boot[19..21].copy_from_slice(&0u16.to_le_bytes());
        boot[21] = 0xf8;
        boot[22..24].copy_from_slice(&0u16.to_le_bytes());
        boot[32..36].copy_from_slice(&TOTAL_SECTORS.to_le_bytes());
        boot[36..40].copy_from_slice(&FAT_SECTORS.to_le_bytes());
        boot[40..42].copy_from_slice(&0u16.to_le_bytes());
        boot[42..44].copy_from_slice(&0u16.to_le_bytes());
        boot[44..48].copy_from_slice(&2u32.to_le_bytes());
        boot[48..50].copy_from_slice(&1u16.to_le_bytes());
        boot[50..52].copy_from_slice(&6u16.to_le_bytes());
        boot[64] = 0x80;
        boot[66] = 0x29;
        boot[67..71].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        boot[71..82].copy_from_slice(b"PAGH TEST  ");
        boot[82..90].copy_from_slice(b"FAT32   ");
        boot[510..512].copy_from_slice(&0xaa55u16.to_le_bytes());
        disk.write_at(0, &boot);

        disk.fat_set(0, 0x0fff_fff8);
        disk.fat_set(1, 0x0fff_ffff);
        disk.fat_set(2, 0x0fff_ffff);
        disk.fat_set(3, 7);
        disk.fat_set(4, 0x0fff_ffff);
        disk.fat_set(6, 0x0fff_ffff);
        disk.fat_set(7, 4);

        let mut slot = 0;
        disk.add_entry(
            &mut slot,
            "Fragmented 😀 payload.txt",
            "FRAGME~1.TXT",
            3,
            1536,
            false,
        );
        disk.add_entry(
            &mut slot,
            "Broken Long Name.txt",
            "BROKEN~1.TXT",
            0,
            0,
            true,
        );
        let empty = Self::short_name("EMPTY.TXT");
        disk.write_at(
            Self::cluster_offset(2) + slot * 32,
            &Self::short_record(&empty, 0x20, 0, 0),
        );
        slot += 1;
        let subdir = Self::short_name("SUBDIR");
        disk.write_at(
            Self::cluster_offset(2) + slot * 32,
            &Self::short_record(&subdir, 0x10, 6, 0),
        );

        let mut a = vec![b'A'; SECTOR];
        let mut b = vec![b'B'; SECTOR];
        let mut c = vec![b'C'; SECTOR];
        a[0] = b'[';
        b[0] = b'{';
        c[0] = b'<';
        disk.write_at(Self::cluster_offset(3), &a);
        disk.write_at(Self::cluster_offset(7), &b);
        disk.write_at(Self::cluster_offset(4), &c);
        disk
    }
}

impl drivers::BlockDevice for MemDisk {
    fn name(&self) -> &str {
        "fat-test"
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
        if self.dead.load(Ordering::Acquire) || buf.len() != SECTOR {
            return Err(());
        }
        let offset = (block as usize).checked_mul(SECTOR).ok_or(())?;
        let image = self.bytes.lock().unwrap();
        let end = offset.checked_add(SECTOR).ok_or(())?;
        if end > image.len() {
            return Err(());
        }
        buf.copy_from_slice(&image[offset..end]);
        Ok(SECTOR)
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()> {
        if buf.len() != SECTOR {
            return Err(());
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        let offset = (block as usize).checked_mul(SECTOR).ok_or(())?;
        self.write_at(offset, buf);
        Ok(SECTOR)
    }

    fn sector_count(&self) -> u64 {
        TOTAL_SECTORS as u64
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }
}

#[allow(dead_code)]
#[test]
fn mount_lookup_readdir_read_and_stat() {
    let disk = MemDisk::fixture();
    assert!(fat32::probe(disk.as_ref()));
    let root = fat32::mount(disk.clone()).expect("mount");
    assert!(root.is_directory());
    assert!(root.is_read_only());
    assert_eq!(root.fs_magic(), Some(0x4d44));
    assert_eq!(root.fs_ino(), 1);

    let stat = root.fs_stat().expect("statfs");
    assert_eq!(stat.block_size, 512);
    assert_eq!(stat.blocks_total, CLUSTERS as u64);

    let entries = root.readdir().expect("readdir");
    assert_eq!(entries.len(), 4);
    assert!(entries
        .iter()
        .any(|entry| entry.name() == "Fragmented 😀 payload.txt"));
    assert!(entries.iter().any(|entry| entry.name() == "BROKEN~1.TXT"));
    assert!(entries.iter().any(|entry| entry.name() == "EMPTY.TXT"));
    assert!(entries.iter().any(|entry| entry.name() == "SUBDIR"));

    let file = root
        .lookup("fragmented 😀 PAYLOAD.TXT")
        .expect("long lookup");
    assert_eq!(file.size(), 1536);
    let mut all = vec![0u8; 1536];
    assert_eq!(file.read(0, &mut all).unwrap(), 1536);
    assert_eq!(all[0], b'[');
    assert_eq!(all[511], b'A');
    assert_eq!(all[512], b'{');
    assert_eq!(all[1023], b'B');
    assert_eq!(all[1024], b'<');
    assert_eq!(all[1535], b'C');

    let mut partial = [0u8; 800];
    assert_eq!(file.read(400, &mut partial).unwrap(), 800);
    assert_eq!(&partial[..112], &[b'A'; 112]);
    assert_eq!(partial[112], b'{');
    assert_eq!(&partial[113..624], &[b'B'; 511]);
    assert_eq!(partial[624], b'<');
    assert_eq!(&partial[625..], &[b'C'; 175]);
    let mut eof = [0xa5u8; 4];
    assert_eq!(file.read(1536, &mut eof).unwrap(), 0);
    assert_eq!(eof, [0xa5; 4]);

    let fallback = root.lookup("broken~1.txt").expect("short fallback");
    assert_eq!(fallback.name(), "BROKEN~1.TXT");
    let empty = root.lookup("empty.txt").expect("empty file");
    assert_eq!(empty.size(), 0);
    assert_eq!(empty.read(0, &mut [1, 2, 3]).unwrap(), 0);
    assert_eq!(disk.writes.load(Ordering::Acquire), 0);
}

#[test]
fn cycles_and_bad_clusters_are_rejected_without_writes() {
    let disk = MemDisk::fixture();
    disk.fat_set(3, 7);
    disk.fat_set(7, 3);
    let root = fat32::mount(disk.clone()).unwrap();
    let file = root.lookup("Fragmented 😀 payload.txt").unwrap();
    assert_eq!(file.read(0, &mut [0u8; 1536]), Err(vfs::VfsError::IoError));

    let bad = MemDisk::fixture();
    bad.fat_set(3, 0x0fff_fff7);
    let root = fat32::mount(bad.clone()).unwrap();
    let file = root.lookup("Fragmented 😀 payload.txt").unwrap();
    assert_eq!(file.read(0, &mut [0u8; 1536]), Err(vfs::VfsError::IoError));
    assert_eq!(bad.writes.load(Ordering::Acquire), 0);
}

#[test]
fn dead_device_fails_probe_mount_and_existing_nodes() {
    let disk = MemDisk::fixture();
    disk.set_dead();
    assert!(!fat32::probe(disk.as_ref()));
    assert!(matches!(
        fat32::mount(disk.clone()),
        Err(fs::FsError::IoError)
    ));

    let live = MemDisk::fixture();
    let root = fat32::mount(live.clone()).unwrap();
    let file = root.lookup("Fragmented 😀 payload.txt").unwrap();
    live.set_dead();
    assert_eq!(file.read(0, &mut [0u8; 1]), Err(vfs::VfsError::IoError));
}

#[test]
fn active_fat_and_volume_bounds_are_respected() {
    let active = MemDisk::fixture();
    active.fat_set_copy(0, 2, 0x0fff_fff7);
    let mut boot = [0u8; SECTOR];
    boot.copy_from_slice(&active.bytes.lock().unwrap()[..SECTOR]);
    boot[40..42].copy_from_slice(&0x0081u16.to_le_bytes());
    active.write_at(0, &boot);
    assert!(fat32::probe(active.as_ref()));
    assert!(fat32::mount(active).is_ok());

    let oversized = MemDisk::fixture();
    let mut boot = [0u8; SECTOR];
    boot.copy_from_slice(&oversized.bytes.lock().unwrap()[..SECTOR]);
    boot[32..36].copy_from_slice(&(TOTAL_SECTORS + 1).to_le_bytes());
    oversized.write_at(0, &boot);
    assert!(!fat32::probe(oversized.as_ref()));
    assert_eq!(oversized.writes.load(Ordering::Acquire), 0);
}

#[test]
fn every_mutation_is_read_only() {
    let disk = MemDisk::fixture();
    let root = fat32::mount(disk.clone()).unwrap();
    assert_eq!(root.write(0, b"x"), Err(vfs::VfsError::ReadOnly));
    assert_eq!(root.truncate(0), Err(vfs::VfsError::ReadOnly));
    assert_eq!(root.set_mode(0o777), Err(vfs::VfsError::ReadOnly));
    assert_eq!(root.set_owner(1, 1), Err(vfs::VfsError::ReadOnly));
    assert!(matches!(root.create_dir("x"), Err(vfs::VfsError::ReadOnly)));
    assert!(matches!(
        root.create_file("x"),
        Err(vfs::VfsError::ReadOnly)
    ));
    assert!(matches!(
        root.create_symlink("x", b"target"),
        Err(vfs::VfsError::ReadOnly)
    ));
    assert!(matches!(
        root.link("x", &root),
        Err(vfs::VfsError::ReadOnly)
    ));
    assert_eq!(root.remove("x"), Err(vfs::VfsError::ReadOnly));
    assert_eq!(disk.writes.load(Ordering::Acquire), 0);
}
