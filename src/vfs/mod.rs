// vfs/mod.rs — виртуальная файловая система: трейт VfsNode, /dev/null, /dev/serial

/// Символьные устройства варианта B: `/dev/fb0` и `/dev/input/event0`.
pub mod block_dev;
pub mod desktop_dev;
pub mod elf;
/// Чистый `core`-only классификатор ELF + выбор bias для static-PIE
pub mod elf_classify;
pub mod image;
/// Чистый host-тестируемый резолвер путей с симлинками: обход по компонентам,
pub mod link_walk;
/// `memfd_create`: анонимный файл с общими страницами для `mmap(MAP_SHARED)`.
pub mod memfd;
pub mod notify;
/// Синтетический `/proc`: узлы, ленивый рендер, per-pid и per-thread view.
pub mod procfs;
/// Чистый (`core`+`alloc`) рендеринг текста + таблица путей/inode для
/// (контракт `docs/procfs.md` §7).
pub mod procfs_format;
/// In-memory `/tmp` — единственная часть дерева с настоящими
pub mod ramfs;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

pub type VfsResult<T> = Result<T, VfsError>;

/// Времена inode (Unix-секунды); `ctime` — время изменения метаданных.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileTimes {
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
}

impl FileTimes {
    pub fn now() -> Self {
        let now = crate::arch::x86_64::linux::rtc::now_unix() as i64;
        Self {
            atime: now,
            mtime: now,
            ctime: now,
        }
    }

    pub fn update(&mut self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) {
        if let Some(atime) = atime {
            self.atime = atime;
        }
        if let Some(mtime) = mtime {
            self.mtime = mtime;
        }
        self.ctime = ctime;
    }
}

/// Бит sticky (`S_ISVTX`) в `VfsNode::mode` — тот же бит, что у Linux.
/// нет — инвариант `AGENTS.md` §11.
pub const S_ISVTX: u32 = 0o1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    NotSupported,
    InvalidArgument,
    IoError,
    /// Файловая система или узел доступны только для чтения (`EROFS`).
    ReadOnly,
    /// Нет места на устройстве (`ENOSPC`): `/dev/full` отвергает любую запись,
    NoSpace,
    AlreadyExists,
}

/// Заменяет содержимое обычного файла на `bytes`.
pub fn replace_contents(node: &Arc<dyn VfsNode>, bytes: &[u8]) -> VfsResult<usize> {
    node.truncate(0)?;
    if bytes.is_empty() {
        return Ok(0);
    }
    node.write(0, bytes)
}

/// Снимок ёмкости ФС для `statfs`/`fstatfs`: счётчики блоков — в единицах
#[derive(Debug, Clone, Copy)]
pub struct FsStat {
    pub block_size: u64,
    pub blocks_total: u64,
    pub blocks_free: u64,
    pub inodes_total: u64,
    pub inodes_free: u64,
}

