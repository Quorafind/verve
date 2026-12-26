//! `<script>` elements: which run, when, and what they see — HTML's "prepare the script
//! element", for those the parser stops at and those a page inserts.

use boa_engine::{Context, JsError, JsValue};
use url::Url;
use verve::native::js_text;

use super::{Destination, Document, Flow, Load, LoadResult, Script, Status, Wait, modules, net};
use crate::bind::node::with_dom;
use crate::bind::{Accessor, events, extend_prototype, node_of};
use crate::dom::NodeId;
use crate::html::Step;
use crate::state::{State, shared};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Classic,
    Module,
    ImportMap,
}

pub(super) fn ready_index(load: &Load, main: NodeId) -> Option<usize> {
    let (mut deferred_waits, mut ordered_waits) = (Vec::new(), Vec::new());
    for (at, script) in load.scripts.iter().enumerate() {
        let here = script.status != Status::Fetching;
        let (parsed, sheets) = if script.home == main {
            (load.phase >= super::Phase::Read, load.blocking_sheets)
        } else {
            let parse = load.frame_parses.get(&script.home);
            (parse.is_none_or(super::frame_parse::FrameParse::is_read), 0)
        };
        let may = match script.flow {
            Flow::Async => here,
            Flow::Blocking => here && sheets == 0,
            Flow::Defer => parsed && sheets == 0 && here && !deferred_waits.contains(&script.home),
            Flow::Ordered => here && !ordered_waits.contains(&script.home),
        };
        if may {
            return Some(at);
        }
        if !here && script.flow == Flow::Defer {
            deferred_waits.push(script.home);
        }
        if !here && script.flow == Flow::Ordered {
            ordered_waits.push(script.home);
        }
    }
    None
}

/// What a `<script>` says of itself.
struct Prepared {
    kind: Kind,
    src: Option<Url>,
    /// `src` was given and is no address.
    bad_src: bool,
    text: String,
    is_async: bool,
    defer: bool,
}

/// Whether a classic `<script>` element's `type`/`language`/`for`/`event` attributes select
/// executable JavaScript (shared with the speculative HTML preload scanner).
pub(super) fn is_classic_js(
    kind: Option<&str>,
    language: Option<&str>,
    target: Option<&str>,
    event: Option<&str>,
) -> bool {
    let resolved = script_type(kind, language);
    JAVASCRIPT_TYPES
        .iter()
        .any(|known| resolved.eq_ignore_ascii_case(known))
        && for_window_onload(target, event)
}

/// The kind of script `type` (or the old `language`) names, as HTML's "prepare the script
/// element" reads them; `None` for those that are data blocks, and for classic `nomodule` ones,
/// since modules are supported.
fn kind_of(state: &State, node: NodeId) -> Option<Kind> {
    let classic = state.dom.get_attr(node, "nomodule").is_none();
    let kind_attr = state.dom.get_attr(node, "type");
    let lang_attr = state.dom.get_attr(node, "language");
    let kind = script_type(kind_attr.as_deref(), lang_attr.as_deref());
    if JAVASCRIPT_TYPES
        .iter()
        .any(|known| kind.eq_ignore_ascii_case(known))
    {
        let for_onload = for_window_onload(
            state.dom.get_attr(node, "for").as_deref(),
            state.dom.get_attr(node, "event").as_deref(),
        );
        return (classic && for_onload).then_some(Kind::Classic);
    }
    if kind.eq_ignore_ascii_case("module") {
        Some(Kind::Module)
    } else if kind.eq_ignore_ascii_case("importmap") {
        Some(Kind::ImportMap)
    } else {
        None
    }
}

/// Whether a classic script's old `for` and `event` let it run: only one for the window's load,
/// when it has both.
fn for_window_onload(target: Option<&str>, event: Option<&str>) -> bool {
    let (Some(target), Some(event)) = (target, event) else {
        return true;
    };
    let trim = |text: &str| {
        text.trim_matches(['\t', '\n', '\x0c', '\r', ' '])
            .to_owned()
    };
    let event = trim(event);
    trim(target).eq_ignore_ascii_case("window")
        && (event.eq_ignore_ascii_case("onload") || event.eq_ignore_ascii_case("onload()"))
}

