//! Nodes' objects, and `Node` with what derives from it beside the elements: `CharacterData`,
//! `Text`, `Comment`, `DocumentFragment`, `DocumentType`; and the `ParentNode` and `ChildNode`
//! mixins every element, document and fragment shares.
//!
//! One node has one object: [`wrap`] keeps it (weakly), so `el.parentNode.firstChild === el`
//! holds and what a script stores on a node — React's fiber, a listener — stays with it. An
//! object keeps its parent's and children's objects alive with it (`verve::dom_events::hold`),
//! so a tree a script holds any part of stays whole, expandos and listeners and all, and a tree
//! it let go of entirely is collected — and then freed from the arena by
//! [`crate::Document::sweep`]. The document's own object is held by `window.document`, so
//! everything connected lives as long as the page.

use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{arg, get, illegal_constructor, js_text, text_of};

pub use super::node_subtypes::{
    CHILD_NODE_ACCESSORS, CHILD_NODE_METHODS, PARENT_NODE_ACCESSORS, PARENT_NODE_METHODS,
};
use super::node_subtypes::{install_character_data, install_doctype_and_lists, install_fragment};
use super::{
    Accessor, Method, WebIdlClass, dom_error, node_arg, node_id, node_of, opt_string, webidl_class,
};
use crate::dom::{Dom, Namespace, Node, NodeId, NodeKind};
use crate::state::shared;

/// What distinguishes a node's number among host targets: bit 40. An animation's is bit 41, in
/// `bind/animation.rs`.
const NODE_TAG: u64 = 1 << 40;

/// The host id a node's object carries.
pub fn host_id_of(id: NodeId) -> u64 {
    NODE_TAG | u64::from(id)
}

/// The node a host id names, when it names one.
pub fn node_of_host(id: u64) -> Option<NodeId> {
    (id & NODE_TAG != 0).then_some((id & !NODE_TAG) as NodeId)
}

/// Runs `f` on the tree and settles what it changed. Only the borrow and `f` are generic: the
/// settling is [`settle`], one function for the hundreds of callers.
pub fn with_dom<R>(context: &mut Context, f: impl FnOnce(&mut Dom) -> R) -> R {
    verve::timing::host_call();
    let result = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        f(&mut state.dom)
    };
    settle(context);
    result
}

const SETTLE_MUTATIONS: u16 = 1 << 0;
const SETTLE_QUEUE_MUTATION: u16 = 1 << 1;
const SETTLE_RELINK: u16 = 1 << 2;
const SETTLE_IFRAME_NAV: u16 = 1 << 3;
const SETTLE_RETIRE_FRAMES: u16 = 1 << 4;
const SETTLE_MEDIA: u16 = 1 << 5;
const SETTLE_SELECTION: u16 = 1 << 6;
const SETTLE_SLOT: u16 = 1 << 7;
const SETTLE_WAKE: u16 = 1 << 8;

fn settle_flags(state: &mut crate::state::State) -> u16 {
    let mut flags = 0;
    if state.dom.has_mutations() {
        flags |= SETTLE_MUTATIONS;
        if !state.mutation_queued {
            flags |= SETTLE_QUEUE_MUTATION;
        }
    }
    if state.dom.has_relinked() {
        flags |= SETTLE_RELINK;
    }
    if state.dom.has_iframe_navigations() {
        flags |= SETTLE_IFRAME_NAV;
    }
    if state.dom.has_discarded_frames() || state.load.frames.has_worlds() {
        flags |= SETTLE_RETIRE_FRAMES;
    }
    if state.dom.has_media_changes() {
        flags |= SETTLE_MEDIA;
    }
    if !state.selection_queued && state.dom.ranges.revision != state.selection_seen {
        flags |= SETTLE_SELECTION;
    }
    if state.dom.is_slot_dirty() {
        flags |= SETTLE_SLOT;
    }
    if state.dom.revision != state.woken {
        if state.frame_clock == crate::state::FrameClock::Timer && state.frame_timer.is_none() {
            flags |= SETTLE_WAKE;
        } else {
            state.woken = state.dom.revision;
        }
    }
    flags
}

