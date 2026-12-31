use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::mem::{
    VmRegionSet, MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE,
};
use crate::arch::x86_64::linux::{io_sys, mem_sys, timerfd, unix_sock};
use crate::drivers::fb_abi::{FBIOGET_FSCREENINFO, FBIOGET_VSCREENINFO};
use crate::drivers::input_event::{
    BTN_LEFT, EV_KEY, EV_REL, EV_SYN, INPUT_EVENT_SIZE, REL_X, REL_Y,
};
use crate::drivers::{evdev, ps2_kbd, usb_hid, vt_abi, vtsurface};
use crate::memory::layout::USER_MMAP_BASE;
use crate::memory::{pat, pmm, vmm};
use crate::sync::spinlock::Spinlock;
use crate::task::compat::{self, CompatState};
use crate::task::fd::FdTable;
use crate::task::scheduler;
use alloc::sync::Arc;
use x86_64::structures::paging::PageTableFlags;

/// Scratch-страница пользовательских аргументов (путь, ioctl-структуры,
const SCRATCH_VA: u64 = 0x0000_4002_0000_0000;
/// Отдельный VA для shared-страницы в fork-тесте.
const FORK_VA: u64 = 0x0000_5000_0000_0000;

const O_RDONLY: u64 = 0;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const F_SETFL: u64 = 4;
const O_NONBLOCK: u64 = 0o4000;
const POLLIN: i16 = 0x001;

/// Синтетический `Compat_Process` для вызывающей задачи: syscall-слой
fn synth(pid: u64) -> CompatState {
    CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(Spinlock::new(VmRegionSet::new(
            USER_MMAP_BASE,
            USER_MMAP_BASE,
        ))),
        pid,
    )
}

fn install_synth() -> (u64, Option<CompatState>) {
    let me = scheduler::current_pid();
    let saved = compat::remove_compat(me);
    compat::install_compat(me, synth(me));
    (me, saved)
}

fn restore_synth(me: u64, saved: Option<CompatState>) {
    compat::remove_compat(me);
    if let Some(st) = saved {
        compat::install_compat(me, st);
    }
}

/// Отобразить scratch-страницу в АКТИВНОМ адресном пространстве.
fn map_scratch() -> Option<u64> {
    let frame = pmm::alloc_frame()?;
    // SAFETY: кадр только что выделен и доступен через HHDM.
    unsafe {
        core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
    }
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE;
    vmm::map(frame, SCRATCH_VA, flags).ok()?;
    Some(frame)
}

/// Respawn сессии через **device-путь** (`open`/`ioctl`/`mmap`), как это
/// Почему отдельная рутина, если `session::note_open` уже проверен прямым
///   * гонка «close всех fd → быстрый open»: запрос выхода, оставленный
pub fn vtfb1_respawn_after_exit() {
    use crate::drivers::vtfb_abi::{VTFBIOGET_INFO, VTFB_INFO_SIZE};
    use crate::drivers::{offscreen, session};

    const INFO: u64 = 0x100;
    const CMD: u64 = 0x300;
    const PATH: u64 = 0x400;
    const MARKER: &str = "/tmp/qvtfb-respawn";
    const WAIT_MS: u64 = 3000;

    let wait_until = |cond: &dyn Fn() -> bool| -> bool {
        let mut waited = 0u64;
        while waited < WAIT_MS {
            if cond() {
                return true;
            }
            scheduler::sleep_ticks(1);
            waited += 1;
        }
        cond()
    };

    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        // ── 1. Первая сессия: поверхность + ввод ────────────────────────
        put_cstr(PATH, b"/dev/vtfb1");
        let fd_fb = match io_sys::sys_open(SCRATCH_VA + PATH, O_RDONLY, 0) {
            Ok(fd) => fd,
            Err(_) => {
                assert_kernel!(false, "respawn: first open(/dev/vtfb1) succeeded");
                return;
            }
        };
        assert_kernel!(
            session::live(1),
            "respawn: first open(/dev/vtfb1) spawns the session"
        );
        assert_eq_kernel!(
            io_sys::sys_ioctl(fd_fb, VTFBIOGET_INFO, SCRATCH_VA + INFO),
            Ok(0),
            "respawn: VTFBIOGET_INFO works on the first session"
        );
        let width0 = get_u32(INFO);
        let height0 = get_u32(INFO + 4);
        let stride0 = get_u32(INFO + 8);
        let bpp0 = get_u32(INFO + 12);
        let gen0 = get_u64(INFO + 16);
        assert_kernel!(
            width0 > 0 && height0 > 0 && stride0 == width0 * 4 && bpp0 == 32,
            "respawn: first ioctl reports a sane 32bpp geometry"
        );
        let pixels = (stride0 as u64) * (height0 as u64);
        let base0 =
            match mem_sys::sys_mmap(0, pixels, PROT_READ as u64, MAP_SHARED as u64, fd_fb, 0) {
                Ok(base) => base,
                Err(_) => {
                    assert_kernel!(false, "respawn: first mmap of the surface succeeded");
                    return;
                }
            };
        let frame0 = offscreen::page(1, 0);

        put_cstr(PATH + 0x20, b"/dev/vtinput1");
        let fd_in = match io_sys::sys_open(SCRATCH_VA + PATH + 0x20, O_WRONLY, 0) {
            Ok(fd) => fd,
            Err(_) => {
                assert_kernel!(false, "respawn: open(/dev/vtinput1) succeeded");
                return;
            }
        };

        // ── 1b. Гонка «последний close → быстрый open» ─────────────────
        // на границе цикла. Переоткрытие обязано флаг снять, иначе сессия
        session::request_reap(1);
        assert_kernel!(
            session::note_open(1) != session::SessionOpen::Busy,
            "respawn: fast reopen is accepted while the session is live"
        );
        // Дать циклу сессии шанс увидеть (уже снятый) флаг.
        scheduler::sleep_ticks(5);
        assert_kernel!(
            session::live(1),
            "respawn: a fast reopen cancels the pending reap (session survives)"
        );
        // Сбалансировать счётчик с реальными fd (два выше + этот синтетический).
        session::note_close(1);

        // ── 2. `exit` в окне: сессия завершается ────────────────────────
        put(CMD, b"exit\n");
        assert_eq_kernel!(
            io_sys::sys_write(fd_in, SCRATCH_VA + CMD, 5),
            Ok(5),
            "respawn: the window shell received `exit`"
        );
        assert_kernel!(
            wait_until(&|| !session::live(1)),
            "respawn: the session exited after `exit`"
        );
        // Клиентский контракт: закрыть ВСЕ fd старой сессии до любого open.
        assert_eq_kernel!(
            io_sys::sys_close(fd_in),
            Ok(0),
            "respawn: close(old vtinput1)"
        );
        assert_eq_kernel!(io_sys::sys_close(fd_fb), Ok(0), "respawn: close(old vtfb1)");
        assert_eq_kernel!(
            mem_sys::sys_munmap(base0, pixels),
            Ok(0),
            "respawn: munmap(old surface)"
        );

        // ── 3. Respawn: ввод первым, поверхность второй (порядок клиента) ─
        let fd_in2 = match io_sys::sys_open(SCRATCH_VA + PATH + 0x20, O_WRONLY, 0) {
            Ok(fd) => fd,
            Err(_) => {
                assert_kernel!(
                    false,
                    "respawn: reopen(/dev/vtinput1) spawns the session (no ENODEV)"
                );
                return;
            }
        };
        assert_kernel!(
            session::live(1),
            "respawn: reopened input spawned a live session"
        );
        let fd_fb2 = match io_sys::sys_open(SCRATCH_VA + PATH, O_RDONLY, 0) {
            Ok(fd) => fd,
            Err(_) => {
                assert_kernel!(
                    false,
                    "respawn: reopen(/dev/vtfb1) succeeds after the session was respawned"
                );
                return;
            }
        };
        assert_eq_kernel!(
            io_sys::sys_ioctl(fd_fb2, VTFBIOGET_INFO, SCRATCH_VA + INFO),
            Ok(0),
            "respawn: VTFBIOGET_INFO works on the respawned surface"
        );
        let width1 = get_u32(INFO);
        let height1 = get_u32(INFO + 4);
        let stride1 = get_u32(INFO + 8);
        let gen1 = get_u64(INFO + 16);
        assert_eq_kernel!(
            (width1, height1, stride1),
            (width0, height0, stride0),
            "respawn: the surface geometry is unchanged"
        );
        assert_kernel!(
            gen1 >= gen0,
            "respawn: generation does not go backwards across a respawn"
        );
        // ОДНА поверхность на сессию: переоткрытие переиспользует кадры.
        assert_eq_kernel!(
            offscreen::page(1, 0),
            frame0,
            "respawn: the respawned session reuses the same surface frame"
        );
        let pixels1 = (stride1 as u64) * (height1 as u64);
        let base1 =
            match mem_sys::sys_mmap(0, pixels1, PROT_READ as u64, MAP_SHARED as u64, fd_fb2, 0) {
                Ok(base) => base,
                Err(_) => {
                    assert_kernel!(false, "respawn: mmap of the respawned surface succeeded");
                    return;
                }
            };

        // ── 4. Команда в respawn'нутой сессии реально исполняется ───────
        let line = b"touch /tmp/qvtfb-respawn\n";
        put(CMD, line);
        assert_eq_kernel!(
            io_sys::sys_write(fd_in2, SCRATCH_VA + CMD, line.len() as u64),
            Ok(line.len() as u64),
            "respawn: the respawned window shell received a full command line"
        );
        assert_kernel!(
            wait_until(&|| crate::vfs::lookup_path(MARKER).is_ok()),
            "respawn: a command typed after the respawn runs in the window"
        );
        if let Ok(tmp) = crate::vfs::lookup_path("/tmp") {
            let name = MARKER.rsplit('/').next().unwrap_or("qvtfb-respawn");
            assert_kernel!(
                tmp.remove(name).is_ok(),
                "respawn: the marker file is removed again"
            );
        }

        // ── 4b. Регистровые команды в respawn'нутой сессии ─────────────
        // их вывод должен появиться в сетке ИМЕННО этой сессии.
        let session_text =
            |needle: &str| super::terminal_session_tests::grid_text_for(1).contains(needle);
        for (line, needle) in [(&b"df\n"[..], "Filesystem"), (&b"ps\n"[..], "STAT COMMAND")] {
            put(CMD, line);
            assert_eq_kernel!(
                io_sys::sys_write(fd_in2, SCRATCH_VA + CMD, line.len() as u64),
                Ok(line.len() as u64),
                "respawn: the respawned session received the command"
            );
            assert_kernel!(
                wait_until(&|| session_text(needle)),
                "respawn: the respawned session executed the command (output in its grid)"
            );
        }

        // ── 5. Прибрать: сессия выходит, fd закрыты, кадры в PMM ───────
        put(CMD, b"exit\n");
        let _ = io_sys::sys_write(fd_in2, SCRATCH_VA + CMD, 5);
        assert_kernel!(
            wait_until(&|| !session::live(1)),
            "respawn: the respawned session also exits on `exit`"
        );
        assert_eq_kernel!(
            mem_sys::sys_munmap(base1, pixels1),
            Ok(0),
            "respawn: munmap of the respawned surface"
        );
        assert_eq_kernel!(
            io_sys::sys_close(fd_fb2),
            Ok(0),
            "respawn: close(new vtfb1)"
        );
        assert_eq_kernel!(
            io_sys::sys_close(fd_in2),
            Ok(0),
            "respawn: close(new vtinput1)"
        );
        assert_eq_kernel!(VTFB_INFO_SIZE, 24, "respawn: info header is 24 bytes");
    });
    restore_synth(me, saved);
    // Тест писал в `/dev/vtinput1` из задачи с СИНТЕТИЧЕСКИМ compat-состоянием,
    // а этот путь защёлкивает владельца клавиатуры (`vtinput::client_active`):
    crate::drivers::vtinput::reset();
    // Поверхность освобождается только когда задача сессии действительно
    if !session::live(1) {
        crate::drivers::framebuffer::reset_session(1);
        offscreen::free(1);
    }
}

/// Выполнить `f` в свежем пользовательском PML4, где отображена только
/// `f` НЕ должен переключать CR3 сам и не должен ожидать, что в нижней
fn with_user_space<R>(f: impl FnOnce() -> R) -> Option<R> {
    let pml4 = vmm::new_user_pml4().ok()?;
    let saved = vmm::current_pml4_phys();
    // SAFETY: новый PML4 построен `new_user_pml4` из текущего и содержит все
    // ядерные отображения верхней половины, поэтому код ядра, стек и heap
    // остаются доступны; возврат на `saved` — обязанность этой функции.
    unsafe {
        vmm::load_cr3(pml4);
    }
    if map_scratch().is_none() {
        // SAFETY: возвращаем исходный PML4 до освобождения нового.
        unsafe {
            vmm::load_cr3(saved);
        }
        vmm::drop_user_space(pml4);
        return None;
    }
    let out = Some(f());
    // SAFETY: сносим адресное пространство только после возврата на
    // исходный CR3.
    unsafe {
        vmm::load_cr3(saved);
    }
    vmm::drop_user_space(pml4);
    out
}

fn put(offset: u64, bytes: &[u8]) {
    assert!(offset as usize + bytes.len() <= 4096);
    // SAFETY: scratch-страница отображена writable в `with_user_space`;
    // диапазон проверен выше.
    unsafe {
        core::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            (SCRATCH_VA + offset) as *mut u8,
            bytes.len(),
        );
    }
}

fn get_u32(offset: u64) -> u32 {
    // SAFETY: scratch-страница отображена; смещение внутри 4 КиБ.
    unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const u32) }
}

fn get_i16(offset: u64) -> i16 {
    // SAFETY: как выше.
    unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const i16) }
}

fn put_cstr(offset: u64, s: &[u8]) {
    put(offset, s);
    put(offset + s.len() as u64, &[0]);
}

fn put_u8(offset: u64, v: u8) {
    // SAFETY: scratch-страница отображена writable в `with_user_space`.
    unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut u8, v) }
}

fn put_u32(offset: u64, v: u32) {
    // SAFETY: как выше.
    unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut u32, v) }
}

fn put_i32(offset: u64, v: i32) {
    // SAFETY: как выше.
    unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut i32, v) }
}

fn put_u64(offset: u64, v: u64) {
    // SAFETY: как выше.
    unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut u64, v) }
}

fn get_u8(offset: u64) -> u8 {
    // SAFETY: scratch-страница отображена; смещение внутри 4 КиБ.
    unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const u8) }
}

fn get_u64(offset: u64) -> u64 {
    // SAFETY: как выше.
    unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const u64) }
}

fn get_i32(offset: u64) -> i32 {
    // SAFETY: как выше.
    unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const i32) }
}

/// Разложить `struct iovec` (16 байт: base + len) в scratch.
fn put_iovec(offset: u64, base: u64, len: u64) {
    put_u64(offset, base);
    put_u64(offset + 8, len);
}

/// Разложить `struct msghdr` (56 байт) в scratch. `msg_name`/`namelen` и
fn put_msghdr(offset: u64, iov: u64, iovlen: u64, control: u64, controllen: u64) {
    put(offset, &[0u8; 56]);
    put_u64(offset, 0); // msg_name
    put_u64(offset + 16, iov);
    put_u64(offset + 24, iovlen);
    put_u64(offset + 32, control);
    put_u64(offset + 40, controllen);
}

/// Записать в scratch один `SCM_RIGHTS` cmsg с массивом `fds`.
fn put_cmsg_rights(offset: u64, fds: &[i32]) -> u64 {
    let payload = 4 * fds.len() as u64;
    let len = 16 + payload;
    let space = (len + 7) & !7;
    put_u64(offset, len); // cmsg_len (CMSG_LEN)
    put_u32(offset + 8, 1); // cmsg_level = SOL_SOCKET
    put_u32(offset + 12, 1); // cmsg_type = SCM_RIGHTS
    for (i, fd) in fds.iter().enumerate() {
        put_i32(offset + 16 + 4 * i as u64, *fd);
    }
    space
}

/// Записать `memfd` с именем `name` и одним 8-байтным словом `magic` по
/// смещению 0; возвращает (fd, его VFS-узел для проверок владения).
fn make_shm(name: &[u8], magic: u64) -> (u64, Arc<dyn crate::vfs::VfsNode>) {
    put_cstr(0x220, name);
    let fd = io_sys::sys_memfd_create(SCRATCH_VA + 0x220, 0).expect("scm: memfd_create");
    io_sys::sys_ftruncate(fd, 4096).expect("scm: ftruncate");
    put_u64(0x300, magic);
    assert_eq_kernel!(
        io_sys::sys_pwrite64(fd, SCRATCH_VA + 0x300, 8, 0),
        Ok(8),
        "scm: seed memfd page"
    );
    let node = io_sys::file_node_for_fd(fd as u32).expect("scm: memfd node");
    (fd, node)
}