pub trait VfsNode: Send + Sync {
    fn watch_key(&self) -> Option<notify::Key> {
        self.lock_identity()
    }
    fn notifications(&self) -> Option<&notify::Instance> {
        None
    }
    fn name(&self) -> &str;
    fn is_directory(&self) -> bool;
    /// Identity of the owning filesystem instance for hard-link boundaries.
    /// Zero means this node does not support cross-node hard links.
    fn fs_identity(&self) -> u64 {
        0
    }
    /// Является ли файловая система этого узла read-only.
    fn is_read_only(&self) -> bool {
        false
    }
    /// Магическое число файловой системы для Linux `statfs`/`fstatfs`.
    /// `None` сохраняет совместимый fallback по `fs_stat()`.
    fn fs_magic(&self) -> Option<i64> {
        None
    }
    /// Ёмкость ФС за этим узлом, если ФС её ведёт.
    fn fs_stat(&self) -> Option<FsStat> {
        None
    }
    fn read(&self, _offset: u64, _buf: &mut [u8]) -> VfsResult<usize> {
        Err(VfsError::NotSupported)
    }
    fn write(&self, _offset: u64, _buf: &[u8]) -> VfsResult<usize> {
        Err(VfsError::NotSupported)
    }
    /// Изменяет размер обычного файла. Реализации обязаны обнулять новые байты.
    fn truncate(&self, _size: u64) -> VfsResult<()> {
        Err(VfsError::NotSupported)
    }
    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        Err(VfsError::NotSupported)
    }
    fn lookup(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::NotFound)
    }
    fn size(&self) -> u64 {
        0
    }
    /// Стабильный, уникальный в пределах ФС номер inode для идентичности в
    fn fs_ino(&self) -> u64 {
        0
    }

    /// Идентичность обычного файла для advisory locks. Только метаданные;
    /// метод вызывается под локом fd и не должен делать I/O.
    fn lock_identity(&self) -> Option<(usize, u64, u32)> {
        None
    }

    /// Вызывается после обхода пути, до переключения CR3. Снимок не даёт прав доступа.
    fn image_snapshot(&self, size: usize) -> VfsResult<Arc<image::ImageBytes>> {
        image::ImageBytes::read(self, size)
    }

    /// Здесь возвращаются не биты прав (`0o7777`) с типом, а только девять бит
    fn mode(&self) -> u32 {
        if self.is_directory() {
            0o755
        } else {
            0o644
        }
    }

    /// `(uid, gid)` владельца узла. Синтетические узлы по умолчанию `(0, 0)`
    fn owner(&self) -> (u32, u32) {
        (0, 0)
    }

    /// Сохраняет новые биты прав. По умолчанию `NotSupported`: узлы без on-disk
    fn set_mode(&self, _mode: u32) -> VfsResult<()> {
        Err(VfsError::NotSupported)
    }

    /// Сохраняет нового владельца. По умолчанию `NotSupported` (см.
    fn set_owner(&self, _uid: u32, _gid: u32) -> VfsResult<()> {
        Err(VfsError::NotSupported)
    }

    fn times(&self) -> Option<FileTimes> {
        None
    }

    /// `None` оставляет соответствующее время неизменным внутри операции записи.
    fn set_times(&self, _atime: Option<i64>, _mtime: Option<i64>, _ctime: i64) -> VfsResult<()> {
        Err(VfsError::NotSupported)
    }

    /// Является ли узел симлинком?
    fn is_symlink(&self) -> bool {
        false
    }

    /// Цель ссылки, когда [`is_symlink`](VfsNode::is_symlink) истинно.
    /// поэтому и цель — `String`. `None` означает «не ссылка или ссылка без
    fn read_link(&self) -> Option<String> {
        None
    }

    /// Число хардлинков на узел — Linux `st_nlink`.
    fn nlink(&self) -> u64 {
        1
    }

    /// Создаёт симлинк `name` на сырые байты `target`. По умолчанию
    fn create_symlink(&self, _name: &str, _target: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::NotSupported)
    }

    /// Создаёт хардлинк `name` на существующий узел `target` — тот же inode под
    fn link(&self, _name: &str, _target: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::NotSupported)
    }

    // ── мутирующие операции каталога ──

    /// Создаёт дочерний каталог `name` и возвращает его узел.
    fn create_dir(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::NotSupported)
    }
    /// Смена имени дочерней записи без смены родителя и замены существующей цели.
    fn rename_new(&self, _old: &str, _new: &str) -> VfsResult<()> {
        Err(VfsError::NotSupported)
    }
    /// Создаёт пустой дочерний файл `name` и возвращает его узел.
    fn create_file(&self, _name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        Err(VfsError::NotSupported)
    }
    /// Удаляет дочернюю запись `name` (файл или пустой каталог).
    fn remove(&self, _name: &str) -> VfsResult<()> {
        Err(VfsError::NotSupported)
    }
    /// Сбрасывает буферизованное состояние на стабильный носитель. По умолчанию
    fn sync(&self) {}

    // ── символьные устройства варианта B (desktop) ─────────────────────────
    // в [`desktop_dev`]; здесь только контракт, чтобы `VfsNode` оставался

    /// Геометрия Limine-фреймбуфера, если узел — `/dev/fb0`.
    fn fb_info(&self) -> Option<crate::drivers::framebuffer::FbInfo> {
        None
    }

    /// Является ли узел `/dev/fb0` (даже если фреймбуфер не поднялся —
    /// `open(2)` должен вернуть `ENODEV`, а не открыть обычный «файл»).
    fn is_fbdev(&self) -> bool {
        false
    }

    /// Является ли узел `/dev/input/event0` (read/poll идут через очередь
    fn is_evdev(&self) -> bool {
        false
    }

    /// Является ли узел сырым блочным устройством (`/dev/block/<name>`):
    fn is_blockdev(&self) -> bool {
        false
    }

    /// Является ли узел `/dev/uevent`: один эксклюзивный читатель, fixed-record
    fn is_uevent(&self) -> bool {
        false
    }

    /// Кадр страницы `index` файла для `mmap(MAP_SHARED)`, либо `None`, если
    /// Возвращённый кадр пинится самим файлом; вызывающий обязан добавить
    /// ссылку отображения (`pmm::cow_ref`) и пометить лист `SHARED_BIT`.
    fn shared_page(&self, _index: u64) -> Option<u64> {
        None
    }

    /// Дисковая страница: I/O вне локов VM и fd. Временная ссылка живёт до
    /// установки PTE либо отката mmap.
    fn pin_file_page(&self, _index: u64) -> VfsResult<SharedPage> {
        Err(VfsError::NotSupported)
    }
    fn sync_file(&self) -> VfsResult<()> {
        self.sync();
        Ok(())
    }

    /// Является ли узел `memfd`.
    fn is_memfd(&self) -> bool {
        false
    }

    /// Является ли узел `/dev/vtconsole0` (read-only shared VT surface).
    fn is_vtconsole(&self) -> bool {
        false
    }

    /// Геометрия shared VT surface; `None` — поверхность не поднялась
    fn vtconsole_info(&self) -> Option<crate::drivers::vtsurface::VtConsoleInfo> {
        None
    }

    /// Физический кадр страницы shared VT surface для read-only `mmap`.
    fn vtconsole_page(&self, _index: u64) -> Option<u64> {
        None
    }

    /// Является ли узел `/dev/vtinput` (write-only приём VT-байтов).
    fn is_vtinput(&self) -> bool {
        false
    }

    /// Номер консольной сессии, если узел — `/dev/vtfb{N}` (read-only
    fn vtfb_session(&self) -> Option<usize> {
        None
    }

    /// Является ли узел `/dev/vtfb1` (read-only пиксельная поверхность
    fn is_vtfb1(&self) -> bool {
        self.vtfb_session() == Some(1)
    }

    /// Информация о пиксельной поверхности сессии (`VTFBIOGET_INFO`/`mmap`);
    fn vtfb_info(&self) -> Option<crate::drivers::vtfb_abi::VtfbInfo> {
        None
    }

    /// Физический кадр пиксельной поверхности для read-only `mmap`.
    fn vtfb_page(&self, _index: u64) -> Option<u64> {
        None
    }

    /// Номер консольной сессии, если узел — `/dev/vtinput{N}` (write-only
    fn vtinput_session(&self) -> Option<usize> {
        None
    }

    /// Номер консольной сессии, если узел — `/dev/vtmouse{N}` (write-only
    fn vtmouse_session(&self) -> Option<usize> {
        None
    }

    /// Является ли узел `/dev/vtinput1` (write-only приём VT-байтов сессии).
    fn is_vtinput1(&self) -> bool {
        self.vtinput_session() == Some(1)
    }
}

