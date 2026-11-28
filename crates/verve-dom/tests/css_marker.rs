//! List markers: the `::marker` box every list item has, the `list-item` counter it counts
//! (`<ol start>`, `reversed`, `<li value>`), what `list-style-type` makes of its text, and the
//! `list-style` shorthand.

mod common;

use common::{Page, on_page, styled};
use verve_dom::NodeId;
use verve_dom::css::{ContentItem, PseudoElement};

/// The text of the `::marker` of `node`, `None` when it has no box.
fn marker_of(page: &Page, node: NodeId) -> Option<String> {
    let snapshot = page.document.snapshot();
    let found = snapshot.pseudo.get(&(node, PseudoElement::Marker))?;
    Some(
        found
            .content
            .iter()
            .map(|item| match item {
                ContentItem::Text(text) => text.as_str(),
                _ => "",
            })
            .collect(),
    )
}

/// The marker texts of every `li` under the first element `selector` finds, in document order.
fn markers(page: &Page, selector: &str) -> Vec<String> {
    let list = page.find(selector);
    // The items first, so the borrow of the tree is over before a snapshot is taken.
    let items: Vec<NodeId> = {
        let dom = page.document.dom();
        dom.subtree(list)
            .into_iter()
            .filter(|node| dom.get(*node).and_then(|n| n.tag()) == Some("li"))
            .collect()
    };
    items
        .into_iter()
        .map(|item| marker_of(page, item).expect("a list item has a marker"))
        .collect()
}

#[test]
fn every_list_item_has_a_marker_with_no_rule_written_for_it() {
    on_page(|| {
        let page = styled("", "<ul id=a><li>x</li></ul><ol id=b><li>y</li></ol>");
        let item = page.find("#a li");
        // A bullet is drawn from the type, so it generates no text.
        assert_eq!(marker_of(&page, item).as_deref(), Some(""));
        assert_eq!(markers(&page, "#b"), vec!["1. "]);
        // What is not a list item has none.
        let page = styled("", "<div id=d>x</div>");
        assert_eq!(marker_of(&page, page.find("#d")), None);
    });
}

#[test]
fn an_ordered_list_counts_from_one() {
    on_page(|| {
        let page = styled("", "<ol id=l><li>a</li><li>b</li><li>c</li></ol>");
        assert_eq!(markers(&page, "#l"), vec!["1. ", "2. ", "3. "]);
    });
}

#[test]
fn start_reversed_and_value_set_the_count() {
    on_page(|| {
        let page = styled(
            "",
            r#"<ol id=a start=5><li>a</li><li>b</li></ol>
               <ol id=b reversed><li>a</li><li>b</li><li>c</li></ol>
               <ol id=c reversed start=10><li>a</li><li>b</li></ol>
               <ol id=d><li>a</li><li value=7>b</li><li>c</li><li value=-1>d</li><li>e</li></ol>"#,
        );
        assert_eq!(markers(&page, "#a"), vec!["5. ", "6. "]);
        assert_eq!(markers(&page, "#b"), vec!["3. ", "2. ", "1. "]);
        assert_eq!(markers(&page, "#c"), vec!["10. ", "9. "]);
        assert_eq!(
            markers(&page, "#d"),
            vec!["1. ", "7. ", "8. ", "-1. ", "0. "]
        );
    });
}

#[test]
fn a_reversed_list_does_not_count_the_items_of_the_lists_in_it() {
    on_page(|| {
        let page = styled(
            "",
            "<ol id=l reversed><li>a<ol><li>x</li><li>y</li></ol></li><li>b</li></ol>",
        );
        // In document order a, x, y, b: the reversed list has two items (2, 1), and the list in it
        // counts up on its own (1, 2).
        assert_eq!(markers(&page, "#l"), vec!["2. ", "1. ", "2. ", "1. "]);
    });
}

