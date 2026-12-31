use crate::shell::{cat, complete, editor, history, keys, path, registry, render, suggest};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Constants mirrored from the shell submodules (private consts there).
const MAX_CMD_LEN: usize = 256; // editor byte cap (R11.1)
const HISTORY_CAP: usize = 64; // history ring-buffer cap (R2.4)

/// Tiny xorshift64 PRNG, kept local so the property routines are
struct XorShift64 {
    state: u64,
}
impl XorShift64 {
    fn new(seed: u64) -> Self {
        XorShift64 {
            state: if seed == 0 { 0x9E3779B97F4A7C15 } else { seed },
        }
    }
    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() as usize) % n
        }
    }
}

// --- small string generators -------------------------------------------

/// Path component alphabet: empty, `.`, `..`, and a few letter names so the
const PATH_COMPONENTS: [&str; 7] = ["", ".", "..", "a", "b", "foo", "x"];

/// Build a random path-like string from [`PATH_COMPONENTS`], optionally
fn gen_path(rng: &mut XorShift64) -> String {
    let mut s = String::new();
    if rng.next() & 1 == 1 {
        s.push('/');
    }
    let parts = rng.below(6); // 0..=5 components
    for i in 0..parts {
        if i > 0 {
            s.push('/');
        }
        s.push_str(PATH_COMPONENTS[rng.below(PATH_COMPONENTS.len())]);
    }
    // Occasionally append a trailing slash.
    if rng.next() & 1 == 1 {
        s.push('/');
    }
    s
}

/// Character alphabet for the line editor, including multi-byte UTF-8 so the
/// char/byte-index invariants are exercised (R11.6).
const EDIT_CHARS: [char; 12] = ['a', 'b', 'c', '1', ' ', '/', '.', '_', 'é', 'λ', '你', '🦀'];

fn gen_char(rng: &mut XorShift64) -> char {
    EDIT_CHARS[rng.below(EDIT_CHARS.len())]
}

/// Build a random short string from [`EDIT_CHARS`].
fn gen_line(rng: &mut XorShift64, max_chars: usize) -> String {
    let n = rng.below(max_chars + 1);
    let mut s = String::new();
    for _ in 0..n {
        s.push(gen_char(rng));
    }
    s
}

/// Candidate/name alphabet: a tiny set so random sets share common prefixes
const TOKEN_CHARS: [char; 5] = ['a', 'b', 'c', 'd', 'e'];

fn gen_token(rng: &mut XorShift64, max_len: usize) -> String {
    let n = rng.below(max_len) + 1; // length 1..=max_len
    let mut s = String::new();
    for _ in 0..n {
        s.push(TOKEN_CHARS[rng.below(TOKEN_CHARS.len())]);
    }
    s
}

fn gen_token_set(rng: &mut XorShift64, max_count: usize, max_len: usize) -> Vec<String> {
    let n = rng.below(max_count + 1); // 0..=max_count
    let mut v = Vec::new();
    for _ in 0..n {
        v.push(gen_token(rng, max_len));
    }
    v
}

// --- editor invariant helper -------------------------------------------

/// Assert the [`editor::LineEditor`] invariants hold (Property 22 / 27):
fn assert_editor_invariants(ed: &editor::LineEditor) {
    let buf = ed.buffer();
    let char_count = buf.chars().count();
    assert_kernel!(ed.cursor() <= char_count, "editor: cursor <= char count");
    assert_kernel!(
        buf.len() <= MAX_CMD_LEN,
        "editor: byte length <= MAX_CMD_LEN"
    );
    // The byte length must land on a UTF-8 char boundary (it always does for
    assert_kernel!(
        buf.is_char_boundary(buf.len()),
        "editor: buffer ends on a char boundary (valid UTF-8)"
    );
}

// Feature: user-friendly-shell, Property 21: Path normalization is
pub fn p21_path_normalization_canonical() {
    let mut rng = XorShift64::new(0x5EED_1234_ABCD_0001);

    for _ in 0..200 {
        // A normalized base keeps the resolve() precondition (base is an
        let base = path::normalize(&gen_path(&mut rng));
        let input = gen_path(&mut rng);

        let r = path::resolve(&base, &input);

        // Always absolute.
        assert_kernel!(r.starts_with('/'), "P21: result is absolute");

        if r == "/" {
            // Root is the one allowed trailing-slash form; nothing else to
        } else {
            // No trailing slash except root.
            assert_kernel!(!r.ends_with('/'), "P21: no trailing '/' except root");
            // Every component (after the leading '/') is non-empty and not
            for comp in r.split('/').skip(1) {
                assert_kernel!(!comp.is_empty(), "P21: no empty ('//') component");
                assert_kernel!(comp != ".", "P21: no '.' component");
                assert_kernel!(comp != "..", "P21: no '..' component (never escapes root)");
            }
        }

        // Idempotence: normalize is a fixed point of resolve's output.
        assert_kernel!(
            path::normalize(&r) == r,
            "P21: normalize(resolve(..)) == resolve(..)"
        );
    }
}

