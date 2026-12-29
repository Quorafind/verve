//! 独立窗口只继承打开时的账号。提升传递 URL，页面线程和输入状态始终归原窗。
use std::cell::Cell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use rune::{AppHandle, Color, Cx, El, KeyEvent, Tx, WindowHandle, WindowSpec, col, el, row};
use verve_browser::cookies::BrowserCookies;
use verve_browser::locations::{Location, Locations};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::inbox::MAX_LINKS;
use verve_browser::shell::keys::LittleShortcut;
use verve_browser::shell::layout::{
    CONTENT_RADIUS, FRAME_PAD, FRAME_RADIUS, TOP_FRAME_HEIGHT, WindowLayout,
};
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::Workspace;

use super::address::address;
use super::browser::Browser;
use super::icons::icon;
use super::input::shell_key;
use super::titlebar::tab_title;
use super::view::{button, label, page, status_pill};

#[derive(Clone)]
struct Opener {
    app: AppHandle<Browser>,
    closed: Rc<Cell<bool>>,
}

#[derive(Clone, Copy)]
struct Origin {
    identity: [u8; 16],
    space: u64,
}

impl Origin {
    fn from_workspace(workspace: &Workspace) -> Self {
        let space = workspace.current();
        let profile = workspace
            .profiles
            .iter()
            .find(|p| p.id == space.profile)
            .expect("active space has a profile");
        Self {
            identity: profile.identity,
            space: space.id,
        }
    }

    // 空间删除后可回到同账号的其他空间。不同工作区的数字编号可能重复。
    fn destination(self, workspace: &Workspace) -> Option<u64> {
        let profile = workspace
            .profiles
            .iter()
            .find(|p| p.identity == self.identity)?;
        workspace
            .spaces
            .iter()
            .filter(|s| s.profile == profile.id)
            .max_by_key(|s| s.id == self.space)
            .map(|s| s.id)
    }

    fn restore(self, workspace: &mut Workspace) -> bool {
        // 冷启动时磁盘工作区可能已经被另一个进程替换，不能回退到其活动账号。
        if self.destination(workspace) != Some(self.space) {
            return false;
        }
        workspace.active = self.space;
        true
    }
}

struct Launch {
    url: String,
    workspace: Workspace,
    cookies: BrowserCookies,
    root: Option<PathBuf>,
}

impl Launch {
    fn capture(
        url: String,
        workspace: &Workspace,
        cookies: &BrowserCookies,
        locations: Option<&Locations>,
    ) -> Self {
        Self {
            url,
            workspace: workspace.for_little(),
            cookies: cookies.clone(),
            root: locations.map(|paths| paths.path(Location::Workspace)),
        }
    }
}

struct Transfer {
    target: Opener,
    tab: u64,
    generation: u64,
    url: String,
}

struct Pending {
    result: Receiver<bool>,
    window: Option<WindowHandle>,
    transfer: Option<Transfer>,
}

