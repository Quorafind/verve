//! 网页同步对话框在会话层的完整流程：回答、取消、防连环弹窗、后台页拦截与关闭解阻塞。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve_dom::{DialogAnswer, DialogKind};
use verve_layout::HeadlessMeasurer;
use verve_page::{PageInput, PointerKind};

use crate::cookies::BrowserCookies;
use crate::page_guest::{DialogCall, TabAction, TabInit, TabSession, WebPageGuest};

const PAGE: &str = r#"<!doctype html><title>Dialogs</title>
<button id="go">Go</button>
<button id="loop">Loop</button>
<button id="stall">Stall</button>
<script>
  var log = [];
  go.onclick = () => {
    alert('hello');
    const ok = confirm('keep?');
    const name = prompt('who?', 'ada');
    const nope = prompt('skip?', 'x');
    log.push([ok, name, nope]);
  };
  loop.onclick = () => {
    const a = confirm('first');
    const b = confirm('second');
    const c = confirm('third');
    log.push([a, b, c]);
    document.title = 'loop-done';
  };
  stall.onclick = () => {
    alert('waiting');
    log.push('after');
  };
</script>"#;

struct Page {
    tab: TabSession,
    actions: Vec<TabAction>,
}

impl Page {
    fn open(visible: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let url = format!("http://{}/", listener.local_addr().expect("local address"));
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 4096]);
                let length = PAGE.len();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{PAGE}"
                );
            }
        });
        let init = TabInit {
            id: 7,
            url,
            viewport: (800.0, 600.0, 1.0),
            dark: false,
            visible,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        };
        let mut page = Self {
            tab: TabSession::new_with_activation(init, true),
            actions: Vec::new(),
        };
        page.wait("load", |page| {
            !page.tab.is_loading() && page.tab.title() == "Dialogs"
        });
        page
    }

    fn wait(&mut self, what: &str, mut ready: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ready(self) {
            assert!(Instant::now() < end, "{what}");
            self.actions.extend(self.tab.poll().1);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn press(&self, id: &'static str) {
        let find = move |guest: &mut WebPageGuest| {
            let dom = guest.document.dom();
            dom.element_by_id(dom.document, id)
        };
        let target = self
            .tab
            .with_guest_blocking(find, Duration::from_secs(5))
            .expect("the page");
        assert!(target.is_some(), "{id}");
        for (kind, buttons) in [(PointerKind::Down, 1), (PointerKind::Up, 0)] {
            self.tab.send_input(PageInput::Pointer {
                kind,
                pointer: verve_dom::Pointer {
                    buttons,
                    count: 1,
                    ..Default::default()
                },
                target,
            });
        }
    }

    fn next_dialog(&mut self, what: &str) -> DialogCall {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pos) = self
                .actions
                .iter()
                .position(|action| matches!(action, TabAction::Dialog(_)))
            {
                let TabAction::Dialog(call) = self.actions.remove(pos) else {
                    unreachable!()
                };
                return call;
            }
            assert!(Instant::now() < end, "{what}");
            self.actions.extend(self.tab.poll().1);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn run(&self, script: &str) -> String {
        self.tab
            .eval_blocking(script.to_owned(), Duration::from_secs(5))
            .expect("page script")
    }
}

#[test]
fn alert_confirm_prompt_roundtrip_and_block_more_work() {
    let mut page = Page::open(true);
    page.press("go");

    let first = page.next_dialog("alert");
    assert_eq!(first.kind, DialogKind::Alert);
    assert_eq!(first.message, "hello");
    assert!(!first.repeated);
    assert!(first.belongs_to(&page.tab));
    page.tab
        .answer_dialog(&first, DialogAnswer::Ok(None), false);

    let second = page.next_dialog("confirm");
    assert_eq!(second.kind, DialogKind::Confirm);
    assert_eq!(second.message, "keep?");
    assert!(second.repeated);
    page.tab
        .answer_dialog(&second, DialogAnswer::Ok(None), false);

    let third = page.next_dialog("prompt ok");
    assert_eq!(
        third.kind,
        DialogKind::Prompt {
            default: "ada".into()
        }
    );
    page.tab
        .answer_dialog(&third, DialogAnswer::Ok(Some("grace".into())), false);

    let fourth = page.next_dialog("prompt cancel");
    page.tab.answer_dialog(&fourth, DialogAnswer::Cancel, false);

    assert_eq!(page.run("JSON.stringify(log)"), r#"[[true,"grace",null]]"#);

    // 勾选“不再允许此页面弹出对话框”后，后续对话框自动取消不再弹出。
    page.press("loop");
    let d1 = page.next_dialog("first in loop");
    page.tab.answer_dialog(&d1, DialogAnswer::Ok(None), false);
    let d2 = page.next_dialog("second in loop");
    assert!(d2.repeated);
    page.tab.answer_dialog(&d2, DialogAnswer::Cancel, true);
    page.wait("loop done", |p| p.tab.title() == "loop-done");
    assert_eq!(page.run("JSON.stringify(log[1])"), "[true,false,false]");
}

#[test]
fn hidden_tab_suppresses_dialogs_and_closing_unblocks_waiting_script() {
    let mut hidden = Page::open(false);
    hidden.press("loop");
    hidden.wait("hidden loop done", |p| p.tab.title() == "loop-done");
    assert_eq!(hidden.run("JSON.stringify(log[0])"), "[false,false,false]");

    let mut page = Page::open(true);
    page.press("stall");
    let call = page.next_dialog("waiting alert");
    assert_eq!(call.message, "waiting");
    // 未回答直接关闭标签，不得卡死后台页面线程。
    page.tab.close();
}
