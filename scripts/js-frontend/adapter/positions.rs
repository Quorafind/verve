use super::*;

pub(super) struct Coordinates {
    points: Vec<Point>,
}

struct Point {
    byte: u32,
    line: u32,
    column: u32,
    utf16: u32,
}

impl Coordinates {
    pub(super) fn new(source: &str) -> Self {
        let mut points = Vec::new();
        let (mut line, mut line_start, mut extra_bytes, mut utf16_gap) = (1, 0, 0, 0);
        // 仅在换行和多字节字符之后记录坐标，区间内按 ASCII 字节差直接平移。
        for (index, ch) in source.char_indices() {
            let end = index + ch.len_utf8();
            match ch {
                '\r' if source.as_bytes().get(end) == Some(&b'\n') => continue,
                '\r' | '\n' | '\u{2028}' | '\u{2029}' => {
                    line += 1;
                    line_start = end as u32;
                    extra_bytes = 0;
                }
                ch if ch.is_ascii() => continue,
                _ => extra_bytes += ch.len_utf8() as u32 - 1,
            }
            // Boa 的列按 Unicode 标量计数，线性偏移按 UTF-16 码元计数。
            utf16_gap += (ch.len_utf8() - ch.len_utf16()) as u32;
            let byte = end as u32;
            points.push(Point {
                byte,
                line,
                column: byte - line_start - extra_bytes + 1,
                utf16: byte - utf16_gap,
            });
        }
        Self { points }
    }

    fn previous(&self, byte: u32) -> Option<&Point> {
        let index = self.points.partition_point(|p| p.byte <= byte);
        self.points[..index].last()
    }

    pub(super) fn pos(&self, byte: u32) -> b::Position {
        match self.previous(byte) {
            Some(p) => b::Position::new(p.line, p.column + (byte - p.byte)),
            None => b::Position::new(1, byte + 1),
        }
    }

    pub(super) fn linear(&self, byte: u32) -> b::LinearPosition {
        let offset = self
            .previous(byte)
            .map_or(byte, |p| p.utf16 + (byte - p.byte));
        b::LinearPosition::new(offset as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_line_endings_and_unicode() {
        let source = "a中😀x\r\né\r\u{2028}y\u{2029}\n";
        let coords = Coordinates::new(source);
        for (byte, line, column) in [
            (22, 6, 1),
            (0, 1, 1),
            (1, 1, 2),
            (4, 1, 3),
            (8, 1, 4),
            (9, 1, 5),
            (11, 2, 1),
            (13, 2, 2),
            (14, 3, 1),
            (17, 4, 1),
            (18, 4, 2),
            (21, 5, 1),
        ] {
            assert_eq!(coords.pos(byte), b::Position::new(line, column));
            assert_eq!(
                coords.linear(byte).pos(),
                source[..byte as usize].encode_utf16().count()
            );
        }
    }

    #[test]
    fn single_ascii_line_needs_no_points() {
        let coords = Coordinates::new("let x = 1");
        assert!(coords.points.is_empty());
        assert_eq!(coords.pos(9), b::Position::new(1, 10));
        assert_eq!(coords.linear(9).pos(), 9);
    }
}
