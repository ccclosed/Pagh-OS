# Контракт procfs для issue #11 — срезы 1–8

**Статус:** контракт приёмки issue #11. Реализовано по срезам: срез 1 — вместе с `/proc` в `vfs::init()`; срез 2 — 2.9.0 (`/proc/stat`); срез 3 — 2.10.0 (`/proc/version`, `/proc/filesystems`, `/proc/loadavg`, read-only `/proc/sys/kernel/*`); срез 4 — 2.11.0 (per-pid `cmdline/stat/status/maps`, `/proc/self/{stat,statm}`, mountinfo/mounts/cgroup — в 2.12–2.15); срез 5 — 2.16.0 (`/proc/<pid>/fdinfo/<n>`, `/proc/self/fdinfo/<n>`, `/proc/<pid>/limits`, `/proc/self/limits`; §12); срез 6 — 2.19.0 (`/proc/<pid>/task/`, `/proc/self/task/` — per-thread view; §13); срез 7 — 2.20.0 (достоверные `maj:min`/`ino`/`pathname` в `/proc/<pid>/maps` для file-backed строк; §14); срез 8 — этап K (`/proc/net/dev` с живыми счётчиками канала; §15). Отступления от текста ниже перечислены в коде и в `src/vfs/README.md`; DEVIATION-2 уточнён: рендер ленивый и живёт один проход чтения (`read(offset == 0)` перерисовывает), а не снимок на `open()`. Номера строк в ссылках исторические; имена файлов и функций стабильнее.

Источники решения: issue #11; `src/vfs/mod.rs` (трейт `VfsNode`); `src/vfs/ramfs.rs`;
`src/arch/x86_64/linux/io_sys.rs` (резолв путей, `open`/`stat`/`readlink`/`getdents64`);
`src/arch/x86_64/linux/misc.rs` (`sys_sysinfo`, `AT_RANDOM`); `src/task/compat.rs`
(`CompatState`); `src/memory/{pmm,heap}.rs`; `src/boot.rs`; плюс код реальных потребителей
(libuv, glibc, busybox/procps) — ссылки в §4.

---

## 0. Резюме для реализации

1. Добавляется **`/proc`**, смонтированный из `vfs::init()` рядом с `/dev` и `/tmp`, — без
   изменений в `boot.rs` и без единого изменения в `resolve_path`: `/proc` уже исключён из
   chroot-маппинга `/mnt` (см. §1).
2. Срез 1 — ровно **7 файлов** + 2 каталога:
   `/proc`, `/proc/self`, `/proc/self/{exe,cmdline,status,maps}`, `/proc/{cpuinfo,meminfo,uptime}`.
   Срез 2 (2.9.0) добавил `/proc/stat` с реальным учётом user/system/idle в тике.
   Срез 3 (2.10.0) добавил `/proc/version`, `/proc/filesystems`, `/proc/loadavg` и
   read-only `/proc/sys` + `/proc/sys/kernel/{ostype,osrelease,hostname}`.
   Всё остальное (
   `/proc/devices`, прочие имена в `/proc/sys`) — **ENOENT**, обоснование отложенности
   в §2.2.
3. Содержимое генерируется **снимком на `lookup()`/`open()`** в форме Linux-текста; `size()`
   файла возвращает длину снимка (это необходимо из-за `plan_read`-модели EOF — §3.2,
   DEVIATION-1).