// ─── /dev/null ────────────────────────────────────────────────────────────

struct NullDevice;

/// Одна ссылка на физический кадр файлового кэша, независимая от PTE.
pub struct SharedPage(pub(crate) u64);

impl SharedPage {
    pub(crate) fn pin(frame: u64) -> Self {
        crate::memory::pmm::cow_ref(frame);
        Self(frame)
    }
}

impl Drop for SharedPage {
    fn drop(&mut self) {
        if crate::memory::pmm::cow_unref(self.0) {
            crate::memory::pmm::free_frame(self.0);
        }
    }
}

impl VfsNode for NullDevice {
    fn name(&self) -> &str {
        "null"
    }
    fn is_directory(&self) -> bool {
        false
    }

    fn read(&self, _offset: u64, _buf: &mut [u8]) -> VfsResult<usize> {
        Ok(0)
    }

    fn write(&self, _offset: u64, buf: &[u8]) -> VfsResult<usize> {
        Ok(buf.len())
    }

    /// `/dev/null` — 0666: это не ресурс, а сток; его доступность не должна
    fn mode(&self) -> u32 {
        0o666
    }
}

// ─── /dev/zero и /dev/full ─────────────────────────────────────────────────

/// `/dev/zero`: чтение даёт нули, запись отбрасывается. Linux-совместимый узел
struct ZeroDevice;

impl VfsNode for ZeroDevice {
    fn name(&self) -> &str {
        "zero"
    }
    fn is_directory(&self) -> bool {
        false
    }

    fn read(&self, _offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        buf.fill(0);
        Ok(buf.len())
    }

    fn write(&self, _offset: u64, buf: &[u8]) -> VfsResult<usize> {
        Ok(buf.len())
    }

    fn mode(&self) -> u32 {
        0o666
    }
}

/// `/dev/full`: чтение даёт нули, запись всегда `ENOSPC`. Linux-тест-узел для
/// обработки ошибок записи; 0666, потому что отказ — часть контракта узла, а не
struct FullDevice;

