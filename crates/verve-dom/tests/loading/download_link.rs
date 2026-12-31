//! A link with a `download` attribute asks the embedder to save its address, and goes nowhere.

use crate::common::Page;
use verve_dom::{Options, Request};

#[test]
fn pressing_a_download_link_asks_for_a_download_and_does_not_navigate() {
    let mut page = Page::new(Options {
        url: "http://127.0.0.1:7/dir/p".into(),
        ..Options::default()
    });
    page.eval(
        "document.body.innerHTML = '<a id=a href=\"f.bin\" download=\"x.bin\">a</a><a id=b href=\"g\" download>b</a><a id=c href=\"h\">c</a>';
         document.getElementById('a').click(); document.getElementById('b').click();
         document.getElementById('c').click();",
    );
    assert_eq!(
        page.document.take_requests(),
        [
            Request::Download {
                url: "http://127.0.0.1:7/dir/f.bin".into(),
                filename: Some("x.bin".into()),
                disposition: None,
                blob: None,
            },
            Request::Download {
                url: "http://127.0.0.1:7/dir/g".into(),
                filename: None,
                disposition: None,
                blob: None,
            },
            Request::Navigate {
                url: "http://127.0.0.1:7/dir/h".into(),
                replace: false,
            },
        ]
    );
}

/// 不少页面在点击后立刻撤销地址，保存的内容要在点击时取出。
#[test]
fn a_saving_host_gets_blob_content_even_when_the_address_is_revoked_at_once() {
    let script = "const a = document.createElement('a');
         a.href = URL.createObjectURL(new Blob(['made'], {type: 'text/plain'}));
         a.download = 'made.txt'; a.click(); URL.revokeObjectURL(a.href);";
    for saves in [false, true] {
        let mut page = Page::new(Options {
            url: "http://127.0.0.1:7/dir/p".into(),
            ..Options::default()
        });
        if saves {
            page.document.save_what_is_not_shown();
        }
        page.eval(script);
        let requests = page.document.take_requests();
        let [Request::Download { filename, blob, .. }] = requests.as_slice() else {
            panic!("{requests:?}");
        };
        assert_eq!(filename.as_deref(), Some("made.txt"));
        let expected = saves.then(|| (b"made".to_vec(), "text/plain".to_owned()));
        assert_eq!(*blob, expected);
    }
}
