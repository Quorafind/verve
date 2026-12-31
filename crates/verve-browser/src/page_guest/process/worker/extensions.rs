//! Renderer-side extension IPC client implementing [`ContentIpcClient`], [`RemoteVfsClient`],
//! [`ExtensionHost`], and [`RemoteDnrClient`] over `ToHost::Extension` / `ToPage::Extension`.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

use serde_json::Value;
use verve_extensions::dnr::{DnrRule, MatchedRuleInfo};
use verve_extensions::{
    ActionState, ContentIpcClient, ContextMenuItem, CookieFilter, CookieRecord, CookieSetDetails,
    CssInjection, DynamicScriptInjection, ExtensionHost, ExtensionId, ExtensionMessage,
    HostRpcReply, MessageSender, PortDescriptor, PortPacket, RemoteDnrClient, RemoteVfsClient,
    RendererToHost, SandboxError, StorageAreaKind, StorageOp, StorageReply, TabCreateProps,
    TabQuery, TabSnapshot, TabUpdateProps, WorkerRpcReply, WorkerToHost, decode_bounded_ipc,
    encode_bounded_ipc,
};

use super::super::wire::{BoundedExtBytes, ToHost};
use super::{invalid, send};

/// Synchronous RPC client forwarding extension content-script and privileged extension-page
/// requests back to the authoritative browser host process.
#[derive(Debug, Default)]
pub(super) struct ExtensionCalls {
    next: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<BoundedExtBytes>>>,
    vfs_extension: Mutex<Option<ExtensionId>>,
    privileged_extension: Mutex<Option<(ExtensionId, String)>>,
}

impl ExtensionCalls {
    /// Pins the single `ExtensionId` allowed for [`RemoteVfsClient`] reads when this subprocess is
    /// hosting an isolated `chrome-extension://<id>/...` page.
    pub(super) fn set_vfs_extension(&self, id: ExtensionId) {
        *self
            .vfs_extension
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(id);
    }

    /// Marks this subprocess as a non-sandboxed `chrome-extension://<id>/...` page so
    /// [`ExtensionHost`] and [`RemoteDnrClient`] proxy directly to the host's authoritative
    /// control plane via `RendererToHost::PrivilegedRpc`.
    pub(super) fn set_privileged_extension(&self, id: ExtensionId, ui_locale: String) {
        *self
            .privileged_extension
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((id, ui_locale));
    }

    pub(super) fn answer(&self, ticket: u64, raw: BoundedExtBytes) -> io::Result<()> {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ticket);
        if let Some(tx) = tx {
            // 取出发送端与投递之间，调用者也可能刚好超时。
            let _ = tx.send(raw);
        } else if ticket == 0 || ticket > self.next.load(Ordering::Relaxed) {
            return Err(invalid("unknown extension response"));
        }
        // 编号在进程内单调分配且不复用。迟到或重复的回复不能中止控制循环。
        Ok(())
    }

    fn call(&self, req: RendererToHost) -> Result<HostRpcReply, String> {
        let bytes = encode_bounded_ipc(&req)?;
        let ticket = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(ticket, tx);
        send(ToHost::Extension(ticket, BoundedExtBytes(bytes)));
        let raw = rx.recv_timeout(Duration::from_secs(10)).map_err(|_| {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&ticket);
            "Extension host IPC timed out.".to_owned()
        })?;
        decode_bounded_ipc(&raw.0)
    }

    fn call_privileged(&self, req: WorkerToHost) -> Result<WorkerRpcReply, String> {
        let Some((id, _)) = self
            .privileged_extension
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Err("Privileged extension RPC is not allowed in this renderer.".to_owned());
        };
        match self.call(RendererToHost::PrivilegedRpc {
            extension_id: id,
            req: Box::new(req),
        })? {
            HostRpcReply::Privileged(reply) => Ok(*reply),
            HostRpcReply::Error(e) => Err(e),
            _ => Err("Unexpected host reply for privileged extension RPC.".to_owned()),
        }
    }
}

impl ContentIpcClient for ExtensionCalls {
    fn send_runtime_message(
        &self,
        extension_id: &ExtensionId,
        target: &ExtensionId,
        _sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        match self.call(RendererToHost::SendMessage {
            extension_id: extension_id.clone(),
            target: target.clone(),
            payload,
        })? {
            HostRpcReply::Message(res) => res,
            HostRpcReply::Error(e) => Err(e),
            _ => Err("Unexpected host reply for sendMessage.".to_owned()),
        }
    }

    fn open_port(
        &self,
        extension_id: &ExtensionId,
        target_tab: Option<u64>,
        descriptor: PortDescriptor,
    ) -> Result<(), String> {
        match self.call(RendererToHost::PortOpen {
            extension_id: extension_id.clone(),
            target_tab,
            descriptor: Box::new(descriptor),
        })? {
            HostRpcReply::Ok => Ok(()),
            HostRpcReply::Error(e) => Err(e),
            _ => Err("Unexpected host reply for openPort.".to_owned()),
        }
    }

