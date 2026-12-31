//! `WebPageGuest` Chrome extension lifecycle hooks (content scripts at `document_start`,
//! `document_end`, `document_idle`; `chrome-extension://` page APIs; and `HostToRenderer` IPC jobs).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use url::Url;
use verve_extensions::{
    ContentIpcClient, ContentScriptHost, DnrEngine, ExtensionHost, ExtensionId, ExtensionStorage,
    ExtensionVfs, HostToRenderer, I18nCatalog, IpcMessageRouter, IpcStorageClient,
    MAX_EXTENSION_IPC_BYTES, Manifest, MessageSender, RemoteDnrClient, RemoteVfsClient,
    RendererReply, ResourceQuota, RunAt, SandboxContextKind, SandboxPolicy,
};

use super::WebPageGuest;
use crate::extensions::ExtensionPageStart;

/// Out-of-process IPC proxy bundle installed on a renderer subprocess's [`WebPageGuest`].
#[derive(Clone)]
pub(super) struct RemoteExtensionApis {
    pub(super) content: Arc<dyn ContentIpcClient>,
    pub(super) vfs: Arc<dyn RemoteVfsClient>,
    pub(super) host: Arc<dyn ExtensionHost>,
    pub(super) dnr: Arc<dyn RemoteDnrClient>,
}

