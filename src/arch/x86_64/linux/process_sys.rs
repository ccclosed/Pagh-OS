//! Syscall'ы синхронизации процессов/потоков Linux.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr;

use crate::sync::spinlock::Spinlock;

use super::errno::Errno;
use super::misc::duration_to_ticks;
use super::regs::SavedRegs;
use super::{check_user_ptr, check_user_ptr_writable};

const FUTEX_CMD_MASK: u64 = 0x7f;
const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_WAIT_BITSET: u64 = 9;
const FUTEX_WAKE_BITSET: u64 = 10;
const FUTEX_BITSET_MATCH_ANY: u32 = u32::MAX;

/// Реестр кооперативных ожидающих. Билеты позволяют FUTEX_WAKE вернуть и
/// отпустить ровно нужное число ожидающих, хотя у текущего планировщика ещё нет
/// заблокированного состояния TCB. Ключ включает pid, чтобы одинаковые
/// виртуальные адреса в несвязанных адресных пространствах никогда не делили
/// очередь.
#[derive(Default)]
struct WaitQueue {
    next_ticket: u64,
    waiting: BTreeMap<u64, u32>,
    woken: BTreeMap<u64, ()>,
}

static FUTEX_QUEUES: Spinlock<BTreeMap<(u64, u64), WaitQueue>> = Spinlock::new(BTreeMap::new());

#[inline]
fn key(uaddr: u64) -> (u64, u64) {
    (crate::memory::vmm::current_pml4_phys(), uaddr)
}

#[inline]
fn load_word(addr: u64) -> Result<u32, Errno> {
    if addr & 3 != 0 {
        return Err(Errno::EINVAL);
    }
    check_user_ptr(addr, 4)?;
    // SAFETY: адрес выровнен, отображённый пользовательский диапазон проверен.
    Ok(unsafe { ptr::read_volatile(addr as *const u32) })
}

fn timeout_deadline(timeout: u64) -> Result<Option<u64>, Errno> {
    if timeout == 0 {
        return Ok(None);
    }
    check_user_ptr(timeout, 16)?;
    // SAFETY: полный timespec проверен выше.
    let sec = unsafe { ptr::read_unaligned(timeout as *const i64) };
    let nsec = unsafe { ptr::read_unaligned((timeout + 8) as *const i64) };
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(Errno::EINVAL);
    }
    Ok(Some(
        crate::task::scheduler::ticks().saturating_add(duration_to_ticks(sec, nsec)),
    ))
}

fn register_waiter(queue_key: (u64, u64), bitset: u32) -> u64 {
    let mut queues = FUTEX_QUEUES.lock();
    let queue = queues.entry(queue_key).or_default();
    let ticket = queue.next_ticket;
    queue.next_ticket = queue.next_ticket.wrapping_add(1);
    queue.waiting.insert(ticket, bitset);
    ticket
}

/// Убрать ожидающего или потребить его токен пробуждения. Возвращает true,
/// только когда его выбрал FUTEX_WAKE.
fn finish_wait(queue_key: (u64, u64), ticket: u64) -> bool {
    let mut queues = FUTEX_QUEUES.lock();
    let mut was_woken = false;
    let mut empty = false;
    if let Some(queue) = queues.get_mut(&queue_key) {
        queue.waiting.remove(&ticket);
        was_woken = queue.woken.remove(&ticket).is_some();
        empty = queue.waiting.is_empty() && queue.woken.is_empty();
    }
    if empty {
        queues.remove(&queue_key);
    }
    was_woken
}

fn waiter_woken(queue_key: (u64, u64), ticket: u64) -> bool {
    FUTEX_QUEUES
        .lock()
        .get(&queue_key)
        .is_some_and(|queue| queue.woken.contains_key(&ticket))
}

