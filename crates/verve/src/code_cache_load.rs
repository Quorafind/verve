//! What the module loader asks the code cache: a module's code, or a CommonJS module's wrapper —
//! Node's own wrapper is a classic script that declares nothing in the global scope, so it is
//! kept between runs as a module's code is (`docs/startup.md`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use web_time::Instant;

use boa_engine::{Context, JsResult, Module, Source, script::Script};

use crate::code_cache::CodeCache;
use crate::timing;

/// How long deferred classic script serialization waits so eager code-cache compilation never
/// stalls initial page load or first-paint script execution.
const DEFER_SETTLE: Duration = Duration::from_millis(800);
/// Maximum cumulative source bytes queued for deferred classic script serialization.
const DEFER_SOURCE_CAP: usize = 8 * 1024 * 1024;

/// A classic `<script>` queued for off-critical-path code-cache compilation once loading settles.
struct DeferredClassic {
    name: String,
    source: String,
    global: u64,
    frontend: Frontend,
}

impl DeferredClassic {
    fn parse(&self, context: &mut Context) -> JsResult<Script> {
        let source = Source::from_bytes(self.source.as_str()).with_path(Path::new(&self.name));
        // 直编在 parse 阶段生成代码块。只对空闲写回的副本立即编译全部函数，
        // 不执行脚本，也不改变首访时返回给页面的懒编译代码块。
        #[cfg(feature = "oxc-direct")]
        if self.frontend == Frontend::Oxc && context.lazy_compile() {
            struct RestoreLazy<'a>(&'a mut Context);
            impl Drop for RestoreLazy<'_> {
                fn drop(&mut self) {
                    self.0.set_lazy_compile(true);
                }
            }
            let restore = RestoreLazy(context);
            restore.0.set_lazy_compile(false);
            return Script::parse(source, None, restore.0);
        }
        Script::parse(source, None, context)
    }
}

/// Queue of classic `<script>` sources deferred from synchronous eager code-cache compilation.
#[derive(Default)]
pub(crate) struct DeferredQueue {
    items: VecDeque<DeferredClassic>,
    bytes: usize,
    since: Option<Instant>,
}

impl DeferredQueue {
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

impl CodeCache {
    /// Defers eager code-cache compilation for a cold classic `<script>` until the page settles
    /// or `flush_now` runs, avoiding ~200–350 ms of synchronous cold-load compilation stalls.
    fn defer_classic(&self, name: &str, source: &str, global: u64, frontend: Frontend) {
        let mut state = self.state.borrow_mut();
        if state.deferred.bytes.saturating_add(source.len()) > DEFER_SOURCE_CAP {
            return;
        }
        state.deferred.bytes += source.len();
        state.deferred.items.push_back(DeferredClassic {
            name: name.to_owned(),
            source: source.to_owned(),
            global,
            frontend,
        });
        state.deferred.since.get_or_insert_with(Instant::now);
    }

    /// Compiles and queues deferred classic scripts into `pending`. When `settled` is `false`,
    /// waits until [`DEFER_SETTLE`] after the last script enqueue and encodes at most one script
    /// per idle turn to avoid long main-thread stalls; when `settled` is `true`, drains all.
    pub(crate) fn drain_deferred(&self, context: &mut Context, settled: bool) {
        loop {
            let entry = {
                let mut state = self.state.borrow_mut();
                if state.deferred.items.is_empty() {
                    state.deferred.since = None;
                    return;
                }
                if !settled
                    && state
                        .deferred
                        .since
                        .is_some_and(|since| since.elapsed() < DEFER_SETTLE)
                {
                    return;
                }
                let item = state.deferred.items.pop_front();
                if let Some(ref e) = item {
                    state.deferred.bytes = state.deferred.bytes.saturating_sub(e.source.len());
                }
                if state.deferred.items.is_empty() {
                    state.deferred.since = None;
                }
                item
            };
            let Some(entry) = entry else {
                return;
            };
            // Only serialize when the realm's global lexical scope still matches the snapshot
            // captured at load time so stored global binding slots remain exact.
            if entry.frontend == Frontend::current(context)
                && boa_engine::code_cache::global_scope_fingerprint(context) == entry.global
                && let Ok(script) = entry.parse(context)
                && script.can_be_written_down()
                && let Ok(Some(bytes)) = script.code_cache(context)
            {
                self.store(
                    Kind::Classic(entry.frontend),
                    &entry.name,
                    &entry.source,
                    entry.global,
                    bytes,
                );
                self.count(|stats| stats.script_stored += 1);
            }
            if !settled {
                return;
            }
        }
    }
}

/// 同一可执行文件可同时托管不同前端，不能只靠构建指纹区分。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frontend {
    Boa,
    #[cfg(feature = "oxc-direct")]
    Oxc,
}

