//! Общие страницы обычных файлов. Ключ различает поколения inode, включая
//! повторное использование номера после unlink. PMM-ссылка кэша независима
//! от ссылок PTE; удаление имени не освобождает память активных отображений.
use super::{BTreeMap, Ext2Fs, FsError, Tx, Vec, BS};
use crate::memory::{pmm, vmm};
use crate::vfs::SharedPage;

pub(super) type Cache = BTreeMap<(u32, u32, u64), SharedPage>;
const MAX_PAGES: usize = 4096;
const _: () = assert!(BS == crate::memory::layout::PAGE_SIZE as usize);

impl Ext2Fs {
    pub(super) fn pin_page(
        &self,
        ino: u32,
        generation: u32,
        index: u64,
    ) -> Result<SharedPage, FsError> {
        let pos = index.checked_mul(BS as u64).ok_or(FsError::FileTooBig)?;
        let mut images = self.tx_lock.lock();
        // После публикации общей страницы запись возможна в обход write_file.
        images.retain(|(i, _, _)| *i != ino);
        let inode = self.read_inode(ino)?;
        if !inode.is_reg()
            || inode.i_generation != generation
            || inode.i_links_count == 0
            || pos >= inode.i_size as u64
        {
            return Err(FsError::NotFound);
        }
        let key = (ino, generation, index);
        {
            let cache = self.shared.lock();
            if let Some(page) = cache.get(&key) {
                return Ok(SharedPage::pin(page.0));
            }
            if cache.len() >= MAX_PAGES {
                return Err(FsError::OutOfSpace);
            }
        }
        let frame = pmm::alloc_frame().ok_or(FsError::OutOfSpace)?;
        let page = SharedPage::pin(frame);
        // SAFETY: до вставки в кэш только мы обращаемся к кадру через прямое отображение.
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(vmm::phys_to_virt(frame) as *mut u8, BS) };
        bytes.fill(0);
        self.read_file(ino, pos, bytes)?;
        self.shared.lock().insert(key, page);
        Ok(SharedPage::pin(frame))
    }

    pub(super) fn read_cached(&self, ino: u32, generation: u32, pos: u64, buf: &mut [u8]) -> bool {
        let cache = self.shared.lock();
        let Some(page) = cache.get(&(ino, generation, pos / BS as u64)) else {
            return false;
        };
        // SAFETY: read_file ограничил чтение одним блоком; на единственном CPU
        // спинлок удерживает кадр и исключает запись из userland при копировании.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (vmm::phys_to_virt(page.0) as *const u8).add(pos as usize % BS),
                buf.as_mut_ptr(),
                buf.len(),
            );
        }
        true
    }

    pub(super) fn update_cached(&self, ino: u32, generation: u32, mut pos: u64, mut data: &[u8]) {
        let cache = self.shared.lock();
        if cache.is_empty() {
            return;
        }
        while !data.is_empty() {
            let within = pos as usize % BS;
            let n = data.len().min(BS - within);
            if let Some(page) = cache.get(&(ino, generation, pos / BS as u64)) {
                // SAFETY: кэш держит кадр, запись ограничена концом страницы.
                unsafe {
                    core::ptr::copy(
                        data.as_ptr(),
                        (vmm::phys_to_virt(page.0) as *mut u8).add(within),
                        n,
                    );
                }
            }
            pos += n as u64;
            data = &data[n..];
        }
    }

    pub(super) fn discard_pages(&self, ino: u32, generation: u32, size: u64) {
        let mut cache = self.shared.lock();
        cache.retain(|&(i, g, index), page| {
            if (i, g) != (ino, generation) {
                return true;
            }
            let start = index * BS as u64;
            if start >= size {
                return false;
            }
            let keep = (size - start) as usize;
            if keep < BS {
                // SAFETY: до выхода из retain кадр удерживает SharedPage, а лок кэша
                // исключает доступ через пользовательское отображение на единственном CPU.
                unsafe {
                    core::ptr::write_bytes(
                        (vmm::phys_to_virt(page.0) as *mut u8).add(keep),
                        0,
                        BS - keep,
                    );
                }
            }
            true
        });
    }

    pub(super) fn flush_pages(&self, ino: u32, generation: u32) -> Result<(), FsError> {
        let keys: Vec<_> = self
            .shared
            .lock()
            .range((ino, generation, 0)..=(ino, generation, u64::MAX))
            .map(|(key, _)| *key)
            .collect();
        // Как write_file, объединяем до 64 data-блоков в одну WAL-транзакцию.
        // Иначе munmap выходного ELF линкера требует барьера на каждые 4 КиБ.
        // Разреженные серии разделяем: у далёких страниц могут быть разные
        // косвенные блоки, и метаданные всех страниц не поместятся в журнал.
        for batch in keys
            .chunk_by(|a, b| b.2 == a.2 + 1)
            .flat_map(|run| run.chunks(64))
        {
            let mut tx = Tx::new(self);
            let mut inode = tx.read_inode(ino)?;
            if inode.i_generation != generation || inode.i_links_count == 0 || !inode.is_reg() {
                continue;
            }
            let mut written = Vec::new();
            for &key in batch {
                let pos = key.2 * BS as u64;
                if pos >= inode.i_size as u64 {
                    continue;
                }
                let n = BS.min((inode.i_size as u64 - pos) as usize);
                let mut bytes = [0; BS];
                if !self.read_cached(ino, generation, pos, &mut bytes[..n]) {
                    continue;
                }
                let blk = tx.map_or_alloc(&mut inode, key.2)?;
                tx.data_block(blk as u64, true)?.copy_from_slice(&bytes);
                written.push(key);
            }
            tx.write_inode(ino, &inode)?;
            tx.commit()?;
            let mut cache = self.shared.lock();
            for key in written {
                if cache.get(&key).is_some_and(|p| pmm::cow_refs(p.0) == 1) {
                    cache.remove(&key);
                }
            }
        }
        self.dev.flush().map_err(|_| FsError::IoError)
    }
}
