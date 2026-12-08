//! Tests of the `content-encoding` decoders: each coding undone in pieces, and the codings read
//! from the wire headers.

use std::io::Write;

use super::*;

#[test]
fn decoders_undo_each_coding_in_pieces() {
    let text = b"data: one\n\ndata: two\n\n".repeat(50);
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&text).unwrap();
    let gzip = gzip.finish().unwrap();
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(&text).unwrap();
    let zlib = zlib.finish().unwrap();
    let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    raw.write_all(&text).unwrap();
    let raw = raw.finish().unwrap();
    // Encoded once with Node's brotli: the decoder is tested without `zlib`'s optional
    // encoder.
    let br: Vec<u8> = vec![
        27, 75, 4, 248, 29, 7, 110, 44, 199, 59, 55, 175, 179, 4, 33, 115, 107, 5, 157, 55, 58, 29,
        86, 246, 118, 39, 49, 32, 168, 176, 10, 160, 132, 138, 81, 11, 124, 195, 15,
    ];
    for (coding, body) in [
        ("gzip", gzip),
        ("deflate", zlib),
        ("deflate", raw),
        ("br", br),
    ] {
        let mut chain = Decoder::chain(coding);
        let mut out = Vec::new();
        for piece in body.chunks(7) {
            out.extend(Decoder::run(&mut chain, piece, false).unwrap());
        }
        out.extend(Decoder::run(&mut chain, &[], true).unwrap());
        assert_eq!(out, text, "{coding}");
    }
    assert!(Decoder::chain("compress").is_empty());
}

#[test]
fn content_encodings_reads_wire_headers_before_cors_filtering() {
    let wire = vec![
        (
            "content-type".to_owned(),
            "application/javascript".to_owned(),
        ),
        ("Content-Encoding".to_owned(), "br".to_owned()),
        (
            "access-control-allow-origin".to_owned(),
            "https://www.bilibili.com".to_owned(),
        ),
    ];
    assert_eq!(content_encodings(&wire), "br");
    assert!(!Decoder::chain(&content_encodings(&wire)).is_empty());
}
