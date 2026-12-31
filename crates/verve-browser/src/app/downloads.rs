//! 下载列表与 GPUI 窗口的连接。状态和文案都在共享层，这里只处理对话框、系统打开和按钮。

use std::sync::Arc;

use gpui::{
    ClickEvent, ClipboardItem, Context, ParentElement, Stateful, StatefulInteractiveElement,
    Styled, Window, div, px, relative, rgb,
};

use super::BrowserWindow;
use super::sidebar::control;
use crate::downloads::{Action, Downloads, Effect, Request};
use crate::shell::commands::{Action as Command, Mode};
use crate::shell::downloads::{self as model, Watch};
use crate::ui::icons::{ChromeIcon as Icon, render_icon};
use crate::ui::theme::BrowserTheme;

pub(super) struct DownloadState {
    pub(super) list: Downloads,
    pub(super) watch: Watch,
    // 列表只持有弱引用，窗口关闭后自动停止通知。
    _wake: Arc<dyn Fn() + Send + Sync>,
}

impl DownloadState {
    pub(super) fn new(wake: async_channel::Sender<()>) -> Self {
        // 测试中的窗口互不影响，正式运行时所有窗口共用一份列表。
        let list = if cfg!(test) {
            Downloads::default()
        } else {
            Downloads::shared()
        };
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake.try_send(());
        });
        list.subscribe(&wake);
        Self {
            watch: Watch::new(&list),
            list,
            _wake: wake,
        }
    }
}

impl BrowserWindow {
    /// 开始页面请求的下载。标签只为下载而打开时，返回需要关闭的标签。
    pub(super) fn page_download(
        &mut self,
        index: usize,
        request: Request,
        abandoned: bool,
    ) -> Option<u64> {
        self.downloads
            .list
            .start(request, &self.workspace.downloads);
        (abandoned && self.tabs.len() > 1 && self.tab_in_scope(index)).then(|| self.tabs[index].id)
    }

    /// 刷新按钮、列表和提示，并询问保存位置。
    pub(super) fn pump_downloads(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(notice) = self.downloads.watch.poll(&self.downloads.list) else {
            return false;
        };
        // 主窗口始终负责对话框和提示。小窗只在用户正使用它时接手。
        if self.little.is_none() || window.is_window_active() {
            if let Some(text) = notice {
                self.toast(text, cx);
            }
            if let Some(question) = self.downloads.list.question() {
                let answer = cx.prompt_for_new_path(&question.folder, Some(&question.name));
                let list = self.downloads.list.clone();
                cx.spawn(async move |_, _| {
                    let path = answer.await.ok().and_then(Result::ok).flatten();
                    list.answer(question.id, path);
                })
                .detach();
            }
        }
        if let Some(mode) = self.commands.mode().filter(|mode| mode.is_downloads()) {
            let query = self.palette.read(cx).query().to_owned();
            let (rows, actions) = self.results(mode, &query);
            self.commands.set_choices(actions);
            self.palette.update(cx, |p, cx| p.update_rows(rows, cx));
        }
        true
    }

    pub(super) fn run_download(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.downloads.list.perform(action) {
            Effect::Open(path) => cx.open_with_system(&path),
            Effect::Reveal(path) => cx.reveal_path(&path),
            Effect::Copy(url) => {
                cx.write_to_clipboard(ClipboardItem::new_string(url));
                self.toast("Download link copied", cx);
            }
            Effect::Note(text) => self.toast(text, cx),
            Effect::None if action == Action::Folder => {
                match self.workspace.downloads.folder().filter(|p| p.is_dir()) {
                    Some(folder) => cx.open_with_system(&folder),
                    None => self.toast("The downloads folder doesn't exist yet.", cx),
                }
            }
            Effect::None => {}
        }
        if model::stays_open(action) {
            self.prompt(Mode::Downloads, window, cx);
        }
    }

    /// 有下载时出现在工具区。传输中用底部的细条显示总进度。
    pub(super) fn downloads_button(
        &self,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<gpui::Div>> {
        let summary = self.downloads.watch.summary()?;
        let tint = if summary.held {
            theme.accent
        } else {
            theme.text
        };
        let mut button = control("downloads", summary.label(), theme)
            .relative()
            .child(render_icon(Icon::Download, 15., tint));
        if summary.active > 0 {
            let track = div()
                .absolute()
                .left(px(5.))
                .right(px(5.))
                .bottom(px(2.))
                .h(px(2.))
                .rounded(px(1.))
                .overflow_hidden()
                .bg(rgb(theme.border))
                .child(
                    div()
                        .h_full()
                        .w(relative(summary.progress.unwrap_or(0.)))
                        .bg(rgb(theme.accent)),
                );
            button = button.child(track);
        }
        Some(
            button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.run_action(Command::Mode(Mode::Downloads), "", window, cx);
            })),
        )
    }
}
