use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;

use super::*;

type Headers = HashMap<String, String>;

/// 每个连接处理一个请求的本地服务器，收到的请求行和头交给 `answer`。
fn serve(answer: impl Fn(&str, &Headers, &mut TcpStream) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let answer = Arc::new(answer);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let answer = answer.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let path = line.split(' ').nth(1).unwrap_or("/").to_owned();
                let mut headers = Headers::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
                    }
                }
                let mut stream = stream;
                answer(&path, &headers, &mut stream);
            });
        }
    });
    format!("http://{address}")
}

fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &[u8]) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
        body.len()
    );
    let _ = stream.write_all(body);
}

struct Bench {
    downloads: Downloads,
    folder: tempfile::TempDir,
    prefs: Preferences,
    cookies: BrowserCookies,
}

impl Bench {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let mut prefs = Preferences::default();
        prefs.set_folder(Some(folder.path())).unwrap();
        Self {
            downloads: Downloads::default(),
            folder,
            prefs,
            cookies: BrowserCookies::new(),
        }
    }

    fn request(url: &str) -> Request {
        Request {
            url: url.to_owned(),
            filename: None,
            file: None,
            cookies: BrowserCookies::new(),
            page: "http://127.0.0.1/".to_owned(),
            referrer: None,
            allowed: true,
        }
    }

    fn get(&self, url: &str) {
        let request = Request {
            cookies: self.cookies.clone(),
            ..Self::request(url)
        };
        self.downloads.start(request, &self.prefs);
    }

    fn wait(&self, what: &str, ready: impl Fn(&Item) -> bool) -> Item {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let item = self.downloads.items().into_iter().next();
            if let Some(item) = item.as_ref().filter(|item| ready(item)) {
                return item.clone();
            }
            assert!(Instant::now() < deadline, "{what}: {item:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn settled(&self) -> Item {
        self.wait("settled", |item| !item.state.is_open())
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

fn sample(length: usize) -> Vec<u8> {
    (0..length).map(|i| (i * 31 % 251) as u8).collect()
}

#[test]
fn a_redirected_response_is_saved_under_its_own_name_without_replacing_files() {
    let body = sample(3 * 1024 * 1024);
    let sent = body.clone();
    let base = serve(move |path, headers, stream| match path {
        "/go" => respond(
            stream,
            "302 Found",
            "Location: /file?id=1\r\nSet-Cookie: pass=yes; Path=/\r\n",
            b"",
        ),
        _ if headers.get("cookie").map(String::as_str) != Some("pass=yes") => {
            respond(stream, "403 Forbidden", "", b"")
        }
        _ => {
            assert_eq!(headers["accept-encoding"], "identity");
            assert!(headers["user-agent"].contains("Verve/"));
            respond(
                stream,
                "200 OK",
                "Content-Disposition: attachment; filename=\"report.bin\"\r\n",
                &sent,
            )
        }
    });
    let bench = Bench::new();
    std::fs::write(bench.folder.path().join("report.bin"), "mine").unwrap();
    bench.get(&format!("{base}/go"));
    let item = bench.settled();
    assert_eq!(item.state, State::Done);
    assert_eq!(item.name, "report (1).bin");
    assert_eq!(item.received, body.len() as u64);
    assert_eq!(std::fs::read(item.path.unwrap()).unwrap(), body);
    assert_eq!(bench.files(), ["report (1).bin", "report.bin"]);
    let kept = std::fs::read(bench.folder.path().join("report.bin")).unwrap();
    assert_eq!(kept, b"mine");
    #[cfg(target_os = "macos")]
    {
        let path = bench.folder.path().join("report (1).bin");
        let shown = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(path)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&shown.stdout).contains(";Verve;"));
    }
}

#[test]
fn an_interrupted_transfer_continues_from_the_saved_part() {
    let body = sample(2 * 1024 * 1024);
    let sent = body.clone();
    let half = body.len() / 2;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let base = serve(move |_, headers, stream| {
        let range = headers.get("range").cloned();
        seen.lock().unwrap().push(range.clone());
        let Some(start) = range
            .as_deref()
            .and_then(|r| r.strip_prefix("bytes="))
            .and_then(|r| r.strip_suffix('-'))
            .and_then(|r| r.parse::<usize>().ok())
        else {
            // 声明完整长度，却在一半处断开。
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: {}\r\n\r\n",
                sent.len()
            );
            let _ = stream.write_all(&sent[..half]);
            return;
        };
        assert_eq!(headers["if-range"], "\"v1\"");
        let range = format!(
            "ETag: \"v1\"\r\nContent-Range: bytes {start}-{}/{}\r\n",
            sent.len() - 1,
            sent.len()
        );
        respond(stream, "206 Partial Content", &range, &sent[start..]);
    });
    let bench = Bench::new();
    bench.get(&format!("{base}/disk.img"));
    let item = bench.settled();
    assert_eq!(item.state, State::Done);
    assert_eq!(std::fs::read(item.path.unwrap()).unwrap(), body);
    assert_eq!(bench.files(), ["disk.img"]);
    let asked = asked.lock().unwrap();
    assert!(asked.len() >= 2 && asked[0].is_none() && asked[1].is_some());
}