/// What a change to the tree sets going: the observers, the layout, the custom elements, the page
/// loading.
#[inline(never)]
fn settle(context: &mut Context) {
    let state = shared(context);
    let (flags, reactions, joined, written, connected_roots, cancelled) = {
        let mut state = state.borrow_mut();
        if state
            .dom
            .adoptions
            .as_ref()
            .is_some_and(|list| !list.is_empty())
        {
            state.apply_adoptions();
        }
        let flags = settle_flags(&mut state);
        let has_moved = state.dom.has_moved();
        let has_attrs = state.dom.has_attr_changes();
        if flags == 0 && !has_moved && !has_attrs {
            return;
        }
        let moved = if has_moved {
            state.dom.take_moved()
        } else {
            Vec::new()
        };
        let cancelled =
            if !moved.iter().any(|(_, joined)| !joined) || !state.animations.has_css_animations() {
                Vec::new()
            } else {
                let roots: std::collections::HashSet<NodeId> = moved
                    .iter()
                    .filter(|(_, joined)| !joined)
                    .map(|(node, _)| *node)
                    .collect();
                let state = &mut *state;
                let dom = &state.dom;
                if roots.len() == 1 {
                    let root = *roots.iter().next().expect("one disconnected root");
                    state
                        .animations
                        .disconnect(|node| dom.shadow_including_contains(root, node))
                } else {
                    let mut known = std::collections::HashMap::new();
                    state.animations.disconnect(|node| {
                        let mut path = Vec::new();
                        let mut current = Some(node);
                        let found = loop {
                            let Some(id) = current else { break false };
                            if roots.contains(&id) {
                                break true;
                            }
                            if let Some(found) = known.get(&id) {
                                break *found;
                            }
                            path.push(id);
                            current = dom.parent(id).or_else(|| dom.shadow_host(id));
                        };
                        for id in path {
                            known.insert(id, found);
                        }
                        found
                    })
                }
            };
        if (state.load.blocking_sheets > 0 || !state.link_sources.is_empty())
            && moved.iter().any(|(_, joined)| !joined)
        {
            let state = &mut *state;
            if state.load.blocking_sheets > 0 {
                state.load.suspend_detached_sheets(&state.dom);
            }
            if !state.link_sources.is_empty() && state.prune_links() {
                state.sheets_changed();
            }
        }
        let connected_roots: Vec<NodeId> =
            moved.iter().filter(|(_, c)| *c).map(|(n, _)| *n).collect();
        let attrs = if has_attrs {
            state.dom.take_attr_changes()
        } else {
            Vec::new()
        };
        let (joined, written) = if state.load.active && (!moved.is_empty() || !attrs.is_empty()) {
            page_changes(&state.dom, &moved, &attrs)
        } else {
            (Vec::new(), Vec::new())
        };
        let reactions = (!state.custom.is_empty() && (!attrs.is_empty() || !moved.is_empty()))
            .then_some((attrs, moved));
        (
            flags,
            reactions,
            joined,
            written,
            connected_roots,
            cancelled,
        )
    };

    crate::animation::disconnected(context, cancelled);
    let had_connected = !connected_roots.is_empty();
    if had_connected {
        super::iframe::on_connected(context, &connected_roots);
    }
    if (flags & SETTLE_IFRAME_NAV) != 0 || had_connected {
        let navigated = state.borrow_mut().dom.take_iframe_navigations();
        if !navigated.is_empty() {
            super::iframe::navigate(context, &navigated);
        }
    }
    if (flags & SETTLE_RETIRE_FRAMES) != 0 || had_connected {
        super::frames::retire(context);
    }
    if (flags & SETTLE_MEDIA) != 0
        && let Err(error) = crate::media::sync(context)
    {
        verve::report(context, &error);
    }
    if (flags & SETTLE_MUTATIONS) != 0 {
        super::observers::distribute(context);
    }
    if (flags & SETTLE_SELECTION) != 0 {
        super::range::announce(context);
    }
    if (flags & SETTLE_RELINK) != 0 {
        relink(context);
    }
    if (flags & SETTLE_SLOT) != 0 {
        super::slot::slots_changed(context);
    }
    if (flags & SETTLE_WAKE) != 0 {
        crate::animation::wake(context);
    }
    if (flags & SETTLE_QUEUE_MUTATION) != 0 {
        super::observers::queue_delivery(context);
    }
    if let Some((attrs, moved)) = reactions {
        super::custom::react(context, attrs, moved);
    }
    for (node, name) in written {
        crate::load::attribute(context, node, &name);
    }
    if !joined.is_empty() {
        crate::load::connected(context, &joined);
    }
}

