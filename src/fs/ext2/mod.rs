//! ext2-совместимая ФС (чтение + запись) с журналом write-ahead-log.
//! # Ссылки
//! [`Ext2File`]: `read` fast-ссылки истолковал бы текст цели как указатели на

#![allow(dead_code)]

pub mod alloc;
pub mod bounds;
pub mod dir;
pub mod inode;
mod runs;
mod shared;
pub mod structs;
/// Чистые правила раскладки симлинков и учёта хардлинков (host-тестируемо,
pub mod symlink;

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
use spin::{Mutex, MutexGuard};
use structs::JNL_MAGIC;

/// Features, которые реализует драйвер. Всё вне этих масок принадлежит
const FEATURE_INCOMPAT_SUPPORTED: u32 = 0x2; // FILETYPE
const FEATURE_RO_COMPAT_SUPPORTED: u32 = 0x1 | 0x2; // SPARSE_SUPER | LARGE_FILE
/// Compatible-фичи по определению игнорируемы, кроме одной: тому с
const FEATURE_COMPAT_UNSUPPORTED: u32 = 0x4; // HAS_JOURNAL

use structs::{
    inode_size, read_struct, read_u32, write_struct, write_u32, Ext2GroupDesc, Ext2Inode,
    Ext2SuperBlock, BS, EXT2_FIRST_INO, EXT2_MAGIC, EXT2_ROOT_INO, INODE_SIZE, PTRS_PER_BLOCK,
    SECTORS_PER_BLOCK, S_IFDIR, S_IFLNK, S_IFREG,
};

use symlink::{SymlinkLayout, TargetShape, UnlinkAction};

// ─── константы раскладки формата ────────────────────────────────────────────

/// Блоки кольцевого лога WAL (без суперблока журнала).
const FMT_LOG_BLOCKS: u64 = 64;

/// Блоки ФС, зарезервированные в конце устройства под журнал WAL: суперблок
const JOURNAL_RESERVE_BLOCKS: u64 = FMT_LOG_BLOCKS + 1;

/// Максимум блоков (и inode), которые описывает одна группа одним 4096-байтным
const MAX_GROUP_BLOCKS: u32 = (BS * 8) as u32;
const MAX_GROUP_INODES: u32 = (BS * 8) as u32;

/// Плотность inode: примерно один inode на столько байт ёмкости.
const BYTES_PER_INODE: u64 = 16 * 1024;

/// Нижняя граница числа inode, чтобы даже крошечная свежая ФС сохраняла
const MIN_INODES: u32 = 32;

const SUPERBLOCK_OFFSET: usize = 1024;

// ─── Ext2Fs ──────────────────────────────────────────────────────────────────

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
    tx_lock: Mutex<()>,
    shared: Spinlock<shared::Cache>,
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
        let (block, off) = {
            let inner = self.inner.lock();
            inode_location(&inner.sb, &inner.gds, ino)?
        };
        let buf = self.read_fs_block(block)?;
        Ok(unsafe { read_struct::<Ext2Inode>(&buf[off..]) })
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

// ─── контекст транзакции ────────────────────────────────────────────────────

/// Рабочий набор грязных блоков в памяти плюс рабочие `sb`/`gd`. На `commit`
struct Tx<'a> {
    fs: &'a Ext2Fs,
    // Fields drop in declaration order: sample IF before releasing tx_lock.
    #[cfg(feature = "lx_selftest")]
    _if_probe: Ext2IfProbe,
    /// Держится всё время жизни Tx, включая commit и публикацию, не меняя IF.
    _tx_guard: MutexGuard<'a, ()>,
    sb: Ext2SuperBlock,
    gds: Vec<Ext2GroupDesc>,
    dirty: BTreeMap<u64, Vec<u8>>,
    /// Блоки в `dirty`, являющиеся ДАННЫМИ ФАЙЛА. Ordered mode: на commit они
    data: ::alloc::collections::BTreeSet<u64>,
}

impl<'a> Tx<'a> {
    fn new(fs: &'a Ext2Fs) -> Self {
        #[cfg(feature = "lx_selftest")]
        let mut if_probe = Ext2IfProbe::new("tx", 1);
        let _tx_guard = fs.tx_lock.lock();
        #[cfg(feature = "lx_selftest")]
        if_probe.acquired();
        let inner = fs.inner.lock();
        let sb = inner.sb;
        let gds = inner.gds.clone();
        drop(inner);
        Tx {
            fs,
            #[cfg(feature = "lx_selftest")]
            _if_probe: if_probe,
            _tx_guard,
            sb,
            gds,
            dirty: BTreeMap::new(),
            data: ::alloc::collections::BTreeSet::new(),
        }
    }

    fn block(&mut self, blk: u64) -> Result<&mut Vec<u8>, FsError> {
        if !self.dirty.contains_key(&blk) {
            let data = self.fs.read_fs_block(blk)?;
            self.dirty.insert(blk, data);
        }
        Ok(self.dirty.get_mut(&blk).unwrap())
    }

    /// Подтягивает блок ДАННЫХ ФАЙЛА в грязный набор. Если блок будет
    fn data_block(&mut self, blk: u64, full_overwrite: bool) -> Result<&mut Vec<u8>, FsError> {
        if !self.dirty.contains_key(&blk) {
            let data = if full_overwrite {
                vec![0u8; BS]
            } else {
                self.fs.read_fs_block(blk)?
            };
            self.dirty.insert(blk, data);
        }
        self.data.insert(blk);
        Ok(self.dirty.get_mut(&blk).unwrap())
    }

    /// Выделяет обнулённый data-блок из первой группы со свободным блоком.
    fn alloc_zeroed_block(&mut self) -> Result<u32, FsError> {
        let bpg = self.sb.s_blocks_per_group;
        let first = self.sb.s_first_data_block;
        for g in 0..self.gds.len() {
            if self.gds[g].bg_free_blocks_count == 0 {
                continue;
            }
            let bbm = self.gds[g].bg_block_bitmap as u64;
            self.block(bbm)?;
            let bit = {
                let bm = self.dirty.get_mut(&bbm).unwrap();
                alloc::alloc_bit(bm)
            };
            let Some(bit) = bit else {
                // Битмап расходится с кэшированным счётчиком: помечаем группу
                self.gds[g].bg_free_blocks_count = 0;
                continue;
            };
            let blk = first + g as u32 * bpg + bit;
            if blk >= self.sb.s_blocks_count {
                // За объявленным регионом (обычно не бывает из-за padding-
                let bm = self.dirty.get_mut(&bbm).unwrap();
                alloc::clear_bit(bm, bit);
                self.gds[g].bg_free_blocks_count = 0;
                continue;
            }
            self.sb.s_free_blocks_count = self.sb.s_free_blocks_count.saturating_sub(1);
            self.gds[g].bg_free_blocks_count = self.gds[g].bg_free_blocks_count.saturating_sub(1);
            let b = self.block(blk as u64)?;
            for x in b.iter_mut() {
                *x = 0;
            }
            return Ok(blk);
        }
        Err(FsError::OutOfSpace)
    }

    fn free_data_block(&mut self, blk: u32) -> Result<(), FsError> {
        let bpg = self.sb.s_blocks_per_group.max(1);
        let rel = blk.saturating_sub(self.sb.s_first_data_block);
        let g = (rel / bpg) as usize;
        let bit = rel % bpg;
        if g >= self.gds.len() {
            return Err(FsError::Corrupt);
        }
        let bbm = self.gds[g].bg_block_bitmap as u64;
        self.block(bbm)?;
        let bm = self.dirty.get_mut(&bbm).unwrap();
        if alloc::clear_bit(bm, bit) {
            self.sb.s_free_blocks_count += 1;
            self.gds[g].bg_free_blocks_count += 1;
        }
        Ok(())
    }

    /// Выделяет inode из первой группы со свободным слотом.
    fn alloc_new_inode(&mut self) -> Result<u32, FsError> {
        let ipg = self.sb.s_inodes_per_group;
        for g in 0..self.gds.len() {
            if self.gds[g].bg_free_inodes_count == 0 {
                continue;
            }
            let ibm = self.gds[g].bg_inode_bitmap as u64;
            self.block(ibm)?;
            let bit = {
                let bm = self.dirty.get_mut(&ibm).unwrap();
                alloc::alloc_bit(bm)
            };
            let Some(bit) = bit else {
                self.gds[g].bg_free_inodes_count = 0;
                continue;
            };
            let ino = g as u32 * ipg + bit + 1;
            if ino > self.sb.s_inodes_count {
                let bm = self.dirty.get_mut(&ibm).unwrap();
                alloc::clear_bit(bm, bit);
                self.gds[g].bg_free_inodes_count = 0;
                continue;
            }
            self.sb.s_free_inodes_count = self.sb.s_free_inodes_count.saturating_sub(1);
            self.gds[g].bg_free_inodes_count = self.gds[g].bg_free_inodes_count.saturating_sub(1);
            return Ok(ino);
        }
        Err(FsError::OutOfSpace)
    }

