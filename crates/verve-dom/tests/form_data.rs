//! A form's `FormData` (HTML's "constructing the entry list"): its controls' entries in tree
//! order, the submitter's, its `formdata` event, and `new FormData(form, submitter)`'s checks.

mod common;

use common::Page;
use verve_dom::Options;

fn page(markup: &str) -> Page {
    let mut page = Page::new(Options::default());
    page.eval(&format!(
        "document.body.innerHTML = {markup:?};
         globalThis.form = document.getElementById('f');
         globalThis.entries = (data) => JSON.stringify([...data].map(([k, v]) => typeof v === 'string' ? k + '=' + v : k + ':' + v.name + ':' + v.type + ':' + v.size));
         globalThis.named = (f) => {{ try {{ f(); return 'ok'; }} catch (e) {{ return e.name; }} }};"
    ));
    page
}

#[test]
fn a_form_gives_its_controls_entries_in_tree_order() {
    let mut page = page(
        "<button form=f name=outer value=GO>o</button>
         <form id=f>
           <input name=t value=1 dirname=t.dir>
           <input type=checkbox name=c><input type=checkbox name=d value=x checked>
           <select name=s multiple><option selected>a<option selected disabled>b<optgroup disabled><option selected>c</optgroup></select>
           <input type=file name=up>
           <input type=hidden name=_CHARSET_>
           <datalist><input name=listed value=no></datalist>
           <input type=image name=pic><input type=image id=anon>
           <button name=sub value=yes>s</button><input type=submit id=plain>
           <textarea name=area>text</textarea>
         </form>
         <form id=g><button name=other>x</button></form>",
    );
    assert_eq!(
        page.eval("entries(new FormData(form))"),
        r#"["t=1","t.dir=ltr","d=x","s=a","up::application/octet-stream:0","_CHARSET_=UTF-8","area=text"]"#
    );
    assert_eq!(
        page.eval("entries(new FormData(form, document.querySelector('[name=outer]')))"),
        r#"["outer=GO","t=1","t.dir=ltr","d=x","s=a","up::application/octet-stream:0","_CHARSET_=UTF-8","area=text"]"#
    );
    assert_eq!(
        page.eval(
            "[entries(new FormData(form, document.querySelector('[name=pic]'))), entries(new FormData(form, document.getElementById('anon')))].join(' ')"
        ),
        r#"["t=1","t.dir=ltr","d=x","s=a","up::application/octet-stream:0","_CHARSET_=UTF-8","pic.x=0","pic.y=0","area=text"] ["t=1","t.dir=ltr","d=x","s=a","up::application/octet-stream:0","_CHARSET_=UTF-8","x=0","y=0","area=text"]"#
    );
    assert_eq!(
        page.eval(
            "[named(() => new FormData(form, document.querySelector('[name=t]'))),
              named(() => new FormData(form, document.querySelector('[name=other]'))),
              named(() => new FormData(form, null)), named(() => new FormData(null))].join()"
        ),
        "TypeError,NotFoundError,ok,TypeError"
    );
}

#[test]
fn the_formdata_event_adds_to_what_the_form_gives() {
    let mut page = page("<form id=f action='http://127.0.0.1:9/'><input name=n1 value=v1></form>");
    page.eval(
        "globalThis.log = [];
         form.addEventListener('formdata', (e) => {
             log.push(e.constructor.name + ' ' + e.bubbles + ' ' + entries(e.formData));
             e.formData.append('h1', 'vh1');
             log.push(named(() => new FormData(form)));
             globalThis.inEvent = e.formData;
         });
         const made = new FormData(form);
         inEvent.append('later', 'x');
         log.push(entries(made) + ' ' + (made !== inEvent));
         form.submit();
         log.push('after submit');",
    );
    assert_eq!(
        page.eval("JSON.stringify(log)"),
        r#"["FormDataEvent true [\"n1=v1\"]","InvalidStateError","[\"n1=v1\",\"h1=vh1\"] true","FormDataEvent true [\"n1=v1\"]","InvalidStateError","after submit"]"#
    );
}

#[test]
fn a_file_input_holds_the_files_a_script_gives_it() {
    let mut page = page(
        "<form id=f action='http://127.0.0.1:9/'><input type=file name=file><input type=file name=empty></form>",
    );
    page.eval(
        "globalThis.file = new File(['x'], 'name.txt');
         const transfer = new DataTransfer();
         transfer.items.add(file);
         form.querySelector('[name=file]').files = transfer.files;
         globalThis.log = [];
         form.addEventListener('formdata', (e) => log.push(e.formData.get('file') === file, e.formData.get('empty') instanceof File));
         form.submit();",
    );
    assert_eq!(
        page.eval("[form.querySelector('[name=file]').files[0] === file, ...log].join()"),
        "true,true,true"
    );
}
