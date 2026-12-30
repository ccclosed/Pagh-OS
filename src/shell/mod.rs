// shell/mod.rs — интерактивный shell командной строки

// Точки размещения подмодулей user-friendly shell. Каждый — чистый или
mod commands;
// Чистые подмодули открыты как `pub(crate)`, чтобы in-kernel набор свойств в
pub(crate) mod caret;
pub(crate) mod cat;
pub(crate) mod complete;
pub(crate) mod disk;
pub(crate) mod editor;
// Чистый getopt-парсер (host-свойство `getopt_args`): таблица опций команды →
pub(crate) mod getopt;
pub(crate) mod history;
// Сессионная идентичность фазы 1 (`id`/`groups`/`su`): чистый разбор
pub(crate) mod identity;
pub(crate) mod identity_db;
pub(crate) mod jobs;
pub(crate) mod keys;
// Чистый поиск программы по PATH (`lxrun <program>` и shell-fallback для голого
pub(crate) mod lxpath;
pub(crate) mod nano;
pub(crate) mod nano_config;
pub(crate) mod path;
mod pipeline;
pub(crate) mod shadow;
// Pure `ppkg install` progress model/renderers (host-tested in
pub(crate) mod ppkg_progress;
#[cfg(feature = "kernel_pkg_reference")]
mod progress;
pub(crate) mod registry;
pub(crate) mod render;
pub(crate) mod selection;
/// Чистая геометрия выделения (Area-политика), host-тестируемая.
pub(crate) mod selection_math;
pub(crate) mod suggest;
pub(crate) mod texttools;
pub(crate) mod theme;
pub(crate) mod tree;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Напечатать строку в обе консоли (serial + framebuffer) без перевода строки.
fn print_both(s: &str) {
    crate::kprint!("{}", s);
    crate::fb_print!("{}", s);
}

/// Разрушающе стереть `n` видимых символов слева в обеих консолях.
fn erase_visible(n: usize) {
    for _ in 0..n {
        crate::kprint!("\x08 \x08");
        crate::fb_print!("\x08 \x08");
    }
}

/// Число видимых колонок, которые занимает строка на консоли.
fn visible_len(s: &str) -> usize {
    s.chars().count()
}

/// Удалить активное выделение из строки, сообщив вызывающему, было ли что удалять.
fn delete_selection(editor: &mut editor::LineEditor, selection: &mut selection::Selection) -> bool {
    let Some(range) = selection.range() else {
        return false;
    };
    let cols = console_cols();
    let indices = selection
        .known_line_range()
        .or_else(|| range.line_indices(prompt_cols(), cols, editor.buffer().chars().count()));
    let Some((from, to)) = indices else {
        selection.clear();
        return false;
    };
    // Сначала очистить: `unpaint` восстанавливает клетки под подсветкой, а
    selection.clear();
    editor.replace_range(from, to);
    true
}

/// Перерисовать текущую область ввода, чтобы консоль точно отражала буфер
fn redraw_line(editor: &editor::LineEditor, shown: &mut usize, caret: &mut caret::Caret) {
    // Каретка — оверлей поверх заменяемого текста: сотрите её первой, иначе
    caret.erase();
    erase_visible(*shown);
    let buf = editor.buffer();
    print_both(buf);
    *shown = visible_len(buf);
}

/// Перейти на свежую строку, перерисовать промпт и напечатать текущий буфер
fn reprompt_with_buffer(editor: &editor::LineEditor, shown: &mut usize, caret: &mut caret::Caret) {
    caret.erase();
    crate::kprintln!();
    crate::fb_println!();
    render::prompt(&path::cwd());
    let buf = editor.buffer();
    print_both(buf);
    *shown = visible_len(buf);
}

/// Вывести кандидатов дополнения на новой строке, затем перерисовать промпт и буфер.
fn list_candidates(
    editor: &editor::LineEditor,
    shown: &mut usize,
    candidates: &[String],
    caret: &mut caret::Caret,
) {
    caret.erase();
    crate::kprintln!();
    crate::fb_println!();
    let joined = candidates.join("  ");
    crate::kprintln!("{}", joined);
    crate::fb_println!("{}", joined);
    reprompt_with_buffer(editor, shown, caret);
}

