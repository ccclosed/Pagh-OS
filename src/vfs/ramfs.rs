//! Минимальная in-memory ФС для `/tmp`.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use super::{FileTimes, VfsError, VfsNode, VfsResult};
use crate::memory::{layout, pmm, vmm};
use crate::sync::spinlock::Spinlock;

/// Номера inode ram-узлов начинаются высоко над диапазоном ext2, чтобы пары
static NEXT_INO: AtomicU64 = AtomicU64::new(0x0054_0000);

fn next_ino() -> u64 {
    NEXT_INO.fetch_add(1, Ordering::Relaxed)
}

// ─── каталог ───

pub struct RamDir {
    name: String,
    ino: u64,
    /// Биты прав плюс setuid/setgid/sticky (`chmod(2)`); по умолчанию `0755`.
    mode: AtomicU32,
    /// `(uid, gid)` владельца: созданный не-root процессом узел принадлежит ему,
    owner: Spinlock<(u32, u32)>,
    times: Spinlock<FileTimes>,
    children: Spinlock<BTreeMap<String, Arc<dyn VfsNode>>>,
}

impl RamDir {
    pub fn new(name: &str) -> Self {
        Self::new_with_mode(name, 0o755)
    }

    /// Каталог с явными битами прав: `S_ISVTX` (`0o1000`) на `/tmp` — это
    /// POSIX-контракт общего временного каталога, который проверяет
    pub fn new_with_mode(name: &str, mode: u32) -> Self {
        RamDir {
            name: String::from(name),
            ino: next_ino(),
            mode: AtomicU32::new(mode),
            owner: Spinlock::new((0, 0)),
            times: Spinlock::new(FileTimes::now()),
            children: Spinlock::new(BTreeMap::new()),
        }
    }
}

impl VfsNode for RamDir {
    fn name(&self) -> &str {
        &self.name
    }
    fn is_directory(&self) -> bool {
        true
    }
    fn fs_ino(&self) -> u64 {
        self.ino
    }

    fn mode(&self) -> u32 {
        self.mode.load(Ordering::Relaxed)
    }

    fn owner(&self) -> (u32, u32) {
        *self.owner.lock()
    }

    fn set_mode(&self, mode: u32) -> VfsResult<()> {
        self.mode.store(mode & 0o7777, Ordering::Relaxed);
        Ok(())
    }

    fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()> {
        *self.owner.lock() = (uid, gid);
        Ok(())
    }

    fn times(&self) -> Option<FileTimes> {
        Some(*self.times.lock())
    }

    fn set_times(&self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) -> VfsResult<()> {
        self.times.lock().update(atime, mtime, ctime);
        Ok(())
    }

    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        Ok(self.children.lock().values().cloned().collect())
    }

    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        self.children
            .lock()
            .get(name)
            .cloned()
            .ok_or(VfsError::NotFound)
    }

    fn create_dir(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        if name.is_empty() || name.contains('/') {
            return Err(VfsError::InvalidArgument);
        }
        let mut ch = self.children.lock();
        if ch.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let node = Arc::new(RamDir::new(name)) as Arc<dyn VfsNode>;
        ch.insert(String::from(name), Arc::clone(&node));
        Ok(node)
    }

    fn create_file(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        if name.is_empty() || name.contains('/') {
            return Err(VfsError::InvalidArgument);
        }
        let mut ch = self.children.lock();
        if ch.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let node = Arc::new(RamFile::new(name)) as Arc<dyn VfsNode>;
        ch.insert(String::from(name), Arc::clone(&node));
        Ok(node)
    }

    fn remove(&self, name: &str) -> VfsResult<()> {
        let mut ch = self.children.lock();
        match ch.get(name) {
            None => Err(VfsError::NotFound),
            Some(node) => {
                if node.is_directory() && !node.readdir()?.is_empty() {
                    // Как у ext2: syscall-слой переводит отказ rmdir в ENOTEMPTY.
                    return Err(VfsError::AlreadyExists);
                }
                ch.remove(name);
                Ok(())
            }
        }
    }
}

// ─── обычный файл ───

pub struct RamFile {
    name: String,
    ino: u64,
    /// `chmod(2)`-биты; по умолчанию `0644`, как у ext2-писателя.
    mode: AtomicU32,
    /// Владелец записи: нужен sticky-проверке `/tmp` (`unlink` чужого файла).
    owner: Spinlock<(u32, u32)>,
    times: Spinlock<FileTimes>,
    data: Spinlock<RamData>,
}

impl RamFile {
    pub fn new(name: &str) -> Self {
        RamFile {
            name: String::from(name),
            ino: next_ino(),
            mode: AtomicU32::new(0o644),
            owner: Spinlock::new((0, 0)),
            times: Spinlock::new(FileTimes::now()),
            data: Spinlock::new(RamData::default()),
        }
    }
}