#[test]
fn a_bullet_list_inside_another_changes_its_bullet_as_the_user_agent_sheet_has_it() {
    on_page(|| {
        let page = styled(
            "",
            "<ul id=a><li>a<ul id=b><li>b<ul id=c><li>c<ul id=d><li>d</li></ul></li></ul></li></ul></li></ul>
             <ol id=o><li>x<ul id=p><li>y</li></ul></li></ol>",
        );
        let snapshot = page.document.snapshot();
        let kind = |id: &str| {
            snapshot
                .style(page.find(id), "list-style-type")
                .map(str::to_owned)
                .unwrap_or_default()
        };
        assert_eq!(
            ["#a", "#b", "#c", "#d", "#o", "#p"].map(kind),
            ["disc", "circle", "square", "square", "decimal", "circle"]
        );
    });
}

#[test]
fn a_nested_list_counts_on_its_own_and_the_outer_one_goes_on() {
    on_page(|| {
        let page = styled(
            "",
            "<ol id=l><li>a<ol><li>b</li><li>c</li></ol></li><li>d</li></ol>",
        );
        assert_eq!(markers(&page, "#l"), vec!["1. ", "1. ", "2. ", "2. "]);
    });
}

#[test]
fn each_type_writes_its_number() {
    on_page(|| {
        let page = styled(
            ".dlz { list-style-type: decimal-leading-zero }
             .la { list-style-type: lower-alpha } .ua { list-style-type: upper-alpha }
             .ll { list-style-type: lower-latin } .ul { list-style-type: upper-latin }
             .lr { list-style-type: lower-roman } .ur { list-style-type: upper-roman }
             .lg { list-style-type: lower-greek } .un { list-style-type: arabic-indic }",
            r#"<ol id=a class=dlz start=9><li>a</li><li>b</li><li>c</li></ol>
               <ol id=b class=la start=26><li>a</li><li>b</li></ol>
               <ol id=c class=ua><li>a</li><li>b</li></ol>
               <ol id=d class=ll><li>a</li></ol><ol id=e class=ul><li>a</li></ol>
               <ol id=f class=lr start=4><li>a</li><li>b</li></ol>
               <ol id=g class=ur start=1994><li>a</li></ol>
               <ol id=h class=lg><li>a</li><li>b</li></ol>
               <ol id=i class=un><li>a</li></ol>"#,
        );
        assert_eq!(markers(&page, "#a"), vec!["09. ", "10. ", "11. "]);
        assert_eq!(markers(&page, "#b"), vec!["z. ", "aa. "]);
        assert_eq!(markers(&page, "#c"), vec!["A. ", "B. "]);
        assert_eq!(markers(&page, "#d"), vec!["a. "]);
        assert_eq!(markers(&page, "#e"), vec!["A. "]);
        assert_eq!(markers(&page, "#f"), vec!["iv. ", "v. "]);
        assert_eq!(markers(&page, "#g"), vec!["MCMXCIV. "]);
        assert_eq!(markers(&page, "#h"), vec!["α. ", "β. "]);
        // A numbering the engine does not know counts in decimal.
        assert_eq!(markers(&page, "#i"), vec!["1. "]);
    });
}

#[test]
fn a_string_type_is_the_marker_and_none_and_the_symbols_have_no_text() {
    on_page(|| {
        let page = styled(
            ".s { list-style-type: '- ' } .z { list-style-type: '\\200B' }
             .n { list-style-type: none } .c { list-style-type: circle }",
            r#"<ul id=a class=s><li>a</li></ul><ul id=b class=z><li>a</li></ul>
               <ul id=c class=n><li>a</li></ul><ul id=d class=c><li>a</li></ul>"#,
        );
        assert_eq!(markers(&page, "#a"), vec!["- "]);
        assert_eq!(markers(&page, "#b"), vec!["\u{200B}"]);
        // `none` has nothing to show, so it has no box (a hover on its item is a repaint).
        assert_eq!(marker_of(&page, page.find("#c li")), None);
        assert_eq!(markers(&page, "#d"), vec![""]);
    });
}