/// Выполнить строку команды через диспетчеризацию по реестру команд.
fn execute_command(cmd: &str) {
    if cmd.contains('|') {
        match pipeline::parse(cmd) {
            Err(e) => render::error_line(&format!("pipeline: {}", e)),
            Ok(commands) => {
                for stages in commands {
                    if stages.len() == 1 {
                        let parts: Vec<_> = stages[0].iter().map(String::as_str).collect();
                        execute_words(&parts);
                    } else {
                        commands::run_pipeline(&stages);
                    }
                }
            }
        }
        return;
    }
    // Минимальная цепочка `&&`: выполнять части последовательно, останавливаясь
    if cmd.contains("&&") {
        for part in cmd.split("&&") {
            if !part.trim().is_empty() {
                execute_command(part);
            }
        }
        return;
    }
    let parts: Vec<&str> = cmd.trim().split_whitespace().collect();
    execute_words(&parts);
}

fn execute_words(parts: &[&str]) {
    if parts.is_empty() {
        return;
    }

    let name = parts[0];
    let args = &parts[1..];

    // Serial-след для E2E: win-shell печатает только в пиксели, поэтому без
    let session = crate::drivers::session::current();
    let window = session != crate::drivers::session_route::BOOT_SESSION;
    if window {
        crate::drivers::serial::diag_line(&format!(
            "[DIAG] window session={} command={}",
            session, name
        ));
    }
    dispatch_command(name, args, parts);
    if window {
        crate::drivers::serial::diag_line(&format!(
            "[DIAG] window session={} done={}",
            session, name
        ));
    }
}

/// Выполнить одну уже токенизированную строку через реестр/PATH-поиск.
/// Отделена от [`execute_command`] ради serial-следа: `[DIAG] … done=` должен
fn dispatch_command(name: &str, args: &[&str], parts: &[&str]) {
    match registry::lookup(name) {
        Some(spec) => {
            let mut ctx = registry::ShellCtx::new();
            (spec.handler)(&mut ctx, args);
        }
        None => {
            // Не встроенная команда. Голое имя (без `/`) может быть
            if lxpath::is_bare_name(name) {
                let dirs = lxpath::search_dirs(None);
                if let Some(path) = commands::find_path_program(name, &dirs) {
                    commands::run_lxrun(&path, parts);
                    return;
                }
                // Не нашли: назвать токен, сказать ГДЕ искали и не запускать
                render::error_line(&format!(
                    "{}: command not found in PATH (searched: {})",
                    name,
                    lxpath::display_dirs(&dirs)
                ));
            } else {
                // Путь — не команда: PATH-поиск к нему не применяется.
                render::error_line(&format!("Unknown command: '{}'", name));
            }
            // Подсказка ближайшей встроенной команды — отдельно от диагностики
            let names: Vec<&str> = registry::command_names().collect();
            if let Some(suggestion) = suggest::nearest_command(name, &names, 2) {
                render::error_line(&format!("did you mean '{}'?", suggestion));
            }
        }
    }
}

/// Обработать нажатие Tab: дополнить токен под курсором (R3.3/3.4/3.5).
fn handle_tab(editor: &mut editor::LineEditor, shown: &mut usize, caret: &mut caret::Caret) {
    let line = String::from(editor.buffer());

    match line.rfind(|c: char| c == ' ' || c == '\t') {
        // Нет пробелов -> первый/единственный токен: дополнить имя команды.
        None => {
            apply_completion(
                editor,
                shown,
                caret,
                "",
                "",
                complete::complete_command(&line),
            );
        }
        // Пробел есть -> дополнить хвостовой токен как путь.
        Some(idx) => {
            let before = &line[..=idx]; // command + args + separating space
            let token = &line[idx + 1..]; // the path partial being completed

            // Разбить токен на каталог (до последнего '/' включительно) и
            let dir_part = match token.rfind('/') {
                Some(i) => &token[..=i],
                None => "",
            };

            // Разрешить родительский каталог относительно CWD и прочитать его
            let cwd = path::cwd();
            let parent = if dir_part.is_empty() {
                cwd.clone()
            } else {
                path::resolve(&cwd, dir_part)
            };

            let entries_owned: Vec<String> = match crate::vfs::lookup_path(&parent) {
                Ok(node) => match node.readdir() {
                    Ok(children) => children.iter().map(|c| String::from(c.name())).collect(),
                    Err(_) => Vec::new(),
                },
                Err(_) => Vec::new(),
            };
            let entry_refs: Vec<&str> = entries_owned.iter().map(|s| s.as_str()).collect();

            let comp = complete::complete_path(&cwd, token, &entry_refs);
            apply_completion(editor, shown, caret, before, dir_part, comp);
        }
    }
}

