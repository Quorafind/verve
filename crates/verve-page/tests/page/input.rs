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
