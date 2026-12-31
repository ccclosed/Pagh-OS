//! Изменение блоков и inode под tx_lock. Порядок полей Tx важен для замера IF.

use super::*;
use spin::MutexGuard;

enum BlockKind {
    Metadata,
    FileData { overwrite: bool },
}

/// Грязные блоки и копии sb/gds. Публикация только после успешного commit.
pub(super) struct Tx<'a> {
    pub(super) fs: &'a Ext2Fs,
    // Fields drop in declaration order: sample IF before releasing tx_lock.
    #[cfg(feature = "lx_selftest")]
    _if_probe: Ext2IfProbe,
    /// Держится всё время жизни Tx, включая commit и публикацию, не меняя IF.
    _tx_guard: MutexGuard<'a, ImageCache>,
    sb: Ext2SuperBlock,
    gds: Vec<Ext2GroupDesc>,
    changed: ::alloc::collections::BTreeSet<u32>,
    dirty: BTreeMap<u64, Vec<u8>>,
    /// Номера блоков данных файла в `dirty` (ordered mode).
    data: ::alloc::collections::BTreeSet<u64>,
}

impl<'a> Tx<'a> {
    /// Счётчик подкаталогов относится к группе самого каталога.
    pub(super) fn directory_count(&mut self, ino: u32) -> &mut u16 {
        let group = ((ino - 1) / self.sb.s_inodes_per_group) as usize;
        &mut self.gds[group].bg_used_dirs_count
    }

