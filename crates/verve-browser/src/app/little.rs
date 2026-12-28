//! Lightweight native windows. A preview has its own view/pump but keeps the
//! originating profile's cookie jar; it never claims the main window's control channel.

mod inbox;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, ClickEvent, Context, KeyDownEvent, Task, TitlebarOptions, Window, WindowBounds,
    WindowControlArea, WindowHandle, WindowOptions, div, px, rgb, size,
};
use verve_webview::GpuiMeasurer;

use super::BrowserWindow;
use crate::cookies::BrowserCookies;
use crate::shell::keys::{KeyInput, LittleShortcut};
use crate::shell::navigation::APP_NAME;
use crate::ui::chrome::{
    NavButtons, TOP_FRAME_HEIGHT, render_canvas_frame, render_window_controls,
};
use crate::ui::icons::{ChromeIcon, render_icon};
use crate::ui::theme::BrowserTheme;
use crate::url_bar::START_URL;
use crate::workspace::Workspace;

pub use inbox::{external_url, forward};

type Handle = WindowHandle<BrowserWindow>;

#[derive(Clone)]
pub(super) struct Source {
    opener: Option<Handle>,
    context: Rc<Workspace>,
}

impl Source {
    fn new(workspace: &Workspace, opener: Option<Handle>) -> Self {
        Self {
            opener,
            context: Rc::new(workspace.for_little()),
        }
    }

    // 编号只在一个工作区内唯一。即使新建的工作区也有 Profile 1，
    // 只有持久身份一致时才允许恢复该账号的页面。
    fn profile_in(&self, workspace: &Workspace) -> Option<u64> {
        let identity = self.context.profiles[0].identity;
        workspace
            .profiles
            .iter()
            .find(|p| p.identity == identity)
            .map(|p| p.id)
    }

    fn space_in(&self, workspace: &Workspace, profile: u64) -> Option<u64> {
        workspace
            .spaces
            .iter()
            .filter(|space| space.profile == profile)
            .max_by_key(|space| space.id == self.context.active)
            .map(|space| space.id)
    }

    pub(super) fn bind(&self, workspace: &mut Workspace, loaded: bool) {
        if !loaded {
            // 空目录或纯内存启动时不能使用第二次随机生成的默认身份。
            workspace.clone_from(&self.context);
            return;
        }
        let profile = self.profile_in(workspace).unwrap_or_else(|| {
            // 冷启动小窗和保留之间，另一个进程可能已创建了同编号的新工作区。
            // 为来源分配空闲编号，已有账号、Boosts、标签和空间绑定都保持不变。
            let mut original = self.context.profiles[0].clone();
            original.id = workspace.next_id();
            let id = original.id;
            workspace.profiles.push(original);
            id
        });
        workspace.active = self.space_in(workspace, profile).unwrap_or_else(|| {
            workspace.create_space(self.context.current().name.clone(), Some(profile))
        });
    }

    fn target(&self, dir: Option<&Path>, cx: &App) -> Option<Handle> {
        if let Some(opener) = self.opener.filter(|w| w.read(cx).is_ok()) {
            return Some(opener);
        }
        cx.windows()
            .into_iter()
            .filter_map(|w| w.downcast::<BrowserWindow>())
            .find(|w| {
                w.read(cx).is_ok_and(|b| {
                    b.little.is_none()
                        && b.data_dir.as_deref() == dir
                        && self.profile_in(&b.workspace).is_some()
                })
            })
    }
}

#[derive(Default)]
pub(super) struct Little {
    /// A cold launch reads its active account from disk or creates a fresh one.
    pub(super) source: Option<Source>,
    opening: bool,
}

enum Open {
    Main,
    Little(Option<Source>),
    Transfer(Source),
}

/// Start the initial window and route platform URL events only after it exists.
pub fn launch(
    mut urls: Vec<String>,
    little: bool,
    data_dir: Option<PathBuf>,
    links: async_channel::Receiver<String>,
    cx: &mut App,
) {
    // macOS 可能在应用完成启动前交付第一条外链，这时无需额外弹出空白主窗。
    let pending = urls.is_empty().then(|| links.try_recv().ok()).flatten();
    let open = if little || pending.is_some() {
        urls.extend(pending);
        Open::Little(None)
    } else {
        Open::Main
    };
    let task = open_window(
        urls,
        open,
        Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system()))),
        BrowserCookies::new(),
        data_dir,
        cx,
    );
    cx.spawn(async move |cx| {
        if task.await.is_none() {
            cx.update(|cx| cx.quit());
            return;
        }
        while let Ok(url) = links.recv().await {
            cx.update(|cx| {
                let target = main_window(cx).or_else(|| {
                    cx.windows()
                        .into_iter()
                        .find_map(|w| w.downcast::<BrowserWindow>())
                });
                if let Some(handle) = target {
                    let _ = handle.update(cx, |browser, window, cx| {
                        browser.open_little(url, window, cx);
                    });
                }
            });
        }
    })
    .detach();
}