impl WebPageGuest {
    /// Returns whether `raw_url` targets an extension authorized for this page guest (either
    /// locally installed in-process or pre-authorized by the host via `ExtensionPageStart`).
    pub(super) fn allows_extension_url(&self, raw_url: &str) -> bool {
        if self.extensions.is_enabled_extension_url(raw_url) {
            return true;
        }
        let Some(page) = self
            .preloaded_extensions
            .as_ref()
            .and_then(|p| p.extension_page.as_ref())
        else {
            return false;
        };
        let Ok(parsed) = Url::parse(raw_url) else {
            return false;
        };
        parsed.scheme() == "chrome-extension"
            && parsed
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(page.extension_id.as_str()))
    }

    /// Installs full extension APIs when the committed document is a `chrome-extension://` page,
    /// or schedules matching content scripts (and immediately runs `document_start`) for web pages.
    pub(super) fn prepare_extensions_for_url(&mut self, raw_url: &str) {
        let Ok(parsed) = Url::parse(raw_url) else {
            return;
        };
        if parsed.scheme() == "chrome-extension" {
            if let Some(page) = self
                .preloaded_extensions
                .as_ref()
                .and_then(|p| p.extension_page.clone())
            {
                self.install_remote_extension_page_apis(&page, raw_url);
            } else {
                self.install_extension_page_apis(&parsed);
            }
            return;
        }

        let ipc_client = self
            .remote_ext_apis
            .as_ref()
            .map(|a| Arc::clone(&a.content));
        if let Some(preloaded) = self.preloaded_extensions.take()
            && !preloaded.bundles.is_empty()
        {
            let host = self
                .content_scripts
                .get_or_insert_with(|| ContentScriptHost::new(self.diag_tab_id, raw_url));
            if let Some(client) = ipc_client {
                host.set_ipc_client(client);
            }
            host.reset_for_document(&mut self.runtime, raw_url);
            for bundle in preloaded.bundles {
                let live = self.extensions.manager().context_of(&bundle.extension_id);
                host.schedule_bundle(bundle, live);
            }
            let _ = host.run_stage(&mut self.runtime, RunAt::DocumentStart);
            self.content_scripts_url = Some(raw_url.to_owned());
            self.publish.needs_publish = true;
            return;
        }

        if self.extensions.is_empty() {
            return;
        }
        let matches = self.extensions.content_scripts_for_url(&parsed);
        if matches.is_empty() {
            return;
        }
        let host = self
            .content_scripts
            .get_or_insert_with(|| ContentScriptHost::new(self.diag_tab_id, raw_url));
        if let Some(client) = ipc_client {
            host.set_ipc_client(client);
        }
        host.reset_for_document(&mut self.runtime, raw_url);
        for (bundle, ctx) in matches {
            host.schedule_bundle(bundle, Some(ctx));
        }
        let _ = host.run_stage(&mut self.runtime, RunAt::DocumentStart);
        self.content_scripts_url = Some(raw_url.to_owned());
        self.publish.needs_publish = true;
    }

    /// Runs content scripts scheduled for `stage` (`DocumentEnd` on `DOMContentLoaded`,
    /// `DocumentIdle` on `load`).
    pub(super) fn run_extension_stage(&mut self, stage: RunAt) {
        let Some(host) = self.content_scripts.as_mut() else {
            return;
        };
        let results = host.run_stage(&mut self.runtime, stage);
        if !results.is_empty() {
            self.publish.needs_publish = true;
        }
    }

    /// Executes a JSON-encoded [`HostToRenderer`] extension job on this page guest and returns a
    /// JSON-encoded [`RendererReply`].
    pub(super) fn apply_extension_job(&mut self, payload: &str) -> String {
        if payload.len() > MAX_EXTENSION_IPC_BYTES {
            return encode_reply(RendererReply::Error(
                "Extension IPC command exceeds size limit.".to_owned(),
            ));
        }
        let cmd: HostToRenderer = match serde_json::from_str(payload) {
            Ok(cmd) => cmd,
            Err(e) => {
                return encode_reply(RendererReply::Error(format!(
                    "Invalid extension IPC command: {e}"
                )));
            }
        };
        let reply = self.handle_extension_command(cmd);
        encode_reply(reply)
    }

    /// Executes an already-decoded [`HostToRenderer`] command (used for both synchronous jobs and
    /// host-pushed `ToPage::Extension(0, ...)` notifications).
    pub(super) fn handle_extension_command(&mut self, cmd: HostToRenderer) -> RendererReply {
        let current_url = self.url.clone();
        let tab_id = self.diag_tab_id;
        let ipc_client = self
            .remote_ext_apis
            .as_ref()
            .map(|a| Arc::clone(&a.content));
        match cmd {
            HostToRenderer::SetContentScripts {
                tab_id: tid,
                url,
                bundles,
            } => self.apply_set_content_scripts(tid, url, bundles, ipc_client),
            HostToRenderer::ExecuteScript(injection) => {
                let live = self
                    .extensions
                    .manager()
                    .context_of(&injection.extension_id);
                let host = self
                    .content_scripts
                    .get_or_insert_with(|| ContentScriptHost::new(tab_id, &current_url));
                if let Some(client) = ipc_client {
                    host.set_ipc_client(client);
                }
                let res = host
                    .execute_dynamic(&mut self.runtime, &injection, live)
                    .map_err(|e| e.to_string());
                self.publish.needs_publish = true;
                RendererReply::ScriptResults(res)
            }
            HostToRenderer::InsertCss(css) => {
                let host = self
                    .content_scripts
                    .get_or_insert_with(|| ContentScriptHost::new(tab_id, &current_url));
                host.insert_css(&mut self.runtime, &css);
                self.publish.needs_publish = true;
                RendererReply::Ok
            }
            HostToRenderer::RemoveCss { extension_id, key } => {
                if let Some(host) = self.content_scripts.as_mut() {
                    host.remove_css(&mut self.runtime, &extension_id, &key);
                    self.publish.needs_publish = true;
                }
                RendererReply::Ok
            }
            HostToRenderer::DeliverMessage(msg) => {
                let Some(host) = self.content_scripts.as_ref() else {
                    return RendererReply::MessageReply(Err(
                        "Could not establish connection. Receiving end does not exist.".to_owned(),
                    ));
                };
                let res = host.deliver_message(&mut self.runtime, &msg);
                self.publish.needs_publish = true;
                RendererReply::MessageReply(res)
            }
            HostToRenderer::MessageResponse(reply) => {
                if let Some(host) = self.content_scripts.as_ref() {
                    host.deliver_message_response(&mut self.runtime, &reply);
                }
                RendererReply::Ok
            }
            HostToRenderer::Port(packet) => {
                if let Some(host) = self.content_scripts.as_ref() {
                    host.deliver_port_routed(&mut self.runtime, &packet);
                }
                RendererReply::Ok
            }
            HostToRenderer::StorageChanged(event) => {
                if let Some(host) = self.content_scripts.as_ref() {
                    host.deliver_storage_changed(&mut self.runtime, &event);
                }
                RendererReply::Ok
            }
        }
    }

    fn apply_set_content_scripts(
        &mut self,
        tab_id: u64,
        url: String,
        bundles: Vec<verve_extensions::ContentScriptBundle>,
        ipc_client: Option<Arc<dyn verve_extensions::ContentIpcClient>>,
    ) -> RendererReply {
        if self.content_scripts_url.as_deref() == Some(url.as_str()) {
            return RendererReply::Ok;
        }
        let host = self
            .content_scripts
            .get_or_insert_with(|| ContentScriptHost::new(tab_id, &url));
        if let Some(client) = ipc_client {
            host.set_ipc_client(client);
        }
        host.reset_for_document(&mut self.runtime, &url);
        for bundle in bundles {
            let live = self.extensions.manager().context_of(&bundle.extension_id);
            host.schedule_bundle(bundle, live);
        }
        let _ = host.run_stage(&mut self.runtime, RunAt::DocumentStart);
        let _ = host.run_stage(&mut self.runtime, RunAt::DocumentEnd);
        self.content_scripts_url = Some(url);
        self.publish.needs_publish = true;
        RendererReply::Ok
    }

    fn install_extension_page_apis(&mut self, url: &Url) {
        let Some(host_str) = url.host_str() else {
            return;
        };
        let Ok(id) = ExtensionId::parse(host_str) else {
            return;
        };
        let Some(ctx) = self.extensions.manager().context_of(&id) else {
            return;
        };
        let rel_path = url.path().trim_start_matches('/');
        let is_sandboxed = ctx
            .manifest
            .sandbox_pages
            .iter()
            .any(|p| p.trim_start_matches('/') == rel_path);
        if is_sandboxed {
            return;
        }
        let Ok(page_policy) = ctx
            .policy
            .for_context(SandboxContextKind::ExtensionPage, &ctx.manifest)
        else {
            return;
        };
        if !page_policy.csp.allows_eval() {
            verve_extensions::sandbox::runtime::enforce_csp_no_eval(self.runtime.context());
        }
        let _ = verve_extensions::api::install_chrome_api(self.runtime.context(), ctx);
    }

    fn install_remote_extension_page_apis(&mut self, page: &ExtensionPageStart, raw_url: &str) {
        if page.is_sandboxed {
            return;
        }
        let Some(apis) = self.remote_ext_apis.clone() else {
            return;
        };
        let Ok(manifest_text) = serde_json::to_string(&page.manifest_raw) else {
            return;
        };
        let Ok(manifest) = Manifest::parse(&manifest_text) else {
            return;
        };
        let Ok(policy) = SandboxPolicy::from_manifest(
            page.extension_id.clone(),
            &manifest,
            SandboxContextKind::ExtensionPage,
            ResourceQuota::default(),
        ) else {
            return;
        };
        if !policy.csp.allows_eval() {
            verve_extensions::sandbox::runtime::enforce_csp_no_eval(self.runtime.context());
        }
        let vfs = ExtensionVfs::from_remote(
            page.extension_id.clone(),
            Arc::clone(&apis.vfs),
            policy.quota.max_vfs_file_bytes,
        );
        let port_owners = Arc::new(Mutex::new(HashMap::new()));
        let ctx = Arc::new(verve_extensions::api::bridge::ExtensionContext {
            id: page.extension_id.clone(),
            actions: Arc::new(Mutex::new(
                verve_extensions::api::bridge::ActionStore::from_manifest(&manifest),
            )),
            manifest,
            policy,
            metrics: Arc::default(),
            vfs,
            i18n: Arc::new(I18nCatalog::from_resolved(
                page.extension_id.clone(),
                page.ui_locale.clone(),
                page.i18n_messages.clone(),
            )),
            storage: ExtensionStorage::remote(Arc::new(IpcStorageClient::new(Arc::clone(
                &apis.content,
            )))),
            dnr: DnrEngine::remote(Arc::clone(&apis.dnr)),
            host: Arc::clone(&apis.host),
            router: Arc::new(IpcMessageRouter::new(
                page.extension_id.clone(),
                apis.content,
                port_owners,
            )),
            alarms: Arc::default(),
            context_menus: Arc::default(),
            dynamic_scripts: Arc::default(),
            web_request: Arc::default(),
            sender: MessageSender {
                id: Some(page.extension_id.as_str().to_owned()),
                url: Some(raw_url.to_owned()),
                origin: Some(page.extension_id.origin()),
                ..Default::default()
            },
            is_content_script: false,
            next_port_id: Arc::default(),
        });
        let _ = verve_extensions::api::install_chrome_api(self.runtime.context(), ctx);
    }
}

fn encode_reply(reply: RendererReply) -> String {
    serde_json::to_string(&reply).unwrap_or_else(|_| r#"{"Error":"serialization failed"}"#.into())
}