impl Frontend {
    fn current(_context: &Context) -> Self {
        #[cfg(feature = "oxc-direct")]
        if _context.oxc_direct() {
            return Self::Oxc;
        }
        Self::Boa
    }
}

/// What an entry's code is: a module's, or a script's — a CommonJS module's wrapper.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Module(Frontend),
    Script(Frontend),
    /// A page's classic script, kept per address: see [`classic_script`].
    Classic(Frontend),
}

impl Kind {
    /// What a key says the code is: a module's and a script's code of one source text differ.
    pub(super) const fn domain(self) -> &'static [u8] {
        match self {
            Self::Module(Frontend::Boa) => b"module\0",
            Self::Script(Frontend::Boa) => b"script\0",
            Self::Classic(Frontend::Boa) => b"classic\0",
            // 直编的生成规则不兼容时单独升级版本，保留原有 Boa 键。
            #[cfg(feature = "oxc-direct")]
            Self::Module(Frontend::Oxc) => b"oxc-direct-v1/module\0",
            #[cfg(feature = "oxc-direct")]
            Self::Script(Frontend::Oxc) => b"oxc-direct-v1/script\0",
            #[cfg(feature = "oxc-direct")]
            Self::Classic(Frontend::Oxc) => b"oxc-direct-v1/classic\0",
        }
    }
}

/// The cache this runtime keeps, or asks the default directory whether `path` has been loaded
/// before: its mark naming the file is what makes the second run of a program the one that
/// compiles everything and keeps it.
fn cache_of(context: &Context, path: &Path, len: u64) -> Option<Rc<CodeCache>> {
    let cache = crate::shared(context).code_cache.borrow().clone();
    match cache {
        Some(cache) => Some(cache),
        None => crate::code_cache_mark::deferred(context, &file_of(path), len),
    }
}

/// The file `path` names on disk: a module's and a wrapper's path is the `file:` URL their code
/// is compiled against, and the mark records files.
fn file_of(path: &Path) -> PathBuf {
    #[cfg(not(target_arch = "wasm32"))]
    {
        path.to_str()
            .and_then(|text| url::Url::parse(text).ok())
            .and_then(|url| url.to_file_path().ok())
            .unwrap_or_else(|| path.to_path_buf())
    }
    #[cfg(target_arch = "wasm32")]
    {
        path.to_path_buf()
    }
}

/// The module `source` (at `path`) is: read back from the runtime's code cache if it keeps one
/// with an entry for it, parsed otherwise, and then kept in the cache.
pub(crate) fn module(source: &str, path: &Path, context: &mut Context) -> JsResult<Module> {
    let timer = timing::compile_begin();
    let module = module_cached(source, path, context);
    let url = timer.is_some().then(|| path.to_string_lossy().into_owned());
    timing::compile_end(timer, url.as_deref().map(|url| (url, source.len())));
    module
}

