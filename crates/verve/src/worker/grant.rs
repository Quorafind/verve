use super::{Context, Grant, Runtime, shared};

/// What the page grants the workers it starts, as its embedder set it.
pub(super) fn grant_of(context: &Context) -> Grant {
    let state = shared(context);
    let network = state.network.borrow();
    // The network is what the embedder granted workers; the disk and workers are the page's
    // own, so a worker is no way around them — and a worker without Node has no disk at all,
    // whatever the page's realm keeps for its preload.
    let node = state.bindings.process.is_some() && state.workers_node.get();
    let disk = |access: &crate::FsAccess| {
        if node {
            access.clone()
        } else {
            crate::FsAccess::Only(Vec::new())
        }
    };
    Grant {
        bindings: state.bindings,
        navigator: state.navigator.borrow().clone(),
        web_page: crate::browser_net::web_page(context),
        secure_creator: crate::navigator::is_secure_context(context),
        permissions: crate::Permissions {
            fs_read: disk(&network.permissions.fs_read),
            fs_write: disk(&network.permissions.fs_write),
            worker: network.permissions.worker,
            addon: node && network.permissions.addon,
            ..network.worker_permissions.clone()
        },
        node,
        // A worker is as local as its page, and a page that never said is not.
        local_refused: state.esm.refuses_local() || (!node && !state.esm.local_stated()),
        #[cfg(feature = "code-cache")]
        code_cache_protection: state.code_cache_protection.borrow().clone(),
        setup: state.worker_setup.get(),
        cookie_jar: state.browser.borrow().jar.clone(),
        transport: state.browser.borrow().transport.clone(),
        filter: state.browser.borrow().filter.clone(),
        blobs: state.blobs.borrow().clone(),
        broadcast: state.broadcast.borrow().clone(),
        #[cfg(feature = "indexeddb")]
        idb_backend: crate::indexeddb::backend_of(context),
        #[cfg(feature = "native-http")]
        trusted: network.trusted.clone(),
        proxy: network.proxy.clone(),
    }
}

pub(super) fn apply_grant_network(runtime: &mut Runtime, grant: &Grant) {
    *shared(runtime.context()).navigator.borrow_mut() = grant.navigator.clone();
    runtime.set_web_page(grant.web_page);
    runtime.set_permissions(grant.permissions.clone());
    runtime.set_cookie_jar(grant.cookie_jar.clone());
    runtime.set_transport(grant.transport.clone());
    runtime.set_request_filter(grant.filter.clone());
    #[cfg(feature = "native-http")]
    for pem in &grant.trusted {
        let _ = runtime.add_trusted_certificates(pem);
    }
    crate::network::set_realm_proxy(runtime.context(), grant.proxy.clone());
}