/// The type a script's `type` and `language` give it: JavaScript when both say nothing, `type`
/// without the ASCII white space around it, or else `text/` and the language.
fn script_type(kind: Option<&str>, language: Option<&str>) -> String {
    match (kind, language) {
        (Some(""), _) | (None, Some("") | None) => "text/javascript".to_owned(),
        (Some(kind), _) => kind
            .trim_matches(|c| matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' '))
            .to_owned(),
        (None, Some(language)) => format!("text/{language}"),
    }
}

/// The JavaScript MIME types, which a classic script's type must be, whole, in any case.
const JAVASCRIPT_TYPES: &[&str] = &[
    "application/ecmascript",
    "application/javascript",
    "application/x-ecmascript",
    "application/x-javascript",
    "text/ecmascript",
    "text/javascript",
    "text/javascript1.0",
    "text/javascript1.1",
    "text/javascript1.2",
    "text/javascript1.3",
    "text/javascript1.4",
    "text/javascript1.5",
    "text/jscript",
    "text/livescript",
    "text/x-ecmascript",
    "text/x-javascript",
];

fn read(state: &State, node: NodeId) -> Option<Prepared> {
    let kind = kind_of(state, node)?;
    let src = state
        .dom
        .get_attr(node, "src")
        .filter(|s| !s.trim().is_empty());
    let resolved = src
        .as_ref()
        .and_then(|s| state.parse_url_for(node, s.trim_ascii()).ok());
    let has = |name: &str| state.dom.get_attr(node, name).is_some();
    let raw_text = state.dom.text_content(node);
    let text = strip_cdata(&raw_text);
    Some(Prepared {
        kind,
        bad_src: src.is_some() && resolved.is_none(),
        src: resolved,
        text,
        is_async: has("async"),
        defer: has("defer"),
    })
}

/// Unwraps a leading/trailing XML `<![CDATA[...]]>` section when an XHTML/XML document's
/// `<script>` element was parsed through the HTML parser.
fn strip_cdata(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        return inner.to_owned();
    }
    text.to_owned()
}

/// A `<script>` the parser has just completed. One with nothing to run (no `src`, no text) or
/// of no script type is not started after all, as HTML's "prepare the script element" returns
/// before it marks it: text or a type given later make it run.
pub(super) fn parsed(doc: &Document, runtime: &mut verve::Runtime, node: NodeId) {
    let (prepared, main) = {
        let mut state = doc.state.borrow_mut();
        // Those of a sandboxed frame stay as they are: started, never run.
        if !state.runs_scripts(node) {
            return;
        }
        let prepared = read(&state, node);
        let empty = state.dom.get_attr(node, "src").is_none()
            && prepared.as_ref().is_none_or(|p| p.text.is_empty());
        if prepared.is_none() || empty {
            state.dom.unmark_started(node);
        }
        let main = state.dom.node_document(node) == state.dom.document;
        (prepared.filter(|_| !empty), main)
    };
    let Some(prepared) = prepared else { return };
    if prepared.kind == Kind::ImportMap {
        // A frame's import map would be its realm's own: frames keep none yet.
        if main {
            import_map(doc, runtime, &prepared.text);
        }
        return;
    }
    schedule(runtime.context(), node, prepared, true);
    // HTML's "clean up after running script": the microtasks of a script the parser ran are done
    // before the next one starts.
    runtime.run_microtasks();
}

/// What a batch of subtrees that joined the document holds for the page to load.
#[derive(Default)]
struct Found {
    scripts: Vec<NodeId>,
    links: Vec<NodeId>,
    /// `<style>`s that joined, or whose text changed: each has a new sheet.
    styles: Vec<NodeId>,
    images: Vec<NodeId>,
}

