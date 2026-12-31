//! 页面内容与系统剪贴板的存取，GPUI 浏览器和 Electron 的窗口层共用。
//!
//! GPUI 自己的剪贴板只有文字、图片和文件，没有 HTML。真正的 macOS 窗口改用
//! 系统剪贴板的完整格式，粘贴到备忘录、邮件里才能保留链接和样式。测试和其他系统
//! 使用 GPUI 的接口，测试因此碰不到用户复制的内容。

use gpui::{App, ClipboardEntry, ClipboardItem, Image, ImageFormat};
use verve_dom::ClipboardData;

#[cfg(target_os = "macos")]
static SYSTEM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 之后读写用户的系统剪贴板。只有带真实窗口的程序启动时调用。
pub fn use_system() {
    #[cfg(target_os = "macos")]
    SYSTEM.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 用页面复制的内容换掉剪贴板。
pub fn write(data: &ClipboardData, cx: &mut App) {
    #[cfg(target_os = "macos")]
    if SYSTEM.load(std::sync::atomic::Ordering::Relaxed) {
        system::write(
            &verve_browser_components::pasteboard::Pasteboard::general(),
            data,
        );
        return;
    }
    let mut entries = Vec::new();
    if let Some(text) = &data.text {
        entries.extend(ClipboardItem::new_string(text.clone()).into_entries());
    }
    if let Some(png) = &data.image_png {
        let image = Image::from_bytes(ImageFormat::PNG, png.clone());
        entries.push(ClipboardEntry::Image(image));
    }
    // 只有 HTML 时没有能写的格式，剪贴板保持原样。
    if !entries.is_empty() {
        cx.write_to_clipboard(ClipboardItem { entries });
    }
}

/// 剪贴板现在的内容。
pub fn read(cx: &App) -> ClipboardData {
    #[cfg(target_os = "macos")]
    if SYSTEM.load(std::sync::atomic::Ordering::Relaxed) {
        return system::read(&verve_browser_components::pasteboard::Pasteboard::general());
    }
    let mut data = ClipboardData::default();
    let Some(item) = cx.read_from_clipboard() else {
        return data;
    };
    data.text = item.text();
    for entry in item.into_entries() {
        match entry {
            ClipboardEntry::Image(image) if image.format() == ImageFormat::PNG => {
                data.image_png = Some(image.bytes().to_vec());
            }
            ClipboardEntry::ExternalPaths(paths) => {
                data.files.extend(paths.paths().iter().cloned());
            }
            _ => {}
        }
    }
    if !data.files.is_empty() {
        // GPUI 把文件的路径也算作文字，页面不该看到它。
        data.text = None;
    }
    data
}

#[cfg(target_os = "macos")]
mod system {
    use verve_browser_components::pasteboard::{Item, Pasteboard};

    use super::ClipboardData;

    pub(super) fn write(to: &Pasteboard, data: &ClipboardData) {
        let items: Vec<Item> = [
            data.text.as_deref().map(Item::Text),
            data.html.as_deref().map(Item::Html),
            data.image_png.as_deref().map(Item::Png),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !items.is_empty() {
            to.write(&items);
        }
    }

    pub(super) fn read(from: &Pasteboard) -> ClipboardData {
        let files = from.files();
        ClipboardData {
            // 在访达里复制文件时，文字是文件名、图片是图标，都不是要粘贴的内容。
            text: from.text().filter(|_| files.is_empty()),
            html: from.html().filter(|_| files.is_empty()),
            image_png: from.png().filter(|_| files.is_empty()),
            files,
        }
    }

    #[test]
    fn a_page_reads_back_every_format_it_copied() {
        let board = Pasteboard::unique();
        let data = ClipboardData {
            text: Some("链接".into()),
            html: Some("<a href=\"https://example.com\">链接</a>".into()),
            ..ClipboardData::default()
        };
        write(&board, &data);
        let back = read(&board);
        assert_eq!(back.text, data.text);
        assert!(back.html.is_some_and(|html| html.ends_with("链接</a>")));
        // 没有可写的格式时不清空原有内容。
        write(&board, &ClipboardData::default());
        assert_eq!(read(&board).text, data.text);
        board.discard();
    }
}
