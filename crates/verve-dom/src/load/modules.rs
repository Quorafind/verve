//! Module scripts: the static graph a `<script type="module">` imports is fetched before the
//! script runs, into a cache the kernel's module source hook answers from (a page's modules
//! need the network, and the kernel loads synchronously). `file:` modules need no fetching: the
//! kernel reads them itself, through the same virtual filesystem.

use std::collections::HashSet;
use std::path::Path;

use boa_engine::Context;
use boa_engine::object::builtins::JsPromise;
use url::Url;
use verve::ImportMap;

use super::{CorsMode, Destination, Document, LoadResult, Script, Status, Wait, net, script};
use crate::dom::NodeId;
use crate::state::shared;

/// Whether the kernel reads `url` itself.
fn is_local(url: &Url) -> bool {
    matches!(url.scheme(), "file" | "data" | "blob")
}

/// Who is waiting for a module dependency graph to finish fetching.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Waiter {
    /// A `<script type="module">` element waiting for its graph before execution.
    Script(NodeId),
    /// A runtime dynamic `import(expr)` call identified by the kernel's token id.
    Dynamic(u64),
    /// A `<link rel="modulepreload">` warming the module graph without blocking `load`.
    Preload(NodeId),
}

impl Waiter {
    fn node(self) -> Option<NodeId> {
        match self {
            Self::Script(node) | Self::Preload(node) => Some(node),
            Self::Dynamic(_) => None,
        }
    }

    fn blocks_load(self) -> bool {
        matches!(self, Self::Script(_))
    }

    fn cors(self, context: &Context) -> CorsMode {
        let attribute = self
            .node()
            .and_then(|node| shared(context).borrow().dom.get_attr(node, "crossorigin"));
        // 模块始终走 CORS，未指定 crossorigin 时使用匿名模式。
        match CorsMode::of_attribute(attribute.as_deref()) {
            CorsMode::NoCors => CorsMode::Cors { credentials: false },
            cors => cors,
        }
    }
}

/// Where a module of a graph is.
pub(crate) enum Mod {
    /// Asked for; the waiters for it are in `Load::waiters`.
    Fetching,
    /// Here, and the addresses it imports.
    Done(Vec<Edge>),
    Failed,
}

/// An import of a module: the address, and whether it is a literal `import()`.
#[derive(Clone)]
pub(crate) struct Edge {
    url: Url,
    dynamic: bool,
}

/// A module script starts: its graph is asked for, or it is ready at once.
pub(super) fn begin(context: &mut Context, node: NodeId) {
    let (url, text, map) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.load.module_scripts_started += 1;
        let script = state.load.scripts.iter().find(|s| s.node == node);
        let found = script.map(|s| (s.url.clone(), s.text.clone()));
        let (url, text) = found.unwrap_or_default();
        (url, text, state.load.import_map.clone())
    };
    // An inline module's imports are relative to the document's base address.
    let own = shared(context).borrow().base_url();
    let wanted = match url {
        Some(url) => vec![Edge {
            url,
            dynamic: false,
        }],
        None => edges_of(&text, &own, &map),
    };
    let waiter = Waiter::Script(node);
    shared(context)
        .borrow_mut()
        .load
        .pending
        .entry(waiter)
        .or_default();
    let mut seen = HashSet::new();
    for edge in wanted {
        need(context, waiter, &edge, true, &mut seen);
    }
    ready_if_done(context, waiter);
}

/// Whether `root` and every transitive static dependency it imports are already cached in
/// `state.load.modules` (so a dynamic `import()` can resolve synchronously without network I/O).
pub(super) fn graph_ready(state: &crate::state::State, root: &Url) -> bool {
    let cache = state.load.modules.borrow();
    let mut visited = HashSet::new();
    let mut stack = vec![root.clone()];
    while let Some(url) = stack.pop() {
        if is_local(&url) {
            continue;
        }
        let key = url.to_string();
        if !visited.insert(key.clone()) {
            continue;
        }
        let Some(Mod::Done(edges)) = state.load.mods.get(&key) else {
            return false;
        };
        if !cache.contains_key(&key) {
            return false;
        }
        for edge in edges {
            if !edge.dynamic {
                stack.push(edge.url.clone());
            }
        }
    }
    true
}

