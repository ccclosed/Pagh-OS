//! ext2-совместимая ФС (чтение + запись) с журналом write-ahead-log.
//! Операции над inode и метаданными тома. Формат диска описан в `structs`.

#![allow(dead_code)]

pub mod alloc;
pub mod bounds;
pub mod dir;
mod directory;
mod file;
pub mod inode;
mod nodes;
mod runs;
mod shared;
pub mod structs;
pub mod symlink;
mod transaction;
mod volume;

use transaction::Tx;

use ::alloc::collections::BTreeMap;
use ::alloc::string::String;
use ::alloc::sync::Arc;
use ::alloc::vec;
use ::alloc::vec::Vec;

use crate::drivers::BlockDevice;
use crate::fs::journal::{Journal, JournalArea};
use crate::fs::FsError;
use crate::sync::spinlock::Spinlock;
use crate::vfs::notify;
use crate::vfs::{FileTimes, FsStat, VfsError, VfsNode, VfsResult};
use spin::Mutex;
use structs::{
    inode_size, read_struct, read_u32, write_struct, write_u32, Ext2GroupDesc, Ext2Inode,
    Ext2SuperBlock, BS, EXT2_FIRST_INO, EXT2_MAGIC, EXT2_ROOT_INO, INODE_SIZE, PTRS_PER_BLOCK,
    SECTORS_PER_BLOCK, S_IFDIR, S_IFLNK, S_IFREG,
};

use symlink::{SymlinkLayout, TargetShape, UnlinkAction};

// ─── константы раскладки формата ────────────────────────────────────────────

/// Блоки кольцевого лога WAL (без суперблока журнала).
const FMT_LOG_BLOCKS: u64 = 64;

const SUPERBLOCK_OFFSET: usize = 1024;

// ─── Ext2Fs ──────────────────────────────────────────────────────────────────

type ImageCache = ::alloc::collections::VecDeque<(u32, u32, Arc<crate::vfs::image::ImageBytes>)>;

/// Только завершённые чтения одного маунта. Чётная эпоха разрешает публикацию;
/// нечётная охватывает весь commit, в том числе выход по ошибке записи.
#[derive(Default)]
struct MetadataCache {
    epoch: u64,
    inodes: BTreeMap<u32, Ext2Inode>,
    names: BTreeMap<(u32, String), Option<u32>>,
}
impl MetadataCache {
    fn accepts(&self, epoch: u64) -> bool {
        epoch % 2 == 0 && epoch == self.epoch
    }
}

struct Ext2Inner {
    sb: Ext2SuperBlock,
    // Полная таблица групповых дескрипторов (по записи на группу).
    gds: Vec<Ext2GroupDesc>,
}

/// Смонтированная ФС ext2 над `BlockDevice`, с журналом WAL.
pub struct Ext2Fs {
    dev: Arc<dyn BlockDevice>,
    inner: Spinlock<Ext2Inner>,
    // Только process context (также boot до sti), никогда IRQ. Эти mutex
    // сохраняют IF на всём I/O; inner маскирует IF лишь на снимок/публикацию.
    // Порядок: tx_lock -> inner; отпустить inner -> journal; отпустить
    // journal -> inner. Ни один из внутренних локов не захватывает tx_lock.
    journal: Mutex<Journal>,
    /// Сериализует мутирующие транзакции от снимка `sb`/`gds` до публикации.
    // Снимки принадлежат конкретному маунту; tx_lock сериализует чтение,
    // pin_page и инвалидирование до первой записи данных (включая ошибки WAL).
    tx_lock: Mutex<ImageCache>,
    shared: Spinlock<shared::Cache>,
    metadata: Spinlock<MetadataCache>,
}

/// Observe the real IF while the long locks are held, including error exits.
/// Boot callers may enter with IF clear; this probe never changes their IF.
#[cfg(feature = "lx_selftest")]
struct Ext2IfProbe {
    section: &'static str,
    bit: u8,
    expected_if: bool,
    entry_if: bool,
    entry_ticks: u64,
    if_failure_reported: bool,
}

#[cfg(feature = "lx_selftest")]
impl Ext2IfProbe {
    fn new(section: &'static str, bit: u8) -> Self {
        let expected_if = crate::arch::cpu::interrupts_enabled();
        Self {
            section,
            bit,
            expected_if,
            entry_if: expected_if,
            entry_ticks: 0,
            if_failure_reported: false,
        }
    }

    fn acquired(&mut self) {
        self.entry_if = crate::arch::cpu::interrupts_enabled();
        self.entry_ticks = crate::task::scheduler::ticks();
        self.check_if();
    }

