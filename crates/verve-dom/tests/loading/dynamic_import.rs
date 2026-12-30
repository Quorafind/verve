//! Integration tests for asynchronous dynamic `import(expr)` module loading and
//! `<link rel="modulepreload">` graph warming.
#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::common::{Page, on_page};
use url::Url;
use verve_dom::{CorsMode, LoadError, LoadRequest, LoadResult, Loader, Options};

type FetchCounts = Rc<RefCell<HashMap<String, usize>>>;
type PendingFetch = (LoadRequest, Box<dyn FnOnce(LoadResult)>);
type PendingQueue = Rc<RefCell<Vec<PendingFetch>>>;

struct AsyncLoader {
    files: HashMap<String, Vec<u8>>,
    redirects: HashMap<String, String>,
    counts: FetchCounts,
    queue: PendingQueue,
}

impl AsyncLoader {
    fn new(
        files: &[(&str, &str)],
        redirects: &[(&str, &str)],
    ) -> (Self, FetchCounts, PendingQueue) {
        let counts = Rc::new(RefCell::new(HashMap::new()));
        let queue = Rc::new(RefCell::new(Vec::new()));
        (
            Self {
                files: files
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
                    .collect(),
                redirects: redirects
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
                counts: Rc::clone(&counts),
                queue: Rc::clone(&queue),
            },
            counts,
            queue,
        )
    }

    fn answer(&self, request: LoadRequest) -> LoadResult {
        let path = request.url.path().trim_start_matches('/').to_owned();
        *self.counts.borrow_mut().entry(path.clone()).or_default() += 1;
        let (final_path, final_url) = match self.redirects.get(&path) {
            Some(target) => (
                target.clone(),
                Url::parse(&format!("app://site/{target}")).unwrap(),
            ),
            None => (path, request.url.clone()),
        };
        let mime = if final_path.ends_with(".html") {
            "text/html"
        } else {
            "text/javascript"
        };
        match self.files.get(&final_path) {
            Some(body) => LoadResult {
                status: 200,
                url: final_url,
                mime: Some(mime.to_owned()),
                headers: Vec::new(),
                body: Ok(body.clone()),
            },
            None => LoadResult {
                status: 404,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: Err(LoadError {
                    code: -6,
                    description: "ERR_FILE_NOT_FOUND".into(),
                }),
            },
        }
    }
}

impl Loader for AsyncLoader {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        self.queue.borrow_mut().push((request, done));
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "app"
    }
}

struct SharedLoader(Rc<AsyncLoader>);

impl Loader for SharedLoader {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        self.0.fetch(request, done);
    }

    fn handles(&self, scheme: &str) -> bool {
        self.0.handles(scheme)
    }
}

fn make_page(
    files: &[(&str, &str)],
    redirects: &[(&str, &str)],
) -> (Page, Rc<AsyncLoader>, FetchCounts, PendingQueue) {
    let (loader, counts, queue) = AsyncLoader::new(files, redirects);
    let loader = Rc::new(loader);
    let mut page = Page::new(Options {
        loader: Some(Box::new(SharedLoader(Rc::clone(&loader)))),
        ..Options::default()
    });
    page.runtime.set_web_modules(true);
    (page, loader, counts, queue)
}

fn drain_all(page: &mut Page, loader: &AsyncLoader, queue: &RefCell<Vec<PendingFetch>>) {
    for _ in 0..100 {
        page.document.pump_loads(&mut page.runtime);
        page.settle();
        let pending = std::mem::take(&mut *queue.borrow_mut());
        if pending.is_empty() {
            if !page.document.pump_loads(&mut page.runtime) {
                break;
            }
            continue;
        }
        for (req, done) in pending {
            done(loader.answer(req));
        }
    }
    page.document.pump_loads(&mut page.runtime);
    page.settle();
}

