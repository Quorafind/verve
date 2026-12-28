//! Native ECMAScript modules: URL identities, Node packages and synthetic CJS/builtin bridges.

pub(crate) mod shared;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
#[cfg(feature = "node")]
use std::collections::{BTreeSet, HashSet};
use std::future::ready;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, Module, js_string,
    module::{DynamicImportToken, ModuleLoader, ModuleRequest, Referrer},
    object::builtins::{JsFunction, JsPromise},
};
#[cfg(feature = "node")]
use boa_engine::{
    JsValue, module::SyntheticModuleInitializer, property::PropertyKey, script::Script,
};
use url::Url;

use crate::esm_resolve::{self as resolve, Mode};
use crate::fs::sys;
use crate::native::{arg_text, closure, js_text};
use crate::vfs::View;

pub(crate) use shared::{Loaded, clean};

fn module_error(context: &mut Context, message: &str, code: &str) -> JsError {
    if matches!(
        code,
        "ERR_INVALID_MODULE_SPECIFIER"
            | "ERR_UNKNOWN_FILE_EXTENSION"
            | "ERR_INVALID_URL"
            | "ERR_INVALID_FILE_URL_PATH"
            | "ERR_UNKNOWN_MODULE_FORMAT"
            | "ERR_IMPORT_ATTRIBUTE_MISSING"
            | "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED"
            | "ERR_IMPORT_ATTRIBUTE_TYPE_INCOMPATIBLE"
    ) {
        crate::native::coded_type_error(context, message, code)
    } else {
        crate::native::coded_error(context, message, code)
    }
}

/// The `TypeError` a browser throws for a module it cannot find, with Node's code on it.
fn coded_type_error(context: &mut Context, message: &str) -> JsError {
    crate::native::coded_type_error(context, message, "ERR_MODULE_NOT_FOUND")
}

/// Public crate helper for rejecting an asynchronous dynamic `import()` fetch failure.
pub(crate) fn dynamic_import_error(context: &mut Context, message: &str) -> JsError {
    coded_type_error(context, message)
}

/// The property that marks the error of a module that could not be parsed: the fetch of a
/// module graph failed, where an error thrown by a module that ran did not.
const UNPARSED: &str = "verve:unparsed";

/// Whether `error` says a module could not be parsed (and so never ran).
pub fn is_parse_failure(error: &JsError, context: &mut Context) -> bool {
    let Ok(value) = error.clone().into_opaque(context) else {
        return false;
    };
    value.as_object().is_some_and(|object| {
        object
            .has_own_property(JsString::from(UNPARSED), context)
            .unwrap_or(false)
    })
}

/// A parse error, marked as one.
fn unparsed(error: JsError, context: &mut Context) -> JsError {
    let Ok(value) = error.clone().into_opaque(context) else {
        return error;
    };
    if let Some(object) = value.as_object() {
        // The error is as it was but for a property nobody lists; if it cannot be set the
        // error is thrown unmarked, and reads as one the module threw.
        let _ = crate::native::hidden(&object, JsString::from(UNPARSED), true, context);
    }
    JsError::from_opaque(value)
}

/// What the web's rules make of an import under a host's address.
enum Web {
    /// The address to load.
    Url(Url),
    /// The specifier, left for the runtime's own resolution.
    Left(String),
}

/// How a world resolves what it imports: see [`crate::Runtime::set_world_modules`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModuleRules {
    /// The realm's own rules (`set_web_modules`): what a world not told otherwise has.
    #[default]
    Page,
    /// The web's, whatever the realm's are: no `node:*`, no bare name, no `node_modules`.
    Web,
    /// Node's, whatever the realm's are, for a script that has a file of its own; an `import()`
    /// in one that has none is refused, as Chromium refuses it in a world with Node.
    Node,
    /// The web's, and an `import()` from a script that has no file of its own, is of another
    /// realm, or is the document's, is refused as in [`ModuleRules::Node`]: the world of a
    /// preload, which has Node's globals, run into from outside.
    Sealed,
}

/// What a host says an importer's relative specifiers resolve against: see
/// [`crate::Runtime::set_import_base`].
pub type ImportBase = Rc<dyn Fn(Option<&Url>) -> Option<Url>>;

/// Puts the rules the importer's world has back to what they were, when the import is done.
pub(crate) struct Rules<'a> {
    loader: &'a Loader,
    before: (ModuleRules, bool),
}

impl Drop for Rules<'_> {
    fn drop(&mut self) {
        self.loader.rules.set(self.before.0);
        self.loader.foreign.set(self.before.1);
    }
}

#[derive(Default)]
pub(crate) struct Loader {
    /// The rules of each world that was given any.
    world_rules: RefCell<HashMap<crate::WorldId, ModuleRules>>,
    /// The rules of the world whose import is being resolved; [`ModuleRules::Page`] between.
    rules: Cell<ModuleRules>,
    /// Whether the importing script belongs to another realm than the one running the import
    /// (a function with no script of its own takes its caller's): then it has no path to
    /// judge by, as a script run from outside.
    foreign: Cell<bool>,
    /// Where a script without an address of its own, or the document's, resolves against.
    import_base: RefCell<Option<ImportBase>>,
    /// Full serialized URLs, including query and fragment, are the ESM cache keys.
    modules: RefCell<HashMap<String, Module>>,
    sources: RefCell<HashMap<String, String>>,
    formats: RefCell<HashMap<String, bool>>,
    captured_blobs: RefCell<HashMap<String, Vec<u8>>>,
    #[cfg(feature = "node")]
    builtin_names: RefCell<HashMap<String, Vec<JsString>>>,
    #[cfg(feature = "node")]
    requiring: RefCell<HashSet<String>>,
    #[cfg(feature = "node")]
    require_namespaces: RefCell<HashMap<String, JsObject>>,
    conditions: RefCell<Vec<String>>,
    /// What each import resolved to through the resolve hooks, by its referrer and specifier: the
    /// engine asks once while `import()` runs and again to load, and a referrer must get the same
    /// module for the same specifier every time, whatever a hook would answer now.
    #[cfg(feature = "node")]
    hooked: RefCell<HashMap<(String, String), Url>>,
    /// The wrapper a format decision parsed for a CommonJS module no extension or package named,
    /// by the module's path and the digest of the source it was parsed from: the load that
    /// follows runs it from here, so the source is parsed and compiled once rather than once to
    /// decide and once to run. The digest is there because that load may not come — a module
    /// graph that fails to link leaves the wrapper behind — and a file written since must not
    /// run from it.
    #[cfg(feature = "node")]
    cjs_wrappers: RefCell<HashMap<PathBuf, (u64, Script)>>,
    /// Per-realm parsed `package.json` cache keyed by directory path (`None` = absent or
    /// unreadable under current grants). Cleared on permission, VFS, or `fs` write mutations.
    manifests: Rc<RefCell<HashMap<PathBuf, Option<Rc<crate::package_json::Json>>>>>,
    /// Where the host's own addresses (`app://`, `https://`) get their source, when it set one.
    source_hook: RefCell<Option<crate::ModuleSource>>,
    /// Async host fetcher for hosted dynamic `import()` targets missing from `source_hook`.
    dynamic_fetcher: RefCell<Option<crate::DynamicModuleFetcher>>,
    /// Monotonic identifier for pending asynchronous dynamic `import()` requests.
    next_dyn_id: Cell<u64>,
    /// Pending asynchronous dynamic `import()` completion handles with their originating world.
    pending_dyn: RefCell<HashMap<u64, (DynamicImportToken, crate::WorldId)>>,
    /// The page's import map, when it set one.
    import_map: RefCell<Option<Rc<crate::ImportMap>>>,
    /// Whether every `import` resolves the web's way, whoever asks (a page without Node).
    web_only: Cell<bool>,
    /// Whether every `file:` module is refused, whoever imports it (a page that is not a local
    /// one). Off by default.
    local_refused: Cell<bool>,
    /// Whether the embedder has said, either way, if this realm may load local files. A realm
    /// that never did gives the workers without Node it starts no local file: what is not
    /// stated is not granted.
    local_stated: Cell<bool>,
}