/// Прочитать 8-байтное слово из `fd` (0 смещение) в scratch+0x300.
fn read_shm_word(fd: u64) -> u64 {
    assert_eq_kernel!(
        io_sys::sys_pread64(fd, SCRATCH_VA + 0x300, 8, 0),
        Ok(8),
        "scm: pread memfd word"
    );
    get_u64(0x300)
}

/// `/dev/fb0`: open → ioctl var/fix → mmap физического scanout → пиксель
pub fn fbdev_ioctl_mmap_pixel() {
    let info = match crate::drivers::framebuffer::fb_info() {
        Some(i) => i,
        None => {
            crate::skip_kernel!("no framebuffer", "fb0: serial-only boot");
            return;
        }
    };
    let frames_before = pmm::free_frames();
    // Тест забирает экран; предыдущий (если был) обязан был его вернуть.
    crate::drivers::framebuffer::release_takeover();

    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        put_cstr(0, b"/dev/fb0");
        let fd = match io_sys::sys_open(SCRATCH_VA, O_RDWR, 0) {
            Ok(fd) => fd,
            Err(_) => {
                assert_eq_kernel!(0, 1, "fb0: open must succeed");
                return;
            }
        };
        assert_kernel!(
            crate::drivers::framebuffer::takeover_active(),
            "fb0: open must take the screen over from the kernel console"
        );

        // FBIOGET_VSCREENINFO: 160-байтная структура в scratch+0x100.
        assert_eq_kernel!(
            io_sys::sys_ioctl(fd, FBIOGET_VSCREENINFO, SCRATCH_VA + 0x100),
            Ok(0),
            "fb0: FBIOGET_VSCREENINFO succeeds"
        );
        assert_eq_kernel!(get_u32(0x100), info.width, "fb0: var.xres");
        assert_eq_kernel!(get_u32(0x104), info.height, "fb0: var.yres");
        assert_eq_kernel!(get_u32(0x100 + 24), info.bpp, "fb0: var.bits_per_pixel");
        // red.offset/length по смещениям 32/36.
        assert_eq_kernel!(get_u32(0x100 + 32), info.red_offset, "fb0: var.red.offset");
        assert_eq_kernel!(get_u32(0x100 + 36), info.red_length, "fb0: var.red.length");

        // FBIOGET_FSCREENINFO: id/smem_start/smem_len/type/visual/stride.
        assert_eq_kernel!(
            io_sys::sys_ioctl(fd, FBIOGET_FSCREENINFO, SCRATCH_VA + 0x200),
            Ok(0),
            "fb0: FBIOGET_FSCREENINFO succeeds"
        );
        // SAFETY: scratch writable, id — 16 байт.
        let id = unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x200) as *const u8, 16) };
        assert_eq_kernel!(&id[..6], b"paghfb", "fb0: fix.id");
        assert_eq_kernel!(
            u64::from_le_bytes(unsafe {
                core::ptr::read_unaligned((SCRATCH_VA + 0x210) as *const [u8; 8])
            }),
            info.phys,
            "fb0: fix.smem_start is the physical scanout base"
        );
        assert_eq_kernel!(
            get_u32(0x200 + 24),
            info.smem_len as u32,
            "fb0: fix.smem_len"
        );
        assert_eq_kernel!(get_u32(0x200 + 28), 0, "fb0: FB_TYPE_PACKED_PIXELS");
        assert_eq_kernel!(get_u32(0x200 + 36), 2, "fb0: FB_VISUAL_TRUECOLOR");
        assert_eq_kernel!(get_u32(0x200 + 48), info.pitch, "fb0: fix.line_length");

        // Приватный fbdev-маппинг — отказ, а не копия экрана.
        assert_eq_kernel!(
            mem_sys::sys_mmap(
                0,
                4096,
                (PROT_READ | PROT_WRITE) as u64,
                2u64, /*MAP_PRIVATE*/
                fd,
                0
            ),
            Err(Errno::EINVAL),
            "fb0: MAP_PRIVATE must be EINVAL"
        );

        let map_len = (info.smem_len + 4095) & !4095;
        let base = match mem_sys::sys_mmap(
            0,
            map_len,
            (PROT_READ | PROT_WRITE) as u64,
            MAP_SHARED as u64,
            fd,
            0,
        ) {
            Ok(b) => b,
            Err(_) => {
                crate::skip_kernel!("mmap failed", "fb0: scanout mmap failed");
                return;
            }
        };
        assert_kernel!(base != 0, "fb0: mmap returned an address");

        // A2: лист fb0 обязан быть write-combined (PAT entry 4), если
        let wc = pat::wc_supported();
        let cache_mask = pat::PTE_PAT | pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH;
        let leaf_bits = vmm::walk_pte(base).expect("fb0: leaf PTE").flags().bits();
        assert_kernel!(
            leaf_bits & pat::PTE_MMIO != 0,
            "fb0: leaf keeps the MMIO ownership marker"
        );
        assert_eq_kernel!(
            leaf_bits & (pat::PTE_PRESENT | pat::PTE_WRITABLE | pat::PTE_USER),
            pat::PTE_PRESENT | pat::PTE_WRITABLE | pat::PTE_USER,
            "fb0: leaf is PRESENT|WRITABLE|USER"
        );
        assert_kernel!(
            leaf_bits & pat::PTE_NX != 0,
            "fb0: leaf is NX (scanout is not code)"
        );
        if wc {
            assert_kernel!(
                leaf_bits & pat::PTE_PAT != 0,
                "fb0: leaf selects PAT entry 4 (write-combining)"
            );
            assert_eq_kernel!(
                leaf_bits & (pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH),
                0,
                "fb0: WC leaf has no NO_CACHE/WRITE_THROUGH"
            );
        } else {
            assert_kernel!(
                leaf_bits & pat::PTE_PAT == 0,
                "fb0: fallback leaf does not depend on PAT"
            );
            assert_eq_kernel!(
                leaf_bits & (pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH),
                pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH,
                "fb0: fallback keeps NO_CACHE|WRITE_THROUGH"
            );
        }
        crate::kprintln!(
            "[selftest] fb0: leaf flags 0x{:016x} cache={}",
            leaf_bits,
            if wc { "wc" } else { "uncached" }
        );

        // mprotect меняет права, но не тип памяти: WC/MMIO обязаны
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base, map_len, (PROT_READ | PROT_WRITE) as u64),
            Ok(0),
            "fb0: mprotect(RW) succeeds"
        );
        let rw = vmm::walk_pte(base)
            .expect("fb0: leaf after mprotect(RW)")
            .flags();
        assert_eq_kernel!(
            rw.bits() & cache_mask,
            leaf_bits & cache_mask,
            "fb0: mprotect(RW) preserves the cache policy"
        );
        assert_kernel!(
            rw.contains(vmm::MMIO_BIT),
            "fb0: mprotect(RW) preserves MMIO_BIT"
        );
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base, map_len, PROT_READ as u64),
            Ok(0),
            "fb0: mprotect(RO) succeeds"
        );
        let ro = vmm::walk_pte(base)
            .expect("fb0: leaf after mprotect(RO)")
            .flags();
        assert_kernel!(
            !ro.contains(PageTableFlags::WRITABLE),
            "fb0: mprotect(RO) removes WRITABLE"
        );
        assert_eq_kernel!(
            ro.bits() & cache_mask,
            leaf_bits & cache_mask,
            "fb0: mprotect(RO) preserves the cache policy"
        );
        assert_kernel!(
            ro.contains(vmm::MMIO_BIT),
            "fb0: mprotect(RO) preserves MMIO_BIT"
        );
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base, map_len, (PROT_READ | PROT_WRITE) as u64),
            Ok(0),
            "fb0: mprotect(RW) restores write access"
        );

        // fork копирует PTE как есть: ребёнок получает ту же WC/MMIO
        // «владельца» кадра устройства (PMM его не знает).
        let parent = vmm::current_pml4_phys();
        let child = vmm::new_user_pml4().expect("fb0: child PML4");
        vmm::fork_user_space_cow(parent, child).expect("fb0: fork_user_space_cow");
        // SAFETY: child полностью построен; переключаем CR3 на него и
        // возвращаемся на parent до сноса.
        unsafe {
            vmm::load_cr3(child);
        }
        let child_bits = vmm::walk_pte(base).expect("fb0: child leaf").flags().bits();
        let child_phys = vmm::virt_to_phys_in(child, base);
        // SAFETY: возврат на parent AS.
        unsafe {
            vmm::load_cr3(parent);
        }
        assert_eq_kernel!(
            child_bits & cache_mask,
            leaf_bits & cache_mask,
            "fb0: fork preserves the cache policy"
        );
        assert_kernel!(
            child_bits & pat::PTE_MMIO != 0,
            "fb0: fork preserves MMIO_BIT"
        );
        assert_eq_kernel!(
            child_bits & vmm::COW_BIT.bits(),
            0,
            "fb0: fork does not make the scanout COW"
        );
        assert_eq_kernel!(
            child_phys,
            Some(info.phys),
            "fb0: child maps the same physical scanout"
        );
        // SAFETY: ребёнок не активен (CR3=parent), снос идёт через HHDM.
        vmm::drop_user_space(child);
        assert_kernel!(
            vmm::virt_to_phys(base).is_some(),
            "fb0: child teardown leaves the parent mapping alive"
        );

        // Пиксель в правом нижнем углу: он не занят текстовой сеткой, но
        let off =
            ((info.height as u64 - 2) * info.pitch as u64 + (info.width as u64 - 2) * 4) as usize;
        assert_kernel!(
            (off + 4) as u64 <= info.smem_len,
            "fb0: pixel inside scanout"
        );
        // SAFETY: страница scanout отображена пользователю writable этим
        // вызовом; `off+4` внутри `smem_len`.
        let orig = unsafe { core::ptr::read_unaligned((base + off as u64) as *const u32) };
        const MAGIC: u32 = 0x00FF_00FF;
        // SAFETY: как выше.
        unsafe {
            core::ptr::write_unaligned((base + off as u64) as *mut u32, MAGIC);
        }
        // SAFETY: пользовательское отображение читается обратно.
        let seen = unsafe { core::ptr::read_unaligned((base + off as u64) as *const u32) };
        assert_eq_kernel!(
            seen,
            MAGIC,
            "fb0: pixel written through the mapping reads back"
        );
        // SAFETY: HHDM-алиас физического кадра framebuffer валиден; проверяем,
        // что запись реально дошла до scanout, а не осталась в кэше CPU.
        let phys_seen = unsafe {
            core::ptr::read_volatile(vmm::phys_to_virt(info.phys + off as u64) as *const u32)
        };
        assert_eq_kernel!(phys_seen, MAGIC, "fb0: pixel reached the physical scanout");

        // Второе отображение того же fd видит тот же пиксель.
        let base2 = mem_sys::sys_mmap(
            0,
            map_len,
            (PROT_READ | PROT_WRITE) as u64,
            MAP_SHARED as u64,
            fd,
            0,
        )
        .expect("fb0 second mmap");
        // SAFETY: как выше.
        let seen2 = unsafe { core::ptr::read_unaligned((base2 + off as u64) as *const u32) };
        assert_eq_kernel!(seen2, MAGIC, "fb0: second mmap aliases the same scanout");

        // A3: 4 MiB класс fill/copy через WC-отображение + scanout.
        const TIMED_BYTES: usize = 4 << 20;
        let span = info.smem_len as usize & !3;
        assert_kernel!(span >= 4096, "fb0: scanout span is at least one page");

        let fill_t0 = scheduler::ticks();
        let mut written = 0usize;
        while written < TIMED_BYTES {
            // Проход пишет не больше целого scanout, поэтому 1280×800×4
            // (3.9 MiB) не переполняется: остаток 4 MiB дописывается
            let n = core::cmp::min(span, TIMED_BYTES - written);
            // SAFETY: base..base+span — writable-отображение scanout,
            // n <= span, запись не выходит за smem_len.
            unsafe {
                core::ptr::write_bytes(base as *mut u8, 0xA5, n);
            }
            written += n;
        }
        // SAFETY: sfence — архитектурный барьер WC-буферов.
        unsafe {
            core::arch::x86_64::_mm_sfence();
        }
        let fill_ticks = scheduler::ticks().wrapping_sub(fill_t0);

        static COPY_SRC: [u8; 64 * 1024] = [0x5A; 64 * 1024];
        let copy_t0 = scheduler::ticks();
        let mut copied = 0usize;
        while copied < TIMED_BYTES {
            let n = core::cmp::min(core::cmp::min(COPY_SRC.len(), TIMED_BYTES - copied), span);
            // SAFETY: COPY_SRC — статический буфер, приёмник — fb-маппинг;
            // n <= span, области не пересекаются.
            unsafe {
                core::ptr::copy_nonoverlapping(COPY_SRC.as_ptr(), base as *mut u8, n);
            }
            copied += n;
        }
        // SAFETY: как выше.
        unsafe {
            core::arch::x86_64::_mm_sfence();
        }
        let copy_ticks = scheduler::ticks().wrapping_sub(copy_t0);

        // Scanout correctness: три точки в разных страницах кадра,
        let probes = [0usize, (span / 2) & !3, span - 4];
        for (i, &probe) in probes.iter().enumerate() {
            let value = 0xC0DE_0000u32 | i as u32;
            // SAFETY: probe + 4 <= span, отображение writable.
            unsafe {
                core::ptr::write_unaligned((base + probe as u64) as *mut u32, value);
            }
        }
        // SAFETY: барьер перед чтением scanout.
        unsafe {
            core::arch::x86_64::_mm_sfence();
        }
        for (i, &probe) in probes.iter().enumerate() {
            let value = 0xC0DE_0000u32 | i as u32;
            // SAFETY: отображение и HHDM-алиас валидны для probe+4.
            let via_map = unsafe { core::ptr::read_unaligned((base + probe as u64) as *const u32) };
            let via_scanout = unsafe {
                core::ptr::read_volatile(vmm::phys_to_virt(info.phys + probe as u64) as *const u32)
            };
            assert_eq_kernel!(via_map, value, "fb0: WC write readable through the mapping");
            assert_eq_kernel!(
                via_scanout,
                value,
                "fb0: WC write reached the physical scanout"
            );
        }
        crate::kprintln!(
            "[selftest] fb0: {} B fill in {} tick(s), {} B copy in {} tick(s), span {} B, cache={}",
            TIMED_BYTES,
            fill_ticks,
            TIMED_BYTES,
            copy_ticks,
            span,
            if wc { "wc" } else { "uncached" }
        );

        // Восстановить пиксель и снять отображения.
        // SAFETY: оба отображения живут до munmap ниже.
        unsafe {
            core::ptr::write_unaligned((base2 + off as u64) as *mut u32, orig);
        }
        assert_eq_kernel!(mem_sys::sys_munmap(base2, map_len), Ok(0), "fb0: munmap #2");
        assert_eq_kernel!(mem_sys::sys_munmap(base, map_len), Ok(0), "fb0: munmap #1");
        assert_kernel!(
            vmm::virt_to_phys(base).is_none(),
            "fb0: unmapped scanout leaves no translation"
        );
        assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "fb0: close");
    })
    .is_some();
    restore_synth(me, saved);
    // Вернуть экран консоли и перерисовать её из shadow-буфера.
    crate::drivers::framebuffer::release_takeover();
    crate::drivers::framebuffer::repaint_grid();
    assert_kernel!(ran, "fb0: syscall test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "fb0: routine returned every PMM frame (fresh AS teardown)"
    );
}