impl VfsNode for FullDevice {
    fn name(&self) -> &str {
        "full"
    }
    fn is_directory(&self) -> bool {
        false
    }

    fn read(&self, _offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        buf.fill(0);
        Ok(buf.len())
    }

    fn write(&self, _offset: u64, _buf: &[u8]) -> VfsResult<usize> {
        Err(VfsError::NoSpace)
    }

    fn mode(&self) -> u32 {
        0o666
    }
}

// ─── /dev/serial ──────────────────────────────────────────────────────────

struct SerialDevice;

impl VfsNode for SerialDevice {
    fn name(&self) -> &str {
        "serial"
    }
    fn is_directory(&self) -> bool {
        false
    }

    fn read(&self, _offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // SAFETY: Чтение портов LSR и DATA COM1.
        unsafe {
            let mut lsr = x86_64::instructions::port::Port::<u8>::new(0x3FD);
            if lsr.read() & 1 != 0 {
                let mut data = x86_64::instructions::port::Port::<u8>::new(0x3F8);
                buf[0] = data.read();
                Ok(1)
            } else {
                Ok(0)
            }
        }
    }

    fn write(&self, _offset: u64, buf: &[u8]) -> VfsResult<usize> {
        // Каждый байт уходит в COM1 дословно. Байтовый API передаёт байт без
        crate::drivers::serial::write_bytes(buf);
        Ok(buf.len())
    }
}

// ─── каталог /dev ───────────────────────────────────────────────────────────

struct DevDirectory {
    children: Vec<Arc<dyn VfsNode>>,
}

impl VfsNode for DevDirectory {
    fn name(&self) -> &str {
        "dev"
    }
    fn is_directory(&self) -> bool {
        true
    }

    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        Ok(self.children.clone())
    }

    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        for child in &self.children {
            if child.name() == name {
                return Ok(Arc::clone(child));
            }
        }
        Err(VfsError::NotFound)
    }
}

// ─── обёртка точки монтирования ─────────────────────────────────────────────

/// Показывает произвольное поддерево `VfsNode` под выбранным именем монтирования.
struct MountNode {
    name: String,
    inner: Arc<dyn VfsNode>,
}

