//! A worker has no more than its page's permissions. A realm that says its workers have no Node
//! (`Runtime::set_workers_node(false)`, what a page without Node says) starts workers that have
//! none of Node's globals and no `require`, import as the web does (no `node:` module, no bare
//! name, no `file:` module), and read and write no file, whatever the realm's own grants are.
//!
//! The class of problem: a new realm that starts with the runtime's defaults, which are those of
//! `verve run`, and so has more than the page that made it. A realm that says its workers have
//! Node still has them with Node, and a `require`, but with no more disk than the realm itself.

use std::path::{Path, PathBuf};
use std::time::Duration;

use verve::Runtime;

fn js(rt: &mut Runtime, source: &str) -> String {
    let value = rt.eval(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    verve::print(&value)
}

/// A file in a folder of its own, with text no worker without Node should be able to read back.
fn secret(name: &str) -> (PathBuf, PathBuf) {
    // Tests run side by side: every folder is its own, whatever its name.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "verve-worker-confinement-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("secret.js");
    std::fs::write(&file, "export default 'SECRET-CONTENT';").unwrap();
    (dir, file)
}

/// Runs the page's turns until a worker has posted something, and answers the first thing.
fn first_heard(rt: &mut Runtime) -> String {
    for _ in 0..100 {
        rt.wait_for_workers(Duration::from_millis(100));
        rt.run_workers();
        if js(rt, "heard.length") != "0" {
            break;
        }
    }
    js(rt, "heard[0]")
}

/// What a worker made as `kind` (`blob` or `data`: classic; `module`: a `blob:` module) finds out
/// about itself, as the JSON it posts back.
fn probe(rt: &mut Runtime, kind: &str, file: &Path) -> serde_json::Value {
    let path = serde_json::to_string(&file.to_string_lossy()).unwrap();
    let address = serde_json::to_string(url::Url::from_file_path(file).unwrap().as_str()).unwrap();
    let body = format!(
        r"
        (async () => {{
          const out = {{}};
          out.globals = ['require', 'process', 'Buffer', 'global', 'setImmediate'].map((k) => k + '=' + typeof self[k]).join(' ');
          const t = async (name, f) => {{ try {{ out[name] = 'ok: ' + await f(); }} catch (x) {{ out[name] = x.name + ': ' + x.message; }} }};
          await t('import node:fs', async () => (await import('node:fs')).readFileSync({path}, 'utf8'));
          await t('import fs', async () => (await import('fs')).readFileSync({path}, 'utf8'));
          await t('import file', async () => (await import({address})).default);
          await t('require', () => require('fs').readFileSync({path}, 'utf8'));
          postMessage(JSON.stringify(out));
        }})();
        "
    );
    let make = match kind {
        "blob" => "new Worker(URL.createObjectURL(new Blob([BODY])))",
        "module" => {
            "new Worker(URL.createObjectURL(new Blob([BODY], {type: 'text/javascript'})), {type: 'module'})"
        }
        "data" => "new Worker('data:text/javascript,' + encodeURIComponent(BODY))",
        other => panic!("{other}"),
    };
    let body = serde_json::to_string(&body).unwrap();
    js(
        rt,
        &format!(
            "globalThis.heard = []; globalThis.BODY = {body}; const w = {make}; w.onmessage = (e) => heard.push(e.data); w.onerror = () => heard.push('error'); 1"
        ),
    );
    let heard = first_heard(rt);
    serde_json::from_str(&heard).unwrap_or_else(|_| panic!("{kind}: {heard}"))
}

/// Electron 39.8.10, a worker of a page without Node or without `nodeIntegrationInWorker`: none
/// of these globals, `import()` failing in Chromium's words, `require` not defined.
#[test]
fn a_worker_of_a_realm_without_node_has_no_node_and_no_disk() {
    for kind in ["blob", "data", "module"] {
        let (dir, file) = secret(kind);
        // The realm keeps its own disk, as a page does that has a preload.
        let mut rt = Runtime::new();
        rt.set_workers_node(false);
        let out = probe(&mut rt, kind, &file);
        assert_eq!(
            out["globals"],
            "require=undefined process=undefined Buffer=undefined global=undefined setImmediate=undefined",
            "{kind}"
        );
        assert_eq!(
            out["import node:fs"],
            "TypeError: Failed to fetch dynamically imported module: node:fs",
            "{kind}"
        );
        assert_eq!(
            out["import fs"], "TypeError: Failed to resolve module specifier 'fs'",
            "{kind}"
        );
        assert!(
            out["import file"]
                .as_str()
                .unwrap()
                .starts_with("TypeError: Failed to fetch dynamically imported module: file:"),
            "{kind}: {out}"
        );
        assert_eq!(
            out["require"], "ReferenceError: require is not defined",
            "{kind}"
        );
        assert!(!out.to_string().contains("SECRET-CONTENT"), "{kind}: {out}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A module worker whose static import is a Node module does not load: Electron's `Worker` gets
/// an `error` event.
#[test]
fn a_static_import_of_a_node_module_fails_a_worker_without_node() {
    let mut rt = Runtime::new();
    rt.set_workers_node(false);
    js(
        &mut rt,
        r"globalThis.heard = [];
        const code = `import 'node:fs'; postMessage('loaded');`;
        const w = new Worker(URL.createObjectURL(new Blob([code], {type: 'text/javascript'})), {type: 'module'});
        w.onmessage = (e) => heard.push(e.data); w.onerror = () => heard.push('error'); 1",
    );
    assert_eq!(first_heard(&mut rt), "error");
}

/// The setting reaches the worker's own workers.
#[test]
fn a_worker_without_node_starts_workers_without_node() {
    let mut rt = Runtime::new();
    rt.set_workers_node(false);
    js(
        &mut rt,
        r"globalThis.heard = [];
        const inner = `postMessage(typeof process + ' ' + typeof require)`;
        const code = `const w = new Worker(URL.createObjectURL(new Blob([${JSON.stringify(inner)}]))); w.onmessage = (e) => postMessage(e.data);`;
        const w = new Worker(URL.createObjectURL(new Blob([code])));
        w.onmessage = (e) => heard.push(e.data); 1",
    );
    assert_eq!(first_heard(&mut rt), "undefined undefined");
}

/// The control: a realm that says its workers have Node (the default) still has them with Node,
/// a `require`, and the files its own grants allow.
#[test]
fn a_worker_of_a_realm_with_node_still_reads_what_its_page_may() {
    for kind in ["blob", "data", "module"] {
        let (dir, file) = secret(kind);
        let mut rt = Runtime::new();
        rt.set_workers_node(true);
        let out = probe(&mut rt, kind, &file);
        assert_eq!(
            out["globals"],
            "require=function process=object Buffer=function global=object setImmediate=function",
            "{kind}"
        );
        assert!(
            out["require"].as_str().unwrap().starts_with("ok: ")
                && out["require"].as_str().unwrap().contains("SECRET-CONTENT"),
            "{kind}: {out}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A worker with Node is held to its realm's own grants: where the page may read nothing, the
/// worker reads nothing.
#[test]
fn a_worker_with_node_has_no_more_disk_than_its_page() {
    let (dir, file) = secret("none");
    let mut rt = Runtime::new();
    rt.set_permissions(verve::Permissions {
        worker: true,
        ..verve::Permissions::none()
    });
    rt.set_workers_node(true);
    let out = probe(&mut rt, "blob", &file);
    assert!(!out.to_string().contains("SECRET-CONTENT"), "{out}");
    assert!(!out["require"].as_str().unwrap().starts_with("ok"), "{out}");
    let _ = std::fs::remove_dir_all(dir);
}

/// What a worker of a realm without Node does when it starts a worker of its own from a local
/// file's address: `RAN` if the file's script ran, else what stopped it.
fn nested_from_file(local_modules: bool) -> String {
    let (dir, _) = secret("nested");
    let script = dir.join("nested.js");
    std::fs::write(&script, "postMessage('RAN')").unwrap();
    let address =
        serde_json::to_string(url::Url::from_file_path(&script).unwrap().as_str()).unwrap();
    let mut rt = Runtime::new();
    rt.set_workers_node(false);
    rt.set_local_modules(local_modules);
    let outer = format!(
        "try {{ const w = new Worker({address}); w.onmessage = (e) => postMessage(e.data); w.onerror = () => postMessage('error'); }} catch (e) {{ postMessage('threw ' + e.name); }} setTimeout(() => postMessage('silent'), 1500);"
    );
    let outer = serde_json::to_string(&outer).unwrap();
    js(
        &mut rt,
        &format!(
            "globalThis.heard = []; const w = new Worker(URL.createObjectURL(new Blob([{outer}]))); w.onmessage = (e) => heard.push(e.data); 1"
        ),
    );
    let heard = first_heard(&mut rt);
    let _ = std::fs::remove_dir_all(dir);
    heard
}

/// A worker's own workers are held to what it has: where `file:` modules are refused, a local
/// script is neither read nor run, whatever the worker's address or the realm's missing host.
#[test]
fn a_worker_without_node_does_not_start_a_local_script_of_its_own() {
    let heard = nested_from_file(false);
    assert_ne!(heard, "RAN");
}

/// Where the page may load local files (a `file:` page), its workers' workers may too, as the
/// page's own can: a worker has what its page has, not less than it.
#[test]
fn a_worker_of_a_local_page_inherits_its_local_files_rule() {
    assert_eq!(nested_from_file(true), "RAN");
}

/// A module worker of a local page imports its sibling modules, with no disk of its own.
#[test]
fn a_module_worker_of_a_local_page_imports_a_sibling_module() {
    let (dir, file) = secret("sibling");
    let address = serde_json::to_string(url::Url::from_file_path(&file).unwrap().as_str()).unwrap();
    let mut rt = Runtime::new();
    rt.set_workers_node(false);
    rt.set_local_modules(true);
    let body = serde_json::to_string(&format!(
        "import('{}').then((m) => postMessage(m.default), (e) => postMessage(e.name + ': ' + e.message));",
        address.trim_matches('"')
    ))
    .unwrap();
    js(
        &mut rt,
        &format!(
            "globalThis.heard = []; const w = new Worker(URL.createObjectURL(new Blob([{body}], {{type: 'text/javascript'}})), {{type: 'module'}}); w.onmessage = (e) => heard.push(e.data); 1"
        ),
    );
    assert_eq!(first_heard(&mut rt), "SECRET-CONTENT");
    let _ = std::fs::remove_dir_all(dir);
}

/// A realm that never said whether it may load local files grants none to its workers without
/// Node: not to a worker, and not to the worker it starts, in any kind of worker.
#[test]
fn a_worker_without_node_of_a_realm_that_never_said_imports_no_local_module() {
    let (dir, file) = secret("unstated");
    let address = serde_json::to_string(url::Url::from_file_path(&file).unwrap().as_str()).unwrap();
    let mut rt = Runtime::new();
    rt.set_workers_node(false);
    let inner = format!(
        "import({address}).then((m) => postMessage('READ ' + m.default), (e) => postMessage(e.name));"
    );
    let inner = serde_json::to_string(&inner).unwrap();
    let outer = format!(
        "const n = new Worker(URL.createObjectURL(new Blob([{inner}], {{type: 'text/javascript'}})), {{type: 'module'}}); n.onmessage = (e) => postMessage(e.data);"
    );
    let outer = serde_json::to_string(&outer).unwrap();
    js(
        &mut rt,
        &format!(
            "globalThis.heard = []; const w = new Worker(URL.createObjectURL(new Blob([{outer}]))); w.onmessage = (e) => heard.push(e.data); 1"
        ),
    );
    assert_eq!(first_heard(&mut rt), "TypeError");
    let _ = std::fs::remove_dir_all(dir);
}