    fn free_inode_bit(&mut self, ino: u32) -> Result<(), FsError> {
        if ino == 0 {
            return Ok(());
        }
        let ipg = self.sb.s_inodes_per_group.max(1);
        let index = ino - 1;
        let g = (index / ipg) as usize;
        let bit = index % ipg;
        if g >= self.gds.len() {
            return Err(FsError::Corrupt);
        }
        let ibm = self.gds[g].bg_inode_bitmap as u64;
        self.block(ibm)?;
        let bm = self.dirty.get_mut(&ibm).unwrap();
        if alloc::clear_bit(bm, bit) {
            self.sb.s_free_inodes_count += 1;
            self.gds[g].bg_free_inodes_count += 1;
        }
        Ok(())
    }

    fn fresh_inode(&mut self, ino: u32) -> Result<Ext2Inode, FsError> {
        let mut inode = Ext2Inode::zeroed();
        inode.i_generation = self.read_inode(ino)?.i_generation.wrapping_add(1);
        let now = FileTimes::now().ctime.min(i32::MAX as i64) as u32;
        inode.i_atime = now;
        inode.i_mtime = now;
        inode.i_ctime = now;
        Ok(inode)
    }

    fn read_inode(&mut self, ino: u32) -> Result<Ext2Inode, FsError> {
        // inode_location отвергает 0 / out-of-range: мусорный inode из dirent
        // не должен резолвиться в клампленный слот таблицы (произвольные
        let (block, off) = inode_location(&self.sb, &self.gds, ino)?;
        self.block(block)?;
        let buf = self.dirty.get(&block).unwrap();
        Ok(unsafe { read_struct::<Ext2Inode>(&buf[off..]) })
    }

    fn write_inode(&mut self, ino: u32, inode: &Ext2Inode) -> Result<(), FsError> {
        let (block, off) = inode_location(&self.sb, &self.gds, ino)?;
        let b = self.block(block)?;
        unsafe { write_struct(&mut b[off..], inode) };
        Ok(())
    }

    /// Снимает маппинг логического блока `lbn`, освобождая его data-блок и
    fn clear_mapping(&mut self, inode: &mut Ext2Inode, lbn: u64) -> Result<u32, FsError> {
        if lbn < 12 {
            let i = lbn as usize;
            if inode.i_block[i] == 0 {
                return Ok(0);
            }
            self.free_data_block(inode.i_block[i])?;
            inode.i_block[i] = 0;
            return Ok(1);
        }
        let ppb = PTRS_PER_BLOCK as u64;
        let l = lbn - 12;
        let (root_slot, path) = if l < ppb {
            (12usize, vec![l as u32])
        } else if l - ppb < ppb * ppb {
            let l2 = l - ppb;
            (13, vec![(l2 / ppb) as u32, (l2 % ppb) as u32])
        } else {
            let t = l - ppb * ppb;
            if t >= ppb * ppb * ppb {
                return Ok(0); // за пределами triple-indirect
            }
            (
                14,
                vec![
                    (t / (ppb * ppb)) as u32,
                    ((t / ppb) % ppb) as u32,
                    (t % ppb) as u32,
                ],
            )
        };
        let root = inode.i_block[root_slot];
        if root == 0 {
            return Ok(0);
        }
        let (empty, freed) = self.clear_slot(root, &path, path.len() as u32)?;
        if empty {
            self.free_data_block(root)?;
            inode.i_block[root_slot] = 0;
            return Ok(freed + 1);
        }
        Ok(freed)
    }

    /// Освобождает лист (и опустевшие дочерние indirect-блоки) под `ind`,
    fn clear_slot(&mut self, ind: u32, path: &[u32], level: u32) -> Result<(bool, u32), FsError> {
        let slot = path[0] as usize;
        self.block(ind as u64)?;
        let child = read_u32(self.dirty.get(&(ind as u64)).unwrap(), slot * 4);
        let mut freed = 0u32;
        if child != 0 {
            let child_empty = if level > 1 {
                let (e, f) = self.clear_slot(child, &path[1..], level - 1)?;
                freed += f;
                e
            } else {
                self.free_data_block(child)?;
                freed += 1;
                true
            };
            if child_empty {
                let b = self.dirty.get_mut(&(ind as u64)).unwrap();
                write_u32(b, slot * 4, 0);
            }
        }
        let b = self.dirty.get(&(ind as u64)).unwrap();
        let empty = b.chunks_exact(4).all(|c| c == [0u8; 4]);
        Ok((empty, freed))
    }

    /// Отображает (аллоцируя по необходимости) логический блок `lbn` inode в
    /// блок ext2, проходя 12 direct + single/double/triple indirect.
    fn map_or_alloc(&mut self, inode: &mut Ext2Inode, lbn: u64) -> Result<u32, FsError> {
        let ppb = PTRS_PER_BLOCK as u64;
        let sectors = (BS / 512) as u32;

        if lbn < 12 {
            let i = lbn as usize;
            if inode.i_block[i] == 0 {
                let nb = self.alloc_zeroed_block()?;
                inode.i_block[i] = nb;
                inode.i_blocks += sectors;
            }
            return Ok(inode.i_block[i]);
        }
        let mut l = lbn - 12;

        if l < ppb {
            let root = self.ensure_indirect_root(inode, 12)?;
            return self.map_indirect(inode, root, l as u32);
        }
        l -= ppb;

        if l < ppb * ppb {
            let root = self.ensure_indirect_root(inode, 13)?;
            let l1 = self.map_indirect(inode, root, (l / ppb) as u32)?;
            return self.map_indirect(inode, l1, (l % ppb) as u32);
        }
        l -= ppb * ppb;

        if l < ppb * ppb * ppb {
            let root = self.ensure_indirect_root(inode, 14)?;
            let l2 = self.map_indirect(inode, root, (l / (ppb * ppb)) as u32)?;
            let l1 = self.map_indirect(inode, l2, ((l / ppb) % ppb) as u32)?;
            return self.map_indirect(inode, l1, (l % ppb) as u32);
        }
        Err(FsError::OutOfSpace)
    }

    fn ensure_indirect_root(
        &mut self,
        inode: &mut Ext2Inode,
        which: usize,
    ) -> Result<u32, FsError> {
        if inode.i_block[which] == 0 {
            let nb = self.alloc_zeroed_block()?;
            inode.i_block[which] = nb;
            inode.i_blocks += (BS / 512) as u32;
        }
        Ok(inode.i_block[which])
    }

    fn map_indirect(
        &mut self,
        inode: &mut Ext2Inode,
        ind_block: u32,
        slot: u32,
    ) -> Result<u32, FsError> {
        self.block(ind_block as u64)?;
        let cur = read_u32(
            self.dirty.get(&(ind_block as u64)).unwrap(),
            slot as usize * 4,
        );
        if cur != 0 {
            return Ok(cur);
        }
        let nb = self.alloc_zeroed_block()?;
        inode.i_blocks += (BS / 512) as u32;
        let b = self.block(ind_block as u64)?;
        write_u32(b, slot as usize * 4, nb);
        Ok(nb)
    }

    /// Освобождает все data- и indirect-блоки, на которые ссылается `inode`.
    /// обычные файлы и каталоги. Симлинки обязаны идти через
    fn free_all_blocks(&mut self, inode: &Ext2Inode) -> Result<(), FsError> {
        for i in 0..12 {
            if inode.i_block[i] != 0 {
                self.free_data_block(inode.i_block[i])?;
            }
        }
        self.free_indirect(inode.i_block[12], 1)?;
        self.free_indirect(inode.i_block[13], 2)?;
        self.free_indirect(inode.i_block[14], 3)?;
        Ok(())
    }

    /// Аналог `free_all_blocks` для удаления, учитывающий вид inode.
    /// inode. **Slow**-симлинк владеет ровно одним блоком в `i_block[0]` и
    fn free_inode_blocks(&mut self, inode: &Ext2Inode) -> Result<(), FsError> {
        if inode.is_symlink() {
            // Решаем ТОЛЬКО по `i_blocks`, никогда по `i_size`: inline-цель —
            if !symlink::owns_data_block(inode.i_blocks) {
                return Ok(()); // inline-цель: блока данных не существует
            }
            if inode.i_block[0] != 0 {
                self.free_data_block(inode.i_block[0])?;
            }
            return Ok(());
        }
        self.free_all_blocks(inode)
    }

    fn free_indirect(&mut self, blk: u32, level: u32) -> Result<(), FsError> {
        if blk == 0 {
            return Ok(());
        }
        let buf = self.block(blk as u64)?.clone();
        let ppb = PTRS_PER_BLOCK as usize;
        for slot in 0..ppb {
            let p = read_u32(&buf, slot * 4);
            if p != 0 {
                if level > 1 {
                    self.free_indirect(p, level - 1)?;
                } else {
                    self.free_data_block(p)?;
                }
            }
        }
        self.free_data_block(blk)?;
        Ok(())
    }