#[test]
fn a_changed_file_starts_over_instead_of_joining_two_versions() {
    let old = sample(1024 * 1024);
    let new = vec![7; 700 * 1024];
    let sent = new.clone();
    let count = AtomicUsize::new(0);
    let base = serve(move |_, _, stream| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nETag: \"old\"\r\nContent-Length: {}\r\n\r\n",
                old.len()
            );
            let _ = stream.write_all(&old[..800 * 1024]);
        } else {
            respond(stream, "200 OK", "ETag: \"new\"\r\n", &sent);
        }
    });
    let bench = Bench::new();
    bench.get(&format!("{base}/a.bin"));
    let item = bench.settled();
    assert_eq!(item.state, State::Done);
    assert_eq!(std::fs::read(item.path.unwrap()).unwrap(), new);
}

/// 先发送一部分，直到测试放行才继续。
fn slow_server(body: Vec<u8>, gate: Arc<Mutex<()>>) -> String {
    serve(move |_, headers, stream| {
        let start = headers
            .get("range")
            .and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok())
            .unwrap_or(0usize);
        let status = if start > 0 {
            format!(
                "206 Partial Content\r\nContent-Range: bytes {start}-{}/{}",
                body.len() - 1,
                body.len()
            )
        } else {
            "200 OK".to_owned()
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nETag: \"v\"\r\nContent-Length: {}\r\n\r\n",
            body.len() - start
        );
        let middle = start.max(body.len() / 2);
        let _ = stream.write_all(&body[start..middle]);
        let _ = stream.flush();
        drop(gate.lock().unwrap_or_else(PoisonError::into_inner));
        let _ = stream.write_all(&body[middle..]);
    })
}