#[test]
fn marker_content_replaces_the_text_and_can_read_the_counter() {
    on_page(|| {
        let page = styled(
            ".c li::marker { content: '>> ' }
             .n li::marker { content: counter(list-item) ') '; color: red }
             .x li::marker { content: none }",
            r#"<ul id=a class=c><li>a</li></ul>
               <ol id=b class=n><li>a</li><li>b</li></ol>
               <ol id=c class=x><li>a</li></ol>"#,
        );
        assert_eq!(markers(&page, "#a"), vec![">> "]);
        assert_eq!(markers(&page, "#b"), vec!["1) ", "2) "]);
        assert_eq!(markers(&page, "#c"), vec![""]);
        let snapshot = page.document.snapshot();
        let item = page.find("#b li");
        let marker = &snapshot.pseudo[&(item, PseudoElement::Marker)];
        assert_eq!(
            marker.style.get("color").map(String::as_str),
            Some("rgb(255, 0, 0)")
        );
    });
}

#[test]
fn a_page_that_counts_list_item_itself_is_taken_at_its_word() {
    on_page(|| {
        // Electron 39.8.10: the increment is kept, and the reset on the list is not (its own
        // start is what the list counts from).
        let page = styled(
            "#l { counter-reset: list-item 10 } #l li { counter-increment: list-item 5 }",
            "<ol id=l><li>a</li><li>b</li></ol>",
        );
        assert_eq!(markers(&page, "#l"), vec!["5. ", "10. "]);
        let page = styled(
            "#l { counter-reset: list-item 10 }",
            "<ol id=l start=5><li>a</li><li>b</li></ol>",
        );
        assert_eq!(markers(&page, "#l"), vec!["5. ", "6. "]);
    });
}

#[test]
fn decimal_leading_zero_counts_the_sign_in_its_two_digits() {
    on_page(|| {
        // Electron 39.8.10.
        let page = styled(
            "ol { list-style-type: decimal-leading-zero }",
            "<ol id=a start=-1><li>a</li><li>b</li><li>c</li></ol>
             <ol id=b start=-12><li>a</li><li>b</li></ol>",
        );
        assert_eq!(markers(&page, "#a"), vec!["-1. ", "00. ", "01. "]);
        assert_eq!(markers(&page, "#b"), vec!["-12. ", "-11. "]);
    });
}

#[test]
fn a_reversed_list_steps_by_the_list_the_item_is_in_and_counts_the_items_that_are_shown() {
    on_page(|| {
        // Electron 39.8.10: items under a wrapper count, and step down.
        let page = styled(
            "",
            "<ol id=l reversed><div><li>a</li><li>b</li></div><li>c</li></ol>",
        );
        assert_eq!(markers(&page, "#l"), vec!["3. ", "2. ", "1. "]);
        // A hidden item, or one in a hidden wrapper, is not counted.
        let page = styled(
            "",
            "<ol id=l reversed><li id=a>a</li><li style='display:none'>h</li>
             <div style='display:none'><li>w</li></div><li id=b>b</li></ol>",
        );
        assert_eq!(marker_of(&page, page.find("#a")).as_deref(), Some("2. "));
        assert_eq!(marker_of(&page, page.find("#b")).as_deref(), Some("1. "));
    });
}

#[test]
fn a_summary_is_a_list_item_that_does_not_count_and_shows_a_triangle() {
    on_page(|| {
        // Electron 39.8.10: `1. ` for the item, a triangle for its summary (which does not
        // count, also when the page says `summary { display: list-item }`), `2. ` for the next.
        let page = styled(
            ".pre summary { display: list-item }",
            "<ol id=l class=pre><li id=a><details id=d><summary id=s>Q</summary>A</details></li>
             <li id=b>next</li></ol>
             <details open><summary id=o>Open</summary>x</details>",
        );
        assert_eq!(marker_of(&page, page.find("#a")).as_deref(), Some("1. "));
        assert_eq!(marker_of(&page, page.find("#b")).as_deref(), Some("2. "));
        assert_eq!(marker_of(&page, page.find("#s")).as_deref(), Some(""));
        let snapshot = page.document.snapshot();
        let get = |id: &str, property: &str| {
            snapshot
                .style(page.find(id), property)
                .map(str::to_owned)
                .unwrap_or_default()
        };
        assert_eq!(get("#s", "display"), "list-item");
        assert_eq!(get("#s", "list-style-type"), "disclosure-closed");
        assert_eq!(get("#s", "list-style-position"), "inside");
        assert_eq!(get("#o", "list-style-type"), "disclosure-open");
    });
}