    /// Commit: патчит суперблок и каждый групповой дескриптор в их блоки, затем
    fn commit(mut self) -> Result<(), FsError> {
        {
            let sb = self.sb;
            let b0 = self.block(0)?;
            unsafe { write_struct(&mut b0[SUPERBLOCK_OFFSET..], &sb) };
        }
        {
            let gds = self.gds.clone();
            let gd_size = core::mem::size_of::<Ext2GroupDesc>();
            for (g, gd) in gds.iter().enumerate() {
                let blk = 1 + (g * gd_size / BS) as u64;
                let off = (g * gd_size) % BS;
                let b = self.block(blk)?;
                unsafe { write_struct(&mut b[off..], gd) };
            }
        }

        // Данные файла идут сразу на финальное место ДО коммита транзакции
        for (blk, data) in self.dirty.iter() {
            if self.data.contains(blk) {
                Ext2Fs::write_fs_block_direct(&*self.fs.dev, *blk, data)?;
            }
        }
        // Остальные (метаданные) грязные блоки отдаём журналу одной атомарной
        {
            #[cfg(feature = "lx_selftest")]
            let journal_probe = Ext2IfProbe::new("journal", 2);
            let mut j = self.fs.journal.lock();
            // Declared after j so error/normal exits sample IF before unlock.
            #[cfg(feature = "lx_selftest")]
            let mut journal_probe = journal_probe;
            #[cfg(feature = "lx_selftest")]
            journal_probe.acquired();
            let mut txn = j.begin();
            for (blk, data) in self.dirty.iter() {
                if !self.data.contains(blk) {
                    j.log_block(&mut txn, *blk, data);
                }
            }
            j.commit(txn)?;
        }

        // Публикуем новый суперблок / групповые дескрипторы.
        let mut inner = self.fs.inner.lock();
        inner.sb = self.sb;
        inner.gds = self.gds;
        Ok(())
    }
}

// ─── формат ─────────────────────────────────────────────────────────────────

impl Ext2Fs {
    /// Создаёт свежий маунтабельный на хосте образ ext2 плюс пустой журнал WAL.
    pub fn format(dev: Arc<dyn BlockDevice>) -> Result<(), FsError> {
        // Ёмкость устройства в 4-КиБ блоках ФС.
        let device_blocks = dev.sector_count() / SECTORS_PER_BLOCK;

        // Защита минимальной ёмкости (R7.4), рассчитана на одну малую группу.
        let min_inode_table_blocks = ((MIN_INODES as usize * INODE_SIZE) + BS - 1) / BS; // ceil
        let min_ext2_blocks = 4u64 + min_inode_table_blocks as u64 + 1 + 1;
        let min_layout_blocks = min_ext2_blocks + JOURNAL_RESERVE_BLOCKS;
        if device_blocks < min_layout_blocks {
            return Err(FsError::OutOfSpace);
        }

        // Регион ext2 = устройство минус резерв журнала WAL в хвосте.
        let data_blocks = device_blocks.saturating_sub(JOURNAL_RESERVE_BLOCKS);

        let bpg = MAX_GROUP_BLOCKS; // 32768 блоков (128 MiB) на группу
        let mut total_blocks = data_blocks.min(u32::MAX as u64) as u32;
        let mut groups = ((total_blocks as u64 + bpg as u64 - 1) / bpg as u64) as u32;

        let gd_size = core::mem::size_of::<Ext2GroupDesc>();
        let gd_blocks =
            |groups: u32| -> u32 { (((groups as usize * gd_size) + BS - 1) / BS) as u32 };

        // Плотность inode: один inode на BYTES_PER_INODE по региону, равномерно
        let inodes_per_block = (BS / INODE_SIZE) as u64;
        let scaled = (total_blocks as u64 * BS as u64) / BYTES_PER_INODE;
        let per_group = (scaled.max(MIN_INODES as u64) / groups as u64).max(inodes_per_block);
        let per_group =
            per_group.saturating_add(inodes_per_block - 1) / inodes_per_block * inodes_per_block;
        let ipg = per_group.min(MAX_GROUP_INODES as u64) as u32;
        let itb = ipg / (BS / INODE_SIZE) as u32; // блоков inode-таблицы/группу

        // Отбрасываем хвостовую группу, слишком малую для своих метаданных и
        loop {
            let base = (groups - 1) * bpg;
            let span = total_blocks - base;
            let meta_guess = 1 + gd_blocks(groups) + 2 + itb;
            if groups > 1 && span < meta_guess + 8 {
                groups -= 1;
                total_blocks = groups * bpg;
            } else {
                break;
            }
        }
        let gdb = gd_blocks(groups);
        let meta = 1 + gdb + 2 + itb; // число метаблоков на группу
        let total_inodes = groups * ipg;
        let reserved_inodes = EXT2_FIRST_INO - 1; // inode 1..=10 помечены занятыми

        // Корневой каталог: первый блок данных группы 0.
        let root_dir_block = meta;
        if total_blocks <= root_dir_block + 1 {
            return Err(FsError::OutOfSpace);
        }

        // Занятые блоки: метаданные каждой группы + корневой каталог в группе 0.
        let used_total = meta * groups + 1;
        if total_blocks <= used_total {
            return Err(FsError::OutOfSpace);
        }

        let sb = Ext2SuperBlock {
            s_inodes_count: total_inodes,
            s_blocks_count: total_blocks,
            s_r_blocks_count: 0,
            s_free_blocks_count: total_blocks - used_total,
            s_free_inodes_count: total_inodes - reserved_inodes,
            s_first_data_block: 0,
            s_log_block_size: 2,
            s_log_frag_size: 2,
            s_blocks_per_group: bpg,
            s_frags_per_group: bpg,
            s_inodes_per_group: ipg,
            s_mtime: 0,
            s_wtime: 0,
            s_mnt_count: 0,
            s_max_mnt_count: 0xFFFF,
            s_magic: EXT2_MAGIC,
            s_state: 1,
            s_errors: 1,
            s_minor_rev_level: 0,
            s_lastcheck: 0,
            s_checkinterval: 0,
            s_creator_os: 0,
            s_rev_level: 1,
            s_def_resuid: 0,
            s_def_resgid: 0,
            s_first_ino: EXT2_FIRST_INO,
            s_inode_size: INODE_SIZE as u16,
            s_block_group_nr: 0,
            s_feature_compat: 0,
            s_feature_incompat: 0,
            s_feature_ro_compat: 0,
            s_uuid: [0; 16],
            s_volume_name: [0; 16],
        };

        // Строим все групповые дескрипторы (GD-таблица реплицируется).
        let mut gds: Vec<Ext2GroupDesc> = Vec::with_capacity(groups as usize);
        for g in 0..groups {
            let base = g * bpg;
            let span = core::cmp::min(bpg, total_blocks - base);
            let used = if g == 0 { meta + 1 } else { meta }; // + корневой каталог
            gds.push(Ext2GroupDesc {
                bg_block_bitmap: base + 1 + gdb,
                bg_inode_bitmap: base + 1 + gdb + 1,
                bg_inode_table: base + 1 + gdb + 2,
                bg_free_blocks_count: (span - used) as u16,
                bg_free_inodes_count: if g == 0 {
                    (ipg - reserved_inodes) as u16
                } else {
                    ipg as u16
                },
                bg_used_dirs_count: if g == 0 { 1 } else { 0 },
                bg_pad: 0,
                bg_reserved: [0; 12],
            });
        }

        // Образ блока суперблока (SB @ байт 1024 первого блока группы).
        let mut sb_block = vec![0u8; BS];
        unsafe { write_struct(&mut sb_block[SUPERBLOCK_OFFSET..], &sb) };

        // Образ GD-таблицы (`gdb` блоков), реплицируется в каждую группу.
        let mut gd_table = vec![0u8; gdb as usize * BS];
        for (g, gd) in gds.iter().enumerate() {
            unsafe { write_struct(&mut gd_table[g * gd_size..], gd) };
        }

        let zero = vec![0u8; BS];
        for g in 0..groups {
            let base = g * bpg;
            let span = core::cmp::min(bpg, total_blocks - base);
            // Резерв SB + копия GD-таблицы в начале группы (группа 0: основная).
            Self::write_fs_block_direct(&*dev, base as u64, &sb_block)?;
            for i in 0..gdb {
                let src = &gd_table[i as usize * BS..(i as usize + 1) * BS];
                Self::write_fs_block_direct(&*dev, (base + 1 + i) as u64, src)?;
            }
            // Битмап блоков: заняты метаданные (+ корневой каталог в группе 0);
            let mut bbm = vec![0u8; BS];
            let used = if g == 0 { meta + 1 } else { meta };
            for b in 0..used {
                alloc::set_bit(&mut bbm, b);
            }
            for b in span..MAX_GROUP_BLOCKS {
                alloc::set_bit(&mut bbm, b);
            }
            Self::write_fs_block_direct(&*dev, gds[g as usize].bg_block_bitmap as u64, &bbm)?;
            // Битмап inode: группа 0 резервирует классические системные inode;
            let mut ibm = vec![0u8; BS];
            if g == 0 {
                for i in 0..reserved_inodes {
                    alloc::set_bit(&mut ibm, i);
                }
            }
            for i in ipg..MAX_GROUP_INODES {
                alloc::set_bit(&mut ibm, i);
            }
            Self::write_fs_block_direct(&*dev, gds[g as usize].bg_inode_bitmap as u64, &ibm)?;
            // Обнуляем inode-таблицу (data-блоки обнулять не нужно: битмапы
            for b in 0..itb {
                Self::write_fs_block_direct(
                    &*dev,
                    (gds[g as usize].bg_inode_table + b) as u64,
                    &zero,
                )?;
            }
        }

        // Блок данных корневого каталога с "." и "..".
        let mut root_block = vec![0u8; BS];
        dir::init_dot_entries(&mut root_block, EXT2_ROOT_INO, EXT2_ROOT_INO);
        Self::write_fs_block_direct(&*dev, root_dir_block as u64, &root_block)?;

        // Корневой inode (inode 2): каталог, размер = один блок.
        let mut root_inode = Ext2Inode::zeroed();
        root_inode.i_mode = S_IFDIR | 0o755;
        root_inode.i_links_count = 2; // "." и ".."
        root_inode.i_size = BS as u32;
        root_inode.i_blocks = (BS / 512) as u32;
        root_inode.i_block[0] = root_dir_block;

        let (rblock, roff) = inode_location(&sb, &gds, EXT2_ROOT_INO)?;
        let mut itbuf = vec![0u8; BS];
        unsafe { write_struct(&mut itbuf[roff..], &root_inode) };
        Self::write_fs_block_direct(&*dev, rblock, &itbuf)?;

        // Пустой журнал WAL в зарезервированной области после ext2.
        let area = Self::journal_area(&sb);
        Journal::format(&*dev, area)?;
        Ok(())
    }
}

