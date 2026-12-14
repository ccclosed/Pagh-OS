//! Typed, bounded terminal input. User text never enters the physical PS/2 ring.
use super::vt_keys::KeyParser;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Text(char),
    Scancode(u8),
}

/// A session can retain at most 1024 events, rejecting new events when full.
pub const CAPACITY: usize = 1024;

pub struct Input {
    keys: KeyParser,
    utf8: super::vt_utf8::Decoder,
    utf8_len: usize,
    events: [Option<Event>; CAPACITY],
    head: usize,
    len: usize,
}

impl Input {
    pub const fn new() -> Self {
        Self {
            keys: KeyParser::new(),
            utf8: super::vt_utf8::Decoder::new(),
            utf8_len: 0,
            events: [None; CAPACITY],
            head: 0,
            len: 0,
        }
    }

    fn enqueue(&mut self, event: Event) {
        if self.len < CAPACITY {
            self.events[(self.head + self.len) % CAPACITY] = Some(event);
            self.len += 1;
        }
    }

    fn ascii_byte(&mut self, byte: u8) {
        let mut keys = self.keys;
        let mut codes = [0; 8];
        let mut count = 0;
        keys.feed_byte(byte, &mut |code| {
            if count < codes.len() {
                codes[count] = code;
                count += 1;
            }
        });
        if self.len + count <= CAPACITY {
            for code in &codes[..count] {
                self.enqueue(Event::Scancode(*code));
            }
        }
        self.keys = keys;
    }

    fn finish_key_chunk(&mut self) {
        let mut keys = self.keys;
        let mut codes = [0; 8];
        let mut count = 0;
        keys.finish_chunk(&mut |code| {
            if count < codes.len() {
                codes[count] = code;
                count += 1;
            }
        });
        if self.len + count <= CAPACITY {
            for code in &codes[..count] {
                self.enqueue(Event::Scancode(*code));
            }
        }
        self.keys = keys;
    }

    fn feed_byte(&mut self, byte: u8) {
        if self.utf8_len == 0 && byte.is_ascii() {
            self.ascii_byte(byte);
            return;
        }
        if self.utf8_len == 0 {
            self.finish_key_chunk();
            self.keys.reset();
        }
        if self.utf8_len < 4 {
            // A UTF-8 scalar needs at most four bytes; keep this separate from
            // the decoder so malformed prefixes can be reset without heap use.
            self.utf8_len += 1;
        }
        match self.utf8.feed(byte) {
            super::vt_utf8::Outcome::Incomplete => {}
            super::vt_utf8::Outcome::Scalar(value) => {
                self.utf8_len = 0;
                self.finish_key_chunk();
                if let Some(ch) = char::from_u32(value) {
                    self.enqueue(Event::Text(ch));
                }
            }
            super::vt_utf8::Outcome::Replacement => {
                self.utf8_len = 0;
                self.finish_key_chunk();
                self.enqueue(Event::Text('\u{fffd}'));
            }
            super::vt_utf8::Outcome::ReplacementAndReprocess => {
                self.utf8_len = 0;
                self.finish_key_chunk();
                self.enqueue(Event::Text('\u{fffd}'));
                self.feed_byte(byte);
            }
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.feed_byte(byte);
        }
        self.finish_key_chunk();
    }

    pub fn pop(&mut self) -> Option<Event> {
        if self.len == 0 {
            return None;
        }
        let event = self.events[self.head].take();
        self.head = (self.head + 1) % CAPACITY;
        self.len -= 1;
        event
    }

    pub fn pending(&self) -> bool {
        self.len != 0
    }

    /// Reset incomplete parsers while preserving already queued input events.
    pub fn reset_parser(&mut self) {
        self.keys.reset();
        self.finish_utf8();
    }

    /// End a text stream at a terminal control boundary.
    pub fn finish_utf8(&mut self) {
        if self.utf8_len == 0 {
            return;
        }
        self.utf8.reset();
        self.utf8_len = 0;
        self.enqueue(Event::Text('\u{fffd}'));
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, Input, CAPACITY};

    #[test]
    fn ascii_keys_keep_existing_scancodes_and_unicode_is_text() {
        let mut input = Input::new();
        input.feed("AЖ\r".as_bytes());
        assert_eq!(input.pop(), Some(Event::Scancode(0x2A)));
        assert_eq!(input.pop(), Some(Event::Scancode(0x1E)));
        assert_eq!(input.pop(), Some(Event::Scancode(0x9E)));
        assert_eq!(input.pop(), Some(Event::Scancode(0xAA)));
        assert_eq!(input.pop(), Some(Event::Text('Ж')));
        assert_eq!(input.pop(), Some(Event::Scancode(0x1C)));
        assert_eq!(input.pop(), Some(Event::Scancode(0x9C)));
        assert_eq!(input.pop(), None);
    }

    #[test]
    fn utf8_prefix_can_cross_writes_and_bad_sequences_replace() {
        let mut input = Input::new();
        input.feed(&[0xF0, 0x9F]);
        assert_eq!(input.pop(), None);
        input.feed(&[0x98, 0x80, 0xE2, b'X']);
        assert_eq!(input.pop(), Some(Event::Text('😀')));
        assert_eq!(input.pop(), Some(Event::Text('\u{fffd}')));
        // The byte after the broken prefix is uppercase X, including both Shift events.
        for code in [0x2A, 0x2D, 0xAD, 0xAA] {
            assert_eq!(input.pop(), Some(Event::Scancode(code)));
        }
        assert_eq!(input.pop(), None);
    }

    #[test]
    fn event_queue_is_bounded_and_each_input_is_isolated() {
        let mut first = Input::new();
        let mut second = Input::new();
        first.feed("я".repeat(CAPACITY + 1).as_bytes());
        assert_eq!(first.len, CAPACITY);
        assert_eq!(second.pop(), None);
        for _ in 0..CAPACITY {
            assert_eq!(first.pop(), Some(Event::Text('я')));
        }
        assert_eq!(first.pop(), None);
    }
}
