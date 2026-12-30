use super::*;
use crate::dom::{ShadowMode, SlotAssignment};

fn child(dom: &mut Dom, parent: NodeId, tag: &str) -> NodeId {
    let id = dom.create_element(tag);
    dom.append(parent, id);
    id
}

fn check(
    dom: &Dom,
    list: &SelectorList,
    context: &MatchContext,
    memo: &mut MatchMemo,
    anchor: NodeId,
    expected: bool,
) {
    assert_eq!(list.matches_with(dom, anchor, context), expected);
    assert_eq!(list.matches_cached(dom, anchor, context, memo), expected);
}

#[test]
fn deep_descendant_queries_share_one_walk_per_pass() {
    let mut dom = Dom::new();
    let mut path = vec![dom.body];
    for _ in 0..48 {
        let parent = *path.last().expect("root");
        path.push(child(&mut dom, parent, "div"));
    }
    let leaf = *path.last().expect("leaf");
    let list = SelectorList::parse(":has(.hit)").expect("selector");
    let context = MatchContext::default();
    for present in [false, true, false] {
        if present {
            dom.set_attr(leaf, "class", "hit");
        } else {
            dom.remove_attr(leaf, "class");
        }
        // 同一选择器跨轮使用，变更后不能沿用上一轮的正负结果。
        let mut memo = MatchMemo::default();
        for &id in &path {
            check(&dom, &list, &context, &mut memo, id, present && id != leaf);
        }
        assert!(
            memo.relative_visits <= path.len(),
            "{}",
            memo.relative_visits
        );
    }
}

#[test]
fn child_misses_do_not_cover_grandchildren() {
    let mut dom = Dom::new();
    let root = dom.body;
    let parent = child(&mut dom, root, "section");
    let hit = child(&mut dom, parent, "em");
    let list = SelectorList::parse(":has(> em)").expect("selector");
    let context = MatchContext::default();
    let mut memo = MatchMemo::default();
    for (id, expected) in [(root, false), (parent, true), (hit, false)] {
        check(&dom, &list, &context, &mut memo, id, expected);
    }
}

#[test]
fn sibling_queries_share_only_overlapping_ranges_and_skip_text() {
    let mut dom = Dom::new();
    let root = dom.body;
    let mut row = Vec::new();
    for tag in ["i", "i", "em", "i", "em", "i", "i"] {
        let space = dom.create_text(" ");
        dom.append(root, space);
        row.push(child(&mut dom, root, tag));
    }
    let context = MatchContext::default();
    for query in [":has(+ em)", ":has(~ em)"] {
        let list = SelectorList::parse(query).expect("selector");
        let mut memo = MatchMemo::default();
        for index in [0, 1, 2, 3, 4, 5, 6, 2, 0] {
            let expected = if query == ":has(+ em)" {
                matches!(index, 1 | 3)
            } else {
                index < 4
            };
            check(&dom, &list, &context, &mut memo, row[index], expected);
        }
        assert!(
            memo.relative_visits <= row.len(),
            "{query}: {}",
            memo.relative_visits
        );
    }
}

#[test]
fn descendant_cache_does_not_cross_shadow_hosts_or_slots() {
    let mut dom = Dom::new();
    let body = dom.body;
    let host = child(&mut dom, body, "div");
    let shadow = dom
        .attach_shadow(host, ShadowMode::Open, false, SlotAssignment::Named)
        .expect("shadow root");
    let inner = child(&mut dom, shadow, "section");
    let slot = child(&mut dom, inner, "slot");
    child(&mut dom, inner, "em");
    let light = child(&mut dom, host, "section");
    child(&mut dom, light, "strong");
    let context = MatchContext {
        scope: Some(host),
        ..MatchContext::default()
    };
    for (query, expected) in [(":host:has(em)", true), (":host:has(strong)", false)] {
        let list = SelectorList::parse(query).expect("selector");
        let mut memo = MatchMemo::default();
        check(&dom, &list, &context, &mut memo, host, expected);
    }
    for (query, inside) in [(":has(em)", true), (":has(strong)", false)] {
        let list = SelectorList::parse(query).expect("selector");
        let mut memo = MatchMemo::default();
        for (id, expected) in [
            (host, !inside),
            (inner, inside),
            (slot, false),
            (light, !inside),
        ] {
            check(&dom, &list, &context, &mut memo, id, expected);
        }
    }
}

