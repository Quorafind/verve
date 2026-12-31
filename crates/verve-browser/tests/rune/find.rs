//! 查找栏的完整流程：快捷键打开、输入、来回跳转，以及关闭后留下选区。

use super::capture_window;

/// 四处匹配，后两处在视口之外。
const STORIES: &str = "data:text/html,<!doctype html><title>Stories</title>\
    <style>body{margin:0;font:20px sans-serif}div{height:900px}</style>\
    <p>First story: the <b>sto</b>ry begins.</p><div></div>\
    <p>Second Story</p><div></div><p>Last story</p>\
    <script>document.addEventListener('selectionchange',()=>document.title=getSelection()||'Stories')</script>";

/// 当前匹配的橙色底色。窗口里没有别处使用这种颜色。
fn is_active_match([r, g, b, _]: &[u8; 4]) -> bool {
    *r > 240 && (140..165).contains(g) && *b < 70
}

#[test]
fn stepping_through_matches_scrolls_the_page_and_reports_the_position() {
    let window = capture_window(STORIES, Some("rune-find.json"), (1200, 800));
    let field = window.element("find-input").expect("find field");
    assert_eq!(field["focused"], true);
    let query = window.element("find-input-0").expect("the query");
    assert_eq!(query["text"], "story");
    let count = window.element("find-count").expect("match count");
    assert_eq!(count["text"], "3 of 4");
    let marked = window
        .frame
        .pixels()
        .filter(|pixel| is_active_match(pixel))
        .count();
    assert!(marked > 200, "the current match is not visible: {marked}");
}

#[test]
fn escape_closes_the_bar_and_leaves_the_match_selected() {
    let window = capture_window(STORIES, Some("rune-find-close.json"), (1200, 800));
    assert!(window.element("find-bar").is_none());
    assert!(window.element("page-title:story").is_some());
}

#[test]
fn the_query_is_edited_like_the_address_bar() {
    // 查找后点一下网页再点回输入框，全选改写，然后撤销两次、重做两次。
    let window = capture_window(STORIES, Some("rune-find-edit.json"), (1200, 800));
    let query = window.element("find-input-0").expect("the query");
    assert_eq!(query["text"], "last");
    let count = window.element("find-count").expect("match count");
    assert_eq!(count["text"], "1 of 1");
}