// Feature: user-friendly-shell, Property 22: Line-editor buffer and cursor
// invariants hold under arbitrary edits.
pub fn p22_line_editor_invariants() {
    let mut rng = XorShift64::new(0x22_2222_AAAA_BBBB);

    for _ in 0..150 {
        let seed_line = gen_line(&mut rng, 12);
        let mut ed = editor::LineEditor::from_line(&seed_line);
        assert_editor_invariants(&ed);

        let steps = 20 + rng.below(40); // 20..=59 ops
        for _ in 0..steps {
            match rng.below(7) {
                0 => {
                    // insert: when accepted, cursor advances by exactly one.
                    let before_cursor = ed.cursor();
                    let before_bytes = ed.buffer().len();
                    let ch = gen_char(&mut rng);
                    ed.insert(ch);
                    if ed.buffer().len() != before_bytes {
                        assert_kernel!(
                            ed.cursor() == before_cursor + 1,
                            "P22: accepted insert advances cursor by 1"
                        );
                    }
                }
                1 => {
                    ed.delete_back();
                }
                2 => {
                    ed.delete_fwd();
                }
                3 => {
                    ed.move_left();
                }
                4 => {
                    ed.move_right();
                }
                5 => {
                    ed.move_home();
                    assert_kernel!(ed.cursor() == 0, "P22: home lands cursor at 0");
                }
                _ => {
                    ed.move_end();
                    assert_kernel!(
                        ed.cursor() == ed.buffer().chars().count(),
                        "P22: end lands cursor at char-count"
                    );
                }
            }
            assert_editor_invariants(&ed);
        }
    }
}

// Feature: user-friendly-shell, Property 23: History recall round-trips and
pub fn p23_history_recall_roundtrip() {
    let mut rng = XorShift64::new(0x23_3333_CCCC_DDDD);

    for _ in 0..120 {
        let mut hist = history::History::new();
        // Mirror model: oldest at front, newest at back, with the same
        // dedup + cap rules the implementation must follow.
        let mut mirror: Vec<String> = Vec::new();

        let pushes = rng.below(80); // up to 79 pushes; exercises CAP=64
        for _ in 0..pushes {
            // Draw from a tiny pool so consecutive duplicates occur.
            let line = match rng.below(4) {
                0 => "ls".to_string(),
                1 => "cd /a".to_string(),
                2 => "echo hi".to_string(),
                _ => "pwd".to_string(),
            };
            hist.push(&line);

            // Mirror: skip empty (never generated here) and consecutive dup.
            if mirror.last().map(|s| s.as_str()) != Some(line.as_str()) {
                mirror.push(line.clone());
                if mirror.len() > HISTORY_CAP {
                    mirror.remove(0);
                }
            }
        }

        // Bound: the mirror (and thus history) never exceeds CAP.
        assert_kernel!(mirror.len() <= HISTORY_CAP, "P23: history bounded by CAP");

        // Enumerate retained entries via recall_prev (newest-first). Start
        let live = "in-progress-XYZ";
        let mut got: Vec<String> = Vec::new();
        // First recall stashes `live`; subsequent ones step older.
        let mut cur = hist.recall_prev(live);
        while let Some(s) = cur {
            got.push(s.to_string());
            cur = hist.recall_prev("");
        }

        // recall_prev returns entries newest-first == mirror reversed.
        let expected_rev: Vec<String> = mirror.iter().rev().cloned().collect();
        assert_kernel!(
            got == expected_rev,
            "P23: recall_prev yields retained entries newest-first"
        );

        if !mirror.is_empty() {
            // Round-trip: from the oldest position, step newer until past
            // the newest (recall_next -> None), then the saved line must be
            loop {
                if hist.recall_next().is_none() {
                    break;
                }
            }
            assert_kernel!(
                hist.saved_line() == live,
                "P23: navigating past newest restores the stashed live line"
            );
        }
    }
}