impl VfsNode for MountNode {
    fn watch_key(&self) -> Option<notify::Key> {
        self.inner.watch_key()
    }
    fn fs_identity(&self) -> u64 {
        self.inner.fs_identity()
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_directory(&self) -> bool {
        self.inner.is_directory()
    }
    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
    fn fs_magic(&self) -> Option<i64> {
        self.inner.fs_magic()
    }
    fn fs_stat(&self) -> Option<FsStat> {
        self.inner.fs_stat()
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        self.inner.read(offset, buf)
    }
    fn write(&self, offset: u64, buf: &[u8]) -> VfsResult<usize> {
        self.inner.write(offset, buf)
    }
    fn truncate(&self, size: u64) -> VfsResult<()> {
        self.inner.truncate(size)
    }
    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        self.inner.readdir()
    }
    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        self.inner.lookup(name)
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn lock_identity(&self) -> Option<(usize, u64, u32)> {
        self.inner.lock_identity()
    }
    fn mode(&self) -> u32 {
        self.inner.mode()
    }
    fn owner(&self) -> (u32, u32) {
        self.inner.owner()
    }
    fn set_mode(&self, mode: u32) -> VfsResult<()> {
        self.inner.set_mode(mode)
    }
    fn set_owner(&self, uid: u32, gid: u32) -> VfsResult<()> {
        self.inner.set_owner(uid, gid)
    }
    fn times(&self) -> Option<FileTimes> {
        self.inner.times()
    }
    fn set_times(&self, atime: Option<i64>, mtime: Option<i64>, ctime: i64) -> VfsResult<()> {
        self.inner.set_times(atime, mtime, ctime)
    }
    fn is_symlink(&self) -> bool {
        self.inner.is_symlink()
    }
    fn read_link(&self) -> Option<String> {
        self.inner.read_link()
    }
    fn nlink(&self) -> u64 {
        self.inner.nlink()
    }
    fn create_symlink(&self, name: &str, target: &[u8]) -> VfsResult<Arc<dyn VfsNode>> {
        self.inner.create_symlink(name, target)
    }
    fn link(&self, name: &str, target: &Arc<dyn VfsNode>) -> VfsResult<Arc<dyn VfsNode>> {
        self.inner.link(name, target)
    }
    fn create_dir(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        self.inner.create_dir(name)
    }
    fn rename_new(&self, old: &str, new: &str) -> VfsResult<()> {
        self.inner.rename_new(old, new)
    }
    fn create_file(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        self.inner.create_file(name)
    }
    fn remove(&self, name: &str) -> VfsResult<()> {
        self.inner.remove(name)
    }
    fn sync(&self) {
        self.inner.sync()
    }
    fn fb_info(&self) -> Option<crate::drivers::framebuffer::FbInfo> {
        self.inner.fb_info()
    }
    fn is_fbdev(&self) -> bool {
        self.inner.is_fbdev()
    }
    fn is_evdev(&self) -> bool {
        self.inner.is_evdev()
    }
    fn is_blockdev(&self) -> bool {
        self.inner.is_blockdev()
    }
    fn is_uevent(&self) -> bool {
        self.inner.is_uevent()
    }
    fn shared_page(&self, index: u64) -> Option<u64> {
        self.inner.shared_page(index)
    }
    fn pin_file_page(&self, index: u64) -> VfsResult<SharedPage> {
        self.inner.pin_file_page(index)
    }
    fn sync_file(&self) -> VfsResult<()> {
        self.inner.sync_file()
    }
    fn is_memfd(&self) -> bool {
        self.inner.is_memfd()
    }
    fn is_vtconsole(&self) -> bool {
        self.inner.is_vtconsole()
    }
    fn vtconsole_info(&self) -> Option<crate::drivers::vtsurface::VtConsoleInfo> {
        self.inner.vtconsole_info()
    }
    fn vtconsole_page(&self, index: u64) -> Option<u64> {
        self.inner.vtconsole_page(index)
    }
    fn is_vtinput(&self) -> bool {
        self.inner.is_vtinput()
    }
    fn vtfb_session(&self) -> Option<usize> {
        self.inner.vtfb_session()
    }
    fn is_vtfb1(&self) -> bool {
        self.inner.is_vtfb1()
    }
    fn vtfb_info(&self) -> Option<crate::drivers::vtfb_abi::VtfbInfo> {
        self.inner.vtfb_info()
    }
    fn vtfb_page(&self, index: u64) -> Option<u64> {
        self.inner.vtfb_page(index)
    }
    fn vtinput_session(&self) -> Option<usize> {
        self.inner.vtinput_session()
    }
    fn is_vtinput1(&self) -> bool {
        self.inner.is_vtinput1()
    }
    fn vtmouse_session(&self) -> Option<usize> {
        self.inner.vtmouse_session()
    }
}

// ─── корневой каталог ───────────────────────────────────────────────────────

struct RootDirectory {
    // Мутабельно, чтобы `mount_at` мог вставлять новые записи верхнего уровня
    children: Spinlock<Vec<Arc<dyn VfsNode>>>,
}

impl VfsNode for RootDirectory {
    fn name(&self) -> &str {
        "/"
    }
    fn is_directory(&self) -> bool {
        true
    }

    fn readdir(&self) -> VfsResult<Vec<Arc<dyn VfsNode>>> {
        Ok(self.children.lock().clone())
    }

    fn lookup(&self, name: &str) -> VfsResult<Arc<dyn VfsNode>> {
        for child in self.children.lock().iter() {
            if child.name() == name {
                return Ok(Arc::clone(child));
            }
        }
        Err(VfsError::NotFound)
    }
}

// ─── Initialization ───────────────────────────────────────────────────────

use crate::sync::spinlock::Spinlock;

static VFS_ROOT: Spinlock<Option<Arc<dyn VfsNode>>> = Spinlock::new(None);
/// Типизированный хендл того же корня, что и в `VFS_ROOT`: `mount_at` вставляет
static ROOT_DIR: Spinlock<Option<Arc<RootDirectory>>> = Spinlock::new(None);

/// Одна запись таблицы монтирования VFS — как её показывает `/proc/mounts`.
#[derive(Clone, Debug)]
pub struct MountInfo {
    /// Абсолютная точка монтирования (`"/"`, `"/mnt"`, `"/proc"`, ...).
    pub point: alloc::string::String,
    /// Имя драйвера ФС для третьего поля (`rootfs`, `ext2`, `proc`, ...).
    pub fs: &'static str,
    /// Реальный режим точки монтирования, снятый с корневого VFS-узла.
    pub read_only: bool,
}

static MOUNTS: Spinlock<Option<Vec<MountInfo>>> = Spinlock::new(None);