/// The roots none of whose ancestors is also among them: a subtree is walked once.
fn outermost(state: &State, roots: &[NodeId]) -> Vec<NodeId> {
    let set: std::collections::HashSet<NodeId> = roots.iter().copied().collect();
    let inside = |root: NodeId| {
        let mut at = state.dom.parent(root);
        while let Some(node) = at {
            if set.contains(&node) {
                return true;
            }
            at = state.dom.parent(node);
        }
        false
    };
    let mut seen = std::collections::HashSet::new();
    roots
        .iter()
        .copied()
        .filter(|root| !inside(*root) && seen.insert(*root))
        .collect()
}

fn collect(state: &State, roots: &[NodeId]) -> Found {
    let mut found = Found::default();
    // What joins a script that has not started is its text changing: it is prepared again.
    for root in roots {
        if let Some(parent) = state.dom.parent(*root)
            && state.dom.get(parent).and_then(|n| n.tag()) == Some("script")
            && !state.dom.is_started(parent)
            && state.dom.is_connected(parent)
            && state.runs_scripts(parent)
            && !state.dom.in_template(parent)
            && !found.scripts.contains(&parent)
        {
            found.scripts.push(parent);
        }
        if let Some(parent) = state.dom.parent(*root)
            && state.dom.get(parent).and_then(|n| n.tag()) == Some("style")
            && state.dom.is_connected(parent)
            && !found.styles.contains(&parent)
        {
            found.styles.push(parent);
        }
    }
    let nodes = outermost(state, roots)
        .into_iter()
        .flat_map(|root| state.dom.shadow_including_tree(root))
        .filter(|id| !state.dom.in_template(*id));
    for id in nodes {
        match state.dom.get(id).and_then(|n| n.tag()) {
            // Those of a document no window shows, or of a sandboxed frame, do not run.
            Some("script")
                if !state.dom.is_started(id)
                    && state.dom.is_connected(id)
                    && state.runs_scripts(id) =>
            {
                found.scripts.push(id)
            }
            Some("link") if state.dom.is_connected(id) => found.links.push(id),
            Some("style") if state.dom.is_connected(id) && !found.styles.contains(&id) => {
                found.styles.push(id)
            }
            // An image in the page is asked for as it joins it.
            Some("img") => found.images.push(id),
            _ => {}
        }
    }
    found
}

/// Subtrees that joined the document: the `<script>`s and `<link>`s in them that no parser read
/// are the page's to load now.
pub(crate) fn connected(context: &mut Context, roots: &[NodeId]) {
    super::handlers::connected(context, roots);
    let found = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if !state.load.active {
            return;
        }
        let found = collect(&state, roots);
        for image in &found.images {
            crate::canvas::sync_image(&mut state, *image);
        }
        found
    };
    for node in found.scripts {
        prepare(context, node);
    }
    for node in found.links {
        super::sheets::discover(context, node);
    }
    for node in found.styles {
        super::sheets::style_updated(context, node);
    }
}

/// HTML's "prepare the script element", for a script the page put in: one with nothing to run
/// is left for when it has (`s.src = …`, `s.text = …`), and one that runs is started once.
fn prepare(context: &mut Context, node: NodeId) {
    let prepared = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if state.dom.is_started(node) {
            return;
        }
        let prepared = read(&state, node);
        let runs = prepared.as_ref().is_some_and(|p| {
            p.kind != Kind::ImportMap && (p.src.is_some() || p.bad_src || !p.text.is_empty())
        });
        if !runs {
            return;
        }
        state.dom.mark_started(node);
        state.load.forced.insert(node);
        prepared
    };
    if let Some(prepared) = prepared {
        schedule(context, node, prepared, false);
    }
}

