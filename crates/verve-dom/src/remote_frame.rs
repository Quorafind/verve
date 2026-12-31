//! Out-of-process cross-origin `<iframe>` (OOPIF) host bridge types.
//!
//! When a host browser enables Site Isolation (`renderer-process`), cross-origin and
//! opaque-sandboxed network `<iframe>` navigations are delegated to the host via
//! [`RemoteFrameBridge`] instead of fetching or parsing the target document inside the parent
//! renderer process.

use crate::dom::NodeId;
use crate::sandbox::SandboxFlags;

/// Host-assigned opaque identifier for a frame inside a tab's `FrameTree`.
/// `0` always identifies the tab's top-level root frame.
pub type FrameToken = u64;

/// Target of a cross-process `postMessage` sent by a document to another frame in the same tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum RemoteFrameTarget {
    /// Direct child OOPIF identified by its host `<iframe>` element `NodeId` in the sender's DOM.
    Child(NodeId),
    /// Ancestor or remote frame identified by host-assigned [`FrameToken`].
    Frame(FrameToken),
}

/// Sender identity attached to a host-delivered cross-process `postMessage` so `event.source`
/// preserves exact JS `===` identity with `iframe.contentWindow` or `window.parent` / `window.top`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum RemoteFrameSource {
    /// Message came from a direct child OOPIF whose `<iframe>` element is `NodeId`.
    Child(NodeId),
    /// Message came from an ancestor or remote frame with host-assigned [`FrameToken`].
    Frame(FrameToken),
}

/// Parent-to-host request to create or navigate an out-of-process child `<iframe>`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RemoteFrameRequest {
    pub owner_node: NodeId,
    pub url: String,
    pub sandbox: SandboxFlags,
    pub name: String,
    pub referrer_policy: Option<String>,
    pub referrer: Option<String>,
    pub user_activated: bool,
}

/// Host-provided context passed into an out-of-process child `<iframe>` document on startup.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RemoteFrameContext {
    pub frame_id: FrameToken,
    pub parent_frame: FrameToken,
    pub top_frame: FrameToken,
    pub name: String,
    pub sandbox: SandboxFlags,
}

/// Cross-process frame lifecycle and messaging bridge implemented by the renderer worker.
pub trait RemoteFrameBridge: Send + Sync {
    /// Navigates (or creates) an OOPIF owned by `request.owner_node`.
    fn navigate_frame(&self, request: RemoteFrameRequest);
    /// Tears down any OOPIF currently attached to `owner_node` (disconnected or navigated local).
    fn remove_frame(&self, owner_node: NodeId);
    /// Forwards a structured-cloned `postMessage` payload to `target` via the host `FrameTree`.
    fn post_message(
        &self,
        target: RemoteFrameTarget,
        target_origin: Option<String>,
        payload: Vec<u8>,
    );
    /// Requests top-level navigation from inside an OOPIF (re-validated by host sandbox policy).
    fn navigate_top(&self, url: String, user_activated: bool);
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::{LoadRequest, Loader, Options, install};

    struct PanicLoader;
    impl Loader for PanicLoader {
        fn fetch(&self, request: LoadRequest, _done: Box<dyn FnOnce(crate::LoadResult)>) {
            panic!(
                "cross-origin/sandboxed OOPIF must never be fetched in parent renderer: {}",
                request.url
            );
        }
        fn handles(&self, scheme: &str) -> bool {
            matches!(scheme, "http" | "https")
        }
    }

    type PostedMessage = (RemoteFrameTarget, Option<String>, Vec<u8>);

    #[derive(Default)]
    struct MockBridge {
        navigated: Mutex<Vec<RemoteFrameRequest>>,
        removed: Mutex<Vec<NodeId>>,
        messages: Mutex<Vec<PostedMessage>>,
        top_navs: Mutex<Vec<(String, bool)>>,
    }