/// Применить [`complete::Completion`] к редактору.
fn apply_completion(
    editor: &mut editor::LineEditor,
    shown: &mut usize,
    caret: &mut caret::Caret,
    prefix: &str,
    dir_part: &str,
    comp: complete::Completion,
) {
    match comp {
        // Нет совпадений: оставить строку без изменений (R3.5).
        complete::Completion::None => {}
        // Единственное совпадение: заменить токен полным дополнением (R3.3).
        complete::Completion::Single(s) => {
            let new_line = format!("{}{}{}", prefix, dir_part, s);
            editor.set_line(&new_line);
            redraw_line(editor, shown, caret);
        }
        // Несколько совпадений: расширить до longest common prefix, затем
        complete::Completion::Multiple { lcp, candidates } => {
            let new_line = format!("{}{}{}", prefix, dir_part, lcp);
            editor.set_line(&new_line);
            list_candidates(editor, shown, &candidates, caret);
        }
    }
}

/// Главный цикл shell.
fn run_autorun() {
    const MAX: u64 = 512;
    let node = match crate::vfs::lookup_path("/mnt/etc/autorun") {
        Ok(n) => n,
        Err(_) => return,
    };
    let mut buf = alloc::vec![0u8; MAX as usize];
    match node.read(0, &mut buf) {
        Ok(n) if n > 0 => {
            for raw in core::str::from_utf8(&buf[..n]).unwrap_or("").lines() {
                let line: String = raw.trim().into();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                crate::kprintln!("[autorun] {}", line);
                execute_command(&line);
            }
        }
        _ => {}
    }
}

pub fn shell_main() -> ! {
    shell_main_session(crate::drivers::session_route::BOOT_SESSION)
}

