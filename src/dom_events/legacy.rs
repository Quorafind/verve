//! Host targets that are WebIDL legacy platform objects: a document, a `<form>`, a `<select>`.

use boa_engine::{JsObject, object::LegacyPlatformObject};

use super::host_data;

/// [`host_target`](super::host_target) (or [`host_target_beside`](super::host_target_beside), given a `sibling`) for a node whose object is a
/// WebIDL legacy platform object: a document, a `<form>`, a `<select>`, whose indexed and named
/// properties `H` gives.
pub fn legacy_host_target<H: LegacyPlatformObject>(
    prototype: JsObject,
    id: u64,
    sibling: Option<&JsObject>,
) -> JsObject {
    JsObject::from_proto_and_data_legacy_platform::<H, _, _>(prototype, host_data(id, sibling))
}
