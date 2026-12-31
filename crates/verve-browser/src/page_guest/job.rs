//! 页面唯一的命令集。宿主的回调只留在本进程，不传递闭包、指针或系统句柄。
use std::time::Instant;

use verve::isolate::Isolate;
use verve_page::{ContextMenuParams, PageInput};

#[cfg(feature = "renderer-process")]
use super::process::RendererProcess;
use super::{MenuEdit, WebPageGuest, input};

#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub(super) struct Evaluation {
    pub(super) script: String,
    #[cfg_attr(feature = "renderer-process", serde(with = "deadline"))]
    pub(super) deadline: Instant,
}

#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub(super) enum Job {
    Input(PageInput),
    /// 页面缩放比例。只有独立渲染进程支持，在进程入口换算成页面的视口。
    #[cfg(feature = "renderer-process")]
    Zoom(f32),
    LinkPreviews {
        pinned: bool,
        shift: bool,
    },
    Visibility {
        visible: bool,
        epoch: u64,
    },
    ManualFreeze(bool),
    EarlyFreeze,
    Stop,
    ExitFullscreen,
    Edit(Box<ContextMenuParams>, MenuEdit),
    /// 存储页面自己生成的 `blob:` 内容，只有页面能读到它。
    SaveBlob(String),
    Evaluate(Evaluation),
    Find(verve_page::FindRequest),
    /// 结束查找。为真时选中当前匹配。
    FinishFind(bool),
    Flush,
    #[cfg(feature = "renderer-process")]
    PickBoost {
        site: String,
        node: verve_dom::NodeId,
        point: [f32; 2],
    },
    Boost {
        site: String,
        css: String,
        script: Option<String>,
    },
    #[cfg(all(feature = "devtools", feature = "gpui"))]
    ControlClick {
        target: verve_dom::NodeId,
        hitbox: verve_dom::NodeId,
        point: [f32; 2],
        #[cfg_attr(feature = "renderer-process", serde(with = "deadline"))]
        deadline: std::time::Instant,
    },
}

#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub(super) enum Reply {
    Value(Result<String, String>),
    Boost(Result<(), String>),
    #[cfg(feature = "renderer-process")]
    PickBoost(Option<crate::boosts::Picked>),
    #[cfg(all(feature = "devtools", feature = "gpui"))]
    Click(bool),
    Done,
}

pub(super) type Complete = Box<dyn FnOnce(Reply) + Send>;

impl Job {
    pub(super) fn apply(self, guest: &mut WebPageGuest) -> Reply {
        match self {
            Self::Input(input) => guest.apply_input(input),
            #[cfg(feature = "renderer-process")]
            Self::Zoom(_) => {}
            Self::LinkPreviews { pinned, shift } => {
                input::configure_link_previews(&guest.document, pinned, shift)
            }
            Self::Visibility { visible, epoch } => guest.set_tab_visibility(visible, epoch),
            Self::ManualFreeze(frozen) => guest.set_manual_freeze(frozen),
            Self::EarlyFreeze => guest.request_early_freeze(),
            Self::Stop => guest.stopped = true,
            Self::ExitFullscreen => {
                if guest.document.exit_fullscreen(&mut guest.runtime) {
                    guest.publish.needs_publish = true;
                }
            }
            Self::Edit(params, edit) => guest.edit_from_menu(&params, edit),
            Self::SaveBlob(url) => guest.save_blob(url),
            Self::Evaluate(eval) => {
                // 已过期的排队命令不能再产生副作用。已经进入 JS 的任务仍按原有语义执行。
                return Reply::Value(if Instant::now() >= eval.deadline {
                    Err("eval timed out in page queue".into())
                } else {
                    guest.eval_string(&eval.script)
                });
            }
            Self::Find(request) => guest.find(&request),
            Self::FinishFind(select) => guest.finish_find(select),
            Self::Flush => guest.flush_and_trace(),
            #[cfg(feature = "renderer-process")]
            Self::PickBoost { site, node, point } => {
                return Reply::PickBoost(guest.pick_boost(&site, node, point));
            }
            Self::Boost { site, css, script } => {
                return Reply::Boost(guest.apply_boost(&site, &css, script.as_deref()));
            }
            #[cfg(all(feature = "devtools", feature = "gpui"))]
            Self::ControlClick {
                target,
                hitbox,
                point,
                deadline,
            } => {
                return Reply::Click(
                    std::time::Instant::now() < deadline
                        && guest.control_click(target, hitbox, point, deadline),
                );
            }
        }
        Reply::Done
    }
}

// 单调时钟只属于当前进程。把排队和传输时间也计入控制请求的过期判断。
#[cfg(feature = "renderer-process")]
mod deadline {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::time::{Instant, SystemTime};

    pub fn serialize<S: Serializer>(time: &Instant, writer: S) -> Result<S::Ok, S::Error> {
        SystemTime::now()
            .checked_add(time.saturating_duration_since(Instant::now()))
            .ok_or_else(|| serde::ser::Error::custom("invalid deadline"))?
            .serialize(writer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(reader: D) -> Result<Instant, D::Error> {
        let until = SystemTime::deserialize(reader)?;
        let left = until.duration_since(SystemTime::now()).unwrap_or_default();
        Instant::now()
            .checked_add(left)
            .ok_or_else(|| serde::de::Error::custom("invalid deadline"))
    }
}

pub(super) enum Renderer {
    Local(Isolate<WebPageGuest>),
    #[cfg(feature = "renderer-process")]
    Process(RendererProcess),
}

impl Renderer {
    pub(super) fn local(&self) -> Option<&Isolate<WebPageGuest>> {
        match self {
            Self::Local(isolate) => Some(isolate),
            #[cfg(feature = "renderer-process")]
            Self::Process(_) => None,
        }
    }

    pub(super) fn send(&self, job: Job) -> u64 {
        self.submit(job, None)
    }

    pub(super) fn request(&self, job: Job, complete: impl FnOnce(Reply) + Send + 'static) -> u64 {
        self.submit(job, Some(Box::new(complete)))
    }

    fn submit(&self, job: Job, complete: Option<Complete>) -> u64 {
        match self {
            Self::Local(isolate) => {
                if matches!(job, Job::Stop) {
                    isolate.interrupt();
                }
                isolate.send(move |guest, _| {
                    let result = job.apply(guest);
                    if let Some(complete) = complete {
                        complete(result);
                    }
                })
            }
            #[cfg(feature = "renderer-process")]
            Self::Process(process) => process.submit(job, complete),
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        if let Some(page) = self.local() {
            page.retire();
        }
    }
}