fn record_mount(point: &str, fs: &'static str, read_only: bool) {
    let mut mounts = MOUNTS.lock();
    let table = mounts.get_or_insert_with(Vec::new);
    table.retain(|entry| entry.point != point);
    table.push(MountInfo {
        point: alloc::string::String::from(point),
        fs,
        read_only,
    });
}

/// Снимок таблицы монтирования, отсортированный по точке, для `/proc/mounts`.
pub fn mount_snapshot() -> Vec<MountInfo> {
    let mut out = MOUNTS.lock().clone().unwrap_or_default();
    out.sort_by(|a, b| a.point.cmp(&b.point));
    out
}

/// Идентификатор из mountinfo в пределах одного снимка. Учитываем границы
/// компонентов: `/tmpfile` не принадлежит точке `/tmp`.
pub(crate) fn mount_id_for_path(mounts: &[MountInfo], path: &str) -> u64 {
    if path.starts_with("/memfd:") {
        return 0;
    }
    mounts
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            let point = entry.point.as_str();
            point == "/"
                || path == point
                || path
                    .strip_prefix(point)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|(_, entry)| entry.point.len())
        .map_or(0, |(index, _)| index as u64 + 1)
}

pub fn init() {
    crate::debug!("Mounting /dev...");
    let null = Arc::new(NullDevice) as Arc<dyn VfsNode>;
    crate::debug!("/dev/null — ready");
    let zero = Arc::new(ZeroDevice) as Arc<dyn VfsNode>;
    crate::debug!("/dev/zero — ready");
    let full = Arc::new(FullDevice) as Arc<dyn VfsNode>;
    crate::debug!("/dev/full — ready");
    let serial = Arc::new(SerialDevice) as Arc<dyn VfsNode>;
    crate::debug!("/dev/serial — ready");
    // Устройства desktop-варианта B. Узлы создаются всегда: если фреймбуфера
    let fb0 = desktop_dev::fb0();
    crate::debug!("/dev/fb0 — ready");
    let input = desktop_dev::input_dir();
    crate::debug!("/dev/input/event0 — ready");
    let vtconsole = desktop_dev::vtconsole0();
    crate::debug!("/dev/vtconsole0 — ready");
    let vtinput = desktop_dev::vtinput();
    crate::debug!("/dev/vtinput — ready");
    // Терминальные окна desktop'а: на каждую сессию 1..MAX_SESSIONS — своя
    let mut terminal_devices: Vec<Arc<dyn VfsNode>> = Vec::new();
    for session in 1..crate::drivers::session_route::MAX_SESSIONS {
        terminal_devices.push(desktop_dev::vtfb(session));
        terminal_devices.push(desktop_dev::vtinput_session(session));
        terminal_devices.push(desktop_dev::vtmouse(session));
    }
    crate::debug!(
        "/dev/vtfb1..{} + vtinput + vtmouse — ready",
        crate::drivers::session_route::MAX_SESSIONS - 1
    );
    // Сырые блочные узлы только для чтения: диагностика (`dd if=/dev/block/usb0`)
    let block = block_dev::block_dir();
    crate::debug!("/dev/block — ready");
    // Push-события USB-томов для root-композитора (ABI v2).
    let uevent = desktop_dev::uevent();
    crate::debug!("/dev/uevent — ready");
    let dev = Arc::new(DevDirectory {
        children: vec![
            Arc::clone(&null),
            Arc::clone(&zero),
            Arc::clone(&full),
            Arc::clone(&serial),
            Arc::clone(&fb0),
            Arc::clone(&input),
            Arc::clone(&vtconsole),
            Arc::clone(&vtinput),
        ]
        .into_iter()
        .chain(terminal_devices)
        .chain([Arc::clone(&block), Arc::clone(&uevent)])
        .collect(),
    }) as Arc<dyn VfsNode>;
    // Записываемый in-memory /tmp: Linux-userspace считает, что он есть, —
    // 1777 + sticky: POSIX-контракт общего временного каталога. Без sticky
    let tmp = Arc::new(ramfs::RamDir::new_with_mode("tmp", 0o1777)) as Arc<dyn VfsNode>;
    crate::debug!("/tmp (ramfs) - ready");
    let root = Arc::new(RootDirectory {
        children: Spinlock::new(vec![Arc::clone(&dev), tmp]),
    });
    *ROOT_DIR.lock() = Some(Arc::clone(&root));
    *VFS_ROOT.lock() = Some(root as Arc<dyn VfsNode>);
    record_mount("/", "rootfs", false);
    record_mount("/dev", "devtmpfs", false);
    record_mount("/tmp", "ramfs", false);
    // Синтетический /proc монтируется здесь, а не в `boot::init_fs`, чтобы
    if let Err(e) = mount_at_named("/proc", procfs::root(), "proc") {
        crate::warn!("vfs: mounting /proc failed: {:?}", e);
    } else {
        crate::debug!("/proc (procfs) - ready");
    }
    crate::debug!("VFS Initialized");
}

