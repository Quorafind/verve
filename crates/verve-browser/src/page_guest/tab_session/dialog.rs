//! 网页的 `alert`、`confirm`、`prompt`：页面线程等待宿主回答，切页、关闭或拦截时立刻解除等待。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use verve_dom::{DialogAnswer, DialogKind, DialogRequest};

#[cfg(feature = "renderer-process")]
use super::Renderer;
use super::{TabAction, TabSession};

/// 展示给用户的对话框文字上限，防止网页用极长文本拖慢排版。
const DISPLAY_CHARS: usize = 4096;

/// 哪个标签的哪一次对话框。回答时交给 [`TabSession::answer_dialog`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogCall {
    pub origin: String,
    pub kind: DialogKind,
    pub message: String,
    /// 同一个文档已经弹过对话框，界面应提供不再提示的选项。
    pub repeated: bool,
    tab: u64,
    generation: u64,
    ticket: u64,
}

impl DialogCall {
    pub fn tab_id(&self) -> u64 {
        self.tab
    }

    pub fn belongs_to(&self, session: &TabSession) -> bool {
        self.tab == session.id()
            && self.generation == session.generation()
            && session
                .dialogs
                .pending
                .as_ref()
                .is_some_and(|(id, _)| *id == self.ticket)
    }
}

/// 本进程页面阻塞时递送给宿主的一条对话框请求。
pub(super) struct LocalDialog {
    closed: AtomicBool,
    slot: Mutex<Option<(DialogRequest, mpsc::SyncSender<DialogAnswer>)>>,
    wake: verve::Waker,
}

impl LocalDialog {
    pub(super) fn new(wake: verve::Waker) -> Self {
        Self {
            closed: AtomicBool::new(false),
            slot: Mutex::default(),
            wake,
        }
    }

    /// 在页面线程调用：把请求交给宿主并等待回答。宿主关闭或拦截时立即按取消返回。
    pub(super) fn ask(&self, request: DialogRequest) -> DialogAnswer {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            if self.closed.load(Ordering::Acquire) || slot.is_some() {
                return DialogAnswer::Cancel;
            }
            *slot = Some((request, tx));
        }
        (self.wake)();
        rx.recv().unwrap_or(DialogAnswer::Cancel)
    }

    pub(super) fn take(&self) -> Option<(DialogRequest, mpsc::SyncSender<DialogAnswer>)> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let pending = self
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((_, tx)) = pending {
            let _ = tx.send(DialogAnswer::Cancel);
        }
    }
}

pub(super) enum IncomingDialog {
    Local(DialogRequest, mpsc::SyncSender<DialogAnswer>),
    #[cfg(feature = "renderer-process")]
    Process(u64, DialogRequest),
    #[cfg(feature = "renderer-process")]
    Subframe(verve_dom::FrameToken, u64, DialogRequest),
}

enum Responder {
    Local(mpsc::SyncSender<DialogAnswer>),
    #[cfg(feature = "renderer-process")]
    Process(u64),
    #[cfg(feature = "renderer-process")]
    Subframe(verve_dom::FrameToken, u64),
}

#[derive(Default)]
pub(super) struct DialogState {
    local: Option<Arc<LocalDialog>>,
    pending: Option<(u64, Responder)>,
    next_ticket: u64,
    seen: u32,
    blocked: bool,
}

impl DialogState {
    #[cfg(feature = "renderer-process")]
    pub(super) fn prune_subframe(&mut self, frames: &super::frames::FrameTree) {
        if let Some((_, Responder::Subframe(token, _))) = &self.pending
            && !frames.is_live(*token)
        {
            self.pending = None;
        }
    }

    pub(super) fn attach_local(&mut self, wake: verve::Waker) -> Arc<LocalDialog> {
        let local = Arc::new(LocalDialog::new(wake));
        self.local = Some(Arc::clone(&local));
        local
    }

    pub(super) fn take_local(&self) -> Option<IncomingDialog> {
        self.local
            .as_ref()
            .and_then(|local| local.take())
            .map(|(req, tx)| IncomingDialog::Local(req, tx))
    }

