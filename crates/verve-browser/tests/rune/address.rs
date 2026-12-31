//! 地址栏的编辑在真实窗口中的显示。选区分段绘制，每段的键名是它在文字里的起点。

use super::capture_window;

#[test]
fn shift_arrows_select_part_of_the_address() {
    let window = capture_window("about:blank", Some("rune-address.json"), (1200, 800));
    let before = window.element("address-input-0").expect("text before it");
    let selected = window.element("address-input-9").expect("the selection");
    assert_eq!(before["text"], "wide.exam");
    assert_eq!(selected["text"], "ple");
    let [left, _, width, _] = window.rect("address-input-0");
    assert!((window.rect("address-input-9")[0] - left - width).abs() < 3.);
}
