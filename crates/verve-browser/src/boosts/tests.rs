use super::*;
use verve_dom::Dom;

#[test]
fn a_rule_belongs_to_one_profile_and_one_http_origin() {
    let site = origin("https://User:p@EXAMPLE.org:443/a?q=1#ok").expect("https");
    assert_eq!(site, "https://example.org");
    let mut store = BoostStore::default();
    let rule = Boost {
        palette: Palette::Ink,
        ..Default::default()
    };
    store.set(2, &site, rule.clone());
    let json = serde_json::to_string(&store).expect("serialized");
    let mut store: BoostStore = serde_json::from_str(&json).expect("restored");
    assert_eq!(store.rule(2, &site), Some(&rule));
    assert!(store.rule(1, &site).is_none());
    for other in [
        "http://example.org",
        "https://example.org:8443",
        "https://www.example.org",
        "https://example.org.evil",
        "https://example.org@other.test/",
    ] {
        assert!(store.rule(2, &origin(other).expect("web URL")).is_none());
    }
    for other in [
        "about:blank",
        "data:,text",
        "verve://start",
        "blob:https://example.org/a",
        "",
    ] {
        assert_eq!(origin(other), None);
    }
    store.set(2, &site, Boost::default());
    assert_eq!(store, BoostStore::default());
}

#[test]
fn approval_is_for_the_exact_active_script_only() {
    let mut candidate = Boost {
        javascript: "window.runs++".into(),
        ..Default::default()
    };
    assert!(candidate.script().is_none());
    candidate.run_script = true;
    assert!(candidate.needs_approval(None));
    let approved = candidate.clone();
    candidate.font = Typeface::Serif;
    assert!(!candidate.needs_approval(Some(&approved)));
    candidate.javascript.push(';');
    assert!(candidate.needs_approval(Some(&approved)));
    candidate.enabled = false;
    assert!(candidate.script().is_none());
    assert!(candidate.stylesheet().is_empty());
    assert!(approved.needs_approval(Some(&candidate)));
}

#[test]
fn eraser_prefers_unique_ids_and_preserves_sibling_identity() {
    let mut dom = Dom::new();
    let wrapper = dom.create_element("div");
    dom.set_attr(wrapper, "id", "sidebar");
    dom.append(dom.body, wrapper);
    let ad = dom.create_element("aside");
    let note = dom.create_element("aside");
    dom.append(wrapper, ad);
    dom.append(wrapper, note);
    let text = dom.create_text("hide this");
    dom.append(note, text);
    assert_eq!(selector(&dom, wrapper).as_deref(), Some("#sidebar"));
    let selected = selector(&dom, text).expect("text's container");
    assert!(selected.starts_with("#sidebar > "));
    assert_eq!(dom.query_all(dom.document, &selected), vec![note]);
    assert!(selector(&dom, dom.body).is_none());
    assert!(selector(&dom, dom.html).is_none());
    assert!(selector(&dom, dom.head).is_none());
}

#[test]
fn untrusted_markup_cannot_add_rules_through_the_eraser() {
    let mut dom = Dom::new();
    for id in ["bad{}body{color:red}", "ad-slot", "ad-slot", "#button,body"] {
        let element = dom.create_element("span");
        dom.set_attr(element, "id", id);
        dom.append(dom.body, element);
    }
    for element in dom.children(dom.body) {
        let selected = selector(&dom, *element).expect("structural selector");
        assert!(!selected.contains(['{', '}', ',', '#']));
        assert_eq!(dom.query_all(dom.document, &selected), vec![*element]);
    }
}