/// Puts a script where it runs: now, after the parse, or when it has arrived.
fn schedule(context: &mut Context, node: NodeId, prepared: Prepared, parser: bool) {
    let module = prepared.kind == Kind::Module;
    let Some(url) = prepared.src else {
        if prepared.bad_src {
            return fire_on(context, node, "error");
        }
        if prepared.text.is_empty() {
            return;
        }
        if !module && !parser {
            // A script put in the page runs as it is put in.
            let name = inline_name(context, node);
            let keep = kept(false);
            return run_classic(context, node, &prepared.text, &name, false, keep);
        }
        if !module && parser && sheets_waited_for(context, node) == 0 {
            // The parser runs an inline script where it stands.
            let name = inline_name(context, node);
            let keep = kept(false);
            return run_classic(context, node, &prepared.text, &name, true, keep);
        }
        let flow = match (module, prepared.is_async) {
            (false, _) => Flow::Blocking,
            (true, true) => Flow::Async,
            (true, false) => Flow::Defer,
        };
        return push(
            context,
            node,
            flow,
            module,
            None,
            prepared.text,
            if module {
                Status::Fetching
            } else {
                Status::Ready
            },
        );
    };
    let flow = match (parser, module, prepared.is_async, prepared.defer) {
        (_, _, true, _) => Flow::Async,
        (true, false, false, false) => Flow::Blocking,
        (true, ..) => Flow::Defer,
        (false, ..) if shared(context).borrow().load.ordered.contains(&node) => Flow::Ordered,
        (false, ..) => Flow::Async,
    };
    push(
        context,
        node,
        flow,
        module,
        Some(url.clone()),
        String::new(),
        Status::Fetching,
    );
    if !module {
        // With `crossorigin`, a script of another origin runs only as the server allows.
        let attribute = shared(context).borrow().dom.get_attr(node, "crossorigin");
        let cors = super::CorsMode::of_attribute(attribute.as_deref());
        let to = (url, Destination::Script);
        net::start_as(
            context,
            to,
            Vec::new(),
            (cors, Some(node)),
            Wait::Script(node),
        );
    }
}

/// The sheets still coming that a script of `node`'s document waits for: the window's
/// document's; a frame's scripts wait for none.
fn sheets_waited_for(context: &Context, node: NodeId) -> usize {
    let state = shared(context);
    let state = state.borrow();
    if state.dom.node_document(node) == state.dom.document {
        state.load.blocking_sheets
    } else {
        0
    }
}

fn push(
    context: &mut Context,
    node: NodeId,
    flow: Flow,
    module: bool,
    url: Option<Url>,
    text: String,
    status: Status,
) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let home = state.dom.node_document(node);
    state.load.scripts.push(Script {
        node,
        home,
        flow,
        module,
        url,
        text,
        status,
    });
    drop(state);
    if module {
        modules::begin(context, node);
    }
}

/// A classic script's source has come, or has not.
pub(super) fn fetched(doc: &Document, node: NodeId, result: LoadResult) {
    let mut state = doc.state.borrow_mut();
    // Without a byte order mark or a `charset` in its type, the script is in the encoding its
    // element's `charset` names, or else its document's.
    let fallback = (state.dom.get_attr(node, "charset"))
        .and_then(|label| crate::charset::labelled(&label))
        .unwrap_or_else(|| state.dom.encoding_of(node));
    let Some(script) = state.load.scripts.iter_mut().find(|s| s.node == node) else {
        return;
    };
    match result.body {
        Ok(bytes) if result.status < 400 => {
            script.text = crate::charset::read_script(&bytes, result.mime.as_deref(), fallback);
            script.status = Status::Ready;
        }
        _ => script.status = Status::Failed,
    }
}

/// Runs a script that is ready, and tells its element how it went.
pub(super) fn execute(doc: &Document, runtime: &mut verve::Runtime, script: Script) {
    let context = runtime.context();
    if script.status == Status::Failed {
        return fire_on(context, script.node, "error");
    }
    if script.module {
        // A script of a document no window shows any more (its frame went) does not run.
        let home = crate::bind::node::read_dom(context, |dom| dom.node_document(script.node));
        let Ok(Some(world)) = crate::bind::frames::world_for(context, home) else {
            return;
        };
        let apart = std::mem::replace(&mut doc.state.borrow_mut().load.apart, true);
        modules::run(doc, runtime, &script, world);
        doc.state.borrow_mut().load.apart = apart;
    } else {
        let name = script
            .url
            .as_ref()
            .map_or_else(|| inline_name(context, script.node), |url| url.to_string());
        let parser = script.flow == Flow::Blocking;
        let apart = std::mem::replace(&mut shared(context).borrow_mut().load.apart, !parser);
        let keep = kept(script.url.is_some());
        run_classic(context, script.node, &script.text, &name, parser, keep);
        shared(context).borrow_mut().load.apart = apart;
        // Its microtasks are done before `load` is heard.
        runtime.run_microtasks();
        let context = runtime.context();
        if script.url.is_some() {
            fire_on(context, script.node, "load");
        }
    }
    runtime.run_microtasks();
}