fn module_cached(source: &str, path: &Path, context: &mut Context) -> JsResult<Module> {
    let Some(cache) = cache_of(context, path, source.len() as u64) else {
        return Module::parse(Source::from_bytes(source).with_path(path), None, context);
    };
    let global = boa_engine::code_cache::global_scope_fingerprint(context);
    let kind = Kind::Module(Frontend::current(context));
    match cache.load(kind, "", source, global) {
        Ok(Some(bytes)) => {
            if let Ok(module) =
                Module::from_code_cache_authenticated(bytes, source, Some(path), None, context)
            {
                cache.count(|stats| stats.hits += 1);
                timing::note_cache("hit");
                return Ok(module);
            }
            cache.count(|stats| stats.refused += 1);
            timing::note_cache("refused");
        }
        Ok(None) => {
            cache.count(|stats| stats.misses += 1);
            timing::note_cache("miss");
        }
        Err(()) => {
            cache.count(|stats| stats.refused += 1);
            timing::note_cache("refused");
        }
    }
    let module = Module::parse(Source::from_bytes(source).with_path(path), None, context)?;
    // A module that fails to compile fails when it is linked, as without the cache.
    if let Ok(Some(bytes)) = module.code_cache(context) {
        cache.store(kind, "", source, global, bytes);
        cache.count(|stats| stats.stored += 1);
    }
    Ok(module)
}

/// The script `source` (at `path`) is — a CommonJS module's wrapper: read back from the
/// runtime's code cache if it keeps one with an entry for it, parsed otherwise, and then kept in
/// the cache. A source that is not a script is refused as parsing it refuses it, and nothing
/// about it is counted: the caller decides what else it is.
pub(crate) fn script(source: &str, path: &Path, context: &mut Context) -> JsResult<Script> {
    let timer = timing::compile_begin();
    let script = script_cached(source, path, context);
    timing::compile_end(timer, None);
    script
}

fn script_cached(source: &str, path: &Path, context: &mut Context) -> JsResult<Script> {
    let Some(cache) = cache_of(context, path, source.len() as u64) else {
        return Script::parse(Source::from_bytes(source).with_path(path), None, context);
    };
    let global = boa_engine::code_cache::global_scope_fingerprint(context);
    let kind = Kind::Script(Frontend::current(context));
    let missed = match read_script(&cache, kind, source, path, global, context) {
        Ok(Some(script)) => {
            cache.count(|stats| stats.cjs_hits += 1);
            timing::note_cache("hit");
            return Ok(script);
        }
        Ok(None) => {
            timing::note_cache("miss");
            true
        }
        Err(()) => {
            cache.count(|stats| stats.cjs_refused += 1);
            timing::note_cache("refused");
            false
        }
    };
    let script = Script::parse(Source::from_bytes(source).with_path(path), None, context)?;
    if missed {
        cache.count(|stats| stats.cjs_misses += 1);
    }
    match script.code_cache(context) {
        Ok(Some(bytes)) => {
            cache.store(kind, "", source, global, bytes);
            cache.count(|stats| stats.cjs_stored += 1);
        }
        // Its wrapper compiles to code that cannot be written down; see `cjs_skipped`.
        Ok(None) => cache.count(|stats| stats.cjs_skipped += 1),
        // Compiling failed, and running it fails as it would without a cache.
        Err(_) => {}
    }
    Ok(script)
}

/// The script the cache keeps for `source`: `Ok(None)` without an entry, `Err` with one that
/// cannot be read back.
fn read_script(
    cache: &CodeCache,
    kind: Kind,
    source: &str,
    path: &Path,
    global: u64,
    context: &mut Context,
) -> Result<Option<Script>, ()> {
    let bytes = match cache.load(kind, "", source, global) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(()) => return Err(()),
    };
    Script::from_code_cache_authenticated(bytes, source, Some(path), None, context)
        .map(Some)
        .map_err(|_| ())
}

/// The classic script `source` of a page is, at `name` (its address): read back from the
/// runtime's code cache if it keeps one with an entry for it, parsed otherwise, and then kept in
/// the cache. `keep` is whether this script is worth the cache's reading and keeping; a runtime
/// with no cache of its own (set with a directory, not the default folder's mark) parses it
/// whatever `keep` says.
///
/// The entry is found by the source, the address and the digest of the global scope of the realm
/// the script is compiled in, so a script is only ever read back for the world it was compiled
/// for, and no other page's entry (another address) is read for it. Scripts that Boa cannot write
/// down (non-strict Annex B.3.2.2 block-level function declarations, [`Script::can_be_written_down`])
/// are parsed every time and counted as skipped.
pub fn classic_script(
    source: &str,
    name: &str,
    keep: bool,
    context: &mut Context,
) -> JsResult<Script> {
    let timer = timing::compile_begin();
    let script = classic_cached(source, name, keep, context);
    timing::compile_end(timer, None);
    script
}

