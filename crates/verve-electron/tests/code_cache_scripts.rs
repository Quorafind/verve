//! A page's classic scripts in the code cache (P46): the second load of a page reads each
//! `<script src>` back instead of compiling it, a changed script is compiled again, and a pack
//! that was damaged is never trusted. The page is loaded as the renderer does, by `verve-dom` on a
//! runtime that has the renderer's cache directory; what the renderer adds to that is the
//! directory's name, which `hub::code_cache` decides.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use verve::{CodeCacheStats, Runtime};
use verve_dom::{LoadError, LoadRequest, LoadResult, Loader, Options};

const SECRET: [u8; 32] = [0x42; 32];
/// Where the page is, and so where its scripts are: the address is part of an entry's key.
const PAGE: &str = "app://page/index.html";

/// Answers `app://page/<name>` from what the test says the files are.
struct Files(Rc<RefCell<HashMap<String, String>>>);

impl Loader for Files {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let name = request.url.path().trim_start_matches('/').to_owned();
        let body = self.0.borrow().get(&name).cloned();
        done(LoadResult {
            status: if body.is_some() { 200 } else { 404 },
            url: request.url,
            mime: None,
            headers: Vec::new(),
            body: body.map(String::into_bytes).ok_or(LoadError {
                code: -6,
                description: "ERR_FILE_NOT_FOUND".into(),
            }),
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "app"
    }
}

/// The page `index.html` with `scripts` (file names, in order) and what the files hold.
fn site(scripts: &[&str], files: &[(&str, &str)]) -> HashMap<String, String> {
    let tags: String = scripts
        .iter()
        .map(|name| format!("<script src=\"{name}\"></script>"))
        .collect();
    let mut site: HashMap<String, String> = files
        .iter()
        .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
        .collect();
    site.insert(
        "index.html".to_owned(),
        format!("<!doctype html><html><body>{tags}</body></html>"),
    );
    site
}

/// Loads the page of `site` in a runtime whose cache is `dir` (none if `None`), as the first or
/// the hundredth run of an app would, and answers what the scripts left in `window.out`, and what
/// the cache did, once flushed.
fn load(
    dir: Option<&Path>,
    site: &HashMap<String, String>,
    page: &str,
) -> (String, Option<CodeCacheStats>) {
    let (dir, site, page) = (dir.map(Path::to_path_buf), site.clone(), page.to_owned());
    // Boa and the page's parser want more stack than a test thread has.
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(move || {
            let mut runtime = Runtime::new();
            if let Some(dir) = &dir {
                runtime
                    .set_code_cache_dir_with_secret(dir, SECRET)
                    .expect("the cache directory opens");
            }
            let options = Options {
                loader: Some(Box::new(Files(Rc::new(RefCell::new(site))))),
                ..Options::default()
            };
            let document =
                verve_dom::install(&mut runtime, options).expect("the document installs");
            document.navigate_initial(&mut runtime, &page);
            for _ in 0..200 {
                document.pump_loads(&mut runtime);
                if !document.is_loading() {
                    break;
                }
            }
            assert!(!document.is_loading(), "the page loaded");
            let out = runtime
                .eval("JSON.stringify(window.out)")
                .map(|value| verve::print(&value))
                .expect("the scripts ran");
            runtime.flush_code_cache();
            (out, runtime.code_cache_stats())
        })
        .expect("a thread")
        .join()
        .expect("the page's thread ends")
}

fn cache_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("scripts-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// What `window.out` is after `LIB` and then `APP` ran: a library that fills in what it needs, and
/// a script that uses it, each wrapped so that it declares nothing in the global scope.
const LIB: &str =
    "(function () { window.out = { n: 1 }; window.add = function (a, b) { return a + b; }; })();";
const APP: &str = "(function () { window.out.sum = window.add(window.out.n, 41); \
                   window.out.where = document.currentScript.getAttribute('src'); })();";

fn expected() -> String {
    r#"{"n":1,"sum":42,"where":"app.js"}"#.to_owned()
}

fn pack_in(dir: &Path) -> PathBuf {
    let packs: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("the cache directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .collect();
    assert_eq!(packs.len(), 1, "one pack: {packs:?}");
    packs.into_iter().next().expect("a pack")
}

#[test]
fn a_page_with_classic_scripts_hits_the_cache_on_its_second_load_and_gives_the_same_result() {
    let dir = cache_dir("second");
    let site = site(&["lib.js", "app.js"], &[("lib.js", LIB), ("app.js", APP)]);
    let (plain, none) = load(None, &site, PAGE);
    assert!(none.is_none());
    assert_eq!(plain, expected());

    let (first, stats) = load(Some(&dir), &site, PAGE);
    let stats = stats.expect("a cache is set");
    assert_eq!(first, plain);
    assert_eq!(
        (stats.script_hits, stats.script_misses, stats.script_stored),
        (0, 2, 2),
        "{stats:?}"
    );
    assert_eq!(
        (stats.script_refused, stats.script_skipped),
        (0, 0),
        "{stats:?}"
    );

    let (second, stats) = load(Some(&dir), &site, PAGE);
    let stats = stats.expect("a cache is set");
    assert_eq!(
        second, plain,
        "a script read back does what a compiled one does"
    );
    assert_eq!(
        (stats.script_hits, stats.script_misses, stats.script_stored),
        (2, 0, 0),
        "{stats:?}"
    );
    assert_eq!(stats.script_refused, 0, "{stats:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_changed_script_is_compiled_again_and_the_old_entry_is_not_used_for_it() {
    let dir = cache_dir("changed");
    let before = site(&["lib.js", "app.js"], &[("lib.js", LIB), ("app.js", APP)]);
    load(Some(&dir), &before, PAGE);

    let changed = APP.replace("41", "58");
    let after = site(
        &["lib.js", "app.js"],
        &[("lib.js", LIB), ("app.js", &changed)],
    );
    let (out, stats) = load(Some(&dir), &after, PAGE);
    let stats = stats.expect("a cache is set");
    assert!(out.contains(r#""sum":59"#), "the new source ran: {out}");
    assert_eq!(
        (stats.script_hits, stats.script_misses, stats.script_stored),
        (1, 1, 1),
        "{stats:?}"
    );
    assert_eq!(stats.script_refused, 0, "{stats:?}");

    // Both are there next time: the old source still has its entry, and the new one has its own.
    let (_, stats) = load(Some(&dir), &after, PAGE);
    assert_eq!(stats.expect("a cache").script_hits, 2);
    let (out, stats) = load(Some(&dir), &before, PAGE);
    assert_eq!(out, expected());
    assert_eq!(stats.expect("a cache").script_hits, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_script_is_kept_for_its_own_address_only() {
    let dir = cache_dir("address");
    let first = site(&["lib.js", "app.js"], &[("lib.js", LIB), ("app.js", APP)]);
    load(Some(&dir), &first, PAGE);
    // The same text under another name does not find the entry of the first.
    let moved = site(
        &["lib.js", "other.js"],
        &[("lib.js", LIB), ("other.js", APP)],
    );
    let (_, stats) = load(Some(&dir), &moved, PAGE);
    let stats = stats.expect("a cache is set");
    assert_eq!(
        (stats.script_hits, stats.script_misses),
        (1, 1),
        "{stats:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_damaged_pack_is_refused_and_the_scripts_run_from_their_source() {
    let dir = cache_dir("damaged");
    let site = site(&["lib.js", "app.js"], &[("lib.js", LIB), ("app.js", APP)]);
    load(Some(&dir), &site, PAGE);
    let pack = pack_in(&dir);
    let good = std::fs::read(&pack).expect("the pack");

    // A byte of the last entry's code: the entry is there and does not match its tag.
    let mut damaged = good.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 0x5a;
    std::fs::write(&pack, &damaged).expect("a damaged pack");
    let (out, stats) = load(Some(&dir), &site, PAGE);
    let stats = stats.expect("a cache is set");
    assert_eq!(out, expected(), "the source ran");
    assert_eq!(stats.script_refused, 1, "the entry was refused: {stats:?}");
    assert!(stats.script_hits < 2, "{stats:?}");
    // The pack is mended by what was compiled instead.
    let (out, stats) = load(Some(&dir), &site, PAGE);
    assert_eq!(out, expected());
    assert_eq!(stats.expect("a cache").script_hits, 2, "mended");

    // Damage anywhere, and cut short: never read as code, always the source.
    for at in [8, 40, good.len() / 3, good.len() / 2] {
        let mut damaged = good.clone();
        damaged[at] ^= 0x5a;
        std::fs::write(&pack, &damaged).expect("a damaged pack");
        let (out, stats) = load(Some(&dir), &site, PAGE);
        assert_eq!(out, expected(), "damage at {at}");
        assert!(
            stats.expect("a cache").script_hits < 2,
            "damage at {at} is noticed"
        );
    }
    for len in [0, 7, good.len() / 2] {
        std::fs::write(&pack, &good[..len]).expect("a short pack");
        let (out, stats) = load(Some(&dir), &site, PAGE);
        assert_eq!(out, expected(), "cut to {len}");
        assert!(stats.expect("a cache").script_hits < 2, "cut to {len}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scripts_with_global_declarations_hit_the_cache_and_preserve_semantics() {
    let dir = cache_dir("global");
    const VARS: &str = "var base = 20; function double(x) { return x * 2; }";
    const LEXS: &str = "let extra = 2; class Holder { constructor(v) { this.v = v; } }";
    const USE: &str = "window.out = { sum: new Holder(double(base) + extra).v };";
    let site = site(
        &["vars.js", "lexs.js", "use.js"],
        &[("vars.js", VARS), ("lexs.js", LEXS), ("use.js", USE)],
    );
    let (plain, _) = load(None, &site, PAGE);
    assert_eq!(plain, r#"{"sum":42}"#);

    let (first, stats) = load(Some(&dir), &site, PAGE);
    let stats = stats.expect("a cache is set");
    assert_eq!(first, plain);
    assert_eq!(
        (
            stats.script_hits,
            stats.script_misses,
            stats.script_stored,
            stats.script_skipped
        ),
        (0, 3, 3, 0),
        "first run: {stats:?}"
    );

    let (second, stats) = load(Some(&dir), &site, PAGE);
    let stats = stats.expect("a cache is set");
    assert_eq!(second, plain);
    assert_eq!(
        (
            stats.script_hits,
            stats.script_misses,
            stats.script_stored,
            stats.script_skipped
        ),
        (3, 0, 0, 0),
        "second run: {stats:?}"
    );
    assert_eq!(stats.script_refused, 0, "{stats:?}");

    // A damaged cached script with global lexicals must not leak withdrawn bindings into the
    // realm before falling back to source parsing.
    let pack = pack_in(&dir);
    let mut damaged = std::fs::read(&pack).expect("the pack");
    let last = damaged.len() - 1;
    damaged[last] ^= 0x5a;
    std::fs::write(&pack, &damaged).expect("damaged pack");
    let (repaired, stats) = load(Some(&dir), &site, PAGE);
    let stats = stats.expect("a cache is set");
    assert_eq!(repaired, plain);
    assert_eq!(stats.script_refused, 1, "{stats:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cached_global_lexical_redeclaration_still_throws_syntax_error() {
    let dir = cache_dir("lex-dup");
    const FIRST: &str = "let shared = 1; window.out = { ok: shared, errs: [] }; \
        window.addEventListener('error', (e) => window.out.errs.push(e.message));";
    const SECOND: &str = "let shared = 2; window.out.ranSecond = true;";
    // Cache FIRST on its own first so its cached entry exists before SECOND runs.
    let one = site(&["first.js"], &[("first.js", FIRST)]);
    load(Some(&dir), &one, PAGE);

    let both = site(
        &["first.js", "second.js"],
        &[("first.js", FIRST), ("second.js", SECOND)],
    );
    let (out, stats) = load(Some(&dir), &both, PAGE);
    let stats = stats.expect("a cache is set");
    assert!(
        out.contains("SyntaxError") && !out.contains("ranSecond"),
        "expected redeclaration SyntaxError: {out}"
    );
    assert_eq!(stats.script_hits, 1, "first.js hit cache: {stats:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_non_strict_script_with_annex_b_block_function_is_skipped() {
    let dir = cache_dir("annex-b");
    const ANNEX_B: &str =
        "if (true) { function hoisted() { return 42; } } window.out = { sum: hoisted() };";
    let site = site(&["annex.js"], &[("annex.js", ANNEX_B)]);
    for run in 0..2 {
        let (out, stats) = load(Some(&dir), &site, PAGE);
        let stats = stats.expect("a cache is set");
        assert_eq!(out, r#"{"sum":42}"#, "run {run}");
        assert_eq!(
            (stats.script_hits, stats.script_stored, stats.script_skipped),
            (0, 0, 1),
            "run {run}: {stats:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