/// Whether the code cache keeps a classic script: only external scripts with a `src`, since large
/// inline scripts (such as per-navigation SSR state blobs) vary across loads and are not reused.
fn kept(external: bool) -> bool {
    external
}

/// The name an inline script's errors give: its document's address.
fn inline_name(context: &Context, node: NodeId) -> String {
    let state = shared(context);
    let state = state.borrow();
    state
        .document_url(state.dom.node_document(node))
        .to_string()
}

/// Runs `source` as a classic script of `node`, which `document.currentScript` is meanwhile, in
/// the world of the window of its document, whoever put it there: a preload that inserts one
/// does not run it in its own world, with its own `process` and its imports; a script of a
/// document no window shows any more (its frame went) does not run. A script the parser stopped
/// at (`parser`) is where `document.write` goes in meanwhile, and so is any script it runs in
/// turn.
fn run_classic(
    context: &mut Context,
    node: NodeId,
    source: &str,
    name: &str,
    parser: bool,
    keep: bool,
) {
    let home = crate::bind::node::read_dom(context, |dom| dom.node_document(node));
    let Ok(Some(world)) = crate::bind::frames::world_for(context, home) else {
        return;
    };
    let (before, writing, point) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let state = &mut *state;
        let main = state.dom.document;
        let load = &mut state.load;
        let before = load.current_script.replace(node);
        // The parser of the script's own document, the window's or a frame's.
        let (writing, point) = match load.reading(home, main) {
            Some((reader, writing)) => {
                let was = *writing;
                *writing |= parser;
                let point = match reader.as_mut() {
                    Some(reader) if parser => Some(reader.enter_script()),
                    _ => None,
                };
                (Some(was), point)
            }
            None => (None, None),
        };
        (before, writing, point)
    };
    let result = verve::in_world(context, world, |context| {
        // `Context::eval`, in two steps to time them. The code cache, if the runtime has one,
        // reads the compiled script back (`verve::classic_script`); its key has the global scope
        // of the realm the script compiles in, which here is the main world's.
        let mut timed = verve::timing::scope("classic", || name.to_owned(), source.len());
        let parsed = verve::classic_script(source, name, keep, context);
        if let Some(timed) = timed.as_mut() {
            timed.compiled_last();
        }
        let result = parsed.and_then(|script| {
            let outcome = script.evaluate(context);
            // 经典 `<script>` 顶层只会执行一次；完成后立即释放 `<main>` 字节码与 `FeedbackMetadata`，
            // 防止页面长寿命闭包借 `script_or_module` 把一次性顶层代码块永久钉死在堆中。
            script.release_codeblock();
            outcome
        });
        if let Some(timed) = timed {
            timed.finish();
        }
        result
    });
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let state = &mut *state;
        let main = state.dom.document;
        state.load.current_script = before;
        if let Some((reader, now)) = state.load.reading(home, main) {
            if let Some(writing) = writing {
                *now = writing;
            }
            if let (Some(point), Some(reader)) = (point, reader.as_mut()) {
                reader.leave_script(point);
            }
        }
    }
    if let Err(error) = result {
        // Heard by the script's own window.
        verve::in_world(context, world, |context| uncaught(context, &error, name));
    }
}

/// A script threw: `window` hears an `error` event, and unless a listener took it, the console
/// does.
pub(super) fn uncaught(context: &mut Context, error: &JsError, file: &str) {
    let taken = verve::reporting(context, |context| tell_window(context, error, file));
    if taken != Some(true) {
        verve::report_to_console(context, error);
    }
}

