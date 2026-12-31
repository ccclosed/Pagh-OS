use crate::drivers::{framebuffer, offscreen, session, session_route};
use crate::task::scheduler;
/// Методы устройств живут в трейте `VfsNode`.

/// Снять текстовую сетку конкретного писателя (не текущей задачи).
fn snapshot(writer: &framebuffer::FbWriter) -> Option<alloc::vec::Vec<framebuffer::TextCell>> {
    writer.with(|w| w.text_snapshot()).map(|s| s.cells)
}

/// Сессия тестов: одно окно (индекс 1), как в контракте `vtfb1`/`vtinput1`.
const S: usize = 1;

/// Подождать до `ms` миллисекунд, пока `cond` не станет истиной.
fn wait_until(ms: u64, cond: impl Fn() -> bool) -> bool {
    let mut waited = 0u64;
    while waited < ms {
        if cond() {
            return true;
        }
        scheduler::sleep_ticks(1);
        waited += 1;
    }
    cond()
}

/// Текстовая модель консоли сессии (не пиксели): по ней видно, что shell
fn grid_text() -> alloc::string::String {
    grid_text_for(S)
}

/// То же для произвольной сессии (изоляция: у каждой свой экран).
pub(super) fn grid_text_for(session: usize) -> alloc::string::String {
    let mut out = alloc::string::String::new();
    if let Some(snap) = framebuffer::writer_for(session).with(|w| w.text_snapshot()) {
        for row in 0..snap.rows {
            for col in 0..snap.cols {
                let (ch, _, _, _, flags) = snap.cells[row * snap.cols + col];
                if flags & crate::drivers::vt_abi::CELL_FLAG_WIDE_CONT == 0 {
                    out.push(char::from_u32(ch).unwrap_or('\u{FFFD}'));
                }
            }
            out.push('\n');
        }
    }
    out
}

fn grid_occurrences(needle: &str) -> usize {
    grid_text().matches(needle).count()
}

/// Дешёвая контрольная сумма пикселей поверхности (выборка каждые 16 KiB).
fn surface_checksum() -> u64 {
    let Some(info) = offscreen::info(S) else {
        return 0;
    };
    let total = crate::drivers::vtfb_abi::pixel_bytes(&info) as usize;
    let mut sum = 0u64;
    let mut buf = [0u8; 256];
    let mut off = 0usize;
    while off < total {
        let n = offscreen::read_at(S, off, &mut buf);
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            sum = sum.wrapping_mul(31).wrapping_add(b as u64);
        }
        off += 16 * 1024;
    }
    sum
}

/// Прибрать сессию после рутины: погасить поверхность только когда задача
fn cleanup() {
    let gone = wait_until(2000, || !session::live(S));
    if gone {
        framebuffer::reset_session(S);
        offscreen::free(S);
    }
}

