//! 页面与系统剪贴板之间往来的内容。
//!
//! 剪贴板归外壳：页面只提出“写这些”或“要读”，由前端用各自的接口存取。
//! 内容要穿过页面进程的管道，这里限制大小，超出的格式舍去，不让一次复制拖垮标签页。

use verve_dom::ClipboardData;

/// 一次复制的上限。渲染进程的一批事件最多 16 MB，留出其他事件的余量。
const COPY_LIMIT: usize = 12 * 1024 * 1024;
/// 一次粘贴的上限，小于发往页面的单个控制包。
const PASTE_LIMIT: usize = 32 * 1024 * 1024;

/// 哪个页面的哪一次读取。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipboardCall {
    pub(super) call: u64,
    pub(super) frame: u64,
    pub(super) tab: u64,
    pub(super) generation: u64,
}

/// 页面要写入的内容；没有一种能写时是 `None`，剪贴板保持原样。
pub(super) fn copied(
    text: Option<String>,
    html: Option<String>,
    custom: Vec<(String, Vec<u8>)>,
) -> Option<ClipboardData> {
    let png = custom.into_iter().find(|(kind, _)| kind == "image/png");
    let data = within(
        ClipboardData {
            text,
            html,
            files: Vec::new(),
            image_png: png.map(|(_, bytes)| bytes),
        },
        COPY_LIMIT,
    );
    (data != ClipboardData::default()).then_some(data)
}

/// 交给页面的内容。
pub(super) fn fitting(data: ClipboardData) -> ClipboardData {
    within(data, PASTE_LIMIT)
}

/// 合计不超过 `limit` 字节的内容。纯文本最要紧，其次是 HTML，最后是图片。
fn within(mut data: ClipboardData, limit: usize) -> ClipboardData {
    let mut left = limit;
    let mut fits = |size: usize| {
        let ok = size <= left;
        left -= if ok { size } else { 0 };
        ok
    };
    data.text = data.text.filter(|text| fits(text.len()));
    data.html = data.html.filter(|html| fits(html.len()));
    data.image_png = data.image_png.filter(|png| fits(png.len()));
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_keeps_the_formats_that_fit_and_text_goes_first() {
        let all = copied(
            Some("a".into()),
            Some("<b>a</b>".into()),
            vec![
                ("text/x-own".into(), vec![1]),
                ("image/png".into(), vec![2]),
            ],
        );
        let all = all.expect("something to write");
        assert_eq!(all.text.as_deref(), Some("a"));
        assert_eq!(all.html.as_deref(), Some("<b>a</b>"));
        assert_eq!(all.image_png, Some(vec![2]));

        assert_eq!(
            copied(None, None, vec![("text/x-own".into(), vec![1])]),
            None
        );
        let large = copied(Some("a".into()), Some("b".repeat(COPY_LIMIT)), Vec::new());
        let large = large.expect("the text");
        assert_eq!((large.text.as_deref(), large.html), (Some("a"), None));
        assert_eq!(
            copied(Some("a".repeat(COPY_LIMIT + 1)), None, Vec::new()),
            None
        );
    }
}
