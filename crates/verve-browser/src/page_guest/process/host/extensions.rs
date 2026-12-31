//! Host-authoritative extension IPC gatekeeper per `(tab_id, generation)` renderer process.
//!
//! Enforces a strict `allowed_extensions` whitelist (replaced on navigation redirects), caps
//! concurrent in-flight RPCs, stamps authoritative `MessageSender` metadata from the host's
//! verified URL, restricts `VfsRead` exclusively to `chrome-extension://<id>/...` page processes,
//! and restricts `PrivilegedRpc` (Tabs/Scripting/Cookies/DNR/Action/Menus) strictly to
//! non-sandboxed `chrome-extension://<id>/...` pages.

use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use url::Url;
use verve_extensions::{
    ApiPermission, ExtensionId, HostRpcReply, MAX_INFLIGHT_EXTENSION_CALLS, MessageSender,
    RendererToHost, TabSnapshot, WorkerToHost, decode_bounded_ipc, dispatch_worker_rpc,
    encode_bounded_ipc,
};

use super::super::wire::BoundedExtBytes;
use crate::extensions::BrowserExtensions;

/// Per-renderer host-side security boundary for incoming `ToHost::Extension` messages.
#[derive(Clone)]
pub(super) struct HostExtensionBridge {
    tab_id: u64,
    frame_id: u64,
    sandbox: verve_dom::SandboxFlags,
    extensions: BrowserExtensions,
    allowed_extensions: Arc<Mutex<HashSet<ExtensionId>>>,
    /// Set for any `chrome-extension://<id>/...` top-level page (including sandboxed pages) so it
    /// can load its own static HTML/CSS/JS files via host VFS.
    vfs_page_id: Option<ExtensionId>,
    /// Set ONLY for non-sandboxed `chrome-extension://<id>/...` pages (`popup.html`, `options.html`,
    /// extension tabs) authorized to invoke full privileged Host/DNR RPCs.
    privileged_page_id: Option<ExtensionId>,
    inflight: Arc<AtomicUsize>,
}

struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl HostExtensionBridge {
    /// Builds the bridge for one top-level `(tab_id, generation)` renderer process.
    #[cfg(test)]
    pub(super) fn prepare_start(
        tab_id: u64,
        initial_url: &str,
        extensions: BrowserExtensions,
        allowed_extensions: Arc<Mutex<HashSet<ExtensionId>>>,
    ) -> (Self, BoundedExtBytes) {
        Self::prepare_start_for_frame(
            tab_id,
            0,
            initial_url,
            verve_dom::SandboxFlags::NONE,
            extensions,
            allowed_extensions,
        )
    }

    /// Builds the bridge for one `(tab_id, frame_id, generation)` renderer process, enforcing
    /// subframe `all_frames` filtering, opaque sandbox restrictions, and zero privileged access for
    /// cross-origin `<iframe>` processes.
    pub(super) fn prepare_start_for_frame(
        tab_id: u64,
        frame_id: u64,
        initial_url: &str,
        sandbox: verve_dom::SandboxFlags,
        extensions: BrowserExtensions,
        allowed_extensions: Arc<Mutex<HashSet<ExtensionId>>>,
    ) -> (Self, BoundedExtBytes) {
        let is_subframe = frame_id != 0;
        let initial = extensions.initial_for_frame(initial_url, is_subframe, sandbox);
        let privileged_page_id = initial
            .extension_page
            .as_ref()
            .filter(|p| !p.is_sandboxed && !is_subframe)
            .map(|p| p.extension_id.clone());
        let vfs_page_id = initial
            .extension_page
            .as_ref()
            .filter(|_| !is_subframe)
            .map(|p| p.extension_id.clone());
        {
            let mut guard = allowed_extensions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.clear();
            for bundle in &initial.bundles {
                guard.insert(bundle.extension_id.clone());
            }
            if let Some(ref id) = privileged_page_id {
                guard.insert(id.clone());
            }
        }
        let encoded = if initial.bundles.is_empty()
            && initial.extension_page.is_none()
            && !initial.has_active_dnr
        {
            BoundedExtBytes::default()
        } else {
            BoundedExtBytes(encode_bounded_ipc(&initial).unwrap_or_default())
        };
        let bridge = Self {
            tab_id,
            frame_id,
            sandbox,
            extensions,
            allowed_extensions,
            vfs_page_id,
            privileged_page_id,
            inflight: Arc::new(AtomicUsize::new(0)),
        };
        (bridge, encoded)
    }

    /// Replaces `allowed_extensions` after a validated server-side redirect commits a new URL,
    /// revoking any pre-redirect extensions that do not match the post-redirect document.
    pub(super) fn replace_allowed_for_url(&self, committed_url: &str) {
        let is_subframe = self.frame_id != 0;
        let mut next = HashSet::new();
        if let Ok(parsed) = Url::parse(committed_url) {
            if parsed.scheme() == "chrome-extension" {
                if !is_subframe
                    && let Some(ref id) = self.privileged_page_id
                    && parsed
                        .host_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case(id.as_str()))
                {
                    next.insert(id.clone());
                }
            } else if !is_subframe || self.sandbox.allows_same_origin() {
                for (bundle, _) in self
                    .extensions
                    .content_scripts_for_frame(&parsed, is_subframe)
                {
                    next.insert(bundle.extension_id);
                }
            }
        }
        *self
            .allowed_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next;
    }

    /// Validates and dispatches one incoming `ToHost::Extension(ticket, raw)` packet without
    /// blocking the `Inbox::read` loop.
    pub(super) fn receive(
        &self,
        committed_url: &str,
        ticket: u64,
        raw: BoundedExtBytes,
        reply_sink: impl FnOnce(BoundedExtBytes) + Send + 'static,
    ) -> io::Result<()> {
        let req: RendererToHost = decode_bounded_ipc(&raw.0)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let current = self.inflight.fetch_add(1, Ordering::AcqRel);
        if current >= MAX_INFLIGHT_EXTENSION_CALLS {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
            if ticket != 0 {
                let err = encode_bounded_ipc(&HostRpcReply::Error(
                    "Too many concurrent extension RPCs.".to_owned(),
                ))
                .unwrap_or_default();
                reply_sink(BoundedExtBytes(err));
            }
            return Ok(());
        }
        let guard = InflightGuard(Arc::clone(&self.inflight));
        let bridge = self.clone();
        let url = committed_url.to_owned();
        let _ = thread::Builder::new()
            .name(format!("tab-{}-ext-rpc", self.tab_id))
            .stack_size(1024 * 1024)
            .spawn(move || {
                let _guard = guard;
                let reply = bridge.execute(&url, req);
                if ticket != 0
                    && let Ok(bytes) = encode_bounded_ipc(&reply)
                {
                    reply_sink(BoundedExtBytes(bytes));
                }
            });
        Ok(())
    }

    /// Executes one validated [`RendererToHost`] RPC synchronously.
    pub(crate) fn execute(&self, committed_url: &str, req: RendererToHost) -> HostRpcReply {
        match req {
            RendererToHost::MessageResponse(_) => HostRpcReply::Ok,
            RendererToHost::VfsRead { extension_id, path } => {
                self.execute_vfs_read(&extension_id, &path)
            }
            RendererToHost::PrivilegedRpc { extension_id, req } => {
                self.execute_privileged_rpc(&extension_id, *req)
            }
            other => self.execute_content_rpc(committed_url, other),
        }
    }

    fn execute_content_rpc(&self, committed_url: &str, req: RendererToHost) -> HostRpcReply {
        let ext_id = match &req {
            RendererToHost::SendMessage { extension_id, .. }
            | RendererToHost::PortOpen { extension_id, .. }
            | RendererToHost::PortPacket { extension_id, .. }
            | RendererToHost::StorageRequest { extension_id, .. } => extension_id.clone(),
            _ => return HostRpcReply::Ok,
        };
        let allowed = self
            .allowed_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&ext_id);
        if !allowed {
            return HostRpcReply::Error(format!(
                "Renderer is not authorized to issue IPC for extension '{ext_id}'."
            ));
        }
        let mgr = self.extensions.manager();
        let Some(ctx) = mgr.context_of(&ext_id) else {
            return HostRpcReply::Error(format!("Extension '{ext_id}' is not enabled."));
        };
        let sender = self.authoritative_sender(&ext_id, committed_url);
        let is_content_script = self.privileged_page_id.as_ref() != Some(&ext_id);

        match req {
            RendererToHost::SendMessage {
                target, payload, ..
            } => HostRpcReply::Message(mgr.route_runtime_message(&target, sender, payload)),
            RendererToHost::PortOpen { mut descriptor, .. } => {
                descriptor.extension_id = ext_id.clone();
                descriptor.sender = sender;
                match mgr.open_port_from_tab(self.tab_id, &ext_id, *descriptor) {
                    Ok(()) => HostRpcReply::Ok,
                    Err(e) => HostRpcReply::Error(e),
                }
            }
            RendererToHost::PortPacket { packet, .. } => {
                match mgr.route_port_packet_from_tab(self.tab_id, &ext_id, packet) {
                    Ok(()) => HostRpcReply::Ok,
                    Err(e) => HostRpcReply::Error(e),
                }
            }
            RendererToHost::StorageRequest { area, op, .. } => {
                if let Err(err) = ctx.require_api(ApiPermission::Storage) {
                    return HostRpcReply::Storage(Err(err));
                }
                let unlimited = ctx
                    .policy
                    .capabilities
                    .has_api(&ApiPermission::UnlimitedStorage);
                HostRpcReply::Storage(mgr.storage().execute_op(
                    &ext_id,
                    area,
                    op,
                    unlimited,
                    is_content_script,
                ))
            }
            _ => HostRpcReply::Ok,
        }
    }

    fn execute_vfs_read(&self, ext_id: &ExtensionId, path: &str) -> HostRpcReply {
        if self.vfs_page_id.as_ref() != Some(ext_id) {
            return HostRpcReply::Vfs(Err(
                "Unauthorized extension VFS access from non-extension renderer.".to_owned(),
            ));
        }
        let mgr = self.extensions.manager();
        let Some(ctx) = mgr.context_of(ext_id) else {
            return HostRpcReply::Vfs(Err("Extension is not enabled.".to_owned()));
        };
        match ctx.vfs.read_bytes(path) {
            Ok(bytes) => {
                let mime = verve_browser_components::mime::of_path(std::path::Path::new(path));
                HostRpcReply::Vfs(Ok((mime.to_owned(), bytes)))
            }
            Err(err) => HostRpcReply::Vfs(Err(err.to_string())),
        }
    }

    fn execute_privileged_rpc(&self, ext_id: &ExtensionId, req: WorkerToHost) -> HostRpcReply {
        if self.privileged_page_id.as_ref() != Some(ext_id) {
            return HostRpcReply::Error(
                "Unauthorized privileged extension RPC from untrusted renderer.".to_owned(),
            );
        }
        let mgr = self.extensions.manager();
        let Some(ctx) = mgr.context_of(ext_id) else {
            return HostRpcReply::Error(format!("Extension '{ext_id}' is not enabled."));
        };
        HostRpcReply::Privileged(Box::new(dispatch_worker_rpc(&ctx, req)))
    }

    fn authoritative_sender(&self, ext_id: &ExtensionId, committed_url: &str) -> MessageSender {
        let origin = if !self.sandbox.allows_same_origin() {
            Some("null".to_owned())
        } else {
            Url::parse(committed_url).ok().map(|u| {
                if u.scheme() == "chrome-extension"
                    && let Some(host) = u.host_str()
                {
                    format!("chrome-extension://{}", host.to_ascii_lowercase())
                } else {
                    u.origin().ascii_serialization()
                }
            })
        };
        MessageSender {
            id: Some(ext_id.as_str().to_owned()),
            tab: Some(TabSnapshot {
                id: self.tab_id,
                url: Some(committed_url.to_owned()),
                status: "complete".to_owned(),
                ..Default::default()
            }),
            frame_id: Some(u32::try_from(self.frame_id).unwrap_or(u32::MAX)),
            document_id: Some(format!("doc-{}-{}", self.tab_id, self.frame_id)),
            url: Some(committed_url.to_owned()),
            origin,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use verve_extensions::{StorageAreaKind, StorageOp, TabQuery, WorkerRpcReply};

    fn install_test_extension() -> (BrowserExtensions, ExtensionId) {
        let extensions = BrowserExtensions::new();
        let files = BTreeMap::from([
            (
                "manifest.json".into(),
                br#"{
                    "manifest_version": 3,
                    "name": "Target Ext",
                    "version": "1.0.0",
                    "permissions": ["storage", "tabs", "declarativeNetRequest"],
                    "background": { "service_worker": "sw.js" },
                    "content_scripts": [{
                        "matches": ["https://site-a.test/*"],
                        "js": ["cs.js"]
                    }],
                    "sandbox": { "pages": ["sandboxed.html"] }
                }"#
                .to_vec(),
            ),
            ("cs.js".into(), b"1".to_vec()),
            ("popup.html".into(), b"<h1>Popup</h1>".to_vec()),
            ("sandboxed.html".into(), b"<h1>Sandboxed</h1>".to_vec()),
            (
                "sw.js".into(),
                br#"
                chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
                    sendResponse({ url: sender.url, tabId: sender.tab && sender.tab.id });
                });
                "#
                .to_vec(),
            ),
        ]);
        let id = extensions
            .manager()
            .install_in_memory(None, files)
            .unwrap()
            .id;

        (extensions, id)
    }

    #[test]
    fn host_whitelist_blocks_forged_ipc_replaces_on_redirect_and_gates_privileged_rpc() {
        let (extensions, id) = install_test_extension();
        check_web_page_permissions(&extensions, &id);
        check_extension_page_permissions(extensions, id);
    }

    fn check_web_page_permissions(extensions: &BrowserExtensions, id: &ExtensionId) {
        // 1. Web page on site-a.test gets allowed initially, loses authorization after redirect to
        // site-b.test, and is ALWAYS denied VfsRead and PrivilegedRpc.
        let allowed = Arc::new(Mutex::new(HashSet::new()));
        let (web_bridge, _) = HostExtensionBridge::prepare_start(
            42,
            "https://site-a.test/start",
            extensions.clone(),
            Arc::clone(&allowed),
        );
        assert!(allowed.lock().unwrap().contains(id));
        assert!(matches!(
            web_bridge.execute(
                "https://site-a.test/start",
                RendererToHost::PrivilegedRpc {
                    extension_id: id.clone(),
                    req: Box::new(WorkerToHost::QueryTabs(TabQuery::default())),
                }
            ),
            HostRpcReply::Error(_)
        ));
        assert!(matches!(
            web_bridge.execute(
                "https://site-a.test/start",
                RendererToHost::VfsRead {
                    extension_id: id.clone(),
                    path: "sw.js".into(),
                }
            ),
            HostRpcReply::Vfs(Err(_))
        ));

        // Redirect to site-b.test revokes site-a.test extension authorization!
        web_bridge.replace_allowed_for_url("https://site-b.test/final");
        assert!(!allowed.lock().unwrap().contains(id));
        assert!(matches!(
            web_bridge.execute(
                "https://site-b.test/final",
                RendererToHost::StorageRequest {
                    extension_id: id.clone(),
                    area: StorageAreaKind::Local,
                    op: StorageOp::Get(None),
                }
            ),
            HostRpcReply::Error(_)
        ));
    }

    fn check_extension_page_permissions(extensions: BrowserExtensions, id: ExtensionId) {
        // 2. Sandboxed extension page can load VFS HTML, but is DENIED PrivilegedRpc!
        let (sb_bridge, _) = HostExtensionBridge::prepare_start(
            43,
            &id.url_for("sandboxed.html"),
            extensions.clone(),
            Arc::default(),
        );
        assert!(matches!(
            sb_bridge.execute(
                &id.url_for("sandboxed.html"),
                RendererToHost::VfsRead {
                    extension_id: id.clone(),
                    path: "sandboxed.html".into(),
                }
            ),
            HostRpcReply::Vfs(Ok(_))
        ));
        assert!(matches!(
            sb_bridge.execute(
                &id.url_for("sandboxed.html"),
                RendererToHost::PrivilegedRpc {
                    extension_id: id.clone(),
                    req: Box::new(WorkerToHost::QueryTabs(TabQuery::default())),
                }
            ),
            HostRpcReply::Error(_)
        ));

        // 3. Non-sandboxed popup.html gets full PrivilegedRpc against host control plane!
        let (popup_bridge, _) = HostExtensionBridge::prepare_start(
            44,
            &id.url_for("popup.html"),
            extensions,
            Arc::default(),
        );
        let reply = popup_bridge.execute(
            &id.url_for("popup.html"),
            RendererToHost::PrivilegedRpc {
                extension_id: id.clone(),
                req: Box::new(WorkerToHost::QueryTabs(TabQuery::default())),
            },
        );
        assert!(matches!(
            reply,
            HostRpcReply::Privileged(box_reply) if matches!(*box_reply, WorkerRpcReply::Tabs(_))
        ));
        let msg = popup_bridge.execute(
            &id.url_for("popup.html"),
            RendererToHost::SendMessage {
                extension_id: id.clone(),
                target: id.clone(),
                payload: json!({ "ping": 1 }),
            },
        );
        match msg {
            HostRpcReply::Message(Ok(val)) => {
                assert_eq!(val["url"], json!(id.url_for("popup.html")));
                assert_eq!(val["tabId"], json!(44));
            }
            other => panic!("unexpected popup message reply: {other:?}"),
        }
    }
}