/// The runtime's [`verve::ErrorReporter`]: an error nobody caught, which a listener, a timer or
/// a callback threw, is reported to the window as a script's is. Answers whether a listener took
/// it.
pub(crate) fn report_to_window(context: &mut Context, error: &JsError) -> bool {
    tell_window(context, error, "")
}

/// Fires `error` at the window for `error`, thrown in `file`; answers whether a listener
/// canceled it.
fn tell_window(context: &mut Context, error: &JsError, file: &str) -> bool {
    let message = format!("Uncaught {}", verve::describe(context, error));
    let value = error.clone().into_opaque(context).unwrap_or_default();
    let window: JsValue = context.global_object().into();
    let init = [
        ("message", js_text(&message)),
        ("filename", js_text(file)),
        ("error", value),
    ];
    let outcome = events::fire(context, &window, "ErrorEvent", "error", &init);
    !heard(context, outcome)
}

fn import_map(doc: &Document, runtime: &mut verve::Runtime, text: &str) {
    let (base, late) = {
        let state = doc.state.borrow();
        (state.base_url(), state.load.module_scripts_started > 0)
    };
    // A map after the first module script has nothing to rewrite.
    if late {
        return;
    }
    match verve::ImportMap::parse(text, &base) {
        Ok(map) => {
            for warning in map.warnings() {
                let message = format!("Ignored an import map entry: {warning}");
                verve::console_line(runtime.context(), verve::Level::Warn, message);
            }
            // A second map adds to the first.
            let mut state = doc.state.borrow_mut();
            let map = match state.load.import_map.take() {
                Some(mut first) => {
                    first.merge(map);
                    first
                }
                None => map,
            };
            state.load.import_map = Some(map.clone());
            drop(state);
            runtime.set_import_map(Some(map));
        }
        Err(message) => {
            let error = verve::native::type_error(format!("Invalid import map: {message}"));
            verve::report(runtime.context(), &error);
        }
    }
}

/// Fires `kind` at `node`, as a page's own doing.
pub(super) fn fire_on(context: &mut Context, node: NodeId, kind: &str) {
    let outcome = events::fire_at(context, node, "Event", kind, &[], true);
    heard(context, outcome);
}

pub(super) fn fire_on_document(context: &mut Context, kind: &str, bubbles: bool) {
    let document = shared(context).borrow().dom.document;
    let init = [("bubbles", bubbles.into())];
    let outcome = events::fire_at(context, document, "Event", kind, &init, true);
    heard(context, outcome);
}

pub(super) fn fire_on_window(context: &mut Context, kind: &str) {
    let window: JsValue = context.global_object().into();
    let outcome = events::fire(context, &window, "Event", kind, &[]);
    heard(context, outcome);
}

/// Whether the event was left alone; a listener that threw has it reported, as the page's own.
pub(super) fn heard(context: &mut Context, outcome: boa_engine::JsResult<bool>) -> bool {
    outcome.unwrap_or_else(|error| {
        verve::report(context, &error);
        true
    })
}

/// `script.async`: setting it false asks for the order the scripts were put in the page in.
pub(crate) fn install(context: &mut Context) -> boa_engine::JsResult<()> {
    let prototype = crate::state::class_prototype(context, "HTMLScriptElement");
    let accessors: &[Accessor] = &[("async", Some(async_get), Some(async_set))];
    extend_prototype(context, &prototype, &[], accessors)
}

