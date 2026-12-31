//! What a window is made with: the address, the viewport, who loads its resources.

use crate::{
    AutoplayPolicy, CookieBackend, FrameClock, Loader, MediaTypeCheck, PermissionBackend,
    RemoteFrameContext, SandboxFlags, StorageBackend,
};

/// What the window is.
pub struct Options {
    /// The page's address: `location`, `document.URL`, what relative links resolve against.
    pub url: String,
    /// `navigator.userAgent`; `None` keeps Verve's own.
    pub user_agent: Option<String>,
    /// `navigator.language`; `None` keeps Verve's own (`en-US`).
    pub language: Option<String>,
    /// The viewport, in CSS pixels: `innerWidth`/`innerHeight`, what `@media` and
    /// `matchMedia` ask of.
    pub viewport: (f32, f32),
    pub device_pixel_ratio: f32,
    /// `prefers-color-scheme: dark`.
    pub dark: bool,
    /// How `requestAnimationFrame` is paced.
    pub frames: FrameClock,
    /// Whether the user agent's own sheet (`div { display: block }`, the headings' sizes…) is in
    /// the cascade.
    pub user_agent_sheet: bool,
    /// Stylesheets of the embedder's, by name, after the user agent's and before the page's.
    pub stylesheets: Vec<(String, String)>,
    /// Where `localStorage` lives between runs; `None` keeps it for this run only.
    pub storage: Option<Box<dyn StorageBackend>>,
    /// `document.title` when the page has no `<title>`.
    pub title: String,
    /// What the page loads its scripts, sheets and images through; `None` loads nothing.
    pub loader: Option<Box<dyn Loader>>,
    /// The custom schemes that are "standard" (`registerSchemesAsPrivileged`): their addresses
    /// have an origin of `scheme://host`, so `location.origin`, `a.origin` and `history`'s
    /// same-origin check take one, where any other custom scheme's origin is opaque (`"null"`).
    pub standard_schemes: Vec<String>,
    /// The custom schemes whose pages are secure contexts (`window.isSecureContext`).
    pub secure_schemes: Vec<String>,
    /// The jar `document.cookie` reads and writes; `None` keeps the page's cookies in the window.
    pub cookies: Option<Box<dyn CookieBackend>>,
    /// Who says whether the page may use a permission (`Notification`, `navigator.permissions`,
    /// `clipboard.readText`); `None` refuses them all.
    pub permissions: Option<Box<dyn PermissionBackend>>,
    /// Whether the workers the page starts have Node (`nodeIntegrationInWorker`): their globals,
    /// `require`, Node's modules and the page's files. A page's workers are new realms, and
    /// what is not stated is not granted: the default is `false`, and only a host that gives its
    /// page Node says otherwise. See `verve::Runtime::set_workers_node`.
    pub workers_node: bool,
    /// 自动播放策略：浏览器端默认允许静音自动播放，Electron 端可配置为 `AllowAll`。
    pub autoplay_policy: AutoplayPolicy,
    /// 同步媒体格式能力查询回调（供 `HTMLMediaElement.canPlayType()` 与 `<source>` 选源使用）。
    pub media_can_play: Option<MediaTypeCheck>,
    /// The origins (`https://example.com`) whose documents a frame shows whatever their
    /// `X-Frame-Options` and `frame-ancestors` say: an app that owns both sides lets its own site
    /// be framed without turning anything else off. Empty in a browser.
    pub framing_allowed: Vec<String>,
    /// Whether the same-origin policy holds between the page's documents. Off (Electron's
    /// `webSecurity: false`), every document of the page reaches into every other, frames of
    /// another origin and opaque ones too, as Blink's universal access lets it;
    /// `X-Frame-Options` and `frame-ancestors` still hold.
    pub web_security: bool,
    /// Host-propagated sandbox restrictions for an out-of-process iframe (or CSP-sandboxed page).
    pub sandbox_flags: SandboxFlags,
    /// Present when this document is hosted as an out-of-process cross-origin `<iframe>` (OOPIF).
    pub remote_frame: Option<RemoteFrameContext>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            url: "about:blank".into(),
            user_agent: None,
            language: None,
            viewport: (1280., 800.),
            device_pixel_ratio: 1.,
            dark: false,
            frames: FrameClock::Timer,
            user_agent_sheet: true,
            stylesheets: Vec::new(),
            storage: None,
            title: String::new(),
            loader: None,
            standard_schemes: Vec::new(),
            secure_schemes: Vec::new(),
            cookies: None,
            permissions: None,
            workers_node: false,
            autoplay_policy: AutoplayPolicy::default(),
            media_can_play: None,
            framing_allowed: Vec::new(),
            web_security: true,
            sandbox_flags: SandboxFlags::NONE,
            remote_frame: None,
        }
    }
}
