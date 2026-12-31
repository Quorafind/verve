//! What a `BrowserWindow` is made with, what is done to it, and what happens to it.

use std::path::PathBuf;

#[cfg(feature = "browser-components")]
use verve_browser_components::Config;

use super::WindowId;

/// `new BrowserWindow(options)`, as the shell needs it. The defaults are Electron's.
#[derive(Clone, Debug)]
pub struct WindowOptions {
    /// 800 × 600, in CSS pixels.
    pub width: f32,
    /// Its height, in CSS pixels.
    pub height: f32,
    /// Its left edge in screen coordinates; `None` centres it.
    pub x: Option<f32>,
    /// Its top edge in screen coordinates; `None` centres it.
    pub y: Option<f32>,
    /// `minWidth` and `minHeight`.
    pub min_size: Option<(f32, f32)>,
    /// `maxWidth` and `maxHeight`.
    pub max_size: Option<(f32, f32)>,
    /// Whether the user may resize it.
    pub resizable: bool,
    /// Whether the user may move it.
    pub movable: bool,
    /// Whether it has a minimize button.
    pub minimizable: bool,
    /// Whether it has a maximize button.
    pub maximizable: bool,
    /// Whether the user may close it.
    pub closable: bool,
    /// Whether it may take focus.
    pub focusable: bool,
    /// Whether it stays above other windows.
    pub always_on_top: bool,
    /// Whether it starts full screen.
    pub fullscreen: bool,
    /// `false` creates the window hidden; `show()` or P13's `ready-to-show` shows it.
    pub show: bool,
    /// `false` is a window without system decoration, dragged by `-webkit-app-region` (P34).
    pub frame: bool,
    /// How the title bar is drawn.
    pub title_bar_style: TitleBarStyle,
    /// `trafficLightPosition` (macOS): where the window's buttons are, from its top left corner.
    pub traffic_light_position: Option<(f32, f32)>,
    /// Whether the window itself is transparent.
    pub transparent: bool,
    /// The colour the window is cleared to before the page's first frame; `None` is white, as
    /// Electron's windows are.
    pub background_color: Option<[u8; 4]>,
    /// `"Electron"` unless given: Electron's default, ignored once the page has a `<title>`.
    pub title: String,
    /// The window icon, a file.
    pub icon: Option<PathBuf>,
    /// The window this one is a child of.
    pub parent: Option<WindowId>,
    /// Whether it blocks its parent while it is open.
    pub modal: bool,
    /// Whether the taskbar leaves it out.
    pub skip_taskbar: bool,
    /// Whether it starts in kiosk mode.
    pub kiosk: bool,
    /// 主进程显式启用的原生浏览器界面。普通 Electron 窗口没有组件或额外留白。
    #[cfg(feature = "browser-components")]
    pub browser_components: Option<Config>,
}

impl WindowOptions {
    /// Whether a system frame takes some of the window's size. On macOS a hidden title bar is
    /// drawn over the page, which then has the whole window.
    pub(crate) fn takes_frame(&self) -> bool {
        self.frame && (!cfg!(target_os = "macos") || self.title_bar_style == TitleBarStyle::Default)
    }
}

impl Default for WindowOptions {
    fn default() -> Self {
        Self {
            width: 800.0,
            height: 600.0,
            x: None,
            y: None,
            min_size: None,
            max_size: None,
            resizable: true,
            movable: true,
            minimizable: true,
            maximizable: true,
            closable: true,
            focusable: true,
            always_on_top: false,
            fullscreen: false,
            show: true,
            frame: true,
            title_bar_style: TitleBarStyle::Default,
            traffic_light_position: None,
            transparent: false,
            background_color: None,
            title: "Electron".into(),
            icon: None,
            parent: None,
            modal: false,
            skip_taskbar: false,
            kiosk: false,
            #[cfg(feature = "browser-components")]
            browser_components: None,
        }
    }
}

/// `titleBarStyle`, minus the overlay P34 does not do yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TitleBarStyle {
    #[default]
    Default,
    Hidden,
    HiddenInset,
}

