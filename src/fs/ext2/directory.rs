//! Операции с каталогами, создание и удаление имён, симлинки и хардлинки.

use super::*;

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
        if name.len() > 255 {
            return self.scan_entry(dir_ino, name);
        }
        let key = (dir_ino, String::from(name));
        let epoch = {
            let cache = self.metadata.lock();
            if let Some(hit) = cache.names.get(&key) {
                return hit.ok_or(FsError::NotFound);
            }
            cache.epoch
        };
        let result = self.scan_entry(dir_ino, name);
        if matches!(result, Ok(_) | Err(FsError::NotFound)) {
            let mut cache = self.metadata.lock();
            if cache.accepts(epoch) {
                if cache.names.len() >= 2048 {
                    cache.names.pop_first();
                }
                cache.names.insert(key, result.ok());
            }
        }
        result
    }

    fn scan_entry(&self, dir_ino: u32, name: &str) -> Result<u32, FsError> {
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

    /// Меняем только имя записи. Родитель остаётся тем же, поэтому у каталога
    /// сохраняются `..` и счётчики ссылок. Возвращаем ISDIR для уведомлений.
    pub(super) fn rename_new(&self, parent: u32, old: &str, new: &str) -> Result<bool, FsError> {
        self.check_new_entry(parent, new)?;
        let mut tx = Tx::new(self);
        let dir_inode = tx.read_inode(parent)?;
        if !dir_inode.is_dir() || matches!(old, "" | "." | "..") {
            return Err(FsError::NotFound);
        }
        for lbn in 0..self.dir_blocks(&dir_inode)? {
            let Some(blk) = inode::block_for_offset(self, &dir_inode, lbn * BS as u64)? else {
                continue;
            };
            let Some((ino, _)) = dir::find(tx.block(blk as u64)?, old)? else {
                continue;
            };
            let is_dir = tx.read_inode(ino)?.is_dir();
            dir::remove_from_block(tx.block(blk as u64)?, old)?;
            // Повторная проверка отсутствия цели под тем же tx_lock.
            Self::insert_dirent(&mut tx, parent, new, ino)?;
            tx.commit()?;
            return Ok(is_dir);
        }
        Err(FsError::NotFound)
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
            *tx.directory_count(new_ino) += 1;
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
            let count = tx.directory_count(child_ino);
            *count = count.saturating_sub(1);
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
}
