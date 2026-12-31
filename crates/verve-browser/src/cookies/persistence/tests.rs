use std::fs;

use url::Url;
use verve::browser_net::CookieJar;
use verve_dom::CookieBackend;

use super::BrowserCookies;
use super::vault::{FILE_NAME, Vault};

const ID: [u8; 16] = [17; 16];
const MAIL: &str = "https://mail.example.test/";

fn eval(profile: &BrowserCookies, url: &str, script: &str) -> String {
    let mut runtime = verve::Runtime::new();
    let _document = verve_dom::install(
        &mut runtime,
        verve_dom::Options {
            url: url.to_owned(),
            storage: Some(profile.document_storage()),
            ..Default::default()
        },
    )
    .expect("storage document");
    let result = runtime.eval(script).expect("storage eval");
    verve::native::text_of(&result, runtime.context()).expect("result text")
}

#[test]
fn encrypted_profile_restores_only_unexpired_persistent_cookies() {
    let dir = tempfile::tempdir().expect("test profile");
    let open = || BrowserCookies::open_persistent(dir.path(), &ID).expect("open");
    let url = Url::parse(MAIL).expect("test URL");
    {
        let jar = open();
        jar.store(&url, "work=first; Secure; HttpOnly; Max-Age=3600");
        jar.store(&url, "ui=compact; Secure; Max-Age=3600");
        jar.store(
            &url,
            "work=test-persistent-cookie; Secure; HttpOnly; Max-Age=3600",
        );
        jar.store(&url, "session=ephemeral");
        jar.store(&url, "gone=expired; Max-Age=0");
        jar.flush().expect("save");
        let bytes = fs::read(dir.path().join(FILE_NAME)).expect("encrypted");
        assert!(!String::from_utf8_lossy(&bytes).contains("test-persistent-cookie"));
    }
    {
        let jar = open();
        assert_eq!(jar.header(&url), "work=test-persistent-cookie; ui=compact");
        assert_eq!(jar.get(MAIL), "ui=compact");
        jar.store(&url, "work=session-only; Secure; HttpOnly");
        jar.store(&url, "ui=; Max-Age=0");
        // 最后一个引用释放也应排空写入。
    }
    assert_eq!(open().header(&url), "");
}

#[test]
fn local_storage_change_alone_triggers_save_and_restored_areas_remain_live() {
    let dir = tempfile::tempdir().expect("test profile");
    let open = || BrowserCookies::open_persistent(dir.path(), &ID).expect("open");
    {
        let jar = open();
        eval(
            &jar,
            MAIL,
            "localStorage.theme = 'test-theme'; sessionStorage.tab = 'temporary'",
        );
        eval(
            &jar,
            "data:text/html,example",
            "localStorage.theme = 'private'",
        );
        jar.flush().expect("storage-only save");
        let bytes = fs::read(dir.path().join(FILE_NAME)).expect("encrypted");
        assert!(!String::from_utf8_lossy(&bytes).contains("test-theme"));
        Vault::open(true)
            .expect("key")
            .read(&bytes, &ID, |json| {
                let data = String::from_utf8_lossy(json);
                assert!(!data.contains("temporary"));
                assert!(!data.contains("private"));
                Ok(())
            })
            .expect("test data only");
    }
    {
        let jar = open();
        assert_eq!(
            eval(
                &jar,
                MAIL,
                "[localStorage.theme, sessionStorage.tab].join('|')"
            ),
            "test-theme|"
        );
        assert_eq!(
            eval(&jar, "http://mail.example.test/", "localStorage.length"),
            "0"
        );
        eval(&jar, MAIL, "localStorage.clear()");
    }
    assert_eq!(eval(&open(), MAIL, "localStorage.length"), "0");
}

#[test]
fn profile_refuses_competing_writers_corruption_and_identity_mismatch() {
    let dir = tempfile::tempdir().expect("test profile");
    let path = dir.path().join(FILE_NAME);
    let open = |id| BrowserCookies::open_persistent(dir.path(), &[id; 16]);
    assert!(open(0).is_err());
    {
        let jar = open(1).expect("open");
        assert!(open(1).is_err());
        jar.set(MAIL, "color=plum; Max-Age=300");
    }
    let initial = fs::read(&path).expect("saved");
    assert!(open(2).is_err());
    assert_eq!(fs::read(&path).expect("preserved"), initial);
    fs::write(&path, b"invalid profile").expect("broken fixture");
    assert!(open(1).is_err());
    assert_eq!(fs::read(&path).expect("preserved"), b"invalid profile");
}

