//! Node-API external values, references, object wrapping, finalizers, type tags, instance data,
//! Promises, Dates, Symbols, and BigInts. (Stage A installs `ExternalData`; Stage B completes P1.)

use boa_engine::{JsData, JsObject};
use boa_gc::{Finalize, Trace};

/// Native storage backing a `napi_external` JS object.
#[derive(Trace, Finalize, JsData)]
pub(crate) struct ExternalData;

/// Returns `true` when `obj` was created by `napi_create_external`.
pub(crate) fn is_external_object(obj: &JsObject) -> bool {
    obj.downcast_ref::<ExternalData>().is_some()
}