fn wake_waiters(queue_key: (u64, u64), maximum: u64, bitset: u32) -> u64 {
    if maximum == 0 {
        return 0;
    }
    let mut queues = FUTEX_QUEUES.lock();
    let Some(queue) = queues.get_mut(&queue_key) else {
        return 0;
    };

    let selected: Vec<u64> = queue
        .waiting
        .iter()
        .filter(|(_, waiter_mask)| **waiter_mask & bitset != 0)
        .take(core::cmp::min(maximum, usize::MAX as u64) as usize)
        .map(|(ticket, _)| *ticket)
        .collect();
    for ticket in &selected {
        queue.waiting.remove(ticket);
        queue.woken.insert(*ticket, ());
    }
    selected.len() as u64
}

/// Кооперативная реализация futex с точным реестром ожидающих на билетах.
/// WAIT по-прежнему уступает CPU кооперативно, но WAKE теперь выбирает не более
/// `val` подходящих ожидающих, сообщает точное число и соблюдает маски
/// WAIT/WAKE_BITSET.
pub fn sys_futex(
    uaddr: u64,
    op: u64,
    val: u64,
    timeout: u64,
    _uaddr2: u64,
    val3: u64,
) -> Result<u64, Errno> {
    let cmd = op & FUTEX_CMD_MASK;
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let bitset = if cmd == FUTEX_WAIT_BITSET {
                let mask = val3 as u32;
                if mask == 0 {
                    return Err(Errno::EINVAL);
                }
                mask
            } else {
                FUTEX_BITSET_MATCH_ANY
            };
            if load_word(uaddr)? != val as u32 {
                return Err(Errno::EAGAIN);
            }
            let deadline = timeout_deadline(timeout)?;

            let queue_key = key(uaddr);
            let ticket = register_waiter(queue_key, bitset);

            loop {
                if waiter_woken(queue_key, ticket) {
                    finish_wait(queue_key, ticket);
                    return Ok(0);
                }
                // Изменённое слово допускает ложный успешный возврат; вызывающие
                // обязаны всегда перепроверять условие в userspace, как в Linux.
                if load_word(uaddr)? != val as u32 {
                    finish_wait(queue_key, ticket);
                    return Ok(0);
                }
                if deadline.is_some_and(|end| crate::task::scheduler::ticks() >= end) {
                    // Конкурентное пробуждение побеждает таймаут, если выбрало нас первым.
                    if finish_wait(queue_key, ticket) {
                        return Ok(0);
                    }
                    return Err(Errno::ETIMEDOUT);
                }
                // Доставимый сигнал → -EINTR. Сначала сняться с учёта (то же окно
                // гонки «пробуждение побеждает всё», что и на пути таймаута).
                if crate::arch::x86_64::linux::signal::has_deliverable_current()
                    && !finish_wait(queue_key, ticket)
                {
                    return Err(Errno::EINTR);
                }
                crate::task::scheduler::yield_current();
            }
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let bitset = if cmd == FUTEX_WAKE_BITSET {
                let mask = val3 as u32;
                if mask == 0 {
                    return Err(Errno::EINVAL);
                }
                mask
            } else {
                FUTEX_BITSET_MATCH_ANY
            };
            let _ = load_word(uaddr)?;
            let n = wake_waiters(key(uaddr), val, bitset);
            if n > 0 {}
            Ok(n)
        }
        _ => Err(Errno::ENOSYS),
    }
}

// bash с job control зовёт wait4 с WUNTRACED (и WCONTINUED с Linux 2.6.10).
// Оба теперь настоящие: остановленного ребёнка паркует сигнальный путь
// (`signal::stop_current_group`) и сообщает `(stopsig << 8) | 0x7f`, а ребёнок,
// возобновлённый SIGCONT, сообщает `0xffff`. Каждое событие сообщается ОДИН раз —
// отчёт потребляет запись реестра (`compat::reap_child_stop` /
// `reap_child_continued`), поэтому цикл ожидания продвигается, а не повторяет
// отчёт.
pub const WNOHANG: u64 = 1;
pub const WUNTRACED: u64 = 2;
pub const WCONTINUED: u64 = 8;
const RUSAGE_SIZE: u64 = 18 * 8;

