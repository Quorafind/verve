use super::*;

/// 一个像素的红色 PNG。
const RED: [u8; 70] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// 在一个临时的剪贴板上做 `check`，之后丢掉它。
fn with_board(check: impl FnOnce(&Pasteboard)) {
    let board = Pasteboard::unique();
    check(&board);
    board.discard();
}

#[test]
fn one_copy_carries_every_format() {
    with_board(|board| {
        let wrote = board.write(&[
            Item::Text("加粗 ✓"),
            Item::Html("<b>加粗 ✓</b>"),
            Item::Rtf("{\\rtf1 x}"),
            Item::Png(&RED),
            Item::Data {
                kind: "com.example.note",
                bytes: &[1, 0, 2],
            },
        ]);
        assert!(wrote);
        assert_eq!(board.text().as_deref(), Some("加粗 ✓"));
        assert_eq!(
            board.html().as_deref(),
            Some("<meta charset='utf-8'><b>加粗 ✓</b>")
        );
        assert_eq!(board.rtf().as_deref(), Some("{\\rtf1 x}"));
        assert_eq!(board.png().as_deref(), Some(&RED[..]));
        assert_eq!(board.data("com.example.note"), Some(vec![1, 0, 2]));
        assert_eq!(board.data("com.example.other"), None);
        assert_eq!(
            board.mime_types(),
            ["text/plain", "text/html", "text/rtf", "image/png"]
        );
    });
}

#[test]
fn a_write_replaces_what_was_there() {
    with_board(|board| {
        board.write(&[Item::Html("<i>old</i>")]);
        board.write(&[Item::Text("new")]);
        assert_eq!((board.text().as_deref(), board.html()), (Some("new"), None));
        board.write(&[]);
        assert_eq!(board.text(), None);
        assert!(board.mime_types().is_empty());
    });
}

#[test]
fn a_link_keeps_its_title() {
    with_board(|board| {
        board.write(&[Item::Url {
            url: "https://example.com/",
            title: "示例",
        }]);
        let expected = ("https://example.com/".to_owned(), "示例".to_owned());
        assert_eq!(board.url(), Some(expected));
    });
}

#[test]
fn an_image_that_is_only_a_tiff_reads_as_png() {
    with_board(|board| {
        let bitmap = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(&RED)).expect("a PNG");
        let tiff = bitmap.TIFFRepresentation().expect("a TIFF").to_vec();
        board.write(&[Item::Data {
            kind: "public.tiff",
            bytes: &tiff,
        }]);
        let png = board.png().expect("converted");
        assert_eq!(&png[..8], &RED[..8]);
        assert_eq!(board.mime_types(), ["image/png"]);
        // 声称是图像却不是的数据，当作没有。
        board.write(&[Item::Data {
            kind: "public.tiff",
            bytes: b"not a picture",
        }]);
        assert_eq!(board.png(), None);
    });
}

#[test]
fn copied_files_are_paths() {
    with_board(|board| {
        board.write(&[Item::Data {
            kind: "public.file-url",
            bytes: b"file:///tmp/a%20b/%E6%96%87.txt",
        }]);
        assert_eq!(board.files(), [PathBuf::from("/tmp/a b/文.txt")]);
        // 普通网址不是文件。
        board.write(&[Item::Url {
            url: "https://example.com/",
            title: "",
        }]);
        assert!(board.files().is_empty());
    });
}