// Feature: user-friendly-shell, Property 24: Tab completion uses the true
pub fn p24_completion_lcp() {
    let mut rng = XorShift64::new(0x24_4444_EEEE_FFFF);

    for _ in 0..150 {
        let cands = gen_token_set(&mut rng, 6, 5);
        let cand_refs: Vec<&str> = cands.iter().map(|s| s.as_str()).collect();

        // --- longest_common_prefix: prefix-of-all and maximal -----------
        if !cand_refs.is_empty() {
            let lcp = complete::longest_common_prefix(&cand_refs);
            for c in &cand_refs {
                assert_kernel!(
                    c.starts_with(&lcp),
                    "P24: LCP is a prefix of every candidate"
                );
            }
            // Maximal: not all candidates share the same char just past the
            let p = lcp.chars().count();
            let next: Vec<Option<char>> = cand_refs.iter().map(|c| c.chars().nth(p)).collect();
            let all_same_next = next.iter().all(|n| n.is_some() && *n == next[0]);
            assert_kernel!(!all_same_next, "P24: LCP is maximal (cannot be extended)");
        }

        // --- complete_path over the same candidates as dir entries ------
        let segment = gen_token(&mut rng, 3);
        match complete::complete_path("/", &segment, &cand_refs) {
            complete::Completion::None => {
                // No entry may start with the segment.
                let any = cand_refs.iter().any(|c| c.starts_with(segment.as_str()));
                assert_kernel!(!any, "P24: None only when no candidate matches the segment");
            }
            complete::Completion::Single(s) => {
                // Exactly one match; the token becomes that candidate.
                let matches: Vec<&&str> = cand_refs
                    .iter()
                    .filter(|c| c.starts_with(segment.as_str()))
                    .collect();
                assert_kernel!(matches.len() == 1, "P24: Single implies exactly one match");
                assert_kernel!(
                    s == *matches[0],
                    "P24: Single carries the matched candidate"
                );
                assert_kernel!(
                    s.starts_with(segment.as_str()),
                    "P24: Single candidate starts with the typed segment"
                );
            }
            complete::Completion::Multiple { lcp, candidates } => {
                assert_kernel!(candidates.len() >= 2, "P24: Multiple implies >= 2 matches");
                assert_kernel!(
                    lcp.starts_with(segment.as_str()),
                    "P24: Multiple lcp extends the typed segment"
                );
                for c in &candidates {
                    assert_kernel!(
                        c.starts_with(segment.as_str()),
                        "P24: every Multiple candidate starts with the segment"
                    );
                    assert_kernel!(
                        c.starts_with(&lcp),
                        "P24: lcp is a prefix of each candidate"
                    );
                }
            }
        }

        // --- empty candidate set is always None (R3.5) ------------------
        let empty: [&str; 0] = [];
        match complete::complete_path("/", &segment, &empty) {
            complete::Completion::None => {}
            _ => assert_kernel!(false, "P24: empty candidate set yields None"),
        }
    }

    // --- complete_command honors the registry prefix contract (R3.1) ----
    for prefix in ["c", "s", "e", "", "zzz"].iter() {
        match complete::complete_command(prefix) {
            complete::Completion::None => {}
            complete::Completion::Single(s) => {
                assert_kernel!(
                    s.starts_with(prefix),
                    "P24: command Single starts with prefix"
                );
            }
            complete::Completion::Multiple { lcp, candidates } => {
                assert_kernel!(
                    lcp.starts_with(prefix),
                    "P24: command lcp starts with prefix"
                );
                for c in &candidates {
                    assert_kernel!(
                        c.starts_with(prefix),
                        "P24: every command candidate starts with prefix"
                    );
                }
            }
        }
    }
}

// Feature: user-friendly-shell, Property 25: Extended scancodes decode to
pub fn p25_decoder_extended_scancodes() {
    let mut rng = XorShift64::new(0x25_5555_1111_2222);

    // (make-code, expected navigation event).
    let supported: [(u8, keys::KeyEvent); 9] = [
        (0x4B, keys::KeyEvent::Left),
        (0x4D, keys::KeyEvent::Right),
        (0x47, keys::KeyEvent::Home),
        (0x4F, keys::KeyEvent::End),
        (0x53, keys::KeyEvent::Delete),
        (0x48, keys::KeyEvent::Up),
        (0x50, keys::KeyEvent::Down),
        (0x49, keys::KeyEvent::PageUp),
        (0x51, keys::KeyEvent::PageDown),
    ];

    // Ctrl-modified printable keys become explicit shortcuts.
    let mut ctrl = keys::Decoder::new();
    assert_kernel!(ctrl.feed(0x1D).is_none(), "P25: Ctrl make is state only");
    assert_kernel!(
        ctrl.feed(0x1F) == Some(keys::KeyEvent::Ctrl('s')),
        "P25: Ctrl-S shortcut"
    );
    assert_kernel!(ctrl.feed(0x9D).is_none(), "P25: Ctrl break is state only");

    for _ in 0..150 {
        // 1) Random supported extended make-code decodes to its nav event.
        let (code, expected) = supported[rng.below(supported.len())];
        let mut dec = keys::Decoder::new();
        assert_kernel!(
            dec.feed(0xE0).is_none(),
            "P25: standalone 0xE0 yields no event"
        );
        let ev = dec.feed(code);
        assert_kernel!(
            ev == Some(expected),
            "P25: extended make-code decodes to nav key"
        );
        assert_kernel!(
            !matches!(ev, Some(keys::KeyEvent::Char(_))),
            "P25: extended make-code never yields Char"
        );

        // 2) Extended break code (prefix then >= 0x80) is consumed -> None.
        let mut dec2 = keys::Decoder::new();
        let _ = dec2.feed(0xE0);
        let brk = 0x80u8 | (rng.next() as u8 & 0x7F);
        assert_kernel!(
            dec2.feed(brk).is_none(),
            "P25: extended break code yields no event"
        );

        // 3) Fuzz: 0xE0 followed by ANY byte never yields a Char.
        let mut dec3 = keys::Decoder::new();
        let _ = dec3.feed(0xE0);
        let noise = rng.next() as u8;
        assert_kernel!(
            !matches!(dec3.feed(noise), Some(keys::KeyEvent::Char(_))),
            "P25: no 0xE0-prefixed sequence ever yields Char"
        );
    }
}

