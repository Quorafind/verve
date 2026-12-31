//! 下载走完整的窗口流程：点击链接、保存到设置的文件夹、从工具栏打开列表。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

use verve_browser::workspace::WorkspaceFile;

use super::capture_session;

const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>Files</title>
    <a style="position:absolute;left:10px;top:10px;width:300px;height:80px" href="/report">Report</a>"#;
const REPORT: &str = "quarterly numbers";

fn respond(mut stream: TcpStream) -> std::io::Result<()> {
    let mut request = String::new();
    BufReader::new(&stream).read_line(&mut request)?;
    let (headers, body) = if request.starts_with("GET /report ") {
        (
            "Content-Type: text/plain\r\nContent-Disposition: attachment; filename=\"Q3 report.txt\"",
            REPORT,
        )
    } else {
        ("Content-Type: text/html", PAGE)
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn an_attachment_is_saved_to_the_chosen_folder_and_listed_without_leaving_the_page() {
    let server = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
    let url = format!("http://{}/", server.local_addr().expect("local address"));
    // 随测试进程结束。
    thread::spawn(move || {
        for stream in server.incoming().flatten() {
            thread::spawn(move || respond(stream));
        }
    });
    let root = tempfile::tempdir().expect("isolated workspace");
    let saved = tempfile::tempdir().expect("downloads folder");
    let (file, state) =
        WorkspaceFile::open(root.path(), async_channel::bounded(1).0).expect("workspace");
    let mut workspace = state.workspace;
    workspace
        .choose_download_folder(saved.path())
        .expect("downloads folder setting");
    file.save(workspace, Vec::new());
    drop(file);

    let window = capture_session(
        [url.as_str()],
        Some("rune-download.json"),
        (1200, 800),
        Some(root.path()),
    );
    assert!(window.element("page-title:Files").is_some());
    let button = window.element("downloads").expect("toolbar button");
    assert_eq!(button["label"], "Downloads");
    assert!(window.element("command-palette").is_some());
    let row = window.element("palette-row-0").expect("downloaded file");
    assert_eq!(row["label"], "Q3 report.txt");
    let names: Vec<_> = std::fs::read_dir(saved.path())
        .expect("downloads folder")
        .map(|entry| entry.expect("file").file_name())
        .collect();
    assert_eq!(names, ["Q3 report.txt"]);
    let content = std::fs::read_to_string(saved.path().join("Q3 report.txt")).expect("saved file");
    assert_eq!(content, REPORT);

    // 重新启动后仍能找到上次的文件。没有新的下载时不显示按钮，也不重复提示。
    let window = capture_session(
        [url.as_str()],
        Some("rune-download-list.json"),
        (1200, 800),
        Some(root.path()),
    );
    let row = window.element("palette-row-0").expect("restored file");
    assert_eq!(row["label"], "Q3 report.txt");
    assert!(window.element("downloads").is_none());
    assert!(window.element("toast").is_none());
}