/// Главный цикл shell указанной консольной сессии.
pub(crate) fn shell_main_session(session: usize) -> ! {
    let boot = session == crate::drivers::session_route::BOOT_SESSION;
    // Консоль сессии — свой управляющий терминал, и shell — его владелец по
    crate::drivers::tty::init_shell_for(session, crate::task::scheduler::current_pid());

    // Приветственный баннер — имя ОС + подсказка `help`, в обеих консолях, до
    if boot {
        crate::kprintln!();
        crate::kprintln!("========================================");
        crate::kprintln!("   Welcome to pagh OS Shell!");
        crate::kprintln!("========================================");
        crate::kprintln!("Type 'help' for available commands");
        crate::kprintln!("input: {}", crate::drivers::input_summary());
        if !crate::drivers::any_keyboard() {
            crate::kprintln!("warning: no keyboard detected (USB device count above, PS/2 absent)");
        }
        crate::kprintln!();
    }

    // Баннер окна — только в его собственную поверхность: serial — общий лог
    // контракт прямо запрещает.
    crate::fb_println!();
    crate::fb_println!("========================================");
    crate::fb_println!("   Welcome to pagh OS Shell!");
    crate::fb_println!("========================================");
    crate::fb_println!("Type 'help' for available commands");
    if boot {
        crate::fb_println!("input: {}", crate::drivers::input_summary());
    } else {
        crate::fb_println!("terminal session {} (kernel shell)", session);
    }
    crate::fb_println!();

    // Опциональный одноразовый autorun: если `/mnt/etc/autorun` существует, его
    if boot {
        run_autorun();
    }

    // Состояние на весь сеанс: decoder хранит состояние Shift/0xE0 между
    let mut decoder = keys::Decoder::new();
    let mut history = history::History::new();

    // Поставить курсор мыши в центр экрана и подготовить status bar. Оверлей
    let (fw, fh) = crate::drivers::framebuffer::dimensions();
    if fw != 0 {
        crate::drivers::cursor::move_to(fw / 2, fh / 2);
    }

    // Протолкнуть сохранённую тему в драйверы до первого промпта. Без этого
    theme::apply();

    // Одна каретка на весь сеанс: она должна стирать себя в той клетке, где
    let mut caret = caret::Caret::new();
    // Одно выделение на сеанс (перетаскивание живёт дольше одного прохода цикла)
    let mut selection = selection::Selection::new();
    let mut clipboard = String::new();
    let mut prev_left = false;
    // Последний виденный счётчик колеса, чтобы poll мог превратить накопительный
    let mut last_wheel = crate::drivers::ps2_mouse::poll().wheel;
    let mut status_cache: Option<(alloc::string::String, alloc::string::String)> = None;

    loop {
        // Окно, чей последний fd закрыт (или команда `exit`), выходит здесь —
        crate::drivers::session::check_reap(session);

        // Смена темы инвалидирует всё нарисованное: *модель* хранит цвет на
        if theme::take_force_redraw() {
            crate::fb_println!();
            status_cache = None;
        }

        // Промпт с учётом CWD, например `pagh:/> ` (R5.1–R5.3).
        render::prompt(&path::cwd());
        // Отбросить пакеты колеса, сгенерированные, пока клавиатурой/экраном
        // владела команда (`nano`, полноэкранная программа): они не для
        last_wheel = crate::drivers::ps2_mouse::poll().wheel;

        // Свежий редактор на каждый промпт; `shown` отслеживает ширину отрисованного ввода.
        let mut editor = editor::LineEditor::new();
        let mut shown: usize = 0;
        caret.reset();

        // Читать клавиши до Enter.
        let mut last_mouse_seq = u64::MAX;
        let mut last_secs = u64::MAX;
        let mut last_blink = caret::Caret::blink_on(crate::task::scheduler::ticks());
        loop {
            // Idle на halt, пока прерывание не доставит событие (R11.5).
            crate::arch::cpu::halt();

            // Если клавиатурой владел userspace-терминал (`/dev/vtinput`), а его
            // (атомик) и троттлится внутри; пока владелец жив — no-op.
            // Только boot-сессия: защёлка владельца — про физическую клавиатуру,
            // а окно ею не владеет (его ввод идёт через `/dev/vtinput1`).
            if boot {
                crate::drivers::vtinput::reap_dead_client();
            }
            // Окно просыпается на каждом тике и здесь же замечает закрытие:
            crate::drivers::session::check_reap(session);

            // Тик таймера будит shell каждую миллисекунду, но работа есть,
            let mouse = crate::drivers::ps2_mouse::poll();
            let ticks = crate::task::scheduler::ticks();
            let secs = ticks / crate::arch::x86_64::apic::TICK_HZ;
            let blink = caret::Caret::blink_on(ticks);
            let key_pending = crate::drivers::ps2_kbd::has_scancode()
                || crate::drivers::vtinput::has_input_for(session);
            if !key_pending
                && mouse.seq == last_mouse_seq
                && secs == last_secs
                && blink == last_blink
            {
                continue;
            }
            last_mouse_seq = mouse.seq;
            last_secs = secs;
            last_blink = blink;

            // Живой оверлей: убрать стрелку на этот проход, перерисовать status
            crate::drivers::cursor::hide_deferred();

            // Колесо мыши: один щелчок прокручивает консоль на три текстовые
            let wheel_delta = mouse.wheel.wrapping_sub(last_wheel);
            last_wheel = mouse.wheel;
            if wheel_delta != 0 {
                // PS/2 IntelliMouse сообщает «от пользователя» отрицательной
                let lines = -wheel_delta.clamp(-16, 16) * 3;
                scroll_console(lines, "wheel", &mut caret, &mut selection);
            }

            // Выделение мышью: нажатие задаёт якорь, перетаскивание расширяет,
            let pressed = mouse.left && !prev_left;
            let released = !mouse.left && prev_left;
            prev_left = mouse.left;
            // Клик — это ввод: оставлять пользователя в прокрученной истории,
            if pressed && console_scrolled() {
                reset_console_view(&mut caret, &mut selection);
            }
            if pressed || (mouse.left && selection.is_active()) {
                // Pixel → cell через реальную сетку: указатель может стоять на
                // обязана остаться внутри модели. Без зажима диапазон
                let (grid_cols, grid_rows) = crate::drivers::framebuffer::console().text_grid();
                let (col, row) =
                    crate::drivers::console_layout::cell_at(mouse.x, mouse.y, grid_cols, grid_rows);
                let cell = caret::Cell { col, row };
                if pressed {
                    selection.clear();
                    selection.begin(cell);
                } else if selection.extend(cell, grid_rows, grid_cols) {
                    selection.paint(console_cols());
                }
            } else if released {
                if let Some(range) = selection.finish() {
                    // Копирование молчит намеренно: это жест мышью, а печать в
                    let text = range.text(console_cols());
                    if !text.is_empty() {
                        clipboard = text;
                    }
                    // Подсветка остаётся после отпускания: она показывает, что
                    selection.paint(console_cols());
                }
            }
            // ВНИМАНИЕ: каретка здесь НЕ стирается. Её стирают функции,
            let mut status_dirty = false;
            if theme::snapshot().status_bar {
                if shell_status_text(&mouse, &mut status_cache) {
                    if let Some((left, right)) = status_cache.as_ref() {
                        crate::drivers::framebuffer::draw_status_bar(left, right);
                        status_dirty = true;
                    }
                }
            } else if status_cache.is_some() {
                // Только что выключили: стереть полосу один раз и запомнить, что
                crate::drivers::framebuffer::with(|fb| {
                    let (w, h) = fb.dimensions();
                    fb.fill_rect(
                        0,
                        h - crate::drivers::framebuffer::STATUS_BAR_HEIGHT,
                        w,
                        crate::drivers::framebuffer::STATUS_BAR_HEIGHT,
                        0,
                    );
                });
                crate::drivers::framebuffer::flush();
                status_cache = None;
            }

            let mut entered = false;
            while let Some(event) = try_read_key_event(&mut decoder) {
                // PageUp/PageDown — клавиши прокрутки консоли; любая другая
                let scroll_key = matches!(event, keys::KeyEvent::PageUp | keys::KeyEvent::PageDown);
                if !scroll_key && console_scrolled() {
                    reset_console_view(&mut caret, &mut selection);
                }
                match event {
                    // Видимое выделение — реальное состояние ввода, а не декор:
                    keys::KeyEvent::Char(c) => {
                        delete_selection(&mut editor, &mut selection);
                        editor.insert(c);
                        redraw_line(&editor, &mut shown, &mut caret);
                    }
                    keys::KeyEvent::Backspace => {
                        if !delete_selection(&mut editor, &mut selection) {
                            editor.delete_back();
                        }
                        redraw_line(&editor, &mut shown, &mut caret);
                    }
                    keys::KeyEvent::Delete => {
                        if !delete_selection(&mut editor, &mut selection) {
                            editor.delete_fwd();
                        }
                        redraw_line(&editor, &mut shown, &mut caret);
                    }
                    // Перемещение курсора меняет только логический курсор;
                    keys::KeyEvent::Left => {
                        selection.clear();
                        editor.move_left();
                    }
                    keys::KeyEvent::Right => {
                        selection.clear();
                        editor.move_right();
                    }
                    keys::KeyEvent::Home => {
                        selection.clear();
                        editor.move_home();
                    }
                    keys::KeyEvent::End => {
                        selection.clear();
                        editor.move_end();
                    }
                    // Вверх: вызвать более старую запись, отложив живую строку (R2.2).
                    keys::KeyEvent::Up => {
                        if let Some(line) = history.recall_prev(editor.buffer()) {
                            editor.set_line(line);
                            redraw_line(&editor, &mut shown, &mut caret);
                        }
                    }
                    // Вниз: вызвать более новую запись или восстановить
                    keys::KeyEvent::Down => {
                        match history.recall_next() {
                            Some(line) => editor.set_line(line),
                            None => editor.set_line(history.saved_line()),
                        }
                        redraw_line(&editor, &mut shown, &mut caret);
                    }
                    keys::KeyEvent::Tab => {
                        handle_tab(&mut editor, &mut shown, &mut caret);
                    }
                    // Enter: завершить строку. Непустые строки записываются
                    keys::KeyEvent::Ctrl('a') => {
                        // Выделить всю строку ввода. Диапазон строится из ширины
                        let line_len = editor.buffer().chars().count();
                        if line_len > 0 {
                            if let Some(cells) = line_cells(&editor) {
                                let cols = console_cols();
                                selection.clear();
                                selection.set_range(
                                    selection::CellRange::new(cells.first, cells.last),
                                    Some((0, line_len)),
                                );
                                selection.paint(cols);
                            }
                        } else {
                            // Пустая строка ввода: Ctrl+A традиционно «выделить
                            // всё». Здесь «всё» — весь видимый вывод, поэтому это
                            // второй (после протяжки сверху донизу), клавиатурный
                            // способ взять Area целиком — в том числе на экране,
                            // где протяжка мышью неудобна. Прокрученный вид — это
                            // история, а не живая сетка: выделение описало бы не
                            // то, что на экране, поэтому сначала вернуться вниз.
                            if console_scrolled() {
                                reset_console_view(&mut caret, &mut selection);
                            }
                            let (cols, rows) = crate::drivers::framebuffer::console().text_grid();
                            if selection.select_area(rows, cols) {
                                selection.paint(cols);
                            }
                        }
                    }
                    keys::KeyEvent::Ctrl('x') => {
                        if let Some(range) = selection.range() {
                            let cols = console_cols();
                            // Предпочесть точные индексы, которые уже знает
                            let idx = selection.known_line_range().or_else(|| {
                                range.line_indices(
                                    prompt_cols(),
                                    cols,
                                    editor.buffer().chars().count(),
                                )
                            });
                            if let Some((from, to)) = idx {
                                let text = range.text(cols);
                                if !text.is_empty() {
                                    clipboard = text;
                                }
                                selection.clear();
                                editor.replace_range(from, to);
                                redraw_line(&editor, &mut shown, &mut caret);
                            }
                        }
                    }
                    keys::KeyEvent::Ctrl('y') | keys::KeyEvent::Ctrl('v') => {
                        if !clipboard.is_empty() {
                            // Многострочный буфер вставляется со свёрткой переводов
                            let text = clipboard.replace('\n', " ");
                            for ch in text.chars() {
                                editor.insert(ch);
                            }
                            redraw_line(&editor, &mut shown, &mut caret);
                        }
                    }
                    keys::KeyEvent::Ctrl(_) | keys::KeyEvent::Escape => {}
                    // Постраничная прокрутка терминала: один экран минус строка
                    keys::KeyEvent::PageUp => {
                        let rows = crate::drivers::framebuffer::console().text_grid().1;
                        scroll_console(
                            rows.saturating_sub(1).max(1) as i32,
                            "pageup",
                            &mut caret,
                            &mut selection,
                        );
                    }
                    keys::KeyEvent::PageDown => {
                        let rows = crate::drivers::framebuffer::console().text_grid().1;
                        scroll_console(
                            -(rows.saturating_sub(1).max(1) as i32),
                            "pagedown",
                            &mut caret,
                            &mut selection,
                        );
                    }
                    keys::KeyEvent::Enter => {
                        crate::kprintln!();
                        crate::fb_println!();
                        if editor.is_empty() {
                            history.reset_nav();
                        } else {
                            history.push(editor.buffer());
                            // Ожидающий вопрос `disk` владеет этой строкой: его
                            if disk::pending() {
                                disk::feed_line(editor.buffer());
                            } else {
                                execute_command(editor.buffer());
                            }
                        }
                        entered = true;
                        break;
                    }
                }
            }

            if entered {
                // Пере-промпт на следующем проходе внешнего цикла; курсор
                caret.erase();
                break;
            }

            // Поставить каретку в клетку логического курсора, мигая по
            if console_scrolled() {
                // Вид перерисовал текстовую область из истории; живая каретка
                caret.reset();
            } else if let Some(cell) = caret_cell(&editor) {
                // `Caret::place` вызывается и при выключенной каретке — с
                let blink = theme::snapshot().caret
                    && caret::Caret::blink_on(crate::task::scheduler::ticks());
                caret.place(cell, blink);
            }
            // Сначала запушить нарисованное за проход, затем нарисовать стрелку
            let _ = status_dirty;
            // Нарисовать стрелку в тот же shadow-кадр и запушить оба сразу:
            crate::drivers::cursor::place_deferred(mouse.x, mouse.y);
            crate::drivers::framebuffer::flush();
        }
    }
}