// ─── монтирование ───────────────────────────────────────────────────────────

impl Ext2Fs {
    /// True, когда том несёт собственный суперблок журнала pagh.
    /// МАРКЕР ВЛАДЕНИЯ. Структурно валидный том ext2 — не доказательство, что
    pub fn is_pagh_volume(dev: &dyn BlockDevice) -> bool {
        let Ok((sb, _)) = Self::read_sb_gds(dev) else {
            return false;
        };
        let area = Self::journal_area(&sb);
        let mut buf = vec![0u8; BS];
        if dev
            .read_block(area.super_block * SECTORS_PER_BLOCK, &mut buf)
            .is_err()
        {
            return false;
        }
        match crate::fs::journal::load_journal_super(&buf) {
            Ok(js) => js.magic == JNL_MAGIC && js.log_blocks != 0,
            Err(_) => false,
        }
    }

    /// Идентичность тома для uevent: `(s_uuid, s_volume_name)`.
    /// вызывающий обязан выбрать fallback (label/capacity), а не выдумывать id.
    pub fn volume_identity(dev: &dyn BlockDevice) -> Option<([u8; 16], [u8; 16])> {
        let (sb, _) = Self::read_sb_gds(dev).ok()?;
        Some((sb.s_uuid, sb.s_volume_name))
    }

    /// Читает суперблок и полную таблицу групповых дескрипторов (по одному
    fn read_sb_gds(dev: &dyn BlockDevice) -> Result<(Ext2SuperBlock, Vec<Ext2GroupDesc>), FsError> {
        let mut b0 = vec![0u8; BS];
        dev.read_block(0, &mut b0).map_err(|_| FsError::IoError)?;
        let sb: Ext2SuperBlock = unsafe { read_struct(&b0[SUPERBLOCK_OFFSET..]) };
        if sb.s_magic != EXT2_MAGIC {
            return Err(FsError::BadSuperBlock);
        }
        // `s_magic` равен 0xEF53 у ext2, ext3 И ext4: это одно семейство, и
        if sb.s_feature_incompat & !FEATURE_INCOMPAT_SUPPORTED != 0
            || sb.s_feature_ro_compat & !FEATURE_RO_COMPAT_SUPPORTED != 0
            || sb.s_feature_compat & FEATURE_COMPAT_UNSUPPORTED != 0
        {
            crate::warn!(
                "ext2: refusing a foreign/ext4-style volume (incompat={:#x} ro={:#x} compat={:#x})",
                sb.s_feature_incompat,
                sb.s_feature_ro_compat,
                sb.s_feature_compat
            );
            return Err(FsError::Unsupported);
        }
        if (1024usize << sb.s_log_block_size) != BS {
            return Err(FsError::BadSuperBlock);
        }
        if sb.s_blocks_per_group == 0 || sb.s_inodes_per_group == 0 {
            return Err(FsError::BadSuperBlock);
        }
        // Rev >= 1 обязан объявлять разумный размер inode; иначе арифметика
        if sb.s_rev_level >= 1 {
            let isz = sb.s_inode_size as usize;
            if isz < INODE_SIZE || isz > BS || !isz.is_power_of_two() {
                return Err(FsError::BadSuperBlock);
            }
        }
        let span = sb.s_blocks_count.saturating_sub(sb.s_first_data_block);
        let groups = ((span as u64 + sb.s_blocks_per_group as u64 - 1)
            / sb.s_blocks_per_group as u64) as usize;
        if groups == 0 || groups > 65536 {
            return Err(FsError::BadSuperBlock);
        }
        // Счётчики на группу задают длину сканов битмапов
        if let Err(e) = bounds::validate_group_counts(
            sb.s_blocks_per_group,
            sb.s_inodes_per_group,
            sb.s_inodes_count,
            groups as u32,
        ) {
            crate::warn!(
                "ext2: refusing impossible superblock counts inodes={} per_group={} blocks_per_group={} groups={} ({:?})",
                sb.s_inodes_count,
                sb.s_inodes_per_group,
                sb.s_blocks_per_group,
                groups,
                e
            );
            return Err(FsError::Corrupt);
        }
        let gd_size = core::mem::size_of::<Ext2GroupDesc>();
        let mut gds = Vec::with_capacity(groups);
        let mut buf = vec![0u8; BS];
        let mut cached = u64::MAX;
        for g in 0..groups {
            let blk = 1 + (g * gd_size / BS) as u64;
            let off = (g * gd_size) % BS;
            if blk != cached {
                dev.read_block(blk * SECTORS_PER_BLOCK, &mut buf)
                    .map_err(|_| FsError::IoError)?;
                cached = blk;
            }
            gds.push(unsafe { read_struct::<Ext2GroupDesc>(&buf[off..]) });
        }
        Ok((sb, gds))
    }

    /// True, когда на устройстве структурно валидный суперблок ext2.
    pub fn has_valid_superblock(dev: &dyn BlockDevice) -> bool {
        Self::read_sb_gds(dev).is_ok()
    }

    /// Чинит устаревшие счётчики свободного места по авторитетным битмапам
    fn reconcile_free_counts(
        dev: &dyn BlockDevice,
        mut sb: Ext2SuperBlock,
        mut gds: Vec<Ext2GroupDesc>,
    ) -> Result<(Ext2SuperBlock, Vec<Ext2GroupDesc>), FsError> {
        let bpg = sb.s_blocks_per_group;
        let ipg = sb.s_inodes_per_group;
        let mut free_blocks_total = 0u32;
        let mut free_inodes_total = 0u32;
        let mut changed = false;
        for (g, gd) in gds.iter_mut().enumerate() {
            let base = sb.s_first_data_block + g as u32 * bpg;
            // `span`/`ispan` ограничивают скан битмапа и клампятся к ёмкости
            let span = core::cmp::min(bpg, sb.s_blocks_count.saturating_sub(base))
                .min(bounds::BITMAP_BITS);
            let mut bbm = vec![0u8; BS];
            dev.read_block(gd.bg_block_bitmap as u64 * SECTORS_PER_BLOCK, &mut bbm)
                .map_err(|_| FsError::IoError)?;
            let mut ibm = vec![0u8; BS];
            dev.read_block(gd.bg_inode_bitmap as u64 * SECTORS_PER_BLOCK, &mut ibm)
                .map_err(|_| FsError::IoError)?;
            let ispan = bounds::clamp_group_span(sb.s_inodes_count, ipg, g as u32);
            let free_b = span.saturating_sub(alloc::count_set_bits(&bbm, span));
            let free_i = ispan.saturating_sub(alloc::count_set_bits(&ibm, ispan));
            if gd.bg_free_blocks_count as u32 != free_b || gd.bg_free_inodes_count as u32 != free_i
            {
                gd.bg_free_blocks_count = free_b.min(u16::MAX as u32) as u16;
                gd.bg_free_inodes_count = free_i.min(u16::MAX as u32) as u16;
                changed = true;
            }
            free_blocks_total = free_blocks_total.saturating_add(free_b);
            free_inodes_total = free_inodes_total.saturating_add(free_i);
        }
        if sb.s_free_blocks_count != free_blocks_total
            || sb.s_free_inodes_count != free_inodes_total
        {
            sb.s_free_blocks_count = free_blocks_total;
            sb.s_free_inodes_count = free_inodes_total;
            changed = true;
        }
        if changed {
            let mut b0 = vec![0u8; BS];
            dev.read_block(0, &mut b0).map_err(|_| FsError::IoError)?;
            unsafe { write_struct(&mut b0[SUPERBLOCK_OFFSET..], &sb) };
            dev.write_block(0, &b0).map_err(|_| FsError::IoError)?;
            let gd_size = core::mem::size_of::<Ext2GroupDesc>();
            let table_blocks = ((gds.len() * gd_size) + BS - 1) / BS;
            for tb in 0..table_blocks {
                let blk = (1 + tb) as u64;
                let mut b = vec![0u8; BS];
                dev.read_block(blk * SECTORS_PER_BLOCK, &mut b)
                    .map_err(|_| FsError::IoError)?;
                for (g, gd) in gds.iter().enumerate() {
                    if g * gd_size / BS == tb {
                        unsafe { write_struct(&mut b[(g * gd_size) % BS..], gd) };
                    }
                }
                dev.write_block(blk * SECTORS_PER_BLOCK, &b)
                    .map_err(|_| FsError::IoError)?;
            }
        }
        Ok((sb, gds))
    }

