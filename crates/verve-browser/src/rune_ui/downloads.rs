//! 下载列表与 Rune 窗口的连接。状态和文案都在共享层，这里只处理对话框、系统打开和按钮。

use rune::{Color, El, FileDialogOptions, FileDialogResult, Tx, el};
use verve_browser::downloads::{Action, Downloads, Effect, Request};
use verve_browser::shell::commands::{Action as Command, Mode};
use verve_browser::shell::downloads::{self as model, Watch};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::theme::BrowserTheme as Theme;

use super::browser::Browser;
use super::view::button;

pub(super) struct DownloadState {
    pub(super) list: Downloads,
    watch: Watch,
    // 打开文件和显示对话框需要 Tx，等到下一次轮询执行。
    pending: Option<Effect>,
}

impl Default for DownloadState {
    fn default() -> Self {
        let list = Downloads::shared();
        Self {
            watch: Watch::new(&list),
            list,
            pending: None,
        }
    }
}

impl Browser {
    pub(super) fn watch_downloads(&self) {
        self.downloads.list.subscribe(&self.wake);
    }

    /// 退出前停止传输。下次可以续传的文件会保留，其余未完成的文件会删除。
    pub(super) fn close_downloads(&self) {
        self.downloads.list.shut_down();
    }

    pub(super) fn page_download(&mut self, request: Request) {
        self.downloads
            .list
            .start(request, &self.workspace.downloads);
    }

    pub(super) fn poll_downloads(&mut self, tx: &mut Tx) -> bool {
        match self.downloads.pending.take() {
            Some(Effect::Open(path)) => {
                if tx.open_path(path).is_err() {
                    self.toast("This file couldn't be opened.");
                }
            }
            Some(Effect::Reveal(path)) => {
                if tx.reveal_path(path).is_err() {
                    self.toast("The folder couldn't be opened.");
                }
            }
            _ => {}
        }
        let Some(notice) = self.downloads.watch.poll(&self.downloads.list) else {
            return false;
        };
        if let Some(text) = notice {
            self.toast(text);
        }
        if let Some(question) = self.downloads.list.question() {
            let options = FileDialogOptions {
                title: "Save file".into(),
                directory: Some(question.folder),
                file_name: Some(question.name),
                ..Default::default()
            };
            let id = question.id;
            tx.save_file(
                options,
                move |s: &mut Self, answer: FileDialogResult, _: &mut Tx| {
                    let path = answer.unwrap_or_else(|error| {
                        s.toast(error.to_string());
                        None
                    });
                    s.downloads.list.answer(id, path);
                },
            );
        }
        self.refresh_downloads();
        true
    }

    pub(super) fn download_results(
        &self,
        mode: Mode,
        query: &str,
    ) -> (Vec<verve_browser::shell::palette::Row>, Vec<Command>) {
        model::results(&self.downloads.list, &self.workspace.downloads, mode, query)
    }

    pub(super) fn run_download(&mut self, action: Action) {
        match self.downloads.list.perform(action) {
            Effect::Copy(url) => {
                self.pending_clipboard = Some(rune::ClipboardContent::new(url));
                self.toast("Download link copied");
            }
            Effect::Note(text) => self.toast(text),
            Effect::None if action == Action::Folder => {
                match self.workspace.downloads.folder().filter(|p| p.is_dir()) {
                    Some(folder) => self.downloads.pending = Some(Effect::Open(folder)),
                    None => self.toast("The downloads folder doesn't exist yet."),
                }
            }
            Effect::None => {}
            effect => self.downloads.pending = Some(effect),
        }
        (self.wake)();
        if model::stays_open(action) {
            self.prompt(Mode::Downloads);
        }
    }

    /// 有下载时出现在工具区。传输中用底部的细条显示总进度。
    pub(super) fn downloads_button(&self, t: Theme) -> Option<El> {
        let summary = self.downloads.watch.summary()?;
        let label = summary.label();
        let mut tool = button(t, "downloads", "Downloads", Icon::Download, true, |b| {
            b.command(Command::Mode(Mode::Downloads))
        })
        .label(label.clone())
        .help(label);
        if summary.held {
            tool = tool.fill(Color::srgb(t.tab_active));
        }
        if summary.active > 0 {
            const TRACK: f32 = 16.;
            tool = tool.child(
                el().absolute(5., 22.)
                    .size(TRACK, 2.)
                    .radius(1.)
                    .fill(Color::srgb(t.border))
                    .child(
                        el().size(TRACK * summary.progress.unwrap_or(0.), 2.)
                            .radius(1.)
                            .fill(Color::srgb(t.accent)),
                    ),
            );
        }
        Some(tool)
    }
}
