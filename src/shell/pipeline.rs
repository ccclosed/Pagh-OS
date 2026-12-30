//! Разбор строки с `|` до запуска первого процесса. Никаких раскрытий
//! переменных или подстановок: кавычки и `\` только защищают символы.

use alloc::string::String;
use alloc::vec::Vec;

/// Ограничиваем число одновременно загружаемых образов и очередей pipe.
pub const MAX_STAGES: usize = 16;
pub type Pipeline = Vec<Vec<String>>;

/// `&&` по-прежнему разделяет последовательные команды shell. Внутри
/// конвейера даже `cmd|cmd` образует две стадии; `||` не поддерживается.
pub fn parse(line: &str) -> Result<Vec<Pipeline>, &'static str> {
    let mut commands = Vec::new();
    let mut stages = Pipeline::new();
    let mut args = Vec::<String>::new();
    // Some("") — явный пустой аргумент, например printf '%s' ''.
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && quote != Some('\'') {
            let next = chars.next().ok_or("unfinished escape")?;
            let w = word.get_or_insert_with(String::new);
            if quote == Some('"') && !matches!(next, '"' | '\\' | '$' | '`') {
                w.push('\\');
            }
            w.push(next);
        } else if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                word.get_or_insert_with(String::new).push(c);
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
            word.get_or_insert_with(String::new);
        } else {
            // Автозапуск desktop передаёт --launch-target APP=PROG|ARG…
            // одним словом. Пробел завершает такое слово как обычно.
            let target = c == '|'
                && args.last().is_some_and(|s| s == "--launch-target")
                && word.as_ref().is_some_and(|s| s.contains('='));
            let pipe = c == '|' && !target;
            let chain = c == '&' && chars.next_if_eq(&'&').is_some();
            if c.is_whitespace() || pipe || chain {
                args.extend(word.take());
                if pipe || chain {
                    if args.is_empty() {
                        return Err("empty stage");
                    }
                    stages.push(core::mem::take(&mut args));
                    if chain {
                        commands.push(core::mem::take(&mut stages));
                    } else if stages.len() >= MAX_STAGES {
                        return Err("too many stages");
                    }
                }
            } else {
                word.get_or_insert_with(String::new).push(c);
            }
        }
    }
    if quote.is_some() {
        return Err("unclosed quote");
    }
    args.extend(word);
    if args.is_empty() {
        return Err("empty stage");
    }
    stages.push(args);
    commands.push(stages);
    Ok(commands)
}