/// `/dev/input/event0`: open → EAGAIN без событий (O_NONBLOCK) → HID
pub fn evdev_read_poll_keyboard_mouse() {
    let frames_before = pmm::free_frames();
    evdev::reset();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        put_cstr(0, b"/dev/input/event0");
        let fd = match io_sys::sys_open(SCRATCH_VA, O_RDONLY, 0) {
            Ok(fd) => fd,
            Err(_) => {
                crate::skip_kernel!("open failed", "event0: open failed");
                return;
            }
        };

        // Пустая очередь + O_NONBLOCK → EAGAIN.
        assert_eq_kernel!(
            io_sys::sys_fcntl(fd, F_SETFL, O_NONBLOCK),
            Ok(0),
            "event0: F_SETFL(O_NONBLOCK)"
        );
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
            Err(Errno::EAGAIN),
            "event0: read with no events is EAGAIN"
        );

        // poll без событий — 0.
        put(0x300, &(fd as i32).to_le_bytes());
        put(0x304, &POLLIN.to_le_bytes());
        put(0x306, &0i16.to_le_bytes());
        assert_eq_kernel!(
            io_sys::sys_poll(SCRATCH_VA + 0x300, 1, 0),
            Ok(0),
            "event0: poll before any event is 0"
        );

        // USB HID keyboard report: 'a' (usage 0x04). Он попадает и в
        usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
        assert_kernel!(evdev::has_events(), "event0: HID key queued an event");
        assert_eq_kernel!(
            io_sys::sys_poll(SCRATCH_VA + 0x300, 1, 0),
            Ok(1),
            "event0: poll reports an event"
        );
        assert_eq_kernel!(
            get_i16(0x306) & POLLIN,
            POLLIN,
            "event0: revents has POLLIN"
        );

        // Первое событие — нажатие 'a' (KEY_A=30).
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
            Ok(INPUT_EVENT_SIZE as u64),
            "event0: read returns one full input_event"
        );
        assert_eq_kernel!(get_i16(0x400 + 16), EV_KEY as i16, "event0: EV_KEY type");
        assert_eq_kernel!(get_i16(0x400 + 18), 30, "event0: KEY_A code");
        assert_eq_kernel!(get_u32(0x400 + 20), 1, "event0: pressed value");
        // Второе — SYN_REPORT.
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
            Ok(INPUT_EVENT_SIZE as u64),
            "event0: packet ends with a SYN event"
        );
        assert_eq_kernel!(get_i16(0x400 + 16), EV_SYN as i16, "event0: EV_SYN type");

        // HID mouse: left button, dx=+4, dy=+2 (screen down).
        usb_hid::feed(&[0x01, 0x04, 0x02], 2);
        // BTN_LEFT press.
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
            Ok(INPUT_EVENT_SIZE as u64),
            "event0: mouse packet event"
        );
        assert_eq_kernel!(
            get_i16(0x400 + 16),
            EV_KEY as i16,
            "event0: mouse button EV_KEY"
        );
        assert_eq_kernel!(get_i16(0x400 + 18), BTN_LEFT as i16, "event0: BTN_LEFT");
        assert_eq_kernel!(get_u32(0x400 + 20), 1, "event0: BTN_LEFT pressed");
        // REL_X +4.
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
            Ok(INPUT_EVENT_SIZE as u64),
            "event0: mouse packet event"
        );
        assert_eq_kernel!(get_i16(0x400 + 16), EV_REL as i16, "event0: EV_REL type");
        assert_eq_kernel!(get_i16(0x400 + 18), REL_X as i16, "event0: REL_X");
        assert_eq_kernel!(get_u32(0x400 + 20), 4, "event0: REL_X +4");
        // REL_Y +2: HID-отчёт `dy=+2` (вниз) переворачивается в PS/2-
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
            Ok(INPUT_EVENT_SIZE as u64),
            "event0: mouse packet event"
        );
        assert_eq_kernel!(get_i16(0x400 + 18), REL_Y as i16, "event0: REL_Y");
        assert_eq_kernel!(get_u32(0x400 + 20), 2, "event0: REL_Y +2 (screen down)");
        // SYN.
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
            Ok(INPUT_EVENT_SIZE as u64),
            "event0: mouse packet event"
        );
        assert_eq_kernel!(get_i16(0x400 + 16), EV_SYN as i16, "event0: mouse SYN");

        assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "event0: close");
    })
    .is_some();
    restore_synth(me, saved);
    // Отпустить клавишу/кнопку и вычистить оба потока: PS/2-кольцо не
    usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
    usb_hid::feed(&[0, 0, 0], 2);
    let mut guard = 0;
    while crate::drivers::ps2_kbd::take_scancode().is_some() && guard < 1024 {
        guard += 1;
    }
    evdev::reset();
    assert_kernel!(ran, "event0: syscall test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "event0: routine returned every PMM frame"
    );
}

/// memfd + ftruncate + MAP_SHARED: оба отображения и файловый I/O видят одни данные.
pub fn memfd_mmap_shared_coherent() {
    let frames_before = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        put_cstr(0, b"desktop-shm");
        let fd = match io_sys::sys_memfd_create(SCRATCH_VA, 0) {
            Ok(fd) => fd,
            Err(_) => {
                crate::skip_kernel!("memfd_create failed", "memfd: no fd");
                return;
            }
        };
        // ftruncate задаёт размер SHM-буфера; read() до записи даёт нули.
        assert_eq_kernel!(
            io_sys::sys_ftruncate(fd, 8192),
            Ok(0),
            "memfd: ftruncate(8192)"
        );
        let node = match io_sys::file_node_for_fd(fd as u32) {
            Some(n) => n,
            None => {
                crate::skip_kernel!("no node", "memfd: fd has no VFS node");
                return;
            }
        };
        assert_eq_kernel!(node.size(), 8192, "memfd: size after ftruncate");
        assert_eq_kernel!(
            io_sys::sys_pread64(fd, SCRATCH_VA + 0x500, 8, 0),
            Ok(8),
            "memfd: pread of a zero page"
        );
        assert_eq_kernel!(get_u32(0x500), 0, "memfd: page starts zeroed");

        // Приватное отображение с ненулевым offset: вторая порция чтения
        // заканчивается внутри страницы, хвост за EOF должен остаться нулевым.
        const BATCH: u64 = 32 * 4096;
        assert_kernel!(
            io_sys::sys_ftruncate(fd, 4096 + BATCH + 2) == Ok(0)
                && node.write(4096 + BATCH - 1, b"abc") == Ok(3),
            "memfd: prepare private mapping"
        );
        let size = BATCH + 4096;
        match mem_sys::sys_mmap(0, size, PROT_READ as u64, MAP_PRIVATE as u64, fd, 4096) {
            Ok(base) => {
                // SAFETY: четыре байта на стыке страниц внутри читаемого mmap.
                let word = unsafe { core::ptr::read_unaligned((base + BATCH - 1) as *const u32) };
                assert_eq_kernel!(
                    word,
                    u32::from_le_bytes(*b"abc\0"),
                    "memfd: private mmap EOF"
                );
                assert_eq_kernel!(
                    mem_sys::sys_munmap(base, size),
                    Ok(0),
                    "memfd: unmap private"
                );
            }
            Err(_) => assert_kernel!(false, "memfd: private file mapping"),
        }
        assert_eq_kernel!(
            io_sys::sys_ftruncate(fd, 8192),
            Ok(0),
            "memfd: restore size"
        );

        // Невыровненная таблица, пустой элемент и короткий последний буфер.
        // Позиционная запись должна оставить смещение дескриптора на нуле.
        let iov = SCRATCH_VA + 0x601;
        put_iovec(0x601, SCRATCH_VA + 0x700, 1);
        put_iovec(0x611, 0, 0);
        put_iovec(0x621, SCRATCH_VA + 0x710, 2);
        put(0x700, b"a");
        put(0x710, b"bc");
        assert_eq_kernel!(
            io_sys::sys_pwritev(fd, iov, 3, 8189),
            Ok(3),
            "memfd: pwritev"
        );
        assert_eq_kernel!(
            io_sys::sys_lseek(fd, 0, 1),
            Ok(0),
            "memfd: pwritev preserves offset"
        );
        put(0x700, b"-");
        put(0x710, b"--");
        assert_eq_kernel!(
            io_sys::sys_preadv(fd, iov, 3, 8190),
            Ok(2),
            "memfd: short preadv"
        );
        assert_eq_kernel!(get_u8(0x700), b'b', "memfd: first vector");
        assert_eq_kernel!(get_u8(0x710), b'c', "memfd: second vector");
        assert_eq_kernel!(get_u8(0x711), b'-', "memfd: untouched tail");
        assert_eq_kernel!(io_sys::sys_writev(fd, iov, 3), Ok(3), "memfd: writev");
        assert_eq_kernel!(
            io_sys::sys_lseek(fd, 0, 1),
            Ok(3),
            "memfd: writev advances offset"
        );
        assert_eq_kernel!(io_sys::sys_lseek(fd, 0, 0), Ok(0), "memfd: rewind");
        put(0x710, b"--");
        assert_eq_kernel!(io_sys::sys_readv(fd, iov, 3), Ok(3), "memfd: readv");
        assert_eq_kernel!(get_u8(0x710), b'c', "memfd: readv payload");
        assert_eq_kernel!(io_sys::sys_lseek(fd, 0, 0), Ok(0), "memfd: restore offset");

        // Непустой iovec для неподдерживаемой цели должен вернуть errno.
        match timerfd::sys_timerfd_create(1, 0) {
            Ok(timer) => {
                assert_eq_kernel!(
                    io_sys::sys_writev(timer, iov, 1),
                    Err(Errno::EINVAL),
                    "writev: unsupported timerfd"
                );
                assert_eq_kernel!(io_sys::sys_close(timer), Ok(0), "writev: close timerfd");
            }
            Err(_) => assert_kernel!(false, "writev: timerfd_create"),
        }

        let len = 8192;
        let base = match mem_sys::sys_mmap(
            0,
            len,
            (PROT_READ | PROT_WRITE) as u64,
            MAP_SHARED as u64,
            fd,
            0,
        ) {
            Ok(b) => b,
            Err(_) => {
                crate::skip_kernel!("mmap failed", "memfd: MAP_SHARED mmap failed");
                return;
            }
        };
        const MAGIC: u64 = 0x1122_3344_5566_7788;
        // SAFETY: отображение MAP_SHARED writable длиной 8192.
        unsafe {
            core::ptr::write_unaligned(base as *mut u64, MAGIC);
            core::ptr::write_unaligned((base + 4096) as *mut u64, !MAGIC);
        }
        // fd-чтение видит запись через отображение (один page cache).
        assert_eq_kernel!(
            io_sys::sys_pread64(fd, SCRATCH_VA + 0x500, 8, 0),
            Ok(8),
            "memfd: pread sees the shared-mapping write"
        );
        // SAFETY: scratch readable.
        let seen = unsafe { core::ptr::read_unaligned((SCRATCH_VA + 0x500) as *const u64) };
        assert_eq_kernel!(seen, MAGIC, "memfd: fd and mapping are coherent");

        // Второе отображение того же fd — те же физические страницы.
        let base2 = mem_sys::sys_mmap(
            0,
            len,
            (PROT_READ | PROT_WRITE) as u64,
            MAP_SHARED as u64,
            fd,
            0,
        )
        .expect("memfd second mmap");
        // SAFETY: оба отображения валидны.
        let seen2 = unsafe { core::ptr::read_unaligned(base2 as *const u64) };
        assert_eq_kernel!(seen2, MAGIC, "memfd: second mmap aliases the page");
        // SAFETY: как выше.
        unsafe {
            core::ptr::write_unaligned((base2 + 4096) as *mut u64, 0xA5A5_5A5A_A5A5_5A5A);
        }
        // SAFETY: как выше.
        let cross = unsafe { core::ptr::read_unaligned((base + 4096) as *const u64) };
        assert_eq_kernel!(
            cross,
            0xA5A5_5A5A_A5A5_5A5A,
            "memfd: write through the second mapping is visible through the first"
        );

        // mprotect(PROT_READ) сохраняет SHARED_BIT и снимает WRITABLE.
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base, 4096, PROT_READ as u64),
            Ok(0),
            "memfd: mprotect(PROT_READ)"
        );
        let pte = vmm::walk_pte(base).expect("memfd: PTE exists");
        assert_kernel!(
            pte.flags().contains(vmm::SHARED_BIT),
            "memfd: mprotect preserves the SHARED marker"
        );
        assert_kernel!(
            !pte.flags().contains(PageTableFlags::WRITABLE),
            "memfd: mprotect(PROT_READ) removes WRITABLE"
        );
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base, 4096, (PROT_READ | PROT_WRITE) as u64),
            Ok(0),
            "memfd: mprotect(RW) again"
        );
        assert_kernel!(
            vmm::walk_pte(base)
                .map(|p| p.flags().contains(PageTableFlags::WRITABLE))
                .unwrap_or(false),
            "memfd: mprotect(RW) restores WRITABLE"
        );

        // MAP_SHARED обычного файла не должен притворяться memfd.
        put_cstr(0x600, b"/dev/null");
        let null_fd =
            io_sys::sys_open(SCRATCH_VA + 0x600, O_RDWR, 0).expect("memfd: /dev/null open");
        assert_eq_kernel!(
            mem_sys::sys_mmap(0, 4096, PROT_READ as u64, MAP_SHARED as u64, null_fd, 0),
            Err(Errno::EINVAL),
            "memfd: MAP_SHARED on a non-memfd file is EINVAL"
        );
        assert_eq_kernel!(io_sys::sys_close(null_fd), Ok(0), "memfd: close /dev/null");

        assert_eq_kernel!(mem_sys::sys_munmap(base2, len), Ok(0), "memfd: munmap #2");
        assert_eq_kernel!(mem_sys::sys_munmap(base, len), Ok(0), "memfd: munmap #1");
        assert_eq_kernel!(
            io_sys::sys_close(fd),
            Ok(0),
            "memfd: close drops the page cache"
        );
    })
    .is_some();
    restore_synth(me, saved);
    assert_kernel!(ran, "memfd: syscall test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "memfd: routine returned every PMM frame"
    );
}

/// fork-семантика MAP_SHARED: общая страница memfd видна родителю и
/// ровно одну ссылку владения, `drop_user_space` всё возвращает.
pub fn memfd_mmap_shared_survives_fork() {
    let frames_before = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        put_cstr(0, b"fork-shm");
        let fd = io_sys::sys_memfd_create(SCRATCH_VA, 0).expect("fork-shm: memfd_create");
        io_sys::sys_ftruncate(fd, 4096).expect("fork-shm: ftruncate");
        let node = io_sys::file_node_for_fd(fd as u32).expect("fork-shm: node");

        let parent = vmm::current_pml4_phys();
        let child = vmm::new_user_pml4().expect("fork-shm: child PML4");

        // Parent AS: одна SHARED-страница memfd по FORK_VA.
        let frame = node.shared_page(0).expect("fork-shm: page");
        pmm::cow_ref(frame); // ссылка отображения родителя
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE
            | vmm::SHARED_BIT;
        vmm::map(frame, FORK_VA, flags).expect("fork-shm: map parent");
        const BEFORE: u64 = 0x0123_4567_89AB_CDEF;
        // SAFETY: FORK_VA отображён writable в активном (parent) AS.
        unsafe {
            core::ptr::write_unaligned(FORK_VA as *mut u64, BEFORE);
        }

        // fork-COW должен СОХРАНИТЬ общий кадр, а не сделать COW-копию.
        vmm::fork_user_space_cow(parent, child).expect("fork-shm: fork_user_space_cow");
        let child_phys = vmm::virt_to_phys_in(child, FORK_VA).expect("fork-shm: child PTE");
        assert_eq_kernel!(
            child_phys,
            frame,
            "fork-shm: child maps the SAME physical page, not a COW copy"
        );
        // SAFETY: кадр доступен через HHDM, ребёнок его отображает.
        let child_sees =
            unsafe { core::ptr::read_volatile(vmm::phys_to_virt(child_phys) as *const u64) };
        assert_eq_kernel!(child_sees, BEFORE, "fork-shm: child sees pre-fork data");

        // Запись родителя ПОСЛЕ fork видна ребёнку (общая, не COW).
        const AFTER: u64 = 0x0FED_CBA9_8765_4321;
        // SAFETY: parent AS активен, FORK_VA writable.
        unsafe {
            core::ptr::write_unaligned(FORK_VA as *mut u64, AFTER);
        }
        // SAFETY: как выше.
        let child_after =
            unsafe { core::ptr::read_volatile(vmm::phys_to_virt(child_phys) as *const u64) };
        assert_eq_kernel!(
            child_after,
            AFTER,
            "fork-shm: post-fork write is shared, not copy-on-write"
        );

        // Флаги ребёнка: SHARED + WRITABLE (не COW/RO).
        // SAFETY: переключаем CR3 на ребёнка и сразу возвращаемся.
        unsafe {
            vmm::load_cr3(child);
        }
        let child_flags = vmm::walk_pte(FORK_VA).map(|p| p.flags());
        // SAFETY: возврат на parent AS.
        unsafe {
            vmm::load_cr3(parent);
        }
        let cf = child_flags.expect("fork-shm: child leaf");
        assert_kernel!(
            cf.contains(vmm::SHARED_BIT),
            "fork-shm: child leaf keeps SHARED_BIT"
        );
        assert_kernel!(
            cf.contains(PageTableFlags::WRITABLE),
            "fork-shm: child leaf stays writable"
        );
        assert_kernel!(
            !cf.contains(vmm::COW_BIT),
            "fork-shm: child leaf is not COW"
        );

        // Ребёнок не должен освободить кадр, который родитель ещё держит.
        let saved_cr3 = vmm::current_pml4_phys();
        // SAFETY: child inactive, drop идёт через HHDM.
        vmm::drop_user_space(child);
        // SAFETY: parent всё ещё активен.
        assert_eq_kernel!(saved_cr3, parent, "fork-shm: parent AS stayed active");
        assert_kernel!(
            vmm::virt_to_phys(FORK_VA).is_some(),
            "fork-shm: child teardown leaves the parent mapping alive"
        );
        // SAFETY: parent AS активен, отображение валидно.
        let still = unsafe { core::ptr::read_unaligned(FORK_VA as *const u64) };
        assert_eq_kernel!(
            still,
            AFTER,
            "fork-shm: parent mapping survives child teardown"
        );

        // Родительское отображение снимается вместе с его AS (`with_user_space`
        assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "fork-shm: close");
    })
    .is_some();
    restore_synth(me, saved);
    assert_kernel!(ran, "fork-shm: test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "fork-shm: routine returned every PMM frame"
    );
}

