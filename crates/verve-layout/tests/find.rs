//! 页内查找：匹配哪些文字、怎样高亮，以及要滚动到哪里。

mod common;

use std::sync::Arc;

use common::{Laid, lay_out, on_page};
use verve_layout::{HeadlessMeasurer, LayoutEngine, PaintItem, TextMatch};

/// 找到的原文，跨节点的部分直接相连。
fn found(page: &Laid, query: &str, match_case: bool) -> Vec<String> {
    let dom = &page.snapshot.dom;
    let text = |node| dom.get(node).and_then(|n| n.data()).unwrap_or_default();
    let order: Vec<_> = dom.subtree(dom.document).into_iter().collect();
    let place = |node| order.iter().position(|n| *n == node).expect("a node");
    page.engine
        .find_text(query, match_case)
        .iter()
        .map(|TextMatch { start, end }| {
            let mut out = String::new();
            for node in &order[place(start.0)..=place(end.0)] {
                let source = text(*node);
                let from = if *node == start.0 {
                    start.1 as usize
                } else {
                    0
                };
                let to = if *node == end.0 {
                    end.1 as usize
                } else {
                    source.len()
                };
                out.push_str(&source[from..to]);
            }
            out
        })
        .collect()
}

#[test]
fn text_is_matched_as_it_reads_on_the_page() {
    on_page(|| {
        let page = lay_out(
            "<p>Hello <b>wor</b>ld, hello\n     World</p><p>HELLO</p><p>world</p>",
            "",
        );
        assert_eq!(found(&page, "hello world", false).len(), 2);
        assert_eq!(found(&page, "hello", false), ["Hello", "hello", "HELLO"]);
        assert_eq!(found(&page, "HELLO", true), ["HELLO"]);
        // 段落之间不连续，单词中间的标签不影响匹配。
        assert!(found(&page, "hello world world", false).is_empty());
        assert_eq!(found(&page, "world", true), ["world", "world"]);
        assert!(found(&page, "", false).is_empty());
        assert!(found(&page, "\u{ad}", false).is_empty());
    });
}

#[test]
fn hidden_text_is_not_found_and_breaks_do_not_join_words() {
    on_page(|| {
        let page = lay_out(
            "<p>note<br>book</p><p>a<img style='width:9px;height:9px'>note</p>\
             <p style='display:none'>note</p><p style='visibility:hidden'>note</p>\
             <script>const note = 1;</script><p>no<span style='visibility:hidden'>x</span>te</p>",
            "",
        );
        assert_eq!(found(&page, "note", false).len(), 2);
        assert!(found(&page, "notebook", false).is_empty());
        assert_eq!(found(&page, "note book", false).len(), 1);
        assert!(found(&page, "anote", false).is_empty());
    });
}

#[test]
fn quotes_spaces_and_multibyte_letters_match_what_people_type() {
    on_page(|| {
        let page = lay_out(
            "<p>It\u{2019}s \u{201c}fine\u{201d}\u{a0}today</p>\
             <p style='width:60px'>搜索引擎可以很快找到网页里的文字</p><p>İstanbul straße</p>",
            "",
        );
        assert_eq!(
            found(&page, "it's \"fine\" today", false),
            ["It\u{2019}s \u{201c}fine\u{201d}\u{a0}today"]
        );
        // 折行处没有空格。
        assert_eq!(
            found(&page, "很快找到网页里的文字", false),
            ["很快找到网页里的文字"]
        );
        assert_eq!(found(&page, "stanbul", false), ["stanbul"]);
        assert_eq!(found(&page, "STRASSE", false).len(), 0);
        assert_eq!(found(&page, "İ", false), ["İ"]);
    });
}

fn colors(page: &Laid) -> (Vec<[f32; 4]>, Vec<[f32; 4]>) {
    let mut fills = Vec::new();
    let mut glyphs = Vec::new();
    for item in page.list().items.iter() {
        match item {
            PaintItem::Box(b) if b.node == 0 => fills.push(b.background_color),
            PaintItem::Glyphs { color, .. } => glyphs.push(*color),
            _ => {}
        }
    }
    (fills, glyphs)
}