fn main_window(cx: &App) -> Option<Handle> {
    cx.windows()
        .into_iter()
        .filter_map(|w| w.downcast::<BrowserWindow>())
        .find(|w| w.read(cx).is_ok_and(|b| b.little.is_none()))
}

fn allow_focus() -> bool {
    !std::env::var_os("VERVE_NO_FOCUS").is_some_and(|v| !v.is_empty() && v != "0")
}

pub(super) fn supports_backdrop(cx: &App) -> bool {
    // X11 只能提供透明窗口，不能保证窗口后的文字被模糊。
    !cx.is_test() && (cfg!(any(windows, target_os = "macos")) || cx.compositor_name() == "Wayland")
}

fn window_options(little: bool, cx: &App) -> WindowOptions {
    let (width, height, min_width, min_height) = if little {
        (720., 620., 480., 320.)
    } else {
        (1280., 820., 900., 560.)
    };
    let display_id = cx.active_display().map(|display| display.id());
    let bounds = Bounds::centered(display_id, size(px(width), px(height)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_background: if !little && supports_backdrop(cx) {
            gpui::WindowBackgroundAppearance::Blurred
        } else {
            gpui::WindowBackgroundAppearance::Opaque
        },
        titlebar: Some(TitlebarOptions {
            title: Some(APP_NAME.into()),
            appears_transparent: true,
            ..TitlebarOptions::default()
        }),
        window_decorations: cfg!(target_os = "linux").then_some(gpui::WindowDecorations::Client),
        window_min_size: Some(size(px(min_width), px(min_height))),
        focus: allow_focus(),
        show: true,
        inactive_frame_interval: None,
        ..WindowOptions::default()
    }
}

fn open_window(
    urls: Vec<String>,
    open: Open,
    measurer: Arc<GpuiMeasurer>,
    cookies: BrowserCookies,
    data_dir: Option<PathBuf>,
    cx: &mut App,
) -> Task<Option<Handle>> {
    let (wake_tx, wake_rx) = async_channel::bounded::<()>(1);
    // 原生页面线程不能唤醒 GPUI 的单线程测试调度器。测试由窗口线程显式 pump。
    let automatic_pump = !cx.is_test();
    let wake_rx = automatic_pump.then_some(wake_rx);
    let options = window_options(matches!(open, Open::Little(_)), cx);
    let task = cx.open_window(options, move |window, cx| {
        cx.new(move |cx| {
            let browser = match open {
                Open::Little(source) => BrowserWindow::new_inner(
                    urls,
                    measurer,
                    cookies,
                    wake_tx,
                    window,
                    cx,
                    Some(Little {
                        source,
                        ..Little::default()
                    }),
                    data_dir,
                ),
                Open::Main => BrowserWindow::with_data_dir(
                    urls, measurer, cookies, wake_tx, window, cx, data_dir,
                ),
                Open::Transfer(source) => BrowserWindow::new_for_transfer(
                    urls, measurer, cookies, wake_tx, window, cx, data_dir, source,
                ),
            };
            if automatic_pump
                && browser.workspace_file.is_some()
                && let Some(dir) = browser.data_dir.as_deref()
            {
                inbox::listen(dir, window, cx);
            }
            browser
        })
    });
    cx.spawn(async move |cx| {
        let handle = match task.await {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("verve-browser: cannot open window: {error}");
                return None;
            }
        };
        let Some(wake_rx) = wake_rx else {
            return Some(handle);
        };
        cx.update(|cx| {
            cx.spawn(async move |cx| {
                while wake_rx.recv().await.is_ok() {
                    if handle.update(cx, BrowserWindow::pump).is_err() {
                        break;
                    }
                }
            })
            .detach();
        });
        Some(handle)
    })
}

impl BrowserWindow {
    fn little_source(&self, window: &Window) -> Source {
        self.little
            .as_ref()
            .and_then(|l| l.source.clone())
            .unwrap_or_else(|| {
                Source::new(
                    &self.workspace,
                    self.little
                        .is_none()
                        .then(|| window.window_handle().downcast::<Self>())
                        .flatten(),
                )
            })
    }

    fn little_data_dir(&self) -> Option<PathBuf> {
        self.data_dir.clone().filter(|_| self.locations.is_some())
    }

