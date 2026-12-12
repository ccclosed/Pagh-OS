//! Подсказка опечаток: ограниченное edit distance и поиск ближайшей команды по

use alloc::vec::Vec;

/// Наименьшее из трёх значений.
#[inline]
fn min3(a: usize, b: usize, c: usize) -> usize {
    let m = if a < b { a } else { b };
    if m < c {
        m
    } else {
        c
    }
}

/// Ограниченное Levenshtein-расстояние между `a` и `b`, посчитанное по
#[allow(dead_code)]
pub fn edit_distance(a: &str, b: &str, max: usize) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let n = a_chars.len();
    let m = b_chars.len();

    // Минимально возможное расстояние — разность длин (нужно как минимум
    let len_diff = if n > m { n - m } else { m - n };
    if len_diff > max {
        return max + 1;
    }

    // Однострочное dynamic programming по `b`. `prev[j]` хранит расстояние между
    let mut prev: Vec<usize> = (0..=m).collect();

    for i in 1..=n {
        let mut cur: Vec<usize> = Vec::with_capacity(m + 1);
        // Расстояние между `a[..i]` и пустым префиксом `b` равно `i`.
        cur.push(i);
        let mut row_min = i;

        for j in 1..=m {
            let cost = if a_chars[i - 1] == b_chars[j - 1] {
                0
            } else {
                1
            };
            let deletion = prev[j] + 1;
            let insertion = cur[j - 1] + 1;
            let substitution = prev[j - 1] + cost;
            let v = min3(deletion, insertion, substitution);
            cur.push(v);
            if v < row_min {
                row_min = v;
            }
        }

        // Early exit: любой оптимальный путь выравнивания пересекает эту строку,
        if row_min > max {
            return max + 1;
        }

        prev = cur;
    }

    let d = prev[m];
    if d > max {
        max + 1
    } else {
        d
    }
}

/// Вернуть имя команды с минимальным ограниченным edit distance до `input` в
/// расстоянием. Это обратная гарантия свойства 26 (расстояние возвращённой
#[allow(dead_code)]
pub fn nearest_command<'a>(input: &str, names: &[&'a str], max: usize) -> Option<&'a str> {
    let mut best: Option<(&'a str, usize)> = None;

    for &name in names {
        let d = edit_distance(input, name, max);
        if d <= max {
            match best {
                // При ничьей оставить более раннее имя (строго ближе — заменяет).
                Some((_, best_d)) if best_d <= d => {}
                _ => best = Some((name, d)),
            }
        }
    }

    best.map(|(name, _)| name)
}
