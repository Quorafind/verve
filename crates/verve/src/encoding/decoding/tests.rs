use super::TextDecoding;

fn decoder(label: &str) -> TextDecoding {
    TextDecoding::new(label, false, false).expect("a known label")
}

#[test]
fn labels_name_the_standard_encodings() {
    for (label, name) in [
        (" UTF8 ", "utf-8"),
        ("latin1", "windows-1252"),
        ("ascii", "windows-1252"),
        ("sjis", "shift_jis"),
        ("ms932", "shift_jis"),
        ("gb2312", "gbk"),
        ("big5-hkscs", "big5"),
        ("utf-16", "utf-16le"),
        ("unicodefffe", "utf-16be"),
        ("x-user-defined", "x-user-defined"),
    ] {
        assert_eq!(decoder(label).name(), name, "{label}");
    }
    // The replacement encoding's labels, and no encoding at all, are a RangeError.
    assert!(TextDecoding::new("iso-2022-kr", false, false).is_none());
    assert!(TextDecoding::new("utf-7", false, false).is_none());
}

#[test]
fn a_character_split_across_streaming_calls_is_kept_for_the_next() {
    let mut utf8 = decoder("utf-8");
    assert_eq!(utf8.decode(&[0xe2, 0x82], true), Ok(String::new()));
    assert_eq!(utf8.decode(&[0xac, 0x41], true), Ok("€A".to_owned()));
    // Ending with half a character gives a replacement character.
    assert_eq!(utf8.decode(&[0xe2], false), Ok("\u{fffd}".to_owned()));
    // The next call starts afresh.
    assert_eq!(utf8.decode(&[0x41], false), Ok("A".to_owned()));

    let mut sjis = decoder("shift_jis");
    assert_eq!(sjis.decode(&[0x82], true), Ok(String::new()));
    assert_eq!(sjis.decode(&[0xa0], false), Ok("あ".to_owned()));
}

#[test]
fn the_bom_goes_once_unless_ignored() {
    let mut utf8 = decoder("utf-8");
    assert_eq!(
        utf8.decode(&[0xef, 0xbb, 0xbf, 0xef, 0xbb, 0xbf, 0x41], false),
        Ok("\u{feff}A".to_owned())
    );
    let mut kept = TextDecoding::new("utf-8", false, true).expect("utf-8");
    assert_eq!(
        kept.decode(&[0xef, 0xbb, 0xbf, 0x41], false),
        Ok("\u{feff}A".to_owned())
    );
    let mut utf16 = decoder("utf-16be");
    assert_eq!(
        utf16.decode(&[0xfe, 0xff, 0x00, 0x41], false),
        Ok("A".to_owned())
    );
}

#[test]
fn a_fatal_decoder_fails_where_another_replaces() {
    let mut fatal = TextDecoding::new("utf-8", true, false).expect("utf-8");
    assert_eq!(fatal.decode(&[0x41, 0xff], false), Err(()));
    // An unfinished character at the end fails too, but only once the stream ends.
    assert_eq!(fatal.decode(&[0xe2, 0x82], true), Ok(String::new()));
    assert_eq!(fatal.decode(&[], false), Err(()));
    assert_eq!(fatal.decode(&[0x41], false), Ok("A".to_owned()));

    let mut utf16 = TextDecoding::new("utf-16le", true, false).expect("utf-16le");
    assert_eq!(utf16.decode(&[0x00], true), Ok(String::new()));
    assert_eq!(utf16.decode(&[0x00], false), Ok("\u{0}".to_owned()));
    assert_eq!(utf16.decode(&[0x00], false), Err(()));
}