#[test]
fn a_list_style_that_a_variable_says_is_opened_when_it_is_read() {
    on_page(|| {
        let page = styled(
            "#a { --x: square inside; list-style: var(--x) }",
            "<ul id=a><li>x</li></ul>",
        );
        let snapshot = page.document.snapshot();
        let get = |property: &str| snapshot.style(page.find("#a"), property).map(str::to_owned);
        assert_eq!(get("list-style-type").as_deref(), Some("square"));
        assert_eq!(get("list-style-position").as_deref(), Some("inside"));
    });
}

#[test]
fn an_item_with_no_marker_to_show_has_no_box_unless_a_rule_gives_it_content() {
    on_page(|| {
        let page = styled(
            "ul { list-style: none } #c li::marker { content: '+ ' }",
            "<ul id=a><li>a</li></ul><ul id=c><li>c</li></ul>",
        );
        assert_eq!(marker_of(&page, page.find("#a li")), None);
        assert_eq!(marker_of(&page, page.find("#c li")).as_deref(), Some("+ "));
    });
}

#[test]
fn inserting_a_list_item_renumbers_the_ones_after_it() {
    on_page(|| {
        let mut page = styled("", "<ol id=l><li id=a>a</li><li id=b>b</li></ol>");
        assert_eq!(markers(&page, "#l"), vec!["1. ", "2. "]);
        page.eval(
            "const x = document.createElement('li'); x.textContent = 'x'; \
             document.getElementById('l').insertBefore(x, document.getElementById('a'))",
        );
        let update = page.document.update();
        assert_eq!(markers(&page, "#l"), vec!["1. ", "2. ", "3. "]);
        // The items whose number changed are told to have changed.
        let b = page.find("#b");
        assert!(update.changes.restyled.contains(&b));
        page.eval("document.getElementById('a').remove()");
        page.document.update();
        assert_eq!(markers(&page, "#l"), vec!["1. ", "2. "]);
    });
}

#[test]
fn the_list_style_shorthand_opens_into_its_longhands() {
    on_page(|| {
        let page = styled(
            "#a { list-style: square inside } #b { list-style: none } #c { list-style: url(a.png) }
             #d { list-style: decimal outside none }",
            "<ul id=a><li>x</li></ul><ul id=b><li>x</li></ul><ul id=c><li>x</li></ul><ul id=d><li>x</li></ul>",
        );
        let snapshot = page.document.snapshot();
        let get = |id: &str, property: &str| {
            snapshot
                .style(page.find(id), property)
                .map(str::to_owned)
                .unwrap_or_default()
        };
        assert_eq!(get("#a", "list-style-type"), "square");
        assert_eq!(get("#a", "list-style-position"), "inside");
        assert_eq!(get("#b", "list-style-type"), "none");
        assert_eq!(get("#b", "list-style-image"), "none");
        assert_eq!(get("#c", "list-style-image"), "url(a.png)");
        assert_eq!(get("#c", "list-style-type"), "disc");
        assert_eq!(get("#d", "list-style-type"), "decimal");
        // The items inherit the longhands.
        assert_eq!(get("#a li", "list-style-position"), "inside");
        assert_eq!(markers(&page, "#d"), vec!["1. "]);
        assert_eq!(marker_of(&page, page.find("#b li")), None);
    });
}
