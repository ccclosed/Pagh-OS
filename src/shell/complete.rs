//! Tab-дополнение: имена команд и путей плюс логика longest-common-prefix (R3).

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Посимвольный longest common prefix `candidates`.
/// Результат гарантированно (a) префикс *каждого* кандидата и (b) **максимальный** —
#[allow(dead_code)]
pub fn longest_common_prefix(candidates: &[&str]) -> String {
    // Нет кандидатов: общего ничего.
    let (first, rest) = match candidates.split_first() {
        Some(parts) => parts,
        None => return String::new(),
    };

    // Идти по символам первого кандидата; префикс не может быть длиннее
    let mut prefix = String::new();
    for (idx, ch) in first.char_indices() {
        // Каждый другой кандидат должен иметь ровно этот символ на этой позиции.
        let all_match = rest.iter().all(|cand| {
            // Символ `cand`, начинающийся с того же char-индекса, что и `ch`.
            cand[idx..].chars().next() == Some(ch)
        });

        if all_match {
            prefix.push(ch);
        } else {
            break;
        }
    }

    prefix
}

/// Результат запроса дополнения (R3.3/R3.4/R3.5).
/// Контракт для вызывающего (интерактивный цикл):
#[allow(dead_code)]
pub enum Completion {
    /// Нет совпадения — вызывающий оставляет строку без изменений (R3.5).
    None,
    /// Единственное совпадение — обёрнутое значение — полный дополненный токен (R3.3).
    Single(String),
    /// Несколько совпадений — расширить до `lcp`, затем показать `candidates` (R3.4).
    Multiple {
        /// Longest common prefix всех совпадений (>= набранного префикса).
        lcp: String,
        /// Совпавшие строки-кандидаты для показа пользователю.
        candidates: Vec<String>,
    },
}

/// Построить [`Completion`] из набора совпавших строк.
fn from_matches(matches: Vec<&str>) -> Completion {
    match matches.len() {
        0 => Completion::None,
        1 => Completion::Single(matches[0].to_string()),
        _ => {
            let lcp = longest_common_prefix(&matches);
            let candidates = matches.iter().map(|s| s.to_string()).collect();
            Completion::Multiple { lcp, candidates }
        }
    }
}

/// Дополнить имя команды по реестру (R3.1).
#[allow(dead_code)]
pub fn complete_command(prefix: &str) -> Completion {
    let matches: Vec<&str> = crate::shell::registry::command_names()
        .filter(|name| name.starts_with(prefix))
        .collect();
    from_matches(matches)
}

/// Дополнить сегмент файлового пути по переданным записям каталога (R3.2).
#[allow(dead_code)]
pub fn complete_path(cwd: &str, partial: &str, dir_entries: &[&str]) -> Completion {
    let _ = cwd; // retained per design signature; matching uses `partial`.

    // Дополняемый сегмент — текст после последнего '/'. Если '/' нет,
    let segment = match partial.rfind('/') {
        Some(idx) => &partial[idx + 1..],
        None => partial,
    };

    let matches: Vec<&str> = dir_entries
        .iter()
        .copied()
        .filter(|entry| entry.starts_with(segment))
        .collect();
    from_matches(matches)
}
