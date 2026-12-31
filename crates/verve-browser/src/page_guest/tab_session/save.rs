//! 由用户在菜单中选择的存储。网络地址直接交给下载列表，页面没有响应时也能开始。

use verve::browser_net::RequestSource;

use super::super::job::Job;
use super::super::{PageDownload, TabEvent, WebPageGuest};
use super::TabSession;
use crate::downloads::{MAX_PAGE_FILE, PageFile, Request};

impl TabSession {
    /// 存储 `url` 的内容，`source` 是菜单所在的链接或图片。
    /// `blob:` 内容要先向页面读取，随后以 `TabAction::Download` 交回。
    pub fn save(&self, url: String, source: &RequestSource) -> Option<Request> {
        if url.starts_with("blob:") {
            if let Some(renderer) = &self.renderer {
                renderer.send(Job::SaveBlob(url));
            }
            return None;
        }
        Some(Request {
            url,
            filename: None,
            file: None,
            cookies: self.cookies.clone(),
            page: self.url().to_owned(),
            referrer: source.referrer.clone(),
            allowed: true,
        })
    }
}

impl WebPageGuest {
    /// 内容已被撤销或过大时仍然报告，由下载列表说明原因。
    pub(in crate::page_guest) fn save_blob(&mut self, url: String) {
        let file = verve::blob::object_url(&url, self.runtime.context())
            .filter(|(bytes, _)| bytes.len() <= MAX_PAGE_FILE)
            .map(|(bytes, mime)| PageFile { mime, bytes });
        self.pending_events
            .push(TabEvent::Download(Box::new(PageDownload {
                url,
                filename: None,
                file,
                source: RequestSource {
                    origin: Some("null".to_owned()),
                    user_activated: true,
                    referrer: None,
                },
                navigation: false,
            })));
    }
}