/// A resolution failure as the error Node throws: `ERR_ACCESS_DENIED` names the file refused.
pub(crate) fn resolve_error(context: &mut Context, error: resolve::ResolveError) -> JsError {
    match error.resource {
        Some(path) => crate::permission::denied(context, "FileSystemRead", &path.to_string_lossy()),
        None => module_error(context, &error.message, error.code),
    }
}

/// A digest of `source`, to tell a wrapper kept for one text from another: it decides nothing
/// about trust, and the cache's own key is what authenticates an entry. A byte order mark is
/// left out, as the wrapper leaves it out: the load that asks for the wrapper passes the text
/// with it already stripped.
#[cfg(feature = "node")]
fn source_digest(source: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source
        .strip_prefix('\u{feff}')
        .unwrap_or(source)
        .hash(&mut hasher);
    hasher.finish()
}

/// `url` as the module map of the world running now keys it: a world never gets another world's
/// module instance, whose realm, namespace and bindings are that world's own.
fn in_world(context: &Context, url: &str) -> String {
    format!("{}{WORLD_KEY}{url}", crate::world::current_world(context))
}

/// What a world-qualified key puts between the world and the address.
const WORLD_KEY: char = '\u{1f}';

impl Loader {
    pub(crate) fn manifest_cache(
        &self,
    ) -> Rc<RefCell<HashMap<PathBuf, Option<Rc<crate::package_json::Json>>>>> {
        Rc::clone(&self.manifests)
    }

    pub(crate) fn clear_manifest_cache(&self) {
        let mut cache = self.manifests.borrow_mut();
        if !cache.is_empty() {
            cache.clear();
        }
    }

    #[cfg(feature = "node")]
    pub(crate) fn is_requiring(&self) -> bool {
        !self.requiring.borrow().is_empty()
    }

    /// Keeps the wrapper parsed for the file at `path`, whose source is `source`, for the load
    /// that follows the format decision: the same decision, asked again.
    #[cfg(feature = "node")]
    pub(crate) fn stash_cjs_wrapper(&self, path: &Path, source: &str, script: Script) {
        self.cjs_wrappers
            .borrow_mut()
            .insert(crate::modules::clean(path), (source_digest(source), script));
    }

    /// The wrapper kept for `path`, when it was parsed from `source`: a file written since the
    /// decision is parsed again rather than run from the code the decision made.
    #[cfg(feature = "node")]
    pub(crate) fn take_cjs_wrapper(&self, path: &Path, source: &str) -> Option<Script> {
        let (digest, script) = self
            .cjs_wrappers
            .borrow_mut()
            .remove(&crate::modules::clean(path))?;
        (digest == source_digest(source)).then_some(script)
    }

    pub(crate) fn set_source_hook(&self, hook: Option<crate::ModuleSource>) {
        *self.source_hook.borrow_mut() = hook;
    }

    pub(crate) fn set_dynamic_fetcher(&self, fetcher: Option<crate::DynamicModuleFetcher>) {
        *self.dynamic_fetcher.borrow_mut() = fetcher;
    }

    pub(crate) fn take_pending_dynamic(
        &self,
        id: u64,
    ) -> Option<(DynamicImportToken, crate::WorldId)> {
        self.pending_dyn.borrow_mut().remove(&id)
    }

    pub(crate) fn load_dynamic_target(
        &self,
        referrer: &Referrer,
        request: &ModuleRequest,
        context: &mut Context,
    ) -> JsResult<Module> {
        self.request(referrer, request, context)
    }

    /// Resolves a dynamic `import()` target when it points to a hosted URL not yet instantiated
    /// in `self.modules` / `self.sources`. Returns `None` for cached/local/unresolvable targets
    /// so Boa's synchronous path handles them with existing semantics and error messages.
    fn resolve_hosted_dynamic(
        &self,
        referrer: &Referrer,
        request: &ModuleRequest,
        context: &mut Context,
    ) -> Option<Url> {
        #[cfg(feature = "node")]
        if !self.web() && crate::module_hooks::resolving(context) {
            return None;
        }
        let mut specifier = request.specifier().to_std_string_escaped();
        let parent_url = self.parent(self.path_of(referrer), true, context).ok()?;
        let map = if crate::world::current_world(context) == crate::MAIN_WORLD {
            self.import_map.borrow().clone()
        } else {
            None
        };
        if let Some(map) = map
            && let Some(mapped) = map.resolve(&specifier, &parent_url).ok()?
        {
            specifier = mapped.to_string();
        }
        let url = crate::url_like(&specifier, &parent_url)?;
        if !self.is_hosted(&url) {
            return None;
        }
        if self
            .modules
            .borrow()
            .contains_key(&in_world(context, url.as_str()))
            || self.sources.borrow().contains_key(url.as_str())
        {
            return None;
        }
        Some(url)
    }

    pub(crate) fn set_web_only(&self, on: bool) {
        self.web_only.set(on);
    }

    pub(crate) fn set_world_rules(&self, world: crate::WorldId, rules: ModuleRules) {
        let mut all = self.world_rules.borrow_mut();
        if rules == ModuleRules::Page {
            all.remove(&world);
        } else {
            all.insert(world, rules);
        }
    }

    pub(crate) fn set_import_base(&self, base: Option<ImportBase>) {
        *self.import_base.borrow_mut() = base;
    }

