//! What a world imports is by the world's own rules, not its realm's: a numbered world of a page
//! that has Node still imports as the web does, and a script without an address resolves its
//! relative `import()` against the base the host gives (`document.baseURI`), not the process's
//! working directory. Electron 39.8.10's answers (P27's probe).

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::rc::Rc;

use url::Url;
use verve::{MAIN_WORLD, ModuleRules, Runtime, WorldId};

/// What `import(specifier)` came to in `world`, as `ok:<default>` or `<name>: <message>`.
fn imported(rt: &mut Runtime, world: WorldId, specifier: &str) -> String {
    let previous = rt.enter_world(world);
    let source = format!(
        "globalThis.out = 'pending';
         import({}).then(
           (m) => {{ globalThis.out = 'ok:' + (m.default ?? 'ns'); }},
           (e) => {{ globalThis.out = e.name + ': ' + e.message; }});",
        serde_json::to_string(specifier).unwrap()
    );
    rt.eval(&source).expect("the import starts");
    rt.run_microtasks();
    let value = rt.eval("String(globalThis.out)").unwrap();
    rt.enter_world(previous);
    verve::print(&value)
}

fn folder(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "verve-world-modules-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn with_world(rules: ModuleRules) -> (Runtime, WorldId) {
    let mut rt = Runtime::new();
    let world = rt.create_world().expect("a world");
    rt.set_world_modules(world, rules);
    (rt, world)
}

#[test]
fn a_web_world_of_a_realm_with_node_has_no_node_modules() {
    let (mut rt, world) = with_world(ModuleRules::Web);
    assert!(imported(&mut rt, MAIN_WORLD, "node:fs").starts_with("ok:"));
    assert_eq!(
        imported(&mut rt, world, "node:fs"),
        "TypeError: Failed to fetch dynamically imported module: node:fs"
    );
    assert_eq!(
        imported(&mut rt, world, "node:path"),
        "TypeError: Failed to fetch dynamically imported module: node:path"
    );
    assert_eq!(
        imported(&mut rt, world, "fs"),
        "TypeError: Failed to resolve module specifier 'fs'"
    );
    assert_eq!(
        imported(&mut rt, world, "lodash"),
        "TypeError: Failed to resolve module specifier 'lodash'"
    );
    // The web still loads what it is given whole.
    assert_eq!(
        imported(&mut rt, world, "data:text/javascript,export default 7"),
        "ok:7"
    );
}

#[test]
fn a_world_not_told_has_its_realms_rules() {
    let mut rt = Runtime::new();
    let world = rt.create_world().expect("a world");
    assert!(imported(&mut rt, world, "node:fs").starts_with("ok:"));
    rt.set_web_modules(true);
    assert_eq!(
        imported(&mut rt, world, "node:fs"),
        "TypeError: Failed to fetch dynamically imported module: node:fs"
    );
}

#[test]
fn a_node_world_of_a_web_realm_refuses_a_script_without_a_file() {
    let mut rt = Runtime::new();
    rt.set_web_modules(true);
    let world = rt.create_world().expect("a world");
    rt.set_world_modules(world, ModuleRules::Node);
    // `eval` gives its script no path: Chromium's answer in a world that has Node.
    for specifier in [
        "node:fs",
        "fs",
        "./rel.mjs",
        "data:text/javascript,export default 1",
    ] {
        assert_eq!(
            imported(&mut rt, world, specifier),
            "TypeError: A dynamic import callback was not specified.",
            "{specifier}"
        );
    }
    // The realm's other worlds keep its rules.
    assert_eq!(
        imported(&mut rt, MAIN_WORLD, "node:fs"),
        "TypeError: Failed to fetch dynamically imported module: node:fs"
    );
}

