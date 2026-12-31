//! A form's `FormData` (HTML's "constructing the entry list"): its controls' entries in tree
//! order, the submitter's, its `formdata` event, and `new FormData(form, submitter)`'s checks.

use crate::common::Page;
use verve_dom::{Options, Request};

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

fn browser(markup: &str) -> Page {
    let mut page = Page::new(Options {
        url: "https://forum.test/topic/1".into(),
        ..Options::default()
    });
    page.eval(&format!(
        "document.body.innerHTML = {markup:?}; globalThis.form = document.querySelector('form');"
    ));
    page
}

#[test]
fn scripted_post_snapshots_the_form_before_removal_and_redacts_its_body() {
    let mut page = browser(
        "<form hidden method=POST action='/auth/provider?from=login'>
           <input type=hidden name=field value=original>
         </form>",
    );
    page.eval(
        "form.addEventListener('formdata', e => e.formData.set('field', 'after'));
         form.addEventListener('submit', e => e.preventDefault());
         form.requestSubmit();
         form.submit();
         form.action = '/late';
         form.remove();",
    );
    let requests = page.document.take_requests_with_sources();
    let [
        (
            Request::Submit {
                url,
                body,
                window: None,
            },
            source,
        ),
    ] = requests.as_slice()
    else {
        panic!("{requests:?}");
    };
    assert_eq!(url, "https://forum.test/auth/provider?from=login");
    assert_eq!(source.origin.as_deref(), Some("https://forum.test"));
    assert!(!source.user_activated);
    assert!(!format!("{body:?}").contains("field"));
    assert_eq!(body.content_type, "application/x-www-form-urlencoded");
    assert_eq!(body.bytes, b"field=after");
}

#[test]
fn submit_button_overrides_method_target_action_and_encoding_with_activation() {
    let mut page = browser(
        "<form method=get target=_blank action='/wrong' enctype='multipart/form-data'>
           <button formmethod=post formtarget=_self formaction=../auth
             formenctype='application/x-www-form-urlencoded' name=send value=yes>Go</button>
         </form>",
    );
    let button = page.find("button");
    page.document.press(&mut page.runtime, button);
    let requests = page.document.take_requests_with_sources();
    let [
        (
            Request::Submit {
                url,
                body,
                window: None,
            },
            source,
        ),
    ] = requests.as_slice()
    else {
        panic!("{requests:?}");
    };
    assert_eq!(url, "https://forum.test/auth");
    assert!(source.user_activated);
    assert_eq!(source.origin.as_deref(), Some("https://forum.test"));
    assert!(!format!("{body:?}").contains("send"));
    assert_eq!(body.content_type, "application/x-www-form-urlencoded");
    assert_eq!(body.bytes, b"send=yes");
}

#[test]
fn get_replaces_the_query_and_encodes_formdata_in_order() {
    let mut page = browser(
        "<form action='/search?old#here'>
           <input name=q value='你 +'>
           <input name=q value='ignored' disabled>
           <button name=button value=go>Go</button>
         </form>",
    );
    page.eval(
        r#"form.addEventListener('formdata', e => {
             e.formData.append('q', 'a\r\nb\nc\rd');
             e.formData.append('file', new File(['ignored'], 'test file'));
           });
           form.requestSubmit(document.querySelector('button'));"#,
    );
    assert_eq!(
        page.document.take_requests(),
        [Request::Navigate {
            url: "https://forum.test/search?q=%E4%BD%A0+%2B&button=go&q=a%0D%0Ab%0D%0Ac%0D%0Ad&file=test+file#here".into(),
            replace: false,
        }]
    );
}

#[test]
fn form_submissions_never_fall_back_to_top_level_get() {
    let mut page = browser("<form method=post><input name=token value=private></form>");
    page.eval(
        "form.enctype = 'multipart/form-data'; form.submit();
         form.enctype = 'text/plain'; form.submit();
         form.removeAttribute('enctype');
         form.target = '_blank'; form.submit();
         form.target = 'elsewhere'; form.submit();
         form.target = '_self'; form.action = 'javascript:void(0)'; form.submit();
         form.action = '/auth';
         form.addEventListener('formdata', () => form.remove());
         form.submit();
         form.submit();
         const frame = document.createElement('iframe');
         frame.setAttribute('sandbox', 'allow-same-origin');
         document.body.appendChild(frame);
         frame.contentDocument.body.innerHTML = '<form action=\"https://other.test\" target=_top></form>';
         frame.contentDocument.querySelector('form').submit();",
    );
    let requests = page.document.take_requests();
    // 多种编码和新窗口目标现已支持，均应保持 POST。脚本地址、断开的表单和受限帧不导航。
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert!(
        requests
            .iter()
            .all(|r| matches!(r, Request::Submit { body, .. } if !body.bytes.is_empty()))
    );
}
