//! CommonJS as Node has it — built-ins by either name, a plugin's own files, `require.cache`,
//! `require.resolve`, `require('module')` — and `process` as Electron's renderer has it.

use std::path::{Path, PathBuf};

use crate::common;
use verve::Runtime;

/// A folder of its own for one test, with `files` written in it.
fn folder(test: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("verve-modules-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (name, text) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

/// Runs `body` as `main.js` in `dir`; it sets `exports.result` to an array.
fn run_in(rt: &mut Runtime, dir: &Path, body: &str) -> Vec<String> {
    let exports = rt
        .load_module(&dir.join("main.js"), body)
        .unwrap_or_else(|e| panic!("{e}"));
    common::result_of(rt, exports)
}

#[test]
fn built_ins_answer_to_both_names_and_to_a_trailing_slash() {
    let dir = folder("builtins", &[]);
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        exports.result = [
            require('node:path') === require('path'),
            require('node:process') === process,
            require('process') === globalThis.process,
            require('node:events') === require('events'),
            // Electron's `original-fs`: the same `fs` implementation, never reading through an
            // overlay — so an object of its own, not another name for `fs`'s.
            require('original-fs') !== require('fs'),
            typeof require('original-fs').readFileSync,
            require('node:original-fs') === require('original-fs'),
            require('module').isBuiltin('node:fs'),
            require('module').isBuiltin('left-pad'),
            require.resolve('node:fs'),
            (() => { try { require('left-pad'); return 'found' } catch (e) { return e.code } })(),
            (() => { try { require(5); return 'found' } catch (e) { return e.code } })(),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "true",
            "true",
            "true",
            "true",
            "true",
            "function",
            "true",
            "true",
            "false",
            "node:fs",
            "MODULE_NOT_FOUND",
            "ERR_INVALID_ARG_TYPE"
        ]
    );
}

#[test]
fn a_plugins_own_files_folders_packages_and_json() {
    let dir = folder(
        "files",
        &[
            (
                "lib/a.js",
                "exports.name = 'a'; exports.dir = __dirname; exports.file = __filename;",
            ),
            ("lib/data.json", "{ \"n\": 3 }"),
            ("lib/pkg/package.json", "{ \"main\": \"./dist/entry\" }"),
            ("lib/pkg/dist/entry.js", "module.exports = 'pkg main';"),
            ("lib/idx/index.js", "module.exports = 'index';"),
            (
                "node_modules/dep/package.json",
                "{ \"exports\": { \".\": { \"require\": \"./cjs.js\" } } }",
            ),
            (
                "node_modules/dep/cjs.js",
                "module.exports = 'dep ' + require('../../lib/a').name;",
            ),
            (
                "lib/cycle-a.js",
                "exports.early = 1; const b = require('./cycle-b'); exports.b = b.saw;",
            ),
            (
                "lib/cycle-b.js",
                "exports.saw = require('./cycle-a').early;",
            ),
            (
                "lib/count.js",
                "globalThis.runs = (globalThis.runs || 0) + 1; module.exports = runs;",
            ),
        ],
    );
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        const path = require('path');
        const a = require('./lib/a');
        const first = require('./lib/count.js');
        const again = require('./lib/count');
        const key = require.resolve('./lib/count');
        delete require.cache[key];
        const fresh = require('./lib/count');
        exports.result = [
            a.name,
            path.basename(a.dir),
            path.basename(a.file),
            require('./lib/data.json').n,
            require('./lib/data').n,
            require('./lib/pkg'),
            require('./lib/idx'),
            require('dep'),
            require('./lib/cycle-a').b,
            first, again, fresh,
            require.cache[require.resolve('./lib/a')].exports === a,
            module.children.length > 0,
            typeof module.paths[0],
            require('module').createRequire(path.join(__dirname, 'lib', 'x.js'))('./a') === a,
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "a", "lib", "a.js", "3", "3", "pkg main", "index", "dep a", "1", "1", "1", "2", "true",
            "true", "string", "true"
        ]
    );
}

/// A package whose `main` is written `./x.js` is the file `pkg/x.js`, as in Node: the path a
/// `main` names is made absolute and cleaned, so `require.resolve`, `module.id`, `__filename`
/// and the `require.cache` key all name the same string, with no `./` in it. Before this,
/// `require.resolve` answered `pkg/./x.js`, which the cache had no entry for.
#[test]
fn a_package_main_is_cleaned_the_way_node_cleans_it() {
    let dir = folder(
        "main",
        &[
            ("lib/dotted/package.json", "{ \"main\": \"./x.js\" }"),
            (
                "lib/dotted/x.js",
                "exports.id = module.id; exports.file = __filename;",
            ),
        ],
    );
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        const path = require('path');
        const x = require('./lib/dotted');
        const key = require.resolve('./lib/dotted');
        exports.result = [
            path.basename(x.id),
            path.basename(x.file),
            String(require.cache[key] !== undefined),
            /(^|[\/])\.([\/]|$)/.test(x.file) ? 'dot segment' : 'clean',
        ];
    "#,
    );
    assert_eq!(result, ["x.js", "x.js", "true", "clean"]);
}

