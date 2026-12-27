//! 将共享收件箱收到的链接递交给 GPUI 主窗口。

use std::path::Path;

use gpui::{Context, Window};

use super::BrowserWindow;
use crate::shell::inbox::{Inbox, MAX_LINKS, POLL};
pub use crate::shell::inbox::{external_url, forward};

pub(super) fn listen(dir: &Path, window: &Window, cx: &mut Context<BrowserWindow>) {
    let Some(handle) = window.window_handle().downcast::<BrowserWindow>() else {
        return;
    };
    let Ok(mut inbox) = Inbox::open(dir) else {
        return;
    };
    let (tx, rx) = async_channel::bounded(MAX_LINKS);
    let executor = cx.background_executor().clone();
    let task = cx.background_executor().spawn(async move {
        loop {
            executor.timer(POLL).await;
            let Ok(links) = inbox.drain() else { break };
            for url in links {
                if tx.send(url).await.is_err() {
                    return;
                }
            }
        }
    });
    // 关闭主窗便取消任务并释放锁，小窗留在进程中时也不会继续接收请求。
    cx.on_release(move |_, _| drop(task)).detach();
    cx.spawn(async move |_, cx| {
        while let Ok(url) = rx.recv().await {
            if handle
                .update(cx, |browser, window, cx| {
                    browser.open_little(url, window, cx);
                })
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}