/// Подсоединяет произвольное поддерево `VfsNode` в дерево VFS по абсолютному
pub fn mount_at(path: &str, node: Arc<dyn VfsNode>) -> VfsResult<()> {
    mount_at_named(path, node, "unknown")
}

/// Как [`mount_at`], но ещё записывает имя драйвера ФС для `/proc/mounts`
pub fn mount_at_named(path: &str, node: Arc<dyn VfsNode>, fs: &'static str) -> VfsResult<()> {
    let name = match path.strip_prefix('/') {
        Some(rest) => rest.trim_end_matches('/'),
        None => return Err(VfsError::InvalidArgument),
    };
    // Только одноуровневые точки монтирования (v1): пустые и вложенные пути
    if name.is_empty() || name.contains('/') {
        return Err(VfsError::InvalidArgument);
    }

    let root = match ROOT_DIR.lock().clone() {
        Some(r) => r,
        None => return Err(VfsError::NotFound),
    };

    let read_only = node.is_read_only();
    let mount = Arc::new(MountNode {
        name: String::from(name),
        inner: node,
    }) as Arc<dyn VfsNode>;

    let mut children = root.children.lock();
    children.retain(|c| c.name() != name);
    children.push(mount);
    drop(children);
    record_mount(path.trim_end_matches('/'), fs, read_only);
    Ok(())
}

/// Снять точку монтирования верхнего уровня (`"/usb0p1"`).
/// Одноуровневый контракт тот же, что у [`mount_at_named`]: вложенные пути и
pub fn unmount_at(path: &str) -> VfsResult<()> {
    let name = match path.strip_prefix('/') {
        Some(rest) => rest.trim_end_matches('/'),
        None => return Err(VfsError::InvalidArgument),
    };
    if name.is_empty() || name.contains('/') {
        return Err(VfsError::InvalidArgument);
    }
    let root = match ROOT_DIR.lock().clone() {
        Some(r) => r,
        None => return Err(VfsError::NotFound),
    };
    let mut children = root.children.lock();
    let before = children.len();
    children.retain(|c| c.name() != name);
    let removed = children.len() != before;
    drop(children);
    if !removed {
        return Err(VfsError::NotFound);
    }
    let trimmed = path.trim_end_matches('/');
    let mut mounts = MOUNTS.lock();
    if let Some(table) = mounts.as_mut() {
        table.retain(|entry| entry.point != trimmed);
    }
    Ok(())
}

// ─── резолвинг путей ────────────────────────────────────────────────────────

/// Резолвит абсолютный путь от корня VFS до узла.
/// - путь ОБЯЗАН начинаться с `/` (иначе `VfsError::InvalidArgument`);
pub fn lookup_path(path: &str) -> VfsResult<Arc<dyn VfsNode>> {
    if !path.starts_with('/') {
        return Err(VfsError::InvalidArgument);
    }

    // Снимаем клон Arc корня и отпускаем спинлок VFS_ROOT до обхода дерева.
    // реентерабельность/дедлок.
    let mut node = match VFS_ROOT.lock().clone() {
        Some(root) => root,
        None => return Err(VfsError::NotFound),
    };

    for component in path.split('/') {
        if component.is_empty() {
            continue;
        }
        node = node.lookup(component)?;
    }

    Ok(node)
}

/// Резолвит абсолютный путь, переходя по симлинкам.
/// сам узел ссылки) — это нужно `readlink`, `lstat`, `unlink` и `rmdir`. Всё, что
///   * промежуточные ссылки следуются всегда, конечная — только при
///   * пересечённая ссылка вставляет цель перед оставшимися компонентами
pub fn lookup_path_walk(
    path: &str,
    follow_final: bool,
) -> Result<Arc<dyn VfsNode>, link_walk::WalkError> {
    lookup_path_walk_checked(path, follow_final, &|_| true)
}