/// A native addon is refused the way Node refuses one under `--no-addons`, by
/// name and code, so a package that falls back from its addon (or reports it)
/// can tell this from a broken file.
#[test]
fn a_native_addon_is_refused_by_name() {
    let dir = folder(
        "addon",
        &[(
            "node_modules/native/package.json",
            "{ \"main\": \"./build/binding.node\" }",
        )],
    );
    let binary = dir.join("node_modules/native/build/binding.node");
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    std::fs::write(&binary, [0x4d, 0x5a, 0x90, 0x00, 0xff, 0xfe]).unwrap();
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        const attempt = (load) => { try { load(); return 'loaded' } catch (e) { return `${e.code}: ${e.message}` } };
        exports.result = [
            attempt(() => require('native')),
            attempt(() => require('./node_modules/native/build/binding.node')),
        ];
    "#,
    );
    let refused =
        "ERR_DLOPEN_DISABLED: Cannot load native addon because loading addons is disabled.";
    assert_eq!(result, [refused, refused]);
}

#[test]
fn process_looks_like_electrons_renderer() {
    let dir = folder("process", &[]);
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        const EventEmitter = require('events');
        const heard = [];
        process.on('warning', w => heard.push(w.name + ':' + w.message));
        process.emitWarning('careful', 'DeprecationWarning');
        process.stdout.write('to the console\n');
        const t = process.hrtime();
        const d = process.hrtime(t);
        exports.result = [
            process.version.startsWith('v22.'),
            typeof process.versions.node,
            typeof process.versions.electron,
            process.type,
            typeof process.browser,
            process instanceof EventEmitter,
            typeof process.hrtime.bigint(),
            d.length,
            typeof process.memoryUsage().heapUsed,
            typeof process.uptime(),
            typeof process.cwd(),
            typeof process.env,
            typeof process.pid,
            ['x64', 'arm64', 'ia32'].includes(process.arch),
            heard.join(','),
            process.stdout.isTTY,
            (() => { try { process.binding('fs'); return 'bound' } catch (e) { return 'no binding' } })(),
            (() => { process.exit(3); return process.exitCode })(),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "true",
            "string",
            "string",
            "renderer",
            "undefined",
            "true",
            "bigint",
            "2",
            "number",
            "number",
            "string",
            "object",
            "number",
            "true",
            "DeprecationWarning:careful",
            "false",
            "no binding",
            "3",
        ]
    );
    let console = rt.take_console();
    assert!(console.iter().any(|l| l.text == "to the console"));
    assert!(
        console
            .iter()
            .any(|l| l.text.contains("DeprecationWarning: careful"))
    );
}

#[test]
fn process_has_nodes_type_tag() {
    let mut rt = Runtime::new();
    let result = rt
        .eval(
            r#"JSON.stringify([
                Object.prototype.toString.call(process),
                Object.getOwnPropertyDescriptor(process, Symbol.toStringTag)
            ])"#,
        )
        .unwrap();
    assert_eq!(
        verve::print(&result),
        r#"["[object process]",{"value":"process","writable":true,"enumerable":false,"configurable":false}]"#
    );
}

#[test]
fn node_classes_extend_three_ways() {
    let dir = folder("classes", &[]);
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        const EventEmitter = require('events');
        const util = require('util');
        // ES5, as old npm code writes it.
        function Old() { EventEmitter.call(this); this.mine = true; }
        util.inherits(Old, EventEmitter);
        // A class.
        class New extends EventEmitter { constructor() { super(); this.mine = true; } }
        // A mixin: called on an object that does not inherit it.
        const mixed = { own: 1 };
        EventEmitter.call(mixed);
        const results = [];
        for (const e of [new Old(), new New(), new EventEmitter()]) {
            let got = 0;
            e.on('x', v => got += v);
            e.emit('x', 2);
            results.push(String(got) + (e instanceof EventEmitter) + (e.mine === true));
        }
        exports.result = results.concat([typeof mixed._events, Old.super_ === EventEmitter]);
    "#,
    );
    assert_eq!(
        result,
        ["2truetrue", "2truetrue", "2truefalse", "object", "true"]
    );
}