4. Трейт `VfsNode` расширяется аддитивными `is_symlink()`/`read_link()` (§6.1, имена — из
   sibling-контракта `EXT2-LINKS.md` по issue #18, чтобы механизм ссылок был один);
5. Требуется precise-контракт для `lstat`/`stat` (`AT_SYMLINK_NOFOLLOW`), `getdents64`
   (`d_ino` = реальный inode, `d_type` = `DT_LNK`), `write` на procfs (`EACCES`) — §5, §6.3.
6. Плюс две мелкие правки-фикса по пути: предикат chroot-маппинга становится
   покомпонентным (§1.3, иначе гость не увидит `/mnt/process`, см. DEVIATION-9) и
   `getdents64.d_ino` перестаёт быть индексом (§6.3).

---

## 1. Как читатель попадает в `/proc` (минуя `/mnt`-маппинг)

### 1.1 Абсолютные пути из Linux-процесса

Единственная точка нормализации — `resolve_path` (`src/arch/x86_64/linux/io_sys.rs:686-733`).
Её хвост (`:716-733`) — это и есть «chroot»-маппинг гостя:

```rust
// io_sys.rs:720-731 (текущее состояние)
if out != "/"
    && !out.starts_with("/mnt")
    && !out.starts_with("/dev")
    && !out.starts_with("/proc")   // ← /proc НЕ переписывается в /mnt/proc
    && !out.starts_with("/sys")
    && !out.starts_with("/tmp")
{ … "/mnt" + out … }
```

`open`/`openat`/`access`/`chdir`/`newfstatat`/`statfs`/`readlink` вызывают `resolve_path`
(`io_sys.rs:774, 834, 1038, 1457, 1777, 2155, 1988`), поэтому абсолютный `/proc/...`
доходит до `vfs::lookup_path("/proc/...")` **без изменений в io_sys**.
Формулировка issue «open() на любой `/proc*` путь возвращает ENOENT из-за гарда
`!out.starts_with("/proc")`» неточна: этот гард не блокирует `/proc`, он снимает маппинг
`/mnt`; ENOENT сегодня — потому что узла `/proc` в дереве нет вовсе.

Требуется: `vfs::init()` (`src/vfs/mod.rs:283-304`) дополнительно делает
`mount_at("/proc", crate::vfs::procfs::root())`; `mount_at` (`:316-340`) кладёт в
`RootDirectory.children` узел-обёртку `MountNode` с `name() == "proc"`, поэтому
`ls /` показывает `dev tmp proc`, а `lookup_path("/proc/...")` делегирует в procfs.
Порядок безопасен: `vfs::init()` вызывается из `boot.rs:200` после `pmm::init` (`:125`),
`vmm::init` (`:134`), `heap::init` (`:140`) и `scheduler::init` (`:193`) — все источники
содержимого уже готовы; при этом узел ничего не вычисляет при монтировании (ленивый снимок,
§3.2), так что «фрагильный» порядок boot-фаз (`AGENTS.md`, инвариант 7) не затрагивается.
Монтирование из `vfs::init()` (а не из `boot::init_fs`) выбрано сознательно: `/proc` должен
работать даже когда ext2 не смонтирован/отказан `format_policy` — это диагностический
инструмент именно для такого случая.

### 1.2 Относительные пути

`resolve_path` склеивает `cwd + "/" + path`. `CompatState::cwd` по умолчанию `/mnt`
(`src/task/compat.rs:132`), поэтому:

| вызов (cwd = `/mnt`, по умолчанию) | результат |
|---|---|
| `open("/proc/cpuinfo")` | `/proc/cpuinfo` → procfs ✔ |
| `chdir("/proc")` затем `open("cpuinfo")` | `/proc/cpuinfo` → procfs ✔ |
| `open("proc/cpuinfo")` (cwd = `/mnt`) | `/mnt/proc/cpuinfo` → **ENOENT** (в ext2 такого файла нет) |

Это **осознанное ограничение первого среза** (DEVIATION-8): procfs виден только по
абсолютным путям либо после `chdir` внутрь `/proc`. Все реальные потребители
(`/proc/self/status`, `/proc/meminfo`, `readlink("/proc/self/exe")`) ходят абсолютными
путями; нормализация «гостевого корня» (когда `/` = VFS-root, а ext2 монтируется в `/`)
запредельна для этого среза.

### 1.3 Покомпонентность предиката (обязательная мелкая правка)

Сейчас исключения — это префиксы **строк**, а не компоненты пути: `"/processing"` тоже
не маппится в `/mnt/processing`. Для procfs это неважно, но предикат становится
контрактным (его проверяет свойство P55), поэтому требуется вынести его в чистую функцию
`src/arch/x86_64/linux/io.rs`:

```rust
/// Первый компонент абсолютного пути входит в набор исключений chroot-маппинга.
pub fn guest_path_keeps_root(abs: &str) -> bool {
    let first = abs.trim_start_matches('/').split('/').next().unwrap_or("");
    matches!(first, "mnt" | "dev" | "proc" | "sys" | "tmp")
}
```

`resolve_path` использует её вместо пяти `starts_with`; поведение для `/proc/...`
не меняется, для `/process/...` — исправляется на «маппится в `/mnt/process`».

### 1.4 Kernel-side читатели

Оболочка (`cat`, `ls`) и selftest'ы идут через `vfs::lookup_path` напрямую
(`src/shell/commands/files.rs`), то есть видят `/proc/...` независимо от `resolve_path`.
Нюанс: kernel-side `cat` не умеет следовать симлинкам, поэтому `cat /proc/self/exe`
напечатает пустоту (DEVIATION-6, необязательная правка — следование по `read_link()`).

---

## 2. Дерево (срезы 1–7)

### 2.1 Что входит

```
/                     (VFS root; children: dev, tmp, proc, [mnt])
/proc                 каталог, readdir → ["self","sys","cpuinfo","meminfo","uptime",
                              "stat","version","filesystems","loadavg","mounts"]
/proc/self            каталог, readdir → ["exe","cmdline","status","maps","stat","statm",
                              "mounts","cgroup","mountinfo","limits","fd","fdinfo","task"]
/proc/self/exe        симлинк (readlink → exe_path текущего процесса)
/proc/self/cmdline    обычный файл, снимок argv
/proc/self/status     обычный файл, Linux-поля процесса
/proc/self/maps       обычный файл, карта адресного пространства
/proc/self/fd/<n>     симлинк на объект открытого fd
/proc/self/fdinfo/<n> обычный файл: pos/flags/mnt_id/ino (срез 5)
/proc/self/limits     обычный файл: 16 строк rlimit (срез 5)
/proc/self/task/      каталог: по каталогу на каждый живой тред СВОЕЙ группы (срез 6)
/proc/<pid>/          каталог на каждый живой pid; {cmdline,stat,status,maps,
                              cgroup,mountinfo,limits,fd,fdinfo,task} (срезы 4–6)
/proc/<pid>/task/     каталог: по каталогу на каждый живой тред группы pid,
                              ascending tid (срез 6)
/proc/<pid>/task/<tid>/  каталог треда — ТОТ ЖЕ VFS-объект, что /proc/<tid>
                              (один тред = один inode), поэтому под ним весь набор
                              файлов pid-каталога: {cmdline,stat,status,maps,
                              cgroup,mountinfo,limits,fd,fdinfo,task}
/proc/cpuinfo         обычный файл, CPUID
/proc/meminfo         обычный файл, счётчики PMM/heap
/proc/uptime          обычный файл, тики планировщика
/proc/stat            обычный файл, тики user/system/idle + счётчики событий
/proc/version         обычный файл, `pagh <version> (x86_64) #1 SMP`
/proc/filesystems     обычный файл, только реализованные драйверы
/proc/loadavg         обычный файл, 1/5/15-мин средние + live-счётчики
/proc/mounts          обычный файл, таблица монтирований (2.12.0)
/proc/sys             каталог (read-only), readdir → ["kernel"]
/proc/sys/kernel      каталог (read-only), readdir → ["ostype","osrelease","hostname"]
/proc/sys/kernel/ostype     обычный файл, "Pagh\n"
/proc/sys/kernel/osrelease  обычный файл, "<version>\n"
/proc/sys/kernel/hostname   обычный файл, "pagh\n"
```

Обоснование вхождения каждого пути:

| Путь | Кто читает (проверено по коду потребителя) | Почему в срезе |
|---|---|---|
| `/proc/self/exe` | libuv `uv_exepath` (nvim `progpath`; уже есть в io_sys хардкодом), Go `os.Executable` (`readlink("/proc/self/exe")`), Rust `std::env::current_exe` | Переносит существующий хардкод в дерево и делает `ls -l /proc/self`, `lstat` корректными |
| `/proc/self/cmdline` | procps `ps`, busybox, любой `ps`-подобный код | Единственный способ узнать argv процесса; требует нового поля в `CompatState` (§4.4) |
| `/proc/self/status` | htop, procps, Go-runtime (дампы), gdb (`TracerPid`) | Базовая идентичность процесса + `Sig*`-маски, которые уже есть в `CompatState` |
| `/proc/self/maps` | ASan/TSan/UBSan, `addr2line`-символизатор, Go `runtime.dumpregs`, отладчики | Санитайзеры/Go отказываются или деградируют без него (issue #11, Impact) |
| `/proc/<pid>/task/`, `/proc/self/task/` | `ps -L`/`procps`, `top -H`, gdb/`perf` (перечисление тредов), Go-runtime (ищет `/proc/self/task`), `pthread_getname_np`-диагностика | Треды в pagh — реальные задачи планировщика (`clone(CLONE_THREAD)`), но до среза 6 их нельзя было перечислить per-process; контракт и отклонения — §13 |
| `/proc/cpuinfo` | libuv `uv_cpu_info` (Node `os.cpus()`), Python `platform.processor()`, busybox | Единственный источник «какой это CPU» для userland |
| `/proc/meminfo` | libuv `uv_get_total_memory`/`uv_get_free_memory` (`MemTotal:`, `MemAvailable:`), busybox `free`, htop, psutil | glibc с 2.23 берёт физические страницы из `sysinfo(2)` (см. §4.2), поэтому meminfo нужен именно этим потребителям |
| `/proc/uptime` | libuv `uv_uptime` (`sscanf("%lf")`), busybox `uptime` | Тривиально и переиспользует уже существующий тик-клок |
| `/proc/version` | скрипты/диагностика, `uname -v`-подобные проверки; ни один E2E-сценарий на нём не стоит | Дёшев (константа + `CARGO_PKG_VERSION`) и закрывает давно отложенный путь |
| `/proc/filesystems` | busybox/mount-подобные читатели, диагностика | Статическая таблица реально реализованных драйверов; врёт только при добавлении драйвера без строки в таблице, поэтому таблица — часть контракта |
| `/proc/loadavg` | libuv `uv_loadavg`, `uptime`/`w` | Средние считаются экспоненциально (fixed point 16.16, окна 60/300/900 с) из live `runnable`; счётчики задач и `last_pid` — из планировщика. Обновление ленивое, при чтении, без FPU |
| `/proc/sys/kernel/{ostype,osrelease,hostname}` | скрипты, читающие версию/имя хоста; `osrelease` совпадает с `/mnt/etc/pagh-release` | Три константы и два каталога; записываемого sysctl нет, поэтому поверхность read-only |

### 2.2 Что осознанно отложено и почему

| Путь | Причина отложенности |
|---|---|
| `/proc/<tid>/{sched,syscall,stack,comm,wchan,…}`, `/proc/<pid>/task/<tid>/children` и прочие Linux-файлы per-thread view | В ядре нет per-thread CPU-аккаунтинга (`utime`/`stime`), `sched_*`-полей, стека в терминах Linux и записи `comm`; выдумывать их запрещено (§13.5). Реализованы `stat`/`status`/`cmdline` (и весь остальной pid-набор) через алиас `task/<tid> → /proc/<tid>`. |
| `/proc/devices`, прочие имена в `/proc/sys/*` | Сверх трёх read-only файлов `/proc/sys/kernel` нет ни sysctl-реестра, ни списка устройств; неизвестное имя обязано оставаться `ENOENT` (§5.6), а не «пустым успехом». |
| `[vdso]`, `[vvar]`, `[vsyscall]` в maps | В ядре их физически нет — строки не должны появляться (это не «не реализовано», а «отсутствует»). |

### 2.3 Идентичность узлов и inode-номера

- Дерево procfs **строится один раз**; `lookup(name)` возвращает **новый экземпляр**
  файлового узла (нужен для снимка на открытие — §3.2), но `name()`/`fs_ino()` у всех
  экземпляров одного пути **константны**.
- `fs_ino()` — из фиксированной таблицы (bit 63 = 0 — этот бит занят синтетическим
  FNV-хешем `synth_ino`, `io_sys.rs:908-915`; значения выше ramfs-диапазона
  `NEXT_INO = 0x0054_0000`, `src/vfs/ramfs.rs:25`):

```rust
pub const PROC_INO_BASE: u64 = 0x00F0_0000_0000; // 1.03e12, < 2^63
// /proc = base+0, /proc/self = base+1,
// /proc/self/{exe,cmdline,status,maps} = base+2..5,
// /proc/{cpuinfo,meminfo,uptime,stat} = base+6..9,
// /proc/sys = base+10, /proc/sys/kernel = base+11,
// /proc/sys/kernel/{ostype,osrelease,hostname} = base+12..14,
// /proc/{version,filesystems,loadavg,mounts} = base+15..18
// (срезы 4–5 добавляют pid-каталоги и fd/fdinfo — их схема в §12.3;
//  срез 6 добавляет /proc/<pid>/task = pid_dir_ino(pid) + 0x30 — §13.3, а
//  /proc/<tgid>/task/<tid> намеренно НЕ получает своего inode: это тот же
//  объект, что /proc/<tid>, то есть pid_dir_ino(tid))
```

- Обёртка `MountNode` `fs_ino` не форвардит (`src/vfs/README.md`, «Грабли»), поэтому
  `stat("/proc")` вернёт `synth_ino("proc")` — стабильно и не конфликтует с inode'ами
  детей. Требований на изменение `MountNode` в этом срезе нет; при желании — отдельная
  правка (форвардить `fs_ino`, одна строка), но она не обязательна.
- `st_dev` у всех VFS-узлов один — `STAT_DEV_VFS = 0x0800` (`io_sys.rs:904`), менять не нужно.

---

## 3. Контракт узлов procfs (`VfsNode`)

### 3.1 Обязательные методы

| Метод | Поведение |
|---|---|
| `name()` | Компонент имени (`"proc"` даёт `MountNode`, дальше — `"self"`, `"cpuinfo"`, …) |
| `is_directory()` | `true` для `/proc` и `/proc/self`; `false` для всех файлов, включая `exe` |
| `readdir()` | Ровно дети из §2.1, стабильный порядок (см. §5.3); у файловых узлов — `NotSupported` (дефолт) |
| `lookup(name)` | Известное имя → узел; неизвестное → `Err(VfsError::NotFound)`; у файла — `NotFound` (дефолт трейта) |
| `read(offset, buf)` | `n = min(buf.len(), len - offset)`, копия байтов снимка; `offset >= len` → `Ok(0)` |
| `size()` | Длина снимка в байтах (см. DEVIATION-1) |
| `fs_ino()` | Константа из §2.3 |
| `write`/`truncate`/`create_dir`/`create_file`/`remove` | `Err(VfsError::NotSupported)` (дефолт трейта — не переопределять) |
| `is_symlink()`/`read_link()` | `true`/`Some(target)` только для `/proc/self/exe` (§6.1, §4.7) |
| `sync()` | no-op (дефолт) |

### 3.2 Снимок содержимого (ключевое проектное решение)

`sys_read` считает EOF из `node.size()`: `plan_read(size, off, count)` (`io.rs:37`) при
`size == 0` возвращает `copied = 0`, и `sys_read` отдаёт `Ok(0)` — то есть файл
с нулевым `size()` читается как пустой (`io_sys.rs:374-376`). Linux для файлов procfs
рапортует `st_size = 0`, и в этом ядре такое поведение сделало бы `cat /proc/meminfo`
пустым. Отсюда контракт:

1. `size()` = **длина сгенерированного текста**, а не 0 (DEVIATION-1).
2. Текст генерируется **один раз на экземпляр узла** и мемоизируется в
   `Spinlock<Option<Vec<u8>>>` самого экземпляра; `size()` и `read()` читают один и тот же
   буфер. Это устраняет рассогласование `size()`/`read()` внутри одного `read(2)`
   (для `/proc/uptime` текст меняется во времени, и без фиксации возможна обрезка числа
   на границе буфера).
3. Экземпляр создаётся в `lookup()` (и, следовательно, в `open_resolved`,
   `io_sys.rs:739-760`), поэтому снимок делается **от имени процесса, который открывает
   файл**. Общий узел-синглтон с мемоизацией запрещён: `/proc/self/cmdline`, открытый
   процессом A, не должен отдаваться процессу B.
4. Порядок блокировок: снимок формируется **до** взятия спинлока узла
   (сначала состояние: `compat::with_current_compat`, `pmm::total_frames`,
   `heap::stats`, `scheduler::ticks`; затем `node.data.lock()` только для записи готового
   `Vec<u8>` в `Option`). Вложенность «спинлок узла → `COMPAT_STATES`» запрещена
   (реестр — не реентрантный спинлок, `src/task/compat.rs:439-455`).
5. Генерация снимка не делает блокирующего I/O и не читает пользовательскую память —
   только kernel-state (§4).
6. Следствие: содержимое фиксируется на момент `open()`, а не на каждый `read()`
   (DEVIATION-2).

---

## 4. Точное содержимое файлов

Все файлы — байтовые, LF (`\n`) в конце каждой строки, без BOM и без NUL внутри текста.
Числа — десятичные, кроме явно указанных hex-полей. Форматы ниже — Linux-совместимые;
там, где байтовая точность load-bearing (парсеры `fscanf`/`sscanf`/`strstr`), это отмечено
явно.

Проверенные источники требований к формату (код потребителей):
libuv [`src/unix/linux.c`](https://raw.githubusercontent.com/libuv/libuv/v1.x/src/unix/linux.c)
(`uv__read_proc_meminfo`, `uv_uptime`, `uv_cpu_info`, `uv_loadavg`),
Linux [`fs/proc/meminfo.c`](https://elixir.bootlin.com/linux/latest/source/fs/proc/meminfo.c),
[`arch/x86/kernel/cpu/proc.c`](https://elixir.bootlin.com/linux/latest/source/arch/x86/kernel/cpu/proc.c),
[`fs/proc/array.c`](https://elixir.bootlin.com/linux/latest/source/fs/proc/array.c),
[`fs/proc/task_mmu.c`](https://elixir.bootlin.com/linux/latest/source/fs/proc/task_mmu.c),
glibc/`get_phys_pages(3)` (с 2.23 — через `sysinfo(2)`, а не `/proc/meminfo`):
[manpages](https://manpages.debian.org/trixie/manpages-dev/get_phys_pages.3.en.html).

### 4.1 `/proc/meminfo`

Формат строки (как в Linux `fs/proc/meminfo.c::show_val_kb`):
`label` дополняется пробелами до 16 символов, число — в поле шириной 8, затем `" kB\n"`.

```rust
write!(out, "{:<16}{:>8} kB\n", label_with_colon, kb)
```

Обязательный набор строк, в этом порядке (числовое поле — шириной 8 по правилу выше):

| Ключ | Значение (kB) |
|---|---|
| `MemTotal:` | `pmm::total_frames() * PAGE_SIZE / 1024` |
| `MemFree:` | `pmm::free_frames() * PAGE_SIZE / 1024` |
| `MemAvailable:` | `= MemFree` |
| `Buffers:`, `Cached:`, `SwapCached:`, `Active:`, `Inactive:`, `SwapTotal:`, `SwapFree:`, `Dirty:`, `Writeback:`, `AnonPages:`, `Mapped:`, `Shmem:`, `Slab:`, `SReclaimable:`, `SUnreclaim:` | `0` |

Пример (для 4 ГиБ, 1 ГиБ свободно):

```
MemTotal:        4194304 kB
MemFree:         1048576 kB
MemAvailable:    1048576 kB
Buffers:               0 kB
Cached:                0 kB
…
```

Требования и обоснование:

- Источники: `pmm::total_frames()`/`pmm::free_frames()` (`src/memory/pmm.rs:552,560`),
  `PAGE_SIZE` = 4096. **Те же источники, что у `sys_sysinfo`** (`src/arch/x86_64/linux/misc.rs:440-441`),
  поэтому обязательна согласованность: `MemTotal * 1024 == sysinfo.totalram` и
  `MemFree * 1024 == sysinfo.freeram` (проверяется selftest'ом, §8.2).
- Юнит — ровно `" kB"` (строчная `k`, заглавная `B`) после десятичного числа: libuv
  парсит файл как `strstr(buf, "MemTotal:")` + `sscanf(p, "%" PRIu64 " kB", &rc)`
  (libuv `src/unix/linux.c::uv__read_proc_meminfo`) и возвращает `rc * 1024`, то есть
  значение в поле — **килобайты**. Любое отклонение (`KB`, `kB `, таб вместо пробелов)
  ломает `uv_get_total_memory`.
- `MemAvailable:` обязан присутствовать и быть непустым: libuv читает его **первым**
  в `uv_get_free_memory` и при нуле падает обратно на `sysinfo(2)`. Значение `= MemFree`
  честно для ядра без страничного кэша и без reclaim (DEVIATION-3).
- `Buffers/Cached/Slab/SReclaimable/SUnreclaim/Shmem/Dirty/Writeback/Active/Inactive = 0`:
  ни страничного кэша, ни slab-аккаунтинга в ядре нет; ноль — правда. `SwapTotal/SwapFree = 0`
  (своп не поддерживается).
- Файл обязан укладываться в 4096 байт (буфер libuv — 4096, `char buf[4096]`).
  Фактический размер ≈ 550 Б.
- `heap::stats()` (`src/memory/heap.rs:229` → `(size, used, free)`) в meminfo **не входит**:
  ядровая куча — не Linux-память процесса; и нестандартные ключи не добавляем.

### 4.2 `/proc/cpuinfo`

Один блок на CPU; в этом ядре CPU один (single-CPU, `AGENTS.md`). Блок заканчивается
пустой строкой (`\n\n` в конце файла). Разделители — **табы**, как в Linux
`arch/x86/kernel/cpu/proc.c`. В блоке ниже `\t` и `\n` — это **байты TAB (0x09) и LF
(0x0A)**, а не литералы из двух символов (в коде Rust их пишут как `"processor\t: "`):

```
processor\t: 0\n
vendor_id\t: {brand-vendor}\n            (только если непустой)
cpu family\t: {family}\n
model\t\t: {model}\n
model name\t: {brand или "Unknown x86_64 CPU"}\n
stepping\t: {stepping}\n
cpu MHz\t\t: {mhz}.{frac:03}\n           (только если CPUID.16h доступен; frac = 000)
cache size\t: {cache_kb} KB\n            (только если CPUID.80000006h доступен)
physical id\t: 0\n
siblings\t: 1\n
core id\t\t: 0\n
cpu cores\t: 1\n
apicid\t\t: 0\n
initial apicid\t: 0\n
fpu\t\t: yes\n
fpu_exception\t: yes\n
cpuid level\t: {max_basic_leaf}\n
wp\t\t: yes\n
flags\t\t: {флаги через пробел}\n
bugs\t\t:\n
bogomips\t: {mhz * 2}.00\n              (только если mhz известно)
clflush size\t: 64\n
cache_alignment\t: 64\n
address sizes\t: {phys} bits physical, {virt} bits virtual\n
power management:\n
\n
```

Требования:

- **Байтовая точность разделителей load-bearing**: libuv делает
  `fscanf(fp, "processor\t: %u\n", &cpu)` и ищет литерал `"model name\t: "`
  (libuv `src/unix/linux.c::uv_cpu_info`). Значит `processor` и `model name`
  обязаны писаться ровно как `\t: ` (таб, двоеточие, пробел), а строка `processor`
  завершаться `\n`. Заголовок `flags\t\t: ` (два таба) — как в Linux.
- Значения из CPUID (`core::arch::x86_64::__cpuid`, тот же приём, что в
  `src/security/entropy.rs:14-23`; в коде уже используется):
  - `vendor_id` ← leaf 0 EBX/EDX/ECX (ASCII, NUL-терминированный);
  - `cpu family`/`model`/`stepping` ← leaf 1 EAX (+ extended family/model);
  - `model name` ← leaves `0x80000002..0x80000004` (48 байт бренда; обрезать NUL,
    свернуть внутренние пробелы, обрезать по краям); если бренд пуст →
    литерал `Unknown x86_64 CPU` (не выдумывать модель);
  - `cpu MHz` ← leaf `0x16` EAX (базовая частота, МГц); при отсутствии листа —
    **строку не печатать** (в QEMU `-cpu max` лист 0x16 может отсутствовать, поэтому
    E2E не должен требовать `cpu MHz`);
  - `cache size` ← leaf `0x80000006` ECX[31:16] → ` KB`; при отсутствии листа — не печатать;
  - `address sizes` ← leaf `0x80000008` EAX[7:0]/[15:8];
  - `cpuid level` ← EAX листа 0 (max basic leaf). **Все обращения к листам > max basic
    (и > max ext для 0x8000_000x) обязаны быть под гардом** — сейчас
    `entropy::capabilities()` (`:19`) читает leaf 7 без гарда; для cpuinfo это
    контрактное требование (иначе на старом CPU получаем мусор в отчёте).
  - `flags` — **только по битам CPUID**, из таблицы `(имя, слово, бит)`; таблица
    обязана включать: `fpu tsc msr pae cx8 apic sep mtrr pge mca cmov pat pse36 clflush
    mmx fxsr sse sse2 ssse3 sse4_1 sse4_2 popcnt cx16 aes xsave avx avx2 lm nx pdpe1gb
    rdtscp rdrand rdseed hypervisor` (биты 1/7/0x80000001 по SDM). Ложь в `flags`
    недопустима: userland и другие подсистемы ветвятся по этим именам (например,
    `rdrand`/`rdseed` — issue #16; `aes`/`sse4_2` — крипто). Обоснование выбора:
    эти имена — то, что читают диагностика и скрипты; glibc CPU-features берёт из CPUID,
    а не из cpuinfo (уточнение к impact в issue).
- Блоков ровно столько, сколько CPU (1): никаких фальшивых `processor\t: 1` для «больше
  параллелизма» — иначе `sched_getaffinity` и cpuinfo начнут противоречить друг другу.

### 4.3 `/proc/uptime`

```
{secs}.{centis:02} {idle_secs}.{idle_centis:02}\n
```

- `secs/centis` ← `scheduler::ticks()` и `TICK_HZ` (`apic.rs:153`; 1000 Гц):
  `secs = ticks / TICK_HZ`, `centis = (ticks % TICK_HZ) * 100 / TICK_HZ`.
- Второе поле (idle) = `0.00` при отсутствии учёта простоя (DEVIATION-4). libuv
  `uv_uptime` читает только первое поле (`sscanf(buf, "%lf", uptime)`), `uptime(1)`,
  htop и `busybox uptime` — тоже; обманчивых чисел не печатаем.
- Пример: `1234.56 0.00\n`. Ровно два знака после точки в обоих полях.
- Тот же источник, что у `sys_sysinfo.uptime` (`misc.rs:439`) — согласованность
  обязательна и проверяется selftest'ом.

### 4.4 `/proc/self/cmdline`

- Байты: `argv[0] \0 argv[1] \0 … argv[n-1] \0` — конкатенация аргументов, каждый
  завершён NUL; ничего больше (ни `\n`, ни пробелов). Пустой `argv` → пустой файл (0 байт).
- Байтовая точность обязательна: argv может быть не-UTF-8 (`&[&[u8]]` уже на входе
  `run_linux_binary`/`exec_linux_image`), поэтому хранить и отдавать надо `Vec<u8>`,
  без `String`-конверсий.
- Новое поле в `CompatState` (`src/task/compat.rs:29-96`):

```rust
/// `/proc/self/cmdline`: argv, склеенный NUL-ами и завершённый NUL
/// (Linux-формат). Наследуется fork/clone (derive(Clone)), переписывается exec.
pub cmdline: Vec<u8>,
```

- Лимит: `arg_gate` уже ограничивает argv 256 аргументами и 4096 суммарными байтами
  (`src/task/stack.rs:244-259`; вызывается первым шагом `run_linux_binary`, `process.rs:476-478`).
  Снимок строится с потолком **4096 байт полезной нагрузки** (сумма байтов аргументов — та же
  величина, что ограничивает `arg_gate`; NUL-терминаторы в потолок не входят, поэтому даже
  максимальный argv гейта представим целиком, а файл занимает ≤ 4096 + argc байт). Аргументы
  добавляются целиком: как только очередной не влезает — он и все последующие отбрасываются,
  после чего пишется финальный NUL. Никаких полу-обрезанных аргументов.
- Заполняется в `run_linux_binary` (шаг 5, `process.rs:519-531`) и в `exec_linux_image`
  (`process.rs:614-645`), из тех же `argv`, что уходят в `map_initial_stack`.
- Поток (`clone` с `CLONE_THREAD`) и форк наследуют поле как есть — это соответствует
  `CompatState::clone()`/`fork_current_compat`.
- `Name:` в `status` (§4.5) берётся из `exe_path`, а не из cmdline (Linux использует
  basename файла образа, а не argv[0]).
- **Auxv — не источник.** Проверено: энкодер начального стека (`src/task/stack.rs:49-62`,
  `AuxInputs`) кладёт только `AT_PHDR/AT_PHENT/AT_PHNUM/AT_ENTRY/AT_PAGESZ/AT_BASE/AT_RANDOM`
  + `AT_NULL`; `AT_EXECFN` в auxv нет вообще, а если бы и был — это указатель в
  пользовательской памяти, недоступный kernel-side чтению из VFS-узла без чужого CR3.
  Поэтому argv и путь образа хранятся в `CompatState` (kernel-owned копия), а не
  вычитываются из стека. (`AT_RANDOM` — зона issue #16 и на procfs не влияет; в
  `/proc/cpuinfo` виден только его аппаратный базис — флаги `rdrand`/`rdseed` из CPUID.)

### 4.5 `/proc/self/status`

Табы после двоеточия (`"Name:\t"`), как в Linux `fs/proc/array.c`. Обязательные строки:

| Строка | Точный формат | Источник |
|---|---|---|
| `Name` | `Name:\t{name}\n`, ≤ 15 байт | basename(`cs.exe_path`), иначе basename(argv[0]); иначе `pagh`; обрезка ровно 15 байт (Linux `TASK_COMM_LEN-1`) |
| `Umask` | `Umask:\t{:04o}\n` | `cs.umask` (022) |
| `State` | `State:\tR (running)\n` | процесс читает сам себя ⇒ всегда running |
| `Tgid` | `Tgid:\t{tgid}\n` | `cs.tgid` |
| `Pid` | `Pid:\t{pid}\n` | `scheduler::current_pid()` |
| `PPid` | `PPid:\t{ppid}\n` | `cs.ppid` |
| `TracerPid` | `TracerPid:\t0\n` | трассировки нет |
| `Uid`,`Gid` | `Uid:\t{uid}\t{euid}\t{suid}\t{euid}\n` (и `Gid` с gid/egid/sgid/egid) | `cs.creds` (security model). Колонки Linux: real, effective, saved, filesystem; отдельного fsuid/fsgid нет, поэтому четвёртая колонка повторяет effective |
| `FDSize` | `FDSize:\t{slots}\n` | `FdTable` → `FdSlots::len()` (`src/task/fd_alloc.rs:118`); нужен однострочный аксессор `FdTable::capacity()` |
| `Threads` | `Threads:\t{n}\n` | число pid в `COMPAT_STATES` с `tgid == cs.tgid` (через существующий `group_member_pids`, `compat.rs:355`) |
| `SigPnd` | `SigPnd:\t{:016x}\n` | `cs.sig_pending` |
| `ShdPnd` | `ShdPnd:\t0000000000000000\n` | групповых pending нет |
| `SigBlk` | `SigBlk:\t{:016x}\n` | `cs.sig_blocked` |
| `SigIgn` | `SigIgn:\t{:016x}\n` | бит i = disposition == `SIG_IGN` |
| `SigCgt` | `SigCgt:\t{:016x}\n` | бит i = handler != `SIG_DFL` |
| `Cap*` | `CapInh/CapPrm/CapEff/CapBnd/CapAmb:\t0000000000000000\n` | модель capability в ядре отсутствует — нули, а не выдуманный root-набор |
| `NoNewPrivs`,`Seccomp` | `…:\t0\n` | не поддерживаются |
| `Cpus_allowed_list`/`Mems_allowed_list` | `…:\t0\n` | одна CPU, одна memory-нода |
| `VmPeak`,`VmSize` | `VmPeak:\t{vm_size:>8} kB\n` | VmSize = образ + heap + mmap'ы + стек (§4.5.1); VmPeak = VmSize (high-water не отслеживается, DEVIATION-5) |
| `VmLck`,`VmPin`,`VmSwap`,`VmPTE` | `…:\t       0 kB\n` | не поддерживаются |
| `VmHWM`,`VmRSS` | `VmHWM:\t{vm_rss:>8} kB\n` | VmRSS = сумма **eagerly-backed** регионов: сегменты образа, стек, file-backed mmap'ы (anon-mmap и heap — demand-paged, residency не отслеживается; DEVIATION-5) |
| `VmData` | `VmData:\t{heap_kb:>8} kB\n` | span heap'а |
| `VmStk`,`VmExe`,`VmLib` | `…:\t{…:>8} kB\n` | стек (2048 страниц), сегменты образа, сегменты интерпретатора |
| `voluntary_ctxt_switches`,`nonvoluntary_ctxt_switches` | `…:\t0\n` | счётчиков нет |

Правила:

- Набор полей — **надмножество** того, что читают htop/procps (`Pid`, `PPid`, `Name`,
  `State`, `Threads`, `VmRSS`, `Uid`, `Gid`, `SigIgn`, `SigCgt`, `SigBlk`) и дампы
  Go/отладчики (`TracerPid`, `VmSize`, `VmRSS`). Строки, которых нет в таблице, печатать
  нельзя; строки из таблицы обязаны присутствовать ровно один раз.
- `Name` — не UTF-8-валидируется, обрезка по байтам (Linux делает то же).
- Если у вызывающего нет compat-состояния — см. §5.5 (весь `/proc/self` невидим).

#### 4.5.1 Формулы Vm*

- `image_kb` = сумма страничных span'ов PT_LOAD-сегментов образа (exe) + интерпретатора;
- `heap_kb` = `page_up(cs.vm.current_brk) - page_down(cs.vm.initial_brk)`;
- `stack_kb` = `USER_STACK_PAGES * PAGE_SIZE / 1024` = 2048 * 4 = 8192 КиБ
  (`memory/layout.rs:73,85`; стек маппится жадно в `process.rs:137-153`);
- `mmap_kb` = Σ `pages * PAGE_SIZE / 1024` по `cs.vm.mmaps` (`mem.rs:36-54`);
- `VmSize` = `image_kb + heap_kb + stack_kb + mmap_kb`;
- `VmRSS` = `image_kb + stack_kb + file-backed mmap_kb` (anon-mmap/heap не считаются —
  они подкачиваются по fault'у, а постраничного residency-учёта нет).

### 4.6 `/proc/self/maps`

Строка (Linux `fs/proc/task_mmu.c::show_map_vma`), байтовая точность полей.
Срез 7 (§14) наполняет `dev`/`ino`/`offset`/`path` реальными значениями для
file-backed-строк; анонимные/`[heap]`/`[stack]` остаются `00:00 0` без пути:

```
{start:08x}-{end:08x} {r}{w}{x}{p} {offset:08x} {maj:02x}:{min:02x} {ino} {path}\n
```

- `start`/`end` — строчная hex без `0x`, минимум 8 цифр (`{:08x}`);
  `start < end`, страницы 4 КиБ;
- `perms` — четыре символа: `r`/`-`, `w`/`-`, `x`/`-`, затем `p` (все маппинги private;
  `s` не эмитится);
- `offset` — 8 hex-цифр (для анонимных 0);
- `maj:min` — `08:00` для file-backed-строк (это `major:minor` от `STAT_DEV_VFS`, того
  же значения, что `stat(2)` отдаёт для VFS-узла) и `00:00` для анонимных/`[heap]`/
  `[stack]` (DEVIATION-7 в редакции §14.2); `ino` — десятичный, реальный `st_ino`
  (та же identity, что у `stat`/`fdinfo`), `0` — честный sentinel «нет файла»;
- `offset` — 8 hex-цифр: для file-backed-строк реальный `off` (у образа/интерпретатора —
  `p_offset` сегмента, у `mmap` — аргумент `off`, с пересчётом при частичном
  `munmap`/`mprotect`); для анонимных — 0.
- `path` — абсолютный гостевой путь образа/интерпретатора или файла file-backed
  `mmap`, либо метка в квадратных скобках (`[heap]`, `[stack]`), либо отсутствует
  (анонимные). Перед `path` ровно один пробел; лишнее выравнивание не нужно
  (парсеры — `sscanf` по whitespace). Для анонимной строки **пробела в конце нет**.

Состав и порядок:

1. PT_LOAD-сегменты образа (в порядке возрастания адреса): span = page-округление
   `[p_vaddr, p_vaddr + p_memsz)`, `perms` из `p_flags`, `offset` = `p_offset`
   (выровненный вниз по странице), `path` = `exe_path`;
2. PT_LOAD-сегменты интерпретатора (если `PT_INTERP` был): `path` = путь интерпретатора;
3. `[heap]`: `[page_down(initial_brk), page_up(current_brk))`, `rw-p`, печатать только
   если span непуст;
4. каждый `cs.vm.mmaps` (`mem.rs:36-54`): `perms` из `prot` (`PROT_READ/WRITE/EXEC`),
   `p`; без пути; file-backed — тоже без пути (путь не хранится в `VmRegionSet`; §2.2);
5. `[stack]`: `[USER_STACK_TOP - USER_STACK_PAGES*4096, USER_STACK_TOP)`, `rw-p`.
   Linux печатает только «использованную» часть — мы печатаем весь замапленный регион
   (DEVIATION-7);
6. Результат **отсортирован по `start`**; пересекающиеся входы сливаются в один регион
   (объединение прав, приоритет — первое имя), чтобы вывод всегда был парсабельным.
   `[vdso]`/`[vvar]`/`[vsyscall]` не печатаются (их нет).

Для пунктов 1–2 нужны данные, которых в ядре сначала не было: `ElfProcess`
(`src/vfs/elf.rs:73-90`) не хранит сегменты. Требуется:

```rust
/// Один загруженный PT_LOAD-сегмент (для /proc/self/maps).
#[derive(Clone, Copy)]
pub struct LoadSegment { pub start: u64, pub end: u64, pub prot: u32, pub file_offset: u64 }

// ElfProcess { …, pub segments: Vec<LoadSegment> }  — заполняется в load_linux;
// интерпретатор добавляет свои сегменты (map_interpreter уже знает их).
// CompatState { …, pub image_segments: Vec<LoadSegment>, pub interp_path: String }
```

Захват (dev, ino) для строк образа — необязателен (иначе `00:00 0`).

### 4.7 `/proc/self/exe`

- Узел не является каталогом; `is_symlink()` → `true`, `read_link()` → `Some(cs.exe_path.clone())`.
- Целевой путь — тот, из которого загружен образ (сейчас `run_linux_binary` пишет
  переданный путь `process.rs:530`, `exec_linux_image` — результат `resolve_exec_path`,
  `process.rs:640`). В обоих случаях путь **самодостаточен**: `resolve_path(exe_path)`
  находит образ, поэтому `nvim`/python могут его ре-exec'нуть. Канонизация к «гостевому»
  виду (`/mnt/usr/bin/nvim` → `/usr/bin/nvim`) в этот срез не входит (DEVIATION-8,
  косметика для `ps`-подобных инструментов).
- Если `cs.exe_path` пуст — узел не существует для вызывающего (§5.5).

### 4.8 `/proc/stat`

Реализован в 2.9.0. Первые две строки — агрегат и единственный CPU, по 10
числовых колонок Linux (`user nice system idle iowait irq softirq steal guest
guest_nice`):

```
cpu  {user} 0 {system} {idle} 0 0 0 0 0 0\n
cpu0 {user} 0 {system} {idle} 0 0 0 0 0 0\n
ctxt {n}\n
btime {unix}\n
processes {n}\n
procs_running {n}\n
procs_blocked 0\n
```

`nice/iowait/irq/softirq/steal/guest/guest_nice` — честные нули: учёта для них
нет; строки `intr`/`softirq` не печатаются вовсе, чтобы не выдумывать счётчики.
Тик планировщика заряжает ровно один из user/system/idle **до** решения о
переключении; `procs_running` — `scheduler::ready_count()`, `procs_blocked`
всегда `0` (блокирующих состояний нет).

### 4.9 `/proc/version`

Одна строка, ровно:

```
pagh <CARGO_PKG_VERSION> (x86_64) #1 SMP\n
```

- `<CARGO_PKG_VERSION>` — **реальная** версия крейта (`Cargo.toml`, тот же
  `env!`, что у `/mnt/etc/pagh-release` и motd), например `2.10.0`.
- Это **не** поддельная Linux-строка: нет ни `Linux version`, ни даты сборки, ни
  компилятора. `#1 SMP` — фиксированный build-тег запрошенной формы; ядро
  однопроцессорное, и строка не является заявлением о поддержке SMP.
- Форматтер `format_version(version)` чистый (версия передаётся снаружи) и
  покрыт host-свойством; in-QEMU рутина проверяет наличие
  `env!("CARGO_PKG_VERSION")`.

### 4.10 `/proc/filesystems`

Строки Linux-формы, по одной на **реализованный в этой сборке** драйвер ФС:

```
nodev\tproc\n
nodev\tramfs\n
\text2\n
\tvfat\n
\tiso9660\n
\texfat\n
```

- «Присутствует» означает «драйвер реализован в этой сборке», а не
  «смонтирован»: Linux тоже перечисляет драйверы независимо от монтирований.
  Поэтому `ext2` печатается и при неудавшемся монтировании `/mnt` — драйвер
  (`src/fs/ext2/`) в сборке есть; отсутствие mount-таблицы отмечено в §2.2.
- Имена — реальные Linux-имена (`proc`, `ramfs`, `ext2`, `vfat`, `iso9660`, `exfat`), не имена Rust-модулей
  (`vfs::procfs`, `vfs::ramfs`, `fs::ext2`).
- В ядре нет runtime-реестра ФС, поэтому `procfs_format::FILESYSTEMS` и есть
  реестр: добавление/удаление драйвера обязано менять эту таблицу в том же
  коммите. Wildcard нет: всё, чего нет в таблице, не печатается.
- `nodev` — ФС не требует блочного устройства; у `ext2` префикса нет, строка
  начинается с таба (как в Linux).

### 4.11 Режимы монтирования

`/proc/mounts` и `/proc/self/mounts` печатают `ro` или `rw` из корневого
`VfsNode` точки монтирования. `/proc/*/mountinfo` использует тот же режим в
полях mount options и super options; таким образом USB-тома FAT32, ISO9660 и
exFAT видны как read-only, а ext2 остаётся read-write. Таблица сохраняет
старые поля и порядок Linux-формата.

### 4.12 `/proc/loadavg`

Одна строка:

```
<one>.<cc> <five>.<cc> <fifteen>.<cc> <runnable>/<total> <last_pid>\n
```

- Первые три поля — **реальные** экспоненциально затухающие 1/5/15-минутные средние
  в fixed point 16.16: `scheduler::load_averages() -> (u32, u32, u32)` пересчитывает их
  лениво (при чтении) из live `runnable` по окнам 60/300/900 с, без FPU. Это заменило
  прежнюю честную заглушку `0.00` в 2.13.0; `sysinfo(2)` при этом по-прежнему отдаёт
  `loads = [0; 3]` (см. `misc.rs`), потому что libuv на этот путь уже не падает.
- `<runnable>` — `scheduler::ready_count()`: ready-очередь + текущая задача,
  idle не считается. `<total>` — живые задачи: `runnable` + припаркованные
  (`STOPPED_TASKS`). Блокирующего/непрерываемого состояния в этом планировщике
  нет (блокирующее ожидание yield'ит и остаётся runnable), `EXITING_PIDS` —
  уже мёртвые и не считаются; поэтому это настоящий live-счётчик, а не
  накопленный `processes`.
- `<last_pid>` — последний выданный планировщиком pid; `next_pid()` возвращает
  старое значение и инкрементирует счётчик, поэтому аксессор отдаёт
  `NEXT_PID - 1`, а `0` означает «pid ещё не выдавался».
- Средние приходят из `scheduler::load_averages()`, счётчики — из
  `scheduler::loadavg_counts() -> (runnable, total, last_pid)`; формат —
  `procfs_format::format_loadavg(&LoadAvg)` (поля `one/five/fifteen` в сотых долях,
  `runnable`, `total`, `last_pid`). `runnable <= total` — инвариант входа.

### 4.12 `/proc/sys` и `/proc/sys/kernel/*`

Два read-only каталога и три read-only файла:

```
/proc/sys                    readdir → ["kernel"]
/proc/sys/kernel             readdir → ["ostype","osrelease","hostname"]
/proc/sys/kernel/ostype      "Pagh\n"
/proc/sys/kernel/osrelease   "<CARGO_PKG_VERSION>\n"
/proc/sys/kernel/hostname    "pagh\n"
```

- `ostype` — собственное имя ядра `Pagh`, а не Linux-овское `Linux`: `uname(2)`
  отвечает `Linux` ради совместимости, но этот файл по контракту называет
  систему. Имя **ОС** (`Pagh-OS`, `ID=pagh`) и версия для userland живут в
  `/etc/os-release`; полная модель — `docs/os-identity.md`.
- `osrelease` — реальная версия крейта, та же, что в `/proc/version`; на
  историческом `/mnt/etc/pagh-release` она может отставать (файл пишется один
  раз), поэтому источник истины о версии — `/proc/version`,
  `/proc/sys/kernel/osrelease` и `/etc/os-release`; никакой отдельной
  «release-строки» нет.
- `hostname` — `uname(2).nodename`, который в этом ядре жёстко равен `pagh`;
  переменной hostname и `sethostname(2)` нет. Оба места обязаны меняться вместе,
  если hostname когда-нибудь появится.
- Записываемого sysctl нет: `write(2)` идёт по общему procfs-пути
  (`NotSupported` → `EACCES`). Любое имя вне таблицы — `ENOENT` (§5.6), включая
  `/proc/sys/kernel/random` и `/proc/sys/net`.

---

## 5. Поведение syscall-поверхности

### 5.1 Сводная таблица

| Операция | Результат |
|---|---|
| `open("/proc")`, `open("/proc/self")` | каталог-fd (`OpenObject::Dir`), `getdents64` отдаёт детей, `read(2)` → `EISDIR` (`io_sys.rs:320`) |
| `open("/proc/meminfo")` и прочие файлы | файл-fd, `read(2)` отдаёт снимок, EOF по `size()` |
| `open("/proc/self/exe")` | **следование по ссылке** (один уровень) → fd настоящего файла образа |
| `open("/proc/<неизвестное>")` | `ENOENT` (маппинг `VfsError::NotFound` → `ENOENT` в `open_path`, `io_sys.rs:790`) |
| `open("/proc/<pid>/task")`, `open("/proc/self/task")` | каталог-fd; `getdents64` отдаёт по одной записи на живой тред группы; для мёртвого `pid`/без `CompatState` у читателя — `ENOENT` (§13.4) |
| `open("/proc/<pid>/task/<tid>")` | каталог-fd, если `tid` — живой тред ИМЕННО этой группы; иначе `ENOENT` (нет wildcard) |
| `read("/proc/<pid>/task/<tid>/stat")` | та же строка Linux-семантики, что `/proc/<tid>/stat`, но `Pid` = `tid` (§13.2) |
| `read("/proc/<pid>/task/<tid>/status")` | `Tgid` = pid группы, `Pid` = `tid`, `Threads` = размер группы; per-thread `Sig*`/`FDSize` берутся из состояния треда (§13.2) |
| `open("/proc/cpuinfo/child")` | `ENOENT` (DEVIATION-10: Linux даёт `ENOTDIR`; дефолтный `lookup` трейта возвращает `NotFound`) |
| `write(2)` на fd procfs-файла | `EACCES` (требуется правка маппинга, §6.3) |
| `stat`/`lstat` (`newfstatat`) | см. §5.2 |
| `readlink("/proc/self/exe")` | путь образа без NUL, обрезанный по `bufsiz`; `ENOENT`, если у вызывающего нет exe |
| `readlink("/proc/self")` | `EINVAL` (DEVIATION-8; Linux вернул бы `/proc/<pid>`) |
| `readlink(любой другой существующий узел)` | `EINVAL` (сохраняется текущее поведение `io_sys.rs:1989-1991`) |
| `readlink(несуществующее)` | `ENOENT` |
| `access("/proc/<известное>")` | `0` (мод не проверяется — текущее поведение `io_sys.rs:1455-1460`) |
| `chdir("/proc")` | `0`; `chdir("/proc/meminfo")` → `ENOTDIR` (`io_sys.rs:1779`) |
| `statfs("/proc")` | успех с дефолтным `statfs` (`fs_stat()` → `None`; тип ФС не репортится, оставляем как есть) |
| `getdents64` | см. §5.3 |
| `mkdir`/`unlink`/`rename`/`create` внутри `/proc` | `NotSupported` → текущие errno слоя (`ENOENT`/`EIO`/`EACCES`), поведение не ухудшается |

### 5.2 `stat` / `lstat` (`newfstatat`)

Сейчас `sys_newfstatat` игнорирует флаги (`io_sys.rs:1035`, `_flags`). Требуется:

- `flags & AT_SYMLINK_NOFOLLOW (0x100) != 0` и `node.is_symlink()`:
  `st_mode = S_IFLNK | 0o777`, `st_size = target.len()`, `st_nlink = 1`,
  `st_dev/st_ino` — как обычно (`STAT_DEV_VFS`, `node_ino(node)`);
- флаг не задан и узел — ссылка: **следование** тем же резолвером, что и у `open`
  (§5.4; `ENOENT` при висячей цели, `ELOOP` при цикле);
- остальные узлы: без изменений (`write_stat`, `io_sys.rs:968-984`).
- Точные значения полей для ссылок (`st_nlink` из `i_links_count`, `st_blocks` из
  `i_blocks` и т.п.) — по `EXT2-LINKS.md` §4.3; для `/proc/self/exe`
  действует строка таблицы ниже: `st_nlink = 1`, `st_blocks = 0`.

Итоговые значения для procfs:

| Путь | `st_mode` | `st_size` | `st_nlink` |
|---|---|---|---|
| `/proc`, `/proc/sys`, `/proc/sys/kernel` | `S_IFDIR \| 0700` | 0 | 1 |
| `/proc/self` | `S_IFDIR \| 0700` | 0 | 1 |
| `/proc/self/exe` (`lstat`) | `S_IFLNK \| 0777` | длина `exe_path` | 1 |
| `/proc/self/exe` (`stat`) | по цели | по цели | по цели |
| `/proc/{cpuinfo,meminfo,uptime,stat,version,filesystems,loadavg}`, `/proc/sys/kernel/{ostype,osrelease,hostname}`, `/proc/self/{cmdline,status,maps}` | `S_IFREG \| 0755` | длина снимка | 1 |

DEVIATION-1 (size ≠ 0), DEVIATION-11 (права: `stat_mode_for` даёт дефолты 0700/0755,
тогда как Linux для procfs — 0555/0444; режим в этом ядре не влияет на `access`,
поскольку `sys_access` его игнорирует; введение `VfsNode::perms()` в срез не входит).

### 5.3 `readdir` / `getdents64`

- `readdir()` каталогов procfs возвращает ровно детей из §2.1 в фиксированном порядке:
  `/proc` → `["self","sys",<живые pid по возрастанию>,"cpuinfo","meminfo","uptime",
  "stat","version","filesystems","loadavg","mounts"]`,
  `/proc/self` → `["exe","cmdline","status","maps","stat","statm","mounts","cgroup",
  "mountinfo","limits","fd","fdinfo","task"]` (последние три — только когда у читателя
  есть `CompatState`, §5.5), `/proc/self/task` и `/proc/<pid>/task` → по одной записи
  на живой тред группы, **по возрастанию tid** (треды — снапшот реестра `COMPAT_STATES`,
  `BTreeMap`, поэтому порядок детерминирован),
  `/proc/<pid>` → `["cmdline","stat","status","maps","cgroup","mountinfo","limits",
  "fd","fdinfo","task"]`, `/proc/sys` → `["kernel"]`,
  `/proc/sys/kernel` → `["ostype","osrelease","hostname"]`.
  Порядок стабилен между вызовами при неизменном дереве (Linux порядок не гарантирует;
  нашим потребителям он безразличен, а тесты на нём стоят). `task` стоит последним в
  `/proc/<pid>` и `/proc/self`. Содержимое `task`-каталога — живой снапшот: тред,
  завершившийся между `readdir` и `lookup`, даёт `ENOENT` на своё имя (как в Linux).
- `getdents64` (`io_sys.rs:1706-1750`) отдаёт записи `linux_dirent64`
  (`dirent.rs::encode_dirent64`), уже снапшотнутые при `open()`.
  **Обязательная правка**: сейчас `d_ino = index + 1` (`io_sys.rs:1727`) — это не inode,
  а позиция, из-за чего `readdir` и `stat` противоречат друг другу (`ls -i /proc`
  показывает не то, что `stat`). Требуется `d_ino = node_ino(child)`, `d_off = index + 1`.
  Риска нет: ни один потребитель в проекте не полагается на индексные значения, а
  glibc-`readdir` отдаёт `d_ino` в `struct dirent`, который проверяют `find`/`ls -i`.
- `d_type`: `DT_DIR (4)` для каталогов, `DT_REG (8)` для обычных файлов и
  **`DT_LNK (10)`** для `/proc/self/exe` → нужно добавить `DT_LNK` в `dirent.rs` и
  маппинг в хендлере (`dir → DT_DIR; is_symlink() → DT_LNK; иначе DT_REG`).
- Записи `.` и `..` не эмитятся ни в одном каталоге VFS (и сейчас) — не добавляем
  (DEVIATION-12; `ls`/`find` работают без них).

### 5.4 `open` и следование по ссылкам

`open_path` различает ссылки через общий follow-резолвер из контракта по issue #18 (`EXT2-LINKS.md` §4.1/§4.6): бюджет `SYMLOOP_MAX = 40` переходов, `Errno::ELOOP`, `lookup_path_no_follow` для `lstat`/`readlink` и таблица «что следует за конечным компонентом, а что нет». Первым его добавил тот, кто смержил общий резолвер; procfs его переиспользует:

1. `open`/`openat` (без `O_NOFOLLOW`), `stat` без `AT_SYMLINK_NOFOLLOW`, `access`, `chdir` используют общий follow-резолвер; `readlink`/`lstat` — резолвер без следования. `/proc/self/exe` — это просто узел с `is_symlink() == true` и `read_link() == Some(exe_path)`, и он получает всю эту семантику бесплатно («синтетический узел с `is_symlink()`/`read_link()`»). Отдельного хардкода `/proc/self/exe` в `sys_readlink` не остаётся.
2. `O_CREAT|O_EXCL` при существующем имени → `EEXIST` (в т.ч. если это висячая ссылка — как в `EXT2-LINKS.md` §4.5); `O_CREAT`/`O_TRUNC` по ссылке действуют на цель; `readlink(2)` резолвит **без** следования (иначе нельзя прочитать саму ссылку).

### 5.5 Отсутствие процесса

`/proc/self` существует только для задачи, у которой есть `CompatState`
(`compat::current_has_compat()`, `compat.rs:434`). Правило: **если compat-состояния нет,
`lookup("self")` → `NotFound` (→ `ENOENT` во всех путях)**, и то же для всех детей
`/proc/self/*`. Для compat-процесса `exe` дополнительно требует непустого `exe_path`
(иначе `NotFound`, что сохраняет сегодняшний `ENOENT` в `sys_readlink`).

Следствия, которые обязаны быть в тестах:

- kernel-side читатель (shell `cat /proc/self/status`, selftest на boot-thread) получает
  `ENOENT` — это ожидаемое поведение, а не баг;
- `ls /proc` у такого читателя всё равно покажет `self` (запись есть в каталоге), но
  `ls /proc/self` → `ENOENT`. В Linux такой ситуации не бывает (там syscall'ы делает
  только процесс), поэтому сравнения с Linux тут нет: мы сознательно не выдумываем
  фальшивый процесс для задачи без `CompatState`.
- то же правило распространяется на `/proc/self/task` и `/proc/self/task/<tid>`:
  без `CompatState` у читателя каталог не резолвится (`ENOENT`), даже если в реестре
  есть живые треды других процессов (§13.4).

### 5.6 Неизвестные `/proc`-пути

Инвариант: **никакого wildcard/catch-all**. Любой путь под `/proc`, не перечисленный в
§2.1, даёт `VfsError::NotFound` → `ENOENT` — и никогда `EISDIR`, `EIO` или «успех с пустым
файлом». Отдельный нюанс: `open("/proc/cpuinfo/child")` — тоже `ENOENT` (DEVIATION-10),
а не Linux-овский `ENOTDIR` (дефолтный `lookup` трейта возвращает `NotFound`).
Обязательно покрыть тестами (ENOENT-матрица; реальные узлы перечислены отдельно):

- **ENOENT**: `/proc/self/status/x`,
  `/proc/devices`, `/proc/sys/kernel/nonexistent`,
  `/proc/version/child`, `/proc/nonexistent`,
  `/proc/<мёртвый pid>/task`, `/proc/<pid>/task/<не-тред>`,
  `/proc/<pid>/task/<тред чужой группы>`, `/proc/<pid>/task/notanumber`,
  `/proc/<pid>/task/<tid>/nosuchfile`.
- **Существуют** (после срезов 2–3): `/proc/version`, `/proc/filesystems`,
  `/proc/loadavg`, `/proc/sys`, `/proc/sys/kernel`,
  `/proc/sys/kernel/{ostype,osrelease,hostname}` — для них проверяется содержимое,
  а не ENOENT. `/proc/sys/kernel/ostype` из старой матрицы исключён именно поэтому.

---

## 6. Изменения в общих местах (по файлам)

### 6.1 `src/vfs/mod.rs`
- `pub mod procfs;` (+ `pub mod procfs_format;` — §7);
- `vfs::init()` монтирует `/proc` (§1.1);
- **методы ссылок в трейте `VfsNode`** — аддитивные, с дефолтами (ни один существующий
  узел не меняется). Имена берутся из sibling-контракта по issue #18 (`EXT2-LINKS.md`,
  §1.2/§4.2), чтобы не завести два имени для одного механизма:

```rust
/// Узел — символическая ссылка? (дефолт `false`: в этом VFS ссылок нет; procfs
/// переопределяет для `/proc/self/exe`, ext2 — по issue #18).
fn is_symlink(&self) -> bool { false }
/// Цель ссылки как путь. Значимо только при `is_symlink() == true`.
fn read_link(&self) -> Option<String> { None }
```

- `MountNode` форвардит **каждый** метод трейта явно (`src/vfs/mod.rs:202-242`) — оба
  новых метода обязаны быть провардены, иначе `/mnt/<ссылка>`-корень и любой будущий
  procfs-подобный mount потеряют тип ссылки;
- резолверы путей: `lookup_path` (без следования, семантика не меняется) и общий
  общий follow-резолвер (§5.4).

### 6.2 `src/vfs/procfs.rs` (новый)
- Узлы `ProcDir`/`ProcFile`, `root()`; `DirKind::{Root,SelfDir,SysDir,SysKernelDir}`;
  источники: `pmm`, `heap`, `scheduler::{ticks,ready_count,loadavg_counts}`,
  `apic::TICK_HZ`, `compat::with_current_compat`, `arch::x86_64::cpuid`,
  `memory::layout` (стек), `task::process` (образ), `env!("CARGO_PKG_VERSION")`.
- Никакого блокирующего I/O; снимок — §3.2. `/proc/version` и `/proc/sys/kernel/*`
  константны, `/proc/loadavg` читает живой планировщик.

### 6.3 `src/arch/x86_64/linux/io_sys.rs`
- `sys_readlink` (`:1975-1993`): удалить хардкод `/proc/self/exe`, резолвить путь через
  `lookup_path` и брать `node.is_symlink()`/`node.read_link()`; пустая цель/нет узла → `ENOENT`;
  не-ссылка → `EINVAL`;
- `sys_newfstatat` (`:1035-1041`): обработать `AT_SYMLINK_NOFOLLOW` (§5.2);
- `open_path` (`:773-816`): следование по ссылке через общий follow-резолвер (§5.4);
- `sys_getdents64` (`:1726-1729`): `d_ino = node_ino(child)`, `d_type` → `DT_LNK` для ссылок;
- `sys_write` (File-ветка, `:456-459`): маппинг `VfsError::NotSupported` → `EACCES`
  (сейчас всё превращается в `EINVAL`); `writev`/`pwrite64` (`:549`, `:2071`) — та же
  правка для консистентности;
- `resolve_path` (`:716-733`): использовать `guest_path_keeps_root` (§1.3).

### 6.4 `src/arch/x86_64/linux/{io.rs,dirent.rs}`
- `io.rs`: `guest_path_keeps_root` (+ свойство P55);
- `dirent.rs`: `DT_LNK = 10`, помощник `d_type_for(is_dir, is_link)` (+ расширение P32).

### 6.5 `src/vfs/elf.rs`, `src/task/{process.rs,compat.rs,fd.rs}`
- `LoadSegment` + `ElfProcess::segments` (образ и интерпретатор) — §4.6;
- `CompatState::{cmdline, image_segments, interp_path}`; заполнение в
  `run_linux_binary`/`exec_linux_image`; `fork_current_compat`/`clone_current_compat`
  наследуют (derive(Clone) уже есть);
- `FdTable::capacity()` (одна строка, `FdSlots::len()`).

### 6.6 `src/arch/x86_64/cpuid.rs` (новый, kernel-only)
- `pub struct CpuIdReport { vendor, brand, family, model, stepping, max_basic, max_ext,
  cache_kb: Option<u32>, mhz: Option<u32>, phys_bits, virt_bits, w1edx, w1ecx,
  w7ebx, w7ecx, w81edx, w81ecx }` + `pub fn read() -> CpuIdReport`;
- каждый `__cpuid` — под гардом max-leaf и с `// SAFETY:`-комментарием (правило
  `AGENTS.md` §10 распространяется на «все остальные» файлы добровольно, но
  `tools/check_safety.py` проверяет 6 критических — здесь комментарии всё равно
  обязательны по стилю);
- модуль **не** включается в host-tests (архитектурный asm); вся логика вывода — в
  `procfs_format` (§7).

### 6.7 Документация
- `src/vfs/README.md` — раздел procfs (+ ссылка на этот файл);
- `README.md` (список ограничений, ~:459) и `LINUX-USERLAND.md` (~:82) — переписать
  «нет procfs» на фактическое состояние и перечислить отложенное (§2.2);
- `docs/procfs.md` — этот файл, обновлять при изменении дизайна.

---

## 7. Host-tests: что выносится и какие свойства нужны

### 7.1 Раскладка

| Файл | Зависимости | В host-tests? |
|---|---|---|
| `src/vfs/procfs_format.rs` | только `core` + `alloc` (форматирование текста, таблица путей/inode'ов, чистые формулы) | **да**, `#[path]`-include в `host-tests/src/lib.rs` |
| `src/vfs/procfs.rs` | `pmm`/`heap`/`scheduler`/`compat`/`cpuid`/`vmm` | нет (kernel-only) |
| `src/arch/x86_64/cpuid.rs` | `core::arch::__cpuid` | нет (asm/архитектура) |
| `src/arch/x86_64/linux/io.rs` | чистый | уже включён: добавить `guest_path_keeps_root` |
| `src/arch/x86_64/linux/dirent.rs` | чистый | уже включён: `DT_LNK`, `d_type_for` |

Публичный чистый API (входы — только скаляры/срезы, чтобы генерация proptest'ом была
тривиальной):

```rust
pub const PROC_INO_BASE: u64;
pub enum ProcKind { SelfExe, SelfCmdline, SelfStatus, SelfMaps, CpuInfo, MemInfo,
                    Uptime, Stat, Version, FileSystems, LoadAvg,
                    SysOstype, SysOsrelease, SysHostname }
pub struct ProcEntry { pub name: &'static str, pub ino: u64, pub kind: ProcKind }
pub const PROC_FILES: [ProcEntry; 8];          // cpuinfo..loadavg, mounts (срез 3, +2.12.0)
pub const PROC_SELF_FILES: [ProcEntry; 4];     // exe, cmdline, status, maps
pub const PROC_SYS_FILES: [ProcEntry; 3];      // ostype, osrelease, hostname
pub fn proc_file(name: &str) -> Option<ProcEntry>;
pub fn proc_self_file(name: &str) -> Option<ProcEntry>;
pub fn proc_sys_file(name: &str) -> Option<ProcEntry>;

pub struct CpuIdReport { /* слово-в-слово как в 6.6, но без Option-API ядра */ }
pub fn format_cpuinfo(cpus: &[CpuIdReport]) -> Vec<u8>;