    impl RemoteFrameBridge for MockBridge {
        fn navigate_frame(&self, request: RemoteFrameRequest) {
            self.navigated.lock().unwrap().push(request);
        }
        fn remove_frame(&self, owner_node: NodeId) {
            self.removed.lock().unwrap().push(owner_node);
        }
        fn post_message(
            &self,
            target: RemoteFrameTarget,
            target_origin: Option<String>,
            payload: Vec<u8>,
        ) {
            self.messages
                .lock()
                .unwrap()
                .push((target, target_origin, payload));
        }
        fn navigate_top(&self, url: String, user_activated: bool) {
            self.top_navs.lock().unwrap().push((url, user_activated));
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "One frame tree tracks delegation and local fetches across sandbox changes"
    )]
    fn cross_origin_and_opaque_sandbox_iframes_delegate_without_local_fetch() {
        const STACK: usize = 16 << 20;
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| {
                verve::set_thread_stack(STACK);
                let mut rt = verve::Runtime::new();
                let doc = install(
                    &mut rt,
                    Options {
                        url: "https://parent.example/page".into(),
                        loader: Some(Box::new(PanicLoader)),
                        ..Default::default()
                    },
                )
                .unwrap();
                let bridge = Arc::new(MockBridge::default());
                doc.set_remote_frame_bridge(Some(bridge.clone()));

                // 1. Cross-origin iframe delegates to host, never hits PanicLoader.
                rt.eval(
                    r#"
                    const f = document.createElement('iframe');
                    f.name = 'bank-widget';
                    f.src = 'https://bank.example/widget';
                    document.body.appendChild(f);
                    globalThis.__f = f;
                    globalThis.__docNull = f.contentDocument === null;
                    globalThis.__cw = f.contentWindow;
                    let threw = false;
                    try { void f.contentWindow.document; } catch (e) { threw = e.name === 'SecurityError'; }
                    globalThis.__secErr = threw;
                    f.contentWindow.postMessage({ hello: 42 }, 'https://bank.example');
                    "#,
                )
                .unwrap();
                rt.run_microtasks();

                assert_eq!(rt.eval("globalThis.__docNull").unwrap().as_boolean(), Some(true));
                assert_eq!(rt.eval("globalThis.__secErr").unwrap().as_boolean(), Some(true));

                let navs = bridge.navigated.lock().unwrap().clone();
                assert_eq!(navs.len(), 1);
                assert_eq!(navs[0].url, "https://bank.example/widget");
                assert_eq!(navs[0].name, "bank-widget");
                let owner_node = navs[0].owner_node;
                assert!(doc.dom().is_remote_iframe(owner_node));

                let msgs = bridge.messages.lock().unwrap().clone();
                assert_eq!(msgs.len(), 1);
                assert_eq!(msgs[0].0, RemoteFrameTarget::Child(owner_node));
                assert_eq!(msgs[0].1.as_deref(), Some("https://bank.example"));

                // Incoming reply from child preserves `event.source === iframe.contentWindow`.
                rt.eval(
                    r#"
                    globalThis.__gotReply = false;
                    window.addEventListener('message', (e) => {
                        globalThis.__gotReply =
                            e.origin === 'https://bank.example' &&
                            e.source === globalThis.__cw &&
                            e.data && e.data.hello === 42;
                    });
                    "#,
                )
                .unwrap();
                let bank_origin = verve::origin::OriginValue::parse("https://bank.example").unwrap();
                doc.dispatch_remote_frame_message(
                    &mut rt,
                    RemoteFrameSource::Child(owner_node),
                    &bank_origin,
                    Some("https://parent.example"),
                    &msgs[0].2,
                );
                assert_eq!(rt.eval("globalThis.__gotReply").unwrap().as_boolean(), Some(true));

                // 2. Same-origin URL inside `<iframe sandbox="allow-scripts">` (opaque) ALSO delegates!
                rt.eval(
                    r#"
                    const s = document.createElement('iframe');
                    s.setAttribute('sandbox', 'allow-scripts');
                    s.src = 'https://parent.example/untrusted';
                    document.body.appendChild(s);
                    "#,
                )
                .unwrap();
                rt.run_microtasks();
                let navs2 = bridge.navigated.lock().unwrap().clone();
                assert_eq!(navs2.len(), 2);
                assert_eq!(navs2[1].url, "https://parent.example/untrusted");
                assert!(navs2[1].sandbox.is_active());
                assert!(navs2[1].sandbox.allows_scripts());
                assert!(!navs2[1].sandbox.allows_same_origin());

                // 3. Removing the cross-origin iframe notifies `remove_frame` and sets `closed`.
                rt.eval("globalThis.__f.remove();").unwrap();
                rt.run_microtasks();
                assert!(bridge.removed.lock().unwrap().contains(&owner_node));
                assert_eq!(
                    rt.eval("globalThis.__cw.closed").unwrap().as_boolean(),
                    Some(true)
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn child_oopif_exposes_cross_origin_parent_top_and_enforces_sandbox() {
        const STACK: usize = 16 << 20;
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| {
                verve::set_thread_stack(STACK);
                let mut rt = verve::Runtime::new();
                let sandbox = SandboxFlags::from_attr("allow-scripts allow-same-origin");
                let doc = install(
                    &mut rt,
                    Options {
                        url: "https://bank.example/widget".into(),
                        remote_frame: Some(RemoteFrameContext {
                            frame_id: 7,
                            parent_frame: 0,
                            top_frame: 0,
                            name: "bank-widget".into(),
                            sandbox,
                        }),
                        ..Default::default()
                    },
                )
                .unwrap();
                let bridge = Arc::new(MockBridge::default());
                doc.set_remote_frame_bridge(Some(bridge.clone()));

                rt.eval(
                    r#"
                    globalThis.__checks = {
                        parentNotSelf: window.parent !== window,
                        topEqParent: window.top === window.parent,
                        frameElNull: window.frameElement === null,
                        nameMatch: window.name === 'bank-widget',
                        parentSecErr: (() => {
                            try { void window.parent.document; return false; }
                            catch (e) { return e.name === 'SecurityError'; }
                        })(),
                        popupBlocked: window.open('https://evil.example') === null,
                    };
                    window.parent.postMessage('ping', 'https://parent.example');
                    window.top.location = 'https://evil.example/phish';
                    "#,
                )
                .unwrap();
                rt.run_microtasks();

                assert_eq!(
                    rt.eval("globalThis.__checks.parentNotSelf && globalThis.__checks.topEqParent && globalThis.__checks.frameElNull && globalThis.__checks.nameMatch && globalThis.__checks.parentSecErr && globalThis.__checks.popupBlocked")
                        .unwrap()
                        .as_boolean(),
                    Some(true)
                );
                // Top navigation blocked because sandbox lacks `allow-top-navigation`.
                assert!(bridge.top_navs.lock().unwrap().is_empty());

                // Parent postMessage routed to frame 0.
                let msgs = bridge.messages.lock().unwrap().clone();
                assert_eq!(msgs.len(), 1);
                assert_eq!(msgs[0].0, RemoteFrameTarget::Frame(0));

                // Incoming message from parent binds `event.source === window.parent`.
                rt.eval(
                    r#"
                    globalThis.__fromParent = false;
                    window.addEventListener('message', (e) => {
                        globalThis.__fromParent = e.source === window.parent && e.data === 'ping';
                    });
                    "#,
                )
                .unwrap();
                let parent_origin =
                    verve::origin::OriginValue::parse("https://parent.example").unwrap();
                doc.dispatch_remote_frame_message(
                    &mut rt,
                    RemoteFrameSource::Frame(0),
                    &parent_origin,
                    Some("https://bank.example"),
                    &msgs[0].2,
                );
                assert_eq!(
                    rt.eval("globalThis.__fromParent").unwrap().as_boolean(),
                    Some(true)
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