/// Starts fetching the module graph for a dynamic `import(expr)` target `url`.
pub(super) fn begin_dynamic(context: &mut Context, url: Url, id: u64) {
    let waiter = Waiter::Dynamic(id);
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.load.dyn_urls.insert(id, url.to_string());
        state.load.pending.entry(waiter).or_default();
    }
    let edge = Edge {
        url,
        dynamic: false,
    };
    let mut seen = HashSet::new();
    need(context, waiter, &edge, true, &mut seen);
    ready_if_done(context, waiter);
}

/// Starts non-blocking graph preload for `<link rel="modulepreload" href="...">`.
pub(super) fn preload(context: &mut Context, node: NodeId, url: Url) {
    let waiter = Waiter::Preload(node);
    shared(context)
        .borrow_mut()
        .load
        .pending
        .entry(waiter)
        .or_default();
    let edge = Edge {
        url,
        dynamic: false,
    };
    let mut seen = HashSet::new();
    need(context, waiter, &edge, false, &mut seen);
    ready_if_done(context, waiter);
}

/// The addresses a module's source imports, from the module at `own`.
fn edges_of(source: &str, own: &Url, map: &Option<ImportMap>) -> Vec<Edge> {
    imports_of(source)
        .into_iter()
        .filter_map(|import| {
            resolve(&import.specifier, own, map).map(|url| Edge {
                url,
                dynamic: import.dynamic,
            })
        })
        .collect()
}

/// `waiter`'s graph needs the module at `edge` (and what it imports): it is asked for if nobody
/// has, and waited for if somebody has. `fatal` is whether the graph fails without it.
fn need(
    context: &mut Context,
    waiter: Waiter,
    edge: &Edge,
    fatal: bool,
    seen: &mut HashSet<(String, bool)>,
) {
    // import() 由运行时实际调用时请求。动态回调没有发起元素，无法还原显式
    // use-credentials，只有这类脚本或预加载沿用原有带凭据的预取路径。
    if edge.dynamic && !matches!(waiter.cors(context), CorsMode::Cors { credentials: true }) {
        return;
    }
    let url = &edge.url;
    let fatal = fatal && !edge.dynamic;
    if is_local(url) || !seen.insert((url.to_string(), fatal)) {
        return;
    }
    let key = url.to_string();
    let known = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let cached_source = state.load.modules.borrow().contains_key(&key);
        let mod_state = state.load.mods.get(&key);
        let needs_fetch = match mod_state {
            None => true,
            Some(Mod::Done(_)) if !cached_source => true,
            // Retry failed URLs on a fresh dynamic import / preload rather than poisoning forever.
            Some(Mod::Failed) if !matches!(waiter, Waiter::Script(_)) => true,
            _ => false,
        };
        if needs_fetch {
            state.load.mods.insert(key.clone(), Mod::Fetching);
            state
                .load
                .waiters
                .entry(key.clone())
                .or_default()
                .insert(waiter, fatal);
            state
                .load
                .pending
                .entry(waiter)
                .or_default()
                .insert(key.clone());
            None
        } else {
            match state.load.mods.get(&key) {
                Some(Mod::Fetching) => {
                    let waiting = state.load.waiters.entry(key.clone()).or_default();
                    *waiting.entry(waiter).or_insert(false) |= fatal;
                    state
                        .load
                        .pending
                        .entry(waiter)
                        .or_default()
                        .insert(key.clone());
                    Some(Vec::new())
                }
                Some(Mod::Done(edges)) => Some(edges.clone()),
                Some(Mod::Failed) => {
                    if fatal {
                        state.load.failed_graphs.insert(waiter);
                    }
                    Some(Vec::new())
                }
                None => Some(Vec::new()),
            }
        }
    };
    match known {
        None => {
            let wait = Wait::Module {
                script: waiter.node(),
                url: key,
                blocks_load: waiter.blocks_load(),
            };
            let cors = waiter.cors(context);
            let to = (url.clone(), Destination::Module);
            net::start_as(context, to, Vec::new(), (cors, waiter.node()), wait);
        }
        Some(edges) => {
            for edge in edges {
                need(context, waiter, &edge, fatal, seen);
            }
        }
    }
}

fn set_status(context: &mut Context, node: NodeId, status: Status) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    if let Some(script) = state.load.scripts.iter_mut().find(|s| s.node == node) {
        script.status = status;
    }
}

