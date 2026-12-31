//! What an embedder puts in place of this runtime's defaults. Each method here changes one thing
//! about a realm — the process it says it is, the files it reads, where its console goes — and
//! nothing runs unless an embedder calls it, so a realm that never does is the one `verve run`
//! and the plugin host have always had.

use std::path::{Path, PathBuf};
use std::rc::Rc;

#[cfg(feature = "node")]
use boa_engine::JsResult;
use boa_engine::{Context, JsValue};

use crate::esm::{ImportBase, ModuleRules};
#[cfg(feature = "node")]
use crate::native;
use crate::vfs;
use crate::{ImportMap, WorldId};
use crate::{Level, ModuleMaker, Runtime, navigator, shared};
#[cfg(feature = "node")]
use crate::{ProcessInfo, process};

/// Where a console line came from, when the runtime knows: the file it was written in, and the
/// line and column in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourcePos {
    /// The file it was written in, as the runtime names it.
    pub file: String,
    /// The line in that file, counting from 1.
    pub line: u32,
    /// The column in that line, counting from 1.
    pub column: u32,
}

/// [`Runtime::set_world_modules`], from code that has only the context.
pub fn set_world_modules(context: &Context, world: WorldId, rules: ModuleRules) {
    shared(context).esm.set_world_rules(world, rules);
}

/// What a host gives the realm of every worker a realm starts beyond the runtime's own — the
/// web platform's classes a page's workers have, `XMLHttpRequest` say — run on the worker's
/// thread once its realm is made and before its script. It is given the worker's own address
/// (`None` for one made from a path); what it answers wrong is written to the page's console.
/// See [`Runtime::set_worker_setup`].
pub type WorkerSetup = fn(&mut Runtime, Option<&url::Url>) -> Result<(), String>;

/// Node's globals: what a realm without Node does not have, and what a page's embedder takes
/// off the page when it has none. See [`Runtime::set_workers_node`].
pub const NODE_GLOBALS: [&str; 5] = [
    "process",
    "Buffer",
    "global",
    "setImmediate",
    "clearImmediate",
];

/// What a host is told of each console line as it is written; see
/// [`Runtime::set_console_sink`]. The third argument is the line's position, when there is one: where
/// the script that called the console is, or where an uncaught error was thrown. An uncaught
/// error's text has no frames in it when its position is given.
pub type ConsoleSink = Box<dyn Fn(Level, &str, Option<&SourcePos>)>;

/// The source of a module at one of the host's own addresses (`app://`, `https://`), from what
/// the host has fetched already; `None` when it has none for that address. See
/// [`Runtime::set_module_source`].
pub type ModuleSource = Rc<dyn Fn(&url::Url) -> Option<Rc<str>>>;

/// Starts an asynchronous host fetch for a dynamically imported module URL (`import(expr)`).
/// Returns `true` when the host took ownership of fetching the module graph (and will later call
/// [`Runtime::finish_dynamic_import`] with `id`), or `false` when the full dependency graph is
/// already available synchronously in [`ModuleSource`].
pub type DynamicModuleFetcher = Rc<dyn Fn(url::Url, u64) -> bool>;

/// What a worker script fetch is for: `SameOrigin` for a worker's entry script or an ES module
/// dependency (must stay on the page's origin after redirects); `Classic` for `importScripts()`
/// (fetched `no-cors`: cross-origin addresses and redirects are allowed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerScriptKind {
    SameOrigin,
    Classic,
}

/// A fetched worker script: its text, and its final address after any redirect (when known).
#[derive(Clone, Debug)]
pub struct FetchedWorkerScript {
    pub text: String,
    pub url: Option<url::Url>,
}

impl From<String> for FetchedWorkerScript {
    fn from(text: String) -> Self {
        Self { text, url: None }
    }
}

/// Fetches the script of a worker at one of the host's own addresses (`app://`, `https://`).
/// The answer comes later, on the realm's thread, through the [`WorkerScript`]. See
/// [`Runtime::set_worker_host`].
pub type WorkerSource = Rc<dyn Fn(&url::Url, WorkerScriptKind, WorkerScript)>;

/// What a [`WorkerSource`] calls with the fetched script, or with why there is none.
pub type WorkerScript = Box<dyn FnOnce(Result<FetchedWorkerScript, String>)>;