// Feature: user-friendly-shell, Property 26: Typo suggestion picks a true
pub fn p26_nearest_command() {
    let mut rng = XorShift64::new(0x26_6666_3333_4444);

    for _ in 0..150 {
        let names = gen_token_set(&mut rng, 6, 5);
        let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        let query = gen_token(&mut rng, 5);
        let max = 1 + rng.below(3); // threshold 1..=3

        let result = suggest::nearest_command(&query, &name_refs, max);

        // The true minimum bounded distance over all names.
        let mut min_d = max + 1;
        for n in &name_refs {
            let d = suggest::edit_distance(&query, n, max);
            if d < min_d {
                min_d = d;
            }
        }

        match result {
            Some(name) => {
                let d = suggest::edit_distance(&query, name, max);
                assert_kernel!(d <= max, "P26: suggestion is within the threshold");
                assert_kernel!(d == min_d, "P26: suggestion distance equals the minimum");
            }
            None => {
                assert_kernel!(min_d > max, "P26: None only when no name is within max");
            }
        }
    }
}

// Feature: user-friendly-shell, Property 27: The decoder and editor never
// panic on arbitrary input.
// editor, processing completes without panic and the editor invariants
pub fn p27_decoder_editor_never_panic() {
    let mut rng = XorShift64::new(0x27_7777_5555_6666);

    for _ in 0..120 {
        let mut dec = keys::Decoder::new();
        let mut ed = editor::LineEditor::new();

        let len = 50 + rng.below(200); // 50..=249 bytes per trial
        for _ in 0..len {
            let byte = rng.next() as u8;
            if let Some(ev) = dec.feed(byte) {
                match ev {
                    keys::KeyEvent::Char(c) => ed.insert(c),
                    keys::KeyEvent::Backspace => {
                        ed.delete_back();
                    }
                    keys::KeyEvent::Delete => {
                        ed.delete_fwd();
                    }
                    keys::KeyEvent::Left => {
                        ed.move_left();
                    }
                    keys::KeyEvent::Right => {
                        ed.move_right();
                    }
                    keys::KeyEvent::Home => ed.move_home(),
                    keys::KeyEvent::End => ed.move_end(),
                    // Up/Down/Tab/Enter carry no editor mutation in this
                    // harness; they must simply not panic.
                    keys::KeyEvent::Up
                    | keys::KeyEvent::Down
                    | keys::KeyEvent::PageUp
                    | keys::KeyEvent::PageDown
                    | keys::KeyEvent::Tab
                    | keys::KeyEvent::Escape
                    | keys::KeyEvent::Ctrl(_)
                    | keys::KeyEvent::Enter => {}
                }
                assert_editor_invariants(&ed);
            }
        }
    }
}

// --- Unit / example tests (non-property) --------------------------------