    /// Монтирует ФС: валидирует суперблок, восстанавливает журнал, затем строит
    pub fn mount_fs(dev: Arc<dyn BlockDevice>) -> Result<Arc<Ext2Fs>, FsError> {
        // 1. Валидация суперблока + размера блока.
        let (sb, _gds) = Self::read_sb_gds(&*dev)?;

        // 2. Восстановление журнала ДО построения корня (реплей коммитов).
        let area = Self::journal_area(&sb);
        let mut journal = Journal::open(dev.clone(), area)?;
        journal.recover()?;

        // 3. Перечитываем метаданные после реплея, затем чиним устаревшие
        let (sb, gds) = Self::read_sb_gds(&*dev)?;
        let (sb, gds) = Self::reconcile_free_counts(&*dev, sb, gds)?;

        Ok(Arc::new(Ext2Fs {
            dev,
            inner: Spinlock::new(Ext2Inner { sb, gds }),
            journal: Mutex::new(journal),
            tx_lock: Mutex::new(()),
            shared: Spinlock::new(BTreeMap::new()),
        }))
    }

    /// Монтирует и возвращает корневой `VfsNode` каталога (точка входа).
    pub fn mount(dev: Arc<dyn BlockDevice>) -> Result<Arc<dyn VfsNode>, FsError> {
        let fs = Self::mount_fs(dev)?;
        Ok(fs.root_node())
    }

    /// Строит узел корневого каталога (inode 2).
    pub fn root_node(self: &Arc<Self>) -> Arc<dyn VfsNode> {
        let inode = self
            .read_inode(EXT2_ROOT_INO)
            .unwrap_or_else(|_| Ext2Inode::zeroed());
        Arc::new(Ext2Dir {
            fs: self.clone(),
            ino: EXT2_ROOT_INO,
            name: String::from("/"),
            cached_size: inode.i_size as u64,
            generation: inode.i_generation,
        })
    }