#[test]
fn external_file_replacement_reports_async_error_without_overwriting_it() {
    let dir = tempfile::tempdir().expect("test profile");
    let jar = BrowserCookies::open_persistent(dir.path(), &ID).expect("open");
    let path = dir.path().join(FILE_NAME);
    let (wake, rx) = async_channel::bounded(1);
    jar.set_persistence_wake(wake);
    fs::write(&path, b"externally replaced").expect("fixture");
    jar.set(MAIL, "color=plum; Max-Age=300");
    assert!(jar.flush().is_err());
    assert!(rx.try_recv().is_ok());
    assert!(jar.persistence_error().is_some());
    assert!(jar.persistence_error().is_none());
    drop(jar);
    assert_eq!(fs::read(path).expect("preserved"), b"externally replaced");
}

#[test]
fn transient_changes_do_not_create_a_data_file() {
    let dir = tempfile::tempdir().expect("test profile");
    let jar = BrowserCookies::open_persistent(dir.path(), &ID).expect("open");
    jar.set(MAIL, "color=plum");
    eval(&jar, MAIL, "sessionStorage.tab = 'transient'");
    jar.flush().expect("flush transient state");
    assert!(!dir.path().join(FILE_NAME).exists());
}

#[test]
fn transferring_little_replays_pending_errors_and_redirects_later_notifications() {
    let dir = tempfile::tempdir().expect("test profile");
    let little = BrowserCookies::open_persistent(dir.path(), &ID).expect("little profile");
    let (old_tx, old_rx) = async_channel::bounded(1);
    little.set_persistence_wake(old_tx);
    fs::write(dir.path().join(FILE_NAME), b"external data").expect("fixture");
    little.set(MAIL, "view=warm; Max-Age=300");
    assert!(little.flush().is_err());
    assert!(old_rx.try_recv().is_ok());

    // 旧窗口刚收到信号，未消费错误时就把页面交给主窗口。
    let main = little.clone();
    let (main_tx, main_rx) = async_channel::bounded(1);
    main.set_persistence_wake(main_tx);
    assert!(main_rx.try_recv().is_ok());
    assert!(main.persistence_error().is_some());
    assert!(old_rx.is_closed());
    assert!(little.persistence_error().is_none());

    // 小窗的最后一次写入也必须通知主窗口。
    little.set(MAIL, "view=cold; Max-Age=300");
    assert!(little.flush().is_err());
    assert!(main_rx.try_recv().is_ok());
    assert!(main.persistence_error().is_some());
    assert!(main.persistence_error().is_none());
}