impl Pending {
    fn completed(&self) -> Option<bool> {
        if self.window.as_ref().is_some_and(WindowHandle::is_closed)
            || self
                .transfer
                .as_ref()
                .is_some_and(|t| t.target.closed.get())
        {
            return Some(false);
        }
        match self.result.try_recv() {
            Ok(ok) => Some(ok),
            Err(TryRecvError::Disconnected) => Some(false),
            Err(TryRecvError::Empty) => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Little {
    own: Option<AppHandle<Browser>>,
    closed: Rc<Cell<bool>>,
    origin: Option<Origin>,
    opener: Option<Opener>,
    pending: Option<Pending>,
    queue: VecDeque<Launch>,
}

impl Little {
    pub(super) fn attach(&mut self, own: AppHandle<Browser>) {
        self.own = Some(own);
    }

    pub(super) fn ready_for_batch(&self) -> bool {
        self.pending.is_none() && self.queue.is_empty()
    }

    fn enqueue(&mut self, request: Launch) -> bool {
        if self.queue.len() >= MAX_LINKS {
            return false;
        }
        self.queue.push_back(request);
        true
    }

    fn next_launch(&mut self) -> Option<Launch> {
        if self.pending.is_some() {
            return None;
        }
        self.queue.pop_front()
    }

    fn parent(&self) -> Option<Opener> {
        if self.origin.is_some() {
            return self.opener.clone().filter(|p| !p.closed.get());
        }
        Some(Opener {
            app: self.own.clone()?,
            closed: self.closed.clone(),
        })
    }
}

impl Browser {
    pub(super) fn is_little(&self) -> bool {
        self.little.origin.is_some()
    }

    pub(super) fn init_little(&mut self) {
        self.startup.get_or_insert_with(|| START_URL.into());
        self.workspace = self.workspace.for_little();
        self.little.origin = Some(Origin::from_workspace(&self.workspace));
    }

    pub(super) fn little_closed(&mut self, _: &mut Tx) {
        self.little.closed.set(true);
    }

    pub(super) fn little_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        use LittleShortcut::*;
        match shell_key(event, tx)
            .as_input()
            .little_shortcut(self.is_little())
        {
            Some(Open) => self.open_little(START_URL.into()),
            Some(Keep) => self.keep_little(),
            Some(Close) => tx.close_window(),
            Some(FocusAddress) => self.focus_address(),
            Some(ReloadOrStop) => self.navigate(Navigation::ReloadOrStop),
            Some(Consume) => {}
            None => return false,
        }
        true
    }

    pub(super) fn open_little(&mut self, url: String) {
        // 收件箱一次可交付多个链接。即使等待期间切换账号，也不能重读当前 Cookie。
        let request = self.little_request(url);
        if !self.little.enqueue(request) {
            self.toast("Too many windows waiting to open. Please try again.");
            return;
        }
        self.start_next_little();
    }

    fn little_request(&self, url: String) -> Launch {
        Launch::capture(url, &self.workspace, &self.cookies, self.locations.as_ref())
    }

    fn start_next_little(&mut self) {
        while let Some(request) = self.little.next_launch() {
            // 初始化失败时没有异步回执，直接取下一个请求。
            self.spawn_window(request, true);
        }
    }

    fn spawn_window(&mut self, request: Launch, little: bool) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let Launch {
            url,
            workspace,
            cookies,
            root,
        } = request;
        let mut child = match Browser::new(Some(url.clone()), self.dark, None) {
            Ok(browser) => browser,
            Err(err) => return self.toast(err),
        };
        child.cpu_only = self.cpu_only;
        if !little && let Some(root) = &root {
            child.load_workspace(root);
            if child.workspace_file.is_none() {
                return self.toast("The original workspace is locked or unavailable. Close the other browser and try again.");
            }
            if !Origin::from_workspace(&workspace).restore(&mut child.workspace) {
                return self.toast("The original profile or space is no longer available. This window will stay open.");
            }
        } else {
            child.workspace = workspace;
        }
        child.cookies = cookies;
        child
            .profiles
            .insert(child.workspace.current().profile, child.cookies.clone());
        if little {
            child.little.origin = Some(Origin::from_workspace(&child.workspace));
            child.little.opener = self.little.parent();
            if let Some(root) = &root {
                child.attach_little_storage(root);
            }
        }
        let closed = child.little.closed.clone();
        let app = super::browser_app(child);
        let handle = app.handle();
        let (send, result) = mpsc::channel();
        // 普通无窗运行跳过 on_ready。让新窗在消费第一轮更新时确认创建。
        handle.update(move |_, _| {
            let _ = send.send(true);
        });
        let prefix = if little { "little" } else { "browser" };
        let key = format!("{prefix}-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let window = rune::open_window(WindowSpec::from_app(key, app));
        let transfer = (!little).then(|| {
            self.transfer(
                Opener {
                    app: handle,
                    closed,
                },
                url,
            )
        });
        self.little.pending = Some(Pending {
            result,
            window: Some(window),
            transfer,
        });
    }

    fn transfer(&self, target: Opener, url: String) -> Transfer {
        Transfer {
            target,
            tab: self.current().meta.id,
            generation: self.current().session.generation(),
            url,
        }
    }

    fn transfer_url(&self) -> String {
        if self.address.is_editing() {
            self.workspace.search_engine.normalize(self.address.text())
        } else {
            self.current().session.url().to_owned()
        }
    }

    fn keep_little(&mut self) {
        let Some(origin) = self.little.origin else {
            return;
        };
        if self.little.pending.is_some() {
            return;
        }
        if Origin::from_workspace(&self.workspace).identity != origin.identity {
            self.toast("This window is no longer in its original profile.");
            return;
        }
        let url = self.transfer_url();
        let Some(parent) = self.little.parent() else {
            return self.spawn_window(self.little_request(url), false);
        };
        let (send, result) = mpsc::channel();
        let transfer = self.transfer(parent.clone(), url.clone());
        parent.app.update(move |main, _| {
            let opened = origin.destination(&main.workspace).is_some_and(|space| {
                if main.workspace.active != space {
                    main.switch_space(space);
                }
                if main.workspace.active != space
                    || Origin::from_workspace(&main.workspace).identity != origin.identity
                {
                    return false;
                }
                let previous = main.tabs.get(main.active).map(|tab| tab.meta.id);
                main.open(url, true);
                main.tabs.get(main.active).is_some_and(|tab| {
                    Some(tab.meta.id) != previous
                        && tab.meta.profile == main.workspace.current().profile
                })
            });
            let _ = send.send(opened);
        });
        self.little.pending = Some(Pending {
            result,
            window: None,
            transfer: Some(transfer),
        });
    }

    pub(super) fn poll_little(&mut self, tx: &mut Tx) -> bool {
        if self.little.ready_for_batch() {
            return false;
        }
        if let Some(pending) = self.little.pending.take() {
            let Some(opened) = pending.completed() else {
                self.little.pending = Some(pending);
                tx.wake_after(Duration::ZERO);
                return false;
            };
            if !opened {
                self.toast("Couldn't open this link in its original profile.");
            } else if let Some(transfer) = pending.transfer {
                self.finish_transfer(transfer, tx);
            }
        }
        self.start_next_little();
        if self.little.pending.is_some() {
            tx.wake_after(Duration::ZERO);
        }
        true
    }

    fn finish_transfer(&mut self, t: Transfer, tx: &mut Tx) {
        t.target.app.focus();
        self.little.opener = Some(t.target);
        let tab = self.current();
        if tab.meta.id == t.tab
            && tab.session.generation() == t.generation
            && self.transfer_url() == t.url
            && !tab.session.has_edited_input()
            && self.little.queue.is_empty()
        {
            tx.close_window();
        } else {
            self.toast("Opened in Verve. Your changes are still in this window.");
        }
    }
}

fn keep_button(pending: bool, t: Theme) -> El {
    row()
        .key("little-keep")
        .role("button")
        .label("Open in Verve")
        .disabled(pending)
        .no_window_drag()
        .h(27.)
        .px(10.)
        .gap(6.)
        .center_y()
        .radius(8.)
        .fill(Color::srgb(t.tab_active))
        .hover(Color::srgb(t.tab_hover))
        .child(icon(Icon::External, 14., Color::srgb(t.accent)))
        .child(label(
            if pending {
                "Opening…"
            } else {
                "Open in Verve"
            },
            12.,
            600.,
            t.accent,
        ))
        .on_press(Browser::keep_little)
}

fn toolbar(s: &Browser, cx: &mut Cx<Browser>, t: Theme) -> El {
    let session = &s.current().session;
    let loading = session.is_loading();
    let insets = cx.chrome_insets();
    row()
        .key("little-toolbar")
        .w_full()
        .h(TOP_FRAME_HEIGHT)
        .pl(insets.leading.max(24.))
        .pr(insets.trailing)
        .gap(4.)
        .center_y()
        .window_drag()
        .child(button(
            t,
            "back",
            "Back",
            Icon::Back,
            session.can_back(),
            |b| b.navigate(Navigation::Back),
        ))
        .child(button(
            t,
            "forward",
            "Forward",
            Icon::Forward,
            session.can_forward(),
            |b| b.navigate(Navigation::Forward),
        ))
        .child(button(
            t,
            "reload",
            if loading { "Stop" } else { "Reload" },
            if loading { Icon::Stop } else { Icon::Reload },
            true,
            |b| b.navigate(Navigation::ReloadOrStop),
        ))
        .child(address(s, t).no_window_drag())
        .child(keep_button(s.little.pending.is_some(), t))
}

pub(super) fn window(s: &Browser, cx: &mut Cx<Browser>, t: Theme) -> El {
    cx.caption_color(Color::srgb(t.muted));
    let (w, h) = WindowLayout::default().content_size(cx.window_size());
    let mut frame = col()
        .size(w + 2., h + 2.)
        .padding(1.)
        .radius(FRAME_RADIUS)
        .border(1., Color::srgb(t.border))
        .fill(Color::srgb(t.page));
    if s.window_ready() {
        frame = frame.key(format!("little-title:{}", tab_title(&s.current().session)));
    }
    let mut page_area = el().size(w, h).child(page(s, s.active, t, CONTENT_RADIUS));
    if let Some(pill) = status_pill(s, t, (w, h)) {
        page_area = page_area.child(pill);
    }
    col()
        .key("little-window")
        .w_full()
        .h_full()
        .px(FRAME_PAD)
        .fill(Color::srgb(t.chrome))
        .child(toolbar(s, cx, t))
        .child(frame.child(page_area))
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_browser::workspace::WorkspaceFile;
    use verve_dom::CookieBackend;

    #[test]
    fn batch_keeps_the_original_profile_and_cookie_jar_in_order_after_failure() {
        let mut little = Little::default();
        assert!(little.ready_for_batch());
        let mut workspace = Workspace::default();
        let first = workspace.active;
        let second = workspace.create_space("Other".into(), None);
        let jars = [BrowserCookies::new(), BrowserCookies::new()];
        let site = "https://example.org/";
        jars[0].set(site, "account=first");
        jars[1].set(site, "account=second");
        for i in 0..MAX_LINKS {
            workspace.active = [first, second][i % 2];
            assert!(little.enqueue(Launch::capture(
                i.to_string(),
                &workspace,
                &jars[i % 2],
                None
            )));
        }
        assert!(!little.enqueue(Launch::capture(
            "overflow".into(),
            &workspace,
            &jars[0],
            None
        )));
        assert!(!little.ready_for_batch());
        let (send, result) = mpsc::channel();
        little.pending = Some(Pending {
            result,
            window: None,
            transfer: None,
        });
        assert!(little.next_launch().is_none());
        assert_eq!(little.pending.as_ref().unwrap().completed(), None);
        drop(send);
        assert_eq!(little.pending.take().unwrap().completed(), Some(false));
        for i in 0..MAX_LINKS {
            let item = little.next_launch().unwrap();
            assert_eq!(item.url, i.to_string());
            assert_eq!(item.workspace.active, [first, second][i % 2]);
            assert_eq!(item.workspace.profiles.len(), 1);
            assert_eq!(
                item.cookies.get(site),
                ["account=first", "account=second"][i % 2]
            );
        }
        assert!(little.ready_for_batch());
    }

    #[test]
    fn first_little_launch_restores_its_persisted_identity_and_space() {
        let dir = tempfile::tempdir().unwrap();
        let source = WorkspaceFile::for_little(dir.path()).unwrap().workspace;
        let origin = Origin::from_workspace(&source);
        let mut restored = WorkspaceFile::read(dir.path()).unwrap().workspace;
        let other = restored.create_space("Other".into(), None);
        restored.active = other;
        assert!(origin.restore(&mut restored));
        assert_eq!(restored.active, source.active);
        restored.active = other;
        restored.profiles[0].identity[0] ^= 1;
        assert!(!origin.restore(&mut restored));
        assert_eq!(restored.active, other);
    }

    #[test]
    fn transfer_follows_identity_and_prefers_the_original_space() {
        let mut workspace = Workspace::default();
        let origin = Origin::from_workspace(&workspace);
        let profile = workspace.current().profile;
        let fallback = workspace.create_space("Second".into(), Some(profile));
        workspace.active = workspace.create_space("Other account".into(), None);
        assert_eq!(origin.destination(&workspace), Some(origin.space));
        workspace.spaces.retain(|s| s.id != origin.space);
        assert_eq!(origin.destination(&workspace), Some(fallback));
        assert!(!origin.restore(&mut workspace));
        workspace
            .profiles
            .iter_mut()
            .find(|p| p.id == profile)
            .unwrap()
            .identity[0] ^= 1;
        assert_eq!(origin.destination(&workspace), None);
    }
}