#[test]
fn nested_template_before_static_imports_waits_for_both_modulepreloads() {
    on_page(|| {
        let html = r#"<!doctype html>
            <script>
              window.log = [];
              window.addEventListener('error', () => window.log.push('error'), true);
            </script>
            <link rel="modulepreload" href="/a.js">
            <link rel="modulepreload" href="/b.js">
            <script type="module" src="/main.js"
                    onload="window.log.push('loaded')"
                    onerror="window.log.push('failed')"></script>"#;
        let files = [
            ("a.js", "window.log.push('a'); export const n = 1;"),
            ("b.js", "window.log.push('b'); export const n = 2;"),
            (
                "main.js",
                r#"const path = x => `/${String(`${x}/${x}`)}/a/b`;
                   import * as a from "./a.js";
                   import * as b from "./b.js";
                   window.log.push(path(a.n + b.n));"#,
            ),
        ];
        let (mut page, loader, counts, queue) = make_page(&files, &[]);
        page.document
            .load_html(&mut page.runtime, "app://site/index.html", html);
        page.document.pump_loads(&mut page.runtime);
        page.settle();
        assert_eq!(queue.borrow().len(), 3);

        // 入口先到，预加载按声明的逆序返回。每次放行一项，让加载器有机会执行脚本。
        for path in ["/main.js", "/b.js", "/a.js"] {
            assert_eq!(page.eval("window.log.join(',')"), "", "before {path}");
            let (req, done) = {
                let mut pending = queue.borrow_mut();
                let at = pending
                    .iter()
                    .position(|(r, _)| r.url.path() == path)
                    .unwrap();
                pending.remove(at)
            };
            done(loader.answer(req));
            page.document.pump_loads(&mut page.runtime);
            page.settle();
        }
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.log.join(',')"), "a,b,/3/3/a/b,loaded");
        for path in ["main.js", "a.js", "b.js"] {
            assert_eq!(counts.borrow().get(path).copied(), Some(1), "{path}");
        }
    });
}

#[test]
fn import_meta_resolve_maps_an_unfetched_url_and_only_import_requests_it() {
    on_page(|| {
        let html = r#"<!doctype html>
            <script type="importmap">
              {"imports":{"./bundles/entry.js":"./assets/entry-v2.js"}}
            </script>
            <script type="module" src="./bundles/start.js"></script>"#;
        let files = [
            (
                "bundles/start.js",
                r#"const name = new URL('entry.js', import.meta.url).href;
                   window.entry = import.meta.resolve(name);
                   window.run = () => import(window.entry).then(m => window.answer = m.default);"#,
            ),
            ("assets/entry-v2.js", "export default 42;"),
        ];
        let (mut page, loader, counts, queue) = make_page(&files, &[]);
        page.document
            .load_html(&mut page.runtime, "app://site/index.html", html);
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.entry"), "app://site/assets/entry-v2.js");
        assert_eq!(counts.borrow().len(), 1);
        assert_eq!(counts.borrow()["bundles/start.js"], 1);

        page.eval("window.run(); void 0");
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.answer"), "42");
        assert_eq!(counts.borrow()["assets/entry-v2.js"], 1);
    });
}

#[test]
fn literal_dynamic_import_fetches_only_when_called_and_shares_the_request() {
    on_page(|| {
        let html = r#"<!doctype html>
            <script>
              window.log = [];
              window.addEventListener("load", () => window.log.push("load"));
            </script>
            <script type="module">
              import { lazy } from './dep.js';
              window.lazy = lazy;
              window.log.push('main');
            </script>"#;
        let files = [
            ("dep.js", "export const lazy = () => import('./lazy.js');"),
            ("lazy.js", "export const value = 42;"),
        ];
        let (mut page, loader, counts, queue) = make_page(&files, &[]);
        page.document
            .load_html(&mut page.runtime, "app://site/index.html", html);
        page.document.pump_loads(&mut page.runtime);
        page.settle();
        assert_eq!(page.eval("window.log.join(',')"), "");
        assert_eq!(queue.borrow().len(), 1);
        let (req, done) = queue.borrow_mut().pop().unwrap();
        assert_eq!(req.url.path(), "/dep.js");
        done(loader.answer(req));

        // 只交付静态依赖，未调用的 import() 不应发起请求或阻塞页面。
        for _ in 0..3 {
            page.document.pump_loads(&mut page.runtime);
            page.settle();
        }
        assert!(
            queue.borrow().is_empty(),
            "unused lazy module was requested"
        );
        assert_eq!(page.eval("window.log.join(',')"), "main,load");

        page.eval("Promise.all([window.lazy(), window.lazy()]).then(([a,b]) => window.log.push(a === b && a.value));");
        page.document.pump_loads(&mut page.runtime);
        assert_eq!(page.eval("window.log.join(',')"), "main,load");
        assert_eq!(queue.borrow().len(), 1);
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.log.join(',')"), "main,load,42");
        assert_eq!(counts.borrow().get("lazy.js").copied(), Some(1));
    });
}