impl VfsNode for RamFile {
    fn lock_identity(&self) -> Option<(usize, u64, u32)> {
        Some((1, self.ino, 0))
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_directory(&self) -> bool {
        false
    }
    fn fs_ino(&self) -> u64 {
        self.ino
    }
    fn mode(&self) -> u32 {
        self.mode.load(Ordering::Relaxed)
    }
    fn owner(&self) -> (u32, u32) {
        *self.owner.lock()
    }
    fn set_mode(&self, mode: u32) -> VfsResult<()> {
        self.mode.store(mode & 0o7777, Ordering::Relaxed);
        Ok(())
    }
    fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()> {
        *self.owner.lock() = (uid, gid);
        Ok(())
    }
    fn times(&self) -> Option<FileTimes> {
        Some(*self.times.lock())
    }
    fn set_times(&self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) -> VfsResult<()> {
        self.times.lock().update(atime, mtime, ctime);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.data.lock().len as u64
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        let data = self.data.lock();
        let off = offset as usize;
        let n = buf.len().min(data.len.saturating_sub(off));
        let mut done = 0;
        while done < n {
            let pos = off + done;
            let chunk = &data.pages[pos / PAGE].bytes()[pos % PAGE..];
            let take = chunk.len().min(n - done);
            buf[done..done + take].copy_from_slice(&chunk[..take]);
            done += take;
        }
        Ok(n)
    }

    fn write(&self, offset: u64, buf: &[u8]) -> VfsResult<usize> {
        let mut data = self.data.lock();
        let off = offset as usize;
        let end = off
            .checked_add(buf.len())
            .ok_or(VfsError::InvalidArgument)?;
        if buf.is_empty() {
            return Ok(0);
        }
        if end > data.len {
            data.resize(end)?;
        }
        let mut done = 0;
        while done < buf.len() {
            let pos = off + done;
            let chunk = &mut data.pages[pos / PAGE].bytes_mut()[pos % PAGE..];
            let take = chunk.len().min(buf.len() - done);
            chunk[..take].copy_from_slice(&buf[done..done + take]);
            done += take;
        }
        Ok(buf.len())
    }

    fn truncate(&self, size: u64) -> VfsResult<()> {
        self.data.lock().resize(size as usize)
    }
}

/// Данные `/tmp` не конкурируют с временными буферами `read`/`write`
/// за непрерывные участки кучи. На куче остаётся только вектор адресов.
const PAGE: usize = layout::PAGE_SIZE as usize;
// Совокупный предел сохраняет прежний потолок фиксированной кучи. В том
// числе учитываются файлы, удалённые из каталога, но ещё открытые клиентом.
const MAX_PAGES: usize = 512 * 1024 * 1024 / PAGE;
const RESERVE_PAGES: usize = 32 * 1024 * 1024 / PAGE;
static USED_PAGES: AtomicUsize = AtomicUsize::new(0);

/// Единственный владелец кадра. В отличие от memfd он не выдаётся в PTE.
struct RamPage(u64);

impl RamPage {
    fn new() -> Option<Self> {
        let frame = pmm::alloc_frame()?;
        // SAFETY: новый приватный кадр доступен через HHDM. Инициализируем
        // все байты до выдачи ссылки, в том числе за текущей границей EOF.
        unsafe { core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, PAGE) };
        USED_PAGES.fetch_add(1, Ordering::Relaxed);
        Some(Self(frame))
    }

    fn bytes(&self) -> &[u8; PAGE] {
        // SAFETY: кадр жив и инициализирован; ссылка не переживает блокировку RamData.
        unsafe { &*(vmm::phys_to_virt(self.0) as *const [u8; PAGE]) }
    }

    fn bytes_mut(&mut self) -> &mut [u8; PAGE] {
        // SAFETY: уникальное заимствование владельца, других отображений кадра нет.
        unsafe { &mut *(vmm::phys_to_virt(self.0) as *mut [u8; PAGE]) }
    }
}

impl Drop for RamPage {
    fn drop(&mut self) {
        pmm::free_frame(self.0);
        USED_PAGES.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct RamData {
    pages: Vec<RamPage>,
    len: usize,
}

impl RamData {
    fn resize(&mut self, len: usize) -> VfsResult<()> {
        let needed = len.div_ceil(PAGE);
        let old = self.pages.len();
        if needed > old {
            // На одном CPU лок RamData маскирует IF до конца роста: другая
            // запись не может потратить тот же остаток между проверкой и new.
            let remaining = MAX_PAGES.saturating_sub(USED_PAGES.load(Ordering::Relaxed));
            if needed - old > remaining.min(pmm::free_frames().saturating_sub(RESERVE_PAGES)) {
                return Err(VfsError::NoSpace);
            }
            self.pages
                .try_reserve(needed - old)
                .map_err(|_| VfsError::NoSpace)?;
            while self.pages.len() < needed {
                let Some(page) = RamPage::new() else {
                    self.pages.truncate(old);
                    return Err(VfsError::NoSpace);
                };
                self.pages.push(page);
            }
        } else if len < self.len {
            self.pages.truncate(needed);
            if needed == 0 {
                self.pages = Vec::new();
            } else if len % PAGE != 0 {
                self.pages[needed - 1].bytes_mut()[len % PAGE..].fill(0);
            }
        }
        self.len = len;
        Ok(())
    }
}