/// Этап 1: offscreen-экземпляр консоли + маршрутизация по задаче.
pub fn offscreen_console_and_routing() {
    let pid = scheduler::current_pid();
    assert_eq_kernel!(
        session::current(),
        session_route::BOOT_SESSION,
        "task is in the boot session before the test"
    );

    // Boot-экземпляр — тот же писатель, что и до появления сессий: он готов и
    let (boot_w, boot_h) = framebuffer::writer_for(0).dimensions();
    let boot_cells = snapshot(framebuffer::writer_for(0));

    // Сделать ТЕКУЩУЮ задачу владельцем сессии 1: маршрут обязан переехать.
    session::set_owner(1, pid);
    assert_eq_kernel!(session::current(), 1, "owner pid routes to its session");
    assert_kernel!(session::live(1), "session 1 is live once it has an owner");

    // Никаких `assert!`: panic=abort убил бы машину, а набор обязан печатать
    let up = framebuffer::init_session(1);
    assert_kernel!(up, "offscreen console initializes (PMM has frames)");
    assert_kernel!(
        up && framebuffer::writer_for(1).is_ready(),
        "session writer is ready"
    );

    // Окно имеет размер экрана по контракту vtfb1; маршрутизированный
    assert_eq_kernel!(
        framebuffer::dimensions(),
        (boot_w, boot_h),
        "session console has the same geometry as boot"
    );

    // Пиксель: заливка прямоугольника уходит в кадры поверхности, а не в
    let generation_before = offscreen::generation(1);
    framebuffer::with(|fb| fb.fill_rect(0, 0, 8, 8, 0x0012_3456));
    framebuffer::flush();
    let generation_after = offscreen::generation(1);
    assert!(
        generation_after > generation_before,
        "a session flush bumps the surface generation"
    );
    let mut px = [0u8; 3];
    assert_eq_kernel!(
        offscreen::read_at(1, 0, &mut px),
        3,
        "pixel readback from the session surface"
    );
    assert_eq_kernel!(
        px,
        [0x56, 0x34, 0x12],
        "surface holds XRGB red=0x12 green=0x34 blue=0x56"
    );

    // Вторая клетка широкого глифа не должна превращаться в пробел при копировании.
    crate::fb_print!("SЯ界Z");
    let writer = framebuffer::writer_for(S);
    assert_eq_kernel!(
        writer.read_row(0, 0, 5),
        "SЯ界Z",
        "fb_print! preserves Unicode in session clipboard text"
    );
    assert_kernel!(
        grid_text().starts_with("SЯ界Z"),
        "session snapshot preserves Unicode without continuation padding"
    );
    assert_eq_kernel!(
        writer
            .cell_model(2, 0)
            .map(|(ch, _, _, w, flags)| (ch, w, flags)),
        Some(('界' as u32, 2, 0)),
        "the CJK glyph occupies two columns"
    );
    assert_eq_kernel!(
        writer.cell_model(3, 0).map(|cell| cell.4),
        Some(crate::drivers::vt_abi::CELL_FLAG_WIDE_CONT),
        "the second column is a continuation"
    );
    let right_half = || super::selection_wash_tests::cell_pixels(2, 0, 1);
    let original = right_half();
    writer.paint_caret(3, 0, true, 0xFF_0000, framebuffer::CHAR_HEIGHT);
    writer.paint_caret(3, 0, false, 0, 0);
    assert_eq_kernel!(
        right_half(),
        original,
        "hiding the caret restores the wide glyph"
    );
    let (_, rows) = writer.text_grid();
    writer.set_cursor_cell(0, rows.saturating_sub(1));
    crate::fb_print!("\n");
    assert_kernel!(writer.scroll_view(1), "the Unicode row entered history");
    assert_eq_kernel!(
        right_half(),
        original,
        "scrollback uses both halves of the stored glyph"
    );
    assert_eq_kernel!(
        snapshot(framebuffer::writer_for(0)),
        boot_cells,
        "the boot console model is untouched by session output"
    );

    // Погасить сессию: писатель снят, кадры возвращены в PMM, владелец сброшен.
    framebuffer::reset_session(1);
    assert!(
        !framebuffer::writer_for(1).is_ready(),
        "session writer is gone"
    );
    session::reset(1);
    offscreen::free(1);
    assert_eq_kernel!(
        session::current(),
        session_route::BOOT_SESSION,
        "routing returns to the boot session"
    );
    // Boot-консоль после всего этого — прежняя (размер и модель).
    assert_eq_kernel!(
        framebuffer::writer_for(0).dimensions(),
        (boot_w, boot_h),
        "boot console still reports its geometry"
    );
    assert_eq_kernel!(
        snapshot(framebuffer::writer_for(0)),
        boot_cells,
        "boot console exits the test unchanged"
    );
}