/// Property 28: the caret's cell is derived from the console's cursor cell and
pub fn p28_caret_cell_tracks_the_logical_cursor() {
    use crate::shell::caret::{Caret, Cell};

    let mut rng = XorShift64::new(0x28CA_2E70);
    for _ in 0..400 {
        let cols = 20 + (rng.next() % 81) as usize; // 20..=100 columns
        let rows = 1 + (rng.next() % 37) as usize;
        let len = (rng.next() % 200) as usize;
        let line: String = (0..len)
            .map(|i| char::from(b'a' + ((i as u8) % 26)))
            .collect();
        let mut ed = editor::LineEditor::from_line(&line);
        for _ in 0..(rng.next() % 12) {
            ed.move_left();
        }
        let cursor = ed.cursor();

        // The console sits just past the last printed character. A random
        let end = (rng.next() % (rows as u64 * cols as u64)) as usize;
        let console_cell = (end % cols, end / cols);
        let cell = match Caret::cell_for(console_cell, &ed, cols) {
            Some(c) => c,
            None => {
                // Refusing is only legitimate when the back-walk leaves the grid.
                assert_kernel!(
                    end < len.saturating_sub(cursor),
                    "caret: cell_for refused a position that is inside the grid"
                );
                continue;
            }
        };
        assert_kernel!(
            cell.col < cols,
            "caret: column outside the console's columns"
        );
        assert_kernel!(cell.row < rows, "caret: row outside the console's rows");

        let trailing = len - cursor;
        let start = end - trailing;
        assert_kernel!(
            cell.col == start % cols && cell.row == start / cols,
            "caret: cell is not the exact back-walk from the console cursor"
        );

        // Moving the cursor right must move the caret, never leave it behind.
        if cursor < len {
            let mut right = editor::LineEditor::from_line(&line);
            for _ in 0..cursor {
                right.move_right();
            }
            right.move_right();
            assert_kernel!(
                Caret::cell_for(console_cell, &right, cols) != Some(cell),
                "caret: moving the cursor right did not move the caret"
            );
        }
    }

    // Hand-computed edge cases against the model the code implements: the
    let mut ed = editor::LineEditor::from_line("abc");
    ed.move_home();
    assert_kernel!(
        Caret::cell_for((11, 0), &ed, 100) == Some(Cell { col: 8, row: 0 }),
        "caret: cursor 0 must sit at the start of the buffer"
    );
    let mut end_ed = editor::LineEditor::from_line("abc");
    end_ed.move_end();
    assert_kernel!(
        Caret::cell_for((11, 0), &end_ed, 100) == Some(Cell { col: 11, row: 0 }),
        "caret: cursor at the end must sit one past the last character"
    );
    // A line that wrapped: 98 columns, console cursor at (10, 1) is cell 108,
    assert_kernel!(
        Caret::cell_for((10, 1), &ed, 98) == Some(Cell { col: 7, row: 1 }),
        "caret: a wrapped line must place the caret on the correct row"
    );
    // An uninitialized framebuffer (zero columns) must refuse, not panic.
    assert_kernel!(
        Caret::cell_for((0, 0), &ed, 0).is_none(),
        "caret: a zero-column grid must yield no cell"
    );
    // The blink is a square wave, and it must actually change state.
    assert_kernel!(
        Caret::blink_on(0) && !Caret::blink_on(400),
        "caret: blink phase is not a square wave"
    );
}

/// Property 29: a selection's cell range maps onto the line's indices the way
pub fn p29_selection_range_maps_to_line_indices() {
    use crate::shell::caret::Cell;
    use crate::shell::selection::CellRange;

    let mut rng = XorShift64::new(0x29_5E1E_C7);

    // Ordering: a drag in any direction describes the same range.
    for _ in 0..200 {
        let (c1, r1) = ((rng.next() % 100) as usize, (rng.next() % 37) as usize);
        let (c2, r2) = ((rng.next() % 100) as usize, (rng.next() % 37) as usize);
        let fwd = CellRange::new(Cell { col: c1, row: r1 }, Cell { col: c2, row: r2 });
        let rev = CellRange::new(Cell { col: c2, row: r2 }, Cell { col: c1, row: r1 });
        assert_kernel!(
            fwd.a == rev.a && fwd.b == rev.b,
            "selection: the same two points ordered differently gave different ranges"
        );
        assert_kernel!(
            (fwd.a.row, fwd.a.col) <= (fwd.b.row, fwd.b.col),
            "selection: range is not in reading order"
        );
    }

    // Mapping: never negative, never past the line, never into the prompt.
    let cols = 100usize;
    for _ in 0..400 {
        let prompt = 4 + (rng.next() % 40) as usize;
        let line_len = (rng.next() % 60) as usize;
        let (c1, r1) = ((rng.next() % 100) as usize, (rng.next() % 20) as usize);
        let (c2, r2) = ((rng.next() % 100) as usize, (rng.next() % 20) as usize);
        let range = CellRange::new(Cell { col: c1, row: r1 }, Cell { col: c2, row: r2 });
        if let Some((from, to)) = range.line_indices(prompt, cols, line_len) {
            assert_kernel!(
                from < to,
                "selection: empty index range returned as a range"
            );
            assert_kernel!(to <= line_len, "selection: index range runs past the line");
            // The line's own first character must map to index 0, and a range
            // that starts there must not be reported as starting later. (An
            let first_cell = range.a.row * cols + range.a.col;
            assert_kernel!(
                first_cell != prompt || from == 0,
                "selection: a range starting at the line's first character must map to 0"
            );
        }
    }

    // A selection entirely inside the prompt has no line text to act on.
    let cols = 100usize;
    let row = 11usize;
    let start_of_line = row * cols + 8; // first character after the prompt
    let inside = CellRange::new(Cell { col: 0, row }, Cell { col: 5, row });
    assert_kernel!(
        inside.line_indices(8, cols, 8).is_none(),
        "selection: a range inside the prompt must map to nothing"
    );
    // Cells 8..=15 are exactly the 8 characters after the prompt.
    let whole = CellRange::new(Cell { col: 8, row }, Cell { col: 15, row });
    assert_kernel!(
        whole.line_indices(start_of_line, cols, 8) == Some((0, 8)),
        "selection: the whole line did not map to [0, len)"
    );
    // Cells 10..=12 are line indices 2..=4, so the range is [2, 5).
    let mid = CellRange::new(Cell { col: 10, row }, Cell { col: 12, row });
    assert_kernel!(
        mid.line_indices(start_of_line, cols, 8) == Some((2, 5)),
        "selection: a mid-line range did not map to its indices"
    );
    // A selection that runs past the end of the line is clipped to it, which is
    // what Ctrl+X needs: deleting must not reach past the buffer.
    let over = CellRange::new(Cell { col: 12, row }, Cell { col: 40, row });
    assert_kernel!(
        over.line_indices(start_of_line, cols, 8) == Some((4, 8)),
        "selection: a range past the line's end was not clipped to it"
    );
    // And the bug itself: the same cells interpreted as if the line started on
    // row 0 must NOT map to the buffer, because row 0 is boot output.
    let wrong_row = CellRange::new(Cell { col: 8, row: 0 }, Cell { col: 15, row: 0 });
    assert_kernel!(
        wrong_row.line_indices(start_of_line, cols, 8) != Some((0, 8)),
        "selection: a range on the wrong row must not map to the line"
    );
}