fn compare_walk(dom: &Dom, anchors: &[NodeId], query: &str) -> (usize, usize) {
    let list = SelectorList::parse(query).expect("selector");
    let [Pseudo::Has(inner)] = list.0[0].subject().pseudo.as_slice() else {
        panic!("expected :has()");
    };
    let selector = &inner.0[0];
    let mut reference = MatchMemo::default();
    let mut optimized = MatchMemo::default();
    let context = MatchContext::default();
    for &anchor in anchors {
        let expected = selector.matches_relative_general(dom, anchor, &context, &mut reference);
        assert_eq!(
            selector.matches_relative(dom, anchor, &context, &mut optimized),
            expected,
            "{query} at {anchor:?}"
        );
    }
    (reference.relative_visits, optimized.relative_visits)
}

#[test]
fn overlapping_searches_match_general_walk_with_linear_visits() {
    let mut dom = Dom::new();
    let mut path = vec![dom.body];
    let mut row = Vec::new();
    for _ in 0..49 {
        let parent = *path.last().expect("root");
        path.push(child(&mut dom, parent, "div"));
        let root = dom.body;
        row.push(child(&mut dom, root, "i"));
    }
    // 49 个查询点，无命中和仅末端命中时，原通用遍历都要比较 1,176 个候选。
    for hit in [false, true] {
        if hit {
            for &id in [path.last().unwrap(), row.last().unwrap()] {
                dom.set_attr(id, "class", "last");
                dom.set_attr(id, "data-x", "x");
            }
        }
        for (ids, query) in [
            (&path[1..], ":has(div.last[data-x=x])"),
            (&row[..], ":has(~ i.last[data-x=x])"),
        ] {
            assert_eq!(compare_walk(&dom, ids, query), (1176, 48), "{query}");
        }
    }
}

#[test]
fn mixed_order_relative_queries_match_the_general_walk() {
    let mut dom = Dom::new();
    let mut nodes = vec![dom.body];
    for i in 1..100 {
        let parent = nodes[(i - 1) / 5];
        let id = child(&mut dom, parent, if i % 4 == 1 { "i" } else { "div" });
        if i % 7 == 0 {
            dom.set_attr(id, "class", "hit");
        }
        let text = dom.create_text(" ");
        dom.append(parent, text);
        nodes.push(id);
    }
    for query in [
        ":has(i.hit)",
        ":has(~ div.hit)",
        ":has(+ .hit)",
        ":has(> .hit)",
        ":has(div > .hit)",
        ":has(~ :not(.hit))",
        ":has(> :first-child)",
    ] {
        for _ in 0..3 {
            compare_walk(&dom, &nodes, query);
            nodes.reverse();
            nodes.rotate_right(31);
        }
    }
}

