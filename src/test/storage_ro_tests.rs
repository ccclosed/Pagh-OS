use crate::drivers::BlockDevice;
use crate::sync::spinlock::Spinlock;
use crate::vfs::VfsError;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};

const SECTOR_SIZE: usize = 512;
const TOTAL_SECTORS: u64 = 70_000;
const RESERVED_SECTORS: u16 = 32;
const FAT_SECTORS: u32 = 600;
const FAT_COPIES: u8 = 2;
const DATA_START: u64 = RESERVED_SECTORS as u64 + FAT_SECTORS as u64 * FAT_COPIES as u64;
const FILE_SIZE: usize = 700;

/// Only populated sectors consume memory; the FAT32-sized device itself is sparse.
struct SparseBlockDevice {
    sectors: Spinlock<BTreeMap<u64, [u8; SECTOR_SIZE]>>,
    write_attempts: AtomicU32,
}

impl SparseBlockDevice {
    fn fat32(bytes_per_sector: u16) -> Arc<Self> {
        let mut sectors = BTreeMap::new();

        let mut boot = [0u8; SECTOR_SIZE];
        boot[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        boot[3..11].copy_from_slice(b"PAGHRO  ");
        put_u16(&mut boot, 11, bytes_per_sector);
        boot[13] = 1; // one sector per cluster
        put_u16(&mut boot, 14, RESERVED_SECTORS);
        boot[16] = FAT_COPIES;
        put_u16(&mut boot, 17, 0); // FAT32 has no fixed root-entry table
        put_u16(&mut boot, 19, 0); // use the 32-bit total-sector field
        boot[21] = 0xF8;
        put_u16(&mut boot, 22, 0); // use the 32-bit FAT-size field
        put_u16(&mut boot, 24, 63);
        put_u16(&mut boot, 26, 255);
        put_u32(&mut boot, 32, TOTAL_SECTORS as u32);
        put_u32(&mut boot, 36, FAT_SECTORS);
        put_u32(&mut boot, 44, 2); // root directory cluster
        put_u16(&mut boot, 48, 1); // FSInfo sector
        put_u16(&mut boot, 50, 6); // backup boot sector
        boot[64] = 0x80;
        boot[66] = 0x29;
        boot[71..82].copy_from_slice(b"PAGH TEST  ");
        boot[82..90].copy_from_slice(b"FAT32   ");
        boot[510..512].copy_from_slice(&[0x55, 0xAA]);
        sectors.insert(0, boot);
        sectors.insert(6, boot);

        let mut fsinfo = [0u8; SECTOR_SIZE];
        put_u32(&mut fsinfo, 0, 0x4161_5252);
        put_u32(&mut fsinfo, 484, 0x6141_7272);
        put_u32(&mut fsinfo, 508, 0xAA55_0000);
        sectors.insert(1, fsinfo);
        sectors.insert(7, fsinfo);

        let mut fat = [0u8; SECTOR_SIZE];
        put_u32(&mut fat, 0, 0x0FFF_FFF8);
        put_u32(&mut fat, 4, 0x0FFF_FFFF);
        put_u32(&mut fat, 8, 0x0FFF_FFFF); // root cluster 2 ends
        put_u32(&mut fat, 12, 5); // file cluster 3 continues at cluster 5
        put_u32(&mut fat, 20, 0x0FFF_FFFF); // file cluster 5 ends
        sectors.insert(RESERVED_SECTORS as u64, fat);
        sectors.insert(RESERVED_SECTORS as u64 + FAT_SECTORS as u64, fat);

        let mut root = [0u8; SECTOR_SIZE];
        root[0..11].copy_from_slice(b"FRAG    TXT");
        root[11] = 0x20; // regular file
        put_u16(&mut root, 20, 0); // high cluster word
        put_u16(&mut root, 26, 3); // first cluster
        put_u32(&mut root, 28, FILE_SIZE as u32);
        sectors.insert(DATA_START, root);

        let mut first = [0u8; SECTOR_SIZE];
        first.fill(b'A');
        sectors.insert(DATA_START + 1, first); // cluster 3

        let mut second = [0u8; SECTOR_SIZE];
        second[..FILE_SIZE - SECTOR_SIZE].fill(b'B');
        sectors.insert(DATA_START + 3, second); // cluster 5; cluster 4 is a gap

        Arc::new(Self {
            sectors: Spinlock::new(sectors),
            write_attempts: AtomicU32::new(0),
        })
    }

    fn write_attempts(&self) -> u32 {
        self.write_attempts.load(Ordering::Relaxed)
    }
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

impl BlockDevice for SparseBlockDevice {
    fn name(&self) -> &str {
        "sparse-fat32-ro"
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
        if buf.is_empty() || buf.len() % SECTOR_SIZE != 0 {
            return Err(());
        }
        let count = (buf.len() / SECTOR_SIZE) as u64;
        if block
            .checked_add(count)
            .filter(|end| *end <= TOTAL_SECTORS)
            .is_none()
        {
            return Err(());
        }

        let sectors = self.sectors.lock();
        for (index, output) in buf.chunks_exact_mut(SECTOR_SIZE).enumerate() {
            match sectors.get(&(block + index as u64)) {
                Some(sector) => output.copy_from_slice(sector),
                None => output.fill(0),
            }
        }
        Ok(buf.len())
    }

    fn write_block(&self, _block: u64, _buf: &[u8]) -> Result<usize, ()> {
        self.write_attempts.fetch_add(1, Ordering::Relaxed);
        Err(())
    }

    fn sector_count(&self) -> u64 {
        TOTAL_SECTORS
    }
}

pub fn fat32_fragmented_short_name_is_read_only() {
    let device = SparseBlockDevice::fat32(512);
    let block_device: Arc<dyn BlockDevice> = device.clone();
    assert_kernel!(
        crate::fs::fat32::probe(&*block_device),
        "FAT32 probe recognizes the sparse test volume"
    );

    let root = match crate::fs::fat32::mount(block_device) {
        Ok(root) => Some(root),
        Err(_) => {
            assert_kernel!(false, "FAT32 mount accepts valid sparse geometry");
            None
        }
    };

    if let Some(root) = root {
        assert_kernel!(root.is_read_only(), "FAT32 root reports read-only");
        assert_eq_kernel!(
            root.fs_magic(),
            Some(0x4D44),
            "FAT32 root reports the MSDOS filesystem magic"
        );
        assert_kernel!(
            root.readdir()
                .map(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry.name().eq_ignore_ascii_case("FRAG.TXT"))
                })
                .unwrap_or(false),
            "FAT32 readdir exposes the short-name file"
        );

        let file = match root.lookup("FRAG.TXT") {
            Ok(file) => Some(file),
            Err(_) => {
                assert_kernel!(false, "FAT32 lookup finds the 8.3 short name");
                None
            }
        };

        if let Some(file) = file {
            assert_kernel!(!file.is_directory(), "short-name entry is a regular file");
            assert_kernel!(file.is_read_only(), "FAT32 file reports read-only");
            assert_eq_kernel!(
                file.fs_magic(),
                Some(0x4D44),
                "FAT32 file preserves filesystem magic"
            );
            assert_eq_kernel!(file.size(), FILE_SIZE as u64, "FAT32 file size is visible");

            let mut contents = [0u8; FILE_SIZE];
            let bytes_read = file.read(0, &mut contents);
            assert_eq_kernel!(bytes_read, Ok(FILE_SIZE), "FAT32 reads the whole file");
            assert_kernel!(
                contents[..SECTOR_SIZE].iter().all(|byte| *byte == b'A'),
                "first file cluster has the expected bytes"
            );
            assert_kernel!(
                contents[SECTOR_SIZE..].iter().all(|byte| *byte == b'B'),
                "read follows the fragmented FAT chain to cluster 5"
            );

            let mut crossing = [0u8; 200];
            let crossing_read = file.read(500, &mut crossing);
            assert_eq_kernel!(
                crossing_read,
                Ok(crossing.len()),
                "FAT32 read crosses the fragmented cluster boundary"
            );
            assert_kernel!(
                crossing[..12].iter().all(|byte| *byte == b'A')
                    && crossing[12..].iter().all(|byte| *byte == b'B'),
                "cross-boundary read joins cluster 3 to non-adjacent cluster 5"
            );
            assert_eq_kernel!(
                file.read(FILE_SIZE as u64, &mut crossing),
                Ok(0),
                "FAT32 read at EOF returns zero bytes"
            );

            assert_eq_kernel!(
                file.write(0, b"X"),
                Err(VfsError::ReadOnly),
                "FAT32 file write returns ReadOnly"
            );
            assert_eq_kernel!(
                file.truncate(0),
                Err(VfsError::ReadOnly),
                "FAT32 file truncate returns ReadOnly"
            );
            assert_eq_kernel!(
                file.set_mode(0o600),
                Err(VfsError::ReadOnly),
                "FAT32 chmod returns ReadOnly"
            );
            assert_eq_kernel!(
                file.set_owner(1, 1),
                Err(VfsError::ReadOnly),
                "FAT32 chown returns ReadOnly"
            );
            assert_kernel!(
                matches!(root.link("LINK.TXT", &file), Err(VfsError::ReadOnly)),
                "FAT32 hardlink returns ReadOnly"
            );
        }

        assert_kernel!(
            matches!(root.create_file("NEW.TXT"), Err(VfsError::ReadOnly)),
            "FAT32 file creation returns ReadOnly"
        );
        assert_kernel!(
            matches!(root.create_dir("NEW"), Err(VfsError::ReadOnly)),
            "FAT32 directory creation returns ReadOnly"
        );
        assert_kernel!(
            matches!(
                root.create_symlink("LINK", b"FRAG.TXT"),
                Err(VfsError::ReadOnly)
            ),
            "FAT32 symlink creation returns ReadOnly"
        );
        assert_eq_kernel!(
            root.remove("FRAG.TXT"),
            Err(VfsError::ReadOnly),
            "FAT32 directory removal returns ReadOnly"
        );
    }