/// What a change made means to the page's loading: the subtrees that joined the document (and a
/// `<script>` that got a `src` or text meanwhile), and the attributes set.
fn page_changes(
    dom: &Dom,
    moved: &[(NodeId, bool)],
    attrs: &[crate::dom::AttrChange],
) -> (Vec<NodeId>, Vec<(NodeId, String)>) {
    let is_script = |id: NodeId| dom.get(id).and_then(|n| n.tag()) == Some("script");
    let mut joined: Vec<NodeId> = moved.iter().filter(|(_, c)| *c).map(|(n, _)| *n).collect();
    // Text put into a script that is in the page is the script's to run.
    let holders: Vec<NodeId> = joined
        .iter()
        .filter_map(|id| dom.parent(*id))
        .filter(|id| is_script(*id))
        .collect();
    joined.extend(holders);
    joined.extend(
        attrs
            .iter()
            .filter(|a| a.name == "src" && is_script(a.node))
            .map(|a| a.node),
    );
    let written = attrs.iter().map(|a| (a.node, a.name.clone())).collect();
    (joined, written)
}

pub fn read_dom<R>(context: &Context, f: impl FnOnce(&Dom) -> R) -> R {
    let state = shared(context);
    let state = state.borrow();
    f(&state.dom)
}

/// The world a node's object is kept under for the code running: the page's realms share one.
fn kept_under(context: &Context) -> verve::WorldId {
    verve::object_world(context, verve::current_world(context))
}

/// The node's object, if it still has one.
pub fn existing_wrapper(context: &Context, id: NodeId) -> Option<JsObject> {
    wrapper_in(context, kept_under(context), id)
}

fn wrapper_in(context: &Context, world: verve::WorldId, id: NodeId) -> Option<JsObject> {
    shared(context)
        .borrow()
        .wrappers
        .get(&(world, id))?
        .upgrade()
}

/// The node's object in any other world, if one is alive: the one whose listeners the node's
/// object here shares.
fn sibling_wrapper(context: &Context, world: verve::WorldId, id: NodeId) -> Option<JsObject> {
    let state = shared(context);
    let state = state.borrow();
    (0..state.worlds)
        .filter(|other| *other != world)
        .find_map(|other| state.wrappers.get(&(other, id))?.upgrade())
}

/// The class a node's object is made of.
fn class_name(dom: &Dom, id: NodeId) -> Option<&'static str> {
    let node = dom.get(id)?;
    Some(match &node.kind {
        NodeKind::Document => dom.document_class(id),
        NodeKind::Text(_) => "Text",
        NodeKind::Comment(_) => "Comment",
        NodeKind::ProcessingInstruction { .. } => "ProcessingInstruction",
        NodeKind::Fragment => "DocumentFragment",
        NodeKind::Doctype(_) => "DocumentType",
        NodeKind::Element(tag) => match node.namespace {
            Namespace::Svg => super::element::svg_class(tag).unwrap_or("SVGElement"),
            Namespace::MathMl => "MathMLElement",
            Namespace::Other => "Element",
            Namespace::Html => super::element::html_class(tag),
        },
    })
}

/// The object that stands for `id`: the same one for as long as anything can see it. `null`
/// for an id that names nothing.
pub fn wrap(context: &mut Context, id: NodeId) -> JsValue {
    let world = kept_under(context);
    if let Some(object) = wrapper_in(context, world, id) {
        return object.into();
    }
    let Some(object) = make_wrapper(context, world, id) else {
        return JsValue::null();
    };
    link(context, world, id, &object);
    object.into()
}

fn make_wrapper(context: &mut Context, world: verve::WorldId, id: NodeId) -> Option<JsObject> {
    // 隔离世界使用自己的原型。主窗口没有子文档时也无需沿祖先链查找窗口。
    // frame 和主窗口共用包装对象表，但各有原型，不能只按表的键判定。
    let home = if world != verve::MAIN_WORLD
        || (verve::current_world(context) == verve::MAIN_WORLD
            && !read_dom(context, Dom::has_iframe_documents))
    {
        world
    } else {
        let home = super::frames::class_world(context, id);
        // 初始化子窗口可能重入并创建同一节点的包装对象。
        if let Some(made) = wrapper_in(context, world, id) {
            return Some(made);
        }
        home
    };
    let prototype = {
        let state = shared(context);
        let state = state.borrow();
        if state.dom.is_shadow_root(id) {
            state.prototype(home, "ShadowRoot")
        } else {
            state.prototype(home, class_name(&state.dom, id)?)
        }
    };
    let sibling = sibling_wrapper(context, world, id);
    let object =
        super::legacy::node_object(context, id, prototype, host_id_of(id), sibling.as_ref());
    shared(context)
        .borrow_mut()
        .wrappers
        .insert((world, id), object.downgrade());
    Some(object)
}

