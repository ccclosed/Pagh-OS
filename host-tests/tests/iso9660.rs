extern crate alloc;

use alloc::vec::Vec;
use std::sync::Arc as StdArc;

pub mod drivers {
    pub trait BlockDevice: Send + Sync {
        fn name(&self) -> &str;
        fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()>;
        fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()>;
        fn sector_count(&self) -> u64;
    }
}

pub mod fs {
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
        use super::FsError;
        use crate::drivers::BlockDevice;

        pub fn read_bytes(
            dev: &dyn BlockDevice,
            offset: u64,
            dst: &mut [u8],
        ) -> Result<(), FsError> {
            let end = offset
                .checked_add(dst.len() as u64)
                .ok_or(FsError::Corrupt)?;
            if end
                > dev
                    .sector_count()
                    .checked_mul(512)
                    .ok_or(FsError::Corrupt)?
            {
                return Err(FsError::IoError);
            }
            let mut done = 0;
            let mut sector = [0u8; 512];
            while done < dst.len() {
                let at = offset + done as u64;
                dev.read_block(at / 512, &mut sector)
                    .map_err(|_| FsError::IoError)?;
                let inside = (at % 512) as usize;
                let n = core::cmp::min(512 - inside, dst.len() - done);
                dst[done..done + n].copy_from_slice(&sector[inside..inside + n]);
                done += n;
            }
            Ok(())
        }
    }
}

pub mod vfs {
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
        fn fs_stat(&self) -> Option<FsStat> {
            None
        }
        fn read(&self, _: u64, _: &mut [u8]) -> VfsResult<usize> {
            Err(VfsError::NotSupported)
        }
        fn write(&self, _: u64, _: &[u8]) -> VfsResult<usize> {
            Err(VfsError::NotSupported)
        }
        fn truncate(&self, _: u64) -> VfsResult<()> {
            Err(VfsError::NotSupported)
        }
        fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
            Err(VfsError::NotSupported)
        }
        fn lookup(&self, _: &str) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotFound)
        }
        fn size(&self) -> u64 {
            0
        }
        fn fs_ino(&self) -> u64 {
            0
        }
        fn mode(&self) -> u32 {
            if self.is_directory() {
                0o755
            } else {
                0o644
            }
        }
        fn owner(&self) -> (u32, u32) {
            (0, 0)
        }
        fn set_mode(&self, _: u32) -> VfsResult<()> {
            Err(VfsError::NotSupported)
        }
        fn set_owner(&self, _: u32, _: u32) -> VfsResult<()> {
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
        fn create_symlink(&self, _: &str, _: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn link(&self, _: &str, _: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn create_dir(&self, _: &str) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn create_file(&self, _: &str) -> VfsResult<Arc<dyn VfsNode>> {
            Err(VfsError::NotSupported)
        }
        fn remove(&self, _: &str) -> VfsResult<()> {
            Err(VfsError::NotSupported)
        }
        fn is_read_only(&self) -> bool {
            true
        }
        fn fs_magic(&self) -> Option<i64> {
            Some(0x9660)
        }
    }
}

#[path = "../../src/fs/readonly.rs"]
mod readonly;

#[path = "../../src/fs/iso9660/mod.rs"]
mod iso9660;

const BLOCK: usize = 2048;

struct MemDisk(Vec<u8>);

impl drivers::BlockDevice for MemDisk {
    fn name(&self) -> &str {
        "iso-test"
    }
    fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
        let start = usize::try_from(block)
            .map_err(|_| ())?
            .checked_mul(512)
            .ok_or(())?;
        let end = start.checked_add(buf.len()).ok_or(())?;
        let bytes = self.0.get(start..end).ok_or(())?;
        buf.copy_from_slice(bytes);
        Ok(buf.len())
    }
    fn write_block(&self, _: u64, _: &[u8]) -> Result<usize, ()> {
        Err(())
    }
    fn sector_count(&self) -> u64 {
        (self.0.len() / 512) as u64
    }
}

fn put16(dst: &mut [u8], value: u16) {
    dst[..2].copy_from_slice(&value.to_le_bytes());
    dst[2..4].copy_from_slice(&value.to_be_bytes());
}

fn put32(dst: &mut [u8], value: u32) {
    dst[..4].copy_from_slice(&value.to_le_bytes());
    dst[4..8].copy_from_slice(&value.to_be_bytes());
}

fn rr_entry(tag: &[u8; 2], body: &[u8]) -> Vec<u8> {
    let mut result = vec![tag[0], tag[1], (body.len() + 4) as u8, 1];
    result.extend_from_slice(body);
    result
}