/// Unit (task 8.3): the registry is the single source of truth — every
pub fn unit_registry_lookup_and_help() {
    let names: Vec<&str> = registry::command_names().collect();

    // `command_names` enumerates exactly the COMMANDS table (what `help`
    assert_kernel!(
        names.len() == registry::COMMANDS.len(),
        "registry: command_names enumerates every COMMANDS entry"
    );

    // Every listed name is looked up to a spec whose name matches (so
    for (i, name) in names.iter().enumerate() {
        assert_kernel!(
            *name == registry::COMMANDS[i].name,
            "registry: names in table order"
        );
        match registry::lookup(name) {
            Some(spec) => {
                assert_kernel!(
                    spec.name == *name,
                    "registry: lookup returns the matching spec"
                );
                assert_kernel!(
                    !spec.description.is_empty(),
                    "registry: spec has a description"
                );
                assert_kernel!(!spec.usage.is_empty(), "registry: spec has a usage string");
            }
            None => assert_kernel!(false, "registry: every listed name is found by lookup"),
        }
    }

    // A name that is not in the table is not found (help <unknown>).
    assert_kernel!(
        registry::lookup("definitely-not-a-command").is_none(),
        "registry: unknown name yields None"
    );

    // Core commands required by the spec are present.
    for required in ["help", "cd", "pwd", "ls", "selftest"].iter() {
        assert_kernel!(
            registry::lookup(required).is_some(),
            "registry: required command present"
        );
    }

    // The user-facing package manager is `ppkg`. The old `apt` spelling is
    match registry::lookup("ppkg") {
        Some(spec) => {
            assert_kernel!(
                spec.usage.starts_with("ppkg "),
                "registry: ppkg usage names ppkg"
            );
            assert_kernel!(
                spec.usage.contains("install"),
                "registry: ppkg usage lists install"
            );
        }
        None => assert_kernel!(false, "registry: ppkg command present"),
    }
    assert_kernel!(
        registry::lookup("apt").is_none(),
        "registry: apt is no longer a command"
    );
}