/// Видимая ширина промпта (`pagh:{cwd}> `) в клетках. Промпт разделяет клетки
fn prompt_cols() -> usize {
    let cwd = path::cwd();
    "pagh:".chars().count() + cwd.chars().count() + "> ".chars().count()
}

/// Ширина консоли в клетках или 0, если framebuffer не инициализировался.
fn console_cols() -> usize {
    crate::drivers::framebuffer::console().text_grid().0
}

/// Строки консоли, которые занимает текущая строка ввода, `(first_row, last_row)`,
fn line_cells(editor: &editor::LineEditor) -> Option<caret::CellRangeCells> {
    let (cols, _rows) = crate::drivers::framebuffer::console().text_grid();
    let (ccol, crow) = crate::drivers::framebuffer::console().cursor_cell()?;
    if cols == 0 {
        return None;
    }
    // Консоль ровно за последним напечатанным символом строки.
    let end = crow * cols + ccol;
    let start = end.checked_sub(editor.buffer().chars().count())?;
    let first_row = start / cols;
    // `Ctrl+A` выделяет весь буфер, поэтому диапазон покрывает целые строки: от
    Some(caret::CellRangeCells {
        first: caret::Cell {
            col: start % cols,
            row: first_row,
        },
        last: caret::Cell {
            col: ccol.saturating_sub(1).max(start % cols),
            row: crow,
        },
    })
}

