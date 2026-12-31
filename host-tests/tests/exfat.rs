extern crate alloc;

use alloc::sync::Arc;
use std::sync::Mutex;

mod drivers {
    pub trait BlockDevice: Send + Sync {
        fn name(&self) -> &str;
        fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()>;
        fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()>;
        fn sector_count(&self) -> u64;
    }
}

mod fs {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FsError {
        BadSuperBlock,
        BadJournal,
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
        use super::super::drivers::BlockDevice;
        use super::FsError;

        pub fn read_bytes(
            dev: &dyn BlockDevice,
            offset: u64,
            dst: &mut [u8],
        ) -> Result<(), FsError> {
            let mut position = offset;
            let mut copied = 0usize;
            while copied < dst.len() {
                let sector = position / 512;
                let within = (position % 512) as usize;
                let mut block = [0u8; 512];
                dev.read_block(sector, &mut block)
                    .map_err(|_| FsError::IoError)?;
                let count = core::cmp::min(dst.len() - copied, 512 - within);
                dst[copied..copied + count].copy_from_slice(&block[within..within + count]);
                copied += count;
                position += count as u64;
            }
            Ok(())
        }
    }
}

mod vfs {
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum VfsError {
        NotFound,
        NotSupported,
        InvalidArgument,
        IoError,
        NoSpace,
        AlreadyExists,
        ReadOnly,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FsStat {
        pub block_size: u64,
        pub blocks_total: u64,
        pub blocks_free: u64,
        pub inodes_total: u64,
        pub inodes_free: u64,
    }

    pub type VfsResult<T> = Result<T, VfsError>;

    pub trait VfsNode: Send + Sync {
        fn name(&self) -> &str;
        fn is_directory(&self) -> bool;
        fn fs_stat(&self) -> Option<FsStat>;
        fn read(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize>;
        fn write(&self, offset: u64, buf: &[u8]) -> VfsResult<usize>;
        fn truncate(&self, size: u64) -> VfsResult<()>;
        fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>>;
        fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>>;
        fn size(&self) -> u64;
        fn fs_ino(&self) -> u64;
        fn mode(&self) -> u32;
        fn set_mode(&self, mode: u32) -> VfsResult<()>;
        fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()>;
        fn create_symlink(&self, name: &str, target: &[u8]) -> VfsResult<Arc<dyn VfsNode>>;
        fn link(&self, name: &str, target: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>>;
        fn create_dir(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>>;
        fn create_file(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>>;
        fn remove(&self, name: &str) -> VfsResult<()>;
        fn is_read_only(&self) -> bool;
        fn fs_magic(&self) -> Option<i64>;
    }
}

#[path = "../../src/fs/readonly.rs"]
mod readonly;

#[path = "../../src/fs/exfat/mod.rs"]
mod exfat;

struct MemDisk {
    bytes: Mutex<Vec<u8>>,
}

impl MemDisk {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Mutex::new(bytes),
        }
    }

    fn corrupt(&self, offset: usize, value: u8) {
        self.bytes.lock().unwrap()[offset] = value;
    }
}

impl drivers::BlockDevice for MemDisk {
    fn name(&self) -> &str {
        "test-exfat"
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
        let start = usize::try_from(block)
            .ok()
            .and_then(|n| n.checked_mul(512))
            .ok_or(())?;
        let end = start.checked_add(buf.len()).ok_or(())?;
        let bytes = self.bytes.lock().unwrap();
        let source = bytes.get(start..end).ok_or(())?;
        buf.copy_from_slice(source);
        Ok(buf.len())
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()> {
        let start = usize::try_from(block)
            .ok()
            .and_then(|n| n.checked_mul(512))
            .ok_or(())?;
        let end = start.checked_add(buf.len()).ok_or(())?;
        let mut bytes = self.bytes.lock().unwrap();
        let target = bytes.get_mut(start..end).ok_or(())?;
        target.copy_from_slice(buf);
        Ok(buf.len())
    }

    fn sector_count(&self) -> u64 {
        (self.bytes.lock().unwrap().len() / 512) as u64
    }
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().enumerate().fold(0u32, |sum, (index, byte)| {
        if index == 106 || index == 107 || index == 112 {
            sum
        } else {
            sum.rotate_right(1).wrapping_add(*byte as u32)
        }
    })
}

fn set_fat(bytes: &mut [u8], cluster: u32, value: u32) {
    let offset = 24 * 512 + cluster as usize * 4;
    put_u32(bytes, offset, value);
}

fn cluster_offset(cluster: u32) -> usize {
    (25 * 512) + (cluster as usize - 2) * 65536
}

fn upcase_checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |sum, byte| {
        sum.rotate_right(1).wrapping_add(*byte as u32)
    })
}

fn upcase_codepoint(codepoint: u16) -> u16 {
    if (b'a' as u16..=b'z' as u16).contains(&codepoint) {
        codepoint - (b'a' as u16 - b'A' as u16)
    } else {
        codepoint
    }
}

fn name_hash(name: &[u16]) -> u16 {
    name.iter().fold(0u16, |sum, unit| {
        let upper = upcase_codepoint(*unit);
        upper.to_le_bytes().iter().fold(sum, |value, byte| {
            value.rotate_right(1).wrapping_add(*byte as u16)
        })
    })
}

fn file_set_checksum(primary: &[u8; 32], secondary: &[[u8; 32]]) -> u16 {
    let sum = primary.iter().enumerate().fold(0u16, |sum, (index, byte)| {
        if index == 2 || index == 3 {
            sum
        } else {
            sum.rotate_right(1).wrapping_add(*byte as u16)
        }
    });
    secondary.iter().fold(sum, |sum, entry| {
        entry.iter().fold(sum, |value, byte| {
            value.rotate_right(1).wrapping_add(*byte as u16)
        })
    })
}

fn image() -> Vec<u8> {
    let volume_length = 1305usize;
    let mut image = vec![0u8; volume_length * 512];
    let mut boot = vec![0u8; 12 * 512];
    boot[0] = 0xeb;
    boot[3..11].copy_from_slice(b"EXFAT   ");
    put_u64(&mut boot, 72, volume_length as u64);
    put_u32(&mut boot, 80, 24);
    put_u32(&mut boot, 84, 1);
    put_u32(&mut boot, 88, 25);
    put_u32(&mut boot, 92, 10);
    put_u32(&mut boot, 96, 2);
    put_u32(&mut boot, 100, 0x1234_5678);
    put_u16(&mut boot, 104, 0x0100);
    put_u16(&mut boot, 106, 0);
    boot[108] = 9;
    boot[109] = 7;
    boot[110] = 1;
    boot[111] = 0x80;
    boot[112] = 0;
    put_u16(&mut boot, 510, 0xaa55);
    for sector in 1..=8 {
        put_u16(&mut boot, sector * 512 + 510, 0xaa55);
    }
    let boot_sum = checksum(&boot[..11 * 512]);
    for offset in (11 * 512..12 * 512).step_by(4) {
        put_u32(&mut boot, offset, boot_sum);
    }
    image[..12 * 512].copy_from_slice(&boot);
    image[12 * 512..24 * 512].copy_from_slice(&boot);

    for cluster in 2..=6 {
        set_fat(&mut image, cluster, 0xffff_ffff);
    }
    set_fat(&mut image, 4, 5);

    let bitmap = cluster_offset(3);
    image[bitmap] = 0x1f;

    let upcase = cluster_offset(4);
    let mut upcase_bytes = vec![0u8; 131072];
    for codepoint in 0..=u16::MAX {
        put_u16(
            &mut upcase_bytes,
            codepoint as usize * 2,
            upcase_codepoint(codepoint),
        );
    }
    image[upcase..upcase + upcase_bytes.len()].copy_from_slice(&upcase_bytes);

    let root = cluster_offset(2);
    let mut bitmap_entry = [0u8; 32];
    bitmap_entry[0] = 0x81;
    put_u32(&mut bitmap_entry, 20, 3);
    put_u64(&mut bitmap_entry, 24, 2);
    image[root..root + 32].copy_from_slice(&bitmap_entry);

    let mut upcase_entry = [0u8; 32];
    upcase_entry[0] = 0x82;
    put_u32(&mut upcase_entry, 4, upcase_checksum(&upcase_bytes));
    put_u32(&mut upcase_entry, 20, 4);
    put_u64(&mut upcase_entry, 24, upcase_bytes.len() as u64);
    image[root + 32..root + 64].copy_from_slice(&upcase_entry);

    let name: Vec<u16> = "Hello.txt".encode_utf16().collect();
    let mut primary = [0u8; 32];
    primary[0] = 0x85;
    primary[1] = 2;
    put_u16(&mut primary, 4, 0x20);
    let mut stream = [0u8; 32];
    stream[0] = 0xc0;
    stream[1] = 0x03;
    stream[3] = name.len() as u8;
    put_u16(&mut stream, 4, name_hash(&name));
    put_u64(&mut stream, 8, 3);
    put_u32(&mut stream, 20, 6);
    put_u64(&mut stream, 24, 5);
    let mut name_entry = [0u8; 32];
    name_entry[0] = 0xc1;
    for (index, unit) in name.iter().enumerate() {
        put_u16(&mut name_entry, 2 + index * 2, *unit);
    }
    let secondary = [stream, name_entry];
    let set_checksum = file_set_checksum(&primary, &secondary);
    put_u16(&mut primary, 2, set_checksum);
    image[root + 64..root + 96].copy_from_slice(&primary);
    image[root + 96..root + 128].copy_from_slice(&stream);
    image[root + 128..root + 160].copy_from_slice(&name_entry);
    image[cluster_offset(6)..cluster_offset(6) + 5].copy_from_slice(b"abcde");
    image
}

#[test]
fn probe_mount_lookup_read_and_read_only_mutations() {
    let device = Arc::new(MemDisk::new(image()));
    assert!(exfat::probe(&*device));
    let root = exfat::mount(device).expect("valid exFAT image");
    assert!(root.is_read_only());
    assert_eq!(root.fs_magic(), Some(0x2011_bab0));
    assert!(root.is_directory());

    assert_eq!(root.readdir().unwrap().len(), 1);
    let file = root.lookup("hello.TXT").expect("case-insensitive lookup");
    assert_eq!(file.name(), "Hello.txt");
    for query in ["HELLO.TXT", "hElLo.TxT"] {
        assert_eq!(root.lookup(query).unwrap().fs_ino(), file.fs_ino());
    }
    assert!(matches!(
        root.lookup("\u{ffff}"),
        Err(vfs::VfsError::NotFound)
    ));
    assert_eq!(file.fs_ino(), root.readdir().unwrap()[0].fs_ino());
    assert_eq!(file.size(), 5);
    let mut bytes = [0xff; 5];
    assert_eq!(file.read(0, &mut bytes), Ok(5));
    assert_eq!(&bytes, b"abc\0\0");
    let mut eof = [0xaa; 4];
    assert_eq!(file.read(5, &mut eof), Ok(0));
    assert_eq!(file.write(0, b"x"), Err(vfs::VfsError::ReadOnly));
    assert!(matches!(
        root.create_file("new"),
        Err(vfs::VfsError::ReadOnly)
    ));
    assert!(matches!(
        root.remove("Hello.txt"),
        Err(vfs::VfsError::ReadOnly)
    ));
}

#[test]
fn probe_rejects_boot_checksum_corruption() {
    let device = Arc::new(MemDisk::new(image()));
    let original = device.bytes.lock().unwrap()[200];
    device.corrupt(200, original ^ 1);
    assert!(!exfat::probe(&*device));
}

#[test]
fn mount_rejects_fat_cycle() {
    let mut bytes = image();
    set_fat(&mut bytes, 2, 2);
    let device = Arc::new(MemDisk::new(bytes));
    assert!(exfat::probe(&*device));
    assert!(exfat::mount(device).is_err());
}
