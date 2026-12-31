//! 页面内容与 Rune 剪贴板之间的转换。Rune 自己处理各系统的格式，这里只对应字段。

use rune::{ClipboardContent, ClipboardImage};
use verve_dom::ClipboardData;

/// 页面复制的内容；只有无效图片时没有可写的东西。
pub(super) fn content(data: ClipboardData) -> Option<ClipboardContent> {
    let mut content = ClipboardContent::new(data.text.unwrap_or_default());
    if let Some(html) = data.html {
        content = content.with_html(html);
    }
    if let Some(image) = data.image_png.and_then(ClipboardImage::from_png) {
        content = content.with_image(image);
    }
    (!content.is_empty()).then_some(content)
}

/// 剪贴板里能交给页面的内容。
pub(super) fn data(content: &ClipboardContent) -> ClipboardData {
    let files = content.files().to_vec();
    if !files.is_empty() {
        // 复制文件时，文字是文件名、图片是图标，都不是要粘贴的内容。
        return ClipboardData {
            files,
            ..ClipboardData::default()
        };
    }
    ClipboardData {
        text: Some(content.text().to_owned()).filter(|text| !text.is_empty()),
        html: content.html().map(str::to_owned),
        files,
        image_png: content.image().map(|image| image.png().to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rune_ui::browser::Browser;
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(4);

    /// 量出窗口之前还没有页面，这时返回错误的说明。
    fn eval(browser: &Browser, script: &str) -> String {
        let session = &browser.current().session;
        session
            .eval_blocking(script.into(), WAIT)
            .unwrap_or_else(|error| error)
    }

    /// 逐帧推进窗口，直到页面脚本得出 `expected`。
    fn settle(rt: &mut Runtime<Browser>, script: &str, expected: &str) {
        let start = Instant::now();
        loop {
            rt.update(|browser, tx| {
                browser.poll(0., tx);
            });
            rt.frame(1. / 60.);
            let mut got = String::new();
            rt.update(|browser, _| got = eval(browser, script));
            if got == expected {
                return;
            }
            assert!(start.elapsed() < WAIT, "{script}: {got}");
            std::thread::yield_now();
        }
    }

    #[test]
    fn the_paste_key_reaches_the_page_and_a_copy_keeps_its_markup() {
        let mut browser =
            Browser::new(Some("about:blank".into()), false, None).expect("Rune window");
        browser.setup(std::sync::Arc::new(|| {}));
        browser.focus_page();
        let held = rune::clipboard::memory();
        let size = browser.window_size;
        let mut rt = Runtime::new(
            browser,
            crate::rune_ui::view::window,
            size,
            Env::new(false, 1.),
        );
        rt.use_clipboard(&held);
        settle(&mut rt, "document.readyState", "complete");
        rt.update(|browser, _| {
            eval(
                browser,
                r#"document.body.innerHTML = '<div id="field" contenteditable></div>';
                window.heard = [];
                document.addEventListener('keydown', e => heard.push(e.key));
                document.addEventListener('paste', e => heard.push(e.clipboardData.types.join('+')));
                document.getElementById('field').focus(); 0"#,
            );
        });
        settle(&mut rt, "document.activeElement.id", "field");

        held.set_content(ClipboardContent::new("粗体").with_html("<b>粗体</b>"));
        let mods = Mods {
            cmd: true,
            logo: cfg!(target_os = "macos"),
            ctrl: !cfg!(target_os = "macos"),
            ..Mods::NONE
        };
        let paste = KeyEvent {
            key: Key::Command('v'),
            mods,
        };
        rt.update(|browser, tx| {
            assert!(browser.key_down(&paste, tx));
            browser.key_up(&paste, tx);
        });
        settle(
            &mut rt,
            "heard.join(',') + '/' + (field.querySelector('b') || {}).textContent",
            "v,text/plain+text/html/粗体",
        );

        rt.update(|browser, _| {
            eval(
                browser,
                "getSelection().selectAllChildren(field); document.execCommand('copy'); 0",
            );
            held.set_text("");
        });
        let start = Instant::now();
        while held
            .content()
            .is_none_or(|content| content.html().is_none())
        {
            assert!(start.elapsed() < WAIT, "the page's copy");
            rt.update(|browser, tx| {
                browser.poll(0., tx);
            });
            rt.frame(1. / 60.);
        }
        assert_eq!(held.text().as_deref().map(String::as_str), Some("粗体"));
    }

    #[test]
    fn a_page_reads_back_every_format_it_copied() {
        let png = ClipboardImage::from_rgba(1, 1, &[1, 2, 3, 255]).expect("a small picture");
        let copied = ClipboardData {
            text: Some("链接".into()),
            html: Some("<b>链接</b>".into()),
            files: Vec::new(),
            image_png: Some(png.png().to_vec()),
        };
        let held = content(copied.clone()).expect("something to write");
        assert_eq!(data(&held), copied);

        let broken = ClipboardData {
            image_png: Some(vec![1]),
            ..ClipboardData::default()
        };
        assert!(content(broken).is_none());

        let files = ClipboardContent::new("a.png").with_files(["/tmp/a.png".into()]);
        let read = data(&files);
        assert_eq!((read.text, read.files.len()), (None, 1));
    }
}
