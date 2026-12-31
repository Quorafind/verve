//! 文件选择器返回时须仍在原页面。已提交的变更则始终应用到提交它的 Profile。

use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rune::{FileDialogOptions, FileDialogResult, Tx};
use verve_browser::extensions::ExtensionChange;
use verve_browser::locations::{Location, Locations};
use verve_browser::shell::browsing_data::{Source, Task};
use verve_browser::shell::preferences::{Applied, Change, Pick, apply_rules, notes};
use verve_browser::url_bar::InternalPage;

use super::{Browser, Document};

enum Update {
    Rules {
        applied: Applied,
        invalidate: Option<InternalPage>,
        message: &'static str,
    },
    Folders(Box<Locations>),
    Data(&'static str),
    Extension {
        invalidate: bool,
        message: &'static str,
    },
}

type ResultNote = Result<&'static str, String>;

pub(super) struct Pending {
    origin: Document,
    // 选择器和写入串行。worker 为空时等待 Rune 提交选择或取消对话框。
    worker: Option<JoinHandle<Result<Update, String>>>,
}

const POLL: Duration = Duration::from_millis(16);

impl Browser {
    pub(super) fn choose_path(&mut self, doc: &Document, kind: Pick, tx: &mut Tx) {
        self.settings.pending = Some(Pending {
            origin: doc.clone(),
            worker: None,
        });
        let callback = move |s: &mut Self, answer: FileDialogResult, tx: &mut Tx| {
            let Some(pending) = s.settings.pending.take() else {
                return;
            };
            let doc = &pending.origin;
            if !doc.matches(s.current()) || s.workspace.current().profile != doc.profile {
                return;
            }
            match answer {
                Ok(Some(path)) => match kind {
                    Pick::Location(kind) => s.change_location(doc, kind, Some(path), tx),
                    Pick::Downloads => {
                        let outcome = s.workspace.choose_download_folder(&path);
                        s.persist_workspace();
                        s.settings_result(doc, outcome.map_err(Into::into));
                    }
                    Pick::Rules => s.change_rules(doc, Change::Load(path), tx),
                    Pick::UnpackedExtension => {
                        s.change_extension(doc, ExtensionChange::LoadUnpacked(path), tx)
                    }
                    Pick::ExtensionPackage => {
                        s.change_extension(doc, ExtensionChange::LoadPackage(path), tx)
                    }
                },
                Ok(None) => {}
                Err(error) => s.settings_result(doc, Err(error.to_string())),
            }
        };
        let options = FileDialogOptions {
            title: kind.title().into(),
            add_to_recent: false,
            ..Default::default()
        };
        if kind.is_folder() {
            tx.open_folder(options, callback);
        } else {
            tx.open_file(options, callback);
        }
    }

    pub(super) fn change_location(
        &mut self,
        doc: &Document,
        kind: Location,
        path: Option<PathBuf>,
        tx: &mut Tx,
    ) {
        let Some(mut locations) = self
            .locations
            .clone()
            .filter(|_| self.workspace_file.is_some())
        else {
            return;
        };
        self.settings_job(doc, tx, move || {
            locations
                .set(kind, path)
                .map_err(|error| notes::folder_failed(&error))?;
            Ok(Update::Folders(Box::new(locations)))
        });
    }

    pub(super) fn change_rules(&mut self, doc: &Document, change: Change, tx: &mut Tx) {
        let Some(rules) = self.protections.get(&doc.profile).cloned() else {
            return;
        };
        let engine = self.cookies.protection().clone();
        let dir = self
            .workspace_file
            .as_ref()
            .and_then(|_| self.profile_dir(doc.profile));
        self.settings_job(doc, tx, move || {
            let invalidate = change.invalidates();
            let message = change.success_message();
            let applied = apply_rules(change, rules, &engine, dir.as_deref())?;
            Ok(Update::Rules {
                applied,
                invalidate,
                message,
            })
        });
    }

    pub(super) fn change_extension(
        &mut self,
        doc: &Document,
        change: ExtensionChange,
        tx: &mut Tx,
    ) {
        let extensions = self.cookies.extensions().clone();
        let invalidate = matches!(
            change,
            ExtensionChange::LoadUnpacked(_)
                | ExtensionChange::LoadPackage(_)
                | ExtensionChange::Remove(_)
        );
        self.settings_job(doc, tx, move || {
            let message = change.apply(&extensions)?;
            Ok(Update::Extension {
                invalidate,
                message,
            })
        });
    }

    /// 清除数据或切换保存方式。任务只持有自己的状态，关闭设置页也会执行完。
    pub(super) fn run_data_task(&mut self, doc: &Document, task: Task, tx: &mut Tx) {
        let work = task.prepare(
            doc.profile,
            &Source {
                workspace: &self.workspace,
                locations: self.locations.as_ref(),
                timeline: self.timeline.as_ref(),
                cookies: &self.cookies,
            },
        );
        self.settings_job(doc, tx, move || work().map(Update::Data));
    }

    fn settings_job(
        &mut self,
        doc: &Document,
        tx: &mut Tx,
        work: impl FnOnce() -> Result<Update, String> + Send + 'static,
    ) {
        match thread::Builder::new()
            .name("verve-settings".into())
            .spawn(work)
        {
            Ok(worker) => {
                self.settings.pending = Some(Pending {
                    origin: doc.clone(),
                    worker: Some(worker),
                });
                tx.wake_after(POLL);
            }
            Err(error) => self.settings_result(doc, Err(error.to_string())),
        }
    }

    /// 命令栏打开实验页后再滚动。仅在写入任务尚未结束时请求下一次唤醒。
    pub(crate) fn poll_settings(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;
        if let Some((doc, row)) = self.settings.reveal.take()
            && self
                .tabs
                .get(self.active)
                .is_some_and(|tab| doc.matches(tab))
        {
            tx.scroll_into_view(doc.row_key(row));
            changed = true;
        }
        let Some(job) = self
            .settings
            .pending
            .as_ref()
            .and_then(|p| p.worker.as_ref())
        else {
            return changed;
        };
        if !job.is_finished() {
            tx.wake_after(POLL);
            return changed;
        }
        let Some(Pending {
            origin,
            worker: Some(job),
        }) = self.settings.pending.take()
        else {
            return changed;
        };
        let result = job
            .join()
            .unwrap_or_else(|_| Err("Settings task interrupted.".into()))
            .and_then(|update| self.finish_settings(&origin, update));
        self.settings_result(&origin, result);
        true
    }

    fn finish_settings(&mut self, doc: &Document, update: Update) -> ResultNote {
        match update {
            Update::Data(message) => Ok(message),
            Update::Extension {
                invalidate,
                message,
            } => {
                if invalidate {
                    self.settings
                        .invalidate(InternalPage::Extensions, Some(doc.profile));
                }
                Ok(message)
            }
            Update::Folders(locations) => {
                self.locations = Some(*locations);
                self.settings.invalidate(InternalPage::Storage, None);
                Ok(notes::FOLDER_SAVED)
            }
            Update::Rules {
                applied,
                invalidate,
                message,
            } => {
                self.protections.insert(doc.profile, applied.rules);
                if let Some(section) = invalidate {
                    self.settings.invalidate(section, Some(doc.profile));
                }
                applied.error.map_or(Ok(message), Err)
            }
        }
    }

    fn settings_result(&mut self, doc: &Document, result: ResultNote) {
        if self.tabs.iter().any(|tab| doc.matches(tab)) {
            self.settings_page_mut(doc).note = Some(result);
        } else if result.is_err() {
            self.toast(notes::NOT_SAVED);
        }
    }
}
