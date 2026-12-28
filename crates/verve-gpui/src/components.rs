//! Electron 的窗口根组件。WebContents 仍独占原来的 DomView，界面变更
//! 不会重建页面、替换 preload 或启动第二个浏览器会话。

#[cfg(test)]
mod tests;
mod view;

use std::rc::Rc;

use gpui::{AsyncApp, Context, Entity, FocusHandle, Window, WindowHandle};
use verve_browser::address_bar::UrlEditor;
use verve_browser::shell::components::{Config, Edit, Editor};
use verve_browser::ui::components::LayoutHost;
use verve_electron::msg::{BrowserAction, BrowserPage, BrowserTabs, WindowEvent, WindowOp};
use verve_webview::DomView;

use crate::report::Reporter;

/// 保持 Shell 的所有页面操作指向同一实体，原窗口的绘制、截图和输入
/// 代码无需感知当前的布局。
pub(crate) struct PageHandle(pub WindowHandle<ChromeRoot>);

impl PageHandle {
    pub fn update<R>(
        &self,
        cx: &mut AsyncApp,
        change: impl FnOnce(&mut DomView, &mut Window, &mut Context<DomView>) -> R,
    ) -> gpui::Result<R> {
        self.0.update(cx, |root, window, cx| {
            root.page.update(cx, |page, cx| change(page, window, cx))
        })
    }

    pub fn attach(&self, reporter: Rc<Reporter>, cx: &mut AsyncApp) -> gpui::Result<()> {
        self.0.update(cx, |root, window, cx| {
            reporter.initial_layout(root.config.as_ref());
            root.reporter = Some(reporter);
            cx.observe_window_activation(window, |root, window, cx| {
                if window.is_window_active() || root.config.is_none() {
                    return;
                }
                // 失焦后可能无法收到鼠标释放。保留草稿，丢弃拖宽预览和菜单。
                root.menu_key = None;
                root.resume_address = false;
                if root.resizing.take().is_some() || root.editor.menu.is_some() {
                    root.editor.dismiss_menu();
                    if !root.editor.editing() && root.layout_focus.is_focused(window) {
                        root.focus_page(window, cx);
                    }
                    root.sync_overlay();
                    cx.notify();
                }
            })
            .detach();
        })
    }

    pub fn apply(&self, op: WindowOp, cx: &mut AsyncApp) {
        let _ = self
            .0
            .update(cx, |root, window, cx| root.apply(op, window, cx));
    }
}

pub(crate) struct ChromeRoot {
    page: Entity<DomView>,
    config: Option<Config>,
    editor: Editor,
    page_info: BrowserPage,
    tabs: BrowserTabs,
    address_focus: FocusHandle,
    address_scroll: gpui::ScrollHandle,
    layout_focus: FocusHandle,
    url_editor: UrlEditor,
    // 布局弹层暂借焦点，原编辑器自身保留文本、光标和选区。
    resume_address: bool,
    resizing: Option<view::Resize>,
    menu_key: Option<String>,
    on_event: Box<dyn Fn(WindowEvent)>,
    reporter: Option<Rc<Reporter>>,
}

impl ChromeRoot {
    pub fn new(
        page: Entity<DomView>,
        mut config: Option<Config>,
        on_event: impl Fn(WindowEvent) + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(layout) = &mut config {
            layout.normalize();
        }
        Self {
            page,
            config,
            editor: Editor::default(),
            page_info: BrowserPage::default(),
            tabs: BrowserTabs::default(),
            address_focus: cx.focus_handle(),
            address_scroll: gpui::ScrollHandle::new(),
            layout_focus: cx.focus_handle(),
            url_editor: UrlEditor::default(),
            resume_address: false,
            resizing: None,
            menu_key: None,
            on_event: Box::new(on_event),
            reporter: None,
        }
    }

    fn send(&self, action: BrowserAction) {
        if self.config.is_some() {
            (self.on_event)(WindowEvent::BrowserAction(action));
        }
    }

    /// 只有用户操作才回传 changed。JS 主进程写入的配置以 Applied 应答，
    /// 两条路径分别处理，避免循环回写或覆盖正在排队的新配置。
    fn commit(&mut self, mut config: Config, cx: &mut Context<Self>) {
        if let Some(current) = self.config.as_ref() {
            config.normalize();
            if current != &config {
                self.config = Some(config.clone());
                self.sync_layout();
                (self.on_event)(WindowEvent::BrowserComponentsChanged(config));
            }
        }
        self.sync_overlay();
        cx.notify();
    }

    fn sync_layout(&self) {
        if let Some(reporter) = &self.reporter {
            reporter.set_layout(self.config.as_ref());
        }
    }

    fn sync_overlay(&self) {
        if let Some(reporter) = &self.reporter {
            reporter.drag.block(
                self.editor.editing() || self.editor.menu.is_some() || self.resizing.is_some(),
            );
        }
    }

    fn focus_page(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(focus) = self.page.read(cx).focus_handle() {
            window.focus(&focus, cx);
        }
    }

    fn apply(&mut self, op: WindowOp, window: &mut Window, cx: &mut Context<Self>) {
        match op {
            WindowOp::SetBrowserComponents(mut config) => {
                if self.editor.editing() && window.is_window_active() {
                    cx.stop_active_drag(window);
                }
                if let Some(layout) = &mut config {
                    layout.normalize();
                } else {
                    // 未挂载期间不接收页面快照。重开时由主进程重发当前页面，
                    // 避免短暂显示上次挂载的地址或标题。
                    self.tabs = BrowserTabs::default();
                    self.page_info = BrowserPage::default();
                }
                self.config = config;
                self.editor = Editor::default();
                self.resizing = None;
                self.menu_key = None;
                self.resume_address = false;
                self.url_editor.reset_to(&self.page_info.url);
                if self.layout_focus.is_focused(window) || self.address_focus.is_focused(window) {
                    self.focus_page(window, cx);
                }
                self.sync_overlay();
                self.sync_layout();
                (self.on_event)(WindowEvent::BrowserComponentsApplied);
            }
            WindowOp::SetBrowserCustomizing(editing) => {
                if self.config.is_none() {
                    return;
                }
                self.resizing = None;
                if self.editor.editing() != editing || self.editor.menu.is_some() {
                    self.edit_layout(if editing { Edit::Start } else { Edit::Cancel }, window, cx);
                }
                self.sync_overlay();
            }
            WindowOp::SetBrowserTabs(tabs) if self.config.is_some() => self.tabs = tabs,
            WindowOp::SetBrowserPage(page) if self.config.is_some() => {
                self.url_editor.sync_from_navigation(&page.url);
                self.page_info = page;
            }
            _ => return,
        }
        cx.notify();
    }
}