fn px(mode: u32, links: u32, uid: u32, gid: u32, serial: u32) -> Vec<u8> {
    let mut body = Vec::new();
    for n in [mode, links, uid, gid, serial] {
        let mut b = [0u8; 8];
        put32(&mut b, n);
        body.extend_from_slice(&b);
    }
    rr_entry(b"PX", &body)
}

fn record(extent: u32, size: u32, flags: u8, id: &[u8], su: &[u8]) -> Vec<u8> {
    let pad = usize::from(id.len() % 2 == 0);
    let len = 33 + id.len() + pad + su.len();
    assert!(len <= 255);
    let mut r = vec![0u8; len];
    r[0] = len as u8;
    put32(&mut r[2..10], extent);
    put32(&mut r[10..18], size);
    r[18..25].copy_from_slice(&[126, 1, 1, 0, 0, 0, 0]);
    r[25] = flags;
    put16(&mut r[28..32], 1);
    r[32] = id.len() as u8;
    r[33..33 + id.len()].copy_from_slice(id);
    let su_at = 33 + id.len() + pad;
    r[su_at..].copy_from_slice(su);
    r
}

fn write_record(disk: &mut [u8], block: usize, offset: usize, record: &[u8]) {
    let start = block * BLOCK + offset;
    disk[start..start + record.len()].copy_from_slice(record);
}

fn descriptor(disk: &mut [u8], block: usize, kind: u8) -> &mut [u8] {
    let d = &mut disk[block * BLOCK..(block + 1) * BLOCK];
    d[0] = kind;
    d[1..6].copy_from_slice(b"CD001");
    d[6] = 1;
    d
}

