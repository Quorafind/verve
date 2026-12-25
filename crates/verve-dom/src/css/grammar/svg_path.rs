//! Whether a string is SVG path data (SVG 2 §9.3.9), which `path()` takes and nothing else.

/// Whether `data` is path data that draws something: a move first, then commands with all their
/// numbers. An empty string is none (CSS Shapes 1 §3.1).
pub(super) fn is_path_data(data: &str) -> bool {
    let mut reader = Reader {
        bytes: data.as_bytes(),
        at: 0,
    };
    reader.space();
    let mut first = true;
    while let Some(&command) = reader.bytes.get(reader.at) {
        if first && !matches!(command, b'M' | b'm') {
            return false;
        }
        first = false;
        reader.at += 1;
        // An arc's fourth and fifth arguments are flags, one digit each.
        let arguments = match command.to_ascii_lowercase() {
            b'z' => 0,
            b'h' | b'v' => 1,
            b'm' | b'l' | b't' => 2,
            b's' | b'q' => 4,
            b'c' => 6,
            b'a' => 7,
            _ => return false,
        };
        reader.space();
        if arguments == 0 {
            continue;
        }
        loop {
            for index in 0..arguments {
                let read = if arguments == 7 && matches!(index, 3 | 4) {
                    reader.flag()
                } else {
                    reader.number()
                };
                if !read {
                    return false;
                }
                if index + 1 < arguments {
                    reader.separator();
                }
            }
            // The numbers of another command of the same kind may follow without its letter.
            let after = reader.at;
            let comma = reader.separator();
            if !reader.starts_number() {
                if comma {
                    return false;
                }
                reader.at = after;
                reader.space();
                break;
            }
        }
    }
    !first
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn space(&mut self) {
        while self.bytes.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }

    /// White space with at most one comma in it; whether there was a comma.
    fn separator(&mut self) -> bool {
        self.space();
        let comma = self.bytes.get(self.at) == Some(&b',');
        if comma {
            self.at += 1;
            self.space();
        }
        comma
    }

    fn starts_number(&self) -> bool {
        matches!(
            self.bytes.get(self.at),
            Some(b'0'..=b'9' | b'+' | b'-' | b'.')
        )
    }

    fn digits(&mut self) -> bool {
        let start = self.at;
        while self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        self.at > start
    }

    fn number(&mut self) -> bool {
        if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
            self.at += 1;
        }
        let whole = self.digits();
        let mut fraction = false;
        if self.bytes.get(self.at) == Some(&b'.') {
            self.at += 1;
            fraction = self.digits();
        }
        if !whole && !fraction {
            return false;
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            let before = self.at;
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !self.digits() {
                self.at = before;
            }
        }
        true
    }

    fn flag(&mut self) -> bool {
        let read = matches!(self.bytes.get(self.at), Some(b'0' | b'1'));
        self.at += usize::from(read);
        read
    }
}
