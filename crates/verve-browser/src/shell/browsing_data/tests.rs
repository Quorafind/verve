use std::path::Path;

use super::*;
use crate::timeline::{Timeline, Visit, VisitKind};
use verve_dom::CookieBackend;

const URL: &str = "https://example.org/";

struct Window {
    workspace: Workspace,
    locations: Option<Locations>,
    timeline: Option<TimelineWorker>,
    cookies: BrowserCookies,
}

impl Window {
    fn new(root: Option<&Path>) -> Self {
        let mut workspace = Workspace::default();
        workspace.profiles[0].identity = [7; 16];
        let (wake, _) = async_channel::bounded(1);
        Self {
            workspace,
            locations: root.map(Locations::for_root),
            timeline: root.map(|root| TimelineWorker::new(root.into(), wake).expect("timeline")),
            cookies: BrowserCookies::new(),
        }
    }

    fn profile(&self) -> u64 {
        self.workspace.current().profile
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn dir(&self) -> PathBuf {
        profile_dir(&self.workspace, self.locations.as_ref(), self.profile()).expect("folder")
    }

    fn run(&self, task: Task) -> Outcome {
        let source = Source {
            workspace: &self.workspace,
            locations: self.locations.as_ref(),
            timeline: self.timeline.as_ref(),
            cookies: &self.cookies,
        };
        let work = task.prepare(self.profile(), &source);
        std::thread::spawn(work).join().expect("task")
    }
}

#[test]
fn a_window_without_a_folder_clears_only_what_it_has() {
    let window = Window::new(None);
    window.cookies.set(URL, "account=1; Max-Age=60");
    assert!(window.run(Task::Clear(Data::Site)).is_ok());
    assert_eq!(window.cookies.get(URL), "");
    assert!(window.run(Task::Clear(Data::Cache)).is_ok());
    assert!(window.run(Task::Clear(Data::History)).is_err());
}

#[test]
fn clearing_history_keeps_snapshots_other_profiles_and_later_visits() {
    let dir = tempfile::tempdir().expect("folder");
    let window = Window::new(Some(dir.path()));
    let (id, other) = (window.profile(), window.profile() + 1);
    let visit = |profile, url: &str| Visit::new(profile, 1, 1, VisitKind::Open, url, "Page");
    let worker = window.timeline.as_ref().expect("timeline");
    for profile in [id, other] {
        worker.append(visit(profile, URL)).expect("queued");
    }
    assert_eq!(
        window.run(Task::Clear(Data::History)),
        Ok("Browsing history cleared.")
    );
    worker
        .append(visit(id, "https://later.test/"))
        .expect("queued");
    drop(window);
    let saved = Timeline::new(dir.path().into());
    let urls = |profile| {
        let page = saved
            .search(profile, "", false, None, 10)
            .expect("readable");
        assert_eq!(page.skipped, 0);
        page.entries.into_iter().map(|v| v.url).collect::<Vec<_>>()
    };
    assert_eq!(urls(id), ["https://later.test/"]);
    assert_eq!(urls(other), [URL]);
}

#[test]
#[cfg(any(windows, target_os = "macos"))]
fn the_switch_applies_at_once_and_clearing_recovers_a_lost_file() {
    let root = tempfile::tempdir().expect("folder");
    let mut window = Window::new(Some(root.path()));
    let dir = window.dir();
    let reopened = || {
        let cookies = BrowserCookies::open_persistent(&dir, &[7; 16]).expect("readable");
        cookies.get(URL)
    };
    window.cookies.set(URL, "account=1; Max-Age=60");
    window.workspace.profiles[0].persistent = true;
    assert!(window.run(Task::Keep).is_ok());
    // 保存期间独占文件。
    assert!(BrowserCookies::open_persistent(&dir, &[7; 16]).is_err());
    window.workspace.profiles[0].persistent = false;
    assert!(window.run(Task::Keep).is_ok());
    assert_eq!(reopened(), "");
    assert_eq!(window.cookies.get(URL), "account=1");

    // 重新开启时，一份无法解密的文件挡住了保存。
    window.workspace.profiles[0].persistent = true;
    std::fs::write(dir.join(BrowserCookies::SAVED_FILE), b"unreadable").expect("fixture");
    assert!(window.run(Task::Keep).is_err());
    assert!(!window.cookies.is_saved());
    assert!(window.run(Task::Clear(Data::Site)).is_ok());
    assert!(window.cookies.is_saved());
    window.cookies.set(URL, "account=2; Max-Age=60");
    drop(window);
    assert_eq!(reopened(), "account=2");
}
