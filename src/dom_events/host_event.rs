//! Events a host object hears: the page's `Worker` is no `EventTarget` of this realm, so its
//! listeners are called by the host, and these say whom the event was at.

use boa_engine::heap::HeapVal;
use boa_engine::{JsObject, JsValue};

use super::EventData;

/// Makes `target` the target and current target of `event`, a trusted event at its target: for a
/// host object that is no `EventTarget` of this realm, whose listeners the host calls itself.
pub(crate) fn address_event(event: &JsObject, target: &JsValue) {
    if let Some(data) = event.downcast_ref::<EventData>() {
        let mut state = data.0.borrow_mut();
        state.target = HeapVal::from_js_value(target.clone());
        state.current = HeapVal::from_js_value(target.clone());
        state.phase = 2;
        state.trusted = true;
        state.dispatching = true;
    }
}

/// Ends what [`address_event`] began: no current target, and no phase.
pub(crate) fn finish_event(event: &JsObject) {
    if let Some(data) = event.downcast_ref::<EventData>() {
        let mut state = data.0.borrow_mut();
        state.current = HeapVal::null();
        state.phase = 0;
        state.dispatching = false;
    }
}