/// The waiter's graph is in, or has failed, when nothing is left for it to wait for.
fn ready_if_done(context: &mut Context, waiter: Waiter) {
    let (waiting, failed) = {
        let state = shared(context);
        let state = state.borrow();
        let waiting = state
            .load
            .pending
            .get(&waiter)
            .is_some_and(|p| !p.is_empty());
        (waiting, state.load.failed_graphs.contains(&waiter))
    };
    if waiting {
        return;
    }
    match waiter {
        Waiter::Script(node) => {
            set_status(
                context,
                node,
                if failed {
                    Status::Failed
                } else {
                    Status::Ready
                },
            );
        }
        Waiter::Dynamic(id) => {
            let state = shared(context);
            let mut state = state.borrow_mut();
            state.load.pending.remove(&waiter);
            state.load.failed_graphs.remove(&waiter);
            let url = state.load.dyn_urls.remove(&id).unwrap_or_default();
            let outcome = if failed {
                Err(format!(
                    "Failed to fetch dynamically imported module: {url}"
                ))
            } else {
                Ok(())
            };
            state.load.dyn_ready.push((id, outcome));
        }
        Waiter::Preload(_) => {
            let state = shared(context);
            let mut state = state.borrow_mut();
            state.load.pending.remove(&waiter);
            state.load.failed_graphs.remove(&waiter);
        }
    }
}

/// A module of a graph has come: every waiter for it goes on to what it imports, and settles when
/// nothing is left.
pub(super) fn fetched(doc: &Document, runtime: &mut verve::Runtime, url: &str, result: LoadResult) {
    let map = doc.state.borrow().load.import_map.clone();
    let mut edges = Vec::new();
    let mut ok = false;
    if let (Ok(bytes), Ok(asked)) = (result.body, Url::parse(url))
        && result.status < 400
    {
        // What it imports is relative to where it ended up, not to where it was asked for.
        let source: std::rc::Rc<str> = crate::charset::read_module(&bytes).into();
        edges = edges_of(&source, &result.url, &map);
        let state = doc.state.borrow();
        let mut cache = state.load.modules.borrow_mut();
        cache.insert(url.to_owned(), source.clone());
        if result.url != asked {
            cache.insert(result.url.to_string(), source);
            drop(cache);
            drop(state);
            redirected(doc, runtime, url, result.url);
        }
        ok = true;
    }
    let context = runtime.context();
    let waiters: Vec<(Waiter, bool)> = {
        let mut state = doc.state.borrow_mut();
        let found = if ok {
            Mod::Done(edges.clone())
        } else {
            Mod::Failed
        };
        state.load.mods.insert(url.to_owned(), found);
        let waiters = state.load.waiters.remove(url).unwrap_or_default();
        for (waiter, fatal) in &waiters {
            if let Some(pending) = state.load.pending.get_mut(waiter) {
                pending.remove(url);
            }
            if !ok && *fatal {
                state.load.failed_graphs.insert(*waiter);
            }
        }
        waiters.into_iter().collect()
    };
    for (waiter, fatal) in &waiters {
        let mut seen = HashSet::from([(url.to_owned(), *fatal)]);
        for edge in &edges {
            need(context, *waiter, edge, *fatal, &mut seen);
        }
    }
    for (waiter, _) in waiters {
        ready_if_done(context, waiter);
    }
}

/// The module asked for at `asked` was redirected to `found`: whoever imports it gets the one at
/// `found`, so its own imports resolve against that.
fn redirected(doc: &Document, runtime: &mut verve::Runtime, asked: &str, found: Url) {
    let map = {
        let mut state = doc.state.borrow_mut();
        state.load.redirects.insert(asked.to_owned(), found);
        let mut map = state.load.import_map.clone().unwrap_or_default();
        for (from, to) in &state.load.redirects {
            if let Ok(from) = Url::parse(from) {
                map.redirect(&from, to);
            }
        }
        map
    };
    runtime.set_import_map(Some(map));
}

