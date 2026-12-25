use super::*;

#[test]
fn a_tree_is_built_moved_and_read() {
    let mut dom = Dom::new();
    let div = dom.create_element("DIV");
    let span = dom.create_element("span");
    dom.append(dom.body, div);
    dom.append(div, span);
    dom.set_text(span, "hi");
    assert_eq!(dom.text_content(dom.body), "hi");
    assert!(dom.is_connected(span));
    // No loops.
    assert!(!dom.append(span, div));
    dom.detach(div);
    assert!(!dom.is_connected(span));
    let fragment = dom.create_fragment();
    let a = dom.create_text("a");
    let b = dom.create_text("b");
    dom.append(fragment, a);
    dom.append(fragment, b);
    dom.append(dom.body, fragment);
    assert_eq!(dom.text_content(dom.body), "ab");
    assert!(dom.children(fragment).is_empty());
}

#[test]
fn classes_attributes_and_fields() {
    let mut dom = Dom::new();
    let input = dom.create_element("input");
    dom.set_attr(input, "class", "a  b");
    dom.add_class(input, "c");
    dom.remove_class(input, "a");
    assert_eq!(dom.get_attr(input, "class").as_deref(), Some("b c"));
    dom.set_value(input, "typed");
    assert_eq!(dom.value(input), "typed");
    dom.set_attr(input, "style", "display: none; color: red !important");
    assert_eq!(dom.get(input).unwrap().style_value("color"), Some("red"));
    assert_eq!(
        dom.get_attr(input, "style").as_deref(),
        Some("display: none; color: red !important")
    );
    assert_eq!(
        dom.style_text(input),
        "display: none; color: red !important;"
    );
    assert_eq!(css_name("backgroundColor"), "background-color");
    assert_eq!(css_name("webkitTransform"), "-webkit-transform");
    assert_eq!(camel_name("-webkit-transform"), "webkitTransform");
}

#[test]
fn mutations_are_recorded_while_asked_for() {
    let mut dom = Dom::new();
    let div = dom.create_element("div");
    dom.append(dom.body, div);
    assert!(!dom.has_mutations());
    dom.record_mutations = true;
    dom.set_attr(div, "id", "x");
    let text = dom.create_text("t");
    dom.append(div, text);
    dom.set_text(text, "u");
    let found = dom.take_mutations();
    assert_eq!(found.len(), 3);
    assert!(matches!(&found[0], Mutation::Attributes { name, old: None, .. } if name == "id"));
    assert!(matches!(&found[1], Mutation::ChildList { added, .. } if added == &vec![text]));
    assert!(matches!(&found[2], Mutation::CharacterData { old, .. } if old == "t"));
}