/// `/dev/vtconsole0` + `/dev/vtinput`: shared surface видит текст shell,
pub fn vtconsole_shared_surface_and_input() {
    let frames_before = pmm::free_frames();
    // Маркер печатается в framebuffer (не в serial) — его должен увидеть
    crate::fb_println!("vt-surface-marker");
    crate::kprintln!("[VT] selftest: opening /dev/vtconsole0");

    fn rd_u16(base: u64, off: u64) -> u16 {
        // SAFETY: base — валидное пользовательское отображение поверхности,
        // off внутри заголовка.
        unsafe { core::ptr::read_unaligned((base + off) as *const u16) }
    }
    fn rd_u32(base: u64, off: u64) -> u32 {
        // SAFETY: как выше.
        unsafe { core::ptr::read_unaligned((base + off) as *const u32) }
    }

    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        put_cstr(0, b"/dev/vtconsole0");
        let fd = match io_sys::sys_open(SCRATCH_VA, O_RDONLY, 0) {
            Ok(fd) => fd,
            Err(_) => {
                assert_eq_kernel!(0, 1, "vtconsole: open failed");
                return;
            }
        };
        assert_kernel!(
            vtsurface::is_active(),
            "vtconsole: open activates publishing"
        );

        // PGVT_IOC_INFO (32 байта) по адресу scratch+0x100.
        assert_eq_kernel!(
            io_sys::sys_ioctl(fd, vt_abi::PGVT_IOC_INFO, SCRATCH_VA + 0x100),
            Ok(0),
            "vtconsole: PGVT_IOC_INFO succeeds"
        );
        let info = vtsurface::info().expect("vtconsole: surface info");
        assert_eq_kernel!(get_u32(0x100), 1, "vtconsole: abi_version=1");
        assert_eq_kernel!(
            get_u32(0x104),
            info.total_bytes,
            "vtconsole: ioctl total_bytes"
        );
        assert_eq_kernel!(get_u32(0x108) as u16, info.cols, "vtconsole: ioctl cols");
        assert_eq_kernel!(get_u32(0x10c) as u16, info.rows, "vtconsole: ioctl rows");
        assert_eq_kernel!(get_u32(0x110), 16, "vtconsole: cell_size=16");
        assert_eq_kernel!(get_u32(0x114), 128, "vtconsole: header_len=128");

        let base = match mem_sys::sys_mmap(
            0,
            info.total_bytes as u64,
            PROT_READ as u64,
            MAP_SHARED as u64,
            fd,
            0,
        ) {
            Ok(base) => base,
            Err(_) => {
                assert_eq_kernel!(0, 1, "vtconsole: MAP_SHARED mmap failed");
                return;
            }
        };

        // Заголовок ABI v1: magic/version/header_len/чётный seq/размеры.
        assert_eq_kernel!(rd_u32(base, 0), vt_abi::MAGIC, "vtconsole: magic PGVT");
        assert_eq_kernel!(rd_u16(base, 4), vt_abi::VERSION, "vtconsole: version=1");
        assert_eq_kernel!(rd_u16(base, 6), 128, "vtconsole: header_len=128");
        let seq = rd_u32(base, 8);
        assert_eq_kernel!(seq & 1, 0, "vtconsole: mmap snapshot has an even seqlock");
        assert_eq_kernel!(rd_u16(base, 16) as u32, info.cols as u32, "vtconsole: cols");
        assert_eq_kernel!(rd_u16(base, 18) as u32, info.rows as u32, "vtconsole: rows");
        assert_eq_kernel!(rd_u32(base, 40), 128, "vtconsole: cells_offset=128");
        let cells_bytes = info.cols as u32 * info.rows as u32 * 16;
        assert_eq_kernel!(rd_u32(base, 44), cells_bytes, "vtconsole: cells_bytes");
        assert_eq_kernel!(rd_u32(base, 56), info.total_bytes, "vtconsole: total_bytes");
        let cx = rd_u16(base, 20);
        let cy = rd_u16(base, 22);
        assert_kernel!(
            cx < info.cols && cy < info.rows,
            "vtconsole: cursor inside grid"
        );

        // Найти маркер в видимой матрице: shell-текст опубликован снимком
        let mut marker_found = false;
        let mut marker_row = 0u16;
        for row in 0..info.rows as u32 {
            let mut line = alloc::string::String::new();
            for col in 0..info.cols as u32 {
                let off = 128 + (row * info.cols as u32 + col) * 16;
                let cp = rd_u32(base, off as u64);
                let ch = if cp == 0 {
                    ' '
                } else {
                    core::char::from_u32(cp).unwrap_or('?')
                };
                line.push(ch);
            }
            if line.contains("vt-surface-marker") {
                marker_found = true;
                marker_row = row as u16;
            }
        }
        assert_kernel!(
            marker_found,
            "vtconsole: shared surface contains the shell marker text"
        );
        assert_kernel!(
            marker_row < info.rows,
            "vtconsole: marker row inside the visible matrix"
        );

        // Отображение read-only на уровне PTE и с маркером VT_RO_BIT.
        let pte = vmm::walk_pte(base).expect("vtconsole: PTE exists");
        assert_kernel!(
            !pte.flags().contains(PageTableFlags::WRITABLE),
            "vtconsole: mmap is not writable"
        );
        assert_kernel!(
            pte.flags().contains(vmm::VT_RO_BIT),
            "vtconsole: mmap carries VT_RO_BIT"
        );
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base, 4096, (PROT_READ | PROT_WRITE) as u64),
            Err(Errno::EACCES),
            "vtconsole: mprotect(PROT_WRITE) is refused"
        );

        // read(2) fallback: один целостный снимок с начала.
        assert_eq_kernel!(
            io_sys::sys_read(fd, SCRATCH_VA + 0x800, 128),
            Ok(128),
            "vtconsole: read() returns the header snapshot"
        );
        assert_eq_kernel!(
            unsafe { core::ptr::read_unaligned((SCRATCH_VA + 0x800) as *const u32) },
            vt_abi::MAGIC,
            "vtconsole: read() snapshot starts with PGVT"
        );
        // Регрессия клиента `pagh-terminal --vt`: см. helper ниже.
        check_vtconsole_lazy_read(fd, info.total_bytes);

        assert_eq_kernel!(
            mem_sys::sys_munmap(base, info.total_bytes as u64),
            Ok(0),
            "vtconsole: munmap"
        );
        assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "vtconsole: close");
        assert_kernel!(
            !vtsurface::is_active(),
            "vtconsole: close deactivates publishing"
        );

        // vtinput: команда уходит в shell как typed key/text events.
        put_cstr(0, b"/dev/vtinput");
        let ifd = match io_sys::sys_open(SCRATCH_VA, O_WRONLY, 0) {
            Ok(fd) => fd,
            Err(_) => {
                assert_eq_kernel!(0, 1, "vtinput: open failed");
                return;
            }
        };
        let cmd = b"echo vtinput-ok\r";
        // ── Дедупликация ввода: пока клавиатурой владеет VT-клиент,
        // синтетический `CompatState`) защёлкивает владельца.
        evdev::reset();
        put(0x300, b"x");
        assert_eq_kernel!(
            io_sys::sys_write(ifd, SCRATCH_VA + 0x300, 1),
            Ok(1),
            "dedup: probe write to vtinput"
        );
        assert_kernel!(
            crate::drivers::vtinput::client_active(),
            "dedup: vtinput write from userspace marks the VT client"
        );
        while ps2_kbd::take_scancode().is_some() {}
        while crate::drivers::vtinput::take_input_event_for(0).is_some() {}
        evdev::reset();
        // Производитель только кладёт байт в очередь `inputd`; доставку
        ps2_kbd::inject_scancode(0x1E); // физический `a` make (USB-путь)
        crate::drivers::inputd::drain();
        assert_kernel!(
            !ps2_kbd::has_scancode(),
            "dedup: physical key is not duplicated into the shell ring"
        );
        assert_kernel!(
            evdev::pending() > 0,
            "dedup: event0 still receives the physical key (compositor)"
        );
        ps2_kbd::inject_scancode_from_vt(0x1E);
        assert_kernel!(
            ps2_kbd::has_scancode(),
            "dedup: the vtinput path is the single delivery to the shell"
        );
        while ps2_kbd::take_scancode().is_some() {}
        evdev::reset();
        crate::drivers::vtinput::reset();
        assert_kernel!(
            !crate::drivers::vtinput::client_active(),
            "dedup: reset clears the VT client latch"
        );

        put(0x300, cmd);
        assert_eq_kernel!(
            io_sys::sys_write(ifd, SCRATCH_VA + 0x300, cmd.len() as u64),
            Ok(cmd.len() as u64),
            "vtinput: write accepts the whole buffer"
        );
        assert_kernel!(
            crate::drivers::vtinput::has_input_for(0),
            "vtinput: bytes were translated into the shell text/key queue"
        );
        assert_eq_kernel!(io_sys::sys_close(ifd), Ok(0), "vtinput: close");
        // Сбросить только parser state; готовая команда остаётся для shell.
        crate::drivers::vtinput::reset();
    })
    .is_some();
    restore_synth(me, saved);
    vtsurface::reset_for_tests();
    assert_kernel!(ran, "vtconsole: syscall test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "vtconsole: routine returned every PMM frame (surface is preallocated)"
    );
    crate::kprintln!("[VT] selftest: vtinput injected; expecting shell echo after return");
}

/// Регрессия `read(2)` в ещё не подпертый буфер — ровно то, что делает
fn check_vtconsole_lazy_read(fd: u64, total_bytes: u32) {
    let rest = total_bytes as u64 - 128;
    let lazy = match mem_sys::sys_mmap(
        0,
        rest,
        (PROT_READ | PROT_WRITE) as u64,
        (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
        u64::MAX,
        0,
    ) {
        Ok(base) => base,
        Err(_) => {
            assert_eq_kernel!(0, 1, "vtconsole: lazy mmap for read() failed");
            return;
        }
    };
    assert_kernel!(
        vmm::virt_to_phys(lazy).is_none(),
        "vtconsole: regression buffer starts demand-paged"
    );
    assert_eq_kernel!(
        io_sys::sys_read(fd, lazy, rest),
        Ok(rest),
        "vtconsole: read() fills a demand-paged buffer"
    );
    let mut marker_rest = false;
    for cell in 0..(rest as usize / 16).saturating_sub(2) {
        // SAFETY: `lazy` — валидное пользовательское отображение длины
        // `rest`, страницы подперты чтением выше; codepoint лежит в первых
        // 4 байтах 16-байтной клетки.
        let cp = |k: usize| unsafe {
            core::ptr::read_unaligned((lazy as *const u8).add((cell + k) * 16) as *const u32)
        };
        if cp(0) == 'v' as u32 && cp(1) == 't' as u32 && cp(2) == '-' as u32 {
            marker_rest = true;
        }
    }
    assert_kernel!(
        marker_rest,
        "vtconsole: read() cell snapshot carries the shell marker"
    );
    assert_eq_kernel!(
        mem_sys::sys_munmap(lazy, rest),
        Ok(0),
        "vtconsole: munmap of the read() buffer"
    );
}

/// Регрессия ОБЩЕГО пути `read(2)`/`write(2)`: буфер, ни одна страница
pub fn madvise_dontneed_zero_refault() {
    let frames_before = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        let base = match mem_sys::sys_mmap(
            0,
            4 * 4096,
            3,
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ) {
            Ok(base) => base,
            Err(_) => {
                assert_kernel!(false, "madvise: mmap");
                return;
            }
        };
        if mem_sys::populate_user_out(base, 3 * 4096).is_err() {
            assert_kernel!(false, "madvise: populate source");
            return;
        }
        // SAFETY: три writable страницы подпёрты populate_user_out выше.
        unsafe {
            core::ptr::write_bytes(base as *mut u8, 0xA5, 3 * 4096);
        }
        let child = vmm::new_user_pml4().ok();
        let cloned =
            child.is_some_and(|p| vmm::fork_user_space_cow(vmm::current_pml4_phys(), p).is_ok());
        assert_kernel!(cloned, "madvise: create COW sibling");
        assert_eq_kernel!(
            mem_sys::sys_madvise(base + 1, 4096, 4),
            Err(Errno::EINVAL),
            "madvise: bad alignment"
        );
        assert_eq_kernel!(
            mem_sys::sys_madvise(base + 4096, 1, 4),
            Ok(0),
            "madvise: discard partial-page length"
        );
        assert_kernel!(
            vmm::virt_to_phys(base + 4096).is_none(),
            "madvise: discarded page no longer resident"
        );
        assert_kernel!(
            vmm::virt_to_phys(base + 3 * 4096).is_none(),
            "madvise: untouched lazy page stays lazy"
        );
        assert_eq_kernel!(
            mem_sys::populate_user_in(base + 4096, 4096),
            Ok(()),
            "madvise: zero refault"
        );
        // SAFETY: все три страницы снова резидентны; чтение не меняет COW.
        let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, 3 * 4096) };
        assert_kernel!(
            bytes[..4096].iter().all(|b| *b == 0xA5)
                && bytes[4096..8192].iter().all(|b| *b == 0)
                && bytes[8192..].iter().all(|b| *b == 0xA5),
            "madvise: zero only the rounded discarded range"
        );
        if let Some(child) = child {
            if cloned {
                if let Some(phys) = vmm::virt_to_phys_in(child, base + 4096) {
                    // SAFETY: sibling retains its COW reference to this RAM frame.
                    let old = unsafe { core::ptr::read(vmm::phys_to_virt(phys) as *const u8) };
                    assert_eq_kernel!(old, 0xA5, "madvise: COW sibling keeps original bytes");
                } else {
                    assert_kernel!(false, "madvise: sibling translation");
                }
            }
            vmm::drop_user_space(child);
        }
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base + 4096, 4096, PROT_READ as u64),
            Ok(0),
            "madvise: make page readonly"
        );
        assert_eq_kernel!(
            mem_sys::sys_madvise(base + 4096, 4096, 4),
            Ok(0),
            "madvise: readonly discard"
        );
        assert_eq_kernel!(
            mem_sys::populate_user_in(base + 4096, 1),
            Ok(()),
            "madvise: readonly zero refault"
        );
        assert_eq_kernel!(
            crate::arch::x86_64::linux::check_user_ptr_writable(base + 4096, 1),
            Err(Errno::EFAULT),
            "madvise: discard does not grant write permission"
        );
        assert_eq_kernel!(
            mem_sys::sys_madvise(base, 4 * 4096, 4),
            Ok(0),
            "madvise: discard mixed resident/lazy pages"
        );
        assert_eq_kernel!(
            mem_sys::sys_madvise(base, 4 * 4096, 4),
            Ok(0),
            "madvise: repeated discard is idempotent"
        );
        assert_eq_kernel!(
            mem_sys::sys_munmap(base, 4 * 4096),
            Ok(0),
            "madvise: munmap keeps its region contract"
        );
        // Два смежных mmap объединяются; рост второго должен сохранить первый.
        let alloc = || {
            mem_sys::sys_mmap(
                0,
                4096,
                3,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            )
        };
        assert_eq_kernel!(alloc(), Ok(base), "mremap: first page");
        assert_eq_kernel!(alloc(), Ok(base + 4096), "mremap: adjacent page");
        assert_eq_kernel!(
            mem_sys::sys_mremap(base + 4096, 4096, 8192, 0, 0),
            Ok(base + 4096),
            "mremap: grow suffix"
        );
        assert_eq_kernel!(
            mem_sys::sys_munmap(base, 3 * 4096),
            Ok(0),
            "mremap: prefix and extended suffix covered"
        );
    });
    restore_synth(me, saved);
    assert_kernel!(ran.is_some(), "madvise: user address space created");
    assert_eq_kernel!(pmm::free_frames(), frames_before, "madvise: no PMM leak");
}