/// Опубликовать результат `wait4(2)` в указатели status/rusage вызывающего.
///
/// Оба выходных указателя проверялись один раз на входе в syscall, но цикл
/// ожидания ниже уступает CPU неограниченно долго, и поток-сосед по CLONE_VM
/// может снять их отображение в этом окне. Повторная проверка обоих прямо перед
/// записью оставляет исчезнувший буфер при `-EFAULT` вместо записи из ring 0,
/// падающей в режиме ядра с остановкой машины; проверка обоих до записи любого
/// означает, что частичный результат не публикуется.
fn publish_wait_result(status: u64, rusage: u64, code: u32) -> Result<(), Errno> {
    if status != 0 {
        check_user_ptr_writable(status, 4)?;
    }
    if rusage != 0 {
        check_user_ptr_writable(rusage, RUSAGE_SIZE)?;
    }
    if status != 0 {
        // SAFETY: `status` только что проверен на 4 байта; активный CR3 —
        // вызывающего процесса, и между проверкой и записью нет уступки CPU.
        unsafe { ptr::write_unaligned(status as *mut u32, code) }
    }
    if rusage != 0 {
        // SAFETY: `rusage` только что проверен на RUSAGE_SIZE байт.
        unsafe { ptr::write_bytes(rusage as *mut u8, 0, RUSAGE_SIZE as usize) }
    }
    Ok(())
}

pub fn sys_wait4(pid: u64, status: u64, options: u64, rusage: u64) -> Result<u64, Errno> {
    use crate::arch::x86_64::linux::signal_frame::{
        wait_status_exited, wait_status_stopped, WAIT_STATUS_CONTINUED,
    };
    if options & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
        return Err(Errno::EINVAL);
    }
    let wanted = pid as i64;
    if wanted != -1 && wanted <= 0 {
        return Err(Errno::ECHILD);
    }
    if status != 0 {
        check_user_ptr_writable(status, 4)?
    }
    if rusage != 0 {
        check_user_ptr_writable(rusage, RUSAGE_SIZE)?
    }
    let parent = crate::task::scheduler::current_pid();
    loop {
        // Порядок отчёта: реальный выход перекрывает смену состояния (путь
        // выхода удаляет ожидающие отчёты stop/continue ребёнка), затем stop
        // (WUNTRACED), затем continue (WCONTINUED). Каждая ветка потребляет своё
        // событие.
        if let Some((child, code)) = crate::task::compat::reap_child(parent, wanted) {
            publish_wait_result(status, rusage, wait_status_exited(code))?;
            return Ok(child);
        }
        if options & WUNTRACED != 0 {
            if let Some((child, stopsig)) = crate::task::compat::reap_child_stop(parent, wanted) {
                publish_wait_result(status, rusage, wait_status_stopped(stopsig as u64))?;
                return Ok(child);
            }
        }
        if options & WCONTINUED != 0 {
            if let Some(child) = crate::task::compat::reap_child_continued(parent, wanted) {
                publish_wait_result(status, rusage, WAIT_STATUS_CONTINUED)?;
                return Ok(child);
            }
        }
        if !crate::task::compat::has_child(parent, wanted) {
            return Err(Errno::ECHILD);
        }
        if options & WNOHANG != 0 {
            return Ok(0);
        }
        // Доставимый сигнал → -EINTR (SIGCHLD пока не доставляется — wait4
        // остаётся на опросе, — но сигнал в стиле `^C` обязан разбудить
        // ожидающего).
        if crate::arch::x86_64::linux::signal::has_deliverable_current() {
            return Err(Errno::EINTR);
        }
        crate::task::scheduler::yield_current();
    }
}