/// Клетка, в которой должна быть каретка для текущей строки.
fn caret_cell(editor: &editor::LineEditor) -> Option<caret::Cell> {
    let (cols, _rows) = crate::drivers::framebuffer::console().text_grid();
    let console_cell = crate::drivers::framebuffer::console().cursor_cell()?;
    caret::Caret::cell_for(console_cell, editor, cols)
}

/// Read one logical key/text event, merging VT UTF-8 input with physical keys.
fn try_read_key_event(decoder: &mut keys::Decoder) -> Option<keys::KeyEvent> {
    loop {
        match crate::drivers::vtinput::take_input_event_for(crate::drivers::session::current()) {
            Some(crate::drivers::vt_text::Event::Text(ch)) => {
                return Some(keys::KeyEvent::Char(ch));
            }
            Some(crate::drivers::vt_text::Event::Scancode(scancode)) => {
                if let Some(event) = decoder.feed(scancode) {
                    return Some(event);
                }
                continue;
            }
            None => {}
        }
        let scancode = crate::drivers::ps2_kbd::take_scancode()?;
        if let Some(event) = decoder.feed(scancode) {
            return Some(event);
        }
    }
}

/// Показывает ли консоль историю вместо живого низа.
fn console_scrolled() -> bool {
    crate::drivers::framebuffer::scroll_state().0 > 0
}