    fn check_if(&mut self) {
        if self.expected_if && !self.if_failure_reported && !crate::arch::cpu::interrupts_enabled()
        {
            self.if_failure_reported = true;
            // local-mirror already rejects this harness failure marker. A
            // later apt_e2e PASS must not hide an IF-masking ext2 regression.
            crate::error!(
                "LXSELFTEST apt_e2e FAIL ext2_irq section={} if=false ticks={} entry_ticks={}",
                self.section,
                crate::task::scheduler::ticks(),
                self.entry_ticks
            );
        }
    }
}

#[cfg(feature = "lx_selftest")]
impl Drop for Ext2IfProbe {
    fn drop(&mut self) {
        self.check_if();
        if !self.expected_if {
            return;
        }
        let enabled = crate::arch::cpu::interrupts_enabled();
        let ticks = crate::task::scheduler::ticks();
        let advanced = ticks.wrapping_sub(self.entry_ticks) != 0;
        // Log the first sample and the first actual tick progress per section.
        // Logging every Tx would feed the on-disk log flusher indefinitely.
        use core::sync::atomic::{AtomicU8, Ordering};
        static REPORTED: AtomicU8 = AtomicU8::new(0);
        let bits = self.bit | if advanced { self.bit << 2 } else { 0 };
        let previous = REPORTED.fetch_or(bits, Ordering::Relaxed);
        if bits & !previous != 0 || !enabled {
            crate::info!(
                "EXT2_IF_CHECK section={} entry_if={} if={} entry_ticks={} ticks={} ticks_advanced={}",
                self.section,
                self.entry_if,
                enabled,
                self.entry_ticks,
                ticks,
                advanced
            );
        }
    }
}

/// Находит inode `ino` в inode-таблице его группы.
fn inode_location(
    sb: &Ext2SuperBlock,
    gds: &[Ext2GroupDesc],
    ino: u32,
) -> Result<(u64, usize), FsError> {
    if ino == 0 || ino > sb.s_inodes_count {
        return Err(FsError::Corrupt);
    }
    let index = (ino - 1) as u64;
    let ipg = sb.s_inodes_per_group.max(1) as u64;
    let group = (index / ipg) as usize;
    if group >= gds.len() {
        return Err(FsError::Corrupt);
    }
    let within = index % ipg;
    let isz = inode_size(sb);
    let ipb = (BS / isz) as u64;
    let block = gds[group].bg_inode_table as u64 + within / ipb;
    let off = (within % ipb) as usize * isz;
    Ok((block, off))
}

impl Ext2Fs {
    /// Читаем серию полных блоков прямо в буфер вызывающего. Проверяем и
    /// косвенные указатели, и весь диапазон данных до обращения к устройству.
    fn read_blocks_into(&self, first: u32, buf: &mut [u8]) -> Result<(), FsError> {
        let start = u64::from(first);
        if first == 0
            || buf.len() % BS != 0
            || start + (buf.len() / BS) as u64 > self.total_blocks()
        {
            return Err(FsError::Corrupt);
        }
        self.dev
            .read_exact(start * SECTORS_PER_BLOCK, buf)
            .map_err(|_| FsError::IoError)
    }

    // ── низкоуровневый I/O (блоки ФС 4096 байт через секторы 512) ──

    pub fn read_fs_block(&self, block: u64) -> Result<Vec<u8>, FsError> {
        let mut buf = vec![0u8; BS];
        self.dev
            .read_block(block * SECTORS_PER_BLOCK, &mut buf)
            .map(|_| ())
            .map_err(|_| FsError::IoError)?;
        Ok(buf)
    }

    fn write_fs_block_direct(
        dev: &dyn BlockDevice,
        block: u64,
        data: &[u8],
    ) -> Result<(), FsError> {
        debug_assert!(data.len() == BS);
        dev.write_block(block * SECTORS_PER_BLOCK, data)
            .map(|_| ())
            .map_err(|_| FsError::IoError)
    }

    pub fn read_inode(&self, ino: u32) -> Result<Ext2Inode, FsError> {
        let epoch = {
            let cache = self.metadata.lock();
            if let Some(inode) = cache.inodes.get(&ino) {
                return Ok(*inode);
            }
            cache.epoch
        };
        let (block, off) = {
            let inner = self.inner.lock();
            inode_location(&inner.sb, &inner.gds, ino)?
        };
        let buf = self.read_fs_block(block)?;
        // SAFETY: inode_location проверил слот внутри прочитанного блока.
        let inode = unsafe { read_struct::<Ext2Inode>(&buf[off..]) };
        let mut cache = self.metadata.lock();
        if cache.accepts(epoch) {
            if cache.inodes.len() >= 1024 {
                cache.inodes.pop_first();
            }
            cache.inodes.insert(ino, inode);
        }
        Ok(inode)
    }

    /// Гостевая регрессия: `lxrun` прервал писателя, удерживающего tx_lock.
    pub(crate) fn test_busy_snapshot(&self, node: &dyn VfsNode, size: usize) -> bool {
        let _writer = self.tx_lock.lock();
        crate::arch::cpu::without_interrupts(|| node.image_snapshot(size).is_ok())
    }