    assert_eq_kernel!(
        device.write_attempts(),
        0,
        "FAT32 mount, reads and rejected mutations make no block write attempts"
    );
}

pub fn boot_choice_marker_refuses_fat32_without_writing() {
    let device = SparseBlockDevice::fat32(512);
    let block_device: Arc<dyn BlockDevice> = device.clone();
    assert_kernel!(
        !crate::boot_menu::record_choice(&*block_device, crate::fs::mount_choice::Action::Mount,),
        "boot choice marker rejects a FAT32 volume"
    );
    assert_eq_kernel!(
        device.write_attempts(),
        0,
        "rejected FAT32 boot choice makes no block write attempts"
    );
}

pub fn malformed_fat32_geometry_is_rejected_without_writes() {
    let device = SparseBlockDevice::fat32(0);
    let block_device: Arc<dyn BlockDevice> = device.clone();
    assert_kernel!(
        !crate::fs::fat32::probe(&*block_device),
        "FAT32 probe rejects a zero bytes-per-sector field"
    );
    assert_kernel!(
        crate::fs::fat32::mount(block_device).is_err(),
        "FAT32 mount rejects a zero bytes-per-sector field"
    );
    assert_eq_kernel!(
        device.write_attempts(),
        0,
        "malformed FAT32 geometry is rejected without block writes"
    );
}