/// Резолвер glibc передаёт в recvfrom до 64 КиБ ранее не тронутой
/// памяти. Проверяем и этот путь, и оптимизацию через FIONREAD.
pub fn lazy_udp_recvfrom() {
    use crate::arch::x86_64::linux::{
        abi::nr, errno::encode_errno, inet_sock, linux_dispatch, regs::SavedRegs,
    };
    use crate::net::{self, IpAddr, IpEndpoint, Ipv4Addr};
    use crate::task::fd::OpenObject;
    use core::sync::atomic::Ordering;

    const LEN: u64 = 65536;
    const FIONREAD: u64 = 0x541b;
    if net::iface_name().is_none() {
        crate::skip_kernel!("network", "recvfrom: no network stack");
        return;
    }
    let frames = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        let Ok(fd) = inet_sock::sys_socket_in(2, 2) else {
            assert_kernel!(false, "recvfrom: socket(AF_INET, SOCK_DGRAM)");
            return;
        };
        let handle = compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
            Some(OpenObject::InetUdp(sock)) => Some(sock.handle.load(Ordering::Relaxed)),
            _ => None,
        })
        .flatten();
        let Some(handle) = handle else {
            assert_kernel!(false, "recvfrom: UDP fd installed");
            return;
        };
        let Ok(base) = mem_sys::sys_mmap(
            0,
            LEN + 8192,
            (PROT_READ | PROT_WRITE) as u64,
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ) else {
            assert_kernel!(false, "recvfrom: lazy mmap");
            return;
        };
        // Пересечь 17 страниц, sockaddr разместить отдельно в ленивом хвосте.
        let buf = base + 0xee0;
        let addr = base + LEN + 4096;
        let src = IpEndpoint::new(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)), 53);
        let recv = |dst, peer, len| {
            let mut regs = SavedRegs {
                rax: nr::RECVFROM,
                rdi: fd,
                rsi: dst,
                rdx: LEN,
                r10: 0x40, // MSG_DONTWAIT: никогда не спим внутри selftest
                r8: peer,
                r9: len,
                ..SavedRegs::default()
            };
            linux_dispatch(&mut regs, 0)
        };
        put_u32(0x200, 16);
        put_i32(0x300, fd as i32);
        put(0x304, &1i16.to_ne_bytes()); // POLLIN
        let poll = || io_sys::sys_poll(SCRATCH_VA + 0x300, 1, 0);
        assert_eq_kernel!(poll(), Ok(0), "recvfrom: initially empty");
        assert_kernel!(
            net::selftest_udp_input(handle, src, &[0x5a; 61]),
            "recvfrom: enqueue response"
        );
        assert_kernel!(
            net::selftest_udp_input(handle, src, &[]),
            "recvfrom: enqueue empty datagram"
        );
        assert_eq_kernel!(poll(), Ok(1), "recvfrom: POLLIN");
        assert_eq_kernel!(
            recv(0, 0, 0),
            encode_errno(Errno::EFAULT),
            "recvfrom: bad buffer"
        );
        for _ in 0..2 {
            assert_eq_kernel!(
                io_sys::sys_ioctl(fd, FIONREAD, SCRATCH_VA + 0x204),
                Ok(0),
                "recvfrom: ioctl"
            );
            assert_eq_kernel!(
                get_u32(0x204),
                61,
                "recvfrom: FIONREAD preserves first packet"
            );
        }
        assert_kernel!(
            vmm::virt_to_phys(buf).is_none(),
            "recvfrom: buffer starts lazy"
        );
        let n = recv(buf, addr, SCRATCH_VA + 0x200);
        assert_eq_kernel!(n, 61, "recvfrom: demand-paged 64 KiB");
        assert_eq_kernel!(get_u32(0x200), 16, "recvfrom: sockaddr_in length");
        if n == 61 && vmm::virt_to_phys(buf).is_some() && vmm::virt_to_phys(addr).is_some() {
            // SAFETY: успешная копия в две резидентные страницы свежего PML4;
            // оба диапазона лежат целиком внутри своих страниц.
            let payload = unsafe { core::slice::from_raw_parts(buf as *const u8, 61) };
            let peer = unsafe { core::slice::from_raw_parts(addr as *const u8, 8) };
            assert_eq_kernel!(payload, &[0x5a; 61], "recvfrom: payload");
            assert_eq_kernel!(
                peer,
                &[2, 0, 0, 53, 10, 0, 2, 3],
                "recvfrom: family, port and address"
            );
        } else {
            assert_kernel!(false, "recvfrom: both output pages backed");
        }
        assert_eq_kernel!(
            io_sys::sys_ioctl(fd, FIONREAD, SCRATCH_VA + 0x204),
            Ok(0),
            "recvfrom: empty packet ioctl"
        );
        assert_eq_kernel!(get_u32(0x204), 0, "recvfrom: empty datagram length");
        assert_eq_kernel!(poll(), Ok(1), "recvfrom: empty datagram still readable");
        assert_eq_kernel!(
            recv(buf, 0, u64::MAX),
            0,
            "recvfrom: NULL address ignores length"
        );
        assert_eq_kernel!(poll(), Ok(0), "recvfrom: queue drained");
        assert_eq_kernel!(
            recv(buf, 0, 0),
            encode_errno(Errno::EAGAIN),
            "recvfrom: DONTWAIT on empty queue"
        );
        assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "recvfrom: close");
        // Вызов через диспетчер: прямой sys_socket_in не поймает ошибку
        // выбора AF_UNIX для AF_INET6. На проводе ответ от IPv4-сервера.
        let mut socket = SavedRegs {
            rax: nr::SOCKET,
            rdi: 10,          // AF_INET6
            rsi: 2 | 0x80000, // SOCK_DGRAM | SOCK_CLOEXEC
            rdx: 17,          // IPPROTO_UDP
            ..SavedRegs::default()
        };
        let fd6 = linux_dispatch(&mut socket, 0);
        let handle6 = compat::with_current_compat(|cs| match cs.fds.lock().get(fd6 as u32) {
            Some(OpenObject::InetUdp(sock)) => Some(sock.handle.load(Ordering::Relaxed)),
            _ => None,
        })
        .flatten();
        if let Some(h) = handle6 {
            assert_kernel!(
                net::selftest_udp_input(h, src, &[1]),
                "recvfrom: dual-stack input"
            );
            put(0x400, &[0xaa; 28]);
            put_u32(0x200, 28);
            let mut rx = SavedRegs {
                rax: nr::RECVFROM,
                rdi: fd6,
                rsi: buf,
                rdx: 1,
                r10: 0x40,
                r8: SCRATCH_VA + 0x400,
                r9: SCRATCH_VA + 0x200,
                ..SavedRegs::default()
            };
            assert_eq_kernel!(linux_dispatch(&mut rx, 0), 1, "recvfrom: dual-stack reply");
            assert_eq_kernel!(get_u32(0x200), 28, "recvfrom: sockaddr_in6 length");
            let mut want = [0u8; 28];
            want[..4].copy_from_slice(&[10, 0, 0, 53]);
            want[18..24].copy_from_slice(&[0xff, 0xff, 10, 0, 2, 3]);
            let got: [u8; 28] = core::array::from_fn(|i| get_u8(0x400 + i as u64));
            assert_eq_kernel!(got, want, "recvfrom: IPv4-mapped DNS peer");

            // musl принимает ответы резолвера через recvmsg и проверяет
            // адрес nameserver. Короткий iovec должен выставить MSG_TRUNC,
            // а следующий вызов уже не должен видеть хвост той же посылки.
            let recvmsg = |flags| {
                let mut msg = SavedRegs {
                    rax: nr::RECVMSG,
                    rdi: fd6,
                    rsi: SCRATCH_VA + 0x500,
                    rdx: flags,
                    ..SavedRegs::default()
                };
                linux_dispatch(&mut msg, 0)
            };
            put(0x400, &[0xaa; 28]);
            put_iovec(0x600, SCRATCH_VA + 0x700, 1);
            put_iovec(0x610, SCRATCH_VA + 0x710, 2);
            put_msghdr(0x500, SCRATCH_VA + 0x600, 2, SCRATCH_VA + 0x800, 32);
            put_u64(0x500, SCRATCH_VA + 0x400);
            put_u32(0x508, 28);
            assert_kernel!(
                net::selftest_udp_input(h, src, b"abcd"),
                "recvmsg: UDP input"
            );
            assert_eq_kernel!(recvmsg(0x40), 3, "recvmsg: bytes copied");
            assert_eq_kernel!(get_u8(0x700), b'a', "recvmsg: first iovec");
            assert_eq_kernel!(
                [get_u8(0x710), get_u8(0x711)],
                *b"bc",
                "recvmsg: second iovec"
            );
            assert_eq_kernel!(get_u32(0x508), 28, "recvmsg: sockaddr_in6 length");
            let got: [u8; 28] = core::array::from_fn(|i| get_u8(0x400 + i as u64));
            assert_eq_kernel!(got, want, "recvmsg: IPv4-mapped DNS peer");
            assert_eq_kernel!(get_u64(0x528), 0, "recvmsg: no ancillary data");
            assert_eq_kernel!(get_u32(0x530), 0x20, "recvmsg: output MSG_TRUNC only");
            assert_eq_kernel!(
                recvmsg(0x40),
                encode_errno(Errno::EAGAIN),
                "recvmsg: discarded tail"
            );
            assert_kernel!(
                net::selftest_udp_input(h, src, b"xy"),
                "recvmsg: next packet"
            );
            assert_eq_kernel!(recvmsg(0x40), 2, "recvmsg: complete packet");
            assert_eq_kernel!(get_u32(0x530), 0, "recvmsg: clears MSG_TRUNC");
            put_msghdr(0x500, 0, 0, 0, 0);
            assert_kernel!(
                net::selftest_udp_input(h, src, b"xyz"),
                "recvmsg: length probe"
            );
            assert_eq_kernel!(
                recvmsg(0x60),
                3,
                "recvmsg: input MSG_TRUNC returns full length"
            );
            assert_eq_kernel!(
                recvmsg(0x40),
                encode_errno(Errno::EAGAIN),
                "recvmsg: zero capacity consumed packet"
            );
        } else {
            assert_kernel!(false, "socket: AF_INET6 dispatched to UDP");
        }
        if (fd6 as i64) >= 0 {
            assert_eq_kernel!(
                io_sys::sys_close(fd6),
                Ok(0),
                "recvfrom: close dual-stack fd"
            );
        }
        assert_eq_kernel!(
            mem_sys::sys_munmap(base, LEN + 8192),
            Ok(0),
            "recvfrom: munmap"
        );
    });
    restore_synth(me, saved);
    assert_kernel!(ran.is_some(), "recvfrom: scratch user space");
    assert_eq_kernel!(pmm::free_frames(), frames, "recvfrom: no PMM leak");
}

/// Жизненный цикл страниц `/tmp`: нулевая дыра, переход через границу,
/// обрезка внутри страницы, отказ роста и открытый после unlink файл.
pub fn ramfs_page_lifetime() {
    use crate::vfs::{ramfs::RamDir, VfsError, VfsNode};

    let dir = RamDir::new("private");
    let Ok(file) = dir.create_file("data") else {
        assert_kernel!(false, "ramfs: create file");
        return;
    };
    let before = pmm::free_frames();
    assert_eq_kernel!(file.write(4094, b"abcd"), Ok(4), "ramfs: page split");
    assert_eq_kernel!(pmm::free_frames() + 2, before, "ramfs: two owned pages");
    let mut bytes = [0xff; 6];
    assert_eq_kernel!(file.read(4092, &mut bytes), Ok(6), "ramfs: read split");
    assert_eq_kernel!(bytes, *b"\0\0abcd", "ramfs: zero-filled gap");
    assert_eq_kernel!(file.truncate(4095), Ok(()), "ramfs: shrink");
    assert_eq_kernel!(pmm::free_frames() + 1, before, "ramfs: released tail");
    assert_eq_kernel!(file.truncate(4098), Ok(()), "ramfs: regrow");
    assert_eq_kernel!(
        file.truncate(u64::MAX),
        Err(VfsError::NoSpace),
        "ramfs: budget"
    );
    assert_eq_kernel!(
        file.write(u64::MAX, b"x"),
        Err(VfsError::InvalidArgument),
        "ramfs: overflow"
    );
    assert_eq_kernel!(file.size(), 4098, "ramfs: failure keeps EOF");
    assert_eq_kernel!(dir.remove("data"), Ok(()), "ramfs: unlink");
    assert_eq_kernel!(
        file.read(4092, &mut bytes),
        Ok(6),
        "ramfs: open after unlink"
    );
    assert_eq_kernel!(bytes, *b"\0\0a\0\0\0", "ramfs: truncated bytes stay zero");
    drop(file);
    assert_eq_kernel!(
        pmm::free_frames(),
        before,
        "ramfs: final close releases frames"
    );
}

/// glibc readdir даёт getdents64 свежий ленивый буфер на 32 КиБ.
/// Используем собственный снимок каталога, не трогая пользовательский `/tmp`.
pub fn lazy_getdents() {
    use crate::task::fd::OpenObject;
    use crate::vfs::{ramfs::RamDir, VfsNode};

    let frames = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        let dir = Arc::new(RamDir::new("dir"));
        let Ok(child) = dir.create_file("data") else {
            assert_kernel!(false, "getdents: create child");
            return;
        };
        let Some(Ok(fd)) = compat::with_current_compat(|cs| {
            cs.fds.lock().alloc(OpenObject::Dir {
                node: dir,
                path: "/tmp".into(),
                children: alloc::vec![child],
                index: 0,
            })
        }) else {
            assert_kernel!(false, "getdents: open directory");
            return;
        };
        const LEN: u64 = 32768;
        let Ok(base) = mem_sys::sys_mmap(
            0,
            LEN,
            (PROT_READ | PROT_WRITE) as u64,
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ) else {
            assert_kernel!(false, "getdents: lazy mmap");
            return;
        };
        let read = |dst, n| io_sys::sys_getdents64(fd as u64, dst, n);
        assert_eq_kernel!(
            read(base, 23),
            Err(Errno::EINVAL),
            "getdents: no partial records"
        );
        assert_eq_kernel!(
            mem_sys::sys_mprotect(base, 4096, PROT_READ as u64),
            Ok(0),
            "getdents: protect"
        );
        assert_eq_kernel!(read(base, LEN), Err(Errno::EFAULT), "getdents: readonly");
        let buf = base + 8192 - 20;
        assert_kernel!(
            vmm::virt_to_phys(buf).is_none(),
            "getdents: lazy destination"
        );
        let got = read(buf, LEN - (buf - base));
        assert_eq_kernel!(got, Ok(24), "getdents: fault did not advance cursor");
        if got == Ok(24) {
            let name = io_sys::read_user_cstr(buf + 19);
            assert_eq_kernel!(name.as_deref(), Ok("data"), "getdents: name across pages");
        }
        assert_kernel!(
            vmm::virt_to_phys(base + 12288).is_none(),
            "getdents: unused pages stay lazy"
        );
        assert_eq_kernel!(read(buf, 4096), Ok(0), "getdents: EOF");
        assert_eq_kernel!(io_sys::sys_close(fd as u64), Ok(0), "getdents: close");
        assert_eq_kernel!(mem_sys::sys_munmap(base, LEN), Ok(0), "getdents: munmap");
    });
    restore_synth(me, saved);
    assert_kernel!(ran.is_some(), "getdents: user space");
    assert_eq_kernel!(pmm::free_frames(), frames, "getdents: no PMM leak");
}

