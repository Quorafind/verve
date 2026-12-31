//! `<input type=file>`: what a press asks for, and what choosing or dismissing does. The expected
//! logs are Electron 39.8.10's (hidden window, `DOM.setFileInputFiles`; probe `p32e/file`).

use crate::common::Page;
use verve_dom::{Key, Options, Request};

fn page() -> Page {
    let mut page = Page::new(Options::default());
    page.eval(
        "globalThis.log = [];
         document.body.innerHTML = '<input id=f type=file><input id=m type=file multiple accept=\".png\">';
         for (const id of ['f', 'm']) for (const kind of ['input', 'change', 'cancel', 'click']) {
             document.getElementById(id).addEventListener(kind, (e) =>
                 log.push(id + ':' + kind + ':' + e.bubbles + ':' + e.composed + ':' + e.target.files.length));
         }",
    );
    page
}

fn node(page: &mut Page, id: &str) -> verve_dom::NodeId {
    let found = verve_dom::host::with_dom(page.runtime.context(), |dom| {
        dom.query(dom.body, &format!("#{id}"))
    });
    found.expect("the input is there")
}

fn log(page: &mut Page) -> String {
    let text = page.eval("log.splice(0).join(' | ')");
    text.trim_matches('\'').to_owned()
}

fn asked(page: &Page) -> Vec<Request> {
    page.document.take_requests()
}

#[test]
fn a_press_asks_for_files_and_a_script_click_asks_only_inside_a_persons_activation() {
    let mut page = page();
    // Nobody has pressed anything: a script's click is heard and opens no dialog.
    page.eval("document.getElementById('f').click()");
    assert!(asked(&page).is_empty(), "no activation, no dialog");
    let (f, m) = (node(&mut page, "f"), node(&mut page, "m"));
    page.document.press(&mut page.runtime, f);
    page.document.press(&mut page.runtime, m);
    let requests = asked(&page);
    assert_eq!(requests.len(), 2, "{requests:?}");
    let Request::ChooseFiles(single) = &requests[0] else {
        panic!("{requests:?}");
    };
    assert!(!single.multiple && single.accept.is_empty());
    let Request::ChooseFiles(many) = &requests[1] else {
        panic!("{requests:?}");
    };
    assert!(many.multiple && many.accept == ".png");
    // The presses gave the page its activation: a script's click now opens it (Electron 39.8.10).
    page.eval("document.getElementById('f').click()");
    assert_eq!(
        asked(&page).len(),
        1,
        "a click inside the activation opens it"
    );
}

#[test]
fn show_picker_opens_the_dialog_inside_an_activation_and_says_why_not_otherwise() {
    let mut page = page();
    let show = |page: &mut Page, before: &str| {
        let script = format!(
            "(() => {{ const f = document.getElementById('f'); {before};
               try {{ f.showPicker(); return 'shown' }} catch (e) {{ return e.name }} }})()"
        );
        page.eval(&script).trim_matches('\'').to_owned()
    };
    assert_eq!(show(&mut page, ""), "NotAllowedError");
    assert_eq!(show(&mut page, "f.disabled = true"), "InvalidStateError");
    assert!(asked(&page).is_empty());
    let m = node(&mut page, "m");
    page.document.press(&mut page.runtime, m);
    asked(&page);
    assert_eq!(show(&mut page, "f.disabled = false"), "shown");
    assert!(matches!(asked(&page)[..], [Request::ChooseFiles(_)]));
}

#[test]
fn enter_and_space_ask_after_the_click_as_a_press_does() {
    let mut page = page();
    page.eval("document.getElementById('f').focus()");
    page.document
        .key_down(&mut page.runtime, &Key::named("Enter"));
    assert_eq!(asked(&page).len(), 1);
    page.document.key_down(&mut page.runtime, &Key::named(" "));
    page.document.key_up(&mut page.runtime, &Key::named(" "));
    assert_eq!(asked(&page).len(), 1);
}

#[test]
fn chosen_files_fire_input_then_change_and_the_same_again_only_cancel() {
    let mut page = page();
    let f = node(&mut page, "f");
    let a = std::env::temp_dir().join("verve-p32-file-a.txt");
    std::fs::write(&a, "hello\n").expect("a scratch file");
    log(&mut page);
    page.document
        .choose_files(&mut page.runtime, f, vec![a.clone()]);
    assert_eq!(
        log(&mut page),
        "f:input:true:true:1 | f:change:true:false:1"
    );
    let shown = page.eval(
        "var x = document.getElementById('f'); [x.files.length, x.files[0].name, x.files[0].size, x.value, x.files instanceof FileList, x.files === x.files].join()",
    );
    assert_eq!(
        shown.trim_matches('\''),
        format!(
            "1,verve-p32-file-a.txt,6,C:{0}fakepath{0}verve-p32-file-a.txt,true,true",
            '\u{5c}'
        )
    );
    page.document
        .choose_files(&mut page.runtime, f, vec![a.clone()]);
    assert_eq!(log(&mut page), "f:cancel:true:false:1");
    page.document.cancel_files(&mut page.runtime, f);
    assert_eq!(log(&mut page), "f:cancel:true:false:1");
    page.eval("document.getElementById('f').value = ''");
    assert_eq!(page.eval("document.getElementById('f').files.length"), "0");
    let refused =
        page.eval("try { document.getElementById('f').value = 'x'; 'ok' } catch (e) { e.name }");
    assert_eq!(refused.trim_matches('\''), "InvalidStateError");
    std::fs::remove_file(a).ok();
}

#[test]
fn a_single_file_input_keeps_the_first_and_a_multiple_one_all() {
    let mut page = page();
    let (f, m) = (node(&mut page, "f"), node(&mut page, "m"));
    let dir = std::env::temp_dir();
    let (a, b) = (
        dir.join("verve-p32-file-b.txt"),
        dir.join("verve-p32-file-c.txt"),
    );
    std::fs::write(&a, "1").expect("a scratch file");
    std::fs::write(&b, "22").expect("a scratch file");
    log(&mut page);
    page.document
        .choose_files(&mut page.runtime, f, vec![a.clone(), b.clone()]);
    page.document
        .choose_files(&mut page.runtime, m, vec![a.clone(), b.clone()]);
    assert_eq!(
        log(&mut page),
        "f:input:true:true:1 | f:change:true:false:1 | m:input:true:true:2 | m:change:true:false:2"
    );
    std::fs::remove_file(a).ok();
    std::fs::remove_file(b).ok();
}