#[test]
fn shared_window_flush_saves_before_last_drop_and_lock_survives_handoff() {
    let dir = tempfile::tempdir().expect("test profile");
    let open = || BrowserCookies::open_persistent(dir.path(), &ID);
    let little = open().expect("little profile");
    let main = little.clone();
    let url = Url::parse(MAIL).expect("test URL");
    little.set(MAIL, "display=light; Max-Age=300");
    main.flush().expect("flush writes from shared window");
    let bytes = fs::read(dir.path().join(FILE_NAME)).expect("saved while little is alive");
    Vault::open(true)
        .expect("key")
        .read(&bytes, &ID, |json| {
            assert!(String::from_utf8_lossy(json).contains("light"));
            Ok(())
        })
        .expect("read temporary test data");
    drop(little);
    assert!(matches!(open(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));

    // 关掉主窗口后，退役中的标签仍可能握有最后一个 Profile 引用。
    let retiring_tab = main.clone().for_tab();
    main.set(MAIL, "display=dark; Max-Age=300");
    main.flush().expect("flush before window close");
    drop(main);
    assert!(matches!(open(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    retiring_tab.store(&url, "late=update; Max-Age=300");
    drop(retiring_tab);
    let reopened = open().expect("lock released on final drop");
    assert_eq!(reopened.header(&url), "display=dark; late=update");
}

#[test]
fn competing_profile_process_cannot_open_the_same_store() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    // 子进程只执行本测试。使用不会命中测试名的过滤参数标识子进程，无需设置环境变量。
    const CHILD: &str = "verve-profile-lock-child";
    if std::env::args_os().any(|arg| arg == CHILD) {
        let root = std::env::current_dir().expect("child test directory");
        assert!(
            root.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(CHILD))
        );
        assert!(root.join("site-data.lock").is_file());
        let result = BrowserCookies::open_persistent(&root, &ID);
        assert!(matches!(result, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        return;
    }

    let dir = tempfile::Builder::new()
        .prefix(CHILD)
        .tempdir()
        .expect("test profile");
    let jar = BrowserCookies::open_persistent(dir.path(), &ID).expect("parent writer");
    jar.set(MAIL, "mode=parent; Max-Age=300");
    jar.flush().expect("save before competing open");
    let encrypted = fs::read(dir.path().join(FILE_NAME)).expect("saved");

    const TEST: &str =
        "cookies::persistence::tests::competing_profile_process_cannot_open_the_same_store";
    let mut child = Command::new(std::env::current_exe().expect("unit test executable"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        child.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = child
        .args(["--exact", TEST, "--test-threads=1", "--skip", CHILD])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("lock probe process");
    let deadline = Instant::now() + Duration::from_secs(8);
    while child.try_wait().expect("child status").is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("profile lock probe timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("child output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "{stdout}"
    );
    assert_eq!(
        fs::read(dir.path().join(FILE_NAME)).expect("unchanged"),
        encrypted
    );
    drop(jar);
    let reopened = BrowserCookies::open_persistent(dir.path(), &ID).expect("writer released");
    assert_eq!(reopened.get(MAIL), "mode=parent");
}

#[test]
fn saving_can_start_and_stop_while_pages_are_open() {
    let dir = tempfile::tempdir().expect("test profile");
    let path = dir.path().join(FILE_NAME);
    let open = || BrowserCookies::open_persistent(dir.path(), &ID).expect("open");
    let url = Url::parse(MAIL).expect("test URL");
    {
        let jar = open();
        jar.store(&url, "work=old; Max-Age=3600");
        jar.store(&url, "first=kept; Max-Age=3600");
        eval(&jar, MAIL, "localStorage.theme = 'old'");
        eval(&jar, "https://other.test/", "localStorage.saved = 'yes'");
    }
    let jar = BrowserCookies::new();
    let tab = jar.clone().for_tab();
    tab.store(&url, "work=current; Max-Age=3600");
    eval(&tab, MAIL, "localStorage.theme = 'current'");
    jar.keep_saved(dir.path(), &ID).expect("start saving");
    assert!(tab.is_saved());
    // 使用中的状态优先，文件里的其余内容补在前面。
    assert_eq!(tab.header(&url), "first=kept; work=current");
    assert_eq!(eval(&tab, MAIL, "localStorage.theme"), "current");
    assert_eq!(
        eval(&tab, "https://other.test/", "localStorage.saved"),
        "yes"
    );
    // 开启之前就存在的存储区域也会触发保存。
    eval(&tab, MAIL, "localStorage.theme = 'later'");
    drop((jar, tab));
    let jar = open();
    assert_eq!(jar.header(&url), "first=kept; work=current");
    assert_eq!(eval(&jar, MAIL, "localStorage.theme"), "later");

    jar.forget_saved(dir.path()).expect("stop saving");
    assert!(!jar.is_saved() && !path.exists());
    jar.store(&url, "late=1; Max-Age=3600");
    jar.flush().expect("nothing to save");
    assert_eq!(jar.header(&url), "first=kept; work=current; late=1");
    jar.keep_saved(dir.path(), &ID).expect("the lock is free");
    assert!(path.exists());
}

#[test]
fn clearing_reaches_open_pages_and_the_saved_file() {
    let dir = tempfile::tempdir().expect("test profile");
    let open = || BrowserCookies::open_persistent(dir.path(), &ID).expect("open");
    let url = Url::parse(MAIL).expect("test URL");
    let jar = open();
    jar.store(&url, "work=1; Max-Age=3600");
    jar.store(&url, "session=1");
    eval(&jar, MAIL, "localStorage.theme = 'dark'");
    jar.clear_site_data().expect("clear");
    assert_eq!(jar.header(&url), "");
    assert_eq!(eval(&jar, MAIL, "localStorage.length"), "0");
    drop(jar);
    assert_eq!(open().header(&url), "");
}

#[test]
fn an_unreadable_profile_can_be_removed() {
    let dir = tempfile::tempdir().expect("test profile");
    let path = dir.path().join(FILE_NAME);
    fs::write(&path, b"saved with a lost key").expect("fixture");
    assert!(BrowserCookies::open_persistent(dir.path(), &ID).is_err());
    BrowserCookies::new()
        .forget_saved(dir.path())
        .expect("remove");
    assert!(!path.exists());
    assert!(BrowserCookies::open_persistent(dir.path(), &ID).is_ok());
}