/// A global made on first use, read again where the first read was — a constructor called in a
/// loop — is still a constructor: Boa's cached lookup of a global otherwise loses `new.target`
/// once the global changes from an accessor to a value.
#[test]
fn a_lazy_global_constructs_again_and_again() {
    let dir = folder("lazy", &[]);
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        const made = [];
        for (const i of [1, 2, 3]) made.push(new TextDecoderStream() instanceof TextDecoderStream);
        const before = globalThis.ReadableStream;
        globalThis.ReadableStream = 'replaced';
        exports.result = made.concat([typeof before, ReadableStream]);
    "#,
    );
    assert_eq!(result, ["true", "true", "true", "function", "replaced"]);
}

/// The host requires from native code, and hands scripts a `window.require` of no module's —
/// built-ins by either name, its own (`electron`) among them, files by absolute path.
#[test]
fn the_host_requires_natively_and_gives_scripts_a_window_require() {
    let dir = folder(
        "native-require",
        &[("lib/x.js", "module.exports = 'x file';")],
    );
    let mut rt = Runtime::new();
    let electron = rt.eval("({ remote: 'stub' })").unwrap();
    rt.define_builtin("electron", electron);
    let original = rt.require("node:original-fs").unwrap();
    assert!(rt.require("node:original-fs").unwrap() == original);
    assert!(rt.require("fs").unwrap() != original);
    assert!(
        rt.require("nope")
            .unwrap_err()
            .contains("Cannot find module 'nope'")
    );
    let require = rt.global_require();
    rt.context()
        .register_global_property(
            boa_engine::js_string!("windowRequire"),
            require,
            boa_engine::property::Attribute::all(),
        )
        .unwrap();
    let file = dir.join("lib").join("x.js");
    let result = run_in(
        &mut rt,
        &dir,
        &format!(
            r#"
            exports.result = [
                windowRequire('electron').remote,
                windowRequire('node:fs') === require('fs'),
                windowRequire({file:?}),
                typeof windowRequire.resolve,
                typeof require('node:sqlite').DatabaseSync,
                (() => {{ try {{ new (require('node:sqlite').DatabaseSync)(':memory:'); return 'made' }} catch (e) {{ return e.code }} }})(),
                (() => {{ try {{ require('sqlite'); return 'found' }} catch (e) {{ return e.code }} }})(),
            ];
        "#,
            file = file.to_string_lossy()
        ),
    );
    let expected_sqlite = if cfg!(feature = "sqlite") {
        "made"
    } else {
        "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM"
    };
    assert_eq!(
        result,
        [
            "stub",
            "true",
            "x file",
            "function",
            "function",
            expected_sqlite,
            "MODULE_NOT_FOUND"
        ]
    );
}

/// `URLPattern` as bundles use it: a dictionary of parts with named and regular-expression
/// groups (zotlit's own pattern), a pattern string, and one against a base URL.
#[test]
fn url_patterns_match_and_say_what_they_matched() {
    let dir = folder("urlpattern", &[]);
    let mut rt = Runtime::new();
    let result = run_in(
        &mut rt,
        &dir,
        r#"
        const items = new URLPattern({ protocol: 'http', hostname: 'zotero.org', pathname: '/:type(users|groups){/local}?/:libraryID/items/:key' });
        const hit = items.exec('http://zotero.org/users/local/abc/items/K1');
        const plain = items.exec('http://zotero.org/groups/42/items/K2');
        const books = new URLPattern('https://example.com/books/:id?');
        const relative = new URLPattern('./docs/*', 'https://site.dev/app/index.html');
        exports.result = [
            hit.pathname.groups.type, hit.pathname.groups.libraryID, hit.pathname.groups.key,
            plain.pathname.groups.type, plain.pathname.groups.libraryID,
            items.test('http://zotero.org/people/1/items/K'), items.test('https://zotero.org/users/1/items/K'),
            items.hasRegExpGroups, items.search,
            books.test('https://example.com/books'), books.test('https://example.com/books/7'),
            books.exec('https://example.com/books/7').pathname.groups.id, books.test('https://example.com/books/7/8'),
            relative.pathname, relative.test('https://site.dev/app/docs/a/b'), relative.test('https://site.dev/docs/a'),
            new URLPattern({ pathname: '/a/*' }, { ignoreCase: true }).test({ pathname: '/A/b' }),
            (() => { try { URLPattern({}); return 'called' } catch (e) { return e.name } })(),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "users",
            "abc",
            "K1",
            "groups",
            "42",
            "false",
            "false",
            "true",
            "*",
            "true",
            "true",
            "7",
            "false",
            "/app/docs/*",
            "true",
            "false",
            "true",
            "TypeError",
        ]
    );
}