fn exec_cstr(ptr: u64, budget: &mut usize) -> Result<Vec<u8>, Errno> {
    if ptr == 0 {
        return Err(Errno::EFAULT);
    }
    let mut out = Vec::new();
    for i in 0..4096u64 {
        check_user_ptr(ptr + i, 1)?;
        let b = unsafe { ptr::read((ptr + i) as *const u8) };
        if b == 0 {
            *budget = budget.checked_add(out.len() + 1).ok_or(Errno::E2BIG)?;
            if *budget > 4096 {
                return Err(Errno::E2BIG);
            }
            return Ok(out);
        }
        out.push(b);
    }
    Err(Errno::E2BIG)
}
fn exec_vec(base: u64, budget: &mut usize) -> Result<Vec<Vec<u8>>, Errno> {
    if base == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for i in 0..256u64 {
        let slot = base + i * 8;
        check_user_ptr(slot, 8)?;
        let p = unsafe { ptr::read_unaligned(slot as *const u64) };
        if p == 0 {
            return Ok(out);
        };
        out.push(exec_cstr(p, budget)?);
    }
    Err(Errno::E2BIG)
}
fn runerr(e: crate::task::process::RunError) -> Errno {
    match e {
        crate::task::process::RunError::ArgsTooLarge => Errno::E2BIG,
        crate::task::process::RunError::NotFound => Errno::ENOENT,
        crate::task::process::RunError::LoadFailed(_) => Errno::ENOEXEC,
        crate::task::process::RunError::StackFailed => Errno::ENOMEM,
        crate::task::process::RunError::AccessDenied => Errno::EACCES,
    }
}
/// execve(59), путь инструкции `syscall`: заменить CR3/образ и вернуться через
/// sysretq прямо на точку входа нового ELF с новым начальным стеком System V.
pub fn sys_execve(regs: &mut SavedRegs, path: u64, argv: u64, envp: u64) -> Result<u64, Errno> {
    let mut budget = 0usize;
    let pathb = exec_cstr(path, &mut budget)?;
    let path = String::from_utf8(pathb).map_err(|_| Errno::EINVAL)?;
    // Право на исполнение проверяется ЗДЕСЬ, на границе syscall, до любой работы
    // с образом/памятью. Root всё равно нуждается хотя бы в одном x-бите
    // (`Creds::may`); отсутствующий путь оставляется `exec_linux_image`, который
    // сообщает ENOENT.
    //
    // Заодно запоминаются `mode`/`owner` цели: по ним Linux (`bprm_fill_uid`)
    // решает setuid/setgid уже ПОСЛЕ успешной загрузки образа, поэтому биты
    // применяются ниже, а не здесь — неудачный exec не должен менять ids.
    let exec_bits = match crate::task::process::exec_target_node(&path) {
        Some(node) => {
            let mode = node.mode();
            let owner = node.owner();
            let creds = crate::task::compat::current_creds();
            if !creds.may(
                mode,
                owner,
                crate::arch::x86_64::linux::cred::Access::Execute,
            ) {
                return Err(Errno::EACCES);
            }
            Some((mode, owner))
        }
        None => None,
    };
    let av = exec_vec(argv, &mut budget)?;
    let ev = exec_vec(envp, &mut budget)?;
    let ar: Vec<&[u8]> = av.iter().map(|v| v.as_slice()).collect();
    let er: Vec<&[u8]> = ev.iter().map(|v| v.as_slice()).collect();
    let image = crate::task::process::exec_linux_image(&path, &ar, &er).map_err(runerr)?;
    // ── setuid/setgid-on-exec (A1) ──────────────────────────────────────────
    // Linux применяет биты только к успешному exec; образ уже установлен, так
    // что дальше ошибки нет. `S_ISUID` → `euid = suid =` владелец файла,
    // `S_ISGID` → `egid = sgid =` группа файла; real ids и supplementary-наборы
    // не трогаются (это делает `su` через `setgroups(2)`).
    if let Some((mode, owner)) = exec_bits {
        let current = crate::task::compat::current_creds();
        let next = current.exec_setid(mode, owner);
        if next != current {
            crate::task::compat::set_current_creds(next);
            if next.runs_privileged() {
                crate::info!(
                    "[linux] execve '{}': setuid/setgid mode={:o} owner={}:{} -> euid={} egid={} uid={} gid={}",
                    path,
                    mode & 0o7777,
                    owner.0,
                    owner.1,
                    next.euid,
                    next.egid,
                    next.uid,
                    next.gid
                );
            }
        }
    }
    let flags = regs.r11;
    *regs = SavedRegs::default();
    regs.r11 = flags | 2;
    regs.rcx = image.entry;
    // Путь инструкции `syscall` (musl): хвост выхода восстанавливает user RSP из
    // per-task слота по +120 прямо над фреймом SavedRegs, поэтому execve обязан
    // переписать ИМЕННО этот слот; старый глобал на выходе не читается.
    unsafe { ((regs as *mut SavedRegs as *mut u64).add(15)).write(image.initial_rsp) };
    // vfork/posix_spawn: успешный exec — момент, когда родитель имеет право
    // продолжиться (Linux CLONE_VFORK будит его именно здесь). Вызов дешёвый и
    // no-op для обычных задач: карта ожиданий пуста.
    crate::task::scheduler::vfork_child_done(crate::task::scheduler::current_pid());
    Ok(0)
}

