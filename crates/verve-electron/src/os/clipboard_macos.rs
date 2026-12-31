//! The macOS clipboard, through the pasteboard the browser shares
//! ([`verve_browser_components::pasteboard`]).

use verve_browser_components::pasteboard::{Item, Pasteboard};

use super::clipboard::Clip;
use crate::pixels::NativeImage;

/// Puts `items` on the clipboard in place of what it holds.
pub(super) fn write(items: &[Clip]) -> bool {
    write_to(&Pasteboard::general(), items)
}

fn write_to(board: &Pasteboard, items: &[Clip]) -> bool {
    // A picture is encoded once, before the clipboard is emptied for it.
    let pictures: Vec<Vec<u8>> = items
        .iter()
        .map(|item| match item {
            Clip::Image(image) => image.to_png(1.0),
            _ => Vec::new(),
        })
        .collect();
    let items: Vec<Item> = items
        .iter()
        .zip(&pictures)
        .filter_map(|(item, png)| match item {
            Clip::Text(text) => Some(Item::Text(text)),
            Clip::Html(html) => Some(Item::Html(html)),
            Clip::Rtf(rtf) => Some(Item::Rtf(rtf)),
            Clip::Image(_) => (!png.is_empty()).then_some(Item::Png(png)),
            Clip::Bookmark { url, title } => Some(Item::Url { url, title }),
            Clip::Buffer { format, bytes } => Some(Item::Data {
                kind: format,
                bytes,
            }),
        })
        .collect();
    board.write(&items)
}

pub(super) fn text() -> String {
    Pasteboard::general().text().unwrap_or_default()
}

pub(super) fn html() -> String {
    Pasteboard::general().html().unwrap_or_default()
}

pub(super) fn rtf() -> String {
    Pasteboard::general().rtf().unwrap_or_default()
}

pub(super) fn image() -> NativeImage {
    picture(&Pasteboard::general())
}

fn picture(board: &Pasteboard) -> NativeImage {
    match board.png() {
        Some(png) => NativeImage::from_encoded(&png, 1.0),
        None => NativeImage::empty(),
    }
}

pub(super) fn bookmark() -> (String, String) {
    Pasteboard::general().url().unwrap_or_default()
}

pub(super) fn buffer(format: &str) -> Vec<u8> {
    Pasteboard::general().data(format).unwrap_or_default()
}

pub(super) fn formats() -> Vec<String> {
    let formats = Pasteboard::general().mime_types();
    formats.into_iter().map(str::to_owned).collect()
}

pub(super) fn has(format: &str) -> bool {
    Pasteboard::general()
        .kinds()
        .iter()
        .any(|kind| kind == format)
}

/// The find text every program shares (⌘E and ⌘G).
pub(super) fn find_text() -> String {
    Pasteboard::find().text().unwrap_or_default()
}

pub(super) fn set_find_text(text: &str) {
    Pasteboard::find().write(&[Item::Text(text)]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_and_a_bookmark_come_back_as_they_were_put() {
        let board = Pasteboard::unique();
        let image = NativeImage::from_bitmap(&[0, 0, 255, 255, 0, 255, 0, 255], 2, 1, 1.0)
            .expect("two pixels");
        let bookmark = Clip::Bookmark {
            url: "https://example.com/".into(),
            title: "Example".into(),
        };
        assert!(write_to(&board, &[Clip::Image(image.clone()), bookmark]));
        assert_eq!(picture(&board).to_bitmap(1.0), image.to_bitmap(1.0));
        assert_eq!(
            board.url(),
            Some(("https://example.com/".into(), "Example".into()))
        );
        // An empty picture puts nothing there, and leaves what is written with it alone.
        let clips = [Clip::Image(NativeImage::empty()), Clip::Text("only".into())];
        assert!(write_to(&board, &clips));
        assert!(picture(&board).is_empty());
        assert_eq!(board.text().as_deref(), Some("only"));
        board.discard();
    }
}