pub fn wrap_opt(context: &mut Context, id: Option<NodeId>) -> JsValue {
    match id {
        Some(id) => wrap(context, id),
        None => JsValue::null(),
    }
}

/// The objects of `ids` as they are now, as a static `NodeList`.
pub fn node_list(ids: Vec<NodeId>, context: &mut Context) -> JsValue {
    super::live::static_node_list(context, ids)
}

/// Remembers `object` as the node's object, linked to its parent's.
pub fn adopt(context: &mut Context, id: NodeId, object: &JsObject) {
    let world = kept_under(context);
    shared(context)
        .borrow_mut()
        .wrappers
        .insert((world, id), object.downgrade());
    link(context, world, id, object);
}

fn link(context: &mut Context, world: verve::WorldId, mut id: NodeId, object: &JsObject) {
    let mut object = object.clone();
    loop {
        let Some(parent) = read_dom(context, |dom| dom.parent(id)) else {
            shared(context).borrow_mut().links.remove(&(world, id));
            break;
        };
        let existing = wrapper_in(context, world, parent);
        let fresh = existing.is_none();
        let Some(parent_object) = existing.or_else(|| make_wrapper(context, world, parent)) else {
            break;
        };
        verve::dom_events::hold(&object, |held| held.push(parent_object.clone().into()));
        verve::dom_events::hold(&parent_object, |held| held.push(object.clone().into()));
        shared(context)
            .borrow_mut()
            .links
            .insert((world, id), parent);
        if !fresh {
            break;
        }
        id = parent;
        object = parent_object;
    }
}

/// The objects of the nodes whose parent changed follow them: let go of the old parent's,
/// linked to the new one's.
pub fn relink(context: &mut Context) {
    let moved = shared(context).borrow_mut().dom.take_relinked();
    if moved.is_empty() {
        return;
    }
    // Once for each world's objects: the page's realms share theirs, and a world discarded has
    // none.
    let worlds = shared(context).borrow().worlds;
    for world in 0..worlds {
        let own = verve::object_world(context, world) == world;
        if own && let Some(realm) = verve::world_realm(context, world) {
            verve::in_realm(context, &realm, |cx| relink_world(cx, world, &moved));
        }
    }
}

/// [`relink`] for the objects of the world that is running.
fn relink_world(context: &mut Context, world: verve::WorldId, moved: &[NodeId]) {
    let mut seen = std::collections::HashSet::new();
    let mut due = Vec::new();
    let mut removed =
        std::collections::HashMap::<NodeId, std::collections::HashSet<JsObject>>::new();
    for &id in moved {
        if moved.len() > 1 && !seen.insert(id) {
            continue;
        }
        let Some(object) = wrapper_in(context, world, id) else {
            continue;
        };
        let (old, new) = {
            let state = shared(context);
            let state = state.borrow();
            (state.links.get(&(world, id)).copied(), state.dom.parent(id))
        };
        if old == new {
            continue;
        }
        // 单个新节点首次挂载时没有旧边要删除，可以直接建立双向保活关系。
        if moved.len() == 1 && old.is_none() {
            link(context, world, id, &object);
            return;
        }
        if let Some(old) = old {
            removed.entry(old).or_default().insert(object.clone());
            if let Some(old_object) = wrapper_in(context, world, old) {
                verve::dom_events::hold(&object, |held| {
                    held.retain(|o| !o.equals_js_object(&old_object));
                });
            }
        }
        due.push((id, object));
    }
    // 同一父节点的 JS 保活边也一次删除，否则批量 DOM 搬移仍会退化成平方级。
    for (parent, removed) in removed {
        if let Some(object) = wrapper_in(context, world, parent) {
            verve::dom_events::hold(&object, |held| {
                held.retain(|o| !removed.contains(&o.to_js_object()));
            });
        }
    }
    for (id, object) in due {
        link(context, world, id, &object);
    }
}

/// A node from an argument that may be a node or a string (`append("text")`).
pub fn node_or_text(value: &JsValue, context: &mut Context) -> JsResult<NodeId> {
    if let Some(id) = node_id(value) {
        return Ok(id);
    }
    let content = text_of(value, context)?;
    Ok(with_dom(context, |dom| dom.create_text(&content)))
}