fn base_disk(joliet: bool, rock_ridge: bool) -> Vec<u8> {
    let mut disk = vec![0u8; 64 * BLOCK];
    let root_len = 4096;
    {
        let pvd = descriptor(&mut disk, 16, 1);
        put32(&mut pvd[80..88], 64);
        put16(&mut pvd[120..124], 1);
        put16(&mut pvd[124..128], 1);
        put16(&mut pvd[128..132], BLOCK as u16);
        pvd[881] = 1;
        let root = record(20, root_len as u32, 2, &[0], &[]);
        pvd[156..156 + root.len()].copy_from_slice(&root);
    }
    if joliet {
        let svd = descriptor(&mut disk, 17, 2);
        svd[88..91].copy_from_slice(b"%/@");
        put32(&mut svd[80..88], 64);
        put16(&mut svd[120..124], 1);
        put16(&mut svd[124..128], 1);
        put16(&mut svd[128..132], BLOCK as u16);
        svd[881] = 1;
        let root = record(22, BLOCK as u32, 2, &[0], &[]);
        svd[156..156 + root.len()].copy_from_slice(&root);
        descriptor(&mut disk, 18, 255);
    } else {
        descriptor(&mut disk, 17, 255);
    }

    let mut dot_su = Vec::new();
    if rock_ridge {
        dot_su.extend_from_slice(&[b'S', b'P', 7, 1, 0xbe, 0xef, 0]);
        dot_su.extend_from_slice(&px(0o040755, 2, 0, 0, 1));
    }
    let dot = record(20, root_len as u32, 2, &[0], &dot_su);
    let parent = record(20, root_len as u32, 2, &[1], &[]);
    write_record(&mut disk, 20, 0, &dot);
    write_record(&mut disk, 20, dot.len(), &parent);

    if rock_ridge {
        let mut file_su = rr_entry(
            b"NM",
            &[0, b'n', b'o', b't', b'e', b's', b'.', b't', b'x', b't'],
        );
        file_su.extend_from_slice(&px(0o100640, 1, 1000, 20, 42));
        let file = record(24, 10, 0, b"NOTES.TXT;1", &file_su);
        write_record(&mut disk, 20, dot.len() + parent.len(), &file);

        let link_su = rr_entry(b"NM", &[0, b'a', b'l', b'i', b'a', b's']);
        let sl_body = vec![
            0, 0, 3, b'd', b'o', b'c', 0, 6, b'r', b'e', b'a', b'd', b'm', b'e',
        ];
        let mut sl = rr_entry(b"SL", &sl_body);
        sl.extend_from_slice(&px(0o120777, 1, 1000, 20, 43));
        let mut symlink_su = link_su;
        symlink_su.extend_from_slice(&sl);
        let symlink = record(25, 0, 0, b"ALIAS;1", &symlink_su);
        write_record(
            &mut disk,
            20,
            dot.len() + parent.len() + file.len(),
            &symlink,
        );

        // Filename continuation arrives via a bounded CE extent.
        let mut name_body = vec![1];
        name_body.extend_from_slice(b"long-");
        let mut continued_su = rr_entry(b"NM", &name_body);
        let continuation = rr_entry(b"NM", &[0, b'n', b'a', b'm', b'e']);
        let mut ce_body = [0u8; 24];
        put32(&mut ce_body[0..8], 30);
        put32(&mut ce_body[8..16], 0);
        put32(&mut ce_body[16..24], continuation.len() as u32);
        continued_su.extend_from_slice(&rr_entry(b"CE", &ce_body));
        continued_su.extend_from_slice(&px(0o100444, 1, 0, 0, 44));
        let continued = record(24, 10, 0, b"LONG;1", &continued_su);
        write_record(
            &mut disk,
            20,
            dot.len() + parent.len() + file.len() + symlink.len(),
            &continued,
        );
        disk[30 * BLOCK..30 * BLOCK + continuation.len()].copy_from_slice(&continuation);
    } else {
        let file = record(24, 10, 0, b"NOTES.TXT;1", &[]);
        write_record(&mut disk, 20, dot.len() + parent.len(), &file);
    }
    // Bytes after records are zero padding. Readdir must continue at block 21.
    let after_padding = record(24, 10, 0, b"LATER;1", &[]);
    write_record(&mut disk, 21, 0, &after_padding);
    let subdirectory = record(23, BLOCK as u32, 2, b"SUBDIR;1", &[]);
    write_record(&mut disk, 21, after_padding.len(), &subdirectory);

    let sub_dot = record(23, BLOCK as u32, 2, &[0], &[]);
    let sub_parent = record(20, root_len as u32, 2, &[1], &[]);
    let nested_file = record(24, 10, 0, b"INNER.TXT;1", &[]);
    write_record(&mut disk, 23, 0, &sub_dot);
    write_record(&mut disk, 23, sub_dot.len(), &sub_parent);
    write_record(
        &mut disk,
        23,
        sub_dot.len() + sub_parent.len(),
        &nested_file,
    );

    if joliet {
        let dot = record(22, BLOCK as u32, 2, &[0], &[]);
        let parent = record(22, BLOCK as u32, 2, &[1], &[]);
        write_record(&mut disk, 22, 0, &dot);
        write_record(&mut disk, 22, dot.len(), &parent);
        let mut id = Vec::new();
        for unit in "你好.txt;1".encode_utf16() {
            id.extend_from_slice(&unit.to_be_bytes());
        }
        let file = record(24, 10, 0, &id, &[]);
        write_record(&mut disk, 22, dot.len() + parent.len(), &file);
    }
    disk[24 * BLOCK..24 * BLOCK + 10].copy_from_slice(b"0123456789");
    disk
}

fn mount_disk(bytes: Vec<u8>) -> alloc::sync::Arc<dyn vfs::VfsNode> {
    let disk: StdArc<dyn drivers::BlockDevice> = StdArc::new(MemDisk(bytes));
    // All three APIs use `alloc::sync::Arc`; host std::sync::Arc is the same type.
    iso9660::mount(disk).expect("valid ISO fixture")
}