/// What `new Worker(url)` asks of the host that owns the page: where the document is, what an
/// origin is, and how to fetch a script from the host's own addresses.
#[derive(Clone)]
pub struct WorkerHost {
    /// The document's address now, or `None` while it has none. A worker's address is resolved
    /// against it. The page's own `location` is not asked: a script can replace it.
    pub document: Rc<dyn Fn() -> Option<url::Url>>,
    /// The origin of an address as `location.origin` writes it: `scheme://host[:port]` for an
    /// address with an origin, `"null"` for an opaque one. The host knows which of its custom
    /// schemes have one.
    pub origin: Rc<dyn Fn(&url::Url) -> String>,
    /// Fetches the script at an address of the document's own origin.
    pub source: WorkerSource,
}

/// Where the script that called the console is: the newest frame running JavaScript.
pub(crate) fn call_site(context: &Context) -> Option<SourcePos> {
    let at = context.stack_trace().next()?.position();
    let boa_engine::vm::SourcePath::Path(file) = at.path else {
        return None;
    };
    let position = at.position?;
    Some(SourcePos {
        file: file.display().to_string(),
        line: position.line_number(),
        column: position.column_number(),
    })
}

/// `value` as `util.inspect(value)` shows it, with the realm's own `util.inspect.defaultOptions`
/// (a string keeps its quotes, as in a REPL) — for a host that shows a value to a person without
/// handing it over (an inspector's console). A value whose own inspect function throws is shown
/// plainly rather than lost.
pub fn inspect_value(context: &mut Context, value: &JsValue) -> String {
    // Unlike `util.format`, which `console.log` uses, `inspect` keeps a string's quotes.
    let shown = crate::util::default_options(context)
        .and_then(|options| crate::util::inspect(value, &options, context));
    shown.unwrap_or_else(|_| crate::print(value))
}

impl Runtime {
    /// Makes `process` what this realm is: an Electron main process, a renderer, a utility —
    /// what [`ProcessInfo`] describes, from `type` and `title` to what `exit` and an uncaught
    /// error do here. It takes effect at once, on the `process` this realm already has; the
    /// default is the plugin host's shape, unchanged.
    ///
    /// # Errors
    ///
    /// A property of `process` that could not be written.
    #[cfg(feature = "node")]
    pub fn set_process_info(&mut self, info: ProcessInfo) -> JsResult<()> {
        *shared(&self.context).process.borrow_mut() = info.clone();
        let process = native::global(&mut self.context, "process").unwrap_or_default();
        match process.as_object() {
            Some(process) => process::apply(&mut self.context, &process, &info),
            None => Ok(()),
        }
    }

    /// Reads and writes through `overlay` — a packed `app.asar`, or whatever else the embedder
    /// keeps out of the disk's sight — or, with `None`, the disk alone. Every `fs` entry point,
    /// `require` and the ES module loader go through it from the next call on; files already
    /// open stay as they are. See [`vfs::Overlay`].
    pub fn set_vfs(&mut self, overlay: Option<std::sync::Arc<dyn vfs::Overlay>>) {
        #[cfg(feature = "node")]
        let holds = overlay.is_some();
        let state = shared(&self.context);
        state.vfs.borrow_mut().overlay = overlay;
        state.esm.clear_manifest_cache();
        // `process.noAsar` exists where there is something for it to put aside. Only a
        // `process` that cannot be changed refuses, and then the embedder still has
        // `set_no_asar`.
        #[cfg(feature = "node")]
        let _ = if holds {
            process::expose_no_asar(&mut self.context)
        } else {
            process::hide_no_asar(&mut self.context)
        };
    }

    /// Puts the overlay aside, as `process.noAsar = true` does in Electron (and does here, on a
    /// realm that has an overlay): what is read from now on comes from the disk alone, whatever
    /// [`Runtime::set_vfs`] set.
    pub fn set_no_asar(&mut self, on: bool) {
        let state = shared(&self.context);
        state.vfs.borrow_mut().no_asar = on;
        state.esm.clear_manifest_cache();
    }

    /// Where a file only the virtual filesystem holds can be read by something that is not this
    /// runtime — a program `child_process` runs, a native module; `None` when the disk has it.
    pub fn materialize(&self, path: &Path) -> Option<std::io::Result<PathBuf>> {
        vfs::View::of(&self.context).materialize(path)
    }

