//! Чтение, усечение и запись файлов с учётом кэша MAP_SHARED.

use super::*;

impl Ext2Fs {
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
                let max = self.dev.sequential_read_len(&buf[done..to_read]) / BS;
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
                    buf[done..done + chunk].fill(0);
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
        // Усечение допустимо только для обычных файлов: короткая ссылка
        // хранит в i_block байты пути, которые нельзя считать номерами блоков.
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
        let old_nblocks = old_size.div_ceil(BS as u64);
        let new_nblocks = new_size.div_ceil(BS as u64);
        let mut freed: u32 = 0;
        for lbn in new_nblocks..old_nblocks {
            freed += tx.clear_mapping(&mut inode, lbn)?;
        }
        // При усечении внутри блока обнулить его хвост, не заполняя дыру.
        let tail = (new_size % BS as u64) as usize;
        if tail != 0 {
            if let Some(blk) = inode::block_for_offset(tx.fs, &inode, new_size)? {
                let b = tx.data_block(blk as u64, false)?;
                b[tail..].fill(0);
            }
        }
        inode.i_size = new_size as u32;
        inode.i_blocks = inode.i_blocks.saturating_sub(freed * (BS / 512) as u32);
        tx.write_inode(ino, &inode)?;
        tx.commit()?;
        self.discard_pages(ino, inode.i_generation, new_size);
        Ok(())
    }

    /// Пишет `data` с `offset`, выделяя блоки и увеличивая `i_size` по необходимости.
    pub fn write_file(&self, ino: u32, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if data.is_empty() {
            return Ok(0);
        }
        // В этом драйвере `i_size` — 32-битное поле.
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