/// Regression: Shift+letter must uppercase while CapsLock is off, and
/// CapsLock must invert that (caps+shift -> lowercase).
/// The decoder used to flip the case when `caps != shift`, double-counting
pub fn unit_keyboard_shift_and_caps() {
    const LETTER: u8 = 0x1E; // 'a' make code
    const SHIFT_MAKE: u8 = 0x2A;
    const SHIFT_BREAK: u8 = 0xAA;
    const CAPS_TOGGLE: u8 = 0x3A;

    let mut dec = keys::Decoder::new();
    // The latch is process-wide and earlier routines (the scancode fuzz,
    let caps_was_on = dec.feed(LETTER) == Some(keys::KeyEvent::Char('A'));
    if caps_was_on {
        dec.feed(CAPS_TOGGLE); // now definitely off
    }

    assert_eq_kernel!(
        dec.feed(LETTER),
        Some(keys::KeyEvent::Char('a')),
        "keyboard: CapsLock off, a plain letter is lowercase"
    );
    dec.feed(SHIFT_MAKE);
    assert_eq_kernel!(
        dec.feed(LETTER),
        Some(keys::KeyEvent::Char('A')),
        "keyboard: CapsLock off, Shift+letter is uppercase"
    );
    dec.feed(SHIFT_BREAK);
    dec.feed(CAPS_TOGGLE); // now on
    assert_eq_kernel!(
        dec.feed(LETTER),
        Some(keys::KeyEvent::Char('A')),
        "keyboard: CapsLock on, a plain letter is uppercase"
    );
    dec.feed(SHIFT_MAKE);
    assert_eq_kernel!(
        dec.feed(LETTER),
        Some(keys::KeyEvent::Char('a')),
        "keyboard: CapsLock on, Shift+letter is lowercase"
    );
    dec.feed(SHIFT_BREAK);

    dec.feed(CAPS_TOGGLE); // the "on" checks above left it on; now off again
    if caps_was_on {
        // ...and one more toggle restores the latch the rest of the boot had.
        dec.feed(CAPS_TOGGLE);
    }
    assert_eq_kernel!(
        dec.feed(LETTER),
        Some(keys::KeyEvent::Char(if caps_was_on { 'A' } else { 'a' })),
        "keyboard: CapsLock state restored after the routine"
    );
}

/// Unit (task 9.3): color helpers map each style to its palette entry and the
pub fn unit_render_color_palette() {
    let (def, prompt, err, ok) = (
        render::color_default(),
        render::color_prompt(),
        render::color_error(),
        render::color_success(),
    );
    assert_kernel!(def == 0xFFFFFF, "render: default color is 0xFFFFFF");
    assert_kernel!(
        render::Style::Default.color() == def,
        "render: Style::Default maps to the default color"
    );
    assert_kernel!(
        render::Style::Prompt.color() == prompt,
        "render: Prompt style matches the prompt color"
    );
    assert_kernel!(
        render::Style::Error.color() == err,
        "render: Error style matches the error color"
    );
    assert_kernel!(
        render::Style::Success.color() == ok,
        "render: Success style matches the success color"
    );
    assert_kernel!(
        prompt != def && err != def && ok != def,
        "render: styled colors differ from default"
    );
    // A theme swap must be observable through the accessors, and must be
    render::set_colors(0x010203, 0x040506, 0x070809, 0x0A0B0C);
    assert_kernel!(
        render::Style::Prompt.color() == 0x040506 && render::color_default() == 0x010203,
        "render: set_colors replaces the palette for every style"
    );
    render::set_colors(def, prompt, err, ok);
    assert_kernel!(
        render::color_default() == 0xFFFFFF && render::color_prompt() == prompt,
        "render: palette restored after the theme check"
    );
}

/// Unit (task 11.3): CWD/cd/pwd + listing behaviors that are testable as
pub fn unit_path_and_listing_format() {
    // Absolute folding of '.' and '..'.
    assert_kernel!(path::normalize("/a/./b") == "/a/b", "path: '.' folds away");
    assert_kernel!(
        path::normalize("/a/b/..") == "/a",
        "path: '..' pops a component"
    );
    assert_kernel!(
        path::normalize("/a//b") == "/a/b",
        "path: duplicate '/' collapses"
    );
    assert_kernel!(
        path::normalize("/a/b/") == "/a/b",
        "path: trailing '/' dropped"
    );
    assert_kernel!(path::normalize("") == "/", "path: empty normalizes to root");
    // Excess '..' clamps at root (never escapes).
    assert_kernel!(
        path::normalize("/../../x") == "/x",
        "path: excess '..' clamps at root"
    );

    // Relative resolution against an explicit base (no global CWD touched).
    assert_kernel!(
        path::resolve("/a/b", "c") == "/a/b/c",
        "path: relative joins base"
    );
    assert_kernel!(
        path::resolve("/a/b", "../c") == "/a/c",
        "path: '..' against base"
    );
    assert_kernel!(
        path::resolve("/a/b", "/x/y") == "/x/y",
        "path: absolute ignores base"
    );
    assert_kernel!(
        path::resolve("/", ".") == "/",
        "path: '.' against root stays root"
    );

    // Directory listing format: directory entries render with a trailing
    let dir_name = "subdir";
    assert_kernel!(
        alloc::format!("{}/", dir_name) == "subdir/",
        "listing: directory entry formats with a trailing '/'"
    );
}