    pub(super) fn open_little(&self, url: String, window: &Window, cx: &mut Context<Self>) {
        open_window(
            vec![url],
            Open::Little(Some(self.little_source(window))),
            Arc::clone(&self.gpui_measurer),
            self.cookies.clone(),
            self.little_data_dir(),
            cx,
        )
        .detach();
    }

    pub(super) fn capture_little_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match KeyInput::from(event).little_shortcut(self.little.is_some()) {
            Some(LittleShortcut::Open) => self.open_little(START_URL.to_owned(), window, cx),
            Some(LittleShortcut::Keep) => self.keep_little(window, cx),
            Some(LittleShortcut::Close) => window.remove_window(),
            Some(LittleShortcut::FocusAddress) => self.focus_address_bar(window, cx),
            Some(LittleShortcut::ReloadOrStop) => self.reload_or_stop(window, cx),
            Some(LittleShortcut::Consume) => {}
            None => return false,
        }
        cx.stop_propagation();
        true
    }

    fn keep_little(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.little_source(window);
        let Some(little) = self.little.as_mut().filter(|l| !l.opening) else {
            return;
        };
        let url = if self.url_editor.is_editing() {
            self.workspace
                .search_engine
                .normalize(self.url_editor.text())
        } else {
            self.tabs[self.active].session.borrow().url().to_owned()
        };
        if let Some(target) = source.target(self.data_dir.as_deref(), cx) {
            let opened = target
                .update(cx, |browser, window, cx| {
                    // 切换空间后再保留，绝不将链接无意打开到另一个账号。
                    let Some(profile) = source.profile_in(&browser.workspace) else {
                        return false;
                    };
                    let Some(space) = source.space_in(&browser.workspace, profile) else {
                        return false;
                    };
                    if browser.workspace.active != space {
                        browser.switch_space(space, window, cx);
                    }
                    if browser.active_profile() != profile {
                        return false;
                    }
                    browser.open_tab(url, true, window, cx);
                    if allow_focus() {
                        window.activate_window();
                    }
                    true
                })
                .unwrap_or(false);
            self.finish_transfer(opened, window, cx);
        } else {
            little.opening = true;
            cx.notify();
            let task = open_window(
                vec![url],
                Open::Transfer(source),
                Arc::clone(&self.gpui_measurer),
                self.cookies.clone(),
                self.little_data_dir(),
                cx,
            );
            let origin = window.window_handle().downcast::<Self>();
            cx.spawn(async move |_, cx| {
                let opened = task.await.is_some();
                if let Some(origin) = origin {
                    let _ = origin.update(cx, |browser, window, cx| {
                        browser.finish_transfer(opened, window, cx);
                    });
                }
            })
            .detach();
        }
    }

    fn finish_transfer(&mut self, opened: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(little) = &mut self.little else {
            return;
        };
        little.opening = false;
        // 页面会在目标窗口重新加载。用户输入过内容时保留原窗，避免丢失表单。
        if !opened {
            self.toast(
                "Couldn't open this link in its original profile.".to_owned(),
                cx,
            );
        } else if self.tabs[self.active].session.borrow().has_edited_input() {
            self.toast(
                "Opened in Verve. Your edits are still in this window.".to_owned(),
                cx,
            );
        } else {
            window.remove_window();
        }
    }

    pub(super) fn render_little(
        &self,
        viewport: gpui::Stateful<gpui::Div>,
        nav: NavButtons,
        address: gpui::AnyElement,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let little = self.little.as_ref().expect("rendering a Little window");
        let keep = div()
            .id("little-keep")
            .flex_shrink_0()
            .h(px(27.))
            .px(px(10.))
            .rounded(px(8.))
            .bg(rgb(theme.tab_active))
            .text_color(rgb(theme.accent))
            .text_xs()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme.tab_hover)))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.keep_little(window, cx)))
            .child(render_icon(ChromeIcon::External, 14., theme.accent))
            .child(if little.opening {
                "Opening…"
            } else {
                "Open in Verve"
            });
        let bar = div()
            .id("little-toolbar")
            .w_full()
            .h(px(TOP_FRAME_HEIGHT))
            .px(px(8.))
            .gap(px(4.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                div()
                    .h_full()
                    .w(px(if cfg!(target_os = "macos") { 78. } else { 24. }))
                    .flex_shrink_0()
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(nav.back)
            .child(nav.forward)
            .child(nav.reload)
            .child(address)
            .child(keep)
            .child(render_window_controls(window, theme));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme.chrome))
            .child(bar)
            .child(render_canvas_frame(viewport, false, false, false, theme))
    }
}