    /// Makes `require(name)` answer what `make` makes, the first time it is required — for a
    /// module as large as `electron`, which a program that never reaches for it should not pay
    /// for. What it makes is kept, as [`Runtime::define_builtin`]'s is; a later
    /// [`Runtime::define_builtin`] of the same name replaces it for the next require.
    pub fn define_builtin_lazy(&mut self, name: &str, make: ModuleMaker) {
        shared(&self.context)
            .lazy
            .borrow_mut()
            .insert(name.to_owned(), make);
    }

    /// Sends each console line to `sink` as it is written, instead of keeping it for
    /// [`Runtime::take_console`]: how a renderer passes its console to the main process without
    /// being polled. `None` keeps them again. A sink set is also where an uncaught error's line
    /// goes, so the host sees it with the rest.
    pub fn set_console_sink(&mut self, sink: Option<ConsoleSink>) {
        let kept: Option<crate::ConsoleSinkRc> = sink.map(Rc::from);
        *shared(&self.context).console_sink.borrow_mut() = kept;
    }

    /// The user agent `navigator` answers, whole: Electron's renderers carry their application's
    /// name in theirs (`... Chrome/142.0.7444.59 Electron/39.2.0 MyApp/1.0 Safari/537.36`). Set
    /// before the navigator is first read or after; either way it answers this from now on.
    pub fn set_user_agent(&mut self, agent: String) {
        navigator::set_user_agent(&mut self.context, agent);
    }

    /// Lets modules come from the host's own addresses. `source` answers, from the host's own
    /// cache (the host fetches a module graph before it runs, a browser tab's way), the text of
    /// the module at an address that is none of `file:`, `data:`, `blob:` or `node:`; an
    /// address it answers for is loadable by `import` and `import()`, its relative imports
    /// resolve against it as a page's do, and `import.meta.url` is that address. An address it
    /// has nothing for is `ERR_MODULE_NOT_FOUND`. `None` takes the hook away.
    pub fn set_module_source(&mut self, source: Option<ModuleSource>) {
        shared(&self.context).esm.set_source_hook(source);
    }

    /// Registers an asynchronous host fetcher for dynamic `import()` targets whose URL is hosted
    /// (`http:`, `https:`, custom app schemes) and not yet present in [`ModuleSource`]. `None`
    /// disables asynchronous dynamic imports (falling back to synchronous rejection).
    pub fn set_dynamic_module_fetcher(&mut self, fetcher: Option<DynamicModuleFetcher>) {
        shared(&self.context).esm.set_dynamic_fetcher(fetcher);
    }

    /// Settles a pending asynchronous dynamic `import()` started by [`DynamicModuleFetcher`].
    /// `Ok(())` loads, links, and evaluates the module from the updated [`ModuleSource`] cache;
    /// `Err(message)` rejects the returned promise with a browser-style `TypeError`.
    pub fn finish_dynamic_import(&mut self, id: u64, outcome: Result<(), String>) {
        let esm = shared(&self.context).esm.clone();
        let Some((token, world)) = esm.take_pending_dynamic(id) else {
            return;
        };
        let prev = self.enter_world(world);
        let completion = match outcome {
            Ok(()) => esm.load_dynamic_target(token.referrer(), token.request(), &mut self.context),
            Err(message) => Err(crate::esm::dynamic_import_error(
                &mut self.context,
                &message,
            )),
        };
        let _ = token.finish(completion, &mut self.context);
        self.run_microtasks();
        let _ = self.enter_world(prev);
    }

    /// Lets `new Worker(url)` take its script from the host's own addresses. The address is
    /// resolved against the document's, as the host says it is. `blob:` and `data:` addresses
    /// are read here; a `file:` one only for a `file:` document, with the read permission. Any
    /// other address must have the document's origin, by the host's own `origin`, else
    /// `SecurityError` is thrown at once (a `file:` document gets an `error` event instead);
    /// one that does is handed to `source`, which answers later: the worker's thread starts then,
    /// with the messages posted meanwhile waiting for it, or the `Worker` gets an `error` event
    /// when the script did not come, or never starts when the page terminated it first. Module
    /// workers (`{ type: 'module' }`) resolve relative static and dynamic imports against the
    /// worker's URL and fetch same-origin dependencies through `source`. `None` takes the hook away.
    #[cfg(feature = "web-worker")]
    pub fn set_worker_host(&mut self, host: Option<WorkerHost>) {
        *shared(&self.context).worker_host.borrow_mut() = host;
    }