/// Runs a module script whose graph is in, in `world`, its document's window's.
pub(super) fn run(
    doc: &Document,
    runtime: &mut verve::Runtime,
    script: &Script,
    world: verve::WorldId,
) {
    // Its window's world's, whichever world is running when the document gets to it.
    let running = runtime.enter_world(world);
    let mut timed = verve::timing::scope(
        "module-run",
        || script.url.as_ref().map_or_else(String::new, Url::to_string),
        script.text.len(),
    );
    if let Some(timed) = timed.as_mut() {
        timed.running();
    }
    let imported = match &script.url {
        Some(url) => {
            let found = doc.state.borrow().load.redirects.get(url.as_str()).cloned();
            runtime.import_module(found.as_ref().unwrap_or(url).as_str(), None)
        }
        None => {
            let base = {
                let state = doc.state.borrow();
                state.document_base(state.dom.node_document(script.node))
            };
            let mut name = base.clone();
            name.set_fragment(Some(&format!("module-{}", script.node)));
            runtime.load_esm(Path::new(name.as_str()), &script.text)
        }
    };
    runtime.run_microtasks();
    if let Some(timed) = timed {
        timed.finish();
    }
    runtime.enter_world(running);
    let context = runtime.context();
    let rejected = match &imported {
        Ok(promise) => rejection(promise),
        Err(message) => Some(verve::native::type_error(message.clone())),
    };
    match rejected {
        Some(error) => {
            let name = script.url.as_ref().map_or_else(String::new, Url::to_string);
            // A graph that could not be made is the element's `error`; one that threw while it
            // ran was fetched, and is its `load`.
            let broken = graph_failed(&error, context);
            script::uncaught(context, &error, &name);
            if script.url.is_some() {
                script::fire_on(context, script.node, if broken { "error" } else { "load" });
            }
        }
        None if script.url.is_some() => script::fire_on(context, script.node, "load"),
        None => {}
    }
}

/// Whether `error` says the graph could not be made (a module not found, read or parsed)
/// rather than that a module threw when it ran: the first is the element's `error`.
fn graph_failed(error: &boa_engine::JsError, context: &mut Context) -> bool {
    if verve::is_parse_failure(error, context) {
        return true;
    }
    let Ok(value) = error.clone().into_opaque(context) else {
        return false;
    };
    verve::native::get(&value, "code", context)
        .ok()
        .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()))
        .as_deref()
        == Some("ERR_MODULE_NOT_FOUND")
}

/// Why a module's promise was rejected, if it was.
fn rejection(promise: &JsPromise) -> Option<boa_engine::JsError> {
    match promise.state() {
        boa_engine::builtins::promise::PromiseState::Rejected(value) => {
            Some(boa_engine::JsError::from_opaque(value))
        }
        _ => None,
    }
}

/// The address an import of `specifier` from the module at `from` is, when it is one the page
/// can fetch: through the import map, or relative to the importer.
fn resolve(specifier: &str, from: &Url, map: &Option<ImportMap>) -> Option<Url> {
    if let Some(map) = map {
        match map.resolve(specifier, from) {
            Ok(Some(url)) => return Some(url),
            Err(_) => return None,
            Ok(None) => {}
        }
    }
    verve::url_like(specifier, from)
}

/// What a module's source imports with a literal address.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Import {
    pub specifier: String,
    /// A literal `import()`, which fails when it runs rather than keep the module from running.
    pub dynamic: bool,
}

/// What came last in the source, to tell a `/` that divides from one that opens a regular
/// expression.
#[derive(Clone, Copy, PartialEq)]
enum Last {
    /// Nothing, or a punctuator but a closing `)` or `]`: a `/` after it opens a regular
    /// expression.
    Operator,
    /// A name, a number, a string, `)` or `]`: a `/` after it divides.
    Operand,
    /// 控制语句的条件括号结束后可以紧跟正则表达式。
    Control,
    /// 点号后的关键字是属性名，允许其间存在注释。
    Dot,
}

/// Words after which an expression, and so a regular expression, may start.
fn before_expression(word: &str) -> bool {
    matches!(
        word,
        "return"
            | "typeof"
            | "instanceof"
            | "in"
            | "of"
            | "new"
            | "delete"
            | "void"
            | "throw"
            | "case"
            | "do"
            | "else"
            | "yield"
            | "await"
    )
}