fn async_get(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> boa_engine::JsResult<JsValue> {
    let node = node_of(this)?;
    let state = shared(context);
    let state = state.borrow();
    // A script made by a page is "force async" until it says otherwise.
    let forced = !state.load.ordered.contains(&node)
        && (state.load.forced.contains(&node) || !state.dom.is_started(node));
    Ok((forced || state.dom.get_attr(node, "async").is_some()).into())
}

fn async_set(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> boa_engine::JsResult<JsValue> {
    let node = node_of(this)?;
    let on = args.first().is_some_and(JsValue::to_boolean);
    if on {
        shared(context).borrow_mut().load.ordered.remove(&node);
        with_dom(context, |dom| dom.set_attr(node, "async", ""));
    } else {
        with_dom(context, |dom| dom.remove_attr(node, "async"));
        shared(context).borrow_mut().load.ordered.insert(node);
    }
    Ok(JsValue::undefined())
}

/// What `document.write` makes of `markup`. While a parser-inserted script runs, it is read at
/// the insertion point, and the scripts in it run before the call returns. From a script that
/// does not hold the parser (`async`, `defer`, a module) it is ignored, as Chromium ignores it,
/// and so it is from a timer while the page is read. So it is for a frame's document, which its
/// own parser reads. Answers whether `doc` was being read.
pub(crate) fn write(context: &mut Context, doc: NodeId, markup: &str) -> bool {
    let state = shared(context);
    let writing = {
        let mut state = state.borrow_mut();
        let state = &mut *state;
        let apart = state.load.apart;
        let main = state.dom.document;
        if !state.load.active {
            return false;
        }
        let Some((parser, writing)) = state.load.reading(doc, main) else {
            return false;
        };
        if parser.is_none() && !apart {
            return false;
        }
        let writing = *writing && !apart;
        if let (true, Some(parser)) = (writing, parser.as_mut()) {
            parser.insert(markup);
        }
        writing
    };
    if writing {
        write_now(context, doc);
    } else {
        let message = "Failed to execute 'write' on 'Document': It isn't possible to write into a document from an asynchronously-loaded external script unless it is explicitly opened.";
        verve::console_line(context, verve::Level::Warn, message.to_owned());
    }
    true
}

/// Reads what was written to `doc`, up to a script that has to be waited for.
fn write_now(context: &mut Context, doc: NodeId) {
    loop {
        let parser = {
            let state = shared(context);
            let mut state = state.borrow_mut();
            let state = &mut *state;
            let main = state.dom.document;
            let waits =
                (state.load.scripts.iter()).any(|s| s.flow == Flow::Blocking && s.home == doc);
            match state.load.reading(doc, main) {
                Some((parser, _)) if !waits => parser.take(),
                _ => None,
            }
        };
        let Some(mut parser) = parser else {
            return;
        };
        let step = with_dom(context, |dom| parser.step_inserted(dom));
        {
            let state = shared(context);
            let mut state = state.borrow_mut();
            let state = &mut *state;
            let main = state.dom.document;
            if let Some((reader, _)) = state.load.reading(doc, main) {
                *reader = Some(parser);
            }
        }
        let Step::Script(node) = step else { return };
        let prepared = read(&shared(context).borrow(), node);
        if let Some(prepared) = prepared.filter(|p| p.kind != Kind::ImportMap) {
            schedule(context, node, prepared, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(kind: Option<&str>, language: Option<&str>) -> bool {
        let kind = script_type(kind, language);
        JAVASCRIPT_TYPES
            .iter()
            .any(|known| kind.eq_ignore_ascii_case(known))
    }

    #[test]
    fn a_script_runs_when_its_type_is_javascript_whole() {
        assert!(runs(None, None));
        assert!(runs(Some(""), Some("vbscript")));
        assert!(runs(None, Some("")));
        assert!(runs(Some("\tAPPLICATION/X-JavaScript\n"), None));
        assert!(runs(None, Some("JavaScript1.5")));
        assert!(!runs(Some(" "), None));
        assert!(!runs(Some("text/javascript1.6"), None));
        assert!(!runs(Some("text/javascript\0"), None));
        assert!(!runs(Some("text/javascript; charset=utf-8"), None));
        assert!(!runs(Some("javascript"), None));
        assert!(!runs(None, Some(" javascript")));
        assert!(!runs(Some("\u{a0}text/javascript"), None));
        assert!(for_window_onload(None, Some("onclick")));
        assert!(for_window_onload(Some(" WINDOW "), Some("onload()")));
        assert!(!for_window_onload(Some("w\u{130}ndow"), Some("onload")));
        assert!(!for_window_onload(Some("window"), Some("onclick")));
    }
}