/// What the main process does to a window.
#[derive(Clone, Debug)]
pub enum WindowOp {
    Show,
    ShowInactive,
    Hide,
    /// As a user clicking the close button: the page may cancel it, so this asks first.
    Close,
    Destroy,
    Focus,
    Blur,
    Minimize,
    Maximize,
    Unmaximize,
    Restore,
    SetFullScreen(bool),
    SetBounds {
        x: Option<f32>,
        y: Option<f32>,
        width: Option<f32>,
        height: Option<f32>,
        animate: bool,
    },
    SetMinSize(f32, f32),
    SetMaxSize(f32, f32),
    Center,
    SetTitle(String),
    SetResizable(bool),
    SetAlwaysOnTop(bool),
    SetBackgroundColor([u8; 4]),
    /// `-1` removes the bar; `2` is indeterminate.
    SetProgressBar(f64),
    SetIcon(PathBuf),
    FlashFrame(bool),
    SetOpacity(f64),
    SetSkipTaskbar(bool),
    SetIgnoreMouseEvents(bool),
    /// The page's answer to `'close'`: `true` when a listener kept the window open.
    CloseAnswer {
        prevented: bool,
    },
    /// `setClosable`: whether the window's close button works.
    SetClosable(bool),
    /// `setMovable`.
    SetMovable(bool),
    /// `setMinimizable`.
    SetMinimizable(bool),
    /// `setMaximizable`.
    SetMaximizable(bool),
    /// `setFocusable`: whether the window may take the keyboard focus.
    SetFocusable(bool),
    /// `setEnabled`: `false` makes the window take no input, as the parent of a shown modal one.
    SetEnabled(bool),
    /// `setParentWindow`: the window the system keeps this one above.
    SetParent(Option<WindowId>),
    /// `moveTop`: above every other window, without the focus.
    MoveTop,
    /// `setFullScreenable`: whether the person may make the window full screen.
    SetFullScreenable(bool),
    /// `setHasShadow`.
    SetHasShadow(bool),
    /// `setVisibleOnAllWorkspaces`: the window follows the person from desktop to desktop.
    SetVisibleOnAllWorkspaces(bool),
    /// `setContentProtection`: whether pictures of the screen leave the window out.
    SetContentProtection(bool),
    /// `setAspectRatio`: the sides a person's resizing keeps to; 0 is any.
    SetAspectRatio(f64),
    /// `setDocumentEdited` (macOS): the dot in the close button.
    SetDocumentEdited(bool),
    /// `setRepresentedFilename` (macOS): the file whose icon is beside the title.
    SetRepresentedFilename(String),
    /// `setHiddenInMissionControl` (macOS).
    SetHiddenInMissionControl(bool),
    /// `setWindowButtonVisibility` (macOS): the close, minimize and zoom buttons.
    SetWindowButtonVisibility(bool),
    /// `setWindowButtonPosition` (macOS); `None` puts them back.
    SetWindowButtonPosition(Option<(f32, f32)>),
    #[cfg(feature = "browser-components")]
    SetBrowserComponents(Option<Config>),
    #[cfg(feature = "browser-components")]
    SetBrowserCustomizing(bool),
    #[cfg(feature = "browser-components")]
    SetBrowserTabs(BrowserTabs),
    #[cfg(feature = "browser-components")]
    SetBrowserPage(BrowserPage),
}

/// What happened to a window.
#[derive(Clone, Debug)]
pub enum WindowEvent {
    Shown,
    Hidden,
    Focus,
    Blur,
    /// A person asked to close the window: the main process emits `'close'`, then answers with
    /// [`WindowOp::CloseAnswer`].
    CloseRequested,
    Closed,
    Resized {
        width: f32,
        height: f32,
    },
    Moved {
        x: f32,
        y: f32,
    },
    Maximized,
    Unmaximized,
    Minimized,
    Restored,
    EnterFullScreen,
    LeaveFullScreen,
    ScaleFactor(f32),
    /// The first frame drawn while the window was visible, sent once: a window that is shown
    /// gets one even if its page never changes (the headless shell sends it when a visible window
    /// has a snapshot, at the snapshot or at the `Show`). A window created with `show: false` has none
    /// until it is shown, so P13's `'ready-to-show'` for a hidden window comes from the
    /// renderer's first snapshot, not from this.
    FirstPaint,
    /// The system's handle of the window (`HWND`, `NSView*` as Electron's is), once, after it opens: what
    /// `getNativeWindowHandle()` answers and the dialogs and menus of P14 and P15 attach to.
    NativeHandle(u64),
    /// 已处理一次主进程发出的布局替换，可从队列中区分替换前、后的用户提交。
    #[cfg(feature = "browser-components")]
    BrowserComponentsApplied,
    #[cfg(feature = "browser-components")]
    BrowserComponentsChanged(Config),
    #[cfg(feature = "browser-components")]
    BrowserAction(BrowserAction),
}

/// 标签由应用管理，标识符只在所属窗口内有效，不代表 WebContents 或系统窗口。
#[cfg(feature = "browser-components")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowserTab {
    pub id: String,
    pub title: String,
    pub url: String,
    pub pinned: bool,
    pub favorite: bool,
}

#[cfg(feature = "browser-components")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowserTabs {
    pub tabs: Vec<BrowserTab>,
    pub active_id: Option<String>,
}

/// 来自当前 WebContents 的已提交状态。地址编辑中的文本不进入该结构。
#[cfg(feature = "browser-components")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowserPage {
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

#[cfg(feature = "browser-components")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserAction {
    Back,
    Forward,
    Reload,
    Navigate(String),
    NewTab,
    SelectTab(String),
    CloseTab(String),
    Command(String),
}