#[test]
fn missing_root_class_skips_repeated_searches_but_preserves_later_matches() {
    let mut dom = Dom::new();
    let body = dom.body;
    for _ in 0..640 {
        child(&mut dom, body, "section");
    }
    let absent = ":has(.late)";
    for _ in 0..3 {
        // 每次使用全新匹配缓存。首次构建类名摘要后，其余轮次不再扫描节点。
        assert_eq!(compare_walk(&dom, &[body], absent), (640, 0));
    }
    let original = dom.clone();
    let item = child(&mut dom, body, "em");
    dom.set_attr(item, "class", "late badge");
    let matches = |dom: &Dom, query: &str| {
        let list = SelectorList::parse(query).expect("selector");
        list.matches_with(dom, body, &MatchContext::default())
    };
    assert!(matches(&dom, ":has(.missing, em.late.badge)"));
    assert!(!matches(&original, absent));
    dom.remove_attr(item, "class");
    assert!(!matches(&dom, absent));
    dom.add_class_token(item, "by-token");
    assert!(matches(&dom, ":has(.by-token)"));
    dom.change_classes(item, |classes| classes.push("by-list".to_owned()));
    assert!(matches(&dom, ":has(.by-list)"));
    crate::html::parse_into(&mut dom, body, "<span class='by-parse'></span>");
    assert!(matches(&dom, ":has(.by-parse)"));

    // 断开的子树可能在不修改任何类名的情况下挂接到新位置。
    let section = dom.create_element("section");
    let leaf = child(&mut dom, section, "i");
    dom.set_attr(leaf, "class", "detached");
    assert!(!matches(&dom, ":has(.detached)"));
    dom.append(body, section);
    assert!(matches(&dom, ":has(.detached)"));
    let copy = dom.clone_node(section, true).unwrap();
    dom.detach(section);
    assert!(!matches(&dom, ":has(.detached)"));
    dom.append(body, copy);
    assert!(matches(&dom, ":has(.detached)"));
}

#[test]
fn raw_node_replacement_and_saturated_hints_cannot_hide_a_class() {
    let mut dom = Dom::new();
    let body = dom.body;
    for _ in 0..520 {
        child(&mut dom, body, "i");
    }
    let id = dom.create_element("section");
    let probe = SelectorList::parse(":has(.raw)").unwrap();
    let context = MatchContext::default();
    assert!(!probe.matches_with(&dom, body, &context));
    let mut other = Dom::new();
    let external = other.create_element("aside");
    other.set_attr(external, "class", "raw");
    *dom.get_mut(id).unwrap() = other.get(external).unwrap().clone();
    dom.append(body, id);
    assert!(probe.matches_with(&dom, body, &context));
    // 反复覆盖会产生很多只增不删的位；它们只能使匹配退回精确查找。
    for index in 0..20_000 {
        dom.set_attr(id, "class", &format!("token-{index}"));
    }
    assert!(!probe.matches_with(&dom, body, &context));
    assert!(
        SelectorList::parse(":has(.token-19999)")
            .unwrap()
            .matches_with(&dom, body, &context)
    );
}

#[test]
fn dynamic_states_skip_only_impossible_branches() {
    let mut dom = Dom::new();
    let body = dom.body;
    let link = child(&mut dom, body, "a");
    dom.add_class(link, "anchor");
    for query in [
        ":has(a.anchor:focus-visible)",
        ":has(:focus)",
        ":has(:focus-within)",
        ":has(:hover)",
        ":has(:active)",
    ] {
        assert_eq!(compare_walk(&dom, &[body], query), (1, 0));
    }
    let check_state = |dom: &Dom, query: &str, probe: Option<NodeId>| {
        let context = MatchContext {
            hover_probe: probe,
            ..MatchContext::default()
        };
        SelectorList::parse(query)
            .unwrap()
            .matches_with(dom, body, &context)
    };
    assert!(check_state(&dom, ":has(:not(:focus-visible))", None));
    assert!(check_state(&dom, ":has(:focus-visible, a)", None));
    assert!(check_state(&dom, ":has(:is(:focus, a))", None));
    for query in [":has(:hover)", ":has(:active)"] {
        assert!(check_state(&dom, query, Some(link)));
    }
    dom.focused = Some(link);
    assert!(check_state(&dom, ":has(:focus)", None));
    assert!(!check_state(&dom, ":has(:focus-visible)", None));
    dom.focus_visible = true;
    dom.set_hovered(vec![link, body]);
    dom.active = Some(link);
    for query in [
        ":has(a.anchor:focus-visible)",
        ":has(:focus-within)",
        ":has(:hover)",
        ":has(:active)",
    ] {
        assert!(check_state(&dom, query, None));
    }
}