pub struct MemInfoKb { pub total_kb: u64, pub free_kb: u64 }
pub fn format_meminfo(m: &MemInfoKb) -> Vec<u8>;
pub fn format_uptime(ticks: u64, tick_hz: u64) -> Vec<u8>;

pub fn format_version(version: &str) -> Vec<u8>;
pub struct FileSystemEntry { pub nodev: bool, pub name: &'static str }
pub const FILESYSTEMS: [FileSystemEntry; 3];
pub fn format_filesystems(entries: &[FileSystemEntry]) -> Vec<u8>;
pub struct LoadAvg { pub one: u32, pub five: u32, pub fifteen: u32,  // сотые доли
                     pub runnable: u64, pub total: u64, pub last_pid: u64 }
pub fn format_loadavg(l: &LoadAvg) -> Vec<u8>;
pub const KERNEL_OSTYPE: &str;
pub const KERNEL_HOSTNAME: &str;
pub fn format_sys_ostype() -> Vec<u8>;
pub fn format_sys_osrelease(version: &str) -> Vec<u8>;
pub fn format_sys_hostname() -> Vec<u8>;

pub struct StatusInputs<'a> { pub name: &'a [u8], pub umask: u32, pub pid: u64, pub tgid: u64,
    pub ppid: u64, pub threads: u64, pub fd_size: u64, pub sig_pending: u64,
    pub sig_blocked: u64, pub sig_ign: u64, pub sig_cgt: u64,
    pub uids: [u32; 4], pub gids: [u32; 4], pub vm: VmKb }
