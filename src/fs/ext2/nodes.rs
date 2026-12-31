//! Адаптеры VFS. Тип inode выбирает набор допустимых операций.

use super::*;

impl Ext2Fs {
    fn node_size(&self, ino: u32, fallback: u64) -> u64 {
        match self.read_inode(ino) {
            Ok(i) => i.i_size as u64,
            Err(_) => fallback,
        }
    }

    fn node_links(&self, ino: u32) -> u64 {
        self.read_inode(ino)
            .map(|i| i.i_links_count as u64)
            .unwrap_or(1)
    }

    fn volume_stat(&self) -> FsStat {
        let sb = self.superblock();
        FsStat {
            block_size: BS as u64,
            blocks_total: sb.s_blocks_count as u64,
            blocks_free: sb.s_free_blocks_count as u64,
            inodes_total: sb.s_inodes_count as u64,
            inodes_free: sb.s_free_inodes_count as u64,
        }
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
    /// Быстрая ссылка хранит текст в i_block, поэтому ей нужен отдельный узел.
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
}

/// Отвергнуть uid/gid, которые не помещаются в 16-битные поля inode.
fn ext2_set_owner(fs: &Arc<Ext2Fs>, ino: u32, uid: u32, gid: u32) -> VfsResult<()> {
    if uid > u16::MAX as u32 || gid > u16::MAX as u32 {
        return Err(VfsError::InvalidArgument);
    }
    fs.set_inode_owner(ino, uid as u16, gid as u16)
        .map_err(fs_to_vfs)
}

/// Общие методы VFS для всех типов inode. Конкретные операции остаются в
/// отдельных impl: содержимое быстрой ссылки нельзя читать как карту блоков.
macro_rules! inode_metadata {
    ($fallback:expr) => {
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
        fn fs_ino(&self) -> u64 {
            self.ino as u64
        }
        fn mode(&self) -> u32 {
            self.fs.node_mode(self.ino, $fallback)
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
    };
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
    inode_metadata!(0o755);
    fn watch_key(&self) -> Option<notify::Key> {
        Some(self.key())
    }
    fn is_directory(&self) -> bool {
        true
    }
    fn fs_stat(&self) -> Option<FsStat> {
        Some(self.fs.volume_stat())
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
    fn rename_new(&self, old: &str, new: &str) -> VfsResult<()> {
        let is_dir = self.fs.rename_new(self.ino, old, new).map_err(fs_to_vfs)?;
        let kind = if is_dir { notify::ISDIR } else { 0 };
        notify::emit(self.key(), notify::DELETE | kind, old);
        notify::emit(self.key(), notify::CREATE | kind, new);
        Ok(())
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
    fn nlink(&self) -> u64 {
        self.fs.node_links(self.ino)
    }
    fn remove(&self, name: &str) -> VfsResult<()> {
        self.fs.unlink(self.ino, name).map_err(fs_to_vfs)
    }
    fn sync(&self) {
        self.fs.sync()
    }
    fn size(&self) -> u64 {
        self.fs.node_size(self.ino, self.cached_size)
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
    inode_metadata!(0o644);
    fn image_snapshot(&self, size: usize) -> VfsResult<Arc<crate::vfs::image::ImageBytes>> {
        use crate::memory::pmm;
        use crate::vfs::image::ImageBytes;
        const LIMIT: usize = 320 * 1024 * 1024;
        // lxrun и pipeline могут входить при IF=0. Владелец tx_lock (например,
        // поток журнала) тогда не получит CPU. При конкуренции читаем обычным
        // путём, как до кэширования, без публикации результата.
        let guard = self.fs.tx_lock.try_lock();
        let inode = self.fs.read_inode(self.ino).map_err(fs_to_vfs)?;
        if !inode.is_reg()
            || inode.i_generation != self.generation
            || inode.i_links_count == 0
            || inode.i_size as usize != size
        {
            return Err(VfsError::NotFound);
        }
        let Some(mut cache) = guard else {
            return ImageBytes::read(self, size);
        };
        let shared = self
            .fs
            .shared
            .lock()
            .range((self.ino, self.generation, 0)..=(self.ino, self.generation, u64::MAX))
            .next()
            .is_some();
        if !shared {
            if let Some(pos) = cache
                .iter()
                .position(|(i, g, b)| *i == self.ino && *g == self.generation && b.len() == size)
            {
                if let Some(entry) = cache.remove(pos) {
                    let bytes = entry.2.clone();
                    cache.push_back(entry);
                    return Ok(bytes);
                }
            }
        }
        // Один большой образ плюс несколько малых. Сначала освобождаем место;
        // уже запущенные процессы сохраняют собственную ссылку Arc.
        while !cache.is_empty()
            && (cache.len() >= 8
                || cache.iter().map(|e| e.2.len()).sum::<usize>() + size > LIMIT
                || pmm::free_frames() < size.div_ceil(BS) + 32768)
        {
            cache.pop_front();
        }
        let bytes = ImageBytes::read(self, size)?;
        if !shared && size <= LIMIT && (size < BS || pmm::free_frames() >= 32768) {
            cache.push_back((self.ino, self.generation, bytes.clone()));
        }
        Ok(bytes)
    }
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
    fn is_directory(&self) -> bool {
        false
    }
    fn fs_stat(&self) -> Option<FsStat> {
        Some(self.fs.volume_stat())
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
        self.fs.node_links(self.ino)
    }
    fn size(&self) -> u64 {
        self.fs.node_size(self.ino, self.cached_size)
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
    inode_metadata!(0o777);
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
    fn fs_stat(&self) -> Option<FsStat> {
        Some(self.fs.volume_stat())
    }
    fn nlink(&self) -> u64 {
        self.fs.node_links(self.ino)
    }
    fn size(&self) -> u64 {
        self.fs.node_size(self.ino, self.cached_size)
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
    inode_metadata!(0o644);
    fn is_directory(&self) -> bool {
        false
    }
    fn size(&self) -> u64 {
        self.cached_size
    }
}