#[test]
fn literal_dynamic_import_preserves_explicit_module_credentials() {
    on_page(|| {
        let html = r#"<!doctype html><script type="module" crossorigin="use-credentials">
            window.result = (await import('./private.js')).value;
        </script>"#;
        let files = [("private.js", "export const value = 'ok';")];
        let (mut page, loader, counts, queue) = make_page(&files, &[]);
        page.document
            .load_html(&mut page.runtime, "app://site/index.html", html);
        page.document.pump_loads(&mut page.runtime);
        assert_eq!(queue.borrow().len(), 1);
        assert_eq!(
            queue.borrow()[0].0.cors,
            CorsMode::Cors { credentials: true }
        );
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.result"), "ok");
        assert_eq!(counts.borrow().get("private.js").copied(), Some(1));
    });
}

#[test]
fn top_level_await_literal_import_starts_after_module_execution_begins() {
    on_page(|| {
        let html = r#"<!doctype html><script type="module">
            window.result = 'waiting';
            window.result = (await import('./chunk.js')).value;
        </script>"#;
        let files = [("chunk.js", "export const value = 'done';")];
        let (mut page, loader, counts, queue) = make_page(&files, &[]);
        page.document
            .load_html(&mut page.runtime, "app://site/index.html", html);
        page.document.pump_loads(&mut page.runtime);
        page.settle();
        assert_eq!(page.eval("window.result"), "waiting");
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.result"), "done");
        assert_eq!(counts.borrow().get("chunk.js").copied(), Some(1));
    });
}

#[test]
fn dynamic_import_expression_fetches_graph_redirects_importmap_cycles_and_errors() {
    on_page(|| {
        let html = r#"<!doctype html>
            <script type="importmap">
            { "imports": { "mapped-chunk": "/assets/mapped.js" } }
            </script>
            <script>
              window.log = [];
              const name = "chunk" + ".js";
              import("./assets/" + name).then(m => {
                window.log.push("classic:" + m.value);
              });
            </script>
            <script type="module">
              const parts = ["go", "redir.js"];
              const m1 = await import("./" + parts.join("/"));
              window.log.push("redir:" + m1.answer);
              const m2 = await import("mapped-" + "chunk");
              window.log.push("mapped:" + m2.tag);
              const cyc = await import("./cycle/" + "a.js");
              window.log.push("cycle:" + cyc.val);
              try {
                await import("./missing/" + "nope.js");
                window.log.push("missing:unexpected");
              } catch (err) {
                window.log.push("missing:" + err.name);
              }
            </script>"#;
        let files = [
            ("index.html", html),
            (
                "assets/chunk.js",
                "import { dep } from './dep.js'; export const value = 'ok-' + dep;",
            ),
            ("assets/dep.js", "export const dep = 42;"),
            (
                "dir/redir.js",
                "import { helper } from './helper.js'; export const answer = helper();",
            ),
            (
                "dir/helper.js",
                "export function helper() { return 'from-dir'; }",
            ),
            ("assets/mapped.js", "export const tag = 'via-map';"),
            (
                "cycle/a.js",
                "import { b } from './b.js'; export const a = 1; export const val = 'a+' + b;",
            ),
            ("cycle/b.js", "import './a.js'; export const b = 2;"),
        ];
        let redirects = [("go/redir.js", "dir/redir.js")];
        let (mut page, loader, _counts, queue) = make_page(&files, &redirects);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain_all(&mut page, &loader, &queue);

        let result = page.eval("window.log.join('|')");
        assert!(result.contains("classic:ok-42"), "got {result}");
        assert!(result.contains("redir:from-dir"), "got {result}");
        assert!(result.contains("mapped:via-map"), "got {result}");
        assert!(result.contains("cycle:a+2"), "got {result}");
        assert!(result.contains("missing:TypeError"), "got {result}");
    });
}

