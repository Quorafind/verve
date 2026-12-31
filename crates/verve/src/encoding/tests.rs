use super::*;

#[test]
fn data_urls_decode_as_the_standard_says() {
    let parse = |s: &str| data_url(&url::Url::parse(s).unwrap()).unwrap();
    assert_eq!(
        parse("data:,Hello%2C%20World"),
        (
            "text/plain;charset=US-ASCII".into(),
            b"Hello, World".to_vec()
        )
    );
    assert_eq!(
        parse("data:text/plain;base64,SGVsbG8=#frag"),
        ("text/plain".into(), b"Hello".to_vec())
    );
    assert_eq!(
        parse("data:;charset=utf-8,x"),
        ("text/plain;charset=utf-8".into(), b"x".to_vec())
    );
    assert!(data_url(&url::Url::parse("data:;base64,%%%").unwrap()).is_err());
    // Forgiving-base64: white space goes, padding is whole or none, `-_` are not base64.
    assert_eq!(parse("data:;base64,SGV s bG8").1, b"Hello");
    for bad in [
        "data:;base64,SGVsbG8==",
        "data:;base64,SGVsb",
        "data:;base64,-_8=",
    ] {
        assert!(data_url(&url::Url::parse(bad).unwrap()).is_err(), "{bad}");
    }
    assert_eq!(
        data_url_strict(&url::Url::parse("data:;base64,-_8=").unwrap())
            .unwrap()
            .1,
        [0xfb, 0xff]
    );
}

#[test]
fn the_strict_reading_refuses_only_a_stray_percent() {
    let parse = |s: &str| data_url_strict(&url::Url::parse(s).unwrap()).unwrap().1;
    // The fragment is no part of it, the query is, and `base64` is any case.
    assert_eq!(parse("data:text/javascript;BASE64,SGk=#frag"), b"Hi");
    assert_eq!(parse("data:,a?b=1#c"), b"a?b=1");
    // `%+1` is not an escape: the strict reading refuses it, the standard's keeps it.
    assert!(data_url_strict(&url::Url::parse("data:,%+1").unwrap()).is_err());
    assert_eq!(
        data_url(&url::Url::parse("data:,%+1").unwrap()).unwrap().1,
        b"%+1"
    );
}

#[test]
fn only_a_data_url_is_one() {
    for other in ["https://h/a,b.js", "a:", "file:///x,y"] {
        assert!(
            data_url(&url::Url::parse(other).unwrap()).is_err(),
            "{other}"
        );
        assert!(
            data_url_strict(&url::Url::parse(other).unwrap()).is_err(),
            "{other}"
        );
    }
}

#[test]
fn base64_reads_both_alphabets_and_round_trips() {
    assert_eq!(base64(b"hello, world", false), "aGVsbG8sIHdvcmxk");
    assert_eq!(base64(&[0xfb, 0xff], false), "+/8=");
    assert_eq!(base64(&[0xfb, 0xff], true), "-_8");
    assert_eq!(unbase64("-_8").unwrap(), [0xfb, 0xff]);
    assert_eq!(unbase64("aGVs bG8=\n").unwrap(), b"hello");
    assert!(unbase64("not*base64").is_none());
}

#[test]
fn hex_formats_all_byte_values() {
    assert_eq!(hex(&[]), "");
    assert_eq!(
        hex(&[0x00, 0x09, 0x0a, 0x7f, 0x80, 0xfe, 0xff]),
        "00090a7f80feff"
    );
}
