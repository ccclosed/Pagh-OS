//! Только разбиение одной команды на argv, без исполнения и расширений.
//!
//! Кавычки сохраняют пустой аргумент, соседние фрагменты склеиваются. Операторы
//! shell и неподдержанные подстановки отвергаются, а не исполняются частично.
//! Многострочные кавычки и продолжение строки относятся к следующему этапу.

use std::fmt;

pub const MAX_LINE_BYTES: usize = 16 * 1024;
pub const MAX_ARGS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    TooLong,
    TooManyArgs,
    Nul,
    UnclosedQuote,
    TrailingEscape,
    Unsupported(char),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(f, "command exceeds {MAX_LINE_BYTES} bytes"),
            Self::TooManyArgs => write!(f, "command exceeds {MAX_ARGS} arguments"),
            Self::Nul => f.write_str("NUL is not allowed in an argument"),
            Self::UnclosedQuote => f.write_str("unclosed quote (multiline input is not supported)"),
            Self::TrailingEscape => f.write_str("trailing backslash"),
            Self::Unsupported(c) => write!(f, "unsupported shell syntax: {c:?}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Quote {
    None,
    Single,
    Double,
}

/// Детерминированная, ограниченная по размеру чистая функция; не читает окружение.
pub fn parse(line: &str) -> Result<Vec<String>, ParseError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(ParseError::TooLong);
    }
    if line.contains('\0') {
        return Err(ParseError::Nul);
    }

    let mut args = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = Quote::None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Quote::Single, '\'') => quote = Quote::None,
            (Quote::Single, _) => word.push(c),
            (Quote::Double, '"') => quote = Quote::None,
            (Quote::None, '\'') => {
                started = true;
                quote = Quote::Single;
            }
            (Quote::None, '"') => {
                started = true;
                quote = Quote::Double;
            }
            (Quote::None, ' ' | '\t' | '\r') => {
                if started {
                    push_word(&mut args, &mut word)?;
                    started = false;
                }
            }
            (Quote::None, '#') if !started => break,
            (Quote::None, '\\') => {
                let escaped = chars.next().ok_or(ParseError::TrailingEscape)?;
                if escaped == '\n' {
                    return Err(ParseError::Unsupported(escaped));
                }
                started = true;
                word.push(escaped);
            }
            (Quote::Double, '\\') => {
                let escaped = chars.next().ok_or(ParseError::TrailingEscape)?;
                if escaped == '\n' {
                    return Err(ParseError::Unsupported(escaped));
                }
                // В двойных кавычках \q остаётся \q, а не превращается в q.
                if !matches!(escaped, '"' | '\\' | '$' | '`') {
                    word.push('\\');
                }
                word.push(escaped);
            }
            (Quote::None, '|' | '&' | ';' | '<' | '>' | '(' | ')')
            | (Quote::None | Quote::Double, '$' | '`' | '\n') => {
                return Err(ParseError::Unsupported(c));
            }
            _ => {
                started = true;
                word.push(c);
            }
        }
    }
    if quote != Quote::None {
        return Err(ParseError::UnclosedQuote);
    }
    if started {
        push_word(&mut args, &mut word)?;
    }
    Ok(args)
}

fn push_word(args: &mut Vec<String>, word: &mut String) -> Result<(), ParseError> {
    if args.len() == MAX_ARGS {
        return Err(ParseError::TooManyArgs);
    }
    args.push(std::mem::take(word));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_empty_arguments_and_adjacent_fragments() {
        assert_eq!(
            parse("cmd ab' c'\" d\" '' \"\" escaped\\ space").unwrap(),
            ["cmd", "ab c d", "", "", "escaped space"]
        );
    }

    #[test]
    fn double_quote_backslash_rules() {
        assert_eq!(
            parse(r#"cmd "\q" "\"" "\\" "\$" "\`""#).unwrap(),
            ["cmd", r"\q", "\"", "\\", "$", "`"]
        );
    }

    #[test]
    fn comments_only_start_at_a_word_boundary() {
        assert!(parse(" \t# comment").unwrap().is_empty());
        assert_eq!(
            parse("cmd arg#tail # ignored").unwrap(),
            ["cmd", "arg#tail"]
        );
        assert_eq!(parse("cmd ''#tail '#'").unwrap(), ["cmd", "#tail", "#"]);
    }

    #[test]
    fn reject_incomplete_or_unsupported_commands_without_partial_argv() {
        for input in ["cmd '", "cmd \""] {
            assert_eq!(parse(input), Err(ParseError::UnclosedQuote));
        }
        assert_eq!(parse("cmd \\"), Err(ParseError::TrailingEscape));
        assert_eq!(parse("cmd \0"), Err(ParseError::Nul));
        for c in ['|', '&', ';', '<', '>', '(', ')', '$', '`', '\n'] {
            assert_eq!(
                parse(&format!("cmd before {c} after")),
                Err(ParseError::Unsupported(c))
            );
        }
        assert_eq!(parse("cmd \"$HOME\""), Err(ParseError::Unsupported('$')));
        assert_eq!(
            parse("cmd '$HOME' '\\'"),
            Ok(vec!["cmd".into(), "$HOME".into(), "\\".into(),])
        );
    }

    #[test]
    fn bounds_include_empty_arguments_and_count_utf8_bytes() {
        assert_eq!(parse(&"x".repeat(MAX_LINE_BYTES)).unwrap().len(), 1);
        assert_eq!(parse(&"я".repeat(MAX_LINE_BYTES)), Err(ParseError::TooLong));
        assert_eq!(parse(&"'' ".repeat(MAX_ARGS)).unwrap().len(), MAX_ARGS);
        assert_eq!(
            parse(&"'' ".repeat(MAX_ARGS + 1)),
            Err(ParseError::TooManyArgs)
        );
    }

    #[test]
    fn single_quoted_words_round_trip_including_unicode_and_metacharacters() {
        let atoms = ["", "a", " ", "'", "\"", "\\", "#", "$", "|", "ёж", "\t"];
        for a in atoms {
            for b in atoms {
                for c in atoms {
                    let words = [a.to_owned() + b, c.to_owned()];
                    let line = words
                        .iter()
                        .map(|s| format!("'{}'", s.replace('\'', "'\\''")))
                        .collect::<Vec<_>>()
                        .join(" ");
                    assert_eq!(parse(&line).unwrap(), words);
                }
            }
        }
    }
}
