//! Process-shared, origin-scoped `BroadcastChannel` routing across same-origin frames and
//! dedicated workers (`BroadcastHub`), preserving oldest-first creation delivery order.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use boa_engine::Context;

use crate::WakeSlot;
use crate::clone::Cloned;
use crate::origin::OriginValue;

static NEXT_ISOLATE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CHANNEL_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a unique identifier for a [`crate::Runtime`] isolate.
pub(crate) fn next_isolate_id() -> u64 {
    NEXT_ISOLATE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Host hook reporting whether the currently running realm/document is still fully active
/// (so detached iframes neither send nor receive `BroadcastChannel` messages).
pub type RealmActiveCheck = fn(&Context) -> bool;

#[derive(Clone, Copy)]
struct RealmActiveHook(RealmActiveCheck);

/// Registers the host hook consulted to check whether the running realm is still fully active.
pub fn set_realm_active_check(context: &mut Context, check: RealmActiveCheck) {
    context.insert_data(RealmActiveHook(check));
}

pub(crate) fn is_realm_active(context: &Context) -> bool {
    match context.get_data::<RealmActiveHook>().copied() {
        Some(RealmActiveHook(check)) => check(context),
        None => true,
    }
}

/// A cross-isolate broadcast message waiting in a channel's inbox.
pub(crate) struct BroadcastMessage {
    pub(crate) data: Cloned,
    pub(crate) origin: OriginValue,
}

struct Endpoint {
    id: u64,
    name: String,
    origin: OriginValue,
    isolate: u64,
    world: crate::WorldId,
    wake: Arc<WakeSlot>,
    inbox: VecDeque<BroadcastMessage>,
}

/// Thread-safe registry of open `BroadcastChannel` endpoints shared by a page, its iframes, and
/// the workers it spawns (inherited through worker `Grant` just like `BlobStore`).
#[derive(Clone, Default)]
pub(crate) struct BroadcastHub {
    inner: Arc<Mutex<Vec<Endpoint>>>,
}

impl BroadcastHub {
    /// Registers a new `BroadcastChannel` endpoint and returns its monotonically increasing ID.
    pub(crate) fn register(
        &self,
        name: String,
        origin: OriginValue,
        isolate: u64,
        world: crate::WorldId,
        wake: Arc<WakeSlot>,
    ) -> u64 {
        let id = NEXT_CHANNEL_ID.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut endpoints) = self.inner.lock() {
            endpoints.push(Endpoint {
                id,
                name,
                origin,
                isolate,
                world,
                wake,
                inbox: VecDeque::new(),
            });
        }
        id
    }

    /// Removes a closed `BroadcastChannel` endpoint.
    pub(crate) fn unregister(&self, id: u64) {
        if let Ok(mut endpoints) = self.inner.lock() {
            endpoints.retain(|ep| ep.id != id);
        }
    }

    /// Removes every endpoint belonging to an isolate that is shutting down (e.g. a closed worker).
    pub(crate) fn unregister_isolate(&self, isolate: u64) {
        if let Ok(mut endpoints) = self.inner.lock() {
            endpoints.retain(|ep| ep.isolate != isolate);
        }
    }

    /// Routes a broadcast from `sender_id` to every other same-origin, same-name channel in
    /// creation order. Cross-isolate recipients receive the message in their inbox and are woken;
    /// same-isolate recipients are returned as `(channel_id, world)` for local task queueing.
    pub(crate) fn post(
        &self,
        sender_id: u64,
        name: &str,
        origin: &OriginValue,
        sender_isolate: u64,
        data: Cloned,
    ) -> Vec<(u64, crate::WorldId)> {
        let mut local = Vec::new();
        let mut to_wake = Vec::new();
        if let Ok(mut endpoints) = self.inner.lock() {
            for ep in endpoints.iter_mut() {
                if ep.id == sender_id || ep.name != name || !ep.origin.is_same_origin(origin) {
                    continue;
                }
                if ep.isolate == sender_isolate {
                    local.push((ep.id, ep.world));
                } else {
                    ep.inbox.push_back(BroadcastMessage {
                        data: data.clone(),
                        origin: origin.clone(),
                    });
                    to_wake.push(Arc::clone(&ep.wake));
                }
            }
        }
        for wake in to_wake {
            wake.wake();
        }
        local
    }

    /// Whether `isolate` has any queued cross-isolate broadcast messages waiting to be dispatched.
    pub(crate) fn has_pending(&self, isolate: u64) -> bool {
        self.inner.lock().is_ok_and(|endpoints| {
            endpoints
                .iter()
                .any(|ep| ep.isolate == isolate && !ep.inbox.is_empty())
        })
    }

    /// Drains all queued cross-isolate broadcast messages addressed to `isolate`, in endpoint
    /// creation order and FIFO per endpoint.
    pub(crate) fn drain_for(&self, isolate: u64) -> Vec<(u64, crate::WorldId, BroadcastMessage)> {
        let mut out = Vec::new();
        if let Ok(mut endpoints) = self.inner.lock() {
            for ep in endpoints.iter_mut() {
                if ep.isolate != isolate || ep.inbox.is_empty() {
                    continue;
                }
                while let Some(msg) = ep.inbox.pop_front() {
                    out.push((ep.id, ep.world, msg));
                }
            }
        }
        out
    }
}
