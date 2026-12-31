//! 文件输入框从按下到页面读出所选文件的完整过程。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use verve_page::PointerKind;

use super::*;
use crate::page_guest::FileChoice;

const PAGE: &str = r#"<!doctype html><title>Files</title>
    <input id="one" type="file" accept=".txt,image/png"><input id="many" type="file" multiple>
    <button id="own" onclick="one.click()">Upload</button>
    <script>
      var heard = [];
      for (const input of [one, many]) for (const type of ['input', 'change', 'cancel'])
        input.addEventListener(type, () => heard.push(input.id + ' ' + type));
      const names = (input) => [...input.files].map((file) => file.name).join();
    </script>"#;

struct Page {
    tab: TabSession,
    actions: Vec<TabAction>,
}

impl Page {
    fn open() -> Self {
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
            id: 1,
            url,
            viewport: (800.0, 600.0, 1.0),
            dark: false,
            visible: true,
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
            !page.tab.is_loading() && page.tab.title() == "Files"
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

    fn run(&self, script: &str) -> String {
        self.tab
            .eval_blocking(script.to_owned(), Duration::from_secs(5))
            .expect("page script")
    }

    fn press(&self, id: &'static str) {
        let find = move |guest: &mut WebPageGuest| {
            let dom = guest.document.dom();
            dom.element_by_id(dom.document, id)
        };
        let target =
            (self.tab.with_guest_blocking(find, Duration::from_secs(5))).expect("the page");
        assert!(target.is_some(), "{id}");
        for (kind, buttons) in [(PointerKind::Down, 1), (PointerKind::Up, 0)] {
            let pointer = verve_dom::Pointer {
                buttons,
                count: 1,
                ..Default::default()
            };
            self.tab.send_input(PageInput::Pointer {
                kind,
                pointer,
                target,
            });
        }
    }

    /// 页面要打开的选择框。没有时等到页面静下来才算数。
    fn choice(&mut self) -> Option<FileChoice> {
        let end = Instant::now() + Duration::from_millis(300);
        let asked = |action: &TabAction| matches!(action, TabAction::ChooseFiles(_));
        while !self.actions.iter().any(asked) && Instant::now() < end {
            self.actions.extend(self.tab.poll().1);
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut asked = self.actions.drain(..).filter_map(|action| match action {
            TabAction::ChooseFiles(choice) => Some(choice),
            _ => None,
        });
        asked.next_back()
    }

    fn answer(&self, choice: &FileChoice, paths: &[PathBuf]) {
        self.tab.answer_files(choice, paths.to_vec());
    }
}

fn files() -> (tempfile::TempDir, [PathBuf; 2]) {
    let dir = tempfile::tempdir().expect("a directory");
    let paths = ["a.txt", "图.txt"].map(|name| dir.path().join(name));
    for path in &paths {
        std::fs::write(path, "inside").expect("a file");
    }
    (dir, paths)
}

#[test]
fn a_pressed_file_input_gets_what_the_person_chose() {
    let (_dir, [first, second]) = files();
    let mut page = Page::open();
    page.press("one");
    let choice = page.choice().expect("the dialog of a pressed input");
    assert!(!choice.multiple());
    assert_eq!(choice.filters()[0].1, ["txt", "png"]);
    page.answer(&choice, std::slice::from_ref(&first));
    assert_eq!(page.run("names(one) + ' ' + one.files[0].size"), "a.txt 6");
    assert_eq!(page.run("one.value"), r"C:\fakepath\a.txt");
    // 页面不能知道文件在磁盘上的位置。
    assert_eq!(page.run("String(one.files[0].path)"), "undefined");
    page.press("many");
    let choice = page.choice().expect("the dialog of the second input");
    assert!(choice.multiple() && choice.filters().is_empty());
    page.answer(&choice, &[first, second]);
    assert_eq!(page.run("names(many)"), "a.txt,图.txt");
    assert_eq!(
        page.run("heard.join()"),
        "one input,one change,many input,many change"
    );
}

#[test]
fn a_dismissed_dialog_leaves_the_files_and_can_be_opened_again() {
    let (_dir, [first, _]) = files();
    let mut page = Page::open();
    // 常见的上传按钮由脚本转按隐藏的输入框。
    page.press("own");
    let choice = page.choice().expect("the dialog of a scripted button");
    page.press("own");
    assert_eq!(page.choice(), None, "one dialog at a time");
    page.answer(&choice, &[]);
    assert_eq!(page.run("heard.splice(0).join()"), "one cancel");
    page.press("own");
    let choice = page.choice().expect("the dialog again");
    page.answer(&choice, &[first]);
    assert_eq!(page.run("names(one)"), "a.txt");
}

#[test]
fn a_script_alone_opens_no_dialog_and_another_document_gets_no_files() {
    let (_dir, [first, _]) = files();
    let mut page = Page::open();
    page.run("one.click()");
    assert_eq!(page.choice(), None, "nobody pressed anything");
    page.press("one");
    let choice = page.choice().expect("the dialog");
    page.tab.reload();
    page.wait("reload", |page| {
        !page.tab.is_loading() && page.tab.title() == "Files"
    });
    page.answer(&choice, &[first]);
    assert_eq!(page.run("names(one) + heard.join()"), "");
    page.press("one");
    assert!(page.choice().is_some());
    page.tab.set_visible(false);
    page.press("many");
    assert_eq!(page.choice(), None, "a hidden tab opens no dialog");
}