/// `nodes` — nodes or strings — as one node: the node itself, or a fragment of them.
pub(super) fn convert_nodes(
    args: &[JsValue],
    parent: NodeId,
    removing: &[NodeId],
    context: &mut Context,
) -> JsResult<NodeId> {
    let mut ids = Vec::new();
    let mut fragments = std::collections::HashSet::new();
    let mut ancestor = false;
    for value in args {
        let id = node_or_text(value, context)?;
        read_dom(context, |dom| {
            ancestor |= id == parent || (!dom.children(id).is_empty() && dom.contains(id, parent));
            if matches!(dom.get(id).map(|n| &n.kind), Some(NodeKind::Fragment)) {
                if fragments.insert(id) {
                    ids.extend_from_slice(dom.children(id));
                }
            } else {
                ids.push(id);
            }
        });
    }
    // 同一节点出现多次时只保留最后一次，等同于依次移入临时片段。
    let mut seen = std::collections::HashSet::new();
    ids.reverse();
    ids.retain(|id| seen.insert(*id));
    ids.reverse();
    let single_node = args.len() == 1 && node_id(&args[0]).is_some();
    let allowed = !ancestor
        && read_dom(context, |dom| {
            can_hold(dom, parent, &ids, &seen, removing, single_node)
        });
    if !allowed {
        return Err(dom_error(
            context,
            "转换的节点不能插入此父节点",
            "HierarchyRequestError",
        ));
    }
    if let [only] = args {
        return Ok(node_id(only).unwrap_or_else(|| ids[0]));
    }
    Ok(with_dom(context, |dom| {
        let fragment = dom.create_fragment();
        dom.detach_many(&ids);
        for id in ids {
            dom.append(fragment, id);
        }
        fragment
    }))
}

/// Whether `parent` can hold the converted `ids` in place of what `removing` takes out: a document
/// holds one element and one doctype, and nothing that would hold itself.
fn can_hold(
    dom: &Dom,
    parent: NodeId,
    ids: &[NodeId],
    ids_set: &std::collections::HashSet<NodeId>,
    removing: &[NodeId],
    single_node: bool,
) -> bool {
    if !single_node
        && ids
            .iter()
            .any(|id| matches!(dom.get(*id).map(|n| &n.kind), Some(NodeKind::Doctype(_))))
    {
        return false;
    }
    if matches!(dom.get(parent).map(|n| &n.kind), Some(NodeKind::Document)) {
        let mut final_nodes: Vec<NodeId> = dom
            .children(parent)
            .iter()
            .copied()
            .filter(|id| !ids_set.contains(id) && !removing.contains(id))
            .collect();
        final_nodes.extend(ids.iter().copied());
        let elements = final_nodes
            .iter()
            .filter(|id| dom.get(**id).is_some_and(|n| n.is_element()))
            .count();
        let doctypes = final_nodes
            .iter()
            .filter(|id| matches!(dom.get(**id).map(|n| &n.kind), Some(NodeKind::Doctype(_))))
            .count();
        elements <= 1
            && doctypes <= 1
            && ids.iter().all(|id| {
                !dom.contains(*id, parent)
                    && matches!(
                        dom.get(*id).map(|n| &n.kind),
                        Some(
                            NodeKind::Element(_)
                                | NodeKind::Doctype(_)
                                | NodeKind::Comment(_)
                                | NodeKind::ProcessingInstruction { .. }
                        )
                    )
            })
    } else {
        ids.iter().all(|id| dom.may_insert(parent, *id))
    }
}

pub(super) fn viable_sibling(
    context: &Context,
    id: NodeId,
    args: &[JsValue],
    step: isize,
) -> Option<NodeId> {
    let nodes: std::collections::HashSet<NodeId> = args.iter().filter_map(node_id).collect();
    read_dom(context, |dom| {
        let mut next = dom.sibling(id, step, false);
        while next.is_some_and(|id| nodes.contains(&id)) {
            next = dom.sibling(next.expect("兄弟存在"), step, false);
        }
        next
    })
}

/// Inserts `child` into `parent` before `before`, as `insertBefore` does: the DOM's errors for
/// what may not go there.
pub fn insert(
    context: &mut Context,
    parent: NodeId,
    child: NodeId,
    before: Option<NodeId>,
    method: &str,
) -> JsResult<()> {
    let (allowed, reference_ok) = read_dom(context, |dom| {
        (
            dom.may_insert(parent, child),
            before.is_none_or(|b| dom.parent(b) == Some(parent)),
        )
    });
    if !reference_ok {
        return Err(dom_error(
            context,
            &format!(
                "Failed to execute '{method}' on 'Node': The node before which the new node is to be inserted is not a child of this node."
            ),
            "NotFoundError",
        ));
    }
    if !allowed {
        return Err(dom_error(
            context,
            &format!(
                "Failed to execute '{method}' on 'Node': The new child element contains the parent."
            ),
            "HierarchyRequestError",
        ));
    }
    with_dom(context, |dom| dom.insert_before(parent, child, before));
    Ok(())
}