pub struct VmKb { pub size: u64, pub rss: u64, pub data: u64, pub stk: u64, pub exe: u64, pub lib: u64 }
pub fn format_status(s: &StatusInputs) -> Vec<u8>;
pub fn task_name(exe_path: &str, argv0: &[u8]) -> Vec<u8>;   // ≤15 байт
pub fn format_cmdline(argv: &[&[u8]], cap: usize) -> Vec<u8>;
pub fn sig_masks(handlers: &[SignalAction]) -> (u64 /*ign*/, u64 /*cgt*/);

pub struct MapsRegion { pub start: u64, pub end: u64, pub prot: u32, pub file_offset: u64,
    pub dev: (u8, u8), pub ino: u64, pub path: Option<&'static str> }
pub fn format_maps(regions: &[MapsRegion]) -> Vec<u8>;       // сортирует и сливает
```

Идентичность pid-каталогов и их динамических детей (срезы 4–6) — тоже чистые функции
этого модуля (проверяются `procfs_pid.rs`, `procfs_fdinfo_limits.rs`, `procfs_task.rs`):

```rust
pub fn pid_dir_ino(pid: u64) -> u64;
pub fn pid_file_ino(pid: u64, slot: u64) -> u64;   // slot 1..7: cmdline..limits
pub fn pid_fd_ino(pid: u64, fd: u32) -> u64;       // pid_dir_ino + 0x100 + fd
pub fn pid_fdinfo_ino(pid: u64, fd: u32) -> u64;   // pid_dir_ino + 0x1000 + fd
pub fn pid_task_dir_ino(pid: u64) -> u64;          // pid_dir_ino + 0x30 (срез 6)
pub fn parse_pid_component(name: &str) -> Option<u64>;  // тот же парсер для tid
```

`/proc/<tgid>/task/<tid>` намеренно **не** имеет своей inode-функции: узел треда — это
`pid_dir_ino(tid)`, то есть тот же inode, что у `/proc/<tid>` (§13.3).

### 7.2 Свойства (реализовано; нумерация `p51..` из первоначального плана не использовалась)

Первоначальный план резервировал номера `p51`–`p55` под procfs. Пока срезы 3–5 писались,
эти номера ушли под другие свойства (сейчас `p51`–`p55` — OpenPGP-верификация, `p56` —
креды), поэтому procfs-свойства живут отдельными именованными файлами. Что где проверяется:

| Файл | Что проверяет |
|---|---|
| `properties/procfs_meminfo.rs` | каждая строка матчится `^[A-Za-z_0-9]+:[ ]+[0-9]+ kB$`; присутствуют ровно обязательные ключи в контрактном порядке, каждый один раз; `MemTotal ≥ MemFree ≥ 0`; `MemAvailable == MemFree`; `SwapTotal == SwapFree == 0`; в выводе есть подстроки `"MemTotal:"`, `"MemAvailable:"`, `"MemFree:"`, `"Buffers:"`, `"Cached:"` (контракт libuv `strstr`); `len ≤ 4096` |
| `properties/procfs_cpuinfo.rs` | для случайного набора CPUID-слов: ровно один блок на CPU, блок кончается `\n\n`; первая строка каждого блока ровно `processor\t: {i}\n`; есть литерал `model name\t: `; `flags` — **точное равенство** «таблица ∩ биты» (для всех нулевых слов список имён пуст — `flags\t\t: \n`, ни одного выдуманного имени); `model name` не пуст; `cpu MHz`/`cache size`/`bogomips` присутствуют ⇔ соответствуют `Some`; `bugs\t\t:` присутствует; ключи не дублируются |
| `properties/procfs_status.rs` | `status`: каждая обязательная строка ровно один раз, `Pid`/`Tgid`/`PPid` равны входу, `SigPnd`/`SigBlk`/`SigIgn`/`SigCgt` — ровно 16 строчных hex, `Name` = `task_name` и ≤ 15 байт, `VmSize ≥ VmRSS`, нет NUL, каждая строка кончается `\n` |
| `properties/procfs_cmdline.rs` | `format_cmdline(a)` == конкатенация `a[i] + \0`; расщепление по NUL (без последнего пустого) байт-в-байт возвращает `a`; пустой argv → пустой вывод; при лимите отбрасываются только целые аргументы, вывод кончается NUL, `len ≤ cap`; аргументы с невалидным UTF-8 и с внутренними `\n` проходят без изменений |
| `properties/procfs_maps.rs` | maps: результат парсится regex'ом `^[0-9a-f]{8,16}-[0-9a-f]{8,16} [r-][w-][x-]p [0-9a-f]{8} [0-9a-f]{2}:[0-9a-f]{2} [0-9]+( \S.*)?$`, отсортирован, `start<end`, не пересекается, ни одного `0x`, пустой путь ⇒ нет хвостового пробела; срез 7: dev/ino/offset/path file-backed-строки возвращаются байт-в-байт, `dev_bytes(0x0800)==(8,0)`, анонимная строка ровно `… 00:00 0` без хвостового пробела |
| `properties/procfs_misc.rs` | таблица путей/inode'ов (`proc_entry` для всех имён из контракта → `Some`, для `"1"`, `"self/fd"`, `"cpuinfo/x"`, `""`, `"devices"` → `None`; все inode'ы различны, bit 63 = 0, `> 0x540000`); `guest_path_keeps_root`: `true` ⇔ первый компонент ∈ {mnt,dev,proc,sys,tmp}, и `/proc/...` **всегда** true; `format_version` — ровно одна строка `pagh {version} (x86_64) #1 SMP\n` без `Linux version`; `format_filesystems` — `nodev\t<name>`/`\t<name>`, `FILESYSTEMS` == ровно `proc/ramfs/ext2`; `format_loadavg` — три поля в сотых долях плюс `runnable/total`/`last_pid`, нулевой случай `0.00 0.00 0.00 0/0 0`; sys-файлы — ровно `Pagh\n`, `<version>\n`, `pagh\n`, имена/порядок `PROC_SYS_FILES` |
| `properties/procfs_stat.rs` | `/proc/stat`: 10 числовых колонок на `cpu`/`cpu0`, `ctxt`/`btime`/`processes`/`procs_running`/`procs_blocked`, монотонность user/system/idle-аккаунтинга |
| `properties/procfs_pid.rs` | per-pid `cmdline`/`stat`/`status`/`maps` рендер из `PidStatInputs` (pid/tgid/ppid/state, нумерация `statm`-страниц, `[stack]`/`[heap]` в maps) |
| `properties/procfs_fdinfo_limits.rs` | точный порядок/формат четырёх строк fdinfo, octal `flags`, round-trip pos/flags/mnt_id/ino, точный заголовок и ширина колонок limits, `unlimited` ⇔ `RLIM_INFINITY`, таблица 16 имён и непересечение inode'ов fd/fdinfo |
| `properties/procfs_task.rs` | срез 6: inode `/proc/<pid>/task` уникален внутри страйда pid (не совпадает с `pid_dir_ino`, слотами 1..7, `fd`/`fdinfo`-каталогами и всеми динамическими `fd/<n>`/`fdinfo/<n>` при fd ≤ 1023); bit 63 = 0, значение стабильно для пути и различается у разных pid; `PROC_PID_TASK_DIR_OFFSET == 0x30`; десятичный tid разбирается тем же `parse_pid_component`, что и pid |

Регистрация — в `host-tests/src/lib.rs` (`#[path]`-include `procfs_format` + модули в
`properties`). `procfs_format` ссылается на `super::signal_frame` (для `sig_masks`) —
ровно как `io.rs` на `super::errno`; в host-tests `signal_frame` объявлен на crate root
(`P42`).

### 7.3 Что host-tests принципиально не покрывают

`VfsNode`/`Arc<dyn Trait>` в host-крейте не компилируется (`fd_alloc.rs` включён именно
поэтому — см. комментарий `host-tests/src/lib.rs:158-164`). Поэтому поведение дерева
(`lookup`/`readdir`/ENOENT/снимок), `newfstatat`-флаги, `getdents64.d_ino` и следование по
ссылке проверяются только в-QEMU (§8.2) и E2E (§8.3).

---

## 8. Верификация (критерии приёмки реализации)

### 8.1 Обязательные гейты репозитория (все зелёные, `AGENTS.md`)
```
cargo build
python3 tools/build.py build --release
cargo fmt --all -- --check
python3 tools/check_safety.py
python3 tools/host_tests.py          # + 6 новых property-наборов
```

### 8.2 In-QEMU selftest (`src/test/procfs_tests.rs`)
Новые недеструктивные рутины (`all_tests()` в `src/test.rs`, никаких мутаций
`COMPAT_STATES`/PMM/IF/VFS и никаких spawn'ов):

- `lookup_path("/proc")` → каталог; имена `readdir()` (фиксированный порядок) ==
  `{self, sys, cpuinfo, meminfo, uptime, stat, version, filesystems, loadavg, mounts}`
  (последний добавлен в 2.12.0);
- `/proc/cpuinfo`: непусто, первая строка `processor\t: 0`, есть `vendor_id\t: ` и
  `model name\t: `, файл кончается `\n\n`;
- `/proc/meminfo`: каждая строка парсится, `MemTotal ≥ MemFree > 0`,
  `MemTotal * 1024 == pmm::total_frames() * 4096`,
  `MemFree * 1024 == pmm::free_frames() * 4096`;
- `/proc/uptime`: формат `\d+\.\d{2} \d+\.\d{2}\n`; значение в пределах
  `[ticks/TICK_HZ - 1, ticks/TICK_HZ + 1]`;
- `read(offset=0, 8 KiB)` на `/proc/meminfo` возвращает полный снимок, повторный `read`
  с `offset == size` → `Ok(0)`, `read` с `offset > size` → `Ok(0)`;
- `/proc/version`: одна строка, начинается `pagh `, содержит
  `env!("CARGO_PKG_VERSION")`, кончается ` (x86_64) #1 SMP\n`;
- `/proc/filesystems`: ровно три строки `nodev\tproc`, `nodev\tramfs`, `\text2`;
- `/proc/loadavg`: пять полей, у первых трёх целая часть и ровно два десятичных знака
  (средние реальные с 2.13.0, но формат не зависит от их значения), `runnable/total` с
  `runnable ≥ 1` и `total ≥ runnable`, `last_pid > 0` и `≥ current_pid()`;
- `/proc/sys` и `/proc/sys/kernel` — каталоги с ожидаемым `readdir`;
  `ostype`/`osrelease`/`hostname` равны `Pagh\n` / `<version>\n` / `pagh\n`;
- `lookup_path("/proc/1")`, `"/proc/devices"`,
  `"/proc/version/child"`, `"/proc/sys/kernel/nonexistent"`,
  `"/proc/cpuinfo/child"` → `Err(VfsError::NotFound)`;
- `lookup_path("/proc/self")` → `Err(NotFound)` **в контексте boot-thread** (нет compat
  состояния — §5.5), и это утверждение фиксирует контракт;
- срез 7 — рутина `procfs::maps file identity`: синтетический `CompatState` с
  `image_ino` и file-backed `mmap`; строка образа печатает `08:00 <ino> /mnt/lxselftest`,
  строка mmap — `08:00 <ino> <offset> /mnt/lxselftest.data`, анонимная — `00:00 0`, у
  `[stack]` нет выдуманного file identity, каждая строка имеет Linux-форму;
- срез 6 — рутина `procfs::per-thread task directories`: на синтетической группе
  тредов в реестре (`src/test/procfs_tests.rs::task_tree`, тот же инструмент, что у
  fdinfo/limits) `/proc/<pid>/task` отдаёт ровно живые треды по возрастанию; каждый
  `task/<tid>` — тот же inode, что `/proc/<tid>`; `stat`/`status` каждого треда несут
  собственные `Pid`/`SigPnd`, а `Tgid`/`Threads` — значения группы; `cmdline`
  наследуется; `/proc/<tid>/task` не-лидера показывает всю группу;
  `/proc/<pid>/task/<чужой>/<мёртвый>/notanumber` → `ENOENT`; `/proc/self/task` без
  `CompatState` → `ENOENT`. Реестр восстанавливается в конце рутины.
- Вердикт рутина виден как `RUN`/`ok` + `SELFTEST SUMMARY: N routines, 0 failed checks`
  (сводка печатается `test::run_all`), то есть проверяется штатным
  `python3 tools/e2e.py selftest`.

### 8.3 E2E из гостя (`tools/e2e.py shell`)
`--expect` — это regex, ищется по всему логу (`re.search`), поэтому без `^`/`$`-анкоров:
- `python3 tools/e2e.py shell --cmd 'cat /proc/meminfo' --expect 'MemTotal:' --expect 'MemAvailable:'`
- `--cmd 'cat /proc/uptime' --expect '[0-9]+\.[0-9]{2} [0-9]+\.[0-9]{2}'`
- `--cmd 'cat /proc/cpuinfo' --expect 'model name'`
- `--cmd 'ls /proc' --expect 'cpuinfo'` (+ `self`)
- `/proc/self/*` проверяется **только из Linux-процесса** (shell не имеет compat-состояния,
  §5.5): установленный `busybox-static` из локального зеркала (`/mnt/bin/busybox`,
  `src/selftest_lx.rs:359-386`):
  `--cmd 'lxrun /mnt/bin/busybox cat /proc/self/cmdline' --expect 'busybox'`,
  `… /proc/self/status' --expect 'Pid:'`, `… /proc/self/maps' --expect '[stack]'`,
  `--cmd 'lxrun /mnt/bin/busybox ls -l /proc/self' --expect 'exe'`.
- срез 6 (треды): `/proc/self/task` читается **только из Linux-процесса** (та же причина,
  §5.5): `--cmd 'lxrun /mnt/bin/busybox ls /proc/self/task' --expect '<pid>'`
  (busybox — однопоточный, поэтому листинг содержит его собственный tid, и это
  положительный контроль: каталог существует и непуст). Реальный тред-клон
  проверяется in-QEMU рутиной `selftest` (§8.2) и `lx_selftest`-сценариями
  `thread_task_dir`/`thread_exit_task` (реальный `clone(CLONE_THREAD)` из гостевого ELF
  и реальный выход треда, §13.6).
- срез 7 (maps): `--cmd 'lxrun /mnt/lxm ...'` не нужен — `lx_selftest`-фикстура сама
  читает `/proc/self/maps` (это и есть live `cat /proc/self/maps` из гостя) и пишет
  копию на `/mnt/lxm.out`; serial: `LXSELFTEST maps_metadata PASS`, а
  `--extra-wait 'LXSELFTEST maps_metadata PASS'` делает маркер обязательным для E2E
  (`tools/e2e.py local-mirror`).

### 8.4 Обязательные обновления документации
`src/vfs/README.md`, `README.md`, `LINUX-USERLAND.md` — см. §6.7 (по `AGENTS.md`
устаревшая документация = баг). Версия: срез — новая user-visible возможность ⇒
**MINOR bump** (`Cargo.toml` + `Cargo.lock` в том же коммите, `2.4.2 → 2.5.0`;
`AGENTS.md` в разделе Versioning всё ещё называет «Current 2.3.0» — это устаревшая строка,
источник истины — `Cargo.toml`).

---

## 9. Осознанные отклонения от Linux (все — задокументировать в коде)

| # | Отклонение | Причина / допустимость |
|---|---|---|
| 1 | `st_size` файлов procfs = длина содержимого, а не 0 | Иначе `sys_read` (`plan_read`) отдаёт мгновенный EOF; все потребители читают до `Ok(0)` |
| 2 | Содержимое фиксируется на `open()`, а не генерируется на каждый `read()` | Гарантирует согласованность `size()`/`read()` и привязку к процессу-открывателю; долго живущий fd `/proc/uptime` вернёт устаревшее значение |
| 3 | `MemAvailable = MemFree`, `Buffers/Cached/…= 0` | Кэша и reclaim в ядре нет — это правда, а не заглушка |
| 4 | `/proc/uptime` второе поле = `0.00` | Учёта idle нет; потребители читают первое поле |
| 5 | `VmPeak == VmSize`, `VmHWM == VmRSS`, RSS без residency-учёта | Постраничного учёта нет; врут оба варианта, но этот — минимально |
| 6 | `cat /proc/self/exe` из kernel-shell печатает пусто | Kernel-side `cat` не следует ссылкам; syscall-путь (`open`) следует (§5.4) |
| 7 | `[heap]`/`[stack]`/анонимные `mmap` — `00:00 0` без пути; `[stack]` — весь регион, а не использованная часть; ld.so-сегменты (RELRO и т.п.) не показываются | Backing-файла у этих регионов нет, residency и VMA-списка ядро не ведёт. **Срез 7 (§14.2) сузил отклонение:** образ, интерпретатор и file-backed `mmap` печатают настоящие `08:00`/`st_ino`/offset/pathname |
| 8 | Относительный `proc/...` из cwd `/mnt` не виден; `readlink("/proc/self")` → `EINVAL`; `exe_path` с префиксом `/mnt` | Следствие chroot-маппинга и отсутствия общего следования по ссылкам; абсолютные пути покрывают всех потребителей |
| 9 | Покомпонентный предикат исключений (`/process` теперь маппится в `/mnt/process`) | Исправление латентного дефекта префиксного сравнения |
| 10 | `open("/proc/cpuinfo/x")` → `ENOENT`, а не `ENOTDIR` | Дефолтный `lookup` трейта; `ENOTDIR` потребует отдельной проверки в `lookup_path` |
| 11 | Права procfs = дефолты слоя (0700/0755), а не 0555/0444 | `stat_mode_for` не имеет per-node режима; `access(2)` режим не проверяет |
| 12 | Нет записей `.`/`..` в `getdents64` | Общее свойство VFS этого ядра, не специфика procfs |
| 13 | Цикл/лишние ссылки → `ELOOP` | Общий follow-резолвер: `Errno::ELOOP = 40` и `SYMLOOP_MAX = 40`; procfs его переиспользует |
| 14 | `/proc/1` для живого pid → файл; `/proc/999999` → `ENOENT` | Срез 4: pid-keyed дерево есть |
| 15 | `/proc/loadavg` первые три поля всегда `0.00` | Учёта загрузки нет; libuv `uv_loadavg` падает обратно на `sysinfo(2)` (`loads = [0;3]`), выдумывать средние запрещено. `runnable/total` и `last_pid` — реальные (§4.11) |
| 16 | `/proc/version` — `pagh <version> (x86_64) #1 SMP`, а не Linux-строка | Ядро не Linux: реальная версия крейта вместо поддельного релиза. `#1 SMP` — фиксированный build-тег формы, не заявление о SMP (машина однопроцессорная) |
| 17 | `/proc/sys/kernel/*` — read-only константы, `hostname` не настраивается | Нет sysctl-реестра, `sethostname(2)` и hostname-переменной; `hostname` повторяет `uname(2).nodename`, `ostype` — собственное имя `Pagh`. Любое другое имя — `ENOENT` (§5.6) |

---

## 10. Совмещение с issue #18 (ext2 symlink/hardlink) и открытые вопросы

1. **Общий трейт.** `VfsNode::is_symlink()`/`read_link()` (§6.1) — тот же примитив, который
   нужен #18 для симлинков ext2; имена взяты из `EXT2-LINKS.md` (§1.2), чтобы не появилось
   двух названий одного механизма. Методы добавлены с форвардом
   в `MountNode`; потребители используют их без изменений. Follow-семантика, бюджет
   переходов и `ELOOP` — по `EXT2-LINKS.md` §4.1/§4.6; procfs их только переиспользует
   (§5.4).
2. **`readlink`-тип возврата.** `Option<String>` (не `Vec<u8>`) выбран потому, что все
   пути в этом ядре уже `String` (`read_user_cstr`, `resolve_path`); ext2-тайргеты
   читаются из inode-байтов, но и там путь нормализуется в `String`.
3. **Порядок мержа.** Если #18 сядет первым и тронет `sys_readlink`/`newfstatat`/
   `open_path` иначе, чем §5.2/5.4, приоритет у этого контракта для `/proc`-путей;
   расхождение — предмет ревью, а не «кто первый».
4. **Открытый вопрос (не блокирует срез):** захват `(dev, ino)` для строк maps.
   Решение по умолчанию — `00:00 0`; если реализация может дёшево получить узел образа,
   лучше печатать `08:00 {ino}`.
5. **Открытый вопрос:** `cpu MHz` при отсутствии CPUID.16h. Решение — не печатать строку
   (не выдумывать частоту). Если позже появится калибровка по TSC/LAPIC — печатать
   измеренное значение и добавить его в E2E.

## 11. Definition of Done для реализации

1. Все узлы §2.1 (срезы 1–5) существуют и ведут себя по §3–§5/§12; неизвестные пути → `ENOENT` (§5.6).
2. `VfsNode::{is_symlink, read_link}` (+ форвард в `MountNode`), follow-резолвер
   (§5.4), `FdTable::capacity`, `LoadSegment`,
   `CompatState::{cmdline,image_segments,interp_path}`, `cpuid::read`,
   `procfs_format::*` — на месте.
3. 6 новых property-наборов (p51–p55 + `procfs_misc`) + расширение p32 зелёные в
   `python3 tools/host_tests.py`; все шесть гейтов `AGENTS.md` зелёные.
4. Новый selftest-рутин (§8.2) даёт 0 failed checks в `python3 tools/e2e.py selftest`;
   E2E-команды §8.3 проходят (включая `/proc/self/*` через busybox).
5. Обновлены `src/vfs/README.md`, `README.md`, `AGENTS.md` (текущая версия и история),
   `docs/procfs.md`; MINOR-бамп версии вместе с `Cargo.lock`.
6. Каждое отклонение §9 имеет комментарий в коде рядом с местом отклонения.
7. Срез 6 (§13): `/proc/<pid>/task/` и `/proc/self/task/` листают живые треды группы,
   `task/<tid>` — тот же VFS-объект, что `/proc/<tid>`; `stat`/`status`/`cmdline`
   доступны per-thread; ENOENT/ENOTDIR-матрица §13.4 покрыта in-QEMU рутиной §13.6;
   `properties/procfs_task.rs` и контракт обновлены.
8. Срез 7 (§14): file-backed-строки `/proc/<pid>/maps` несут реальные
   `maj:min`/`ino`/`offset`/`pathname` (образ, интерпретатор, file-backed `mmap`),
   анонимные/`[heap]`/`[stack]` остаются `00:00 0`; поведение покрыто host-свойством,
   in-QEMU рутиной и live-фикстурой; DEVIATION-7 в §9 и §4.6 приведена в соответствие.
---

## 12. Срез 5 (2.16.0 batch): fdinfo и limits

Реализовано в unreleased-пакете 2.16.0 (версия в `Cargo.toml` уже поднята; отдельного
MINOR-бампа срез не несёт). Контракт путей:

```
/proc/<pid>/fdinfo/<n>      обычный файл, n — открытый fd целевого процесса
/proc/self/fdinfo/<n>       то же для вызывающего процесса
/proc/<pid>/limits          обычный файл, 16 строк rlimit
/proc/self/limits           то же для вызывающего процесса
```

### 12.1 `/proc/<pid>/fdinfo`

- `fdinfo` — **каталог** (`ProcDir`, `DirKind::FdInfoDir(pid)`) под `fd` в
  `/proc/<pid>` и `/proc/self`; `readdir` отдаёт по одной записи на каждый реально
  открытый fd (числовое имя, порядок возрастания fd), `lookup` разбирает десятичный
  `u32`, затем проверяет, что pid жив (`compat_exists`) **и** fd открыт
  (`FdTable::get`). Поэтому закрытый fd и мёртвый pid — `ENOENT`, без wildcard.
- Файл — `ProcFile` с `ProcKind::FdInfo`, `pid` цели и `fd`; имя — decimal `fd`,
  inode — `pid_fdinfo_ino(pid, fd)` (отдельный диапазон от symlink'ов `fd/<n>`).
- Поля рендерит `procfs_format::format_fdinfo` (чистый, host-тестируемый), строго в
  порядке Linux `fs/proc/fd.c`:

```
pos:	<f_pos>
flags:	0<octal f_flags>
mnt_id:	<mnt_id>
ino:	<inode>
```

  * `pos` — реальный offset: `OpenObject::File.offset`; для `Dir` — курсор
    `getdents64` (`OpenObject::Dir.index`, который `lseek(SEEK_SET)` и меняет);
    у stdio/pipe/socket/event/timer/signalfd/epoll позиции нет — `0`.
  * `flags` — реальные `f_flags` дескриптора, записанные в `FdTable` при создании
    (`alloc_with_flags`) и обновляемые `F_SETFL`/`FIONBIO`; `O_CLOEXEC` добавляется
    из отдельного `FD_CLOEXEC`-множества. Формат Linux — `0%o` (ведущий ноль;
    `O_RDONLY` → `00`, `O_RDWR` → `02`).
  * `mnt_id` — 1-based индекс точки монтирования в отсортированном
    `vfs::mount_snapshot()` — той же таблице и в том же порядке, что у
    `/proc/*/mountinfo`; для файла под `/proc` это id строки `/proc`. Объекты без
    VFS-монтирования (stdio, pipe, socket, eventfd/timerfd/signalfd/epoll, memfd)
    дают `0` — документированный sentinel «нет mount», а не выдуманный id.
  * `ino` — `io_sys::node_ino`: реальный `fs_ino()` VFS-узла, а для синтетических
    узлов — тот же FNV-fallback, что у `stat`/`getdents64` (то есть `fdinfo.ino`
    совпадает с `stat`-идентичностью). У объектов без VFS-узла — `0`.
- Снимок делается **под** `COMPAT_STATES` (клонируются offset/flags/path/`Arc` узла),
  форматирование — после снятия реестрового спинлока; `mount_snapshot()` берётся вне
  него (AGENTS.md invariant 4).
- `pos/flags` читаются с живого дескриптора; `mnt_id/ino` — с его VFS-узла. Никаких
  констант «на все fd»: один и тот же рендерер для `self` и `<pid>` получает только
  цель.

### 12.2 `/proc/<pid>/limits`

- `limits` — обычный файл в `PROC_PID_FILES` (slot 7) и `PROC_SELF_FILES` (inode
  `PROC_INO_BASE+22`); `/proc/self/limits` и `/proc/<pid>/limits` различаются только
  pid-ом цели.
- `procfs_format::format_limits` печатает Linux-заголовок **байт-в-байт**, включая
  пять пробелов после `Units`:

```
Limit                     Soft Limit           Hard Limit           Units
```

  Строки — `%-25s %-20s %-20s %-10s\n`; у `Max nice priority`/`Max realtime priority`
  единицы отсутствуют, и строка кончается одним разделительным пробелом (как в
  `fs/proc/base.c::proc_pid_limits`).
- Ровно 16 строк в порядке Linux `RLIMIT_*` (0..15): cpu, fsize, data, stack, core,
  rss, nproc, nofile, memlock, as, locks, sigpending, msgqueue, nice, rtprio, rttime.
- Значения — **реальные** `(soft, hard)` цели: override из `CompatState.rlimits`
  (`prlimit64`/`setrlimit`), иначе `misc::default_rlimit(resource)` — то же, что
  вернёт `getrlimit(2)` этой цели. `RLIM_INFINITY` печатается как `unlimited`;
  не смоделированные ресурсы наследуют `(∞, ∞)` и потому честно `unlimited`.
  Моделируемые значения: `RLIMIT_STACK` soft = 8 MiB, hard = unlimited;
  `RLIMIT_NOFILE` = 1024/1024 (`io_sys::NOFILE_MAX`).

### 12.3 Inode-идентичность среза 5

`PROC_PID_INO_STRIDE` поднят до `0x1_0000`, чтобы динамические fd-диапазоны не
пересекались с inode'ами соседних pid:

- `pid_dir_ino(pid) + 0x10` — каталог `fd` (раньше `+5` пересекался со слотом
  `cgroup` — исправлено в этом же срезе);
- `pid_dir_ino(pid) + 0x11` — каталог `fdinfo`;
- `pid_dir_ino(pid) + 0x100 + fd` — symlink `fd/<n>` (`pid_fd_ino`);
- `pid_dir_ino(pid) + 0x1000 + fd` — файл `fdinfo/<n>` (`pid_fdinfo_ino`);
- `+slot 1..7` — статические файлы pid-каталога (limits = 7);
- `pid_dir_ino(pid) + 0x30` — каталог `task` (`pid_task_dir_ino`, срез 6; §13.3).

### 12.4 Тесты среза 5

- host-tests: `properties/procfs_fdinfo_limits.rs` — точный порядок/формат четырёх
  строк fdinfo, octal `flags`, round-trip pos/flags/mnt_id/ino, точный заголовок и
  ширина колонок limits, `unlimited` ⇔ `RLIM_INFINITY`, таблица 16 имён и
  непересечение inode'ов fd/fdinfo.
- in-QEMU: `src/test/procfs_tests.rs::fdinfo_and_limits` — синтетический
  `CompatState` с реальным `OpenObject::File` на `/proc/meminfo`: `pos=123`,
  `flags=O_RDONLY|O_CLOEXEC`, `mnt_id` строки `/proc`, `ino` узла; закрытый fd и
  мёртвый pid → `ENOENT`; limits с override `(123,456)` и `(7 MiB, unlimited)` плюс
  `unlimited` для остальных; `/proc/self/{fdinfo,limits}`. Состояние реестра
  сохраняется/восстанавливается.
- E2E: `python3 tools/e2e.py selftest` прогоняет этот рутин в госте.

### 12.5 Осознанные отклонения среза 5

| # | Отклонение | Причина / допустимость |
|---|---|---|
| 18 | `mnt_id`/`ino` = 0 для stdio/pipe/socket/event-объектов и memfd | У этих объектов нет VFS-монтирования/узла; 0 — уже принятый в VFS sentinel «нет идентичности» (`fs_ino() == 0`), выдумывать id запрещено |
| 19 | `pos` каталога — индекс `getdents64`, а не байтовый `f_pos` Linux | В ядре нет байтового курсора каталога; `index` — реальное состояние, которое меняет `lseek(SEEK_SET)` |
| 20 | `flags` — сохранённые `open(2)`/`fcntl` флаги, а не полный Linux `file->f_flags` (нет `O_LARGEFILE`, `FMODE_*`) | В ядре нет этих понятий; печатается реально записанное значение, включая `O_CLOEXEC`, а не константа |
| 21 | `fdinfo` существует только для открытых fd; для закрытого — `ENOENT` | Так же, как ядро удаляет запись `/proc/<pid>/fdinfo/<n>` при `close`; это и есть динамический lookup |

---

## 13. Срез 6 (2.19.0): per-thread view `/proc/<pid>/task/<tid>/*`

**Мотивация.** В pagh есть настоящие треды: `clone(CLONE_VM|CLONE_THREAD)` создаёт
задачу планировщика и регистрирует её в `COMPAT_STATES` (pid = tid, `CompatState.tgid` =
pid процесса), `clone_current_compat` клонирует состояние группы. До этого среза треды
были видны только как отдельные верхнеуровневые `/proc/<tid>`, а Linux-совместимого
per-process перечисления (`ps -L`, `top -H`, gdb, Go runtime) не было. Срез добавляет
ровно два каталога и **ноль новых форматов файлов**: каталог треда — это существующий
pid-каталог (алиас), поэтому `stat`/`status`/`cmdline` (и `maps`, `limits`, `fd`,
`fdinfo`) получаются из уже реализованных рендереров.

### 13.1 Пути и дерево

```
/proc/<pid>/task/            каталог; readdir → по каталогу на каждый живой тред
                             группы pid, по возрастанию tid (снапшот COMPAT_STATES)
/proc/<pid>/task/<tid>/      каталог треда == /proc/<tid> (тот же VFS-объект/inode)
/proc/self/task/             то же для группы вызывающего
/proc/self/task/<tid>/       то же для треда своей группы
```

`task` — **последний** элемент `readdir` каталога `/proc/<pid>` и `/proc/self`
(§5.3). Все файлы под `task/<tid>/` — ровно файлы pid-каталога (§2.1):
`cmdline, stat, status, maps, cgroup, mountinfo, limits, fd, fdinfo, task`. Отдельного
набора «из трёх файлов» нет — он был бы несовместим с Linux-идентичностью «один тред =
один inode».

### 13.2 Что такое «треды процесса» в модели pagh

- Тред = живая запись `COMPAT_STATES`, у которой `CompatState.tgid` равен pid процесса.
  Лидер группы — запись с `pid == tgid`; остальные — треды, созданные
  `clone(CLONE_VM|CLONE_THREAD)` (`src/arch/x86_64/linux/process_sys.rs::sys_clone` →
  `compat::clone_current_compat`).
- Список берётся из реестра одним снапшотом: `compat::thread_group_pids(tgid)`
  (`src/task/compat.rs`), `BTreeMap` ⇒ ascending, без дублей. Это ровно то же
  множество, из которого `/proc/<pid>/status` считает `Threads` (§4.5): `Threads`
  == число записей `thread_group_pids(tgid)`, и оба места обязаны меняться вместе.
- `/proc/<pid>/task` резолвится **для любого живого pid**, включая не-лидера: узел
  `DirKind::TaskDir` хранит `tgid` цели, поэтому `/proc/<tid>/task` показывает всю
  группу, а не пустой каталог (Linux ведёт себя так же).
- `/proc/self/task` резолвится только при наличии `CompatState` у читателя (§5.5) и
  берёт `tgid` из него (`compat::current_tgid()`).

### 13.3 Идентичность и inode

- `/proc/<pid>/task` — `pid_task_dir_ino(pid) = pid_dir_ino(pid) + 0x30`; не пересекается
  со слотами 1..7, `fd` (`+0x10`), `fdinfo` (`+0x11`) и динамическими
  `+0x100+fd`/`+0x1000+fd` (§12.3). Property — `properties/procfs_task.rs`.
- `/proc/<tgid>/task/<tid>` **не** имеет своей inode-функции: `lookup` возвращает
  `pid_dir(tid)`, у которого `fs_ino() == pid_dir_ino(tid)` — inode `/proc/<tid>`.
  Так `stat` и `getdents64.d_ino` двух путей к одному треду совпадают, как в Linux.
  Следствие: содержимое `task/<tid>/` — все файлы pid-каталога, включая вложенный
  `task` (у треда та же группа).

### 13.4 Поведение syscall-поверхности (ENOENT/ENOTDIR)

| Операция | Результат |
|---|---|
| `open("/proc/<pid>/task")` | каталог-fd; мёртвый/незарегистрированный pid → `ENOENT` |
| `open("/proc/self/task")` | каталог-fd; без `CompatState` у читателя → `ENOENT` |
| `getdents64` на `task` | по одной записи на живой тред; `d_type = DT_DIR` (4), `d_ino = pid_dir_ino(tid)` |
| `open("/proc/<pid>/task/<tid>")` | каталог-fd, если `tid` жив И `tgid(tid) == группа`; иначе `ENOENT` |
| `open("/proc/<pid>/task/notanumber")` | `ENOENT` (тот же парсер `parse_pid_component`, что у pid) |
| `open("/proc/<pid>/task/<tid>/nosuchfile")` | `ENOENT` (дефолт `lookup`; `ENOTDIR` не вводится — DEVIATION-10) |
| `open("/proc/<pid>/task/<tid>")`, где `tid` — тред ЧУЖОЙ группы | `ENOENT` (проверяется членство, а не только существование pid) |
| `open("/proc/<dead>/task")` | `ENOENT` |
| `write(2)` в любой файл под `task` | `EACCES` (общий procfs-путь, §6.3) |

Правила «пустой успех» нет: неизвестное имя — всегда `ENOENT` (§5.6). Новых записей в
`/proc` верхнего уровня срез не добавляет (numeric там — живые pid, как и было).

### 13.5 Содержимое файлов треда

Каталог треда — алиас pid-каталога, поэтому форматы — §4.x без изменений; семантика
полей per-thread там, где Linux её per-thread:

| Файл | Семантика для `task/<tid>/` |
|---|---|
| `stat` | строка 52 полей ровно как `/proc/<pid>/stat` (§4.5), но `Pid` = `tid`, `comm` — из образа треда, `state` — состояние ЭТОЙ задачи (`R`/`T`, `scheduler::is_stopped(tid)`), `ppid` — записанный родитель треда, `num_threads` (поле 20) — размер группы, `vsize`/`rss`/`start_brk` — из общего адресного пространства группы |
| `status` | `Tgid` = pid группы, `Pid` = `tid`, `Threads` = размер группы; `SigPnd`/`SigBlk`/`SigIgn`/`SigCgt`/`FDSize` — из `CompatState` ИМЕННО ЭТОГО треда (у тредов свои pending/blocked маски; disposition-таблица общая через `Arc`); `Vm*` — общие для группы (общий `VmRegionSet`) |
| `cmdline` | argv-снимок, унаследованный тредом при `clone` (§4.4, байт-в-байт). Обычно совпадает с cmdline процесса; при `execve` из одного треда обновляется только его запись — pagh не переписывает состояния остальных тредов (предсуществующее ограничение модели, #24) |
| `maps`, `cgroup`, `mountinfo` | как у pid-каталога: `maps` — общее адресное пространство группы; `cgroup`/`mountinfo` — те же константы/таблица |
| `limits`, `fd`, `fdinfo/<n>` | снимок `FdTable`/rlimit-таблицы треда; см. #22 |
| `task` | вложенный per-thread view — та же группа |

### 13.6 Тесты

- host-tests: `properties/procfs_task.rs` (§7.2) — inode-идентичность `task`-каталога.
- in-QEMU, штатный `selftest` (`src/test/procfs_tests.rs::task_tree`): синтетическая
  группа лидер+2 треда в реестре (реестр — модель тредов); проверяются листинг,
  алиас-inode, per-thread `stat`/`status`/`SigPnd`, `cmdline`, `/proc/self/task`,
  non-leader `/proc/<tid>/task`, ENOENT-матрица; состояние реестра восстанавливается.
- in-QEMU с РЕАЛЬНЫМ клоном (`lx_selftest`, `src/selftest_lx.rs::check_thread_task_dir`):
  гостевой статический ELF собирается самим тестом (как `build_linux_test_elf`), делает
  `clone(CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND|CLONE_THREAD|CLONE_SYSVSEM|SIGCHLD)`
  с собственным стеком; оба треда крутятся в user-loop, харнесс ждёт появления второго
  треда в `/proc/<pid>/task`, читает `stat`/`status` каждого, затем завершает группу
  реальным `SIGKILL`-путём. Это доказательство, что фича видит реальные треды, а не
  только записи реестра.
- in-QEMU, живучесть (`lx_selftest`, `check_thread_exit_task_dir`): второй гостевой
  фикстур клонирует тред, который ~2 с крутит неблокирующий `clock_gettime(CLOCK_MONOTONIC)`
  (маркеры `A`/`C`/`B` на serial) и затем делает `exit(60)` — этот syscall завершает
  ТОЛЬКО этот тред (R7.2). Харнесс сначала видит в `/proc/<pid>/task` две записи, затем
  требует ровно одну (лидер) при живом процессе, `ENOENT` на исчезнувший tid и
  `Threads: 1` в `/proc/<pid>/status`, и лишь потом убивает лидера. Это фиксирует
  «каталог перечисляет ЖИВЫЕ треды», а не одноразовый снимок группы. (Родитель в этом
  фикстуре игнорирует `SIGCHLD`: выход треда в pagh уведомляет создателя сигналом,
  чего Linux для тредов не делает; см. 13.6-примечание и отклонение #23.)
- E2E: `python3 tools/e2e.py selftest` (штатный `selftest` — проверяет рутину
  `src/test.rs`) и `python3 tools/e2e.py local-mirror` (собирает с `lx_selftest`,
  запускает boot-харнесс `run_post_net_checks`; оба реальных клона видны на serial как
  `LXSELFTEST thread_task_dir PASS` и `LXSELFTEST thread_exit_task PASS`, а
  `--extra-wait` для каждого из них делает маркер обязательным для вердикта E2E).

### 13.7 Осознанные отклонения среза 6

| # | Отклонение | Причина / допустимость |
|---|---|---|
| 22 | `fd`/`fdinfo`/`limits` под `task/<tid>` отражают `CompatState` ИМЕННО ЭТОГО треда: `clone_current_compat` клонирует таблицу fd и rlimit на момент клона, тогда как Linux держит их общими для процесса | Предсуществующая модель клонирования pagh (`CompatState: Clone`); срез 6 её не меняет, а делает наблюдаемой. Совпадает с тем, что `/proc/<tid>` показывал и раньше. Исправить = перевести fd/rlimit на общий `Arc` — отдельная работа, не в этом срезе |
| 23 | `/proc` верхнего уровня перечисляет и не-лидеров-треды как numeric-каталоги (Linux — только tgid) | Предсуществующее поведение с момента появления тредов: `DirKind::Root::readdir` берёт все записи реестра. Срез 6 добавляет Linux-стандартный путь (`/proc/<tgid>/task`), но не убирает уже наблюдаемые пути (совместимость с `ps`/скриптами). Отдельное решение — отдельный PR |
| 24 | `ppid` треда в `stat`/`status` — pid создавшей задачи (может быть не-лидером), а не tgid родительского процесса, как в Linux | Так `clone_current_compat` записывает `CompatState.ppid`; `getppid(2)` в pagh отвечает тем же значением. Выдумывать «правильный» tgid в procfs значило бы расходиться с syscall-поверхностью |
| 25 | Нет per-thread `comm` (`prctl(PR_SET_NAME)`/`pthread_setname_np`): `Name:`/`comm` — имя образа; нет `voluntary_ctxt_switches` и прочих не смоделированных полей | В ядре нет per-thread имени и per-task ctxt-счётчиков; печатаются те же честные нули/общие значения, что и в pid-каталоге (§4.5), а не выдумка |

---

## 14. Срез 7 (2.20.0): достоверные `maj:min`/`ino`/`pathname` в `/proc/<pid>/maps`

**Мотивация.** `/proc/<pid>/maps` реализован в 2.11.0 (§4.6) и печатал `00:00 0` для
**всех** строк (DEVIATION-7). Для анонимных регионов это честно, но PT_LOAD-сегменты
образа, сегменты интерпретатора и file-backed `mmap` имеют настоящий VFS-узел: у них
есть `st_dev`/`st_ino` (те же, что отдаёт `stat(2)`) и путь. Срез 7 закрывает эту
неточность: строка файлового маппинга называет реальный файл, а не нули.

### 14.1 Что печатается в каждой строке

| Источник строки | `dev` | `ino` | `offset` | `pathname` |
|---|---|---|---|---|
| PT_LOAD-сегмент образа (`exe`) | `08:00` | `st_ino` файла образа, захваченный при запуске (`CompatState::image_ino`) | `p_offset` сегмента (page-aligned) | `exe_path` |
| PT_LOAD-сегмент интерпретатора | `08:00` | `st_ino` реально загруженного файла (`CompatState::interp_ino`) | `p_offset` | гостевое имя из `PT_INTERP` (`interp_path`) |
| file-backed `mmap` | `08:00` | `st_ino` файла, чей fd мапили (`MmapBacking::ino`) | `off`, переданный в `mmap` (пересчитывается при частичном `munmap`/`mprotect`) | путь, с которым fd был открыт (`MmapBacking::path`) |
| anonymous `mmap` | `00:00` | `0` | `0` | нет |
| `[heap]`, `[stack]` | `00:00` | `0` | `0` | метка в квадратных скобках |

- `08:00` — это ровно `major:minor` от `STAT_DEV_VFS = 0x0800`, который `stat(2)` этого
  ядра отдаёт для **любого** VFS-узла (`io_sys::write_stat`), поэтому maps и stat
  согласованы. Отдельного block-устройства у ext2 в модели нет — печатать выдуманный
  номер диска запрещено.
- `ino` — та же identity, что `stat`/`fdinfo` (`io_sys::node_ino`: `fs_ino()`, для
  синтетики — FNV-fallback). Для образа/интерпретатора ino захватывается в момент
  запуска (`path_ino` в `src/task/process.rs`), для `mmap` — в `sys_mmap` из
  `OpenObject::File`.
- `offset` file-backed `mmap` — реальный аргумент `off` (ядро требует page-alignment);
  при разрезании региона частичным `munmap`/`mprotect` смещение пересчитывается, чтобы
  каждая выжившая часть называла свой истинный файловый offset.
- `pathname` — путь, с которым дескриптор был открыт (без канонизации — тот же принцип,
  что `exe_path` с префиксом `/mnt`, DEVIATION-8).
- Если у узла нет VFS identity (`fs_ino() == 0`), строка остаётся `00:00 0` — это
  sentinel «нет файла», а не выдуманный inode.

### 14.2 Что осталось в DEVIATION-7

- `[heap]`, `[stack]` и анонимные `mmap` — `00:00 0` без pathname: backing-файла нет.
- `[stack]` печатается целиком (весь замапленный регион), а не «использованная» часть.
- `[vdso]`/`[vvar]`/`[vsyscall]` не печатаются (в ядре их физически нет).
- VMA-списка ядро не ведёт: maps показывает ровно то, что реально знает — образ,
  интерпретатор, heap, tracked `mmap`, stack (§4.6). Сегменты, которые glibc ld.so
  мапит сам после exec (RELRO и т.п.), в `image_segments` не попадают, и выдумывать их
  нельзя.

### 14.3 Совместимость и тесты

- Форма строки, сортировка и слияние диапазонов не изменились
  (`procfs_format::format_maps`); изменились только значения полей, которые раньше
  были нулями.
- `/proc/<pid>/task/<tid>/maps` (срез 6) — тот же рендер адресного пространства
  (`Arc<Spinlock<VmRegionSet>>` общий на группу), поэтому метаданные там те же.
- host-property: `properties/procfs_maps.rs` — round-trip dev/ino/offset/path,
  `dev_bytes(0x0800) == (8, 0)`, анонимная строка ровно `… 00:00 0` без хвостового
  пробела.
- in-QEMU: `src/test/procfs_tests.rs::maps_file_identity` — синтетический
  `CompatState` с `image_ino` и file-backed `mmap`: точные колонки образа/mmap,
  `[stack]` без выдуманной identity, Linux-форма каждой строки; состояние реестра
  восстанавливается.
- live: `lx_selftest` `check_maps_metadata` — реальный гостевой ELF (`/mnt/lxm`),
  который сам `mmap`-ит свой файл, читает `/proc/self/maps` и пишет копию в
  `/mnt/lxm.out`; харнесс сверяет `08:00 <ino> /mnt/lxm` для сегмента образа и для
  file-backed `mmap`, `[stack]` = `00:00 0`, форму всех строк. Serial:
  `LXSELFTEST maps_metadata PASS`; E2E —
  `python3 tools/e2e.py local-mirror --extra-wait 'LXSELFTEST maps_metadata PASS'`.
- ENOENT-правила не изменились: `/proc/<pid>/maps` существует для каждого живого pid,
  мёртвый pid — `ENOENT`, синтетические узлы (без `CompatState`) — `ENOENT` для
  `/proc/self/maps` (§5.5).

## 15. Срез 8 (этап K): `/proc/net/dev`

**Мотивация.** Флайаут «Сети» и Linux-инструменты (`ifconfig`, `busybox ifconfig`, любые
читатели `/proc/net/dev`) не имели в ядре ни имени интерфейса, ни байтовых/пакетных
счётчиков, ни состояния линка: счётчики жили только в RNDIS-драйвере, у e1000 их не было
вовсе. Срез добавляет Linux-совместимый путь, из которого userspace получает реальные
числа.

### 15.1 Путь и inode

| Путь | Вид | inode |
|---|---|---|
| `/proc/net` | каталог | `PROC_NET_DIR_INO` = `PROC_INO_BASE + 23` |
| `/proc/net/dev` | regular, read-only | `PROC_INO_BASE + 24` |

Таблица — `procfs_format::{PROC_NET_FILES, proc_net_file}`; каталог — `DirKind::NetDir`
в `vfs/procfs.rs`. `readdir("/proc")`: `net` идёт после `mounts` (порядок закреплён
`PROC_ROOT_ORDER`), `readdir("/proc/net")` — ровно `dev`. Неизвестное имя и запись в
`dev` — `ENOENT`/`EACCES` как у остальных procfs-файлов; `write`-поверхность не
расширяется.

### 15.2 Формат

Две шапки — дословно `net/core/net-procfs.c`, затем по строке на интерфейс:

```text
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
  eth0: <rx_bytes> <rx_packets> <rx_errs> <rx_drop> <fifo> <frame> <compressed> <multicast> <tx_bytes> <tx_packets> <tx_errs> <tx_drop> <fifo> <colls> <carrier> <compressed>
```

- 16 числовых колонок; ширины совпадают с Linux (`%6s: %7llu %7llu %4llu %4llu %4llu
  %5llu %10llu %9llu %8llu %7llu %4llu %4llu %4llu %5llu %7llu %10llu`), имя —
  `{:>6}`. Парсеры читают поля по whitespace, но совпадать с эталоном дешевле, чем
  объяснять расхождение.
- Нет канала — только шапки (так Linux печатает пустую таблицу).
- Источник строк — `net::iface_stats()`: имя `eth0`, байты/пакеты RX/TX из
  `netstats::LinkCounters`, а `errs`/`drop` — драйверские счётчики RNDIS; у e1000
  статистики нет, поэтому эти четыре колонки — честные нули (`docs`-правило: не
  выдумывать числа).
- Колонки `fifo`, `frame`, `compressed`, `multicast`, `colls`, `carrier` этот стек не
  ведёт — нули, как Linux для драйвера без соответствующей статистики.

### 15.3 Что считается (важно для интерпретации)

Счётчики инкрементируются в `net::link::{Link::send, Link::recv}` — единственной
воронке кадров, **после** драйвера: кадр, который драйвер принял к передаче (`send`
вернул ненулевой размер) или отдал стеку (`recv` вернул `Some(len)`), а не байты на
проводе. Отброшенный кадр не становится пакетом, пустая RX-очередь — не потеря. Байты
включают заголовок Ethernet-кадра, как в Linux.

### 15.4 Тесты

- host-property `properties/net_dev.rs`: обе шапки дословно, 0/1/N строк, порядок строк,
  16 полей и их позиции, `%6s`-выравнивание имени, нули в не ведущихся колонках, u64
  без обрезки; `properties/net_counters.rs` — арифметика/монотонность/параллельный
  инкремент счётчиков.
- host-property `properties/procfs_maps.rs`: таблица путей стабильна, `dev` = `+24`,
  каталог `+23`, inode'ы уникальны.
- in-QEMU `src/test/procfs_tests.rs::tree_and_contents`: `/proc/net` — каталог с одним
  `dev`, шапки дословно, строка `eth0` = 16 полей, ровно одна строка; без канала —
  только шапки и `SKIP` (не `FAIL`). Маркер `NETDATA` несёт имя и строку для e2e.