    /// Строит дочерний узел по inode/имени, диспетчеризуя по `i_mode` inode.
    /// Диспетчеризация явная и обязана такой остаться: отдай inode симлинка
    fn node_for(
        fs: &Arc<Ext2Fs>,
        ino: u32,
        name: &str,
        parent: notify::Key,
    ) -> Result<Arc<dyn VfsNode>, FsError> {
        let inode = fs.read_inode(ino)?;
        let cached_size = inode.i_size as u64;
        let generation = inode.i_generation;
        if inode.is_dir() {
            Ok(Arc::new(Ext2Dir {
                fs: fs.clone(),
                ino,
                name: String::from(name),
                cached_size,
                generation,
            }))
        } else if inode.is_symlink() {
            Ok(Arc::new(Ext2Symlink {
                fs: fs.clone(),
                ino,
                name: String::from(name),
                cached_size,
                generation,
            }))
        } else if inode.is_reg() {
            Ok(Arc::new(Ext2File {
                parent,
                fs: fs.clone(),
                ino,
                name: String::from(name),
                cached_size,
                generation,
            }))
        } else {
            Ok(Arc::new(Ext2Opaque {
                fs: fs.clone(),
                ino,
                name: String::from(name),
                cached_size,
                generation,
            }))
        }
    }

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

// ─── операции с каталогами и файлами ────────────────────────────────────────

impl Ext2Fs {
    /// Перечисляет живые записи каталога как `(имя, inode)` (без свободных
    pub fn read_dir_entries(&self, dir_ino: u32) -> Result<Vec<(String, u32)>, FsError> {
        let inode = self.read_inode(dir_ino)?;
        if !inode.is_dir() {
            return Err(FsError::NotFound);
        }
        let nblocks = self.dir_blocks(&inode)?;
        let mut out = Vec::new();
        for lbn in 0..nblocks as u64 {
            if let Some(blk) = inode::block_for_offset(self, &inode, lbn * BS as u64)? {
                let buf = self.read_fs_block(blk as u64)?;
                for e in dir::iter_entries(&buf)? {
                    if e.inode != 0 {
                        out.push((e.name, e.inode));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Ищет `name` в каталоге `dir_ino` и возвращает номер дочернего inode.
    pub fn lookup_entry(&self, dir_ino: u32, name: &str) -> Result<u32, FsError> {
        let inode = self.read_inode(dir_ino)?;
        if !inode.is_dir() {
            return Err(FsError::NotFound);
        }
        let nblocks = self.dir_blocks(&inode)?;
        for lbn in 0..nblocks {
            if let Some(blk) = inode::block_for_offset(self, &inode, lbn * BS as u64)? {
                let buf = self.read_fs_block(blk as u64)?;
                if let Some((ino, _)) = dir::find(&buf, name)? {
                    return Ok(ino);
                }
            }
        }
        Err(FsError::NotFound)
    }

    /// Вставляет `(name -> child_ino)` в каталог `dir_ino`, при нехватке места
    fn insert_dirent(tx: &mut Tx, dir_ino: u32, name: &str, child_ino: u32) -> Result<(), FsError> {
        if name.as_bytes().len() > 255 {
            return Err(FsError::NameTooLong);
        }
        let mut dinode = tx.read_inode(dir_ino)?;
        let nblocks = tx.fs.dir_blocks(&dinode)?;

        // Полный скан дублей внутри транзакции. Вызывающие сначала проверяют
        // `lookup_entry`, но эта проверка идёт вне tx-лока; вторая запись с тем
        for lbn in 0..nblocks {
            let Some(blk) = inode::block_for_offset(tx.fs, &dinode, lbn * BS as u64)? else {
                continue;
            };
            let exists = {
                let buf = tx.block(blk as u64)?;
                dir::find(buf, name)?.is_some()
            };
            if exists {
                return Err(FsError::AlreadyExists);
            }
        }

        // Пробуем существующие блоки. Скан read-only: дыры здесь НЕЛЬЗЯ
        for lbn in 0..nblocks {
            let Some(blk) = inode::block_for_offset(tx.fs, &dinode, lbn * BS as u64)? else {
                continue;
            };
            let inserted = {
                let buf = tx.block(blk as u64)?;
                dir::insert_into_block(buf, name, child_ino)?
            };
            if inserted {
                tx.write_inode(dir_ino, &dinode)?;
                return Ok(());
            }
        }

        // Выделяем новый блок каталога.
        let new_lbn = nblocks as u64;
        let blk = tx.map_or_alloc(&mut dinode, new_lbn)?;
        {
            let buf = tx.block(blk as u64)?;
            dir::init_empty_block(buf);
            let ok = dir::insert_into_block(buf, name, child_ino)?;
            if !ok {
                return Err(FsError::Corrupt);
            }
        }
        dinode.i_size += BS as u32;
        tx.write_inode(dir_ino, &dinode)?;
        Ok(())
    }

    /// Общая предпроверка новой записи каталога: отказ непригодным именам и
    fn check_new_entry(&self, parent_ino: u32, name: &str) -> Result<(), FsError> {
        if name.is_empty() || name == "." || name == ".." {
            return Err(FsError::Corrupt);
        }
        // Имя записи каталога никогда не содержит разделителя: вызывающие уже
        if name.contains('/') {
            return Err(FsError::Corrupt);
        }
        if name.as_bytes().len() > 255 {
            return Err(FsError::NameTooLong);
        }
        if self.lookup_entry(parent_ino, name).is_ok() {
            return Err(FsError::AlreadyExists);
        }
        Ok(())
    }

    /// Создаёт обычный файл или каталог `name` в `parent_ino`. Возвращает номер
    pub fn create(&self, parent_ino: u32, name: &str, is_dir: bool) -> Result<u32, FsError> {
        self.check_new_entry(parent_ino, name)?;

        let mut tx = Tx::new(self);
        let new_ino = tx.alloc_new_inode()?;

        let mut inode = tx.fresh_inode(new_ino)?;
        if is_dir {
            // Выделяем и инициализируем блок данных нового каталога.
            let dblock = tx.alloc_zeroed_block()?;
            {
                let buf = tx.block(dblock as u64)?;
                dir::init_dot_entries(buf, new_ino, parent_ino);
            }
            inode.i_mode = S_IFDIR | 0o755;
            inode.i_links_count = 2; // "." + запись в родителе
            inode.i_size = BS as u32;
            inode.i_blocks = (BS / 512) as u32;
            inode.i_block[0] = dblock;
        } else {
            inode.i_mode = S_IFREG | 0o644;
            inode.i_links_count = 1;
            inode.i_size = 0;
            inode.i_blocks = 0;
        }
        tx.write_inode(new_ino, &inode)?;

        // Привязываем в родительский каталог.
        Self::insert_dirent(&mut tx, parent_ino, name, new_ino)?;

        if is_dir {
            // ".." ребёнка добавляет хардлинк на родителя; увеличиваем used_dirs.
            let mut pinode = tx.read_inode(parent_ino)?;
            pinode.i_links_count += 1;
            tx.write_inode(parent_ino, &pinode)?;
            let g = ((new_ino - 1) / tx.sb.s_inodes_per_group) as usize;
            tx.gds[g].bg_used_dirs_count += 1;
        }

        tx.commit()?;
        Ok(new_ino)
    }

    /// Создаёт симлинк `name` в `parent_ino` с целью из сырых байт `target`
    /// Пустая цель отвергается ([`FsError::Corrupt`]): молча созданная ссылка
    pub fn create_symlink(
        &self,
        parent_ino: u32,
        name: &str,
        target: &[u8],
    ) -> Result<u32, FsError> {
        self.check_new_entry(parent_ino, name)?;
        let plan = match symlink::plan(target) {
            Ok(p) => p,
            Err(symlink::SymlinkError::Empty) => return Err(FsError::Corrupt),
            Err(symlink::SymlinkError::TooBig) => return Err(FsError::FileTooBig),
        };

        let mut tx = Tx::new(self);
        let new_ino = tx.alloc_new_inode()?;

        let mut inode = tx.fresh_inode(new_ino)?;
        inode.i_mode = S_IFLNK | 0o777; // у симлинков ext2 всегда rwxrwxrwx
        inode.i_size = plan.size as u32;
        inode.i_links_count = 1;
        match plan.layout {
            SymlinkLayout::Fast => {
                let inline = plan.inline.unwrap_or([0u8; symlink::INLINE_CAPACITY]);
                inode.i_block = symlink::inline_words(&inline);
                inode.i_blocks = 0;
            }
            SymlinkLayout::Slow => {
                let blk = tx.alloc_zeroed_block()?;
                {
                    let b = tx.data_block(blk as u64, true)?;
                    b[..target.len()].copy_from_slice(target);
                }
                inode.i_block[0] = blk;
                inode.i_blocks = (BS / 512) as u32;
            }
        }
        tx.write_inode(new_ino, &inode)?;

        // Привязываем в родительский каталог.
        Self::insert_dirent(&mut tx, parent_ino, name, new_ino)?;

        tx.commit()?;
        Ok(new_ino)
    }

    /// Читает цель симлинка `ino`: ровно `i_size` байт, без хвостового NUL, из
    /// Fast-ссылки декодируются из `i_block` (`read` не должен их трогать:
    /// данных. Не-симлинк и slow-ссылка без первого блока — [`FsError::Corrupt`]:
    pub fn read_symlink(&self, ino: u32) -> Result<Vec<u8>, FsError> {
        let inode = self.read_inode(ino)?;
        if !inode.is_symlink() {
            return Err(FsError::Corrupt);
        }
        // Решение о раскладке ограничено on-disk формой: подделанный
        match symlink::target_shape(inode.i_blocks, inode.i_size) {
            TargetShape::Fast(size) => {
                let inline = symlink::inline_bytes(&inode.i_block);
                let target = symlink::fast_target(&inline, size as u32).ok_or(FsError::Corrupt)?;
                Ok(target.to_vec())
            }
            TargetShape::Slow(size) => {
                if size == 0 {
                    return Ok(Vec::new());
                }
                if inode::block_for_offset(self, &inode, 0)?.is_none() {
                    return Err(FsError::Corrupt);
                }
                let mut out = vec![0u8; size];
                let n = self.read_file(ino, 0, &mut out)?;
                out.truncate(n);
                Ok(out)
            }
            TargetShape::Corrupt => Err(FsError::Corrupt),
        }
    }

    /// Добавляет хардлинк `name` в `parent_ino` на существующий inode
    pub fn link(&self, parent_ino: u32, name: &str, target_ino: u32) -> Result<(), FsError> {
        self.check_new_entry(parent_ino, name)?;

        let mut tx = Tx::new(self);
        let mut target = tx.read_inode(target_ino)?;
        if target.is_dir() {
            return Err(FsError::AlreadyExists);
        }
        target.i_links_count = symlink::link_bump(target.i_links_count).ok_or(FsError::Corrupt)?;
        tx.write_inode(target_ino, &target)?;

        Self::insert_dirent(&mut tx, parent_ino, name, target_ino)?;

        tx.commit()
    }

    /// Удаляет `name` из `parent_ino`.
    /// Каталоги обязаны быть пустыми и освобождаются целиком всегда. Для
    pub fn unlink(&self, parent_ino: u32, name: &str) -> Result<(), FsError> {
        if name == "." || name == ".." {
            return Err(FsError::Corrupt);
        }
        let mut tx = Tx::new(self);
        let mut pinode = tx.read_inode(parent_ino)?;
        if !pinode.is_dir() {
            return Err(FsError::NotFound);
        }

        // Находим блок каталога с записью и дочерний inode.
        let nblocks = tx.fs.dir_blocks(&pinode)?;
        let mut found: Option<(u64, u32)> = None; // (блок каталога, ino ребёнка)
        for lbn in 0..nblocks {
            // Скан read-only (см. insert_dirent): при поиске ничего не аллоцируем.
            let Some(blk) = inode::block_for_offset(tx.fs, &pinode, lbn * BS as u64)? else {
                continue;
            };
            let hit = {
                let buf = tx.block(blk as u64)?;
                dir::find(buf, name)?
            };
            if let Some((ino, _)) = hit {
                found = Some((blk as u64, ino));
                break;
            }
        }
        let (dir_block, child_ino) = found.ok_or(FsError::NotFound)?;
        let mut child = tx.read_inode(child_ino)?;

        // Проверка пустоты каталога (читаем закоммиченное состояние; child здесь
        if child.is_dir() {
            let cblocks = tx.fs.dir_blocks(&child)?;
            for lbn in 0..cblocks {
                if let Some(cb) = inode::block_for_offset(self, &child, lbn * BS as u64)? {
                    let buf = self.read_fs_block(cb as u64)?;
                    if dir::live_entry_count(&buf)? != 0 {
                        return Err(FsError::AlreadyExists); // непустой каталог
                    }
                }
            }
        }

        // Удаляем запись каталога.
        {
            let buf = tx.block(dir_block as u64)?;
            dir::remove_from_block(buf, name)?;
        }

        // Освобождаем ребёнка по счётчику ссылок.
        // ссылки `.`/`..`, а не имена, и хардлинка на каталог быть не может,
        let released = if child.is_dir() {
            true
        } else {
            match symlink::unlink_action(child.i_links_count) {
                Some(UnlinkAction::DropLink) => {
                    child.i_links_count -= 1;
                    false
                }
                Some(UnlinkAction::FreeInode) => true,
                // Живая запись каталога на свободный inode — уже порча;
                None => return Err(FsError::Corrupt),
            }
        };
        if released {
            tx.free_inode_blocks(&child)?;
            tx.free_inode_bit(child_ino)?;
            child.i_links_count = 0;
        }
        tx.write_inode(child_ino, &child)?;

        if child.is_dir() {
            pinode.i_links_count = pinode.i_links_count.saturating_sub(1);
            let g = ((child_ino - 1) / tx.sb.s_inodes_per_group) as usize;
            tx.gds[g].bg_used_dirs_count = tx.gds[g].bg_used_dirs_count.saturating_sub(1);
        }
        tx.write_inode(parent_ino, &pinode)?;

        tx.commit()?;
        if released {
            self.discard_pages(child_ino, child.i_generation, 0);
        }
        let kind = if child.is_dir() { notify::ISDIR } else { 0 };
        notify::emit(
            (
                self as *const _ as usize,
                parent_ino as u64,
                pinode.i_generation,
            ),
            notify::DELETE | kind,
            name,
        );
        if released {
            notify::emit(
                (
                    self as *const _ as usize,
                    child_ino as u64,
                    child.i_generation,
                ),
                notify::DELETE_SELF | kind,
                "",
            );
        }
        Ok(())
    }

    /// Читает до `buf.len()` байт файла `ino` с `offset`, с клампом по `i_size`.
    pub fn read_file(&self, ino: u32, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let inode = self.read_inode(ino)?;
        let size = inode.i_size as u64;
        if offset >= size {
            return Ok(0);
        }
        let to_read = core::cmp::min(buf.len() as u64, size - offset) as usize;
        let mut done = 0usize;
        let mut pos = offset;
        while done < to_read {
            let within = (pos % BS as u64) as usize;
            let chunk = core::cmp::min(BS - within, to_read - done);
            if self.read_cached(ino, inode.i_generation, pos, &mut buf[done..done + chunk]) {
                done += chunk;
                pos += chunk as u64;
                continue;
            }
            // Невыровненные края читаем как раньше. Серия полных блоков
            // заканчивается до первой страницы MAP_SHARED: её содержимое
            // может быть новее, чем данные на диске. Лок через I/O не держим.
            if within == 0 && to_read - done >= 2 * BS {
                let index = pos / BS as u64;
                let max = ((to_read - done) / BS).min(32);
                let key = |i| (ino, inode.i_generation, i);
                let limit = self
                    .shared
                    .lock()
                    .range(key(index)..key(index + max as u64))
                    .next()
                    .map_or(max, |(&(.., i), _)| (i - index) as usize);
                if limit >= 2 {
                    let run =
                        runs::lookup::<BS, FsError>(&inode.i_block, index, limit, |b, out| {
                            self.read_blocks_into(b, out)
                        })?;
                    if let Some((first, count)) = run {
                        let len = count * BS;
                        self.read_blocks_into(first, &mut buf[done..done + len])?;
                        done += len;
                        pos += len as u64;
                        continue;
                    }
                }
            }
            match inode::block_for_offset(self, &inode, pos)? {
                Some(blk) => {
                    let b = self.read_fs_block(blk as u64)?;
                    buf[done..done + chunk].copy_from_slice(&b[within..within + chunk]);
                }
                None => {
                    for x in &mut buf[done..done + chunk] {
                        *x = 0;
                    }
                }
            }
            done += chunk;
            pos += chunk as u64;
        }
        Ok(to_read)
    }

    /// Усекает обычный файл до `new_size` байт.
    pub fn truncate_file(&self, ino: u32, new_size: u64) -> Result<(), FsError> {
        if new_size > u32::MAX as u64 {
            return Err(FsError::FileTooBig);
        }
        let inode0 = self.read_inode(ino)?;
        // Блоки данных есть только у обычных файлов. Inode симлинка держит цель
        // переписало бы цель ссылки как указатели на блоки.
        if !inode0.is_reg() {
            return Err(FsError::Corrupt);
        }
        let old_size = inode0.i_size as u64;
        if new_size == old_size {
            return Ok(());
        }
        if new_size > old_size {
            const ZERO_CHUNK: usize = 64 * 1024;
            let zeros = [0u8; ZERO_CHUNK];
            let mut off = old_size;
            while off < new_size {
                let n = core::cmp::min(ZERO_CHUNK as u64, new_size - off) as usize;
                self.write_file(ino, off, &zeros[..n])?;
                off += n as u64;
            }
            return Ok(());
        }

        // Усадка.
        let mut tx = Tx::new(self);
        let mut inode = tx.read_inode(ino)?;
        if !inode.is_reg() {
            return Err(FsError::Corrupt);
        }
        let old_nblocks = (old_size as usize + BS - 1) / BS;
        let new_nblocks = (new_size as usize + BS - 1) / BS;
        let mut freed: u32 = 0;
        for lbn in new_nblocks..old_nblocks {
            freed += tx.clear_mapping(&mut inode, lbn as u64)?;
        }
        // Обнуляем хвост граничного блока, если новый размер не выровнен по
        if new_size % BS as u64 != 0 && new_nblocks > 0 {
            let lbn = (new_nblocks - 1) as u64;
            if let Some(blk) = inode::block_for_offset(tx.fs, &inode, lbn * BS as u64)? {
                let b = tx.data_block(blk as u64, false)?;
                for x in b[(new_size % BS as u64) as usize..].iter_mut() {
                    *x = 0;
                }
            }
        }
        inode.i_size = new_size as u32;
        inode.i_blocks = inode.i_blocks.saturating_sub(freed * (BS / 512) as u32);
        tx.write_inode(ino, &inode)?;
        tx.commit()?;
        self.discard_pages(ino, inode.i_generation, new_size);
        Ok(())
    }

    /// Пишет `data` в файл `ino` с `offset`, аллоцируя блоки и увеличивая
    pub fn write_file(&self, ino: u32, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if data.is_empty() {
            return Ok(0);
        }
        // `i_size` — 32-битное поле: запись за 4 ГиБ завернула бы `i_size` и
        if offset.saturating_add(data.len() as u64) > u32::MAX as u64 {
            return Err(FsError::FileTooBig);
        }
        // 64 data-блока на Tx — данные больше не журналируются, поэтому лимит
        // WAL должен вмещать только метаблоки.
        const TX_DATA_BLOCKS: usize = 64;

        let mut written = 0usize;
        let mut pos = offset;
        while written < data.len() {
            {
                let start = written;
                let mut tx = Tx::new(self);
                let mut inode = tx.read_inode(ino)?;
                // Блоки данных есть только у обычных файлов (см. `truncate_file`):
                if !inode.is_reg() {
                    return Err(FsError::Corrupt);
                }

                let mut blocks_touched = 0usize;
                while written < data.len() && blocks_touched < TX_DATA_BLOCKS {
                    let lbn = pos / BS as u64;
                    let within = (pos % BS as u64) as usize;
                    let blk = tx.map_or_alloc(&mut inode, lbn)?;
                    let chunk = core::cmp::min(BS - within, data.len() - written);
                    {
                        let full = within == 0 && chunk == BS;
                        let b = tx.data_block(blk as u64, full)?;
                        b[within..within + chunk].copy_from_slice(&data[written..written + chunk]);
                    }
                    written += chunk;
                    pos += chunk as u64;
                    blocks_touched += 1;
                }
                if pos > inode.i_size as u64 {
                    inode.i_size = pos as u32;
                }
                tx.write_inode(ino, &inode)?;
                tx.commit()?;
                self.update_cached(
                    ino,
                    inode.i_generation,
                    offset + start as u64,
                    &data[start..written],
                );
            }
            // Транзакция отпустила tx_lock: можно уступить CPU между чанками.
            crate::task::scheduler::cooperative_checkpoint();
        }
        Ok(written)
    }
}

// ─── адаптеры VfsNode ───────────────────────────────────────────────────────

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

/// Пишет `(uid, gid)` в inode. ext2 хранит оба как `u16`, поэтому не
/// должен стать владельцем 4464.
fn ext2_set_owner(fs: &Arc<Ext2Fs>, ino: u32, uid: u32, gid: u32) -> VfsResult<()> {
    if uid > u16::MAX as u32 || gid > u16::MAX as u32 {
        return Err(VfsError::InvalidArgument);
    }
    fs.set_inode_owner(ino, uid as u16, gid as u16)
        .map_err(fs_to_vfs)
}

struct Ext2Dir {
    fs: Arc<Ext2Fs>,
    ino: u32,
    name: String,
    /// Размер, снятый при создании узла (после успешного чтения inode). Фоллбэк
    cached_size: u64,
    generation: u32,
}

impl Ext2Dir {
    fn key(&self) -> notify::Key {
        (
            Arc::as_ptr(&self.fs) as usize,
            self.ino as u64,
            self.generation,
        )
    }
}
impl VfsNode for Ext2Dir {
    fn watch_key(&self) -> Option<notify::Key> {
        Some(self.key())
    }
    fn times(&self) -> Option<FileTimes> {
        self.fs.node_times(self.ino, self.generation)
    }
    fn set_times(&self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) -> VfsResult<()> {
        self.fs
            .set_inode_times(self.ino, self.generation, atime, mtime, ctime)
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_directory(&self) -> bool {
        true
    }
    fn fs_ino(&self) -> u64 {
        self.ino as u64
    }
    fn mode(&self) -> u32 {
        self.fs.node_mode(self.ino, 0o755)
    }
    fn owner(&self) -> (u32, u32) {
        self.fs.node_owner(self.ino)
    }
    fn set_mode(&self, mode: u32) -> VfsResult<()> {
        self.fs.set_inode_mode(self.ino, mode).map_err(fs_to_vfs)
    }
    fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()> {
        ext2_set_owner(&self.fs, self.ino, uid, gid)
    }
    fn fs_stat(&self) -> Option<FsStat> {
        let sb = self.fs.superblock();
        Some(FsStat {
            block_size: BS as u64,
            blocks_total: sb.s_blocks_count as u64,
            blocks_free: sb.s_free_blocks_count as u64,
            inodes_total: sb.s_inodes_count as u64,
            inodes_free: sb.s_free_inodes_count as u64,
        })
    }
    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        let entries = self.fs.read_dir_entries(self.ino).map_err(fs_to_vfs)?;
        let mut out = Vec::new();
        for (name, ino) in entries {
            if name == "." || name == ".." {
                continue;
            }
            let node = Ext2Fs::node_for(&self.fs, ino, &name, self.key()).map_err(fs_to_vfs)?;
            out.push(node);
        }
        Ok(out)
    }
    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        let ino = self.fs.lookup_entry(self.ino, name).map_err(fs_to_vfs)?;
        Ext2Fs::node_for(&self.fs, ino, name, self.key()).map_err(fs_to_vfs)
    }
    fn create_dir(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        let ino = self.fs.create(self.ino, name, true).map_err(fs_to_vfs)?;
        notify::emit(self.key(), notify::CREATE | notify::ISDIR, name);
        Ext2Fs::node_for(&self.fs, ino, name, self.key()).map_err(fs_to_vfs)
    }
    fn create_file(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        let ino = self.fs.create(self.ino, name, false).map_err(fs_to_vfs)?;
        notify::emit(self.key(), notify::CREATE, name);
        Ext2Fs::node_for(&self.fs, ino, name, self.key()).map_err(fs_to_vfs)
    }
    /// `ln -s`: байты цели сохраняются дословно.
    fn create_symlink(&self, name: &str, target: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
        let ino = self
            .fs
            .create_symlink(self.ino, name, target)
            .map_err(fs_to_vfs)?;
        notify::emit(self.key(), notify::CREATE, name);
        Ext2Fs::node_for(&self.fs, ino, name, self.key()).map_err(fs_to_vfs)
    }
    /// `ln` (хардлинк): второе имя для inode цели, никогда не копия.
    fn link(&self, name: &str, target: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
        if self.fs_identity() != target.fs_identity() {
            return Err(VfsError::NotSupported);
        }
        let ino = target.fs_ino();
        if ino == 0 || ino > u32::MAX as u64 {
            return Err(VfsError::InvalidArgument);
        }
        self.fs
            .link(self.ino, name, ino as u32)
            .map_err(fs_to_vfs)?;
        notify::emit(self.key(), notify::CREATE, name);
        Ext2Fs::node_for(&self.fs, ino as u32, name, self.key()).map_err(fs_to_vfs)
    }
    fn fs_identity(&self) -> u64 {
        Arc::as_ptr(&self.fs) as u64
    }
    fn nlink(&self) -> u64 {
        self.fs
            .read_inode(self.ino)
            .map(|i| i.i_links_count as u64)
            .unwrap_or(1)
    }
    fn remove(&self, name: &str) -> VfsResult<()> {
        self.fs.unlink(self.ino, name).map_err(fs_to_vfs)
    }
    fn sync(&self) {
        self.fs.sync()
    }
    fn size(&self) -> u64 {
        match self.fs.read_inode(self.ino) {
            Ok(i) => i.i_size as u64,
            Err(_) => self.cached_size,
        }
    }
}

struct Ext2File {
    parent: notify::Key,
    fs: Arc<Ext2Fs>,
    ino: u32,
    name: String,
    /// См. `Ext2Dir::cached_size`.
    cached_size: u64,
    generation: u32,
}

impl Ext2File {
    fn modified(&self) {
        if let Some(key) = self.lock_identity() {
            notify::emit(key, notify::MODIFY, "");
        }
        notify::emit(self.parent, notify::MODIFY, &self.name);
    }
}
impl VfsNode for Ext2File {
    fn pin_file_page(&self, index: u64) -> VfsResult<crate::vfs::SharedPage> {
        self.fs
            .pin_page(self.ino, self.generation, index)
            .map_err(fs_to_vfs)
    }
    fn sync_file(&self) -> VfsResult<()> {
        self.fs
            .flush_pages(self.ino, self.generation)
            .map_err(fs_to_vfs)
    }
    fn lock_identity(&self) -> Option<(usize, u64, u32)> {
        Some((
            Arc::as_ptr(&self.fs) as usize,
            self.ino as u64,
            self.generation,
        ))
    }
    fn times(&self) -> Option<FileTimes> {
        self.fs.node_times(self.ino, self.generation)
    }
    fn set_times(&self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) -> VfsResult<()> {
        self.fs
            .set_inode_times(self.ino, self.generation, atime, mtime, ctime)
    }
    fn fs_identity(&self) -> u64 {
        Arc::as_ptr(&self.fs) as u64
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_directory(&self) -> bool {
        false
    }
    fn fs_ino(&self) -> u64 {
        self.ino as u64
    }
    fn mode(&self) -> u32 {
        self.fs.node_mode(self.ino, 0o644)
    }
    fn owner(&self) -> (u32, u32) {
        self.fs.node_owner(self.ino)
    }
    fn set_mode(&self, mode: u32) -> VfsResult<()> {
        self.fs.set_inode_mode(self.ino, mode).map_err(fs_to_vfs)
    }
    fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()> {
        ext2_set_owner(&self.fs, self.ino, uid, gid)
    }
    fn fs_stat(&self) -> Option<FsStat> {
        let sb = self.fs.superblock();
        Some(FsStat {
            block_size: BS as u64,
            blocks_total: sb.s_blocks_count as u64,
            blocks_free: sb.s_free_blocks_count as u64,
            inodes_total: sb.s_inodes_count as u64,
            inodes_free: sb.s_free_inodes_count as u64,
        })
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        self.fs.read_file(self.ino, offset, buf).map_err(fs_to_vfs)
    }
    fn write(&self, offset: u64, buf: &[u8]) -> VfsResult<usize> {
        let n = self
            .fs
            .write_file(self.ino, offset, buf)
            .map_err(fs_to_vfs)?;
        if n > 0 {
            self.modified();
        }
        Ok(n)
    }
    fn truncate(&self, size: u64) -> VfsResult<()> {
        self.fs.truncate_file(self.ino, size).map_err(fs_to_vfs)?;
        self.modified();
        Ok(())
    }
    fn sync(&self) {
        self.fs.sync()
    }
    /// `i_links_count` в обе стороны: файл с хардлинками сообщает число имён,
    fn nlink(&self) -> u64 {
        self.fs
            .read_inode(self.ino)
            .map(|i| i.i_links_count as u64)
            .unwrap_or(1)
    }
    fn size(&self) -> u64 {
        match self.fs.read_inode(self.ino) {
            Ok(i) => i.i_size as u64,
            Err(_) => self.cached_size,
        }
    }
}

/// Симлинк (ext2 `S_IFLNK`).
/// `NotSupported`, потому что у *fast*-ссылки эти байты — текст цели в `i_block`,
struct Ext2Symlink {
    fs: Arc<Ext2Fs>,
    ino: u32,
    name: String,
    /// См. `Ext2Dir::cached_size`.
    cached_size: u64,
    generation: u32,
}

impl Ext2Symlink {
    /// Цель ссылки ровно как хранится (без хвостового NUL), либо `None`, если
    fn target_bytes(&self) -> Option<Vec<u8>> {
        self.fs.read_symlink(self.ino).ok()
    }
}

impl VfsNode for Ext2Symlink {
    fn times(&self) -> Option<FileTimes> {
        self.fs.node_times(self.ino, self.generation)
    }
    fn set_times(&self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) -> VfsResult<()> {
        self.fs
            .set_inode_times(self.ino, self.generation, atime, mtime, ctime)
    }
    fn fs_identity(&self) -> u64 {
        Arc::as_ptr(&self.fs) as u64
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_directory(&self) -> bool {
        false
    }
    /// Подключено к механике ссылок VFS: `readlink(2)`, `lstat` и `d_type`
    /// ветвятся по этому, а `vfs::lookup_path_walk` следует по ссылке только
    fn is_symlink(&self) -> bool {
        true
    }
    /// Сохранённая цель. VFS моделирует цели как `String` (пути ядра везде
    fn read_link(&self) -> Option<String> {
        self.target_bytes()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }
    fn fs_ino(&self) -> u64 {
        self.ino as u64
    }
    fn mode(&self) -> u32 {
        self.fs.node_mode(self.ino, 0o777)
    }
    fn owner(&self) -> (u32, u32) {
        self.fs.node_owner(self.ino)
    }
    fn set_mode(&self, mode: u32) -> VfsResult<()> {
        self.fs.set_inode_mode(self.ino, mode).map_err(fs_to_vfs)
    }
    fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()> {
        ext2_set_owner(&self.fs, self.ino, uid, gid)
    }
    fn fs_stat(&self) -> Option<FsStat> {
        let sb = self.fs.superblock();
        Some(FsStat {
            block_size: BS as u64,
            blocks_total: sb.s_blocks_count as u64,
            blocks_free: sb.s_free_blocks_count as u64,
            inodes_total: sb.s_inodes_count as u64,
            inodes_free: sb.s_free_inodes_count as u64,
        })
    }
    fn nlink(&self) -> u64 {
        self.fs
            .read_inode(self.ino)
            .map(|i| i.i_links_count as u64)
            .unwrap_or(1)
    }
    fn size(&self) -> u64 {
        match self.fs.read_inode(self.ino) {
            Ok(i) => i.i_size as u64,
            Err(_) => self.cached_size,
        }
    }
}

/// Inode вида, который этот писатель не создаёт (device-узел чужого образа,
struct Ext2Opaque {
    fs: Arc<Ext2Fs>,
    ino: u32,
    name: String,
    /// См. `Ext2Dir::cached_size`.
    cached_size: u64,
    generation: u32,
}

impl VfsNode for Ext2Opaque {
    fn times(&self) -> Option<FileTimes> {
        self.fs.node_times(self.ino, self.generation)
    }
    fn set_times(&self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) -> VfsResult<()> {
        self.fs
            .set_inode_times(self.ino, self.generation, atime, mtime, ctime)
    }
    fn fs_identity(&self) -> u64 {
        Arc::as_ptr(&self.fs) as u64
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_directory(&self) -> bool {
        false
    }
    fn fs_ino(&self) -> u64 {
        self.ino as u64
    }
    fn mode(&self) -> u32 {
        self.fs.node_mode(self.ino, 0o644)
    }
    fn owner(&self) -> (u32, u32) {
        self.fs.node_owner(self.ino)
    }
    fn set_mode(&self, mode: u32) -> VfsResult<()> {
        self.fs.set_inode_mode(self.ino, mode).map_err(fs_to_vfs)
    }
    fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()> {
        ext2_set_owner(&self.fs, self.ino, uid, gid)
    }
    fn size(&self) -> u64 {
        self.cached_size
    }
}