/// GNU tar открывает каталог назначения единожды. Последующие операции
/// относительны к нему; GNU chmod может оставить mode в r10 (не аргумент).
pub fn relative_file_syscalls() {
    use crate::arch::x86_64::linux::{
        abi::nr, errno::encode_errno, linux_dispatch, regs::SavedRegs,
    };

    let frames = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        const ROOT: u64 = SCRATCH_VA;
        const SUB: u64 = ROOT + 128;
        const FILE: u64 = ROOT + 256;
        const TARGET: u64 = ROOT + 384;
        const AT_REMOVEDIR: u64 = 0x200;
        const AT_EMPTY_PATH: u64 = 0x1000;
        put_cstr(0, b"/tmp/.pagh-selftest-at");
        put_cstr(128, b"bin");
        put_cstr(256, b"bin/tool");
        put_cstr(384, b"/dev/null");
        put_cstr(512, b"");
        // Не трогаем прежнее содержимое, если это имя уже занято.
        if io_sys::sys_mkdir(ROOT, 0o700).is_err() {
            assert_kernel!(false, "at: create private directory");
            return;
        }
        if let Ok(dirfd) = io_sys::sys_open(ROOT, O_RDONLY, 0) {
            let call = |nr, arg, r10| {
                let mut regs = SavedRegs {
                    rax: nr,
                    rdi: dirfd,
                    rsi: FILE,
                    rdx: arg,
                    r10,
                    ..SavedRegs::default()
                };
                linux_dispatch(&mut regs, 0)
            };
            assert_eq_kernel!(io_sys::sys_mkdirat(dirfd, SUB, 0o700), Ok(0), "at: mkdirat");
            if let Ok(fd) = io_sys::sys_openat(dirfd, FILE, O_RDWR | 0o100 | 0o200, 0o600) {
                assert_eq_kernel!(
                    io_sys::sys_openat(fd, SUB, O_RDONLY, 0),
                    Err(Errno::ENOTDIR),
                    "at: file is not directory"
                );
                assert_eq_kernel!(
                    io_sys::sys_newfstatat(fd, ROOT + 512, ROOT + 768, AT_EMPTY_PATH),
                    Ok(0),
                    "at: fstat empty path"
                );
                assert_eq_kernel!(
                    call(nr::FACCESSAT, 1, 0o755),
                    encode_errno(Errno::EACCES),
                    "at: no execute bit"
                );
                assert_eq_kernel!(call(nr::FCHMODAT, 0o755, 0o755), 0, "at: chmod ignores r10");
                assert_eq_kernel!(
                    call(nr::FACCESSAT, 1, u64::MAX),
                    0,
                    "at: access ignores r10"
                );
                assert_eq_kernel!(
                    call(nr::FACCESSAT2, 1, u64::MAX),
                    encode_errno(Errno::EINVAL),
                    "at: access2 checks r10"
                );
                assert_eq_kernel!(
                    io_sys::sys_renameat2(dirfd, FILE, u64::MAX, TARGET, 1),
                    Err(Errno::EXDEV),
                    "at: cross-mount rename"
                );
                assert_eq_kernel!(
                    io_sys::sys_unlinkat(dirfd, SUB, AT_REMOVEDIR),
                    Err(Errno::ENOTEMPTY),
                    "at: nonempty directory"
                );
                assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "at: close file");
                assert_eq_kernel!(
                    io_sys::sys_unlinkat(dirfd, FILE, 0),
                    Ok(0),
                    "at: unlink file"
                );
            } else {
                assert_kernel!(false, "at: openat create");
            }
            assert_eq_kernel!(
                io_sys::sys_unlinkat(dirfd, SUB, AT_REMOVEDIR),
                Ok(0),
                "at: remove subdir"
            );
            assert_eq_kernel!(io_sys::sys_close(dirfd), Ok(0), "at: close directory");
            assert_eq_kernel!(
                io_sys::sys_openat(dirfd, SUB, O_RDONLY, 0),
                Err(Errno::EBADF),
                "at: closed directory"
            );
        } else {
            assert_kernel!(false, "at: open directory");
        }
        assert_eq_kernel!(
            io_sys::sys_rmdir(ROOT),
            Ok(0),
            "at: remove private directory"
        );
    });
    restore_synth(me, saved);
    assert_kernel!(ran.is_some(), "at: user space");
    assert_eq_kernel!(pmm::free_frames(), frames, "at: no PMM leak");
}

pub fn lazy_anon_user_buffers() {
    let frames_before = pmm::free_frames();
    // 3 страницы данных через pipe: ёмкость 64 КиБ, запись не блокируется.
    const DATA: u64 = 3 * 4096;
    const CHUNK: usize = 0x800; // scratch-страница: шаблон в 0x800..0x1000
    let mut pattern = alloc::vec::Vec::with_capacity(CHUNK);
    for i in 0..CHUNK {
        pattern.push((i % 251) as u8);
    }
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        put_u32(0x200, 0);
        put_u32(0x204, 0);
        assert_eq_kernel!(
            io_sys::sys_pipe(SCRATCH_VA + 0x200),
            Ok(0),
            "userbuf: pipe() for the lazy-buffer regression"
        );
        let rd = get_u32(0x200) as u64;
        let wr = get_u32(0x204) as u64;

        // ── read(2) в ленивый anon-буфер: 8 страниц приёмника, 3 страницы
        let rdbuf = match mem_sys::sys_mmap(
            0,
            8 * 4096,
            (PROT_READ | PROT_WRITE) as u64,
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ) {
            Ok(base) => base,
            Err(_) => {
                assert_eq_kernel!(0, 1, "userbuf: lazy read mmap failed");
                return;
            }
        };
        assert_kernel!(
            vmm::virt_to_phys(rdbuf).is_none(),
            "userbuf: read buffer starts demand-paged"
        );
        // Наполнить pipe шаблоном через настоящий write(2).
        put(0x800, &pattern);
        let mut written = 0u64;
        while written < DATA {
            match io_sys::sys_write(wr, SCRATCH_VA + 0x800, CHUNK as u64) {
                Ok(n) if n > 0 => written += n,
                other => {
                    assert_eq_kernel!(other, Ok(CHUNK as u64), "userbuf: prime the pipe");
                    return;
                }
            }
        }
        let mut got = 0u64;
        while got < DATA {
            let n = match io_sys::sys_read(rd, rdbuf + got, 8 * 4096 - got) {
                Ok(n) if n > 0 => n,
                other => {
                    assert_eq_kernel!(
                        other,
                        Ok(DATA - got),
                        "userbuf: read() into a demand-paged buffer"
                    );
                    return;
                }
            };
            got += n;
        }
        assert_eq_kernel!(got, DATA, "userbuf: read() filled all buffered bytes");
        let mut payload_ok = true;
        for i in 0..DATA as usize {
            // SAFETY: `rdbuf` — отображение длины 8 страниц; байты
            // 0..DATA подперты чтением выше.
            let b = unsafe { core::ptr::read_volatile((rdbuf + i as u64) as *const u8) };
            if b != pattern[i % CHUNK] {
                payload_ok = false;
                break;
            }
        }
        assert_kernel!(payload_ok, "userbuf: read() payload matches the pattern");
        // min(count, available): приёмник объявлен на 8 страниц, данных 3,
        // дальше, обязано остаться ленивым — иначе `read` подпёр бы весь
        assert_kernel!(
            vmm::virt_to_phys(rdbuf + DATA - 1).is_some(),
            "userbuf: the last copied page is resident"
        );
        assert_kernel!(
            vmm::virt_to_phys(rdbuf + 8 * 4096 - 1).is_none(),
            "userbuf: pages past min(count, available) stay lazy"
        );

        // ── write(2) из ленивого anon-буфера: страницы источника подпирает
        let src = match mem_sys::sys_mmap(
            0,
            3 * 4096,
            (PROT_READ | PROT_WRITE) as u64,
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ) {
            Ok(base) => base,
            Err(_) => {
                assert_eq_kernel!(0, 1, "userbuf: lazy write mmap failed");
                return;
            }
        };
        assert_kernel!(
            vmm::virt_to_phys(src).is_none(),
            "userbuf: write source starts demand-paged"
        );
        assert_eq_kernel!(
            io_sys::sys_write(wr, src, 3 * 4096),
            Ok(3 * 4096),
            "userbuf: write() accepts a demand-paged source"
        );
        assert_kernel!(
            vmm::virt_to_phys(src).is_some(),
            "userbuf: write() backed the source pages"
        );

        // ── Настоящие отказы остаются EFAULT ──
        let pn = match mem_sys::sys_mmap(
            0,
            4096,
            0, // PROT_NONE
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ) {
            Ok(base) => base,
            Err(_) => {
                assert_eq_kernel!(0, 1, "userbuf: PROT_NONE mmap failed");
                return;
            }
        };
        put(0x800, &[0x5A; 8]);
        assert_eq_kernel!(
            io_sys::sys_write(wr, SCRATCH_VA + 0x800, 8),
            Ok(8),
            "userbuf: prime the pipe with one refusal probe"
        );
        assert_eq_kernel!(
            io_sys::sys_read(rd, pn, 8),
            Err(Errno::EFAULT),
            "userbuf: read() into PROT_NONE is EFAULT"
        );
        assert_eq_kernel!(
            io_sys::sys_write(wr, pn, 8),
            Err(Errno::EFAULT),
            "userbuf: write() from PROT_NONE is EFAULT"
        );
        // Адрес в пользовательской половине, но вне всех регионов.
        const WILD: u64 = 0x0000_7abc_0000_0000;
        put(0x800, &[0x11; 8]);
        assert_eq_kernel!(
            io_sys::sys_write(wr, SCRATCH_VA + 0x800, 8),
            Ok(8),
            "userbuf: prime the pipe for the wild-address probe"
        );
        assert_eq_kernel!(
            io_sys::sys_read(rd, WILD, 8),
            Err(Errno::EFAULT),
            "userbuf: read() into an unregistered user address is EFAULT"
        );
        // Огромный `count` не должен превращаться в panic кучи ядра
        // (`panic = abort` = машина мертва): буфер под копию выделяется
        assert_eq_kernel!(
            io_sys::sys_read(rd, SCRATCH_VA, 0x7FFF_FFFF),
            Err(Errno::ENOMEM),
            "userbuf: a 2 GiB count is ENOMEM, not a heap panic"
        );
        // `write(2)` с тем же `count`: диапазон не покрыт ленивым регионом,
        assert_eq_kernel!(
            io_sys::sys_write(wr, SCRATCH_VA, 0x7FFF_FFFF),
            Err(Errno::EFAULT),
            "userbuf: a 2 GiB write with a non-lazy tail is EFAULT"
        );
        // Адрес ядра отсекается диапазонной проверкой ещё до копии.
        assert_eq_kernel!(
            io_sys::sys_read(rd, 0xffff_8000_0000_0000, 8),
            Err(Errno::EFAULT),
            "userbuf: kernel address is EFAULT"
        );
        assert_eq_kernel!(
            io_sys::sys_write(wr, 0xffff_8000_0000_0000, 8),
            Err(Errno::EFAULT),
            "userbuf: kernel address is EFAULT on write"
        );

        assert_eq_kernel!(io_sys::sys_close(rd), Ok(0), "userbuf: close read end");
        assert_eq_kernel!(io_sys::sys_close(wr), Ok(0), "userbuf: close write end");
        assert_eq_kernel!(
            mem_sys::sys_munmap(rdbuf, 8 * 4096),
            Ok(0),
            "userbuf: munmap read buffer"
        );
        assert_eq_kernel!(
            mem_sys::sys_munmap(src, 3 * 4096),
            Ok(0),
            "userbuf: munmap src"
        );
        assert_eq_kernel!(
            mem_sys::sys_munmap(pn, 4096),
            Ok(0),
            "userbuf: munmap PROT_NONE"
        );
    })
    .is_some();
    restore_synth(me, saved);
    assert_kernel!(ran, "userbuf: syscall test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "userbuf: routine returned every PMM frame"
    );
}

/// SCM_RIGHTS по AF_UNIX socketpair: данные и memfd в одном `sendmsg`,
pub fn scm_rights_memfd_passing() {
    let frames_before = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        assert_eq_kernel!(
            io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
            Ok(0),
            "scm: socketpair(AF_UNIX, SOCK_STREAM)"
        );
        let a = get_u32(0x40) as u64;
        let b = get_u32(0x44) as u64;
        assert_kernel!(a != b, "scm: socketpair gives two distinct ends");

        // ── данные + memfd в одном sendmsg ──
        const MAGIC: u64 = 0x5343_4D52_4947_4854; // "SCMRIGHT"
        let (memfd, node) = make_shm(b"scm-one", MAGIC);
        put(0x100, b"HELLO");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 5);
        let space = put_cmsg_rights(0x180, &[memfd as i32]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(5),
            "scm: sendmsg carries payload + fd in one call"
        );
        // Отправитель не теряет дескриптор.
        assert_eq_kernel!(read_shm_word(memfd), MAGIC, "scm: sender keeps its fd");

        // ── recvmsg отдаёт данные, cmsg и новый fd ──
        put(0x140, &[0u8; 32]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 32);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(5),
            "scm: recvmsg returns the payload"
        );
        // SAFETY: scratch writable, данные лежат по 0x140.
        let data = unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 5) };
        assert_eq_kernel!(data, b"HELLO", "scm: payload arrives with the fd");
        assert_eq_kernel!(get_u64(0x1c0), 20, "scm: cmsg_len = CMSG_LEN(4)");
        assert_eq_kernel!(get_u32(0x1c0 + 8), 1, "scm: cmsg_level = SOL_SOCKET");
        assert_eq_kernel!(get_u32(0x1c0 + 12), 1, "scm: cmsg_type = SCM_RIGHTS");
        let got = get_i32(0x1c0 + 16);
        assert_kernel!(got >= 3, "scm: received fd is a dynamic descriptor");
        assert_kernel!(
            got as u64 != memfd,
            "scm: receiver gets a dup, not the sender's number"
        );
        assert_eq_kernel!(
            io_sys::sys_fcntl(got as u64, 3 /*F_GETFL*/, 0),
            Ok(2 /*O_RDWR*/),
            "scm: received fd inherits the sender's access mode"
        );
        assert_eq_kernel!(
            get_u64(0x080 + 40),
            24,
            "scm: msg_controllen = CMSG_SPACE(sizeof(int))"
        );
        assert_eq_kernel!(get_u32(0x080 + 8), 0, "scm: msg_namelen = 0");
        assert_eq_kernel!(get_u32(0x080 + 48), 0, "scm: no MSG_CTRUNC");

        // ── dup ссылается на тот же открытый файл ──
        let node2 = io_sys::file_node_for_fd(got as u32).expect("scm: received fd node");
        assert_kernel!(
            Arc::ptr_eq(&node, &node2),
            "scm: received fd refers to the same open file"
        );

        // ── MAP_SHARED полученного fd: те же физические страницы ──
        let base = mem_sys::sys_mmap(
            0,
            4096,
            (PROT_READ | PROT_WRITE) as u64,
            MAP_SHARED as u64,
            memfd,
            0,
        )
        .expect("scm: mmap sender memfd");
        assert_eq_kernel!(get_u64(0x300), MAGIC, "scm: scratch seed intact");
        // SAFETY: отображение MAP_SHARED writable на 4096 байт.
        assert_eq_kernel!(
            unsafe { core::ptr::read_unaligned(base as *const u64) },
            MAGIC,
            "scm: sender mapping sees the seed"
        );
        let base2 = mem_sys::sys_mmap(
            0,
            4096,
            (PROT_READ | PROT_WRITE) as u64,
            MAP_SHARED as u64,
            got as u64,
            0,
        )
        .expect("scm: mmap received fd");
        // SAFETY: оба отображения валидны и MAP_SHARED.
        assert_eq_kernel!(
            unsafe { core::ptr::read_unaligned(base2 as *const u64) },
            MAGIC,
            "scm: mmap of the received fd aliases the sender's page"
        );
        // SAFETY: как выше.
        unsafe {
            core::ptr::write_unaligned((base2 + 8) as *mut u64, !MAGIC);
        }
        // SAFETY: как выше.
        assert_eq_kernel!(
            unsafe { core::ptr::read_unaligned((base + 8) as *const u64) },
            !MAGIC,
            "scm: write through the received mapping is visible to the sender"
        );

        // Закрытие отправного fd не вырывает страницы из-под отображения и
        assert_eq_kernel!(io_sys::sys_close(memfd), Ok(0), "scm: close sender fd");
        // SAFETY: отображение живо (держит кадр).
        assert_eq_kernel!(
            unsafe { core::ptr::read_unaligned(base2 as *const u64) },
            MAGIC,
            "scm: page survives the sender's close"
        );
        assert_eq_kernel!(
            read_shm_word(got as u64),
            MAGIC,
            "scm: received fd still reads"
        );
        assert_eq_kernel!(
            mem_sys::sys_munmap(base2, 4096),
            Ok(0),
            "scm: munmap received"
        );
        assert_eq_kernel!(mem_sys::sys_munmap(base, 4096), Ok(0), "scm: munmap sender");
        assert_eq_kernel!(
            io_sys::sys_close(got as u64),
            Ok(0),
            "scm: close received fd"
        );

        // ── два fd в одном cmsg + MSG_CMSG_CLOEXEC ──
        let (m1, n1) = make_shm(b"scm-two-a", 0x1111_2222_3333_4444);
        let (m2, n2) = make_shm(b"scm-two-b", 0x5555_6666_7777_8888);
        put(0x100, b"XY");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 2);
        let space = put_cmsg_rights(0x180, &[m1 as i32, m2 as i32]);
        assert_eq_kernel!(space, 24, "scm: CMSG_SPACE(2*sizeof(int)) = 24");
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(2),
            "scm: sendmsg with two fds"
        );
        put(0x140, &[0u8; 16]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0x4000_0000 /*MSG_CMSG_CLOEXEC*/),
            Ok(2),
            "scm: recvmsg with MSG_CMSG_CLOEXEC"
        );
        assert_eq_kernel!(get_u64(0x1c0), 24, "scm: one cmsg with two fd");
        let f1 = get_i32(0x1c0 + 16);
        let f2 = get_i32(0x1c0 + 20);
        assert_kernel!(
            f1 != f2 && f1 >= 3 && f2 >= 3,
            "scm: two distinct installed fds"
        );
        // SAFETY: scratch readable; узлы установленных fd.
        assert_kernel!(
            io_sys::file_node_for_fd(f1 as u32)
                .map(|n| Arc::ptr_eq(&n, &n1))
                .unwrap_or(false),
            "scm: first fd is the dup of the first passed fd"
        );
        assert_kernel!(
            io_sys::file_node_for_fd(f2 as u32)
                .map(|n| Arc::ptr_eq(&n, &n2))
                .unwrap_or(false),
            "scm: second fd is the dup of the second passed fd"
        );
        assert_eq_kernel!(
            io_sys::sys_fcntl(f1 as u64, 1 /*F_GETFD*/, 0),
            Ok(1),
            "scm: MSG_CMSG_CLOEXEC sets FD_CLOEXEC on the received fd"
        );
        assert_eq_kernel!(
            io_sys::sys_fcntl(f2 as u64, 1, 0),
            Ok(1),
            "scm: every received fd is close-on-exec"
        );
        // execve вычищает ровно close_cloexec-множество (task/process.rs).
        assert_kernel!(
            compat::with_current_compat(|cs| {
                cs.fds.lock().close_cloexec();
            })
            .is_some(),
            "scm: simulates exec close-on-exec sweep"
        );
        assert_eq_kernel!(
            io_sys::sys_fcntl(f1 as u64, 1, 0),
            Err(Errno::EBADF),
            "scm: cloexec fd is gone after exec"
        );
        assert_eq_kernel!(
            io_sys::sys_fcntl(f2 as u64, 1, 0),
            Err(Errno::EBADF),
            "scm: second cloexec fd is gone after exec"
        );
        assert_eq_kernel!(
            io_sys::sys_fcntl(a as u64, 1, 0),
            Ok(0),
            "scm: inherited sockets survive the exec sweep"
        );
        assert_eq_kernel!(io_sys::sys_close(m1), Ok(0), "scm: close m1");
        assert_eq_kernel!(io_sys::sys_close(m2), Ok(0), "scm: close m2");
        assert_eq_kernel!(io_sys::sys_close(a as u64), Ok(0), "scm: close end a");
        assert_eq_kernel!(io_sys::sys_close(b as u64), Ok(0), "scm: close end b");
    })
    .is_some();
    restore_synth(me, saved);
    assert_kernel!(ran, "scm: fd passing test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "scm: fd passing routine returned every PMM frame"
    );
}