#[test]
fn matches_are_shown_in_black_on_their_own_colour() {
    on_page(|| {
        let mut page = lay_out("<p style='color:white'>one two one</p><p>one</p>", "");
        let before = page.list();
        let matches: Arc<[_]> = page.engine.find_text("one", false).into();
        assert_eq!(matches.len(), 3);
        assert!(page.engine.show_matches(Arc::clone(&matches), Some(1)));
        assert!(!page.engine.show_matches(Arc::clone(&matches), Some(1)));
        let (fills, glyphs) = colors(&page);
        assert_eq!(fills.len(), 3);
        assert_eq!(fills[0], fills[2]);
        assert_ne!(fills[0], fills[1]);
        let black = [0., 0., 0., 1.];
        assert_eq!(glyphs, [black, [1.; 4], black, black]);
        // 关闭查找后恢复原来的画面。
        assert!(page.engine.show_matches(Arc::default(), None));
        assert!(page.list().items.iter().eq(before.items.iter()));
        assert!(!page.engine.show_matches(Arc::default(), None));
    });
}

/// 页面更新时的局部重绘与重新排版的结果一致，移除的文字不再高亮。
#[test]
fn highlights_follow_the_page_as_it_changes() {
    on_page(|| {
        let mut page = lay_out(
            "<p id=a>find me</p><p id=b>find <b>me</b> too</p><ul id=c><li>find</li></ul>",
            "",
        );
        let matches: Arc<[_]> = page.engine.find_text("find", false).into();
        page.engine.show_matches(Arc::clone(&matches), Some(0));
        for script in [
            "document.querySelector('#b b').textContent = 'someone'",
            "document.querySelector('#a').style.color = 'red'",
            "document.querySelector('#c').insertAdjacentHTML('beforeend', '<li>more</li>')",
            "document.querySelector('#a').style.marginTop = '40px'",
            "document.querySelector('#a').remove()",
        ] {
            page.runtime.eval(script).expect("the script runs");
            let update = page.document.update();
            page.engine.update(&update.snapshot, &update.changes);
            let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
            fresh.update(&update.snapshot, &Default::default());
            fresh.show_matches(Arc::clone(&matches), Some(0));
            page.snapshot = update.snapshot;
            let kept = page.engine.ensure_display_list();
            let again = fresh.ensure_display_list();
            assert!(kept.items.iter().eq(again.items.iter()), "{script}");
        }
        assert_eq!(colors(&page).0.len(), 2);
        let rects = page.engine.match_rects(&matches);
        assert!(rects[0].is_none() && rects[1].is_some() && rects[2].is_some());
    });
}

#[test]
fn only_matches_out_of_sight_are_scrolled_to() {
    on_page(|| {
        let page = lay_out(
            "<div id=bar style='position:fixed;top:0;left:0;right:0;height:50px;background:#fff'>bar</div>\
             <p style='margin:20px 0 0'>covered</p><p style='margin-top:100px'>shown</p>\
             <div id=box style='height:100px;overflow:auto'><p style='margin-top:900px'>inner</p>\
             <p style='margin-top:300px'>end</p></div>\
             <p style='margin-top:2000px'>below</p><p style='margin-top:900px'>last</p>",
            "",
        );
        let plan = |query: &str| {
            let matches = page.engine.find_text(query, false);
            assert_eq!(matches.len(), 1, "{query}");
            page.engine.plan_reveal_match(&matches[0])
        };
        assert!(plan("shown").is_empty());
        assert!(plan("bar").is_empty());
        // 页面顶端没有可以继续滚动的余地。
        assert!(plan("covered").is_empty());
        let inner = plan("inner");
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].0, page.node("box"));
        assert!((800. ..900.).contains(&inner[0].2[1]), "{inner:?}");
        let below = plan("below");
        assert_eq!(below.len(), 1);
        assert_eq!(below[0].0, page.node("html"));
        assert!(below[0].2[1] > 1500., "{below:?}");
    });
}
