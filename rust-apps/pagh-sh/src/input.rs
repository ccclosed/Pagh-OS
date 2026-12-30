//! Ограниченное чтение команды без read-ahead: stdin после `\n` принадлежит ребёнку.
//!
//! Вызывающий передаёт небуферизованный fd. Обычный `Stdin::read_line` может заранее
//! забрать следующую строку в userspace-буфер, невидимый дочерней программе.

use std::io::{self, Read};

use crate::parse::MAX_LINE_BYTES;

#[derive(Debug, Eq, PartialEq)]
pub enum Input {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

pub fn read_command(input: &mut impl Read) -> io::Result<Input> {
    let mut bytes = Vec::new();
    let mut too_long = false;
    loop {
        let mut byte = [0];
        match input.read(&mut byte) {
            Ok(0) if bytes.is_empty() && !too_long => return Ok(Input::Eof),
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if bytes.len() < MAX_LINE_BYTES => bytes.push(byte[0]),
            Ok(_) => too_long = true,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if too_long {
        return Ok(Input::TooLong);
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    Ok(match String::from_utf8(bytes) {
        Ok(line) => Input::Line(line),
        Err(_) => Input::InvalidUtf8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn does_not_consume_the_childs_input_after_the_command() {
        let mut input = Cursor::new(b"cat\nchild data\n");
        assert_eq!(read_command(&mut input).unwrap(), Input::Line("cat".into()));
        assert_eq!(input.position(), 4);
        let mut rest = String::new();
        input.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "child data\n");
    }

    #[test]
    fn eof_crlf_and_unterminated_last_line() {
        let mut input = Cursor::new(b"\r\npwd");
        assert_eq!(read_command(&mut input).unwrap(), Input::Line("".into()));
        assert_eq!(read_command(&mut input).unwrap(), Input::Line("pwd".into()));
        assert_eq!(read_command(&mut input).unwrap(), Input::Eof);
    }

    #[test]
    fn oversized_and_invalid_utf8_lines_are_drained_exactly_once() {
        let mut bytes = vec![b'x'; MAX_LINE_BYTES + 1];
        bytes.extend_from_slice(b"\npwd\n\xff\nexit\n");
        let mut input = Cursor::new(bytes);
        assert_eq!(read_command(&mut input).unwrap(), Input::TooLong);
        assert_eq!(read_command(&mut input).unwrap(), Input::Line("pwd".into()));
        assert_eq!(read_command(&mut input).unwrap(), Input::InvalidUtf8);
        assert_eq!(
            read_command(&mut input).unwrap(),
            Input::Line("exit".into())
        );
    }

    #[test]
    fn exact_bound_is_accepted_including_at_eof() {
        let mut input = Cursor::new(vec![b'x'; MAX_LINE_BYTES]);
        match read_command(&mut input).unwrap() {
            Input::Line(line) => assert_eq!(line.len(), MAX_LINE_BYTES),
            other => panic!("unexpected {other:?}"),
        }
    }
}