/// `SCM_RIGHTS` после **обычной** записи в тот же поток — форма `SHM_OFFER`.
pub fn scm_rights_after_plain_write() {
    let frames_before = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        assert_eq_kernel!(
            io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
            Ok(0),
            "scm-plain: socketpair(AF_UNIX, SOCK_STREAM)"
        );
        let a = get_u32(0x40) as u64;
        let b = get_u32(0x44) as u64;

        // ── история потока: два кадра обычной записью, чтение — recvmsg ──
        put(0x100, b"HELLO");
        assert_eq_kernel!(
            io_sys::sys_write(a, SCRATCH_VA + 0x100, 5),
            Ok(5),
            "scm-plain: hello via plain write(2)"
        );
        put(0x140, &[0u8; 16]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(5),
            "scm-plain: recvmsg returns the plain-written hello"
        );
        // SAFETY: scratch writable, данные лежат по 0x140.
        assert_eq_kernel!(
            unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 5) },
            b"HELLO",
            "scm-plain: hello payload intact"
        );
        assert_eq_kernel!(
            get_u64(0x080 + 40),
            0,
            "scm-plain: no ancillary data on a plain write"
        );

        put(0x100, b"CREATE");
        assert_eq_kernel!(
            io_sys::sys_write(a, SCRATCH_VA + 0x100, 6),
            Ok(6),
            "scm-plain: create via plain write(2)"
        );
        put(0x140, &[0u8; 16]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(6),
            "scm-plain: recvmsg returns the plain-written create"
        );

        // ── теперь memfd тем же потоком: cmsg обязан дойти ──
        const MAGIC: u64 = 0x5343_4D50_4C41_494E; // "SCMPLAIN"
        let (memfd, node) = make_shm(b"scm-plain", MAGIC);
        put(0x100, b"OFFER");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 5);
        let space = put_cmsg_rights(0x180, &[memfd as i32]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(5),
            "scm-plain: sendmsg carries the offer + memfd"
        );

        put(0x140, &[0u8; 16]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(5),
            "scm-plain: recvmsg returns the offer"
        );
        // SAFETY: scratch writable, данные лежат по 0x140.
        assert_eq_kernel!(
            unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 5) },
            b"OFFER",
            "scm-plain: offer payload arrives"
        );
        // Главная проверка: fd не потерялся после обычной записи в поток.
        assert_eq_kernel!(
            get_u64(0x080 + 40),
            24,
            "scm-plain: msg_controllen = CMSG_SPACE(sizeof(int))"
        );
        assert_eq_kernel!(
            get_u32(0x080 + 48) & 0x8,
            0,
            "scm-plain: no MSG_CTRUNC — the control buffer had room"
        );
        assert_eq_kernel!(get_u64(0x1c0), 20, "scm-plain: cmsg_len = CMSG_LEN(4)");
        assert_eq_kernel!(get_u32(0x1c0 + 8), 1, "scm-plain: cmsg_level = SOL_SOCKET");
        assert_eq_kernel!(get_u32(0x1c0 + 12), 1, "scm-plain: cmsg_type = SCM_RIGHTS");
        let got = get_i32(0x1c0 + 16);
        assert_kernel!(
            got >= 3 && got as u64 != memfd,
            "scm-plain: receiver gets a fresh dup descriptor"
        );
        assert_eq_kernel!(
            read_shm_word(got as u64),
            MAGIC,
            "scm-plain: the received fd reads the sender's memfd page"
        );
        // SAFETY: scratch readable; узел установленного fd.
        assert_kernel!(
            io_sys::file_node_for_fd(got as u32)
                .map(|n| Arc::ptr_eq(&n, &node))
                .unwrap_or(false),
            "scm-plain: received fd refers to the same open file"
        );

        // ── точки потока продолжают сходиться после передачи fd ──
        put(0x100, b"TAIL");
        assert_eq_kernel!(
            io_sys::sys_write(a, SCRATCH_VA + 0x100, 4),
            Ok(4),
            "scm-plain: plain write after the fd-carrying frame"
        );
        put(0x140, &[0u8; 16]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(4),
            "scm-plain: recvmsg returns the trailing frame"
        );
        // SAFETY: scratch writable, данные лежат по 0x140.
        assert_eq_kernel!(
            unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 4) },
            b"TAIL",
            "scm-plain: trailing payload intact"
        );
        assert_eq_kernel!(
            get_u64(0x080 + 40),
            0,
            "scm-plain: trailing frame carries no ancillary data"
        );

        assert_eq_kernel!(
            io_sys::sys_close(got as u64),
            Ok(0),
            "scm-plain: close received fd"
        );
        assert_eq_kernel!(
            io_sys::sys_close(memfd),
            Ok(0),
            "scm-plain: close sender fd"
        );
        assert_eq_kernel!(io_sys::sys_close(a), Ok(0), "scm-plain: close end a");
        assert_eq_kernel!(io_sys::sys_close(b), Ok(0), "scm-plain: close end b");
    })
    .is_some();
    restore_synth(me, saved);
    assert_kernel!(ran, "scm-plain: routine ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "scm-plain: routine returned every PMM frame"
    );
}

/// SCM_RIGHTS: грницы/ошибки, `MSG_CTRUNC`, закрытие недоставленных fd,
pub fn scm_rights_truncation_and_errors() {
    let frames_before = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        assert_eq_kernel!(
            io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
            Ok(0),
            "scm-err: socketpair"
        );
        let a = get_u32(0x40) as u64;
        let b = get_u32(0x44) as u64;

        // ── MSG_CTRUNC: два fd, ёмкость — ровно один fd ──
        let (t1, _tn1) = make_shm(b"scm-trunc-a", 0x1111_1111_1111_1111);
        let (t2, tn2) = make_shm(b"scm-trunc-b", 0x2222_2222_2222_2222);
        put(0x100, b"T");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 1);
        let space = put_cmsg_rights(0x180, &[t1 as i32, t2 as i32]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(1),
            "scm-err: send two fds with one byte"
        );
        // Отправительские fd закрыты: очередь держит dup'ы.
        assert_eq_kernel!(io_sys::sys_close(t1), Ok(0), "scm-err: close t1");
        assert_eq_kernel!(io_sys::sys_close(t2), Ok(0), "scm-err: close t2");
        assert_eq_kernel!(
            Arc::strong_count(&tn2),
            2,
            "scm-err: queue holds a dup of the second fd"
        );
        put(0x140, &[0u8; 16]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 20);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(1),
            "scm-err: truncated receive still returns the data"
        );
        assert_kernel!(
            get_u32(0x080 + 48) & 0x8 != 0,
            "scm-err: MSG_CTRUNC is reported"
        );
        assert_eq_kernel!(
            get_u64(0x080 + 40),
            20,
            "scm-err: msg_controllen = capacity"
        );
        assert_eq_kernel!(get_u64(0x1c0), 20, "scm-err: partial cmsg = CMSG_LEN(4)");
        let first = get_i32(0x1c0 + 16);
        assert_eq_kernel!(
            read_shm_word(first as u64),
            0x1111_1111_1111_1111,
            "scm-err: the fd that fit is the first one"
        );
        assert_eq_kernel!(
            Arc::strong_count(&tn2),
            1,
            "scm-err: the fd that did not fit was closed, not installed"
        );
        assert_eq_kernel!(
            io_sys::sys_close(first as u64),
            Ok(0),
            "scm-err: close truncated fd"
        );

        // ── без control-буфера fd закрываются, MSG_CTRUNC выставлен ──
        let (nc, ncn) = make_shm(b"scm-nocontrol", 0x3333_3333_3333_3333);
        put(0x100, b"N");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 1);
        let space = put_cmsg_rights(0x180, &[nc as i32]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(1),
            "scm-err: send N + fd"
        );
        assert_eq_kernel!(io_sys::sys_close(nc), Ok(0), "scm-err: close nc");
        put(0x140, &[0u8; 16]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, 0, 0);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(1),
            "scm-err: receive without control buffer"
        );
        assert_kernel!(
            get_u32(0x080 + 48) & 0x8 != 0,
            "scm-err: MSG_CTRUNC without a control buffer"
        );
        assert_eq_kernel!(get_u64(0x080 + 40), 0, "scm-err: msg_controllen = 0");
        assert_eq_kernel!(
            Arc::strong_count(&ncn),
            1,
            "scm-err: undeliverable fd is closed"
        );

        // ── read(2) отбрасывает ancillary data, как Linux ──
        let (rd, rdn) = make_shm(b"scm-read", 0x4444_4444_4444_4444);
        put(0x100, b"PQQQ");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 4);
        let space = put_cmsg_rights(0x180, &[rd as i32]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(4),
            "scm-err: send PQQQ + fd"
        );
        assert_eq_kernel!(io_sys::sys_close(rd), Ok(0), "scm-err: close rd");
        assert_eq_kernel!(
            Arc::strong_count(&rdn),
            2,
            "scm-err: queue holds the read-test dup"
        );
        put(0x140, &[0u8; 16]);
        assert_eq_kernel!(
            io_sys::sys_read(b, SCRATCH_VA + 0x140, 4),
            Ok(4),
            "scm-err: plain read(2) consumes the bytes"
        );
        // SAFETY: scratch writable/readable.
        let read_data =
            unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 4) };
        assert_eq_kernel!(read_data, b"PQQQ", "scm-err: plain read payload");
        assert_eq_kernel!(
            Arc::strong_count(&rdn),
            1,
            "scm-err: read(2) discards (closes) the passed fd"
        );
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 8);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0x40 /*MSG_DONTWAIT*/),
            Err(Errno::EAGAIN),
            "scm-err: nothing left after read(2) discarded the cmsg"
        );

        // ── обычный AF_UNIX-поток не изменился ──
        put(0x100, b"abcdef");
        assert_eq_kernel!(
            io_sys::sys_write(a, SCRATCH_VA + 0x100, 6),
            Ok(6),
            "scm-err: plain write"
        );
        put(0x140, &[0u8; 8]);
        assert_eq_kernel!(
            io_sys::sys_read(b, SCRATCH_VA + 0x140, 6),
            Ok(6),
            "scm-err: plain read back"
        );
        // SAFETY: scratch readable.
        let echoed = unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 6) };
        assert_eq_kernel!(echoed, b"abcdef", "scm-err: stream bytes are unchanged");
        // data-only sendmsg/recvmsg (control = NULL) — обычный путь libuv.
        put(0x100, b"zz");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 2);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, 0, 0);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(2),
            "scm-err: sendmsg without control behaves like write"
        );
        put(0x140, &[0u8; 8]);
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 8);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, 0, 0);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
            Ok(2),
            "scm-err: recvmsg without control behaves like read"
        );
        // SAFETY: scratch readable.
        let plain = unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 2) };
        assert_eq_kernel!(plain, b"zz", "scm-err: data-only recvmsg payload");

        // ── EINVAL: битые и неподдержанные cmsg ──
        put(0x100, b"E");
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 1);
        put(0x1c0, &[0u8; 32]);
        put_u64(0x1c0, 8); // cmsg_len < sizeof(cmsghdr)
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, 24);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::EINVAL),
            "scm-err: malformed cmsg_len is EINVAL"
        );
        put_u64(0x1c0, 200); // cmsg_len за пределами control-буфера
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::EINVAL),
            "scm-err: cmsg_len past the control buffer is EINVAL"
        );
        put_u64(0x1c0, 32); // SOL_SOCKET/SCM_CREDENTIALS(2) не поддержан
        put_u32(0x1c0 + 8, 1);
        put_u32(0x1c0 + 12, 2);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, 32);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::EINVAL),
            "scm-err: SCM_CREDENTIALS is EINVAL"
        );

        // ── EBADF: несуществующие fd в массиве и сам syscall-fd ──
        let space = put_cmsg_rights(0x1c0, &[-1]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::EBADF),
            "scm-err: negative passed fd is EBADF"
        );
        let space = put_cmsg_rights(0x1c0, &[4242]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::EBADF),
            "scm-err: unopened passed fd is EBADF"
        );
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(4242, SCRATCH_VA + 0x080, 0),
            Err(Errno::EBADF),
            "scm-err: sendmsg on a closed fd is EBADF"
        );
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(4242, SCRATCH_VA + 0x080, 0x40),
            Err(Errno::EBADF),
            "scm-err: recvmsg on a closed fd is EBADF"
        );

        // ── нулевая длина sendmsg: fd валидируются, но не передаются ──
        let (zf, zfn) = make_shm(b"scm-zero", 0x5555_5555_5555_5555);
        put_iovec(0x0c0, SCRATCH_VA + 0x100, 0);
        let space = put_cmsg_rights(0x1c0, &[zf as i32]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Ok(0),
            "scm-err: zero-length sendmsg returns 0"
        );
        assert_eq_kernel!(io_sys::sys_close(zf), Ok(0), "scm-err: close zf");
        assert_eq_kernel!(
            Arc::strong_count(&zfn),
            1,
            "scm-err: zero-length sendmsg does not queue the fd"
        );
        // Пустой iovec с неоткрытым fd: Linux всё равно отвечает EBADF.
        let space = put_cmsg_rights(0x1c0, &[999]);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::EBADF),
            "scm-err: zero-length sendmsg still validates the passed fd"
        );
        put_iovec(0x0e0, SCRATCH_VA + 0x140, 8);
        put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, 0, 0);
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0x40),
            Err(Errno::EAGAIN),
            "scm-err: zero-length sendmsg queues nothing"
        );

        // ── ENOBUFS: control-буфер сверх INT_MAX / сверх предела копии ──
        put_msghdr(
            0x080,
            SCRATCH_VA + 0x0c0,
            1,
            SCRATCH_VA + 0x1c0,
            0x8000_0001,
        );
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::ENOBUFS),
            "scm-err: msg_controllen > INT_MAX is ENOBUFS"
        );
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, 65537);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::ENOBUFS),
            "scm-err: control buffer above the 64 KiB copy cap is ENOBUFS"
        );
        put_msghdr(
            0x080,
            SCRATCH_VA + 0x0e0,
            1,
            SCRATCH_VA + 0x1c0,
            0x8000_0001,
        );
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0x40),
            Err(Errno::ENOBUFS),
            "scm-err: recvmsg msg_controllen > INT_MAX is ENOBUFS"
        );

        // Rust std перед fork/exec создаёт AF_UNIX SOCK_SEQPACKET|CLOEXEC.
        // Короткое чтение первого сообщения не оставляет хвост во втором.
        if io_sys::sys_socketpair(1, 5 | 0x80000 | 0x800, 0, SCRATCH_VA + 0x40).is_ok() {
            let tx = get_u32(0x40) as u64;
            let rx = get_u32(0x44) as u64;
            put_u32(0x450, 4);
            assert_kernel!(
                unix_sock::sys_getsockopt(rx, 1, 3, SCRATCH_VA + 0x454, SCRATCH_VA + 0x450)
                    == Ok(0)
                    && get_u32(0x454) == 5,
                "seqpacket: SO_TYPE"
            );
            put(0x400, b"abcdefghNEXT");
            assert_kernel!(
                io_sys::sys_write(tx, SCRATCH_VA + 0x400, 8) == Ok(8)
                    && io_sys::sys_write(tx, SCRATCH_VA + 0x408, 4) == Ok(4)
                    && io_sys::sys_read(rx, SCRATCH_VA + 0x440, 2) == Ok(2)
                    && io_sys::sys_read(rx, SCRATCH_VA + 0x440, 16) == Ok(4)
                    && get_u32(0x440) == u32::from_le_bytes(*b"NEXT")
                    && io_sys::sys_read(rx, SCRATCH_VA + 0x440, 8) == Err(Errno::EAGAIN),
                "seqpacket: one packet per read, discard truncated tail"
            );
            let _ = io_sys::sys_close(tx);
            assert_eq_kernel!(
                io_sys::sys_read(rx, SCRATCH_VA + 0x440, 8),
                Ok(0),
                "seqpacket: EOF"
            );
            let _ = io_sys::sys_close(rx);
        } else {
            assert_kernel!(false, "seqpacket: socketpair");
        }

        // ── ENOTSOCK: sendmsg/recvmsg на pipe ──
        assert_eq_kernel!(
            io_sys::sys_pipe2(SCRATCH_VA + 0x40, 0),
            Ok(0),
            "scm-err: pipe2"
        );
        let rfd = get_u32(0x40);
        let wfd = get_u32(0x44);
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, 0, 0);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(wfd as u64, SCRATCH_VA + 0x080, 0),
            Err(Errno::ENOTSOCK),
            "scm-err: sendmsg on a pipe is ENOTSOCK"
        );
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(rfd as u64, SCRATCH_VA + 0x080, 0),
            Err(Errno::ENOTSOCK),
            "scm-err: recvmsg on a pipe is ENOTSOCK"
        );
        assert_eq_kernel!(
            io_sys::sys_close(rfd as u64),
            Ok(0),
            "scm-err: close pipe r"
        );
        assert_eq_kernel!(
            io_sys::sys_close(wfd as u64),
            Ok(0),
            "scm-err: close pipe w"
        );

        // ── EINVAL флагов: MSG_OOB у send, MSG_PEEK у recv ──
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, 0, 0);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 1 /*MSG_OOB*/),
            Err(Errno::EINVAL),
            "scm-err: MSG_OOB on AF_UNIX SOCK_STREAM is EINVAL"
        );
        assert_eq_kernel!(
            unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 2 /*MSG_PEEK*/),
            Err(Errno::EINVAL),
            "scm-err: MSG_PEEK is EINVAL (not supported, not silently wrong)"
        );

        // ── > SCM_MAX_FD(253) дескрипторов в одном cmsg — EINVAL ──
        put(0x400, &[0u8; 1032]);
        put_u64(0x400, 1032); // CMSG_LEN(254 * 4)
        put_u32(0x400 + 8, 1);
        put_u32(0x400 + 12, 1);
        for i in 0..254u64 {
            put_i32(0x400 + 16 + 4 * i, 3);
        }
        put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x400, 1032);
        assert_eq_kernel!(
            unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
            Err(Errno::EINVAL),
            "scm-err: more than SCM_MAX_FD descriptors is EINVAL"
        );

        assert_eq_kernel!(io_sys::sys_close(a as u64), Ok(0), "scm-err: close end a");
        assert_eq_kernel!(io_sys::sys_close(b as u64), Ok(0), "scm-err: close end b");
    })
    .is_some();
    restore_synth(me, saved);
    assert_kernel!(ran, "scm-err: truncation/errors test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "scm-err: routine returned every PMM frame"
    );
}

