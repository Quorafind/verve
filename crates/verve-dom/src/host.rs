use boa_engine::{Context, JsResult, JsValue};

pub use crate::bind::{Accessor, Method};
use crate::dom::{Dom, NodeId};

/// Lays `methods` and `accessors` over the class named (`"Element"`, `"Node"`,
/// `"HTMLElement"`, `"Document"`, `"Window"`…), after [`crate::install`]. A class this
/// document does not have is an error.
pub fn extend(
    context: &mut Context,
    class: &str,
    methods: &[Method],
    accessors: &[Accessor],
) -> JsResult<()> {
    let prototype = crate::state::class_of(context, class)
        .map(|(_, p)| p)
        .ok_or_else(|| verve::native::type_error(format!("verve-dom has no class {class}")))?;
    crate::bind::extend_prototype(context, &prototype, methods, accessors)
}

/// The node `value` is the object of.
pub fn node_of(value: &JsValue) -> Option<NodeId> {
    crate::bind::node_id(value)
}

/// The object of `node`: the same one for as long as a script can see it.
pub fn wrap(context: &mut Context, node: NodeId) -> JsValue {
    crate::bind::node::wrap(context, node)
}

/// Changes the arena from a native: the objects' links and the mutation observers follow.
pub fn with_dom<R>(context: &mut Context, f: impl FnOnce(&mut Dom) -> R) -> R {
    crate::bind::node::with_dom(context, f)
}

pub fn read_dom<R>(context: &Context, f: impl FnOnce(&Dom) -> R) -> R {
    crate::bind::node::read_dom(context, f)
}

/// Dispatches a fresh event of `class` (`"MouseEvent"`, `"Event"`…) at `node`, its
/// `init`'s fields over the kind's defaults. Answers whether nothing prevented it.
pub fn fire(
    context: &mut Context,
    node: NodeId,
    class: &str,
    kind: &str,
    init: &[(&str, JsValue)],
) -> JsResult<bool> {
    crate::bind::events::fire_at(context, node, class, kind, init, true)
}