/// Как [`lookup_path_walk`], но спрашивает `may_search` перед каждым lookup
/// каталоге, включая каталоги, достигнутые переходом по ссылке.
pub fn lookup_path_walk_checked(
    path: &str,
    follow_final: bool,
    may_search: &dyn Fn(&Arc<dyn VfsNode>) -> bool,
) -> Result<Arc<dyn VfsNode>, link_walk::WalkError> {
    if !path.starts_with('/') {
        return Err(link_walk::WalkError::NotFound);
    }
    let root = VFS_ROOT
        .lock()
        .clone()
        .ok_or(link_walk::WalkError::NotFound)?;
    // Хендлы узлов для этого резолва: чистый walker работает на `usize`-id и
    let mut nodes = WalkNodes {
        nodes: alloc::vec![Arc::clone(&root)],
        root: 0,
        may_search,
        io_error: false,
    };
    let id = link_walk::resolve(&mut nodes, path, follow_final)?;
    nodes
        .nodes
        .get(id)
        .cloned()
        .ok_or(link_walk::WalkError::NotFound)
}

/// Syscall-путь обхода, который не смешивает отказ чтения каталога с
/// отсутствующим именем. Публичный legacy-вариант выше сохраняет прежнюю
/// сигнатуру для kernel-side потребителей.
pub fn lookup_path_walk_checked_io(
    path: &str,
    follow_final: bool,
    may_search: &dyn Fn(&Arc<dyn VfsNode>) -> bool,
) -> Result<Arc<dyn VfsNode>, LookupWalkError> {
    if !path.starts_with('/') {
        return Err(LookupWalkError::Walk(link_walk::WalkError::NotFound));
    }
    let root = VFS_ROOT
        .lock()
        .clone()
        .ok_or(LookupWalkError::Walk(link_walk::WalkError::NotFound))?;
    let mut nodes = WalkNodes {
        nodes: alloc::vec![Arc::clone(&root)],
        root: 0,
        may_search,
        io_error: false,
    };
    let id = match link_walk::resolve(&mut nodes, path, follow_final) {
        Ok(id) => id,
        Err(_) if nodes.io_error => return Err(LookupWalkError::IoError),
        Err(error) => return Err(LookupWalkError::Walk(error)),
    };
    if nodes.io_error {
        return Err(LookupWalkError::IoError);
    }
    nodes
        .nodes
        .get(id)
        .cloned()
        .ok_or(LookupWalkError::Walk(link_walk::WalkError::NotFound))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupWalkError {
    IoError,
    Walk(link_walk::WalkError),
}

/// Интернер `Arc<dyn VfsNode>` за [`lookup_path_walk`].
struct WalkNodes<'a> {
    nodes: alloc::vec::Vec<Arc<dyn VfsNode>>,
    root: usize,
    /// Решение о credential для каталога, который обход собирается искать.
    may_search: &'a dyn Fn(&Arc<dyn VfsNode>) -> bool,
    io_error: bool,
}

impl WalkNodes<'_> {
    fn intern(&mut self, node: Arc<dyn VfsNode>) -> usize {
        for (i, existing) in self.nodes.iter().enumerate() {
            if Arc::ptr_eq(existing, &node) {
                return i;
            }
        }
        self.nodes.push(node);
        self.nodes.len() - 1
    }
}

impl link_walk::LinkTree for WalkNodes<'_> {
    fn root(&self) -> usize {
        self.root
    }

    fn may_search(&self, id: usize) -> bool {
        match self.nodes.get(id) {
            Some(node) => (self.may_search)(node),
            // Id, который адаптер не интернировал, искать нельзя; fail closed.
            None => false,
        }
    }

    fn lookup(&mut self, id: usize, name: &str) -> Option<usize> {
        let child = match self.nodes.get(id)?.lookup(name) {
            Ok(child) => child,
            Err(VfsError::IoError) => {
                self.io_error = true;
                return None;
            }
            Err(VfsError::ReadOnly) => {
                self.io_error = true;
                return None;
            }
            Err(_) => return None,
        };
        Some(self.intern(child))
    }

    fn is_dir(&self, id: usize) -> bool {
        self.nodes
            .get(id)
            .map(|n| n.is_directory())
            .unwrap_or(false)
    }

    fn link_target(&self, id: usize) -> Option<link_walk::LinkTarget> {
        let node = self.nodes.get(id)?;
        if !node.is_symlink() {
            return None;
        }
        match node.read_link() {
            // Цель прочитана: интерпретируем её в гостевом пространстве
            Some(target) if !target.is_empty() => Some(link_walk::map_guest_target(&target)),
            // Ссылка с пустой или нечитаемой целью обязана провалить обход
            // (`ENOENT`), а не молча резолвиться в сам узел ссылки.
            _ => Some(link_walk::LinkTarget {
                path: String::new(),
                absolute: false,
            }),
        }
    }
}