    /// Registers a per-world document URL resolver for `new Worker(...)` so multi-frame hosts
    /// (such as `verve-dom`) resolve relative URLs and same-origin checks against the calling
    /// iframe's own document rather than the top-level document.
    #[cfg(feature = "web-worker")]
    pub fn set_worker_world_document(
        &mut self,
        resolver: Option<Rc<dyn Fn(crate::WorldId) -> Option<url::Url>>>,
    ) {
        *shared(&self.context).worker_world_document.borrow_mut() = resolver;
    }

    /// Sets what hears an error nobody caught before the console does: a document's window fires
    /// its `error` event, and a listener that cancels it keeps the error from the console. An
    /// error the reporter's listeners throw goes to the console only. `None` takes it away.
    pub fn set_error_reporter(&mut self, reporter: Option<crate::ErrorReporter>) {
        shared(&self.context).error_reporter.set(reporter);
    }

    /// Says whether the workers this realm starts from now on have Node. The default is `true`,
    /// as `verve run` has it. With `false` a worker is as a page without Node is: none of
    /// [`NODE_GLOBALS`] and no `require`, `import` of the web's kind only (no `node:` module, no
    /// bare name, no `file:` module), and no file it may read or write, whatever this realm's own
    /// grants are, so that a page whose own realm keeps Node for a preload cannot hand it to a
    /// worker. With `true` the worker's files are this realm's, a refusal of `file:` modules is
    /// inherited, and the worker has a global `require`. Workers of such a worker are the same.
    #[cfg(feature = "web-worker")]
    pub fn set_workers_node(&mut self, on: bool) {
        shared(&self.context).workers_node.set(on);
    }

    /// Says what the realm of every worker this realm starts from now on is set up with (see
    /// [`WorkerSetup`]); `None`, the default, for the runtime's own alone. Workers of such a
    /// worker are the same.
    #[cfg(feature = "web-worker")]
    pub fn set_worker_setup(&mut self, setup: Option<WorkerSetup>) {
        shared(&self.context).worker_setup.set(setup);
    }

    /// Says whether the page this realm runs may load local files as modules. With `false`,
    /// every `file:` module address is refused — an entry, a static `import`, an `import()`, an
    /// import map's target — whoever the importer is, with Chromium's `TypeError`: Electron's
    /// rule that a page whose own address is not a `file:` one cannot read the disk. The
    /// default is `true`, and `verve run` is untouched.
    pub fn set_local_modules(&mut self, allowed: bool) {
        shared(&self.context).esm.refuse_local(!allowed);
    }

    /// Applies an import map to every `import` and `import()` of this realm, before its own
    /// resolution; `None` takes it away. See [`ImportMap::parse`].
    pub fn set_import_map(&mut self, map: Option<ImportMap>) {
        shared(&self.context).esm.set_import_map(map);
    }

    /// Makes every `import` and `import()` of this realm resolve the web's way, whoever the
    /// importer is — a `file:`, `data:` or `blob:` module as much as a hosted one: addresses
    /// relative to the importer or whole, bare specifiers only through the import map, no
    /// Node builtins, no `node_modules`, no CommonJS. A page without `nodeIntegration` has
    /// no Node; the default is off, and `verve run` is untouched. The `file:` modules such a
    /// realm may load (see [`Runtime::set_local_modules`]) are the document's own, so they are
    /// read without the filesystem grants: pair this with a narrow `fs_read` only where
    /// `set_local_modules(false)` is set too, or the grants will not hold a module import.
    pub fn set_web_modules(&mut self, on: bool) {
        shared(&self.context).esm.set_web_only(on);
    }