/// The specifiers a module's static `import` and `export … from` statements name, and its
/// `import()` of a literal, found by reading its tokens (comments, strings and regular
/// expressions skipped), not by parsing it.
pub(super) fn imports_of(source: &str) -> Vec<Import> {
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    // 每层模板插值各自记录未配对的花括号。复用普通表达式的注释、正则、
    // 字符串与 import() 处理，避免嵌套模板吞掉后续真正的模块依赖。
    let mut holes: Vec<usize> = Vec::new();
    let mut controls = Vec::new();
    let mut at = 0;
    let mut last = Last::Operator;
    while at < bytes.len() {
        match bytes[at] {
            b'/' => (at, last) = scan_slash(source, at, last),
            b'`' => (at, last) = template_chunk(bytes, at + 1, &mut holes),
            b'{' => {
                if let Some(depth) = holes.last_mut() {
                    *depth += 1;
                }
                at += 1;
                last = Last::Operator;
            }
            b'}' if holes.last() == Some(&0) => {
                holes.pop();
                (at, last) = template_chunk(bytes, at + 1, &mut holes);
            }
            b'}' => {
                at += 1;
                last = match holes.last_mut() {
                    Some(depth) => {
                        *depth -= 1;
                        Last::Operand
                    }
                    None => Last::Operator,
                };
            }
            quote @ (b'"' | b'\'') => {
                at = skip_string(bytes, at, quote);
                last = Last::Operand;
            }
            128..=255 if let Some(end) = space_end(source, at) => at = end,
            b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' | 128..=255 => {
                (at, last) = scan_word(source, at, last, &mut found, &mut controls);
            }
            b'0'..=b'9' => {
                at = word_end(source, at);
                last = Last::Operand;
            }
            b'(' => {
                controls.push(last == Last::Control);
                at += 1;
                last = Last::Operator;
            }
            b')' => {
                at += 1;
                last = if controls.pop() == Some(true) {
                    Last::Operator
                } else {
                    Last::Operand
                };
            }
            b']' => {
                at += 1;
                last = Last::Operand;
            }
            // 前缀仍需操作数，后缀仍是操作数。拆成两个运算符会吞掉后面的除法。
            op @ (b'+' | b'-') if bytes.get(at + 1) == Some(&op) => at += 2,
            b'.' if bytes[at..].starts_with(b"...") => {
                at += 3;
                last = Last::Operator;
            }
            b'.' => {
                at += 1;
                last = Last::Dot;
            }
            b if b.is_ascii_whitespace() => at += 1,
            _ => {
                at += 1;
                last = Last::Operator;
            }
        }
    }
    found
}

fn scan_word(
    source: &str,
    at: usize,
    last: Last,
    found: &mut Vec<Import>,
    controls: &mut Vec<bool>,
) -> (usize, Last) {
    let end = word_end(source, at);
    let word = &source[at..end];
    if last == Last::Dot {
        return (end, Last::Operand);
    }
    if matches!(word, "import" | "export")
        && let Some((specifier, dynamic, next)) = statement(source, end, word == "import")
    {
        // 动态导入读到字符串为止，已跨过左括号，右括号仍由外层处理。
        if dynamic {
            controls.push(false);
        }
        found.push(Import { specifier, dynamic });
        return (next, Last::Operand);
    }
    let last = match word {
        "if" | "while" | "for" | "switch" | "catch" | "with" => Last::Control,
        _ if before_expression(word) => Last::Operator,
        _ => Last::Operand,
    };
    (end, last)
}

/// 注释保留前一个词的状态，其他斜杠按表达式位置区分正则和除法。
fn scan_slash(source: &str, at: usize, last: Last) -> (usize, Last) {
    if let Some(end) = comment_end(source, at) {
        return (end, last);
    }
    if last == Last::Operator
        && let Some(end) = regex_end(source.as_bytes(), at)
    {
        return (end, Last::Operand);
    }
    (at + 1, Last::Operator)
}

/// 跳过模板原文，遇到未转义的 `${` 才切回表达式。用显式栈处理任意嵌套。
fn template_chunk(bytes: &[u8], mut at: usize, holes: &mut Vec<usize>) -> (usize, Last) {
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b'\\' => at += 2,
            b'`' => return (at + 1, Last::Operand),
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                holes.push(0);
                return (at + 2, Last::Operator);
            }
            _ => at += 1,
        }
    }
    (bytes.len(), Last::Operand)
}

