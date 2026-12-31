//! 页内查找的请求与结果。匹配、高亮和滚动都在页面一侧完成，宿主只收到计数。

use verve_page::{FindReport, FindRequest};

use super::{Job, TabSession, WebPageGuest};
use crate::page_guest::TabEvent;

impl TabSession {
    /// 内置页面由窗口直接绘制，没有可查找的文档。
    pub fn can_find(&self) -> bool {
        self.renderer.is_some()
    }

    /// 查找并滚动到当前匹配。结果随后由 [`TabSession::poll`] 取回。
    pub fn find(&mut self, request: FindRequest) {
        if let Some(renderer) = &self.renderer {
            self.find_job = renderer.send(Job::Find(request));
            self.finding = true;
        }
    }

    /// 结束查找，`select` 为真时把当前匹配留作普通选区。
    pub fn finish_find(&mut self, select: bool) {
        self.found = None;
        if std::mem::take(&mut self.finding)
            && let Some(renderer) = &self.renderer
        {
            self.find_job = renderer.send(Job::FinishFind(select));
        }
    }

    /// 取走最近一次查找的作业编号，窗口据此等待对应的画面。没有新作业时为 0。
    pub fn take_find_job(&mut self) -> u64 {
        std::mem::take(&mut self.find_job)
    }

    /// 最近一次结果。尚未返回时为 `None`。
    pub fn found(&self) -> Option<FindReport> {
        self.found
    }

    /// 查找已经结束时，忽略仍在途中的结果。
    pub(super) fn note_found(&mut self, report: FindReport) -> bool {
        self.finding && self.found.replace(report) != Some(report)
    }
}

impl WebPageGuest {
    pub(in crate::page_guest) fn find(&mut self, request: &FindRequest) {
        if self.lifecycle.frozen {
            return;
        }
        self.flush_viewport();
        let report = self
            .find
            .search(&mut self.runtime, &self.document, &mut self.layout, request);
        self.pending_events.push(TabEvent::Found(report));
        // 结果与上次相同时画面不变，仍需回执。
        self.publish.ack_pending = true;
    }

    pub(in crate::page_guest) fn finish_find(&mut self, select: bool) {
        self.find
            .finish(&mut self.runtime, &self.document, &mut self.layout, select);
        self.publish.ack_pending = true;
    }
}