/// Две независимые таблицы fd открывают один inode. Подмена текущей таблицы
/// позволяет проверить настоящий F_GETLK/F_SETLK без смены CR3 или сна.
pub fn record_locks() {
    use crate::arch::x86_64::linux::record_lock::*;
    let frames = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| -> Result<(), Errno> {
        put_cstr(0x80, b"record-lock");
        let fd = io_sys::sys_memfd_create(SCRATCH_VA + 0x80, 0)?;
        let alias = io_sys::sys_dup(fd)?;
        let flock = SCRATCH_VA + 1;
        let ask = |kind: i16| {
            put(1, &[0u8; FLOCK_SIZE]);
            put(1, &kind.to_ne_bytes());
            put_u64(9, 0x4000_0001);
            put_u64(17, 1);
        };
        ask(F_WRLCK);
        io_sys::sys_fcntl(fd, F_SETLK, flock)?;
        io_sys::sys_fcntl(alias, F_GETLK, flock)?;
        assert_eq_kernel!(get_i16(1), F_UNLCK, "fcntl: alias has the same lock owner");
        let parent = compat::with_current_compat(|cs| {
            let child = cs.fds.lock().clone();
            core::mem::replace(&mut cs.fds, Arc::new(Spinlock::new(child)))
        })
        .ok_or(Errno::EBADF)?;
        ask(F_RDLCK);
        io_sys::sys_fcntl(fd, F_GETLK, flock)?;
        assert_eq_kernel!(
            get_i16(1),
            F_WRLCK,
            "fcntl: fork sees exclusive parent lock"
        );
        assert_eq_kernel!(get_u32(25), me as u32, "fcntl: F_GETLK reports owner pid");
        assert_eq_kernel!(
            get_u64(9),
            0x4000_0001,
            "fcntl: F_GETLK returns byte offset"
        );
        ask(F_RDLCK);
        assert_eq_kernel!(
            io_sys::sys_fcntl(fd, F_SETLK, flock),
            Err(Errno::EAGAIN),
            "fcntl: overlapping read conflicts"
        );
        parent.lock().close(alias as u32)?;
        io_sys::sys_fcntl(fd, F_SETLKW, flock)?;
        assert_eq_kernel!(
            io_sys::sys_fcntl(fd, F_GETLK, 0),
            Err(Errno::EFAULT),
            "fcntl: reject null flock"
        );
        let child = compat::with_current_compat(|cs| core::mem::replace(&mut cs.fds, parent))
            .ok_or(Errno::EBADF)?;
        ask(F_WRLCK);
        assert_eq_kernel!(
            io_sys::sys_fcntl(fd, F_SETLK, flock),
            Err(Errno::EAGAIN),
            "fcntl: other reader prevents writer"
        );
        drop(child);
        io_sys::sys_fcntl(fd, F_SETLK, flock)?;
        io_sys::sys_close(fd)?;
        Ok(())
    });
    restore_synth(me, saved);
    assert_eq_kernel!(ran, Some(Ok(())), "fcntl: record lock round trip");
    assert_eq_kernel!(frames, pmm::free_frames(), "fcntl: returned scratch frames");
}

/// `shutdown(2)` (nr 48) на AF_UNIX: полузакрытие, EOF/EPIPE у обеих
pub fn shutdown_half_close() {
    let frames_before = pmm::free_frames();
    let (me, saved) = install_synth();
    let ran = with_user_space(|| {
        assert_eq_kernel!(
            io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
            Ok(0),
            "shutdown: socketpair"
        );
        let a = get_u32(0x40) as u64;
        let b = get_u32(0x44) as u64;

        // ── SHUT_WR: пир-читатель видит EOF, своя запись — EPIPE ──
        put(0x100, b"hi");
        assert_eq_kernel!(
            io_sys::sys_write(a, SCRATCH_VA + 0x100, 2),
            Ok(2),
            "shutdown: write a->b"
        );
        put(0x140, &[0u8; 8]);
        assert_eq_kernel!(
            io_sys::sys_read(b, SCRATCH_VA + 0x140, 2),
            Ok(2),
            "shutdown: read b"
        );
        assert_eq_kernel!(
            unix_sock::sys_shutdown(a, 1 /*SHUT_WR*/),
            Ok(0),
            "shutdown(SHUT_WR)"
        );
        // EOF пира наступает, хотя пишущий fd ещё открыт.
        put(0x140, &[0u8; 8]);
        assert_eq_kernel!(
            io_sys::sys_read(b, SCRATCH_VA + 0x140, 8),
            Ok(0),
            "shutdown: peer sees EOF after SHUT_WR"
        );
        // Собственная запись закрыта...
        put(0x100, b"x");
        assert_eq_kernel!(
            io_sys::sys_write(a, SCRATCH_VA + 0x100, 1),
            Err(Errno::EPIPE),
            "shutdown: write after own SHUT_WR is EPIPE"
        );
        // ...но приём своей стороны цел: пир пишет, мы читаем.
        put(0x100, b"z");
        assert_eq_kernel!(
            io_sys::sys_write(b, SCRATCH_VA + 0x100, 1),
            Ok(1),
            "shutdown: b still writes after a's SHUT_WR"
        );
        put(0x140, &[0u8; 8]);
        assert_eq_kernel!(
            io_sys::sys_read(a, SCRATCH_VA + 0x140, 1),
            Ok(1),
            "shutdown: a still reads after its own SHUT_WR"
        );

        // ── SHUT_RD: свой приём = 0, пир при записи = EPIPE ──
        assert_eq_kernel!(
            unix_sock::sys_shutdown(a, 0 /*SHUT_RD*/),
            Ok(0),
            "shutdown(SHUT_RD)"
        );
        put(0x140, &[0u8; 8]);
        assert_eq_kernel!(
            io_sys::sys_read(a, SCRATCH_VA + 0x140, 8),
            Ok(0),
            "shutdown: own read after SHUT_RD is 0"
        );
        put(0x100, b"q");
        assert_eq_kernel!(
            io_sys::sys_write(b, SCRATCH_VA + 0x100, 1),
            Err(Errno::EPIPE),
            "shutdown: peer write after our SHUT_RD is EPIPE"
        );
        // ── идемпотентность SHUT_RDWR ──
        assert_eq_kernel!(
            unix_sock::sys_shutdown(a, 2 /*SHUT_RDWR*/),
            Ok(0),
            "shutdown(SHUT_RDWR)"
        );
        assert_eq_kernel!(
            unix_sock::sys_shutdown(a, 2),
            Ok(0),
            "shutdown is idempotent"
        );
        assert_eq_kernel!(io_sys::sys_close(a), Ok(0), "shutdown: close a");
        assert_eq_kernel!(io_sys::sys_close(b), Ok(0), "shutdown: close b");

        // ── dup видит тот же сокет: shutdown действует на сокет, не на fd ──
        assert_eq_kernel!(
            io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
            Ok(0),
            "shutdown: socketpair 2"
        );
        let c = get_u32(0x40) as u64;
        let d = get_u32(0x44) as u64;
        let c2 = match io_sys::sys_dup(c) {
            Ok(f) => f,
            Err(_) => u64::MAX,
        };
        assert_kernel!(c2 != u64::MAX, "shutdown: dup");
        assert_eq_kernel!(
            unix_sock::sys_shutdown(c2, 1 /*SHUT_WR*/),
            Ok(0),
            "shutdown on the dup"
        );
        put(0x140, &[0u8; 8]);
        assert_eq_kernel!(
            io_sys::sys_read(d, SCRATCH_VA + 0x140, 8),
            Ok(0),
            "shutdown: dup closes the same direction for the original"
        );
        assert_eq_kernel!(io_sys::sys_close(c), Ok(0), "shutdown: close c");
        assert_eq_kernel!(io_sys::sys_close(c2), Ok(0), "shutdown: close c2");
        assert_eq_kernel!(io_sys::sys_close(d), Ok(0), "shutdown: close d");

        // ── отказы: EBADF, ENOTSOCK (раньше EINVAL), EINVAL, ENOTCONN ──
        assert_eq_kernel!(
            unix_sock::sys_shutdown(4242, 0),
            Err(Errno::EBADF),
            "shutdown: bad fd is EBADF"
        );
        assert_eq_kernel!(
            io_sys::sys_pipe2(SCRATCH_VA + 0x40, 0),
            Ok(0),
            "shutdown: pipe2"
        );
        let rfd = get_u32(0x40) as u64;
        let wfd = get_u32(0x44) as u64;
        assert_eq_kernel!(
            unix_sock::sys_shutdown(rfd, 0),
            Err(Errno::ENOTSOCK),
            "shutdown: pipe is ENOTSOCK"
        );
        assert_eq_kernel!(
            unix_sock::sys_shutdown(rfd, 99),
            Err(Errno::ENOTSOCK),
            "shutdown: pipe with garbage how is still ENOTSOCK"
        );
        assert_eq_kernel!(io_sys::sys_close(rfd), Ok(0), "shutdown: close pipe r");
        assert_eq_kernel!(io_sys::sys_close(wfd), Ok(0), "shutdown: close pipe w");

        // AF_UNIX без соединения: Linux успешно игнорирует, но `how` всё
        let ufd = match unix_sock::sys_socket(1, 1, 0) {
            Ok(f) => f,
            Err(_) => u64::MAX,
        };
        assert_kernel!(ufd != u64::MAX, "shutdown: unconnected AF_UNIX socket");
        assert_eq_kernel!(
            unix_sock::sys_shutdown(ufd, 2),
            Ok(0),
            "shutdown: unconnected AF_UNIX is a successful no-op"
        );
        assert_eq_kernel!(
            unix_sock::sys_shutdown(ufd, 99),
            Err(Errno::EINVAL),
            "shutdown: bad how on a socket is EINVAL"
        );
        assert_eq_kernel!(io_sys::sys_close(ufd), Ok(0), "shutdown: close u");

        // TCP до connect: ENOTCONN, а мусорный how — EINVAL (порядок Linux).
        let tfd = match crate::arch::x86_64::linux::inet_sock::sys_socket_in(2, 1) {
            Ok(f) => f,
            Err(_) => u64::MAX,
        };
        if tfd != u64::MAX {
            assert_eq_kernel!(
                unix_sock::sys_shutdown(tfd, 1),
                Err(Errno::ENOTCONN),
                "shutdown: unconnected TCP is ENOTCONN"
            );
            assert_eq_kernel!(
                unix_sock::sys_shutdown(tfd, 99),
                Err(Errno::EINVAL),
                "shutdown: EINVAL precedes ENOTCONN"
            );
            assert_eq_kernel!(io_sys::sys_close(tfd), Ok(0), "shutdown: close t");
        }
    })
    .is_some();
    restore_synth(me, saved);
    assert_kernel!(ran, "shutdown: half-close test ran");
    assert_eq_kernel!(
        pmm::free_frames(),
        frames_before,
        "shutdown: routine returned every PMM frame"
    );
}