/// JS 的非 ASCII 空白，含 BOM 和两种行分隔符。
fn space_end(source: &str, at: usize) -> Option<usize> {
    let c = source[at..].chars().next()?;
    (c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')).then_some(at + c.len_utf8())
}

/// 标识符保持完整，避免把非 ASCII 变量末尾的 import 当成关键字。
fn word_end(source: &str, mut at: usize) -> usize {
    // 压缩脚本里标识符非常密集。常见字符只查一次表，非 ASCII 再按字符读。
    const ASCII_WORD: [bool; 256] = {
        let mut table = [false; 256];
        let mut i = 0;
        while i < 128 {
            let b = i as u8;
            table[i] = b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
            i += 1;
        }
        table
    };
    while let Some(&b) = source.as_bytes().get(at) {
        if ASCII_WORD[usize::from(b)] {
            at += 1;
        } else if !b.is_ascii() && space_end(source, at).is_none() {
            at = source.ceil_char_boundary(at + 1);
        } else {
            break;
        }
    }
    at
}

/// The index after the comment that starts at `at`, if one does.
fn comment_end(source: &str, at: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(at) != Some(&b'/') {
        return None;
    }
    match bytes.get(at + 1) {
        Some(b'/') => Some(
            source[at..]
                .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map_or(bytes.len(), |end| at + end),
        ),
        Some(b'*') => Some(
            source[at + 2..]
                .find("*/")
                .map_or(bytes.len(), |end| at + end + 4),
        ),
        _ => None,
    }
}

/// The index after the regular expression literal that starts at `at`, if the `/` opens one: a
/// regular expression ends on its line.
fn regex_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut i = at + 1;
    let mut class = false;
    while let Some(&byte) = bytes.get(i) {
        match byte {
            b'\n' | b'\r' => return None,
            0xe2 if matches!(bytes.get(i + 1..i + 3), Some([0x80, 0xa8 | 0xa9])) => return None,
            b'\\' => i += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return Some(i + 1),
            _ => {}
        }
        i += 1;
    }
    None
}

/// The index after the string literal that starts at `at`.
fn skip_string(bytes: &[u8], at: usize, quote: u8) -> usize {
    let mut i = at + 1;
    while i < bytes.len() && bytes[i] != quote {
        i += if bytes[i] == b'\\' { 2 } else { 1 };
    }
    (i + 1).min(bytes.len())
}

/// Past whitespace and comments.
fn trivia(source: &str, mut at: usize) -> usize {
    let bytes = source.as_bytes();
    loop {
        match bytes.get(at) {
            Some(b) if b.is_ascii_whitespace() => at += 1,
            Some(b)
                if !b.is_ascii()
                    && let Some(end) = space_end(source, at) =>
            {
                at = end
            }
            _ => match comment_end(source, at) {
                Some(end) => at = end,
                None => return at,
            },
        }
    }
}

fn is_quote(byte: Option<&u8>) -> bool {
    matches!(byte, Some(b'"' | b'\''))
}

/// The specifier of the statement whose keyword ends at `from`, whether it is a dynamic
/// `import('…')`, and where it ends. The clause before `from` holds only names, `*`, `,`,
/// braces and (as export names) strings: the first thing else ends the search, so a `from '…'`
/// further on is no part of it.
fn statement(source: &str, from: usize, is_import: bool) -> Option<(String, bool, usize)> {
    let bytes = source.as_bytes();
    let mut at = trivia(source, from);
    if is_import && bytes.get(at) == Some(&b'(') {
        let start = trivia(source, at + 1);
        let (specifier, end) = is_quote(bytes.get(start)).then(|| literal(source, start))??;
        let after = trivia(source, end);
        return matches!(bytes.get(after), Some(b')' | b',')).then_some((specifier, true, end));
    }
    if is_import && is_quote(bytes.get(at)) {
        return literal(source, at).map(|(specifier, end)| (specifier, false, end));
    }
    let mut braces = 0usize;
    let mut closed = false;
    while at < bytes.len() {
        match bytes[at] {
            b'{' => braces += 1,
            b'}' => {
                braces = braces.checked_sub(1)?;
                closed = braces == 0;
            }
            b',' | b'*' => {}
            b'"' | b'\'' if braces > 0 => at = skip_string(bytes, at, bytes[at]) - 1,
            b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' | 128..=255 => {
                let end = word_end(source, at);
                if braces == 0 && &source[at..end] == "from" {
                    let quote = trivia(source, end);
                    return is_quote(bytes.get(quote))
                        .then(|| literal(source, quote))?
                        .map(|(specifier, end)| (specifier, false, end));
                }
                if closed {
                    return None;
                }
                at = end - 1;
            }
            _ => return None,
        }
        at = trivia(source, at + 1);
    }
    None
}