/// Прокрутить вид консоли на `delta` строк (положительное = старее) и
fn scroll_console(
    delta: i32,
    source: &str,
    caret: &mut caret::Caret,
    selection: &mut selection::Selection,
) {
    // Сначала перерисовать: это затирает полосу каретки или подсветку выделения
    if !crate::drivers::framebuffer::scroll_view(delta) {
        return;
    }
    caret.reset();
    selection.clear();
    let (view, history) = crate::drivers::framebuffer::scroll_state();
    let top = crate::drivers::framebuffer::scroll_top_text().unwrap_or_default();
    crate::kprintln!(
        "[DIAG] console scroll {} view={} history={} top=\"{}\"",
        source,
        view,
        history,
        top
    );
}

/// Вернуть консоль к живому низу (клик, Escape или набор).
/// перерис владеет модуль темы.
fn reset_console_view(caret: &mut caret::Caret, selection: &mut selection::Selection) {
    caret.reset();
    selection.clear();
    if !crate::drivers::framebuffer::scroll_reset() {
        return;
    }
    if theme::snapshot().wallpaper != theme::Wallpaper::None {
        theme::repaint();
    }
    crate::kprintln!("[DIAG] console scroll reset");
}

/// Текст status bar для текущего состояния или `None`, если он повторил бы
fn shell_status_text(
    mouse: &crate::drivers::ps2_mouse::MouseState,
    cached: &mut Option<(alloc::string::String, alloc::string::String)>,
) -> bool {
    // Две половины живут в `theme`, потому что смена темы должна перерисовывать
    let next = (theme::status_left(), theme::status_right(mouse));
    if cached.as_ref() == Some(&next) {
        return false;
    }
    *cached = Some(next);
    true
}