    fn post_port_message(
        &self,
        extension_id: &ExtensionId,
        packet: PortPacket,
    ) -> Result<(), String> {
        match self.call(RendererToHost::PortPacket {
            extension_id: extension_id.clone(),
            packet,
        })? {
            HostRpcReply::Ok => Ok(()),
            HostRpcReply::Error(e) => Err(e),
            _ => Err("Unexpected host reply for postPort.".to_owned()),
        }
    }

    fn storage_op(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
    ) -> Result<StorageReply, String> {
        match self.call(RendererToHost::StorageRequest {
            extension_id: extension_id.clone(),
            area,
            op,
        })? {
            HostRpcReply::Storage(res) => res,
            HostRpcReply::Error(e) => Err(e),
            _ => Err("Unexpected host reply for storage.".to_owned()),
        }
    }
}

impl RemoteVfsClient for ExtensionCalls {
    fn read_bytes(&self, rel_path: &str) -> Result<Vec<u8>, SandboxError> {
        let Some(id) = self
            .vfs_extension
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Err(SandboxError::VfsViolation(
                "VFS read not permitted in web renderer.".into(),
            ));
        };
        match self.call(RendererToHost::VfsRead {
            extension_id: id,
            path: rel_path.to_owned(),
        }) {
            Ok(HostRpcReply::Vfs(Ok((_, bytes)))) => Ok(bytes),
            Ok(HostRpcReply::Vfs(Err(e))) | Ok(HostRpcReply::Error(e)) | Err(e) => {
                Err(SandboxError::VfsViolation(e))
            }
            Ok(_) => Err(SandboxError::VfsViolation(
                "Unexpected host reply for VFS read.".into(),
            )),
        }
    }
}

