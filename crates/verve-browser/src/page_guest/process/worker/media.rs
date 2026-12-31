//! 首次播放时再安装窗口共享纹理回调，普通页面不加载 Media Foundation。

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use verve::Waker;
use verve_dom::NodeId;
use verve_page::media::{
    CanPlay, LiveVideoFrames, MediaBackend, MediaByteSource, MediaCommand, MediaCommandKind,
    MediaTypeCheck, MediaUpdate, VideoFrame, VideoFrameTable, default_media_backend,
};

type OnLiveCallback = Arc<dyn Fn(Arc<LiveVideoFrames>, Option<Waker>) + Send + Sync>;

pub(in crate::page_guest) fn deferred() -> Box<dyn MediaBackend> {
    Box::new(Deferred::new(default_media_backend, None))
}

#[cfg(feature = "media")]
pub(super) fn deferred_with_live(on_live: OnLiveCallback) -> Box<dyn MediaBackend> {
    Box::new(Deferred::new(default_media_backend, Some(on_live)))
}

struct Deferred {
    create: fn() -> Box<dyn MediaBackend>,
    backend: Option<Box<dyn MediaBackend>>,
    check: Arc<OnceLock<MediaTypeCheck>>,
    waker: Option<Waker>,
    on_live: Option<OnLiveCallback>,
    hidden: bool,
}

impl Deferred {
    fn new(create: fn() -> Box<dyn MediaBackend>, on_live: Option<OnLiveCallback>) -> Self {
        Self {
            create,
            backend: None,
            check: Arc::default(),
            waker: None,
            on_live,
            hidden: false,
        }
    }
}

impl MediaBackend for Deferred {
    fn set_waker(&mut self, waker: Option<Waker>) {
        if let Some(backend) = &mut self.backend {
            backend.set_waker(waker);
        } else {
            self.waker = waker;
        }
    }

    fn set_hidden(&mut self, hidden: bool) {
        if let Some(backend) = &mut self.backend {
            backend.set_hidden(hidden);
        } else {
            self.hidden = hidden;
        }
    }

    fn can_play_type(&self, mime: &str) -> CanPlay {
        self.check
            .get_or_init(|| (self.create)().capability_checker())(mime)
    }

    fn capability_checker(&self) -> MediaTypeCheck {
        // DOM 在安装页面时就取走闭包。只有实际查询才需要进程共享的能力探针。
        let check = Arc::clone(&self.check);
        let create = self.create;
        Arc::new(move |mime| check.get_or_init(|| create().capability_checker())(mime))
    }

    fn submit(&mut self, command: MediaCommand, source: Option<MediaByteSource>) {
        if self.backend.is_none() && matches!(command.kind, MediaCommandKind::Dispose) {
            return;
        }
        let backend = self.backend.get_or_insert_with(|| {
            let mut backend = (self.create)();
            self.check.get_or_init(|| backend.capability_checker());
            backend.set_hidden(self.hidden);
            if let (Some(on_live), Some(live)) = (self.on_live.take(), backend.live_video_frames())
            {
                on_live(live, self.waker.clone());
            }
            backend.set_waker(self.waker.take());
            backend
        });
        backend.submit(command, source);
    }

    fn poll_updates(&mut self) -> Vec<(NodeId, u64, MediaUpdate)> {
        self.backend
            .as_mut()
            .map(|b| b.poll_updates())
            .unwrap_or_default()
    }

    fn video_frame(&self, node: NodeId) -> Option<Arc<VideoFrame>> {
        self.backend.as_ref()?.video_frame(node)
    }

    fn snapshot_frames(&self) -> VideoFrameTable {
        self.backend
            .as_ref()
            .map(|b| b.snapshot_frames())
            .unwrap_or_default()
    }

    fn tick(&mut self, now: Instant) -> Option<Duration> {
        self.backend.as_mut()?.tick(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(kind: MediaCommandKind) -> MediaCommand {
        MediaCommand {
            node: 3,
            generation: 1,
            request_id: 9,
            kind,
        }
    }

    #[test]
    fn idle_page_never_loads_media() {
        let mut media = Deferred::new(|| panic!("空闲页不应加载媒体"), None);
        let _check = media.capability_checker();
        media.set_hidden(true);
        media.set_waker(Some(Arc::new(|| {})));
        media.submit(command(MediaCommandKind::Dispose), None);
        assert!(media.poll_updates().is_empty());
        assert!(media.tick(Instant::now()).is_none());
        assert!(media.snapshot_frames().is_empty());
        assert!(media.video_frame(3).is_none());
        assert!(media.backend.is_none());
    }

    #[test]
    fn first_command_transfers_the_current_page_waker() {
        let mut media = Deferred::new(|| Box::new(verve_page::MockMediaBackend::new()), None);
        let waker: Waker = Arc::new(|| {});
        let weak = Arc::downgrade(&waker);
        media.set_waker(Some(waker));
        media.submit(command(MediaCommandKind::Play), None);
        assert!(media.waker.is_none());
        assert!(weak.upgrade().is_some());
        media.set_waker(None);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn unsupported_media_preserves_probe_and_play_error() {
        let mut media = Deferred::new(|| Box::new(verve_page::UnsupportedMedia::new()), None);
        let check = media.capability_checker();
        assert_eq!(check("video/mp4"), CanPlay::No);
        assert!(media.backend.is_none());
        media.submit(command(MediaCommandKind::Play), None);
        assert_eq!(media.can_play_type("video/mp4"), CanPlay::No);
        assert!(matches!(
            media.poll_updates().as_slice(),
            [(3, 1, MediaUpdate::CommandFailed { request_id: 9, .. })]
        ));
        assert!(media.poll_updates().is_empty());
    }
}