    pub fn superblock(&self) -> Ext2SuperBlock {
        self.inner.lock().sb
    }

    /// Объявленное число блоков ФС (`s_blocks_count`): жёсткая верхняя граница
    fn total_blocks(&self) -> u64 {
        self.superblock().s_blocks_count as u64
    }

    /// Проверенное число блоков **каталога**.
    fn dir_blocks(&self, inode: &Ext2Inode) -> Result<u64, FsError> {
        bounds::dir_blocks(inode.i_size, self.total_blocks()).map_err(|_| FsError::Corrupt)
    }

    pub fn group_desc(&self) -> Ext2GroupDesc {
        self.inner.lock().gds[0]
    }

    fn journal_area(sb: &Ext2SuperBlock) -> JournalArea {
        JournalArea {
            super_block: sb.s_blocks_count as u64,
            log_blocks: FMT_LOG_BLOCKS,
            fs_blocks: sb.s_blocks_count as u64,
        }
    }
}

impl Ext2Fs {
    /// Flush — no-op: каждая мутация уже прочно зажурналирована и
    pub fn sync(&self) {}

    /// Биты прав `ino` (`i_mode & 0o7777`) либо `fallback`, если inode не
    pub fn node_mode(&self, ino: u32, fallback: u32) -> u32 {
        match self.read_inode(ino) {
            Ok(inode) => (inode.i_mode as u32) & 0o7777,
            Err(_) => fallback,
        }
    }

    /// `(i_uid, i_gid)` для `ino`, `(0, 0)`, если inode не читается (писатель
    pub fn node_owner(&self, ino: u32) -> (u32, u32) {
        match self.read_inode(ino) {
            Ok(inode) => (inode.i_uid as u32, inode.i_gid as u32),
            Err(_) => (0, 0),
        }
    }

    fn node_times(&self, ino: u32, generation: u32) -> Option<FileTimes> {
        let inode = self.read_inode(ino).ok()?;
        if inode.i_generation != generation || inode.i_links_count == 0 {
            return None;
        }
        Some(FileTimes {
            atime: inode.i_atime as i32 as i64,
            mtime: inode.i_mtime as i32 as i64,
            ctime: inode.i_ctime as i32 as i64,
        })
    }

    fn set_inode_times(
        &self,
        ino: u32,
        generation: u32,
        atime: Option<i64>,
        mtime: Option<i64>,
        ctime: i64,
    ) -> VfsResult<()> {
        let mut tx = Tx::new(self);
        let mut inode = tx.read_inode(ino).map_err(fs_to_vfs)?;
        // Этот ext2 освобождает inode при последнем unlink, даже если fd ещё
        // открыт. Старый дескриптор не должен менять повторно выделенный inode.
        if inode.i_generation != generation || inode.i_links_count == 0 {
            return Err(VfsError::NotFound);
        }
        let disk_seconds = |sec: i64| sec.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32;
        if let Some(atime) = atime {
            inode.i_atime = disk_seconds(atime);
        }
        if let Some(mtime) = mtime {
            inode.i_mtime = disk_seconds(mtime);
        }
        inode.i_ctime = disk_seconds(ctime);
        tx.write_inode(ino, &inode).map_err(fs_to_vfs)?;
        tx.commit().map_err(fs_to_vfs)
    }

    /// Пишет биты прав `ino` через журнал, сохраняя типовые биты inode. Одна
    pub fn set_inode_mode(&self, ino: u32, mode: u32) -> Result<(), FsError> {
        let mut tx = Tx::new(self);
        let mut inode = tx.read_inode(ino)?;
        inode.i_mode = (inode.i_mode & 0xF000) | ((mode as u16) & 0o7777);
        tx.write_inode(ino, &inode)?;
        tx.commit()
    }

    /// Пишет `i_uid`/`i_gid` для `ino` через журнал. ext2 хранит оба как `u16`;
    pub fn set_inode_owner(&self, ino: u32, uid: u16, gid: u16) -> Result<(), FsError> {
        let mut tx = Tx::new(self);
        let mut inode = tx.read_inode(ino)?;
        inode.i_uid = uid;
        inode.i_gid = gid;
        tx.write_inode(ino, &inode)?;
        tx.commit()
    }
}

fn fs_to_vfs(e: FsError) -> VfsError {
    match e {
        FsError::NotFound => VfsError::NotFound,
        FsError::AlreadyExists => VfsError::AlreadyExists,
        FsError::NameTooLong => VfsError::InvalidArgument,
        FsError::FileTooBig => VfsError::InvalidArgument,
        FsError::OutOfSpace => VfsError::IoError,
        _ => VfsError::IoError,
    }
}