#[test]
fn pvd_tree_padding_reads_eof_and_read_only_mutations() {
    let root = mount_disk(base_disk(false, false));
    assert!(root.is_directory());
    assert!(root.is_read_only());
    assert_eq!(root.fs_magic(), Some(0x9660));
    assert_eq!(root.fs_stat().unwrap().block_size, 2048);
    let entries = root.readdir().unwrap();
    assert!(
        entries.iter().any(|entry| entry.name() == "LATER"),
        "{:?}",
        entries.iter().map(|n| n.name()).collect::<Vec<_>>()
    );
    let subdirectory = root.lookup("SUBDIR").unwrap();
    assert!(subdirectory.is_directory());
    let nested = subdirectory.lookup("INNER.TXT").unwrap();
    assert_eq!(nested.size(), 10);
    let mut nested_bytes = [0u8; 4];
    assert_eq!(nested.read(4, &mut nested_bytes).unwrap(), 4);
    assert_eq!(&nested_bytes, b"4567");
    let file = root.lookup("NOTES.TXT").unwrap();
    let same = root
        .readdir()
        .unwrap()
        .into_iter()
        .find(|n| n.name() == "NOTES.TXT")
        .unwrap();
    assert_eq!(file.fs_ino(), same.fs_ino());
    assert_eq!(file.size(), 10);
    let mut data = [0u8; 8];
    assert_eq!(file.read(3, &mut data).unwrap(), 7);
    assert_eq!(&data[..7], b"3456789");
    assert_eq!(file.read(10, &mut data).unwrap(), 0);
    assert_eq!(file.read(u64::MAX, &mut data).unwrap(), 0);
    assert_eq!(file.read(0, &mut []).unwrap(), 0);
    assert_eq!(file.write(0, b"x"), Err(vfs::VfsError::ReadOnly));
    assert_eq!(file.truncate(0), Err(vfs::VfsError::ReadOnly));
    assert_eq!(file.set_mode(0), Err(vfs::VfsError::ReadOnly));
    assert_eq!(file.set_owner(1, 1), Err(vfs::VfsError::ReadOnly));
    assert!(matches!(
        root.create_file("new"),
        Err(vfs::VfsError::ReadOnly)
    ));
    assert!(matches!(
        root.create_dir("new"),
        Err(vfs::VfsError::ReadOnly)
    ));
    assert_eq!(root.remove("new"), Err(vfs::VfsError::ReadOnly));
    assert!(matches!(
        root.create_symlink("new", b"target"),
        Err(vfs::VfsError::ReadOnly)
    ));
    assert!(matches!(
        root.link("new", &file),
        Err(vfs::VfsError::ReadOnly)
    ));
}

#[test]
fn joliet_decodes_ucs2be_and_prefers_the_supplementary_tree() {
    let disk = base_disk(true, false);
    let raw = MemDisk(disk);
    assert!(iso9660::probe(&raw));
    let root = iso9660::mount(StdArc::new(raw)).unwrap();
    let file = root.lookup("你好.txt").unwrap();
    assert_eq!(file.size(), 10);
    assert_eq!(file.read_link(), None);
    assert!(root.lookup("NOTES.TXT").is_err());
}

#[test]
fn rock_ridge_decodes_nm_sl_px_and_ce_in_real_directory_walk() {
    let root = mount_disk(base_disk(false, true));
    assert_eq!(root.name(), "/");
    assert_eq!(root.mode(), 0o755);
    let listing = root.readdir();
    assert!(listing.is_ok(), "readdir error: {:?}", listing.err());
    let file = root.lookup("notes.txt").unwrap();
    assert_eq!(file.mode(), 0o640);
    assert_eq!(file.owner(), (1000, 20));
    assert_eq!(file.nlink(), 1);
    assert_eq!(file.fs_ino(), (1u64 << 61) | 42);
    let alias = root.lookup("alias").unwrap();
    assert!(alias.is_symlink());
    assert_eq!(alias.read_link().as_deref(), Some("doc/readme"));
    assert_eq!(alias.mode(), 0o777);
    let continued = root.lookup("long-name").unwrap();
    assert_eq!(continued.fs_ino(), (1u64 << 61) | 44);
    let listed = root.readdir().unwrap();
    assert_eq!(
        listed
            .iter()
            .filter(|node| node.name() == "long-name")
            .count(),
        1
    );
}

#[test]
fn rock_ridge_continuation_outside_volume_is_rejected() {
    let mut disk = base_disk(false, true);
    let root = &disk[20 * BLOCK..21 * BLOCK];
    let id_at = root
        .windows(6)
        .position(|window| window == b"LONG;1")
        .unwrap();
    let record_at = id_at - 33;
    let ce_at = root[record_at..]
        .windows(2)
        .position(|window| window == b"CE")
        .unwrap()
        + record_at;
    let block_range = 20 * BLOCK + ce_at + 4..20 * BLOCK + ce_at + 12;
    put32(&mut disk[block_range], u32::MAX);
    let root = iso9660::mount(StdArc::new(MemDisk(disk))).unwrap();
    assert_eq!(root.readdir().err(), Some(vfs::VfsError::IoError));
}

#[test]
fn invalid_descriptor_and_directory_ranges_fail_closed() {
    let invalid = vec![0u8; 64 * BLOCK];
    assert!(!iso9660::probe(&MemDisk(invalid.clone())));
    assert!(iso9660::mount(StdArc::new(MemDisk(invalid))).is_err());

    let mut bad = base_disk(false, false);
    put32(&mut bad[16 * BLOCK + 80..16 * BLOCK + 88], u32::MAX);
    let disk = MemDisk(bad);
    assert!(!iso9660::probe(&disk));
    assert!(iso9660::mount(StdArc::new(disk)).is_err());
}

use alloc::vec;
