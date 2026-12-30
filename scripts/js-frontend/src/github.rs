//! 冻结模块图首次导入。文档保留内嵌 JSON，移除会自动发起请求或执行的标签。
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

use boa_engine::module::FRONT_GRAPH;
use boa_engine::{JsError, builtins::promise::PromiseState};
use serde_json::{Value, json};
use url::Url;
use verve::{ImportMap, Level, Permissions, Runtime, timing};

thread_local! {
    static COMPILES: RefCell<Vec<(String, u64, &'static str)>> = const { RefCell::new(Vec::new()) };
}

fn record(run: &timing::ScriptRun<'_>) {
    if run.kind == "module" {
        COMPILES.with_borrow_mut(|rows| rows.push((run.url.to_owned(), run.compile_us, run.cache)));
    }
}

fn field<'a>(row: &'a Value, name: &str) -> Result<&'a str, String> {
    row[name]
        .as_str()
        .ok_or_else(|| format!("清单缺少字符串字段 {name}"))
}

pub(crate) fn execute(dir: &Path, preparse: bool, lazy_compile: bool) -> Result<Value, String> {
    let read =
        |path: &str| std::fs::read_to_string(dir.join(path)).map_err(|e| format!("{path}: {e}"));
    let manifest: Value =
        serde_json::from_str(&read("manifest.json")?).map_err(|e| e.to_string())?;
    let base = Url::parse(field(&manifest, "url")?).map_err(|e| e.to_string())?;
    let map = ImportMap::parse(&json!({"imports": manifest["imports"]}).to_string(), &base)?;
    let mut sources = HashMap::new();
    let mut expected = HashSet::new();
    for row in manifest["scripts"].as_array().ok_or("清单缺少 scripts")? {
        if row["kind"] != "module" {
            continue;
        }
        let url = field(row, "url")?;
        let path = field(row, "path")?;
        if Path::new(path).file_name().and_then(|s| s.to_str()) != Some(path) {
            return Err(format!("模块路径必须是样本目录中的文件名：{path}"));
        }
        if sources
            .insert(url.to_owned(), Rc::<str>::from(read(path)?))
            .is_some()
        {
            return Err(format!("重复的模块地址：{url}"));
        }
        if row["reachable"] == true {
            expected.insert(url);
        }
    }
    let entries = manifest["entries"]
        .as_array()
        .ok_or("清单缺少 entries")?
        .iter()
        .map(|e| field(e, "url"))
        .collect::<Result<Vec<_>, _>>()?;
    if entries.len() != 5
        || entries.iter().collect::<HashSet<_>>().len() != 5
        || entries.iter().any(|url| !expected.contains(url))
    {
        return Err("需要五个不同的可达模块入口".into());
    }

    let mut rt = Runtime::new_web();
    rt.set_permissions(Permissions::none());
    rt.context().jit_options_mut().threshold = 192;
    rt.set_web_modules(true);
    let doc = verve_dom::install(
        &mut rt,
        verve_dom::Options {
            url: base.to_string(),
            ..Default::default()
        },
    )?;
    doc.load_html(&mut rt, base.as_str(), &read("document.html.txt")?);
    // load_html 会注册页面加载器，必须在它之后切换到只读内存源。
    rt.set_local_modules(false);
    rt.set_import_map(Some(map));
    rt.set_dynamic_module_fetcher(None);
    rt.set_module_source(Some(Rc::new(move |url| sources.get(url.as_str()).cloned())));
    timing::enable(record);
    COMPILES.with_borrow_mut(Vec::clear);
    let mut rows = Vec::new();
    let mut loaded = HashSet::new();
    let (mut fulfilled, mut import_us, mut compile_us) = (0, 0u64, 0u64);
    let mut cache_off = true;
    rt.set_lazy_compile(lazy_compile);
    boa_engine::parser::FRONT_PREPARSE.set(preparse);
    let jit_before = rt.jit_stats().compiled;
    crate::reset_counts();
    FRONT_GRAPH.set([0; 5]);
    let baseline = crate::memory::start();
    for url in entries {
        // 入口共享本轮的模块缓存。墙钟包含新依赖的解析、链接、求值和微任务。
        let start = Instant::now();
        let result = rt.import_module(url, None);
        let elapsed = start.elapsed().as_micros() as u64;
        let modules = COMPILES.take();
        let compile = modules.iter().map(|(_, us, _)| *us).sum::<u64>();
        cache_off &= modules.iter().all(|(_, _, cache)| *cache == "off");
        import_us += elapsed;
        compile_us += compile;
        let count = modules.len();
        loaded.extend(modules.into_iter().map(|(name, _, _)| name));
        let error = match result {
            Err(message) => Some(message),
            Ok(promise) => match promise.state() {
                PromiseState::Fulfilled(_) => {
                    fulfilled += 1;
                    None
                }
                PromiseState::Pending => Some("微任务检查点后仍未完成".into()),
                PromiseState::Rejected(reason) => {
                    Some(verve::describe(rt.context(), &JsError::from_opaque(reason)))
                }
            },
        };
        rows.push(json!({
            "url": url, "error": error, "import_us": elapsed,
            "module_load_us": compile, "module_count": count,
        }));
    }
    let usage = baseline.finish();
    let [link, eval, links, evals, deferred] = FRONT_GRAPH.get();
    let mut missing: Vec<_> = expected
        .iter()
        .copied()
        .filter(|url| !loaded.contains(*url))
        .collect();
    missing.sort_unstable();
    let mut extra: Vec<_> = loaded
        .iter()
        .filter(|url| !expected.contains(url.as_str()))
        .collect();
    extra.sort_unstable();
    let errors: Vec<_> = rt
        .take_console()
        .into_iter()
        .filter(|line| line.level == Level::Error)
        .map(|line| line.text)
        .collect();
    Ok(json!({
        "ok": fulfilled == 5 && missing.is_empty() && extra.is_empty() && errors.is_empty() && cache_off && links == 5 && evals == 5,
        "entries": rows, "fulfilled": fulfilled, "console_errors": errors,
        "module_count": loaded.len(), "expected_modules": expected.len(),
        "missing_modules": missing, "extra_modules": extra,
        "module_load_us": compile_us, "us": import_us, "memory":usage, "jit":rt.jit_stats().compiled - jit_before,
        "link_us":link/1000, "eval_us":eval/1000, "link_calls":links, "eval_calls":evals, "cache_off":cache_off,
        "eval_deferred":deferred,
    }))
}