    /// Says how `world` resolves what it imports, whatever the realm's own rules are: a world
    /// an embedder makes starts with the realm's ([`ModuleRules::Page`]), and a page that has
    /// Node would hand it to every numbered world. [`ModuleRules::Web`] makes the world's
    /// `import` and `import()` the web's (no `node:*`, no bare names); [`ModuleRules::Node`]
    /// makes them Node's even where the realm's are the web's (a preload's world), except that
    /// a script with no file of its own (`Runtime::eval` gives none; a `Referrer::Realm`; one of
    /// another realm than the running one; the document's own, as the base answers) may not `import()`
    /// at all: `TypeError: A dynamic import callback was not specified.` The rules are those of
    /// the world that runs the import. [`ModuleRules::Sealed`] is the web's with that
    /// refusal. The document's import map applies to the main world's imports only.
    pub fn set_world_modules(&mut self, world: WorldId, rules: ModuleRules) {
        set_world_modules(&self.context, world, rules);
    }

    /// Says what a relative `import()` resolves against when the importing script has no
    /// address of its own, or is the document's (an inline script): the answer for the importer
    /// (`None` when it has none), or `None` to leave it to the importer's own address and,
    /// without one, the process's working directory. For `import` and `import()` only. A page's
    /// host answers with `document.baseURI`. See [`ImportBase`].
    pub fn set_import_base(&mut self, base: Option<ImportBase>) {
        shared(&self.context).esm.set_import_base(base);
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // A transport keeps a connection busy for each request until it is told to stop it.
        crate::network::fetch::flight::cancel_all(&self.context);
        #[cfg(all(feature = "websocket", not(target_arch = "wasm32")))]
        crate::network::websocket::cancel_all(&self.context);
        crate::addon::shutdown(&mut self.context);
    }
}

/// `VERVE_JIT=0` switches the JIT off, `VERVE_JIT_THRESHOLD=<n>` sets its compile threshold, and
/// `VERVE_JIT_BACKGROUND=0` compiles inline. Boa's `BOA_JIT*` and `BOA_TIER` variables apply first.
#[cfg(feature = "jit")]
pub(crate) fn jit_from_env(context: &mut Context) {
    apply_verve_jit_env(context.jit_options_mut(), |key| std::env::var(key).ok());
}

#[cfg(feature = "jit")]
fn apply_verve_jit_env<F>(options: &mut boa_engine::vm::JitOptions, lookup: F)
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(value) = lookup("VERVE_JIT") {
        let enabled = !matches!(value.trim(), "0" | "off" | "false" | "no");
        options.enabled = enabled;
        if !enabled {
            options.tier = boa_engine::vm::TierMode::T0;
        } else if options.tier == boa_engine::vm::TierMode::T0 {
            options.tier = boa_engine::vm::TierMode::Default;
        }
    }
    if let Some(threshold) =
        lookup("VERVE_JIT_THRESHOLD").and_then(|value| value.trim().parse().ok())
    {
        options.threshold = threshold;
    }
    if let Some(value) = lookup("VERVE_JIT_BACKGROUND") {
        options.background = !matches!(value.trim(), "0" | "off" | "false" | "no");
    }
}

#[cfg(all(test, feature = "jit"))]
mod tests {
    use boa_engine::vm::{JitOptions, TierMode};

    use super::apply_verve_jit_env;

    #[test]
    fn verve_jit_zero_disables_jit_and_sets_t0() {
        let mut options = JitOptions::default();
        apply_verve_jit_env(&mut options, |key| match key {
            "VERVE_JIT" => Some("0".to_string()),
            _ => None,
        });
        assert!(!options.enabled);
        assert_eq!(options.tier, TierMode::T0);
    }

    #[test]
    fn verve_jit_overrides_threshold_background_and_reenables_from_t0() {
        let mut options = JitOptions::default();
        options.apply_tier(TierMode::T0);
        apply_verve_jit_env(&mut options, |key| match key {
            "VERVE_JIT" => Some("1".to_string()),
            "VERVE_JIT_THRESHOLD" => Some("64".to_string()),
            "VERVE_JIT_BACKGROUND" => Some("0".to_string()),
            _ => None,
        });
        assert!(options.enabled);
        assert_eq!(options.tier, TierMode::Default);
        assert_eq!(options.threshold, 64);
        assert!(!options.background);
    }

    #[test]
    fn verve_jit_unset_preserves_boa_tier_mode() {
        let mut options = JitOptions::default();
        options.apply_tier(TierMode::T1Eager);
        apply_verve_jit_env(&mut options, |_| None);
        assert!(options.enabled);
        assert_eq!(options.tier, TierMode::T1Eager);
        assert_eq!(options.threshold, 0);
        assert!(!options.background);
    }
}