/// The string literal at `at`, and the index after it.
fn literal(source: &str, at: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let end = skip_string(bytes, at, bytes[at]);
    Some((source.get(at + 1..end - 1)?.to_owned(), end))
}

#[cfg(test)]
mod tests {
    use super::imports_of;

    fn specifiers(source: &str) -> Vec<String> {
        imports_of(source)
            .into_iter()
            .map(|import| import.specifier)
            .collect()
    }

    #[test]
    fn the_static_imports_of_a_module_are_found_among_the_rest_of_it() {
        let source = r#"
            import React from "react";
            import { a, b as c } from './a.js';
            import * as ns from '../ns.js'; import './side.js';
            export { x } from "./x.js";
            export * from './all.js';
            // import nope from './comment.js';
            const s = "import nope from './string.js'";
            const lazy = () => import('./lazy.js');
            const computed = () => import(name);
            export { late };
            const later = "from './string.js'";
            export {
                /* from './inside.js' */ kept
            } from './after-comment.js';
            const url = import.meta.url; obj.import = 1;
            export const keep = 1;
        "#;
        assert_eq!(
            specifiers(source),
            [
                "react",
                "./a.js",
                "../ns.js",
                "./side.js",
                "./x.js",
                "./all.js",
                "./lazy.js",
                "./after-comment.js"
            ]
        );
        let kinds: Vec<bool> = imports_of(source).iter().map(|i| i.dynamic).collect();
        assert_eq!(
            kinds,
            [false, false, false, false, false, false, true, false]
        );
    }

    #[test]
    fn nested_templates_preserve_module_edges() {
        let source = r#"
            const f = x => `/${String(`${x}/${x}`)}/a/b`;
            import * as ns from './dep.js';
            const markup = `\`\${import('raw')} ${{
                nested: `text import('fake') ${/[`{}]/.test("}") /* } */ ? import('./lazy.js') : 0}`,
                ratio: 8 / 2
            }.ratio} and more`;
            export { f } from './last.js';
        "#;
        let imports = imports_of(source);
        let actual: Vec<_> = imports
            .iter()
            .map(|i| (i.specifier.as_str(), i.dynamic))
            .collect();
        assert_eq!(
            actual,
            [
                ("./dep.js", false),
                ("./lazy.js", true),
                ("./last.js", false)
            ]
        );
    }

    #[test]
    fn division_in_template_expressions_does_not_hide_imports() {
        for expr in [
            "x++ / 2",
            "x-- / 2",
            "++x / 2",
            "数量 / 2",
            "x\u{a0}/ 2",
            "items.map(x => x) / 2",
            "obj.if(x) / 2",
            "obj. /* property */ while(x) / 2",
            "测试import('./not-a-module')",
            "(() => { if ((x)) /'/.test(''); })()",
            "(() => { while /* test */ (x) /[}']/.test(x--); })()",
        ] {
            let source = format!("const s = `${{{expr}}}`; import './dep.js'");
            assert_eq!(specifiers(&source), ["./dep.js"], "{expr}");
        }
    }

    #[test]
    fn scan_handles_all_js_line_terminators_in_templates() {
        for end in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
            let source = format!("`${{1 // comment{end}}}`; import{end}'./dep.js'");
            assert_eq!(specifiers(&source), ["./dep.js"], "{end:?}");
        }
    }

    #[test]
    fn template_scan_is_iterative_and_tolerates_incomplete_input() {
        let mut deep = "`${".repeat(4096);
        deep.push_str("'value'");
        deep.push_str(&"}`".repeat(4096));
        deep.push_str(";import './final.js'");
        assert_eq!(specifiers(&deep), ["./final.js"]);
        assert!(imports_of("`未完成的模板 ${`内部\\").is_empty());
    }

    #[test]
    fn a_regular_expression_is_no_comment_and_a_division_no_regular_expression() {
        let source = r#"
            const web = /^https?:\/\//.test(x); const lazy = () => import("./chunk.js");
            const half = a / 2; const other = b / 3; import("./two.js");
            const hidden = /[/]import\("\.\/not\.js"\)/; if (y) return /\//.test(z) && import('./last.js');
        "#;
        assert_eq!(specifiers(source), ["./chunk.js", "./two.js", "./last.js"]);
    }
}