#[test]
fn a_node_world_imports_node_modules_from_a_module_of_its_own() {
    let dir = folder("node-world");
    let file = dir.join("main.mjs");
    std::fs::write(
        &file,
        "const fs = await import('node:fs'); globalThis.out = typeof fs.readFileSync;",
    )
    .unwrap();
    let mut rt = Runtime::new();
    rt.set_web_modules(true);
    let world = rt.create_world().expect("a world");
    rt.set_world_modules(world, ModuleRules::Node);
    let previous = rt.enter_world(world);
    rt.import_module(url::Url::from_file_path(&file).unwrap().as_str(), None)
        .expect("the import starts");
    rt.run_microtasks();
    let value = rt.eval("String(globalThis.out)").unwrap();
    rt.enter_world(previous);
    assert_eq!(verve::print(&value), "function");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_relative_import_resolves_against_the_base_the_host_gives() {
    let dir = folder("base");
    std::fs::create_dir_all(dir.join("doc")).unwrap();
    std::fs::write(dir.join("doc/rel.mjs"), "export default 'DOC-DIR';").unwrap();
    let (mut rt, world) = with_world(ModuleRules::Web);
    // No base: the process's working directory, where there is no such file.
    assert!(
        imported(&mut rt, world, "./rel.mjs")
            .starts_with("TypeError: Failed to fetch dynamically imported module: file:///"),
    );
    let base = Url::from_file_path(dir.join("doc/page.html")).unwrap();
    let answer = base.clone();
    rt.set_import_base(Some(Rc::new(move |importer: Option<&Url>| {
        importer.is_none().then(|| answer.clone())
    })));
    assert_eq!(imported(&mut rt, world, "./rel.mjs"), "ok:DOC-DIR");
    assert_eq!(imported(&mut rt, MAIN_WORLD, "./rel.mjs"), "ok:DOC-DIR");
    rt.set_import_base(None);
    assert!(imported(&mut rt, world, "./rel.mjs").starts_with("TypeError"));
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_web_import_that_fails_says_the_address_and_nothing_of_the_disk() {
    let (mut rt, world) = with_world(ModuleRules::Web);
    let missing = Url::from_file_path(std::env::temp_dir().join("verve-no-such-module.mjs"))
        .unwrap()
        .to_string();
    let said = imported(&mut rt, world, &missing);
    assert_eq!(
        said,
        format!("TypeError: Failed to fetch dynamically imported module: {missing}")
    );
    assert!(!said.contains("os error"), "{said}");
}

/// Runs `source` in `world`, then answers `globalThis.out` there.
fn out_of(rt: &mut Runtime, world: WorldId, source: &str) -> String {
    let previous = rt.enter_world(world);
    rt.eval("globalThis.out = 'pending'").unwrap();
    rt.eval(source).expect("the script runs");
    rt.run_microtasks();
    let value = rt.eval("String(globalThis.out)").unwrap();
    rt.enter_world(previous);
    verve::print(&value)
}

/// Starts the module `entry` (a file of its own, so it has a path) as `world`'s own, and
/// answers `globalThis.out` there.
fn entered(rt: &mut Runtime, world: WorldId, entry: &std::path::Path) -> String {
    let previous = rt.enter_world(world);
    rt.eval("globalThis.out = 'pending'").unwrap();
    rt.import_module(Url::from_file_path(entry).unwrap().as_str(), None)
        .expect("the import starts");
    rt.run_microtasks();
    let value = rt.eval("String(globalThis.out)").unwrap();
    rt.enter_world(previous);
    verve::print(&value)
}

/// A module `x.mjs` that needs Node, and an entry per world that imports it by its address.
fn node_module(dir: &std::path::Path, entries: &[&str]) -> Vec<PathBuf> {
    std::fs::write(
        dir.join("x.mjs"),
        "import fs from 'node:fs'; export default typeof fs.readFileSync;",
    )
    .unwrap();
    let address = Url::from_file_path(dir.join("x.mjs")).unwrap();
    entries
        .iter()
        .map(|name| {
            let path = dir.join(format!("{name}.mjs"));
            std::fs::write(
                &path,
                format!(
                    "import({}).then((m) => {{ globalThis.out = 'ok:' + m.default; }}, \
                     (e) => {{ globalThis.out = e.name + ': ' + e.message; }});",
                    serde_json::to_string(address.as_str()).unwrap()
                ),
            )
            .unwrap();
            path
        })
        .collect()
}

/// A world gets no module instance another world made: the module a Node world loaded, with
/// its `node:fs`, is not the web world's, whichever of them imported it first.
#[test]
fn a_web_world_does_not_get_the_node_worlds_instance_of_a_module() {
    for node_first in [true, false] {
        let dir = folder("instances");
        let entries = node_module(&dir, &["node", "web"]);
        let mut rt = Runtime::new();
        rt.set_web_modules(true);
        let node = rt.create_world().expect("a world");
        let web = rt.create_world().expect("a world");
        rt.set_world_modules(node, ModuleRules::Node);
        rt.set_world_modules(web, ModuleRules::Web);
        let (node_says, web_says);
        if node_first {
            node_says = entered(&mut rt, node, &entries[0]);
            web_says = entered(&mut rt, web, &entries[1]);
        } else {
            web_says = entered(&mut rt, web, &entries[1]);
            node_says = entered(&mut rt, node, &entries[0]);
        }
        assert_eq!(node_says, "ok:function", "node first: {node_first}");
        assert_eq!(
            web_says, "TypeError: Failed to fetch dynamically imported module: node:fs",
            "node first: {node_first}"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}

/// The same module imported by two worlds is two instances, each made of its own world's
/// built-ins, and one world's two imports are the one instance.
#[test]
fn every_world_has_its_own_instance_of_a_module() {
    let dir = folder("own");
    let file = dir.join("o.mjs");
    std::fs::write(
        &file,
        "export const o = {}; export const n = (globalThis.n = (globalThis.n ?? 0) + 1);",
    )
    .unwrap();
    let address = serde_json::to_string(Url::from_file_path(&file).unwrap().as_str()).unwrap();
    let mut rt = Runtime::new();
    let other = rt.create_world().expect("a world");
    let probe = format!(
        "Promise.all([import({address}), import({address})]).then(([a, b]) => {{ \
           globalThis.out = [a === b, a.o.constructor === Object, a.n].join(); }});"
    );
    // Each world's `Object` is its own: a shared instance would fail one of them.
    assert_eq!(out_of(&mut rt, MAIN_WORLD, &probe), "true,true,1");
    assert_eq!(out_of(&mut rt, other, &probe), "true,true,1");
    std::fs::remove_dir_all(dir).ok();
}

/// An import is judged by the world that runs it, not by the script the engine finds by
/// walking the stack: a function with no script of its own (a handler the parser compiled)
/// called beneath a Node world's script imports as its own world does.
#[test]
fn a_function_of_a_web_world_imports_as_the_web_beneath_a_node_worlds_frames() {
    let dir = folder("beneath");
    let entries = {
        let path = dir.join("caller.mjs");
        std::fs::write(
            &path,
            "globalThis.f().then((r) => { globalThis.out = r; });",
        )
        .unwrap();
        path
    };
    let mut rt = Runtime::new();
    rt.set_web_modules(true);
    let node = rt.create_world().expect("a world");
    let web = rt.create_world().expect("a world");
    rt.set_world_modules(node, ModuleRules::Node);
    rt.set_world_modules(web, ModuleRules::Web);
    // Made from Rust with no frame on the stack, as the parser makes a handler.
    let previous = rt.enter_world(web);
    let made = verve::native::construct_global(
        rt.context(),
        "Function",
        &[verve::native::js_text(
            "return import('node:fs').then(() => 'imported', (e) => e.message);",
        )],
    )
    .expect("a function");
    rt.enter_world(previous);
    let global = rt.world_global(node).expect("a global");
    global
        .set(
            verve::boa_engine::js_string!("f"),
            made,
            false,
            rt.context(),
        )
        .unwrap();
    assert_eq!(
        entered(&mut rt, node, &entries),
        "Failed to fetch dynamically imported module: node:fs"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_web_import_of_what_is_no_script_says_nothing_of_the_disk() {
    let dir = folder("kinds");
    let text = dir.join("x.txt");
    std::fs::write(&text, "not a script").unwrap();
    let (mut rt, world) = with_world(ModuleRules::Web);
    for address in [
        Url::from_file_path(&text).unwrap().to_string(),
        "blob:https://nobody.test/none".to_owned(),
    ] {
        let said = imported(&mut rt, world, &address);
        assert_eq!(
            said,
            format!("TypeError: Failed to fetch dynamically imported module: {address}")
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

/// The document's import map is the main world's: a page that maps a specifier does not choose
/// what another world (a preload's) imports, as Blink applies it to its own module map only.
#[test]
fn the_documents_import_map_applies_to_the_main_world_only() {
    let mut rt = Runtime::new();
    let web = rt.create_world().expect("a world");
    let page = rt.create_world().expect("a world");
    rt.set_world_modules(web, ModuleRules::Web);
    let base = Url::parse("https://example.test/").unwrap();
    let map = verve::ImportMap::parse(
        r#"{"imports":{"x":"data:text/javascript,export default 1"}}"#,
        &base,
    )
    .unwrap();
    rt.set_import_map(Some(map));
    assert_eq!(imported(&mut rt, MAIN_WORLD, "x"), "ok:1");
    assert_eq!(
        imported(&mut rt, web, "x"),
        "TypeError: Failed to resolve module specifier 'x'"
    );
    assert!(!imported(&mut rt, page, "x").starts_with("ok:"));
}

/// A sealed world is the web's, and a script run in it from outside may not import.
#[test]
fn a_sealed_world_refuses_a_script_with_no_file() {
    let (mut rt, world) = with_world(ModuleRules::Sealed);
    for specifier in [
        "node:fs",
        "./rel.mjs",
        "data:text/javascript,export default 1",
    ] {
        assert_eq!(
            imported(&mut rt, world, specifier),
            "TypeError: A dynamic import callback was not specified.",
            "{specifier}"
        );
    }
    // A module of its own in the world imports as the web does.
    let dir = folder("sealed");
    let entries = node_module(&dir, &["entry"]);
    assert_eq!(
        entered(&mut rt, world, &entries[0]),
        "TypeError: Failed to fetch dynamically imported module: node:fs"
    );
    std::fs::remove_dir_all(dir).ok();
}
