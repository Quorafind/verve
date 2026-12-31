use verve::Runtime;
use verve_dom::{Key, Modifiers, Options, Pointer};
use verve_page::{
    CompositionEvent, PageInput, PersonOutcome, PointerKind, dispatch_person_input, live_node,
};

fn eval_text(runtime: &mut Runtime, script: &str) -> String {
    let val = runtime.eval(script).expect("eval");
    verve::native::text_of(&val, runtime.context()).expect("string")
}

fn setup_input_doc() -> (Runtime, verve_dom::Document) {
    let mut runtime = Runtime::new();
    let doc = verve_dom::install(&mut runtime, Options::default()).expect("dom");
    doc.load_html(
        &mut runtime,
        "http://input.test/",
        r##"<!doctype html>
        <input id="inp" type="text">
        <select id="sel"><option value="a">A</option><option value="b">B</option></select>
        <input id="col" type="color" value="#000000">
        <div id="box">hi</div>
        <script>
          window.__events = [];
          const inp = document.getElementById('inp');
          inp.focus();
          window.addEventListener('keydown', e => {
            window.__events.push('kd:' + e.key);
            if (e.key === 'x') e.preventDefault();
          });
          document.getElementById('box').addEventListener('contextmenu', e => {
            if (window.__blockMenu) e.preventDefault();
          });
        </script>"##,
    );
    (runtime, doc)
}

#[test]
fn dispatch_person_input_routes_keys_text_and_ime_composition() {
    let (mut runtime, doc) = setup_input_doc();

    // Unhandled keydown returns PersonOutcome::KeyUnhandled; prevented keydown returns None.
    let unhandled = dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Key {
            down: true,
            key: Key::char('a'),
        },
    );
    assert!(matches!(
        unhandled,
        Some(PersonOutcome::KeyUnhandled(ref k)) if k.key == "a"
    ));

    let prevented = dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Key {
            down: true,
            key: Key::char('x'),
        },
    );
    assert!(prevented.is_none());

    // Text and IME composition update/commit/cancel mutate focused input cleanly.
    dispatch_person_input(&mut runtime, &doc, PageInput::Text("hi".into()));
    dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Composition(CompositionEvent::Update {
            text: "ni".into(),
            selection: Some(0..2),
        }),
    );
    dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Composition(CompositionEvent::Commit("你".into())),
    );
    dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Composition(CompositionEvent::Update {
            text: "tmp".into(),
            selection: None,
        }),
    );
    dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Composition(CompositionEvent::Cancel),
    );
    // Unprevented 'a' typed into the input, prevented 'x' did not, then "hi" + IME commit "你".
    assert_eq!(
        eval_text(&mut runtime, "document.getElementById('inp').value"),
        "ahi你"
    );
}

#[test]
fn dispatch_person_input_routes_select_choose_and_color_pick() {
    let (mut runtime, doc) = setup_input_doc();
    let root = doc.document_node();
    let sel_id = doc.dom().element_by_id(root, "sel").expect("sel node");
    let col_id = doc.dom().element_by_id(root, "col").expect("col node");

    // Unfocused select ignores stale popup choice; focusing it allows Choose to update value.
    dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Choose {
            select: sel_id,
            index: 1,
        },
    );
    assert_eq!(
        eval_text(&mut runtime, "document.getElementById('sel').value"),
        "a"
    );
    runtime
        .eval("document.getElementById('sel').focus();")
        .expect("focus sel");
    dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Choose {
            select: sel_id,
            index: 1,
        },
    );
    assert_eq!(
        eval_text(&mut runtime, "document.getElementById('sel').value"),
        "b"
    );

    runtime
        .eval("document.getElementById('col').focus();")
        .expect("focus col");
    dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Pick {
            node: col_id,
            value: "#ff0000".into(),
        },
    );
    assert_eq!(
        eval_text(&mut runtime, "document.getElementById('col').value"),
        "#ff0000"
    );
}

#[test]
fn dispatch_person_input_routes_contextmenu_and_live_node_filter() {
    let (mut runtime, doc) = setup_input_doc();
    let root = doc.document_node();
    let box_id = doc.dom().element_by_id(root, "box").expect("box node");
    assert_eq!(live_node(&doc, Some(box_id)), Some(box_id));

    // Secondary pointer up emits ContextMenu unless prevented.
    let ptr = Pointer {
        x: 5.,
        y: 5.,
        button: 2,
        count: 1,
        modifiers: Modifiers::default(),
        buttons: 0,
    };
    let menu = dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Pointer {
            kind: PointerKind::Up,
            pointer: ptr,
            target: Some(box_id),
        },
    );
    assert!(matches!(
        menu,
        Some(PersonOutcome::ContextMenu { target: Some(t), .. }) if t == box_id
    ));

    runtime.eval("window.__blockMenu = true;").expect("flag");
    let blocked_menu = dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Pointer {
            kind: PointerKind::Up,
            pointer: ptr,
            target: Some(box_id),
        },
    );
    assert!(blocked_menu.is_none());

    // Detaching a node causes live_node to return None.
    runtime
        .eval("document.getElementById('box').remove();")
        .expect("detach");
    assert_eq!(live_node(&doc, Some(box_id)), None);
}