    /// Whether `path` is the address the host's base answers for: the document's own.
    fn is_document(&self, path: &Path) -> bool {
        let Some(base) = self.import_base.borrow().clone() else {
            return false;
        };
        Url::parse(&path.to_string_lossy())
            .ok()
            .filter(|url| url.scheme().len() > 1)
            .is_some_and(|url| base(Some(&url)).is_some())
    }

    /// The importing script's path, none for a script of another realm than the one running.
    fn path_of<'a>(&self, referrer: &'a Referrer) -> Option<&'a Path> {
        if self.foreign.get() {
            None
        } else {
            referrer.path()
        }
    }

    /// Whether the import being resolved is the web's: its world's rules, else the realm's.
    fn web(&self) -> bool {
        #[cfg(not(feature = "node"))]
        {
            let _ = self;
            true
        }
        #[cfg(feature = "node")]
        {
            match self.rules.get() {
                ModuleRules::Web | ModuleRules::Sealed => true,
                ModuleRules::Node => false,
                ModuleRules::Page => self.web_only.get(),
            }
        }
    }

    /// The rules of the world running now, for what is resolved and loaded until the guard is
    /// dropped: for a `start`, a `require` and `import.meta.resolve`, which have no referrer.
    fn enter_world(&self, context: &Context) -> Rules<'_> {
        let before = (self.rules.get(), self.foreign.get());
        let world = crate::world::current_world(context);
        let rules = self.world_rules.borrow().get(&world).copied();
        self.rules.set(rules.unwrap_or_default());
        self.foreign.set(false);
        Rules {
            loader: self,
            before,
        }
    }

    /// Takes the rules of the world that runs the `import()` for what is resolved and loaded
    /// until the guard is dropped: the realm that runs it, not the one of the referrer, which
    /// boa finds by walking the stack for a function with no script of its own (a handler the
    /// parser compiled, called beneath another world's frames). A referrer of another realm
    /// than the running one has no path to judge by. A script with no path in a world with
    /// [`ModuleRules::Node`] may not import at all, nor one the host's base answers for (the
    /// document's own).
    fn enter_rules(&self, referrer: &Referrer, context: &mut Context) -> JsResult<Rules<'_>> {
        let before = (self.rules.get(), self.foreign.get());
        let own = match referrer {
            Referrer::Module(module) => module.realm().clone(),
            Referrer::Realm(realm) => realm.clone(),
            Referrer::Script(script) => script.realm().clone(),
        };
        let foreign = own != *context.realm();
        let world = crate::world::current_world(context);
        let rules = self
            .world_rules
            .borrow()
            .get(&world)
            .copied()
            .unwrap_or_default();
        #[cfg(feature = "node")]
        if matches!(rules, ModuleRules::Node | ModuleRules::Sealed) {
            let path = if foreign { None } else { referrer.path() };
            if path.is_none_or(|path| self.is_document(path)) {
                return Err(crate::native::coded_type_error(
                    context,
                    "A dynamic import callback was not specified.",
                    "ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING",
                ));
            }
        }
        self.rules.set(rules);
        self.foreign.set(foreign);
        Ok(Rules {
            loader: self,
            before,
        })
    }

    /// Whether the embedder stated the local-files rule (see `refuse_local`).
    pub(crate) fn local_stated(&self) -> bool {
        self.local_stated.get()
    }

    /// Whether every `file:` module is refused in this realm.
    pub(crate) fn refuses_local(&self) -> bool {
        self.local_refused.get()
    }

    /// Whether this realm's `file:` reads are the document's own loads, which no fs grant
    /// guards: a realm without Node whose page may load local files (`set_local_modules(true)`,
    /// a `file:` page). Anywhere else, a local read is checked against the grants.
    pub(crate) fn loads_local_unchecked(&self) -> bool {
        self.web_only.get() && !self.local_refused.get()
    }

    pub(crate) fn refuse_local(&self, refuse: bool) {
        self.local_refused.set(refuse);
        self.local_stated.set(true);
    }

    pub(crate) fn set_import_map(&self, map: Option<crate::ImportMap>) {
        *self.import_map.borrow_mut() = map.map(Rc::new);
    }

    /// Whether `url` is one of the host's: none of the runtime's own kinds, and a hook is set.
    fn is_hosted(&self, url: &Url) -> bool {
        self.source_hook.borrow().is_some()
            && url.scheme().len() > 1
            && !matches!(url.scheme(), "file" | "data" | "blob" | "node")
    }

    /// The import map's say on `specifier`, then the web's rules for the host's addresses.
    /// Answers the address when the host's hook has its source, and otherwise the specifier
    /// the map left for the runtime's own resolution.
    fn web_resolve(
        &self,
        specifier: &str,
        parent: Option<&Path>,
        context: &mut Context,
    ) -> JsResult<Web> {
        // The document's map is the main world's: another world's imports (a preload's) are not
        // the page's to redirect, and Node's loader never reads it.
        let map = if crate::world::current_world(context) == crate::MAIN_WORLD {
            self.import_map.borrow().clone()
        } else {
            None
        };
        let hooked = self.source_hook.borrow().clone();
        let web = self.web();
        // A world with Node loads local modules as its page's preload does, trusted.
        let refused = self.local_refused.get()
            && (!cfg!(feature = "node") || self.rules.get() != ModuleRules::Node);
        if map.is_none() && hooked.is_none() && !web && !refused {
            return Ok(Web::Left(specifier.to_owned()));
        }
        let referrer = self.parent(parent, true, context)?;
        let mut specifier = specifier.to_owned();
        if let Some(map) = map {
            match map.resolve(&specifier, &referrer) {
                Ok(Some(url)) => specifier = url.to_string(),
                Ok(None) => {}
                Err(message) => {
                    return Err(module_error(context, &message, "ERR_MODULE_NOT_FOUND"));
                }
            }
        }
        // An address the specifier is (a path against the importer, or a whole one), if it is.
        let found = crate::url_like(&specifier, &referrer);
        // A page that is not a local one may not read a local file, whoever imports it:
        // Electron's default rule, Chromium's error and all.
        if let Some(url) = found
            .as_ref()
            .filter(|url| url.scheme() == "file" && refused)
        {
            return Err(coded_type_error(
                context,
                &format!("Failed to fetch dynamically imported module: {url}"),
            ));
        }
        let target = found.clone().filter(|url| self.is_hosted(url));
        if web && target.is_none() {
            return self.web_target(&specifier, found, context);
        }
        match (target, hooked) {
            (Some(url), _)
                if self
                    .modules
                    .borrow()
                    .contains_key(&in_world(context, url.as_str())) =>
            {
                Ok(Web::Url(url))
            }
            (Some(url), Some(hook)) if hook(&url).is_some() => Ok(Web::Url(url)),
            (Some(url), _) if web => Err(coded_type_error(
                context,
                &format!("Failed to fetch dynamically imported module: {url}"),
            )),
            (Some(url), _) => Err(module_error(
                context,
                &format!("Cannot find module '{url}'"),
                "ERR_MODULE_NOT_FOUND",
            )),
            // A bare name under a host's address has no Node to find it.
            (None, _) if found.is_none() && self.is_hosted(&referrer) => Err(module_error(
                context,
                &format!("Failed to resolve module specifier '{specifier}'"),
                "ERR_MODULE_NOT_FOUND",
            )),
            _ => Ok(Web::Left(specifier)),
        }
    }

    /// What a page's `specifier` is when Node is not in the page: an address (`found`) the
    /// runtime reads itself, or an error with the browser's words.
    fn web_target(
        &self,
        specifier: &str,
        found: Option<Url>,
        context: &mut Context,
    ) -> JsResult<Web> {
        match found {
            Some(url) if matches!(url.scheme(), "file" | "data" | "blob") => Ok(Web::Url(url)),
            Some(_) => Err(coded_type_error(
                context,
                &format!("Failed to fetch dynamically imported module: {specifier}"),
            )),
            None => Err(coded_type_error(
                context,
                &format!("Failed to resolve module specifier '{specifier}'"),
            )),
        }
    }

    pub(crate) fn conditions(&self, conditions: Vec<String>) {
        *self.conditions.borrow_mut() = conditions;
    }

    /// The conditions an import resolves under, as a resolve hook is told them.
    pub(crate) fn condition_names(&self) -> Vec<String> {
        #[cfg(feature = "node")]
        let mut names = vec!["node".to_owned(), "import".to_owned()];
        #[cfg(not(feature = "node"))]
        let mut names = vec!["import".to_owned()];
        names.extend(self.conditions.borrow().iter().cloned());
        names
    }

    /// The address `parent` (the importing script's, when it has one) resolves against. For an
    /// `import`, the host's base (`document.baseURI`) comes first when it gives one.
    fn parent(&self, parent: Option<&Path>, import: bool, context: &mut Context) -> JsResult<Url> {
        let base = self.import_base.borrow().clone();
        if let (true, Some(base)) = (import, base) {
            let importer = parent.map(|path| Url::parse(&path.to_string_lossy()));
            let known = match importer {
                None => Some(None),
                Some(Ok(url)) if url.scheme().len() > 1 => Some(Some(url)),
                Some(_) => None,
            };
            if let Some(url) = known.and_then(|importer| base(importer.as_ref())) {
                return Ok(url);
            }
        }
        if let Some(parent) = parent {
            let text = parent.to_string_lossy();
            #[cfg(feature = "node")]
            let node = |url: &Url| url.scheme() == "node";
            #[cfg(not(feature = "node"))]
            let node = |_: &Url| false;
            if let Ok(url) = Url::parse(&text)
                && (matches!(url.scheme(), "file" | "data" | "blob")
                    || node(&url)
                    || self.is_hosted(&url))
            {
                return Ok(url);
            }
            let path = absolute(parent, context);
            return resolve::file_url(&path).map_err(|e| resolve_error(context, e));
        }
        let cwd = PathBuf::from(crate::shared(context).cwd.borrow().clone());
        resolve::file_url(&cwd.join("__runtime_eval__.js")).map_err(|e| resolve_error(context, e))
    }

    /// Resolves `specifier`: through the `registerHooks` resolve hooks for an import when there
    /// are any, by the runtime's own rules otherwise.
    pub(crate) fn resolve(
        &self,
        specifier: &str,
        parent: Option<&Path>,
        mode: Mode,
        check_file: bool,
        context: &mut Context,
    ) -> JsResult<Url> {
        #[cfg(feature = "node")]
        if mode == Mode::Import && !self.web() && crate::module_hooks::resolving(context) {
            let parent = self.parent(parent, true, context)?;
            return crate::module_hooks::resolve(specifier, &parent, check_file, context);
        }
        self.own_resolve(specifier, parent, mode, check_file, context)
    }

    /// The runtime's own resolution: Node's, for builtins, files and packages.
    pub(crate) fn own_resolve(
        &self,
        specifier: &str,
        parent: Option<&Path>,
        mode: Mode,
        check_file: bool,
        context: &mut Context,
    ) -> JsResult<Url> {
        let mapped;
        let specifier = if mode == Mode::Import {
            match self.web_resolve(specifier, parent, context)? {
                Web::Url(url) => return Ok(url),
                Web::Left(left) => {
                    mapped = left;
                    mapped.as_str()
                }
            }
        } else {
            specifier
        };
        #[cfg(feature = "node")]
        {
            if (!specifier.ends_with('/') || mode == Mode::Require)
                && crate::modules::is_builtin(context, specifier)
            {
                let bare = crate::modules::bare_name(specifier);
                return Url::parse(&format!("node:{bare}")).map_err(|_| {
                    module_error(
                        context,
                        "Invalid builtin module name",
                        "ERR_INVALID_MODULE_SPECIFIER",
                    )
                });
            }
        }
        let parent = self.parent(parent, mode == Mode::Import, context)?;
        let result = {
            let _resolving = crate::permission::Resolving::enter(context);
            let view = View::of(context);
            resolve::resolve(&view, specifier, &parent, mode, &self.conditions.borrow())
        };
        let url = result.map_err(|e| resolve_error(context, e))?;
        match url.scheme() {
            "file" | "data" | "blob" => {}
            #[cfg(feature = "node")]
            "node" => {
                if !url.path().ends_with('/') && crate::modules::is_builtin(context, url.as_str()) {
                    return Ok(url);
                }
                return Err(module_error(
                    context,
                    &format!("No such built-in module: {url}"),
                    "ERR_UNKNOWN_BUILTIN_MODULE",
                ));
            }
            _ => {
                let supported = if cfg!(feature = "node") {
                    "file:, data:, blob: and node:"
                } else {
                    "file:, data: and blob:"
                };
                return Err(module_error(
                    context,
                    &format!("Only {supported} module URLs are supported. Received {url}"),
                    "ERR_UNSUPPORTED_ESM_URL_SCHEME",
                ));
            }
        }
        if check_file {
            resolve::finalize(&View::of(context), url).map_err(|e| resolve_error(context, e))
        } else {
            if url.scheme() == "file" {
                resolve::file_path(&url).map_err(|e| resolve_error(context, e))?;
            }
            Ok(url)
        }
    }

    pub(crate) fn prepare(
        &self,
        referrer: &Referrer,
        request: &ModuleRequest,
        context: &mut Context,
    ) -> JsResult<()> {
        let _rules = self.enter_rules(referrer, context)?;
        let url = self.resolve_import(referrer, request, context)?;
        if url.scheme() == "blob"
            && !self
                .modules
                .borrow()
                .contains_key(&in_world(context, url.as_str()))
            && !self.captured_blobs.borrow().contains_key(url.as_str())
        {
            // This hook runs while import() executes, before script code can revoke the URL.
            let bytes = crate::shared(context).blobs.borrow().bytes(url.as_str());
            let Some(bytes) = bytes else {
                if self.web() {
                    return Err(coded_type_error(
                        context,
                        &format!("Failed to fetch dynamically imported module: {url}"),
                    ));
                }
                return Err(module_error(
                    context,
                    &format!("Cannot find module '{url}'"),
                    "ERR_MODULE_NOT_FOUND",
                ));
            };
            self.captured_blobs
                .borrow_mut()
                .insert(url.to_string(), bytes);
        }
        Ok(())
    }

    /// What an import of `request` from `referrer` loads: resolved once per pair while resolve
    /// hooks are registered, every time otherwise.
    fn resolve_import(
        &self,
        referrer: &Referrer,
        request: &ModuleRequest,
        context: &mut Context,
    ) -> JsResult<Url> {
        let name = request.specifier().to_std_string_escaped();
        // The hooks are Node's: no web import is shown to them, nor decided by them.
        #[cfg(feature = "node")]
        {
            if !self.web() && crate::module_hooks::resolving(context) {
                // Per world: a pathless script of one world is not another's.
                let key = (
                    in_world(
                        context,
                        &self
                            .path_of(referrer)
                            .map(|path| path.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    ),
                    name.clone(),
                );
                if let Some(url) = self.hooked.borrow().get(&key) {
                    return Ok(url.clone());
                }
                let url =
                    self.resolve(&key.1, self.path_of(referrer), Mode::Import, true, context)?;
                self.hooked.borrow_mut().insert(key, url.clone());
                return Ok(url);
            }
        }
        self.resolve(&name, self.path_of(referrer), Mode::Import, true, context)
    }

    fn request(
        &self,
        referrer: &Referrer,
        request: &ModuleRequest,
        context: &mut Context,
    ) -> JsResult<Module> {
        let _rules = self.enter_rules(referrer, context)?;
        let url = self.resolve_import(referrer, request, context)?;
        self.get(&url, Some(request), context)
    }

    pub(crate) fn insert_source(
        &self,
        filename: &Path,
        source: &str,
        context: &mut Context,
    ) -> JsResult<Url> {
        let text = filename.to_string_lossy();
        let url = match Url::parse(&text) {
            Ok(url) if matches!(url.scheme(), "file" | "data" | "blob") || self.is_hosted(&url) => {
                url
            }
            _ => resolve::file_url(&absolute(filename, context))
                .map_err(|e| resolve_error(context, e))?,
        };
        let view = View::of(context);
        let url = if url.scheme() == "file"
            && resolve::file_path(&url).is_ok_and(|path| sys::is_file(&view, &path))
        {
            resolve::finalize(&view, url).map_err(|e| resolve_error(context, e))?
        } else {
            url
        };
        self.sources
            .borrow_mut()
            .insert(url.to_string(), source.to_owned());
        Ok(url)
    }

    fn source(&self, url: &Url, context: &mut Context) -> JsResult<(String, bool)> {
        if let Some(source) = self.sources.borrow().get(url.as_str()) {
            return Ok((source.clone(), url.path().ends_with(".json")));
        }
        match url.scheme() {
            "file" => {
                let path = resolve::file_path(url).map_err(|e| resolve_error(context, e))?;
                let known_ext = |ext: &str| match ext {
                    "js" | "mjs" | "json" => true,
                    #[cfg(feature = "node")]
                    "cjs" => true,
                    #[cfg(all(feature = "node", feature = "typescript"))]
                    "ts" | "mts" | "cts" => true,
                    _ => false,
                };
                if path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| !known_ext(ext))
                {
                    // The web has no such error, and the native path is not for it to read.
                    if self.web() {
                        return Err(coded_type_error(
                            context,
                            &format!("Failed to fetch dynamically imported module: {url}"),
                        ));
                    }
                    return Err(module_error(
                        context,
                        &format!("Unknown file extension for {}", path.display()),
                        "ERR_UNKNOWN_FILE_EXTENSION",
                    ));
                }
                // On a `file:` page without Node a `file:` module is the document's own, a page's
                // script and what it imports: `set_local_modules` is the gate, and the page has
                // no `fs` for the grants to guard. Any other realm is held to its grants.
                // A web import fails as the browser's does, with the address and nothing of the
                // disk (an operating system's own words may be in the person's language).
                let web = self.web();
                let unfetched = |context: &mut Context| {
                    coded_type_error(
                        context,
                        &format!("Failed to fetch dynamically imported module: {url}"),
                    )
                };
                if !self.loads_local_unchecked() {
                    match crate::permission::read(context, &path) {
                        Err(_) if web => return Err(unfetched(context)),
                        read => read?,
                    }
                }
                let text = sys::read_to_string(&View::of(context), &path).map_err(|e| {
                    if web {
                        return unfetched(context);
                    }
                    module_error(
                        context,
                        &format!("{}: {e}", path.display()),
                        "ERR_MODULE_NOT_FOUND",
                    )
                })?;
                #[cfg(feature = "node")]
                let text = crate::modules::preprocess_source(&path, &text, context)?.into_owned();
                #[cfg(not(feature = "node"))]
                let text = text;
                Ok((text, path.extension().is_some_and(|ext| ext == "json")))
            }
            "data" => data_source(url, context),
            "blob" => {
                let bytes = self
                    .captured_blobs
                    .borrow()
                    .get(url.as_str())
                    .cloned()
                    .or_else(|| crate::shared(context).blobs.borrow().bytes(url.as_str()));
                let bytes = bytes.ok_or_else(|| {
                    if self.web() {
                        return coded_type_error(
                            context,
                            &format!("Failed to fetch dynamically imported module: {url}"),
                        );
                    }
                    module_error(
                        context,
                        &format!("Cannot find module '{url}'"),
                        "ERR_MODULE_NOT_FOUND",
                    )
                })?;
                let text = String::from_utf8(bytes).map_err(|_| {
                    module_error(
                        context,
                        "Module source is not UTF-8",
                        "ERR_INVALID_MODULE_SPECIFIER",
                    )
                })?;
                Ok((text, false))
            }
            _ => {
                let hook = self.source_hook.borrow().clone();
                match hook.and_then(|hook| hook(url)) {
                    Some(text) => Ok((text.to_string(), false)),
                    None if self.web() => Err(coded_type_error(
                        context,
                        &format!("Failed to fetch dynamically imported module: {url}"),
                    )),
                    None => Err(module_error(
                        context,
                        "Unsupported ESM URL",
                        "ERR_UNSUPPORTED_ESM_URL_SCHEME",
                    )),
                }
            }
        }
    }

    fn get(
        &self,
        url: &Url,
        request: Option<&ModuleRequest>,
        context: &mut Context,
    ) -> JsResult<Module> {
        let key = in_world(context, url.as_str());
        if let Some(module) = self.modules.borrow().get(&key).cloned() {
            let json = self.formats.borrow().get(&key).copied().unwrap_or(false);
            attributes(request, json, context)?;
            return Ok(module);
        }
        // What the module is made from: by the `registerHooks` load hooks when there are any,
        // by the runtime's own loading otherwise.
        #[cfg(feature = "node")]
        let hooked = !self.web() && crate::module_hooks::loading(context);
        #[cfg(not(feature = "node"))]
        let hooked = false;
        #[cfg(feature = "node")]
        let loaded = if hooked {
            crate::module_hooks::load(url, context)?
        } else {
            self.own_load(url, None, context)?
        };
        #[cfg(not(feature = "node"))]
        let loaded = {
            let _ = hooked;
            self.own_load(url, None, context)?
        };
        let json = loaded.format == "json";
        let source = loaded.source.unwrap_or_default();
        attributes(request, json, context)?;
        self.formats.borrow_mut().insert(key.clone(), json);
        let module = match loaded.format.as_str() {
            #[cfg(feature = "node")]
            "builtin" => self.builtin_module(url, context)?,
            "json" => {
                let value = {
                    #[cfg(feature = "node")]
                    {
                        if !hooked
                            && !self.web()
                            && url.scheme() == "file"
                            && url.query().is_none()
                            && url.fragment().is_none()
                        {
                            // The same object `require` answers for the file.
                            let path =
                                resolve::file_path(url).map_err(|e| resolve_error(context, e))?;
                            crate::modules::load_file(context, &path, None)?
                        } else {
                            shared::parse_json(&source, context)?
                        }
                    }
                    #[cfg(not(feature = "node"))]
                    {
                        shared::parse_json(&source, context)?
                    }
                };
                Module::from_value_as_default(value, context)
            }
            #[cfg(feature = "node")]
            "commonjs" if url.scheme() == "file" => {
                let path = resolve::file_path(url).map_err(|e| resolve_error(context, e))?;
                let mut names = BTreeSet::new();
                cjs_names(&path, &source, &mut HashSet::new(), &mut names, context)?;
                synthetic(
                    url,
                    names.into_iter().map(JsString::from).collect(),
                    false,
                    context,
                )
            }
            "module" => {
                let path = PathBuf::from(url.as_str());
                crate::code_cache_load::module(
                    source.trim_start_matches('\u{feff}'),
                    &path,
                    context,
                )
                .map_err(|error| unparsed(error, context))?
            }
            format => {
                return Err(module_error(
                    context,
                    &format!("Unknown module format: {format} for URL {url}"),
                    "ERR_UNKNOWN_MODULE_FORMAT",
                ));
            }
        };
        self.modules.borrow_mut().insert(key, module.clone());
        self.captured_blobs.borrow_mut().remove(url.as_str());
        Ok(module)
    }

    /// The runtime's own loading: a module's source, and its format — the one it is handed, or
    /// the one its URL, its package and its syntax say.
    pub(crate) fn own_load(
        &self,
        url: &Url,
        format: Option<String>,
        context: &mut Context,
    ) -> JsResult<Loaded> {
        #[cfg(feature = "node")]
        if url.scheme() == "node" {
            return Ok(Loaded {
                format: format.unwrap_or_else(|| "builtin".to_owned()),
                source: None,
            });
        }
        let (source, json) = self.source(url, context)?;
        let format = match format {
            Some(format) => format,
            None if json => "json".to_owned(),
            #[cfg(feature = "node")]
            None if url.scheme() == "file"
                && !self.web()
                && !self.sources.borrow().contains_key(url.as_str()) =>
            {
                let path = resolve::file_path(url).map_err(|e| resolve_error(context, e))?;
                match crate::modules::format(&path, &source, context)? {
                    crate::modules::Format::Module => "module".to_owned(),
                    crate::modules::Format::CommonJs(script) => {
                        if let Some(script) = script {
                            self.stash_cjs_wrapper(&path, &source, script);
                        }
                        "commonjs".to_owned()
                    }
                }
            }
            None => "module".to_owned(),
        };
        Ok(Loaded {
            format,
            source: Some(source),
        })
    }

    /// A builtin as a module: its exports, live, under their own names.
    #[cfg(feature = "node")]
    fn builtin_module(&self, url: &Url, context: &mut Context) -> JsResult<Module> {
        if url.scheme() != "node" {
            return Err(module_error(
                context,
                &format!("No such built-in module: {url}"),
                "ERR_UNKNOWN_BUILTIN_MODULE",
            ));
        }
        let exports = crate::modules::builtin(context, url.as_str())?.ok_or_else(|| {
            module_error(
                context,
                "Unknown builtin module",
                "ERR_UNKNOWN_BUILTIN_MODULE",
            )
        })?;
        let mut names: Vec<_> = match exports.as_object() {
            Some(object) => object
                .own_property_keys(context)?
                .into_iter()
                .filter_map(|key| match key {
                    PropertyKey::String(name)
                        if !matches!(
                            name.to_std_string_escaped().as_str(),
                            "name" | "length" | "prototype" | "caller" | "arguments" | "default"
                        ) =>
                    {
                        Some(name)
                    }
                    _ => None,
                })
                .collect(),
            None => Vec::new(),
        };
        names.sort_by_key(JsString::to_std_string_escaped);
        names.dedup();
        self.builtin_names
            .borrow_mut()
            .insert(url.to_string(), names.clone());
        Ok(synthetic(url, names, true, context))
    }

    pub(crate) fn start(&self, url: &Url, context: &mut Context) -> JsResult<JsPromise> {
        let _rules = self.enter_world(context);
        let module = self.get(url, None, context)?;
        let evaluated = module.load_link_evaluate(context);
        let fulfill = closure(
            context,
            "",
            0,
            |_, _, module: &Module, context| Ok(module.namespace(context).into()),
            module,
        );
        evaluated.then(JsFunction::from_object(fulfill), None, context)
    }

    #[cfg(feature = "node")]
    pub(crate) fn require(&self, path: &Path, context: &mut Context) -> JsResult<JsValue> {
        let _rules = self.enter_world(context);
        let url =
            resolve::file_url(&absolute(path, context)).map_err(|e| resolve_error(context, e))?;
        let url = if self.sources.borrow().contains_key(url.as_str()) {
            url
        } else {
            resolve::finalize(&View::of(context), url).map_err(|e| resolve_error(context, e))?
        };
        let key = url.to_string();
        if !self.requiring.borrow_mut().insert(key.clone()) {
            return Err(module_error(
                context,
                "Cannot require() an ES module in a cycle",
                "ERR_REQUIRE_CYCLE_MODULE",
            ));
        }
        let result = (|| {
            let module = self.get(&url, None, context)?;
            module.load_link_evaluate_sync(context).map_err(|error| {
                let message = error.to_string();
                if message.contains("top-level await") {
                    module_error(context, "require() cannot be used on an ESM graph with top-level await. Use import() instead.", "ERR_REQUIRE_ASYNC_MODULE")
                } else if message.contains("already evaluating") {
                    module_error(context, "Cannot require() an ES module in a cycle", "ERR_REQUIRE_CYCLE_MODULE")
                } else if message.contains("did not complete synchronously") {
                    module_error(context, "The ESM graph did not load synchronously", "ERR_REQUIRE_ASYNC_MODULE")
                } else { error }
            })?;
            let namespace = module.namespace(context);
            if namespace.has_property(js_string!("module.exports"), context)? {
                return namespace.get(js_string!("module.exports"), context);
            }
            if namespace.has_property(js_string!("default"), context)?
                && !namespace.has_property(js_string!("__esModule"), context)?
            {
                let kept = in_world(context, &key);
                if let Some(namespace) = self.require_namespaces.borrow().get(&kept) {
                    return Ok(namespace.clone().into());
                }
                let namespace = module.namespace_with_marker(
                    js_string!("__esModule"),
                    JsValue::from(true),
                    context,
                );
                self.require_namespaces
                    .borrow_mut()
                    .insert(kept, namespace.clone());
                return Ok(namespace.into());
            }
            // The namespace stays live; a default export never unwraps automatically.
            Ok(namespace.into())
        })();
        self.requiring.borrow_mut().remove(&key);
        result
    }

    #[cfg(feature = "node")]
    pub(crate) fn sync_builtins(&self, context: &mut Context) -> JsResult<()> {
        let names = self.builtin_names.borrow().clone();
        let modules: Vec<(String, Module)> = self
            .modules
            .borrow()
            .iter()
            .map(|(key, module)| (key.clone(), module.clone()))
            .collect();
        for (key, module) in modules {
            let Some((world, url)) = key.split_once(WORLD_KEY) else {
                continue;
            };
            let (Ok(world), Some(names)) = (world.parse::<crate::WorldId>(), names.get(url)) else {
                continue;
            };
            // The module is the world's own: its exports are the builtin as that world has it.
            crate::world::in_world(context, world, |context| -> JsResult<()> {
                let Some(exports) = crate::modules::builtin(context, url)? else {
                    return Ok(());
                };
                for name in names {
                    let value = match exports.as_object() {
                        Some(object) => object.get(name.clone(), context)?,
                        None => JsValue::undefined(),
                    };
                    module.set_synthetic_export(name, value)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    #[cfg(feature = "node")]
    pub(crate) fn forget(&self, filename: &Path, context: &mut Context) {
        let text = filename.to_string_lossy();
        let url = Url::parse(&text)
            .ok()
            .filter(|u| matches!(u.scheme(), "file" | "data" | "blob" | "node"))
            .or_else(|| resolve::file_url(&absolute(filename, context)).ok());
        if let Some(url) = url {
            let canonical =
                resolve::finalize(&View::of(context), url.clone()).unwrap_or(url.clone());
            let of = |kept: &String| {
                kept.split_once(WORLD_KEY)
                    .is_some_and(|(_, at)| at == url.as_str() || at == canonical.as_str())
            };
            self.modules.borrow_mut().retain(|kept, _| !of(kept));
            self.formats.borrow_mut().retain(|kept, _| !of(kept));
            self.require_namespaces
                .borrow_mut()
                .retain(|kept, _| !of(kept));
            for key in [url.as_str(), canonical.as_str()] {
                self.sources.borrow_mut().remove(key);
                self.captured_blobs.borrow_mut().remove(key);
            }
            self.hooked
                .borrow_mut()
                .retain(|_, resolved| resolved != &url && resolved != &canonical);
        }
    }
}

impl ModuleLoader for Loader {
    fn start_dynamic_import(
        self: Rc<Self>,
        token: DynamicImportToken,
        context: &mut Context,
    ) -> Option<DynamicImportToken> {
        let Some(fetcher) = self.dynamic_fetcher.borrow().clone() else {
            return Some(token);
        };
        #[cfg(feature = "node")]
        if let Err(err) = crate::vm::guard_import(token.referrer(), token.request(), context) {
            let _ = token.finish(Err(err), context);
            return None;
        }
        let _rules = match self.enter_rules(token.referrer(), context) {
            Ok(rules) => rules,
            Err(err) => {
                let _ = token.finish(Err(err), context);
                return None;
            }
        };
        let Some(url) = self.resolve_hosted_dynamic(token.referrer(), token.request(), context)
        else {
            return Some(token);
        };
        let id = self.next_dyn_id.get().wrapping_add(1);
        self.next_dyn_id.set(id);
        if !fetcher(url, id) {
            return Some(token);
        }
        let world = crate::world::current_world(context);
        self.pending_dyn.borrow_mut().insert(id, (token, world));
        None
    }

    fn prepare_import(
        self: Rc<Self>,
        referrer: &Referrer,
        request: &ModuleRequest,
        context: &mut Context,
    ) -> JsResult<()> {
        #[cfg(feature = "node")]
        crate::vm::guard_import(referrer, request, context)?;
        self.prepare(referrer, request, context)
    }

    fn load_imported_module(
        self: Rc<Self>,
        referrer: Referrer,
        request: ModuleRequest,
        context: &RefCell<&mut Context>,
    ) -> impl std::future::Future<Output = JsResult<Module>> {
        ready(self.request(&referrer, &request, &mut context.borrow_mut()))
    }

    fn init_import_meta(self: Rc<Self>, meta: &JsObject, module: &Module, context: &mut Context) {
        let Some(path) = module.path() else { return };
        let Ok(url) = self.parent(Some(path), false, context) else {
            return;
        };
        let _ = meta.set(js_string!("url"), js_text(url.as_str()), false, context);
        #[cfg(feature = "node")]
        if url.scheme() == "file"
            && let Ok(path) = resolve::file_path(&url)
        {
            let _ = meta.set(
                js_string!("filename"),
                js_text(&path.to_string_lossy()),
                false,
                context,
            );
            let _ = meta.set(
                js_string!("dirname"),
                js_text(&path.parent().unwrap_or(Path::new("")).to_string_lossy()),
                false,
                context,
            );
        }
        let resolve = closure(
            context,
            "resolve",
            1,
            |_, args, parent: &JsString, context| {
                let name = arg_text(args, 0, context)?;
                let loader = crate::shared(context).esm.clone();
                let _rules = loader.enter_world(context);
                let url = loader.resolve(
                    &name,
                    Some(Path::new(&parent.to_std_string_escaped())),
                    Mode::Import,
                    false,
                    context,
                )?;
                Ok(js_text(url.as_str()))
            },
            JsString::from(url.as_str()),
        );
        let _ = meta.set(js_string!("resolve"), resolve, false, context);
    }
}

pub(crate) fn absolute(path: &Path, context: &Context) -> PathBuf {
    if path.is_absolute() {
        clean(path)
    } else {
        clean(&PathBuf::from(crate::shared(context).cwd.borrow().clone()).join(path))
    }
}

/// Whether `path` names the format of what it holds — an ES module, or a CommonJS one — by its
/// extension or by the `type` of the package it is in; `None` when neither says, so the source
/// itself decides (see [`crate::modules::format`]).
#[cfg(feature = "node")]
pub(crate) fn named_format(path: &Path, context: &mut Context) -> JsResult<Option<bool>> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("mjs") => return Ok(Some(true)),
        #[cfg(feature = "typescript")]
        Some("mts") => return Ok(Some(true)),
        Some("cjs" | "json" | "node") => return Ok(Some(false)),
        #[cfg(feature = "typescript")]
        Some("cts") => return Ok(Some(false)),
        Some("js") | None => {}
        #[cfg(feature = "typescript")]
        Some("ts") => {}
        _ => {
            return Err(module_error(
                context,
                &format!("Unknown file extension for {}", path.display()),
                "ERR_UNKNOWN_FILE_EXTENSION",
            ));
        }
    }
    let scope = {
        let _resolving = crate::permission::Resolving::enter(context);
        resolve::scope(&View::of(context), path)
    };
    let Some((_, json)) = scope.map_err(|e| resolve_error(context, e))? else {
        return Ok(None);
    };
    Ok(match json.get("type").and_then(resolve::Value::as_str) {
        Some("module") => Some(true),
        Some("commonjs") => Some(false),
        _ => None,
    })
}

fn attributes(request: Option<&ModuleRequest>, json: bool, context: &mut Context) -> JsResult<()> {
    let mut kind = None;
    if let Some(request) = request {
        for attr in request.attributes() {
            if attr.key() != &js_string!("type") {
                return Err(module_error(
                    context,
                    &format!(
                        "Import attribute '{}' is not supported",
                        attr.key().to_std_string_escaped()
                    ),
                    "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED",
                ));
            }
            kind = Some(attr.value().to_std_string_escaped());
        }
    }
    match (json, kind.as_deref()) {
        (true, Some("json")) | (false, None) => Ok(()),
        (true, None) => Err(module_error(
            context,
            "JSON modules require an import attribute of type json",
            "ERR_IMPORT_ATTRIBUTE_MISSING",
        )),
        (false, Some("json")) => Err(module_error(
            context,
            "Module is not of type json",
            "ERR_IMPORT_ATTRIBUTE_TYPE_INCOMPATIBLE",
        )),
        (_, Some(_)) => Err(module_error(
            context,
            "Unsupported import attribute type",
            "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED",
        )),
    }
}

#[cfg(feature = "node")]
fn synthetic(url: &Url, mut names: Vec<JsString>, builtin: bool, context: &mut Context) -> Module {
    names.retain(|n| n != &js_string!("default"));
    names.push(js_string!("default"));
    let initializer = SyntheticModuleInitializer::from_copy_closure_with_captures(
        |module, (url, names, builtin): &(JsString, Vec<JsString>, bool), context| {
            let url = url.to_std_string_escaped();
            let exports = if *builtin {
                crate::modules::builtin(context, &url)?.ok_or_else(|| {
                    module_error(context, "Unknown builtin", "ERR_UNKNOWN_BUILTIN_MODULE")
                })?
            } else {
                let url = Url::parse(&url)
                    .map_err(|_| module_error(context, "Invalid module URL", "ERR_INVALID_URL"))?;
                let path = resolve::file_path(&url).map_err(|e| resolve_error(context, e))?;
                crate::modules::import_cjs(context, &path)?
            };
            for name in names {
                let value = if name == &js_string!("default") {
                    exports.clone()
                } else {
                    match exports.as_object() {
                        Some(object) => object.get(name.clone(), context)?,
                        None => JsValue::undefined(),
                    }
                };
                module.set_export(name, value)?;
            }
            Ok(())
        },
        (JsString::from(url.as_str()), names.clone(), builtin),
    );
    Module::synthetic(
        &names,
        initializer,
        Some(PathBuf::from(url.as_str())),
        None,
        context,
    )
}

#[cfg(feature = "node")]
fn cjs_names(
    path: &Path,
    source: &str,
    seen: &mut HashSet<PathBuf>,
    names: &mut BTreeSet<String>,
    context: &mut Context,
) -> JsResult<()> {
    let mut pending = vec![(path.to_path_buf(), source.to_owned())];
    while let Some((path, source)) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let found = crate::cjs_exports::analyze(&source);
        names.extend(found.names);
        for name in found.reexports {
            let loader = crate::shared(context).esm.clone();
            if let Ok(url) = loader.resolve(&name, Some(&path), Mode::Require, true, context)
                && let Ok(path) = resolve::file_path(&url)
                && !seen.contains(&path)
                && crate::permission::read(context, &path).is_ok()
                && let Ok(source) = sys::read_to_string(&View::of(context), &path)
            {
                pending.push((path, source));
            }
        }
    }
    names.remove("default");
    Ok(())
}

fn data_source(url: &Url, context: &mut Context) -> JsResult<(String, bool)> {
    // The format is read from the type before the body is decoded, the query is dropped and a
    // stray `%` is an error. Node 22 reads the body as fetch does instead: the query kept, a
    // stray `%` kept, and bad base64 an ERR_INVALID_URL that comes before the format's error.
    let Some((header, _)) = url.path().split_once(',') else {
        return Err(module_error(
            context,
            "Malformed data URL",
            "ERR_INVALID_URL",
        ));
    };
    let mime = header.split(';').next().unwrap_or("").to_ascii_lowercase();
    let json = mime == "application/json";
    if !json && !matches!(mime.as_str(), "text/javascript" | "application/javascript") {
        return Err(module_error(
            context,
            &format!("Unknown module format: {mime}"),
            "ERR_UNKNOWN_MODULE_FORMAT",
        ));
    }
    let mut data = url.clone();
    data.set_query(None);
    let (_, bytes) = crate::encoding::data_url_strict(&data).map_err(|message| {
        let message = match message.as_str() {
            "invalid base64 in data: URL" => "Invalid base64 data URL",
            other => other,
        };
        module_error(context, message, "ERR_INVALID_URL")
    })?;
    let source = String::from_utf8(bytes)
        .map_err(|_| module_error(context, "Module source is not UTF-8", "ERR_INVALID_URL"))?;
    Ok((source, json))
}