const NODE_ACCESSORS: &[Accessor] = &[
    (
        "nodeType",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| match dom.get(id).map(|n| &n.kind) {
                Some(NodeKind::Element(_)) => 1,
                Some(NodeKind::Text(_)) => 3,
                Some(NodeKind::ProcessingInstruction { .. }) => 7,
                Some(NodeKind::Comment(_)) => 8,
                Some(NodeKind::Document) => 9,
                Some(NodeKind::Doctype(_)) => 10,
                _ => 11,
            })
            .into())
        }),
        None,
    ),
    (
        "nodeName",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                match dom.get(id).map(|n| &n.kind) {
                    Some(NodeKind::Element(_)) => crate::html::qualified_name(dom, id, true),
                    Some(NodeKind::Text(_)) => "#text".into(),
                    Some(NodeKind::Comment(_)) => "#comment".into(),
                    Some(NodeKind::ProcessingInstruction(pi)) => pi.target.to_string(),
                    Some(NodeKind::Document) => "#document".into(),
                    Some(NodeKind::Doctype(name)) => name.to_string(),
                    _ => "#document-fragment".into(),
                }
            })))
        }),
        None,
    ),
    (
        "parentNode",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let parent = read_dom(cx, |dom| dom.parent(id));
            Ok(wrap_opt(cx, parent))
        }),
        None,
    ),
    (
        "parentElement",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let parent = read_dom(cx, |dom| dom.parent_element(id));
            Ok(wrap_opt(cx, parent))
        }),
        None,
    ),
    (
        "childNodes",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            super::live::same_node_list(this, "childNodes", cx, move |dom| {
                dom.children(id).to_vec()
            })
        }),
        None,
    ),
    (
        "firstChild",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let child = read_dom(cx, |dom| dom.children(id).first().copied());
            Ok(wrap_opt(cx, child))
        }),
        None,
    ),
    (
        "lastChild",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let child = read_dom(cx, |dom| dom.children(id).last().copied());
            Ok(wrap_opt(cx, child))
        }),
        None,
    ),
    (
        "nextSibling",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let sibling = read_dom(cx, |dom| dom.sibling(id, 1, false));
            Ok(wrap_opt(cx, sibling))
        }),
        None,
    ),
    (
        "previousSibling",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let sibling = read_dom(cx, |dom| dom.sibling(id, -1, false));
            Ok(wrap_opt(cx, sibling))
        }),
        None,
    ),
    (
        "textContent",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| match dom.get(id).map(|n| &n.kind) {
                Some(NodeKind::Document | NodeKind::Doctype(_)) => JsValue::null(),
                _ => js_text(&dom.text_content(id)),
            }))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = opt_string(args, 0, cx)?.unwrap_or_default();
            with_dom(cx, |dom| {
                if !matches!(
                    dom.get(id).map(|n| &n.kind),
                    Some(NodeKind::Document | NodeKind::Doctype(_))
                ) {
                    dom.set_text(id, &value)
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "nodeValue",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| match dom.get(id).and_then(Node::data) {
                Some(t) => js_text(t),
                None => JsValue::null(),
            }))
        }),
        // A text's or a comment's own; on anything else, nothing.
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = opt_string(args, 0, cx)?.unwrap_or_default();
            with_dom(cx, |dom| {
                if dom.get(id).is_some_and(|n| n.data().is_some()) {
                    dom.set_text(id, &value);
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "ownerDocument",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let doc = read_dom(cx, |dom| {
                if matches!(dom.get(id).map(|n| &n.kind), Some(NodeKind::Document)) {
                    return None;
                }
                Some(dom.node_document(id))
            });
            Ok(wrap_opt(cx, doc))
        }),
        None,
    ),
    (
        "isConnected",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.is_connected(id)).into())
        }),
        None,
    ),
    (
        "baseURI",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let state = shared(cx);
            let state = state.borrow();
            let base = state.document_base(state.dom.node_document(id));
            Ok(js_text(base.as_str()))
        }),
        None,
    ),
];

