//! 其他应用中的链接由哪个浏览器打开。设置页显示当前结果，并可请系统改为 Verve。
//!
//! 目前用于 macOS 的应用包。Windows 由安装程序登记，并在系统设置里选择。

use std::sync::{Mutex, PoisonError};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DefaultBrowser {
    /// 当前程序不能成为默认浏览器，设置页不显示这一项。
    #[default]
    Unavailable,
    Verve,
    /// 其他浏览器的名称。系统没有给出时为空。
    Other(String),
}

static KNOWN: Mutex<Option<DefaultBrowser>> = Mutex::new(None);

impl DefaultBrowser {
    /// 设置页每次绘制时使用。只有首次显示时查询系统，之后沿用上次的结果。
    pub fn known() -> Self {
        let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        known.get_or_insert_with(Self::ask).clone()
    }

    /// 切回窗口时调用，用户可能刚在系统设置中改过。没有显示过设置页时什么也不做。
    pub fn refresh() {
        let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        if known.is_some() {
            *known = Some(Self::ask());
        }
    }

    #[cfg(target_os = "macos")]
    fn ask() -> Self {
        use verve_browser_components::default_app;
        if default_app::bundle_id().is_none() {
            return Self::Unavailable;
        }
        match default_app::handler("https://example.com") {
            Some(app) if app.ours => Self::Verve,
            app => Self::Other(app.map(|app| app.name).unwrap_or_default()),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn ask() -> Self {
        Self::Unavailable
    }

    /// 请系统把 Verve 设为默认浏览器。用户作答后重新查询，并调用 `wake` 重绘。
    #[cfg(target_os = "macos")]
    pub fn request(wake: impl Fn() + Send + Sync + 'static) {
        // 系统会一并更换 http 和 https，只询问一次。
        verve_browser_components::default_app::take_over("http", move || {
            Self::refresh();
            wake();
        });
    }

    #[cfg(not(target_os = "macos"))]
    pub fn request(_: impl Fn() + Send + Sync + 'static) {}
}
