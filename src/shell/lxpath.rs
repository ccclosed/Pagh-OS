//! Поиск программы по `PATH` (`lxrun <program>` и shell-fallback для голого
//!   трактует пустой префикс как текущий каталог; shell фазы 1 не должен молча

use alloc::string::String;
use alloc::vec::Vec;

/// PATH по умолчанию для `lxrun` и fallback-запуска: сначала установленный
pub const DEFAULT_PATH: &str = "/mnt/usr/bin:/usr/bin:/bin";

/// Каталоги [`DEFAULT_PATH`] по отдельности — чтобы не разбирать строку на
pub const DEFAULT_DIRS: [&str; 3] = ["/mnt/usr/bin", "/usr/bin", "/bin"];

/// Временное окружение `lxrun NAME=value ... program args...`. Только ведущие
/// присваивания; после имени программы даже `K=V` остаётся аргументом.
pub fn launch_env<'a, 'b>(
    defaults: &[&'a [u8]],
    args: &'b [&'a str],
) -> (Vec<&'a [u8]>, &'b [&'a str]) {
    let mut env = defaults.to_vec();
    let mut rest = args;
    while let Some((word, tail)) = rest.split_first() {
        let Some((key, _)) = word.split_once('=') else {
            break;
        };
        if key.is_empty()
            || !key
                .bytes()
                .enumerate()
                .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
        {
            break;
        }
        let prefix = &word.as_bytes()[..key.len() + 1];
        env.retain(|s| !s.starts_with(prefix));
        env.push(word.as_bytes());
        rest = tail;
    }
    (env, rest)
}

/// Содержит ли имя программы `/` (то есть задан путь, а не имя для поиска).
pub fn is_bare_name(token: &str) -> bool {
    !token.contains('/')
}

/// Каталоги поиска: непустые компоненты `env_path` (если он задан), затем
pub fn search_dirs(env_path: Option<&str>) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::with_capacity(DEFAULT_DIRS.len() + 4);
    if let Some(list) = env_path {
        for dir in list.split(':') {
            if !dir.is_empty() && !out.contains(&dir) {
                out.push(dir);
            }
        }
    }
    for dir in DEFAULT_DIRS {
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

/// Абсолютные пути-кандидаты для имени `name` в каталогах `dirs`.
pub fn candidates(name: &str, dirs: &[&str]) -> Vec<String> {
    if name.is_empty() || !is_bare_name(name) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(dirs.len());
    for dir in dirs {
        if dir.is_empty() {
            continue;
        }
        let mut cand = String::with_capacity(dir.len() + 1 + name.len());
        cand.push_str(dir);
        if !dir.ends_with('/') {
            cand.push('/');
        }
        cand.push_str(name);
        out.push(cand);
    }
    out
}

/// Список каталогов одной строкой `:`-разделения — для диагностики
pub fn display_dirs(dirs: &[&str]) -> String {
    let mut out = String::new();
    for (i, dir) in dirs.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        out.push_str(dir);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_names_follow_execvp_slash_rule() {
        assert!(is_bare_name("nano"));
        assert!(is_bare_name("fastfetch"));
        assert!(!is_bare_name("/mnt/usr/bin/nano"));
        assert!(!is_bare_name("./fastfetch"));
        assert!(!is_bare_name("bin/fastfetch"));
        assert!(is_bare_name(""));
    }

    #[test]
    fn defaults_are_the_documented_path() {
        assert_eq!(search_dirs(None), DEFAULT_DIRS.to_vec());
        assert_eq!(search_dirs(Some("")), DEFAULT_DIRS.to_vec());
        assert_eq!(display_dirs(&DEFAULT_DIRS), DEFAULT_PATH);
    }

    #[test]
    fn env_path_comes_first_and_defaults_fill_the_gaps() {
        assert_eq!(
            search_dirs(Some("/opt/bin:/mnt/usr/bin")),
            alloc::vec!["/opt/bin", "/mnt/usr/bin", "/usr/bin", "/bin"]
        );
        // Пустые компоненты пропускаются, дубликаты схлопываются.
        assert_eq!(
            search_dirs(Some("::/bin:/bin:")),
            alloc::vec!["/bin", "/mnt/usr/bin", "/usr/bin"]
        );
    }

    #[test]
    fn candidates_join_without_double_slash() {
        assert_eq!(
            candidates("nano", &["/mnt/usr/bin", "/usr/bin", "/"]),
            alloc::vec![
                String::from("/mnt/usr/bin/nano"),
                String::from("/usr/bin/nano"),
                String::from("/nano")
            ]
        );
        // Путь и пустое имя — не повод для поиска.
        assert!(candidates("/mnt/usr/bin/nano", &DEFAULT_DIRS).is_empty());
        assert!(candidates("../nano", &DEFAULT_DIRS).is_empty());
        assert!(candidates("", &DEFAULT_DIRS).is_empty());
        assert!(candidates("nano", &[]).is_empty());
    }
}