const NODE_METHODS: &[Method] = &[
    ("appendChild", 1, |this, args, cx| {
        let parent = node_of(this)?;
        let child = node_arg(args, 0, "appendChild", "Node")?;
        insert(cx, parent, child, None, "appendChild")?;
        Ok(arg(args, 0))
    }),
    ("insertBefore", 2, |this, args, cx| {
        let parent = node_of(this)?;
        let child = node_arg(args, 0, "insertBefore", "Node")?;
        let before = node_id(&arg(args, 1));
        insert(cx, parent, child, before, "insertBefore")?;
        Ok(arg(args, 0))
    }),
    ("removeChild", 1, |this, args, cx| {
        let parent = node_of(this)?;
        let child = node_arg(args, 0, "removeChild", "Node")?;
        if read_dom(cx, |dom| dom.parent(child)) != Some(parent) {
            return Err(dom_error(
                cx,
                "Failed to execute 'removeChild' on 'Node': The node to be removed is not a child of this node.",
                "NotFoundError",
            ));
        }
        with_dom(cx, |dom| dom.detach(child));
        Ok(arg(args, 0))
    }),
    ("replaceChild", 2, |this, args, cx| {
        let parent = node_of(this)?;
        let fresh = node_arg(args, 0, "replaceChild", "Node")?;
        let old = node_arg(args, 1, "replaceChild", "Node")?;
        if read_dom(cx, |dom| dom.parent(old)) != Some(parent) {
            return Err(dom_error(
                cx,
                "Failed to execute 'replaceChild' on 'Node': The node to be replaced is not a child of this node.",
                "NotFoundError",
            ));
        }
        if fresh != old {
            convert_nodes(&args[..1], parent, &[old], cx)?;
            let next = read_dom(cx, |dom| dom.sibling(old, 1, false));
            with_dom(cx, |dom| dom.detach(old));
            let next = if next == Some(fresh) {
                read_dom(cx, |dom| dom.sibling(fresh, 1, false))
            } else {
                next
            };
            insert(cx, parent, fresh, next, "replaceChild")?;
        }
        Ok(arg(args, 1))
    }),
    ("contains", 1, |this, args, cx| {
        let outer = node_of(this)?;
        let Some(inner) = node_id(&arg(args, 0)) else {
            return Ok(false.into());
        };
        Ok(read_dom(cx, |dom| dom.shadow_including_contains(outer, inner)).into())
    }),
    ("hasChildNodes", 0, |this, _, cx| {
        let id = node_of(this)?;
        Ok(read_dom(cx, |dom| !dom.children(id).is_empty()).into())
    }),
    ("getRootNode", 1, |this, args, cx| {
        let id = node_of(this)?;
        let composed = get(&arg(args, 0), "composed", cx)?.to_boolean();
        let root = read_dom(cx, |dom| {
            if composed {
                dom.composed_root_of(id)
            } else {
                dom.root_of(id)
            }
        });
        Ok(wrap(cx, root))
    }),
    ("cloneNode", 1, |this, args, cx| {
        let id = node_of(this)?;
        let deep = arg(args, 0).to_boolean();
        let copy = with_dom(cx, |dom| dom.clone_node(id, deep));
        Ok(super::custom::wrap_copy(cx, copy))
    }),
    ("compareDocumentPosition", 1, |this, args, cx| {
        let node = node_of(this)?;
        let other = node_arg(args, 0, "compareDocumentPosition", "Node")?;
        Ok(read_dom(cx, |dom| compare_position(dom, node, other)).into())
    }),
    ("isSameNode", 1, |this, args, _| {
        Ok((node_id(this).is_some() && node_id(this) == node_id(&arg(args, 0))).into())
    }),
    ("isEqualNode", 1, |this, args, cx| {
        let (Some(a), Some(b)) = (node_id(this), node_id(&arg(args, 0))) else {
            return Ok(false.into());
        };
        Ok(read_dom(cx, |dom| equal_nodes(dom, a, b)).into())
    }),
    // Adjacent text nodes joined into one, and empty ones gone; boundaries follow the text.
    ("normalize", 0, |this, _, cx| {
        let id = node_of(this)?;
        with_dom(cx, |dom| dom.normalize(id));
        Ok(JsValue::undefined())
    }),
    ("lookupNamespaceURI", 1, |this, args, cx| {
        let id = node_of(this)?;
        let prefix = opt_string(args, 0, cx)?;
        if prefix.is_some() {
            return Ok(JsValue::null());
        }
        Ok(
            read_dom(cx, |dom| dom.get(id).and_then(|n| n.namespace.uri()))
                .map_or(JsValue::null(), js_text),
        )
    }),
    ("lookupPrefix", 1, |_, _, _| Ok(JsValue::null())),
    ("isDefaultNamespace", 1, |this, args, cx| {
        let id = node_of(this)?;
        let uri = opt_string(args, 0, cx)?;
        Ok(
            (read_dom(cx, |dom| dom.get(id).and_then(|n| n.namespace.uri())) == uri.as_deref())
                .into(),
        )
    }),
];