    pub(super) fn reset(&mut self) {
        if let Some(local) = self.local.take() {
            local.close();
        }
        if let Some((_, Responder::Local(tx))) = self.pending.take() {
            let _ = tx.send(DialogAnswer::Cancel);
        }
        self.seen = 0;
        self.blocked = false;
    }
}

impl Drop for DialogState {
    fn drop(&mut self) {
        self.reset();
    }
}

fn clip_chars(mut text: String, ellipsis: bool) -> String {
    if let Some((idx, _)) = text.char_indices().nth(DISPLAY_CHARS) {
        text.truncate(idx);
        if ellipsis {
            text.push('…');
        }
    }
    text
}

fn trusted_origin(origin: &str) -> String {
    if origin == "null" || origin == "file://" {
        return origin.to_owned();
    }
    match url::Url::parse(origin) {
        Ok(url)
            if matches!(url.scheme(), "http" | "https")
                && url.origin().ascii_serialization() == origin =>
        {
            origin.to_owned()
        }
        _ => "null".to_owned(),
    }
}

impl TabSession {
    pub(super) fn receive_dialog(
        &mut self,
        incoming: IncomingDialog,
        actions: &mut Vec<TabAction>,
    ) {
        let (request, responder) = match incoming {
            IncomingDialog::Local(request, tx) => (request, Responder::Local(tx)),
            #[cfg(feature = "renderer-process")]
            IncomingDialog::Process(remote, request) => (request, Responder::Process(remote)),
            #[cfg(feature = "renderer-process")]
            IncomingDialog::Subframe(frame, remote, request) => {
                (request, Responder::Subframe(frame, remote))
            }
        };
        if !self.visible || self.dialogs.blocked || self.dialogs.pending.is_some() {
            self.send_dialog_answer(responder, DialogAnswer::Cancel);
            return;
        }
        let repeated = self.dialogs.seen >= 1;
        self.dialogs.seen = self.dialogs.seen.saturating_add(1);
        self.dialogs.next_ticket += 1;
        let ticket = self.dialogs.next_ticket;
        self.dialogs.pending = Some((ticket, responder));

        let kind = match request.kind {
            DialogKind::Alert => DialogKind::Alert,
            DialogKind::Confirm => DialogKind::Confirm,
            DialogKind::Prompt { default } => DialogKind::Prompt {
                default: clip_chars(default, false),
            },
        };
        actions.push(TabAction::Dialog(DialogCall {
            origin: trusted_origin(&request.origin),
            kind,
            message: clip_chars(request.message, true),
            repeated,
            tab: self.id,
            generation: self.generation(),
            ticket,
        }));
    }

    /// 把用户对对话框的回答送回页面。期间换了文档或不是当前对话框时自动作废。
    pub fn answer_dialog(&mut self, call: &DialogCall, answer: DialogAnswer, block_more: bool) {
        if !call.belongs_to(self) {
            return;
        }
        if block_more {
            self.dialogs.blocked = true;
        }
        if let Some((_, responder)) = self.dialogs.pending.take() {
            self.send_dialog_answer(responder, answer);
        }
    }

    /// 隐藏标签时取消未回答的对话框，避免后台页一直卡在脚本里。
    pub(super) fn cancel_dialog(&mut self) {
        if let Some((_, responder)) = self.dialogs.pending.take() {
            self.send_dialog_answer(responder, DialogAnswer::Cancel);
        }
    }

    fn send_dialog_answer(&self, responder: Responder, answer: DialogAnswer) {
        match responder {
            Responder::Local(tx) => {
                let _ = tx.send(answer);
            }
            #[cfg(feature = "renderer-process")]
            Responder::Process(remote) => {
                if let Some(Renderer::Process(process)) = &self.renderer {
                    process.answer_dialog(remote, answer);
                }
            }
            #[cfg(feature = "renderer-process")]
            Responder::Subframe(frame, remote) => {
                self.frames.borrow().answer_dialog(frame, remote, answer);
            }
        }
    }
}

#[cfg(test)]
#[path = "dialog_tests.rs"]
mod dialog_tests;
