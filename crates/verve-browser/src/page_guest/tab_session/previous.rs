//! 新文档提交之前保留上一份文档。响应最终只是一个要保存的文件时，标签回到原来的页面，
//! 滚动位置、表单和脚本状态都不受影响。

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use verve_page::{LiveVideoFrames, PageInput};

use super::super::job::{Job, Renderer};
use super::super::{PageDownload, TabAction, opening};
use super::{BackgroundFreeze, TabSession};
use crate::downloads::Request;
use crate::history::History;
use crate::timeline::VisitKind;
use crate::url_bar::START_URL;

/// 已从标签上取下、仍在后台存活的文档。
pub(super) struct Previous {
    renderer: Renderer,
    feedback: super::feedback::Feedback,
    /// 隐藏时用的可见性序号。页面会忽略更小的序号，恢复显示必须接着往后数。
    epoch: u64,
    generation: u64,
    history: History,
    visit: VisitKind,
    typed: bool,
    keep_alive: bool,
    auto_download: bool,
    live_videos: Arc<Mutex<Option<Arc<LiveVideoFrames>>>>,
    dark: bool,
}

impl Previous {
    /// 原页面在等待期间仍会产生事件。及时取走，避免收件箱占满后连接被关闭。
    fn drain(&mut self) -> bool {
        match &mut self.renderer {
            Renderer::Local(isolate) => {
                let guard = isolate.lock().unwrap_or_else(|e| e.into_inner());
                drop((guard.take_view(), guard.take_events()));
                true
            }
            #[cfg(feature = "renderer-process")]
            Renderer::Process(process) => process.poll().is_some(),
        }
    }
}

impl TabSession {
    /// 在改写历史之前调用。连续导航时保留最早那份，它才是用户正在看的页面。
    pub(super) fn hold_document(&mut self) {
        if self.previous.is_some() || !self.committed || self.discarded {
            return;
        }
        let Some(renderer) = self.renderer.take() else {
            return;
        };
        self.freeze.reset();
        renderer.send(Job::Visibility {
            visible: false,
            epoch: self.freeze.epoch,
        });
        self.feedback.pause();
        self.previous = Some(Previous {
            renderer,
            feedback: std::mem::take(&mut self.feedback),
            epoch: self.freeze.epoch,
            generation: self.generation,
            history: self.history.clone(),
            visit: self.visit,
            typed: self.typed.get(),
            keep_alive: self.keep_alive,
            auto_download: self.auto_download,
            live_videos: Arc::clone(&self.live_videos),
            dark: self.dark,
        });
    }

    pub(super) fn drain_previous(&mut self) {
        if self
            .previous
            .as_mut()
            .is_some_and(|previous| !previous.drain())
        {
            self.previous = None;
        }
    }

    /// 导航变成了下载。返回标签是否已没有可显示的页面。
    fn leave_navigation(&mut self, actions: &mut Vec<TabAction>) -> bool {
        let previous = self.previous.take();
        let abandoned = previous.is_none();
        self.reset_document();
        self.loading = false;
        if let Some(previous) = previous {
            self.feedback = previous.feedback;
            self.generation = previous.generation;
            self.history = previous.history;
            self.visit = previous.visit;
            self.typed = Cell::new(previous.typed);
            self.keep_alive = previous.keep_alive;
            self.auto_download = previous.auto_download;
            self.live_videos = previous.live_videos;
            self.committed = true;
            // 离开期间窗口可能已改变大小或外观。
            let (width, height, scale) = self.viewport;
            previous.renderer.send(Job::Input(PageInput::Viewport {
                width,
                height,
                scale,
            }));
            // 期间比例跟随的是没有打开成功的地址，这里按原网址重新发送一次。
            #[cfg(feature = "renderer-process")]
            {
                self.zoom = self.cookies.zooms().percent(self.url());
                (previous.renderer).send(Job::Zoom(f32::from(self.zoom) / 100.));
            }
            if previous.dark != self.dark {
                previous
                    .renderer
                    .send(Job::Input(PageInput::ColorScheme { dark: self.dark }));
            }
            self.freeze = BackgroundFreeze {
                epoch: previous.epoch.wrapping_add(1),
                ..Default::default()
            };
            previous.renderer.send(Job::Visibility {
                visible: self.visible,
                epoch: self.freeze.epoch,
            });
            self.renderer = Some(previous.renderer);
        } else {
            self.history.replace(START_URL.to_owned());
            self.spawn_and_load(START_URL.to_owned(), false, Default::default());
        }
        actions.push(TabAction::DocumentChanged(self.generation));
        abandoned
    }

    /// 页面请求保存一个文件，或一次导航的响应只能保存。
    pub(super) fn page_download(&mut self, download: PageDownload, actions: &mut Vec<TabAction>) {
        let PageDownload {
            url,
            filename,
            file,
            source,
            navigation,
        } = download;
        let source = opening::reported(source);
        let known = url::Url::parse(&url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "data" | "blob"));
        let activated = if navigation {
            self.load_activated
        } else {
            source.user_activated
        };
        // 导航变成下载时，沿用这次导航的来源。
        let referrer = if navigation {
            let entry = self.history.current();
            entry.and_then(|entry| entry.referrer.clone())
        } else {
            source.referrer
        };
        let abandoned = navigation && self.leave_navigation(actions);
        if !known {
            return;
        }
        // 每份文档只能自行发起一次下载，其余的要等用户允许。
        let allowed = activated || !std::mem::replace(&mut self.auto_download, true);
        actions.push(TabAction::Download {
            request: Box::new(Request {
                url,
                filename,
                file,
                cookies: self.cookies.clone(),
                page: self.url().to_owned(),
                referrer,
                allowed,
            }),
            abandoned,
        });
    }
}