    pub(super) fn new(fs: &'a Ext2Fs) -> Self {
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
            changed: Default::default(),
            dirty: BTreeMap::new(),
            data: ::alloc::collections::BTreeSet::new(),
        }
    }

    /// Получить единственную рабочую копию блока. При полном перезаписывании
    /// данных можно пропустить чтение, но уже внесённые правки терять нельзя.
    fn staged(&mut self, blk: u64, kind: BlockKind) -> Result<&mut Vec<u8>, FsError> {
        use ::alloc::collections::btree_map::Entry;
        let block = match self.dirty.entry(blk) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let bytes = if matches!(kind, BlockKind::FileData { overwrite: true }) {
                    vec![0; BS]
                } else {
                    self.fs.read_fs_block(blk)?
                };
                entry.insert(bytes)
            }
        };
        if matches!(kind, BlockKind::FileData { .. }) {
            self.data.insert(blk);
        }
        Ok(block)
    }

    pub(super) fn block(&mut self, blk: u64) -> Result<&mut Vec<u8>, FsError> {
        self.staged(blk, BlockKind::Metadata)
    }

    /// Данные файла записываются до публикации метаданных в WAL.
    pub(super) fn data_block(
        &mut self,
        blk: u64,
        full_overwrite: bool,
    ) -> Result<&mut Vec<u8>, FsError> {
        self.staged(
            blk,
            BlockKind::FileData {
                overwrite: full_overwrite,
            },
        )
    }

    /// Выделяет обнулённый data-блок из первой группы со свободным блоком.
    pub(super) fn alloc_zeroed_block(&mut self) -> Result<u32, FsError> {
        let bpg = self.sb.s_blocks_per_group;
        let first = self.sb.s_first_data_block;
        for g in 0..self.gds.len() {
            if self.gds[g].bg_free_blocks_count == 0 {
                continue;
            }
            let bbm = self.gds[g].bg_block_bitmap as u64;
            let limit = self.sb.s_blocks_count;
            let bm = self.block(bbm)?;
            let Some(bit) = alloc::alloc_bit(bm) else {
                // При расхождении со счётчиком считаем группу заполненной.
                self.gds[g].bg_free_blocks_count = 0;
                continue;
            };
            let blk = first + g as u32 * bpg + bit;
            if blk >= limit {
                // Последняя группа может быть неполной. Откатить бит за её границей.
                alloc::clear_bit(bm, bit);
                self.gds[g].bg_free_blocks_count = 0;
                continue;
            }
            self.sb.s_free_blocks_count = self.sb.s_free_blocks_count.saturating_sub(1);
            self.gds[g].bg_free_blocks_count = self.gds[g].bg_free_blocks_count.saturating_sub(1);
            self.block(blk as u64)?.fill(0);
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
        if alloc::clear_bit(self.block(bbm)?, bit) {
            self.sb.s_free_blocks_count += 1;
            self.gds[g].bg_free_blocks_count += 1;
        }
        Ok(())
    }

    /// Выделяет inode из первой группы со свободным слотом.
    pub(super) fn alloc_new_inode(&mut self) -> Result<u32, FsError> {
        let ipg = self.sb.s_inodes_per_group;
        for g in 0..self.gds.len() {
            if self.gds[g].bg_free_inodes_count == 0 {
                continue;
            }
            let ibm = self.gds[g].bg_inode_bitmap as u64;
            let limit = self.sb.s_inodes_count;
            let bm = self.block(ibm)?;
            let Some(bit) = alloc::alloc_bit(bm) else {
                self.gds[g].bg_free_inodes_count = 0;
                continue;
            };
            let ino = g as u32 * ipg + bit + 1;
            if ino > limit {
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

    pub(super) fn free_inode_bit(&mut self, ino: u32) -> Result<(), FsError> {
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
        if alloc::clear_bit(self.block(ibm)?, bit) {
            self.sb.s_free_inodes_count += 1;
            self.gds[g].bg_free_inodes_count += 1;
        }
        Ok(())
    }

    pub(super) fn fresh_inode(&mut self, ino: u32) -> Result<Ext2Inode, FsError> {
        let mut inode = Ext2Inode::zeroed();
        inode.i_generation = self.read_inode(ino)?.i_generation.wrapping_add(1);
        let now = FileTimes::now().ctime.min(i32::MAX as i64) as u32;
        inode.i_atime = now;
        inode.i_mtime = now;
        inode.i_ctime = now;
        Ok(inode)
    }

    pub(super) fn read_inode(&mut self, ino: u32) -> Result<Ext2Inode, FsError> {
        let (block, off) = inode_location(&self.sb, &self.gds, ino)?;
        let buf = self.block(block)?;
        // SAFETY: inode_location проверяет номер и вычисляет слот внутри блока BS.
        Ok(unsafe { read_struct::<Ext2Inode>(&buf[off..]) })
    }

    pub(super) fn write_inode(&mut self, ino: u32, inode: &Ext2Inode) -> Result<(), FsError> {
        let (block, off) = inode_location(&self.sb, &self.gds, ino)?;
        self.changed.insert(ino);
        self._tx_guard.retain(|(i, _, _)| *i != ino);
        let b = self.block(block)?;
        // SAFETY: inode_location проверяет номер и вычисляет слот внутри блока BS.
        unsafe { write_struct(&mut b[off..], inode) };
        Ok(())
    }

    /// Освободить блок данных и опустевшие блоки указателей. Вернуть их общее число.
    pub(super) fn clear_mapping(
        &mut self,
        inode: &mut Ext2Inode,
        lbn: u64,
    ) -> Result<u32, FsError> {
        let Some(path) = runs::block_path::<BS>(lbn) else {
            return Ok(0);
        };
        let root = inode.i_block[path.root];
        if root == 0 {
            return Ok(0);
        }
        let (empty, freed) = self.clear_slot(root, path.slots())?;
        if empty {
            self.free_data_block(root)?;
            inode.i_block[path.root] = 0;
            return Ok(freed + 1);
        }
        Ok(freed)
    }

    /// Вернуть (можно освободить сам блок, число уже освобождённых потомков).
    /// Пустой путь означает лист данных, который освобождает вызывающий.
    fn clear_slot(&mut self, block: u32, slots: &[usize]) -> Result<(bool, u32), FsError> {
        let Some((&slot, tail)) = slots.split_first() else {
            return Ok((true, 0));
        };
        let child = read_u32(self.block(block as u64)?, slot * 4);
        let mut freed = 0;
        if child != 0 {
            let (empty, count) = self.clear_slot(child, tail)?;
            freed = count;
            if empty {
                self.free_data_block(child)?;
                write_u32(self.block(block as u64)?, slot * 4, 0);
                freed += 1;
            }
        }
        let empty = self.block(block as u64)?.iter().all(|&b| b == 0);
        Ok((empty, freed))
    }

    /// Достроить недостающую часть пути, учитывая и данные, и блоки указателей
    /// в `i_blocks` (единица учёта ext2 — сектор 512 байт).
    pub(super) fn map_or_alloc(&mut self, inode: &mut Ext2Inode, lbn: u64) -> Result<u32, FsError> {
        let path = runs::block_path::<BS>(lbn).ok_or(FsError::OutOfSpace)?;
        let mut block = inode.i_block[path.root];
        if block == 0 {
            block = self.alloc_zeroed_block()?;
            inode.i_block[path.root] = block;
            inode.i_blocks += (BS / 512) as u32;
        }
        for &slot in path.slots() {
            block = self.map_indirect(inode, block, slot)?;
        }
        Ok(block)
    }

    fn map_indirect(
        &mut self,
        inode: &mut Ext2Inode,
        ind_block: u32,
        slot: usize,
    ) -> Result<u32, FsError> {
        let cur = read_u32(self.block(ind_block as u64)?, slot * 4);
        if cur != 0 {
            return Ok(cur);
        }
        let nb = self.alloc_zeroed_block()?;
        inode.i_blocks += (BS / 512) as u32;
        let b = self.block(ind_block as u64)?;
        write_u32(b, slot * 4, nb);
        Ok(nb)
    }

    /// Освобождает все data- и indirect-блоки, на которые ссылается `inode`.
    /// Применимо только к обычным файлам и каталогам.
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
    /// Длинная символьная ссылка владеет ровно одним блоком в `i_block[0]`.
    pub(super) fn free_inode_blocks(&mut self, inode: &Ext2Inode) -> Result<(), FsError> {
        if inode.is_symlink() {
            // Для inline-цели i_block содержит байты пути. Формат задаёт i_blocks.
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

    /// Обновить sb и дескрипторы, записать данные, затем метаданные в WAL.
    pub(super) fn commit(mut self) -> Result<(), FsError> {
        // tx_lock сериализует писателей. На диске уже могут измениться блоки,
        // даже если commit вернёт ошибку. Старый промах не должен заполнить кэш.
        {
            let mut cache = self.fs.metadata.lock();
            cache.epoch = cache.epoch.wrapping_add(1);
            for ino in &self.changed {
                cache.inodes.remove(ino);
                // При изменении каталога сбрасываем и отрицательные ответы.
                while let Some((dir, name)) = cache
                    .names
                    .range((*ino, String::new())..)
                    .next()
                    .map(|(k, _)| k.clone())
                {
                    if dir != *ino {
                        break;
                    }
                    cache.names.remove(&(dir, name));
                }
            }
        }
        let fs = self.fs;
        let result = self.commit_blocks();
        let mut cache = fs.metadata.lock();
        cache.epoch = cache.epoch.wrapping_add(1);
        result
    }

    fn commit_blocks(&mut self) -> Result<(), FsError> {
        {
            let sb = self.sb;
            let b0 = self.block(0)?;
            // SAFETY: суперблок целиком помещается в блок 0 по SUPERBLOCK_OFFSET.
            unsafe { write_struct(&mut b0[SUPERBLOCK_OFFSET..], &sb) };
        }
        {
            let gd_size = core::mem::size_of::<Ext2GroupDesc>();
            for g in 0..self.gds.len() {
                let gd = self.gds[g];
                let blk = 1 + (g * gd_size / BS) as u64;
                let off = (g * gd_size) % BS;
                let b = self.block(blk)?;
                // SAFETY: размер дескриптора делит BS, запись помещается в блок.
                unsafe { write_struct(&mut b[off..], &gd) };
            }
        }

        // Данные файла идут сразу на финальное место ДО коммита транзакции
        for (blk, data) in self.dirty.iter() {
            if self.data.contains(blk) {
                Ext2Fs::write_fs_block_direct(&*self.fs.dev, *blk, data)?;
            }
        }
        // Остальные (метаданные) грязные блоки отдаём журналу одной транзакцией.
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
        inner.gds = core::mem::take(&mut self.gds);
        Ok(())
    }
}