impl RemoteDnrClient for ExtensionCalls {
    fn update_dynamic_rules(
        &self,
        _: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String> {
        expect_ok(self.call_privileged(WorkerToHost::DnrUpdateDynamic {
            remove_ids: remove_ids.to_vec(),
            add_rules,
        })?)
    }

    fn update_session_rules(
        &self,
        _: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String> {
        expect_ok(self.call_privileged(WorkerToHost::DnrUpdateSession {
            remove_ids: remove_ids.to_vec(),
            add_rules,
        })?)
    }

    fn dynamic_rules(&self, _: &ExtensionId) -> Vec<DnrRule> {
        match self.call_privileged(WorkerToHost::DnrGetDynamic) {
            Ok(WorkerRpcReply::DnrRules(r)) => r,
            _ => Vec::new(),
        }
    }

    fn session_rules(&self, _: &ExtensionId) -> Vec<DnrRule> {
        match self.call_privileged(WorkerToHost::DnrGetSession) {
            Ok(WorkerRpcReply::DnrRules(r)) => r,
            _ => Vec::new(),
        }
    }

    fn update_enabled_rulesets(
        &self,
        _: &ExtensionId,
        enable_ids: &[String],
        disable_ids: &[String],
    ) -> Result<(), String> {
        expect_ok(
            self.call_privileged(WorkerToHost::DnrUpdateEnabledRulesets {
                enable_ids: enable_ids.to_vec(),
                disable_ids: disable_ids.to_vec(),
            })?,
        )
    }

    fn enabled_rulesets(&self, _: &ExtensionId) -> Vec<String> {
        match self.call_privileged(WorkerToHost::DnrGetEnabledRulesets) {
            Ok(WorkerRpcReply::Strings(s)) => s,
            _ => Vec::new(),
        }
    }

    fn matched_rules(&self, _: &ExtensionId) -> Vec<MatchedRuleInfo> {
        match self.call_privileged(WorkerToHost::DnrGetMatched) {
            Ok(WorkerRpcReply::MatchedRules(m)) => m,
            _ => Vec::new(),
        }
    }
}

impl ExtensionHost for ExtensionCalls {
    fn query_tabs(&self, query: &TabQuery) -> Vec<TabSnapshot> {
        match self.call_privileged(WorkerToHost::QueryTabs(query.clone())) {
            Ok(WorkerRpcReply::Tabs(t)) => t,
            _ => Vec::new(),
        }
    }

    fn tab_by_id(&self, tab_id: u64) -> Option<TabSnapshot> {
        match self.call_privileged(WorkerToHost::TabById(tab_id)) {
            Ok(WorkerRpcReply::OptTab(t)) => t,
            _ => None,
        }
    }

    fn create_tab(&self, props: TabCreateProps) -> Result<TabSnapshot, String> {
        match self.call_privileged(WorkerToHost::CreateTab(props))? {
            WorkerRpcReply::Tab(t) => Ok(t),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected createTab reply.".to_owned()),
        }
    }

    fn update_tab(&self, tab_id: u64, props: TabUpdateProps) -> Result<TabSnapshot, String> {
        match self.call_privileged(WorkerToHost::UpdateTab { tab_id, props })? {
            WorkerRpcReply::Tab(t) => Ok(t),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected updateTab reply.".to_owned()),
        }
    }

    fn remove_tabs(&self, tab_ids: &[u64]) -> Result<(), String> {
        expect_ok(self.call_privileged(WorkerToHost::RemoveTabs(tab_ids.to_vec()))?)
    }

    fn reload_tab(&self, tab_id: u64, bypass_cache: bool) -> Result<(), String> {
        expect_ok(self.call_privileged(WorkerToHost::ReloadTab {
            tab_id,
            bypass_cache,
        })?)
    }

    fn duplicate_tab(&self, tab_id: u64) -> Result<TabSnapshot, String> {
        match self.call_privileged(WorkerToHost::DuplicateTab(tab_id))? {
            WorkerRpcReply::Tab(t) => Ok(t),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected duplicateTab reply.".to_owned()),
        }
    }

    fn execute_script_in_tab(
        &self,
        tab_id: u64,
        injection: DynamicScriptInjection,
    ) -> Result<Vec<Value>, String> {
        match self.call_privileged(WorkerToHost::ExecuteScript { tab_id, injection })? {
            WorkerRpcReply::ScriptResults(r) => Ok(r),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected executeScript reply.".to_owned()),
        }
    }

    fn insert_css_in_tab(&self, tab_id: u64, injection: CssInjection) -> Result<(), String> {
        expect_ok(self.call_privileged(WorkerToHost::InsertCss { tab_id, injection })?)
    }

    fn remove_css_in_tab(&self, tab_id: u64, _: &ExtensionId, key: &str) -> Result<(), String> {
        expect_ok(self.call_privileged(WorkerToHost::RemoveCss {
            tab_id,
            key: key.to_owned(),
        })?)
    }

    fn send_message_to_tab(&self, tab_id: u64, message: ExtensionMessage) -> Result<Value, String> {
        match self.call_privileged(WorkerToHost::SendTabMessage {
            tab_id,
            sender: message.sender,
            payload: message.payload,
        })? {
            WorkerRpcReply::Json(v) => Ok(v),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected sendTabMessage reply.".to_owned()),
        }
    }

    fn cookies_query(&self, filter: &CookieFilter) -> Result<Vec<CookieRecord>, String> {
        match self.call_privileged(WorkerToHost::CookiesQuery(filter.clone()))? {
            WorkerRpcReply::Cookies(c) => Ok(c),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected cookiesQuery reply.".to_owned()),
        }
    }

    fn cookies_set(&self, details: CookieSetDetails) -> Result<CookieRecord, String> {
        match self.call_privileged(WorkerToHost::CookiesSet(details))? {
            WorkerRpcReply::Cookie(c) => Ok(c),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected cookiesSet reply.".to_owned()),
        }
    }

    fn cookies_remove(&self, url: &str, name: &str) -> Result<Option<(String, String)>, String> {
        match self.call_privileged(WorkerToHost::CookiesRemove {
            url: url.to_owned(),
            name: name.to_owned(),
        })? {
            WorkerRpcReply::OptCookieRemoved(r) => Ok(r),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected cookiesRemove reply.".to_owned()),
        }
    }

    fn on_action_changed(&self, _: &ExtensionId, tab_id: Option<u64>, state: &ActionState) {
        let _ = self.call_privileged(WorkerToHost::ActionChanged {
            tab_id,
            state: state.clone(),
        });
    }

    fn on_context_menus_changed(&self, _: &ExtensionId, items: &[ContextMenuItem]) {
        let _ = self.call_privileged(WorkerToHost::ContextMenusChanged(items.to_vec()));
    }

    fn ui_locale(&self) -> String {
        self.privileged_extension
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or_else(|| "en-US".to_owned(), |(_, loc)| loc.clone())
    }
}

fn expect_ok(reply: WorkerRpcReply) -> Result<(), String> {
    match reply {
        WorkerRpcReply::Ok => Ok(()),
        WorkerRpcReply::Err(e) => Err(e),
        _ => Err("Unexpected privileged extension RPC reply.".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_and_duplicate_replies_do_not_interrupt_live_calls() {
        let calls = ExtensionCalls::default();
        calls.next.store(3, Ordering::Relaxed);
        let (expired, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        let (live, receiver) = mpsc::sync_channel(1);
        calls
            .pending
            .lock()
            .unwrap()
            .extend([(2, expired), (3, live)]);
        let answer = |id| calls.answer(id, BoundedExtBytes(vec![id as u8]));
        answer(1).unwrap(); // already removed on timeout
        answer(2).unwrap(); // receiver dropped before delivery
        answer(3).unwrap();
        answer(3).unwrap();
        assert_eq!(receiver.try_recv().unwrap().0, vec![3]);
        assert!(calls.pending.lock().unwrap().is_empty());
        assert!(answer(0).is_err());
        assert!(answer(4).is_err());
    }
}