const DISCONNECTED: u32 = 1;
const PRECEDING: u32 = 2;
const FOLLOWING: u32 = 4;
const CONTAINS: u32 = 8;
const CONTAINED_BY: u32 = 16;
const IMPLEMENTATION_SPECIFIC: u32 = 32;

pub fn ancestry(dom: &Dom, id: NodeId) -> Vec<NodeId> {
    let mut chain = vec![id];
    let mut at = dom.parent(id);
    while let Some(node) = at {
        chain.push(node);
        at = dom.parent(node);
    }
    chain.reverse();
    chain
}

/// Where `other` is from `node`, as `node.compareDocumentPosition(other)` answers.
pub fn compare_position(dom: &Dom, node: NodeId, other: NodeId) -> u32 {
    if node == other {
        return 0;
    }
    let a = ancestry(dom, node);
    let b = ancestry(dom, other);
    if a.first() != b.first() {
        let order = if other < node { PRECEDING } else { FOLLOWING };
        return DISCONNECTED | IMPLEMENTATION_SPECIFIC | order;
    }
    if a.contains(&other) {
        return CONTAINS | PRECEDING;
    }
    if b.contains(&node) {
        return CONTAINED_BY | FOLLOWING;
    }
    let shared_depth = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let parent = a[shared_depth - 1];
    let children = dom.children(parent);
    let at = |id: NodeId| children.iter().position(|c| *c == id).unwrap_or(0);
    if at(b[shared_depth]) < at(a[shared_depth]) {
        PRECEDING
    } else {
        FOLLOWING
    }
}

fn equal_nodes(dom: &Dom, a: NodeId, b: NodeId) -> bool {
    let (Some(x), Some(y)) = (dom.get(a), dom.get(b)) else {
        return false;
    };
    if x.kind != y.kind || x.namespace != y.namespace {
        return false;
    }
    let mut ax = dom.attributes(a);
    let mut ay = dom.attributes(b);
    ax.sort();
    ay.sort();
    ax == ay
        && x.children().len() == y.children().len()
        && x.children()
            .iter()
            .zip(y.children())
            .all(|(c, d)| equal_nodes(dom, *c, *d))
}

pub fn install(context: &mut Context) -> JsResult<()> {
    install_node_class(context)?;
    install_character_data(context)?;
    install_fragment(context)?;
    install_doctype_and_lists(context)?;
    Ok(())
}

fn install_node_class(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "Node",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: NODE_METHODS,
            accessors: NODE_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let (node, node_proto) = crate::state::class_of(context, "Node").expect("made");
    for (key, value) in [
        ("ELEMENT_NODE", 1),
        ("ATTRIBUTE_NODE", 2),
        ("TEXT_NODE", 3),
        ("CDATA_SECTION_NODE", 4),
        ("ENTITY_REFERENCE_NODE", 5),
        ("ENTITY_NODE", 6),
        ("PROCESSING_INSTRUCTION_NODE", 7),
        ("COMMENT_NODE", 8),
        ("DOCUMENT_NODE", 9),
        ("DOCUMENT_TYPE_NODE", 10),
        ("DOCUMENT_FRAGMENT_NODE", 11),
        ("NOTATION_NODE", 12),
        ("DOCUMENT_POSITION_DISCONNECTED", 1),
        ("DOCUMENT_POSITION_PRECEDING", 2),
        ("DOCUMENT_POSITION_FOLLOWING", 4),
        ("DOCUMENT_POSITION_CONTAINS", 8),
        ("DOCUMENT_POSITION_CONTAINED_BY", 16),
        ("DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC", 32),
    ] {
        for target in [&node, &node_proto] {
            target.define_property_or_throw(
                boa_engine::JsString::from(key),
                boa_engine::property::PropertyDescriptor::builder()
                    .value(value)
                    .writable(false)
                    .enumerable(true)
                    .configurable(false),
                context,
            )?;
        }
    }
    Ok(())
}