const CLONE_VM: u64 = 0x100;
const CLONE_FS: u64 = 0x200;
const CLONE_FILES: u64 = 0x400;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_THREAD: u64 = 0x10000;
const CLONE_SYSVSEM: u64 = 0x40000;
const CLONE_SETTLS: u64 = 0x80000;
const CLONE_PARENT_SETTID: u64 = 0x100000;
const CLONE_CHILD_CLEARTID: u64 = 0x200000;
const CLONE_CHILD_SETTID: u64 = 0x01000000;
/// `CLONE_DETACHED` (0x400000): устаревший флаг «не нужен ptrace-родитель»,
/// современный Linux его игнорирует, но musl `pthread_create` его передаёт.
/// Без него каждый `std::thread::spawn` из static-musl-бинаря получал ENOSYS,
/// а musl превращал это в `EAGAIN` ("failed to spawn thread") — именно так
/// падал reader-поток `pagh-desktop` на первом подключении клиента.
const CLONE_DETACHED: u64 = 0x400000;
const CLONE_SUPPORTED: u64 = 0xff
    | CLONE_VM
    | CLONE_FS
    | CLONE_FILES
    | CLONE_SIGHAND
    | CLONE_THREAD
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_CHILD_SETTID
    | CLONE_DETACHED;
const CLONE_VFORK: u64 = 0x4000;
const FORK_SUPPORTED: u64 = 0xff | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID | CLONE_CHILD_SETTID;
/// vfork/`posix_spawn` (`CLONE_VM|CLONE_VFORK`, без CLONE_THREAD) использует
/// тот же набор, что fork, плюс два флага формы.
const VFORK_SUPPORTED: u64 = FORK_SUPPORTED | CLONE_VM | CLONE_VFORK;
/// `clone` поддерживает три формы, встречающиеся в compat-бинарях:
///   * thread clone (CLONE_VM|CLONE_THREAD) — общее адресное пространство;
///   * fork (без CLONE_VM; glibc fork() = SIGCHLD|CHILD_SETTID|CHILD_CLEARTID)
///     — глубоко скопированное адресное пространство, ребёнок получает rax=0,
///     родитель — pid;
///   * vfork/posix_spawn (CLONE_VM|CLONE_VFORK без CLONE_THREAD, так зовут
///     musl/glibc `posix_spawn`, а за ними Rust-std `Command::spawn` на
///     static-musl). Реализовано через COW-fork + блокировку родителя до
///     `execve`/выхода ребёнка: совместная память vfork не нужна
///     `posix_spawn`, а копия безопаснее (см.
///     `process::vfork_linux_process`). Раньше эта форма отвечала ENOSYS, и
///     `pagh-desktop` не мог запустить ребёнка (`os error 38`).
/// CLONE_VM БЕЗ CLONE_THREAD и CLONE_VFORK (прямой vfork-хак) остаётся ENOSYS.
pub fn sys_clone(
    regs: &SavedRegs,
    flags: u64,
    child_stack: u64,
    parent_tid: u64,
    child_tid: u64,
    tls: u64,
) -> Result<u64, Errno> {
    if flags & (CLONE_VM | CLONE_THREAD) == (CLONE_VM | CLONE_THREAD) {
        if flags & !CLONE_SUPPORTED != 0 {
            crate::debug!("[clone] unsupported thread flags {:#x} -> ENOSYS", flags);
            return Err(Errno::ENOSYS);
        }
        // Стек по умолчанию = user RSP вызывающего из per-task слота по +120
        // над фреймом SavedRegs (глобальная царапина к моменту нашего выполнения
        // может уже принадлежать потоку-соседу).
        let stack = if child_stack == 0 {
            unsafe { ((regs as *const SavedRegs as *const u64).add(15)).read() }
        } else {
            child_stack
        };
        check_user_ptr(stack.saturating_sub(8), 8)?;
        // Зарегистрировать CompatState ребёнка ДО того, как он сможет
        // выполниться: spawn ставит ребёнка в очередь, поэтому и постановка, и
        // регистрация compat идут с выключенными прерываниями (та же схема, что в
        // `fork_linux_process`). Иначе тик мог бы запланировать ребёнка между
        // двумя шагами и маршрутизировать его первые syscall'ы как нативные.
        //
        // Выходные указатели TID проверяются и пишутся ВНУТРИ того же окна с
        // выключенными прерываниями. Проверка до spawn и запись после него
        // оставляли окно вытеснения, в котором поток-сосед, разделяющий это
        // адресное пространство (CLONE_VM), мог снять страницу, и запись из ring 0
        // падала с остановкой машины. С замаскированными прерываниями между
        // проверкой и записью не может выполниться другая задача, а плохой
        // указатель отказывает до появления ребёнка.
        let tls_value = if flags & CLONE_SETTLS != 0 {
            Some(tls)
        } else {
            None
        };
        let clear = if flags & CLONE_CHILD_CLEARTID != 0 {
            child_tid
        } else {
            0
        };
        let child = crate::arch::cpu::without_interrupts(|| {
            if flags & CLONE_PARENT_SETTID != 0 {
                check_user_ptr_writable(parent_tid, 4)?;
            }
            if flags & CLONE_CHILD_SETTID != 0 {
                check_user_ptr_writable(child_tid, 4)?;
            }
            let child =
                crate::task::process::spawn_linux_thread(regs, stack).map_err(|_| Errno::ENOMEM)?;
            if !crate::task::compat::clone_current_compat(
                child,
                tls_value,
                clear,
                crate::memory::vmm::current_pml4_phys(),
            ) {
                // У родителя нет compat-состояния: никогда не оставлять
                // полузапущенного ребёнка в ротации.
                crate::task::scheduler::remove_ready_pids(&[child]);
                return Err(Errno::EINVAL);
            }
            // SAFETY: оба указателя только что проверены в том же
            // непрерываемом окне, поэтому отображения не могли измениться.
            if flags & CLONE_PARENT_SETTID != 0 {
                unsafe { ptr::write_unaligned(parent_tid as *mut u32, child as u32) }
            }
            if flags & CLONE_CHILD_SETTID != 0 {
                unsafe { ptr::write_unaligned(child_tid as *mut u32, child as u32) }
            }
            Ok(child)
        })?;
        return Ok(child);
    }
    // ── путь vfork / posix_spawn ──
    if flags & CLONE_VM != 0 && flags & CLONE_VFORK != 0 {
        if flags & !VFORK_SUPPORTED != 0 {
            crate::debug!("[clone] unsupported vfork flags {:#x} -> ENOSYS", flags);
            return Err(Errno::ENOSYS);
        }
        // musl `__clone` передаёт стек ребёнка явно; glibc posix_spawn — свой
        // mmap-стек. Ноль — бесполезный кадр (упадёт первым push'ем), поэтому
        // отвергаем до появления ребёнка.
        if child_stack == 0 {
            return Err(Errno::EINVAL);
        }
        let clear = if flags & CLONE_CHILD_CLEARTID != 0 {
            child_tid
        } else {
            0
        };
        let parent_tid_out = if flags & CLONE_PARENT_SETTID != 0 {
            parent_tid
        } else {
            0
        };
        let child_tid_out = if flags & CLONE_CHILD_SETTID != 0 {
            child_tid
        } else {
            0
        };
        let parent = crate::task::scheduler::current_pid();
        let child = crate::task::process::vfork_linux_process(
            regs,
            child_stack,
            clear,
            parent_tid_out,
            child_tid_out,
        )
        .map_err(|e| {
            crate::error!("[linux] vfork failed: {:?}", e);
            e
        })?;
        // Как Linux: не возвращаться в userspace, пока ребёнок не exec'нёт или
        // не выйдет. Ребёнок будит нас из execve/reap-пути.
        crate::task::scheduler::vfork_wait(child);
        crate::info!(
            "[linux] vfork: parent pid={} child pid={} exec-or-exit",
            parent,
            child
        );
        return Ok(child);
    }
    // ── путь fork ──
    if flags & (CLONE_VM | CLONE_VFORK) != 0 || flags & !FORK_SUPPORTED != 0 {
        crate::debug!("[clone] unsupported fork flags {:#x} -> ENOSYS", flags);
        return Err(Errno::ENOSYS);
    }
    if child_stack != 0 {
        return Err(Errno::EINVAL);
    } // fork(2) никогда не передаёт стек
    let clear = if flags & CLONE_CHILD_CLEARTID != 0 {
        child_tid
    } else {
        0
    };
    // Оба выходных указателя TID передаются `fork_linux_process`, который
    // проверяет и публикует их в своём окне с выключенными прерываниями сразу
    // после постановки ребёнка в очередь. Предварительная проверка здесь и запись
    // после fork оставляли два окна, в которых поток-сосед, разделяющий
    // адресное пространство родителя (CLONE_VM), мог снять буфер — запись из
    // ring 0 останавливала машину, — а сам ребёнок мог выполниться и снять
    // страницу `child_tid` до того, как пост-fork трансляция запишет через неё.
    let parent_tid_out = if flags & CLONE_PARENT_SETTID != 0 {
        parent_tid
    } else {
        0
    };
    let child_tid_out = if flags & CLONE_CHILD_SETTID != 0 {
        child_tid
    } else {
        0
    };
    let (child, _child_pml4) =
        crate::task::process::fork_linux_process(regs, clear, parent_tid_out, child_tid_out)
            .map_err(|e| {
                crate::error!("[linux] fork failed: {:?}", e);
                e
            })?;
    Ok(child)
}
const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
fn cleanup_robust(head: u64, len: u64, tid: u64) {
    if head == 0 || len != 24 || check_user_ptr_writable(head, 24).is_err() {
        return;
    }
    let next = unsafe { ptr::read_unaligned(head as *const u64) };
    let offset = unsafe { ptr::read_unaligned((head + 8) as *const i64) };
    let pending = unsafe { ptr::read_unaligned((head + 16) as *const u64) };
    let mut node = next;
    let mut count = 0;
    while node != 0 && node != head && count < 2048 {
        let next_node = if check_user_ptr(node, 8).is_ok() {
            unsafe { ptr::read_unaligned(node as *const u64) }
        } else {
            break;
        };
        mark_owner_died(node, offset, tid);
        node = next_node;
        count += 1;
    }
    if pending != 0 {
        mark_owner_died(pending, offset, tid);
    }
}
fn mark_owner_died(node: u64, offset: i64, tid: u64) {
    let Some(addr) = node.checked_add_signed(offset) else {
        return;
    };
    if check_user_ptr_writable(addr, 4).is_err() {
        return;
    }
    unsafe {
        let p = addr as *mut u32;
        let old = ptr::read_volatile(p);
        if old & FUTEX_TID_MASK == tid as u32 {
            ptr::write_volatile(p, (old & FUTEX_WAITERS) | FUTEX_OWNER_DIED);
            let _ = wake_waiters(key(addr), 1, FUTEX_BITSET_MATCH_ANY);
        }
    }
}
pub fn cleanup_thread_exit(pid: u64) {
    let clear = crate::task::compat::clear_tid_for(pid);
    let (head, len) = crate::task::compat::robust_for(pid);
    cleanup_robust(head, len, pid);
    if clear != 0 && check_user_ptr_writable(clear, 4).is_ok() {
        unsafe { ptr::write_volatile(clear as *mut u32, 0) };
        let _ = wake_waiters(key(clear), 1, FUTEX_BITSET_MATCH_ANY);
    }
}
pub fn cleanup_current_thread_exit() {
    let pid = crate::task::scheduler::current_pid();

    cleanup_thread_exit(pid)
}