#[test]
fn context_menu_tracks_the_actual_element_and_current_base_after_dispatch() {
    let (mut runtime, doc) = setup_input_doc();
    runtime.eval(r#"
        document.body.innerHTML = '<base href="/articles/"><a href="old">Card<img id="photo" alt="test" src="fallback.png" srcset="preview.png 1x"></a>';
        document.getElementById('photo').addEventListener('contextmenu', e => {
            e.target.parentNode.setAttribute('href', '../updated');
        });
    "#).unwrap();
    let target = doc
        .dom()
        .element_by_id(doc.document_node(), "photo")
        .unwrap();
    let request = dispatch_person_input(
        &mut runtime,
        &doc,
        PageInput::Pointer {
            kind: PointerKind::Up,
            target: Some(target),
            pointer: Pointer {
                button: 2,
                x: 12.,
                y: 30.,
                ..Default::default()
            },
        },
    );
    let Some(PersonOutcome::ContextMenu { pointer, target }) = request else {
        panic!("expected a menu")
    };
    let p = verve_page::context_menu_params(&doc, &pointer, target);
    assert_eq!(p.link_url, "http://input.test/updated");
    assert_eq!(p.link_text, "Card");
    assert_eq!(p.alt_text, "test");
    assert_eq!(p.media_type, "image");
    assert_eq!(p.src_url, "http://input.test/articles/preview.png");
    assert!(!p.keyboard);
    assert_eq!((p.x, p.y), (12., 30.));
}

#[test]
fn a_menu_over_selected_text_reads_the_words_that_are_shown() {
    let (mut runtime, doc) = setup_input_doc();
    runtime
        .eval(
            r#"document.body.innerHTML = '<p id="words">Shown <span id="gone">hidden </span>words</p>';
            document.getElementById('gone').style.display = 'none';
            const range = document.createRange();
            range.selectNodeContents(document.getElementById('words'));
            getSelection().addRange(range);"#,
        )
        .expect("selection");
    let target = doc.dom().element_by_id(doc.document_node(), "words");
    // The script's changes are not styled yet: the menu brings the styles up to date itself.
    let params = verve_page::context_menu_params(&doc, &Pointer::default(), target);
    assert_eq!(params.selection_text, "Shown words");
}

#[test]
fn context_menu_shortcuts_respect_keydown_and_contextmenu_cancellation() {
    let (mut runtime, doc) = setup_input_doc();
    let field = doc.dom().element_by_id(doc.document_node(), "inp").unwrap();
    doc.set_layout(
        &mut runtime,
        [(field, verve_dom::Rect::new(20., 15., 80., 24.))],
    );
    runtime
        .eval(
            r#"
        window.addEventListener("keydown", e => { if (window.skipKey) e.preventDefault() });
        window.addEventListener("contextmenu", e => {
            __events.push(e.target.id + ':' + e.button);
            if (window.skipMenu) e.preventDefault();
        });
    "#,
        )
        .unwrap();
    let shift_f10 = || PageInput::Key {
        down: true,
        key: Key {
            modifiers: Modifiers {
                shift: true,
                ..Default::default()
            },
            ..Key::named("F10")
        },
    };
    let request = dispatch_person_input(&mut runtime, &doc, shift_f10());
    let Some(PersonOutcome::ContextMenu { pointer, target }) = request else {
        panic!("expected a menu")
    };
    assert_eq!(target, Some(field));
    assert_eq!((pointer.x, pointer.y), (20., 39.));
    assert!(verve_page::context_menu_params(&doc, &pointer, target).keyboard);
    runtime.eval("window.skipMenu = true").unwrap();
    assert!(dispatch_person_input(&mut runtime, &doc, shift_f10()).is_none());
    runtime.eval("window.skipKey = true").unwrap();
    assert!(dispatch_person_input(&mut runtime, &doc, shift_f10()).is_none());
    assert_eq!(
        eval_text(&mut runtime, "__events.join(',')"),
        "kd:F10,inp:0,kd:F10,inp:0,kd:F10"
    );
}