#[test]
fn modulepreload_warms_graph_without_blocking_load_or_duplicating_requests() {
    on_page(|| {
        let html = r#"<!doctype html>
            <head>
              <link rel="modulepreload" href="/assets/lazy.js">
            </head>
            <body>
              <script>
                window.events = [];
                window.addEventListener("load", () => window.events.push("load"));
              </script>
            </body>"#;
        let files = [
            ("index.html", html),
            (
                "assets/lazy.js",
                "import { n } from './sub.js'; export const out = 'warm-' + n;",
            ),
            (
                "assets/sub.js",
                "export const n = 7; export const later = () => import('./unused.js');",
            ),
            ("assets/fresh.js", "export const ok = 'fresh-ok';"),
        ];
        let (mut page, loader, counts, queue) = make_page(&files, &[]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");

        // Answer only index.html first; modulepreload must stay queued without blocking `load`.
        page.document.pump_loads(&mut page.runtime);
        let initial = std::mem::take(&mut *queue.borrow_mut());
        assert_eq!(initial.len(), 1);
        let (doc_req, doc_done) = initial.into_iter().next().unwrap();
        doc_done(loader.answer(doc_req));
        page.document.pump_loads(&mut page.runtime);
        page.settle();
        assert_eq!(
            page.eval("window.events.join(',')"),
            "load",
            "modulepreload must not block window load"
        );
        // The preload fetch for /assets/lazy.js should already have been queued.
        assert_eq!(queue.borrow().len(), 1);

        // Let modulepreload complete (including its static dependency /assets/sub.js).
        drain_all(&mut page, &loader, &queue);
        assert_eq!(counts.borrow().get("assets/lazy.js").copied(), Some(1));
        assert_eq!(counts.borrow().get("assets/sub.js").copied(), Some(1));
        assert!(!counts.borrow().contains_key("assets/unused.js"));

        // Now trigger dynamic import() for the preloaded chunk: must reuse cached graph with 0 extra fetches.
        page.eval("import('/assets/' + 'lazy.js').then(m => { window.res = m.out; });");
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.res"), "warm-7");
        assert_eq!(counts.borrow().get("assets/lazy.js").copied(), Some(1));
        assert_eq!(counts.borrow().get("assets/sub.js").copied(), Some(1));

        // After idle cache eviction, both an already-instantiated module and a brand-new chunk work.
        page.document.release_transient_caches(&mut page.runtime);
        page.eval("import('/assets/' + 'sub.js').then(m => { window.res2 = m.n; });");
        page.eval("import('/assets/' + 'fresh.js').then(m => { window.res3 = m.ok; });");
        drain_all(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.res2"), "7");
        assert_eq!(page.eval("window.res3"), "fresh-ok");
    });
}

#[test]
fn inline_module_waits_for_async_static_import_before_running() {
    on_page(|| {
        let html = r#"<!doctype html>
            <body>
              <script>window.log = [];</script>
              <script type="module">
                import { value } from './dep.js';
                window.log.push('inline:' + value);
              </script>
              <script type="module" async>
                import { value } from './async-dep.js';
                window.log.push('async:' + value);
              </script>
            </body>"#;
        let files = [
            ("index.html", html),
            ("dep.js", "export const value = 'sync-dep';"),
            ("async-dep.js", "export const value = 'async-dep';"),
        ];
        let (mut page, loader, _counts, queue) = make_page(&files, &[]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");

        // Deliver only index.html first; neither inline module may run before its static import resolves.
        page.document.pump_loads(&mut page.runtime);
        let initial = std::mem::take(&mut *queue.borrow_mut());
        assert_eq!(initial.len(), 1);
        let (doc_req, doc_done) = initial.into_iter().next().unwrap();
        doc_done(loader.answer(doc_req));

        // Pump several turns while dependency requests stay in flight: must not race or throw.
        for _ in 0..3 {
            page.document.pump_loads(&mut page.runtime);
            page.settle();
        }
        assert_eq!(page.eval("window.log.join(',')"), "");
        assert_eq!(
            queue.borrow().len(),
            2,
            "both inline module static dependencies should be in flight"
        );

        // Now deliver both dependencies and verify both inline modules execute cleanly.
        drain_all(&mut page, &loader, &queue);
        let log = page.eval("window.log.join('|')");
        assert!(log.contains("inline:sync-dep"), "got {log}");
        assert!(log.contains("async:async-dep"), "got {log}");
    });
}