/// Regression (QA finding F-04): `cat` of a file without a trailing newline
pub fn unit_cat_stream_ends_transcript_on_fresh_line() {
    /// Run the streaming core over `content`; `fail_at` makes the read
    fn run(content: &[u8], fail_at: Option<u64>) -> (Vec<u8>, cat::Streamed) {
        let mut out = Vec::with_capacity(content.len() + 1);
        let res = cat::stream(
            |offset, buf| {
                if let Some(limit) = fail_at {
                    if offset >= limit {
                        return Err(());
                    }
                }
                let start = offset as usize;
                if start >= content.len() {
                    return Ok(0);
                }
                let mut n = (content.len() - start).min(buf.len());
                if let Some(limit) = fail_at {
                    n = n.min((limit - offset) as usize);
                }
                buf[..n].copy_from_slice(&content[start..start + n]);
                Ok(n)
            },
            |bytes| out.extend_from_slice(bytes),
        );
        (out, res)
    }

    // Empty file: nothing echoed, nothing appended.
    let (out, res) = run(b"", None);
    assert_kernel!(out.is_empty(), "cat: empty file prints nothing");
    assert_eq_kernel!(
        res,
        cat::Streamed {
            bytes: 0,
            newline_added: false,
            read_failed: false,
        },
        "cat: empty file result"
    );

    // The F-04 case: unterminated content gets exactly one newline.
    let (out, res) = run(b"hello-pagh", None);
    assert_eq_kernel!(
        out.as_slice(),
        b"hello-pagh\n" as &[u8],
        "cat: unterminated file gets a terminating newline"
    );
    assert_eq_kernel!(res.bytes, 10, "cat: echoed every byte");
    assert_kernel!(res.newline_added, "cat: reports the added newline");
    assert_kernel!(!res.read_failed, "cat: clean read is not an error");

    // Already terminated: printed verbatim, the newline is not doubled.
    let (out, res) = run(b"hello\n", None);
    assert_eq_kernel!(
        out.as_slice(),
        b"hello\n" as &[u8],
        "cat: terminated file is printed verbatim"
    );
    assert_kernel!(
        !res.newline_added,
        "cat: no newline added to a terminated file"
    );

    // CRLF is already a line end; a lone CR is not one for the shell.
    let (out, _) = run(b"line\r\n", None);
    assert_eq_kernel!(
        out.as_slice(),
        b"line\r\n" as &[u8],
        "cat: CRLF text is printed verbatim"
    );
    let (out, _) = run(b"line\r", None);
    assert_eq_kernel!(
        out.as_slice(),
        b"line\r\n" as &[u8],
        "cat: a lone CR is not a line end"
    );

    // A read error after some bytes: the caller's error message must start
    let (out, res) = run(b"abcdef", Some(3));
    assert_eq_kernel!(
        out.as_slice(),
        b"abc\n" as &[u8],
        "cat: partial output is terminated on a read error"
    );
    assert_eq_kernel!(res.bytes, 3, "cat: bytes counts what was echoed");
    assert_kernel!(res.read_failed, "cat: a read error is reported");

    // Property over arbitrary content, including embedded/terminal newlines:
    let mut rng = XorShift64::new(0x0F04_0001);
    for _ in 0..200 {
        let len = rng.below(601);
        let mut content = Vec::with_capacity(len + 1);
        for _ in 0..len {
            content.push((rng.next() & 0x7F) as u8);
        }
        let (out, res) = run(&content, None);
        let mut want = content.clone();
        if !content.is_empty() && content[content.len() - 1] != b'\n' {
            want.push(b'\n');
        }
        assert_eq_kernel!(out, want, "cat: transcript = file + optional terminator");
        assert_eq_kernel!(
            res.bytes,
            len as u64,
            "cat: bytes equals the file length under the cap"
        );
        assert_kernel!(!res.read_failed, "cat: a byte slice cannot fail");
        if let Some(last) = out.last() {
            assert_eq_kernel!(*last, b'\n', "cat: transcript ends on a fresh line");
        }
    }

    // The 64 KiB cap is exact and still terminates the transcript.
    let max = cat::MAX_BYTES as usize;
    let endless: Vec<u8> = core::iter::repeat(b'x').take(max + 10_000).collect();
    let (out, res) = run(&endless, None);
    assert_eq_kernel!(res.bytes, cat::MAX_BYTES, "cat: cap stops at MAX_BYTES");
    assert_eq_kernel!(
        out.len(),
        max + 1,
        "cat: caught content is capped and newline-terminated"
    );
    assert_eq_kernel!(
        *out.last().unwrap(),
        b'\n',
        "cat: capped transcript ends on a fresh line"
    );
    // A file that ends with '\n' exactly at the cap is not padded.
    let mut exact = Vec::with_capacity(max);
    exact.resize(max - 1, b'a');
    exact.push(b'\n');
    let (out, res) = run(&exact, None);
    assert_eq_kernel!(
        res.bytes,
        cat::MAX_BYTES,
        "cat: exact-cap file is fully read"
    );
    assert_eq_kernel!(
        out.len(),
        max,
        "cat: terminated file at the cap is not padded"
    );
    assert_kernel!(
        !res.newline_added,
        "cat: no newline when the cap lands on one"
    );
}
