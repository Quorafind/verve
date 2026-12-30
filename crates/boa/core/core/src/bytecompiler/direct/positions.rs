use super::*;

pub(super) struct Coordinates {
    points: Vec<Point>,
    first_utf16_gap: u32,
    cursor: Cell<u32>,
}

struct Point {
    byte: u32,
    line: u32,
    column: u32,
    utf16: u32,
}

// 用每个字节的最高位检测非 ASCII，减 14 后的最高位检测 0..=13，涵盖 CR/LF。
// 按小端取第一个命中，低字节的借位只可能影响该位置之后的字节。
fn plain_prefix(bytes: &[u8]) -> usize {
    const HIGH: u64 = u64::from_le_bytes([0x80; 8]);
    const LIMIT: u64 = u64::from_le_bytes([14; 8]);
    let (words, tail) = bytes.as_chunks::<8>();
    for (i, &word) in words.iter().enumerate() {
        let word = u64::from_le_bytes(word);
        let stops = (word | word.wrapping_sub(LIMIT)) & HIGH;
        if stops != 0 {
            return i * 8 + stops.trailing_zeros() as usize / 8;
        }
    }
    words.len() * 8 + tail.iter().take_while(|&&b| (14..128).contains(&b)).count()
}

impl Coordinates {
    pub(super) fn new(source: &str) -> Self {
        let mut points = Vec::new();
        let bytes = source.as_bytes();
        let mut first_utf16_gap = u32::MAX;
        let (mut line, mut line_start, mut extra_bytes, mut utf16_gap) = (1, 0, 0, 0);
        // 仅在换行和多字节字符之后记录坐标，区间内按 ASCII 字节差直接平移。
        let mut end = 0;
        while end < bytes.len() {
            if (14..128).contains(&bytes[end]) {
                end += plain_prefix(&bytes[end..]);
                continue;
            }
            let ch = source[end..].chars().next().expect("非空源码片段");
            end += ch.len_utf8();
            if !ch.is_ascii() && utf16_gap == 0 {
                first_utf16_gap = end as u32;
            }
            match ch {
                '\r' if bytes.get(end) == Some(&b'\n') => continue,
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
        Self {
            points,
            first_utf16_gap,
            cursor: Cell::new(0),
        }
    }

    #[inline]
    fn previous(&self, byte: u32) -> Option<&Point> {
        // 同一区间或顺序跨过一个换行时直接定位。跳往其他函数时仅在游标一侧二分。
        let (before, after) = self.points.split_at(self.cursor.get() as usize);
        let index = if before.last().is_some_and(|p| p.byte > byte) {
            before.partition_point(|p| p.byte <= byte)
        } else if after.first().is_some_and(|p| p.byte <= byte) {
            if after.get(1).is_none_or(|p| p.byte > byte) {
                before.len() + 1
            } else {
                before.len() + after.partition_point(|p| p.byte <= byte)
            }
        } else {
            return before.last();
        };
        // 每个坐标点至少消耗一个源码字节，数量不超过 Oxc 的 u32 字节范围。
        self.cursor.set(index as u32);
        self.points[..index].last()
    }

    pub(super) fn pos(&self, byte: u32) -> Position {
        match self.previous(byte) {
            Some(p) => Position::new(p.line, p.column + (byte - p.byte)),
            None => Position::new(1, byte + 1),
        }
    }

    pub(super) fn linear(&self, byte: u32) -> b::LinearPosition {
        if byte < self.first_utf16_gap {
            return b::LinearPosition::new(byte as usize);
        }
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
    fn packed_scan_matches_scalar_at_every_byte_alignment() {
        for pad in 0..16 {
            for byte in 0..=u8::MAX {
                let mut bytes = [b'x'; 32];
                bytes[pad] = byte;
                bytes[pad + 1] = 14;
                bytes[pad + 2] = b'\n';
                let expected = bytes.iter().position(|b| !(14..128).contains(b)).unwrap();
                assert_eq!(plain_prefix(&bytes), expected);
                assert_eq!(plain_prefix(&bytes[..pad + 2]), expected.min(pad + 2));
            }
        }
    }

    #[test]
    fn coordinates_match_scalar_in_both_directions() {
        for pad in 0..16 {
            let source = format!(
                "{}\r\n\u{2028}中😀\t\0\rZ\né\u{2029}{}😀",
                "x".repeat(pad),
                "z".repeat(4097)
            );
            let coords = Coordinates::new(&source);
            let mut expected = Vec::new();
            let (mut line, mut column, mut utf16) = (1, 1, 0);
            for (at, ch) in source.char_indices() {
                expected.push((at as u32, Position::new(line, column), utf16));
                utf16 += ch.len_utf16();
                if matches!(ch, '\n' | '\u{2028}' | '\u{2029}')
                    || ch == '\r' && !source[at + 1..].starts_with('\n')
                {
                    line += 1;
                    column = 1;
                } else {
                    column += 1;
                }
            }
            expected.push((source.len() as u32, Position::new(line, column), utf16));
            for &(byte, position, linear) in expected.iter().chain(expected.iter().rev()) {
                assert_eq!(coords.pos(byte), position);
                assert_eq!(coords.linear(byte).pos(), linear);
            }
        }
    }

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
            assert_eq!(coords.pos(byte), Position::new(line, column));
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
        assert_eq!(coords.pos(9), Position::new(1, 10));
        assert_eq!(coords.linear(9).pos(), 9);
    }
}