/// Этап 2: жизненный цикл сессии — спавн по первому open, ввод через
pub fn session_spawn_input_output_exit_reopen() {
    assert_kernel!(!session::live(S), "session 1 is not live before the test");

    assert_kernel!(
        session::note_open(S) == session::SessionOpen::Started,
        "the first open spawns the session"
    );
    assert_kernel!(session::live(S), "session is live after open");
    // Баннер печатается через `fb_println!` в поверхность сессии (без
    assert_kernel!(
        wait_until(2000, || grid_text().contains("Welcome to pagh OS Shell!")),
        "session banner reached the session console"
    );

    let generation_before = offscreen::generation(S);

    // Ввод — через VFS-узел устройства, как это сделал бы композитор:
    let input = crate::vfs::desktop_dev::vtinput1();
    let wrote = input.write(0, b"echo qterm-kernel-ok\n").unwrap_or(0);
    assert_eq_kernel!(wrote, 21, "vtinput1 accepts the whole VT write");

    // Строка команды появляется в сетке как набранный текст, а её РЕЗУЛЬТАТ —
    assert_kernel!(
        wait_until(3000, || grid_occurrences("qterm-kernel-ok") >= 2),
        "the in-session shell executed the command (command line + output)"
    );
    assert_kernel!(
        offscreen::generation(S) > generation_before,
        "session output bumped the pixel-surface generation"
    );

    // Последний close — запрос выхода; задача выходит сама на границе цикла.
    session::note_close(S);
    assert_kernel!(
        wait_until(2000, || !session::live(S)),
        "last close reaps the session"
    );
    assert_kernel!(
        !framebuffer::writer_for(S).is_ready(),
        "the old writer is gone before the session slot becomes reusable"
    );

    // Повторный open поднимает сессию заново (контракт vtfb1).
    assert_kernel!(
        session::note_open(S) == session::SessionOpen::Started,
        "a repeated open respawns the session"
    );
    assert_kernel!(session::live(S), "session is live again after reopen");
    assert_kernel!(
        wait_until(2000, || grid_text().contains("Welcome to pagh OS Shell!")),
        "respawned session prints its own banner"
    );
    session::note_close(S);
    assert_kernel!(
        wait_until(2000, || !session::live(S)),
        "close reaps the respawned session"
    );
    cleanup();
    // Контракт vtfb1: после выхода сессии устройство отвечает ENODEV
    assert_kernel!(
        crate::vfs::desktop_dev::vtfb1().vtfb_info().is_none(),
        "vtfb1 reports ENODEV (no info) after the session exited"
    );
}

/// Этап 2 (приёмка «полный shell в окне»): КАЖДАЯ команда реестра
pub fn window_commands_reach_session_shell() {
    assert_kernel!(
        !session::live(S),
        "window session is not live before the test"
    );
    assert_kernel!(
        session::note_open(S) != session::SessionOpen::Busy,
        "open for the command-coverage test"
    );
    assert_kernel!(
        wait_until(3000, || grid_text().contains("Welcome to pagh OS Shell!")),
        "window session shell is ready before the commands"
    );

    // Boot-сетка фиксируется ДО набора: окно не имеет права писать в неё.
    let boot_before = snapshot(framebuffer::writer_for(0));
    let input = crate::vfs::desktop_dev::vtinput1();

    // Пары «команда — маркер её вывода». Маркеры выбраны по заголовкам
    let cases: &[(&str, &str)] = &[
        ("df", "Filesystem"),
        ("ps", "STAT COMMAND"),
        ("ps -ef", "UID   PID  PPID STAT"),
        ("id", "uid="),
        ("groups", "root"),
        ("ls -la", "drwx"),
        ("disk list", "DEVICE"),
        ("help", "Available commands"),
        ("echo win-cmd-ok", "win-cmd-ok"),
        ("echo win-utf8-Ж", "win-utf8-Ж"),
    ];
    for (cmd, needle) in cases {
        let before = grid_occurrences(needle);
        let line = alloc::format!("{}\n", cmd);
        input.write(0, line.as_bytes());
        assert_kernel!(
            wait_until(4000, || grid_occurrences(needle) > before),
            alloc::format!(
                "the window session executed `{}` and its output reached the session console",
                cmd
            )
        );
    }

    // `clear` — маршрутизируется так же, как любой вывод: сетка окна
    input.write(0, b"clear\n");
    assert_kernel!(
        wait_until(4000, || !grid_text().contains("Available commands")),
        "`clear` erased the window console (not the boot one)"
    );

    // Голое имя, которого нет в PATH: диагностика обязана появиться В ОКНЕ
    // (fallback #158), а не в boot-консоли и не как «Unknown command».
    input.write(0, b"definitely-not-installed\n");
    assert_kernel!(
        wait_until(4000, || grid_text().contains("command not found in PATH")),
        "the PATH fallback reports its miss into the window console"
    );

    // Ни одна из команд не тронула boot-сетку: ввод окна не дублируется в
    assert_eq_kernel!(
        snapshot(framebuffer::writer_for(0)),
        boot_before,
        "window commands did not leak into the boot console"
    );

    session::note_close(S);
    assert_kernel!(
        wait_until(2000, || !session::live(S)),
        "close after the command-coverage test reaps the session"
    );
    cleanup();
}

