//! Chrome extension host registration, live tab dispatcher binding, and IPC bridging for one
//! [`TabSession`].

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use verve::isolate::Isolate;
use verve_extensions::{HostToRenderer, RendererReply, TabSnapshot};
use verve_page::PageInput;

use super::super::WebPageGuest;
use super::super::job::{Job, Renderer, Reply};
use super::{TabSession, Viewport};

#[derive(Default)]
pub(super) struct ViewportTail {
    job: u64,
    pub(super) slot: Arc<Mutex<Option<Viewport>>>,
}

impl ViewportTail {
    pub(super) fn enqueue(&mut self, isolate: &Isolate<WebPageGuest>, next: Viewport) {
        // 只覆盖队尾。输入、求值和生命周期作业都必须看到其前面的尺寸。
        let reuse = if let Ok(mut pending) = self.slot.try_lock() {
            if pending.is_none() {
                *pending = Some(next);
                true
            } else if self.job == isolate.last_sent() {
                *pending = Some(next);
                return;
            } else {
                false
            }
        } else {
            false
        };
        // 旧作业尚未取走尺寸或正在消费时，让它独占旧槽，发送线程不等锁。
        if !reuse {
            self.slot = Arc::new(Mutex::new(Some(next)));
        }
        let slot = Arc::clone(&self.slot);
        self.job = isolate.send(move |guest, _| {
            let next = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some((width, height, scale)) = next {
                guest.apply_input(PageInput::Viewport {
                    width,
                    height,
                    scale,
                });
            }
        });
    }
}

impl TabSession {
    /// Registers this tab's live [`Renderer`] dispatcher and push sink with the profile's
    /// [`crate::extensions::BrowserExtensionHost`] immediately on renderer spawn.
    ///
    /// Always registers even when no extensions are installed yet so tabs opened *before* the
    /// user installs their first extension immediately respond to `chrome.tabs.*` /
    /// `chrome.scripting.*` without requiring a reload.
    pub(super) fn register_extension_tab(&self, url: &str) {
        let Some(renderer) = &self.renderer else {
            return;
        };
        let extensions = self.cookies.extensions();
        let snapshot = self.extension_snapshot(url);
        extensions
            .host()
            .upsert_tab(snapshot, Some(renderer.extension_dispatcher()));
        extensions
            .host()
            .register_tab_push_sink(self.id, renderer.extension_push_sink());
    }

    /// Removes this tab's dispatcher and push sink when the tab closes.
    pub(super) fn unregister_extension_tab(&self) {
        self.cookies.extensions().host().remove_tab_entry(self.id);
    }

    pub(super) fn sync_extensions_on_commit(&self, url: &str, redirected: bool) {
        let extensions = self.cookies.extensions();
        let snapshot = self.extension_snapshot(url);
        let dispatch = self.renderer.as_ref().map(Renderer::extension_dispatcher);
        extensions.host().upsert_tab(snapshot.clone(), dispatch);
        if let Some(renderer) = &self.renderer {
            extensions
                .host()
                .register_tab_push_sink(self.id, renderer.extension_push_sink());
        }
        if extensions.is_empty() {
            return;
        }
        extensions.manager().notify_tab_updated(
            &snapshot,
            serde_json::json!({ "url": url, "status": "loading" }),
        );
        // 首跳 URL 的内容脚本包已随 `ToPage::Start` 在解析 HTML 前同步下发；
        // 仅当服务端重定向改变最终提交 URL 时，按宿主验证后的真实 URL 替换白名单并补发脚本包。
        #[cfg(feature = "renderer-process")]
        if redirected && let Some(Renderer::Process(process)) = &self.renderer {
            let verified = process.verified_url();
            let bundles: Vec<_> = url::Url::parse(&verified)
                .ok()
                .map(|parsed| {
                    extensions
                        .content_scripts_for_url(&parsed)
                        .into_iter()
                        .map(|(b, _)| b)
                        .collect()
                })
                .unwrap_or_default();
            // 始终以重定向后的新集合替换（而非追加）白名单，收回旧站点扩展权限。
            process.replace_allowed_extensions(bundles.iter().map(|b| b.extension_id.clone()));
            if !bundles.is_empty()
                && let Ok(payload) = serde_json::to_string(&HostToRenderer::SetContentScripts {
                    tab_id: self.id,
                    url: verified,
                    bundles,
                })
            {
                process.submit(Job::Extension(payload), None);
            }
        }
        #[cfg(not(feature = "renderer-process"))]
        let _ = redirected;
    }

    /// Sends a synchronous [`HostToRenderer`] extension command to the active page renderer and
    /// awaits its [`RendererReply`] (for `chrome.scripting.*` and `chrome.tabs.sendMessage`).
    pub fn send_extension_command(
        &self,
        command: HostToRenderer,
        timeout: Duration,
    ) -> Result<RendererReply, String> {
        let renderer = self
            .renderer
            .as_ref()
            .ok_or_else(|| "Tab has no live renderer.".to_owned())?;
        #[cfg(feature = "renderer-process")]
        if let Renderer::Process(process) = renderer {
            match &command {
                HostToRenderer::SetContentScripts { bundles, .. } => {
                    for b in bundles {
                        process.allow_extension(&b.extension_id);
                    }
                }
                HostToRenderer::ExecuteScript(inj) => {
                    process.allow_extension(&inj.extension_id);
                }
                _ => {}
            }
        }
        let payload = serde_json::to_string(&command).map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::sync_channel(1);
        renderer.request(Job::Extension(payload), move |reply| {
            let parsed = match reply {
                Reply::Extension(text) => {
                    serde_json::from_str(&text).map_err(|e| format!("Invalid extension reply: {e}"))
                }
                _ => Err("Unexpected reply for extension job.".to_owned()),
            };
            let _ = tx.send(parsed);
        });
        rx.recv_timeout(timeout)
            .map_err(|_| "Extension tab command timed out.".to_owned())?
    }

    fn extension_snapshot(&self, url: &str) -> TabSnapshot {
        TabSnapshot {
            id: self.id,
            window_id: 1,
            index: 0,
            active: self.visible,
            pinned: self.pinned,
            discarded: self.discarded,
            status: if self.loading {
                "loading".to_owned()
            } else {
                "complete".to_owned()
            },
            url: Some(url.to_owned()),
            title: Some(self.title().to_owned()),
            width: self.viewport.0 as u32,
            height: self.viewport.1 as u32,
            ..Default::default()
        }
    }
}

impl Drop for TabSession {
    fn drop(&mut self) {
        self.unregister_extension_tab();
        self.cookies.windows().close_window(self.window_id);
    }
}