fn classic_cached(source: &str, name: &str, keep: bool, context: &mut Context) -> JsResult<Script> {
    let path = Path::new(name);
    let cache = if keep {
        crate::shared(context).code_cache.borrow().clone()
    } else {
        None
    };
    let Some(cache) = cache else {
        return Script::parse(Source::from_bytes(source).with_path(path), None, context);
    };
    let global = boa_engine::code_cache::global_scope_fingerprint(context);
    let frontend = Frontend::current(context);
    let kind = Kind::Classic(frontend);
    let missed = match cache.load(kind, name, source, global) {
        Ok(Some(bytes)) => {
            match Script::from_code_cache_authenticated(bytes, source, Some(path), None, context) {
                Ok(script) => {
                    cache.count(|stats| stats.script_hits += 1);
                    timing::note_cache("hit");
                    return Ok(script);
                }
                Err(_) => false,
            }
        }
        Ok(None) => true,
        Err(()) => false,
    };
    if !missed {
        cache.count(|stats| stats.script_refused += 1);
        timing::note_cache("refused");
    }
    let script = Script::parse(Source::from_bytes(source).with_path(path), None, context)?;
    // Asked before compiling: writing a script down compiles every function it declares.
    if !script.can_be_written_down() {
        cache.count(|stats| stats.script_skipped += 1);
        timing::note_cache("skip");
        return Ok(script);
    }
    if missed {
        cache.count(|stats| stats.script_misses += 1);
        timing::note_cache("miss");
    }
    // Scripts with top-level lexical declarations (`let`/`const`/`class`) will change the realm's
    // global scope fingerprint as soon as they evaluate; drain any queued scripts under the old
    // fingerprint first and serialize this script synchronously while the snapshot matches.
    // All other scripts (e.g. IIFE/UMD/Webpack bundles) leave the global lexical scope unchanged
    // and defer eager full-file compilation until idle or flush.
    if script.has_global_lexicals() {
        cache.drain_deferred(context, true);
        if let Ok(Some(bytes)) = script.code_cache(context) {
            cache.store(kind, name, source, global, bytes);
            cache.count(|stats| stats.script_stored += 1);
        }
    } else {
        cache.defer_classic(name, source, global, frontend);
    }
    Ok(script)
}

#[cfg(all(test, feature = "oxc-direct"))]
mod frontend_tests {
    use super::*;

    #[test]
    fn frontend_domains_are_disjoint_and_keep_existing_keys() {
        let mut context = Context::default();
        context.set_oxc_direct(false);
        let boa = Frontend::current(&context);
        assert_eq!(Kind::Module(boa).domain(), b"module\0");
        assert_eq!(Kind::Script(boa).domain(), b"script\0");
        assert_eq!(Kind::Classic(boa).domain(), b"classic\0");
        context.set_oxc_direct(true);
        let direct = Frontend::current(&context);
        let domains = [boa, direct]
            .into_iter()
            .flat_map(|frontend| {
                [
                    Kind::Module(frontend),
                    Kind::Script(frontend),
                    Kind::Classic(frontend),
                ]
            })
            .map(Kind::domain)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(domains.len(), 6);
    }

    #[test]
    fn deferred_direct_compile_restores_lazy_and_never_evaluates() -> JsResult<()> {
        let mut context = Context::default();
        context.set_oxc_direct(true);
        context.set_lazy_compile(true);
        let mut entry = DeferredClassic {
            name: "deferred.js".into(),
            source: "globalThis.cacheProbe = function () { return 7; };".into(),
            global: boa_engine::code_cache::global_scope_fingerprint(&context),
            frontend: Frontend::current(&context),
        };
        let script = entry.parse(&mut context)?;
        assert!(context.lazy_compile());
        assert!(script.code_cache(&mut context)?.is_some());
        assert!(
            context
                .global_object()
                .get(boa_engine::js_string!("cacheProbe"), &mut context)?
                .is_undefined()
        );
        entry.source = "function (".into();
        assert!(entry.parse(&mut context).is_err());
        assert!(context.lazy_compile());
        Ok(())
    }
}