/// Этап 4: указатель окна — состояние **своей** сессии.
pub fn session_pointer_is_isolated_per_slot() {
    use crate::drivers::vt_mouse;
    use crate::drivers::vt_mouse_abi::{encode_event, VtMouseEvent, BTN_LEFT, BTN_RIGHT};

    let up = framebuffer::init_session(S);
    assert_kernel!(up, "session surface for the pointer test");
    if !up {
        return;
    }
    vt_mouse::reset_all();
    let boot_before = crate::drivers::ps2_mouse::physical();
    let device = crate::vfs::desktop_dev::vtmouse1();
    let event = VtMouseEvent {
        x: 37,
        y: 45,
        buttons: BTN_LEFT,
        wheel: 2,
    };
    let bytes = encode_event(&event);
    // Неполная запись — ещё не событие: 9 + 7 байт склеиваются в одну.
    assert_eq_kernel!(
        device.write(0, &bytes[..9]).unwrap_or(0),
        9,
        "the device accepts a partial record"
    );
    assert_eq_kernel!(
        crate::drivers::ps2_mouse::poll_for(S).seq,
        0,
        "a partial record is not an event"
    );
    assert_eq_kernel!(
        device.write(0, &bytes[9..]).unwrap_or(0),
        7,
        "the tail completes the record"
    );
    let state = crate::drivers::ps2_mouse::poll_for(S);
    assert_eq_kernel!((state.x, state.y), (37, 45), "position reaches the session");
    assert_kernel!(state.left, "left button reaches the session");
    assert_eq_kernel!(state.wheel, 2, "wheel delta reaches the session");
    assert_eq_kernel!(
        crate::drivers::ps2_mouse::poll_for(0).seq,
        boot_before.seq,
        "the boot pointer is untouched by window input"
    );

    // Отпускание кнопки и прокрутка в обратную сторону — накопление колеса.
    let release = VtMouseEvent {
        x: 40,
        y: 50,
        buttons: BTN_RIGHT,
        wheel: -3,
    };
    assert_eq_kernel!(
        device.write(0, &encode_event(&release)).unwrap_or(0),
        16,
        "a full record is accepted"
    );
    let state = crate::drivers::ps2_mouse::poll_for(S);
    assert_kernel!(!state.left && state.right, "button mask follows the record");
    assert_eq_kernel!(state.wheel, -1, "wheel accumulates with sign");
    assert_eq_kernel!(
        (state.x, state.y),
        (40, 50),
        "a new record moves the pointer"
    );

    // Выход окна забывает состояние: новое окно в слоте не наследует кнопку.
    vt_mouse::reset(S);
    let cleared = crate::drivers::ps2_mouse::poll_for(S);
    assert_eq_kernel!(
        (cleared.seq, cleared.left, cleared.right, cleared.wheel),
        (0, false, false, 0),
        "reset forgets the window pointer state"
    );
    framebuffer::reset_session(S);
    offscreen::free(S);
}

