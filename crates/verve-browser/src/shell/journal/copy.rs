//! 复制网页截图和元素几何。宿主冻结一帧并写入剪贴板，编码在独立线程完成。
//! 页面一旦变化，结果立即作废，切回原标签也不会再覆盖剪贴板。

use std::sync::mpsc::{Receiver, TryRecvError, channel};

use crate::geometry::Frame;
use crate::timeline::SnapshotFrame;

pub const NOT_READY: &str = "Waiting for the page to render";

/// 开始复制时的页面。任何一项不同都表示用户看到的已经不是那一帧。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageStamp {
    pub tab: u64,
    pub profile: u64,
    pub generation: u64,
    pub viewport: (f32, f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyKind {
    Screenshot,
    Elements,
}

impl CopyKind {
    fn working(self) -> &'static str {
        match self {
            Self::Screenshot => "Capturing page screenshot…",
            Self::Elements => "Collecting page elements…",
        }
    }

    pub fn failed(self) -> &'static str {
        match self {
            Self::Screenshot => "Could not copy page screenshot",
            Self::Elements => "Could not export page elements",
        }
    }
}

/// 可以写入剪贴板的结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Copied {
    Png(Vec<u8>),
    Elements { count: usize, json: String },
}

impl Copied {
    pub fn screenshot(frame: SnapshotFrame) -> Option<Self> {
        frame.render_png().ok().map(Self::Png)
    }

    pub fn elements(frame: &Frame) -> Option<Self> {
        let geometry = frame.geometry();
        let json = serde_json::to_string(&geometry).ok()?;
        Some(Self::Elements {
            count: geometry.elements.len(),
            json,
        })
    }

    /// 写入剪贴板之后的提示。
    pub fn message(&self) -> String {
        match self {
            Self::Png(_) => "Page screenshot copied".to_owned(),
            Self::Elements { count, .. } => format!("Copied geometry for {count} elements"),
        }
    }
}

struct Job {
    kind: CopyKind,
    page: PageStamp,
    result: Receiver<Option<Copied>>,
}

#[derive(Default)]
pub struct Copying(Vec<Job>);

impl Copying {
    pub fn is_idle(&self) -> bool {
        self.0.is_empty()
    }

    /// 同一种复制还没完成时的提示。
    pub fn busy(&self, kind: CopyKind) -> Option<&'static str> {
        self.0
            .iter()
            .any(|job| job.kind == kind)
            .then(|| kind.working())
    }

    /// 在独立线程执行 `work`，完成后调用 `wake` 让窗口来取结果。
    pub fn start(
        &mut self,
        kind: CopyKind,
        page: PageStamp,
        wake: impl FnOnce() + Send + 'static,
        work: impl FnOnce() -> Option<Copied> + Send + 'static,
    ) -> Result<(), &'static str> {
        if let Some(busy) = self.busy(kind) {
            return Err(busy);
        }
        let (send, result) = channel();
        std::thread::Builder::new()
            .name("page-copy".into())
            .spawn(move || {
                let _ = send.send(work());
                wake();
            })
            .map_err(|_| kind.failed())?;
        self.0.push(Job { kind, page, result });
        Ok(())
    }

    /// 取出一条完成或作废的任务。`current` 为当前可以截取的页面，失败时返回提示。
    pub fn poll(&mut self, current: Option<PageStamp>) -> Option<Result<Copied, &'static str>> {
        for index in 0..self.0.len() {
            let job = &self.0[index];
            let done = if current != Some(job.page) {
                Err("Page changed · Copy cancelled")
            } else {
                match job.result.try_recv() {
                    Err(TryRecvError::Empty) => continue,
                    Ok(Some(copied)) => Ok(copied),
                    Ok(None) | Err(TryRecvError::Disconnected) => Err(job.kind.failed()),
                }
            };
            self.0.remove(index);
            return Some(done);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: PageStamp = PageStamp {
        tab: 1,
        profile: 2,
        generation: 3,
        viewport: (800., 600., 2.),
    };

    fn copied() -> Option<Copied> {
        Some(Copied::Elements {
            count: 2,
            json: "{}".into(),
        })
    }

    #[test]
    fn a_result_is_handed_out_once_for_the_page_it_was_taken_from() {
        let mut copying = Copying::default();
        let (wake, woken) = channel();
        let start = |copying: &mut Copying, result: fn() -> Option<Copied>| {
            let wake = wake.clone();
            copying.start(
                CopyKind::Elements,
                PAGE,
                move || {
                    let _ = wake.send(());
                },
                result,
            )
        };
        assert_eq!(start(&mut copying, copied), Ok(()));
        assert_eq!(
            start(&mut copying, copied),
            Err("Collecting page elements…")
        );
        assert_eq!(copying.busy(CopyKind::Screenshot), None);
        woken.recv().expect("finished");
        let done = copying.poll(Some(PAGE)).expect("result").expect("copied");
        assert_eq!(done.message(), "Copied geometry for 2 elements");
        assert!(copying.is_idle() && copying.poll(Some(PAGE)).is_none());

        assert_eq!(start(&mut copying, || None), Ok(()));
        woken.recv().expect("finished");
        assert_eq!(
            copying.poll(Some(PAGE)),
            Some(Err("Could not export page elements"))
        );
    }

    #[test]
    fn leaving_the_page_cancels_at_once_and_returning_does_not_revive_it() {
        let mut copying = Copying::default();
        for other in [
            None,
            Some(PageStamp { tab: 9, ..PAGE }),
            Some(PageStamp {
                generation: 4,
                ..PAGE
            }),
            Some(PageStamp {
                viewport: (700., 600., 2.),
                ..PAGE
            }),
        ] {
            let started = copying.start(CopyKind::Elements, PAGE, || {}, copied);
            assert_eq!(started, Ok(()));
            assert_eq!(
                copying.poll(other),
                Some(Err("Page changed · Copy cancelled"))
            );
            assert_eq!(copying.poll(Some(PAGE)), None);
        }
    }
}