#[test]
fn pausing_keeps_the_part_and_cancelling_removes_it() {
    let body = sample(1024 * 1024);
    let gate = Arc::new(Mutex::new(()));
    let closed = gate.lock().unwrap();
    let base = slow_server(body.clone(), gate.clone());
    let bench = Bench::new();
    bench.get(&format!("{base}/movie.bin"));
    let half = body.len() as u64 / 2;
    let item = bench.wait("half", |item| item.received >= half);
    assert_eq!(item.state, State::Running);
    assert_eq!(bench.files(), ["movie.bin.verve-part"]);
    bench.downloads.perform(Action::Pause(item.id));
    assert_eq!(bench.downloads.items()[0].state, State::Paused);
    assert_eq!(bench.files(), ["movie.bin.verve-part"]);
    drop(closed);
    bench.downloads.perform(Action::Resume(item.id));
    let done = bench.settled();
    assert_eq!(done.state, State::Done);
    assert_eq!(std::fs::read(done.path.unwrap()).unwrap(), body);

    let closed = gate.lock().unwrap();
    bench.get(&format!("{base}/other.bin"));
    let item = bench.wait("half", |item| item.received >= half);
    bench.downloads.perform(Action::Cancel(item.id));
    assert_eq!(bench.downloads.items()[0].state, State::Cancelled);
    drop(closed);
    let deadline = Instant::now() + Duration::from_secs(5);
    while bench.files() != ["movie.bin"] {
        assert!(Instant::now() < deadline, "{:?}", bench.files());
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn shutting_down_leaves_no_partial_files() {
    let gate = Arc::new(Mutex::new(()));
    let _closed = gate.lock().unwrap();
    let base = slow_server(sample(1024 * 1024), gate.clone());
    let bench = Bench::new();
    bench.get(&format!("{base}/a.bin"));
    bench.wait("half", |item| item.received >= 512 * 1024);
    bench.downloads.shut_down();
    assert!(bench.files().is_empty() && bench.downloads.is_empty());
}

#[test]
fn asking_uses_the_chosen_file_and_cancelling_the_dialog_saves_nothing() {
    let base = serve(|_, _, stream| respond(stream, "200 OK", "", &sample(900 * 1024)));
    let mut bench = Bench::new();
    bench.prefs.ask = true;
    bench.get(&format!("{base}/a.zip"));
    bench.wait("question", |item| item.state == State::Choosing);
    let question = bench.downloads.question().unwrap();
    assert_eq!(question.name, "a.zip");
    assert_eq!(question.folder, bench.folder.path());
    assert_eq!(bench.downloads.question(), None);
    assert!(bench.files().is_empty());
    let chosen = bench.folder.path().join("chosen.zip");
    std::fs::write(&chosen, "old").unwrap();
    bench.downloads.answer(question.id, Some(chosen.clone()));
    let item = bench.settled();
    assert_eq!(
        (item.state, item.name.as_str()),
        (State::Done, "chosen.zip")
    );
    assert_eq!(std::fs::read(&chosen).unwrap(), sample(900 * 1024));

    bench.get(&format!("{base}/b.zip"));
    bench.wait("question", |item| item.state == State::Choosing);
    let question = bench.downloads.question().unwrap();
    bench.downloads.answer(question.id, None);
    assert_eq!(bench.settled().state, State::Cancelled);
    assert_eq!(bench.files(), ["chosen.zip"]);
}

#[test]
fn page_files_and_data_addresses_are_saved_without_a_request() {
    let bench = Bench::new();
    let mut request = Bench::request("blob:https://app.test/3f2c");
    request.filename = Some("../export.csv".to_owned());
    request.file = Some(PageFile {
        mime: "text/csv;charset=utf-8".to_owned(),
        bytes: b"a,b\n".to_vec(),
    });
    bench.downloads.start(request, &bench.prefs);
    let item = bench.settled();
    assert_eq!(
        (item.state, item.name.as_str()),
        (State::Done, "export.csv")
    );
    bench.get("data:text/plain,hello%20there");
    let item = bench.settled();
    assert_eq!(item.name, "download.txt");
    assert_eq!(std::fs::read(item.path.unwrap()).unwrap(), b"hello there");
}

#[test]
fn failures_say_why_and_can_be_retried() {
    let count = AtomicUsize::new(0);
    let base = serve(
        move |_, _, stream| match count.fetch_add(1, Ordering::SeqCst) {
            0 => respond(stream, "404 Not Found", "", b"no"),
            _ => respond(stream, "200 OK", "", b"yes"),
        },
    );
    let bench = Bench::new();
    bench.get(&format!("{base}/a.txt"));
    let item = bench.settled();
    assert_eq!(item.state, State::Failed("The server answered 404".into()));
    assert!(bench.files().is_empty());
    bench.downloads.perform(Action::Resume(item.id));
    assert_eq!(bench.settled().state, State::Done);
    assert_eq!(bench.files(), ["a.txt"]);
}

#[test]
fn a_secure_page_does_not_fall_back_to_plain_http_silently() {
    let bench = Bench::new();
    let mut request = Bench::request("http://files.invalid/setup.exe");
    request.page = "https://shop.test/".to_owned();
    bench.downloads.start(request, &bench.prefs);
    let item = bench.wait("held", |item| item.state == State::Held(Hold::Insecure));
    bench.downloads.perform(Action::Resume(item.id));
    // 用户允许后才会真正连接，这个域名不存在。
    assert!(matches!(bench.settled().state, State::Failed(_)));
}

#[test]
fn repeated_page_downloads_wait_for_the_person_and_can_not_flood_the_list() {
    let base = serve(|_, _, stream| respond(stream, "200 OK", "", b"x"));
    let bench = Bench::new();
    for n in 0..20 {
        let mut request = Bench::request(&format!("{base}/{n}.bin"));
        request.allowed = false;
        bench.downloads.start(request, &bench.prefs);
    }
    let items = bench.downloads.items();
    assert_eq!(items.len(), MAX_HELD);
    assert!(items.iter().all(|i| i.state == State::Held(Hold::Repeated)));
    bench.downloads.perform(Action::Resume(items[0].id));
    assert_eq!(bench.settled().state, State::Done);
    assert_eq!(bench.files().len(), 1);
}

#[test]
fn finished_files_open_only_while_they_exist() {
    let base = serve(|_, _, stream| respond(stream, "200 OK", "", b"x"));
    let bench = Bench::new();
    bench.get(&format!("{base}/a.txt"));
    let item = bench.settled();
    let path = item.path.unwrap();
    let open = |action| bench.downloads.perform(action);
    assert_eq!(open(Action::Open(item.id)), Effect::Open(path.clone()));
    assert_eq!(open(Action::Reveal(item.id)), Effect::Reveal(path.clone()));
    std::fs::remove_file(path).unwrap();
    assert!(matches!(open(Action::Open(item.id)), Effect::Note(_)));
    open(Action::Clear);
    assert!(bench.downloads.is_empty());
}

#[test]
fn desktop_folders_follow_the_users_configuration() {
    let home = Path::new(if cfg!(windows) {
        r"C:\Users\u"
    } else {
        "/home/u"
    });
    let read = |text| disk::xdg_folder(text, home);
    assert_eq!(
        read("XDG_DOWNLOAD_DIR=\"$HOME/下载\"\n"),
        Some(home.join("下载"))
    );
    assert_eq!(read("XDG_DOWNLOAD_DIR=\"$HOME\"\n"), None);
    assert_eq!(read("XDG_DOWNLOAD_DIR=\"relative\"\n"), None);
    assert_eq!(read("XDG_DESKTOP_DIR=\"$HOME/Desktop\"\n"), None);
}

/// 同一账号目录的下一次运行。
fn reopen(bench: &Bench, home: &Path) -> Downloads {
    let next = Downloads::default();
    let cookies = BrowserCookies::new();
    next.open(home, &cookies, &bench.prefs).unwrap();
    next
}

fn recorded(home: &Path) -> Bench {
    let bench = Bench::new();
    (bench.downloads)
        .open(home, &bench.cookies, &bench.prefs)
        .unwrap();
    bench
}

#[test]
fn a_paused_download_continues_after_a_restart_from_what_reached_the_disk() {
    let home = tempfile::tempdir().unwrap();
    let body = sample(1024 * 1024);
    let gate = Arc::new(Mutex::new(()));
    let closed = gate.lock().unwrap();
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let (seen, inner) = (ranges.clone(), body.clone());
    let slow = slow_server(body.clone(), gate.clone());
    // 记录续传的起点，再转给慢速服务器处理第一次请求。
    let base = serve(move |_, headers, stream| match headers.get("range") {
        Some(range) => {
            seen.lock().unwrap().push(range.clone());
            let start: usize = range[6..range.len() - 1].parse().unwrap();
            let range = format!(
                "Content-Range: bytes {start}-{}/{}\r\nETag: \"v\"\r\n",
                inner.len() - 1,
                inner.len()
            );
            respond(stream, "206 Partial Content", &range, &inner[start..]);
        }
        None => respond(
            stream,
            "302 Found",
            &format!("Location: {slow}/movie.bin\r\n"),
            b"",
        ),
    });
    let mut bench = recorded(home.path());
    bench.get(&format!("{base}/movie.bin"));
    let half = body.len() as u64 / 2;
    bench.wait("half", |item| item.received >= half);
    bench.downloads.shut_down();
    assert_eq!(bench.files(), ["movie.bin.verve-part"]);
    drop(closed);

    bench.downloads = reopen(&bench, home.path());
    let item = bench.wait("restored", |_| true);
    assert_eq!(
        (&item.state, item.received, item.restored),
        (&State::Paused, half, true)
    );
    assert_eq!(item.total, Some(body.len() as u64));
    bench.downloads.perform(Action::Resume(item.id));
    let done = bench.settled();
    assert_eq!(done.state, State::Done, "{done:?}");
    assert_eq!(*ranges.lock().unwrap(), [format!("bytes={half}-")]);
    assert_eq!(std::fs::read(done.path.unwrap()).unwrap(), body);
    assert_eq!(bench.files(), ["movie.bin"]);

    // 再次启动时是一条已完成的记录，移除后不再出现，文件不受影响。
    bench.downloads.shut_down();
    bench.downloads = reopen(&bench, home.path());
    let item = bench.settled();
    assert_eq!(
        (item.name.as_str(), item.received),
        ("movie.bin", body.len() as u64)
    );
    assert!(matches!(
        bench.downloads.perform(Action::Open(item.id)),
        Effect::Open(_)
    ));
    bench.downloads.perform(Action::Remove(item.id));
    assert!(reopen(&bench, home.path()).is_empty());
    assert_eq!(bench.files(), ["movie.bin"]);
}

#[test]
fn after_a_crash_only_flushed_bytes_are_trusted_and_a_busy_part_is_left_alone() {
    let home = tempfile::tempdir().unwrap();
    let gate = Arc::new(Mutex::new(()));
    let _closed = gate.lock().unwrap();
    let base = slow_server(sample(1024 * 1024), gate.clone());
    let bench = recorded(home.path());
    bench.get(&format!("{base}/a.bin"));
    bench.wait("half", |item| item.received >= 512 * 1024);
    // 第一个进程仍在下载，另一个进程不能接手，也不能清掉它的记录。
    let other = reopen(&bench, home.path());
    assert!(other.is_empty());
    let cookies = BrowserCookies::new();
    other.open(home.path(), &cookies, &bench.prefs).unwrap();
    other.start(
        Request {
            cookies,
            allowed: false,
            ..Bench::request("http://127.0.0.1/x")
        },
        &bench.prefs,
    );
    other.shut_down();
    let stored = std::fs::read_to_string(home.path().join("downloads.json")).unwrap();
    assert!(
        stored.contains("a.bin") && !stored.contains("/x"),
        "{stored}"
    );

    // 模拟断电：文件里有内容，但没有一个字节确认落盘。
    let part = bench.folder.path().join("a.bin.verve-part");
    // Windows 的独占锁也阻止读取。先释放下载句柄，仍用上面保存的停机前日志。
    bench.downloads.shut_down();
    let lost = std::fs::read(&part).unwrap();
    assert!(!lost.is_empty());
    let stored = stored.replace("a.bin.verve-part", "b.bin.verve-part");
    std::fs::write(home.path().join("downloads.json"), stored).unwrap();
    std::fs::write(bench.folder.path().join("b.bin.verve-part"), lost).unwrap();
    let next = reopen(&bench, home.path());
    assert!(matches!(&next.items()[0].state, State::Failed(why) if why.contains("closed")));
    assert_eq!(bench.files(), ["a.bin.verve-part"]);
}

#[test]
fn a_file_renamed_just_before_a_crash_counts_as_finished() {
    let bench = Bench::new();
    let restored = |size: usize, chosen: bool| {
        let home = tempfile::tempdir().unwrap();
        let path = bench.folder.path().join("movie.bin");
        std::fs::write(&path, "whole").unwrap();
        let part = path.with_file_name("movie.bin.verve-part");
        let record = serde_json::json!([{
            "key": 1, "name": "movie.bin", "url": "https://a.example/movie.bin", "page": "",
            "filename": null, "path": path, "size": size, "state": "Open",
            "part": {"path": part, "validator": null, "synced": 0, "chosen": chosen},
        }]);
        std::fs::write(home.path().join("downloads.json"), record.to_string()).unwrap();
        let item = reopen(&bench, home.path()).items().remove(0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "whole");
        (item.state, item.received)
    };
    assert_eq!(restored(5, false), (State::Done, 5));
    // 长度不符，或位置由用户选定，都不能证明文件来自这次下载。
    assert!(matches!(restored(6, false), (State::Failed(_), 0)));
    assert!(matches!(restored(5, true), (State::Failed(_), 0)));
}

#[test]
fn a_changed_record_cannot_reach_other_files_and_memory_mode_writes_none() {
    let home = tempfile::tempdir().unwrap();
    let bench = Bench::new();
    let victim = bench.folder.path().join("notes.txt");
    std::fs::write(&victim, "keep me").unwrap();
    let path = serde_json::to_string(&victim).unwrap();
    let record = format!(
        r#"{{"key":1,"name":"n","url":"https://a.example/n","page":"","filename":null,"path":{path},
            "size":9,"state":"Open","part":{{"path":{path},"validator":"v","synced":0,"chosen":true}}}}"#
    );
    let list = format!(r#"[{record},{{"key":2,"state":"FromTheFuture"}}]"#);
    std::fs::write(home.path().join("downloads.json"), list).unwrap();
    let next = reopen(&bench, home.path());
    assert_eq!(next.items().len(), 1);
    assert!(matches!(next.items()[0].state, State::Failed(_)));
    next.perform(Action::Cancel(next.items()[0].id));
    next.perform(Action::Clear);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");

    // 没有登记目录的账号不留记录。
    let base = serve(|_, _, stream| respond(stream, "200 OK", "", b"private"));
    let bench = recorded(home.path());
    bench
        .downloads
        .start(Bench::request(&format!("{base}/secret.txt")), &bench.prefs);
    assert_eq!(bench.settled().state, State::Done);
    bench.downloads.shut_down();
    let stored = std::fs::read_to_string(home.path().join("downloads.json")).unwrap();
    assert!(!stored.contains("secret"), "{stored}");
}