/// Этап 4: второе окно — **своя** сессия: отдельный экран, отдельное кольцо
pub fn second_session_is_isolated_and_slots_are_exclusive() {
    use crate::drivers::session::SessionOpen;

    const SECOND: usize = 2;
    let first = session::note_open(S);
    assert_kernel!(
        matches!(first, SessionOpen::Started | SessionOpen::Attached),
        "first window opens session 1"
    );
    let second = session::note_open(SECOND);
    assert_kernel!(
        matches!(second, SessionOpen::Started | SessionOpen::Attached),
        "second window opens its own slot, not the first one"
    );
    assert_kernel!(
        session::live(S) && session::live(SECOND),
        "both terminal sessions are live"
    );
    // Повторный open того же клиента — не занятость: окно открывает три
    // устройства (vtfb/vtinput/vtmouse) и обязано подключиться ко всем.
    assert_eq_kernel!(
        session::note_open(S),
        SessionOpen::Attached,
        "the same client may open its remaining devices"
    );
    assert_eq_kernel!(
        session::open_fds(S),
        2,
        "each successful open of the same client is counted"
    );
    // А другое окно на занятый слот — EBUSY: два окна не делят shell.
    assert_eq_kernel!(
        session::note_open_as(S, 999_999),
        SessionOpen::Busy,
        "a live session with another client is not shared (EBUSY)"
    );
    assert_eq_kernel!(
        session::open_fds(S),
        2,
        "the refused open does not bump the owner count"
    );

    assert_kernel!(
        wait_until(2000, || {
            grid_text_for(S).contains("Welcome to pagh OS Shell!")
                && grid_text_for(SECOND).contains("Welcome to pagh OS Shell!")
        }),
        "both sessions print their own banner"
    );

    // Ввод во второе окно не должен появиться в первом.
    let input_two = crate::vfs::desktop_dev::vtinput_session(SECOND);
    let line = "echo session-two-only\n";
    assert_eq_kernel!(
        input_two.write(0, line.as_bytes()).unwrap_or(0),
        line.len(),
        "vtinput2 accepts the whole write"
    );
    assert_kernel!(
        wait_until(3000, || grid_text_for(SECOND).contains("session-two-only")),
        "the second session executed its command"
    );
    assert!(
        !grid_text_for(S).contains("session-two-only"),
        "input to window 2 must not reach window 1"
    );
    // Разный `cwd`: `cd /tmp` во втором окне не меняет первое (этап 4).
    let cwd_one = crate::shell::path::cwd_for(S);
    let cd_line = "cd /tmp\n";
    assert_eq_kernel!(
        input_two.write(0, cd_line.as_bytes()).unwrap_or(0),
        cd_line.len(),
        "vtinput2 accepts the cd line"
    );
    assert_kernel!(
        wait_until(3000, || crate::shell::path::cwd_for(SECOND) == "/tmp"),
        "session 2 changed its own cwd"
    );
    assert_eq_kernel!(
        crate::shell::path::cwd_for(S),
        cwd_one,
        "session 1 cwd is untouched by session 2's cd"
    );

    // Слот 1 открывался дважды (как три устройства одного окна + повтор) —
    session::note_close(S);
    session::note_close(S);
    session::note_close(SECOND);
    assert_kernel!(
        wait_until(3000, || !session::live(S) && !session::live(SECOND)),
        "closing the last fd of each window reaps both sessions"
    );
    cleanup();
    framebuffer::reset_session(SECOND);
    offscreen::free(SECOND);
}

/// Этап 3: `nano` в окне рисует в offscreen-поверхность и корректно
pub fn nano_draws_in_session() {
    assert_kernel!(
        session::note_open(S) != session::SessionOpen::Busy,
        "open for the nano test"
    );
    assert_kernel!(
        wait_until(2000, || grid_text().contains("Welcome to pagh OS Shell!")),
        "session shell is ready before nano"
    );

    let before = surface_checksum();
    let input = crate::vfs::desktop_dev::vtinput1();
    input.write(0, b"nano /tmp/qterm-nano.txt\n");
    // nano — полноэкранный редактор: он рисует пиксели (заголовок, тело,
    assert_kernel!(
        wait_until(3000, || surface_checksum() != before),
        "nano painted into the session surface"
    );

    // Файл пуст, поэтому `dirty == false` и одиночный Esc закрывает
    input.write(0, &[0x1b]);
    // Доказательство возврата: команда, отправленная ПОСЛЕ Esc, исполняется
    scheduler::sleep_ticks(200);
    input.write(0, b"echo nano-back-ok\n");
    assert_kernel!(
        wait_until(4000, || grid_occurrences("nano-back-ok") >= 2),
        "Esc closed nano and the shell executed the next command"
    );

    session::note_close(S);
    assert_kernel!(
        wait_until(2000, || !session::live(S)),
        "close after nano reaps the session"
    );
    cleanup();
}
