//! 每个样本独占一个进程，解析阶段保留所有模块的 AST，不含 I/O 和销毁。
mod github;
mod memory;

use std::hint::black_box;
use std::path::Path;
use std::time::Instant;

use boa_engine::ast::scope::Scope;
use boa_engine::interner::Interner;
use boa_engine::parser::{FRONT_COMPILES, FRONT_LAZY, FRONT_PREPARSE, Parser};
use boa_engine::{Script, Source};
use oxc_allocator::Allocator;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use serde_json::{Value, json};

type Outcome = Result<Value, String>;

fn oxc(sources: &[String], modules: bool) -> Outcome {
    let source_type = if modules {
        SourceType::mjs()
    } else {
        SourceType::script()
    };
    let baseline = memory::start();
    let start = Instant::now();
    let arenas: Vec<_> = sources.iter().map(|_| Allocator::default()).collect();
    let mut outputs = Vec::with_capacity(sources.len());
    let mut syntax = 0_u64;
    for (index, (source, arena)) in sources.iter().zip(&arenas).enumerate() {
        let timer = Instant::now();
        let parsed = oxc_parser::Parser::new(arena, source, source_type).parse();
        syntax += timer.elapsed().as_nanos() as u64;
        if parsed.panicked || !parsed.diagnostics.is_empty() {
            return Err(format!(
                "Oxc parser #{index} {:?}",
                parsed.diagnostics.first()
            ));
        }
        let program = parsed.program;
        let checked = SemanticBuilder::new_compiler().build(&program);
        if let Some(error) = checked.diagnostics.first() {
            return Err(format!("Oxc semantic #{index} {error}"));
        }
        let scoping = checked.semantic.into_scoping();
        outputs.push((program, scoping));
    }
    let us = start.elapsed().as_micros();
    let usage = baseline.finish();
    black_box(&outputs);
    Ok(json!({"ok":true,"us":us,"syntax_us":syntax / 1000,"memory":usage}))
}

fn boa(sources: &[String], modules: bool, lazy: bool) -> Outcome {
    let baseline = memory::start();
    let start = Instant::now();
    let global = Scope::new_global();
    let mut interner = Interner::default();
    let mut parsed_modules = Vec::new();
    let mut scripts = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let mut parser = Parser::new(Source::from_bytes(source));
        parser.set_identifier(index as u32 + 1);
        parser.set_lazy_preparse(lazy);
        // 两个入口内部均调用 analyze_scope。不要额外生成一份 UTF-16 源码。
        let error = |error| format!("Boa #{index} {error}");
        if modules {
            parsed_modules.push(parser.parse_module(&global, &mut interner).map_err(error)?);
        } else {
            scripts.push(parser.parse_script(&global, &mut interner).map_err(error)?);
        }
    }
    let us = start.elapsed().as_micros();
    let usage = baseline.finish();
    black_box((&parsed_modules, &scripts, &interner));
    Ok(json!({"ok":true,"us":us,"memory":usage}))
}

fn framework(dir: &Path, name: &str, preparse: bool, lazy: bool) -> Outcome {
    let data = std::fs::read_to_string(dir.join("manifest.json")).map_err(|e| e.to_string())?;
    let manifest: Value = serde_json::from_str(&data).map_err(|e| e.to_string())?;
    let row = manifest["scripts"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == name))
        .ok_or("没有此框架")?;
    let source =
        std::fs::read_to_string(dir.join(format!("{name}.js"))).map_err(|e| e.to_string())?;
    let mut rt = verve::Runtime::new_web();
    rt.set_permissions(verve::Permissions::none());
    let _document = verve_dom::install(&mut rt, verve_dom::Options::default())?;
    rt.set_local_modules(false);
    rt.set_lazy_compile(lazy);
    FRONT_PREPARSE.set(preparse);
    let ctx = rt.context();
    ctx.jit_options_mut().threshold = 192;
    let jit_before = ctx.jit_stats().compiled;
    reset_counts();
    let baseline = memory::start();
    let start = Instant::now();
    let script = Script::parse(Source::from_bytes(&source), None, ctx)
        .map_err(|e| verve::describe(ctx, &e))?;
    let parsed = start.elapsed();
    let (bodies, bytes) = FRONT_LAZY.get();
    script
        .codeblock(ctx)
        .map_err(|e| verve::describe(ctx, &e))?;
    let compiled = start.elapsed();
    let before = FRONT_COMPILES.get();
    let result = script.evaluate(ctx).map_err(|e| verve::describe(ctx, &e))?;
    let total = start.elapsed();
    let usage = baseline.finish();
    black_box(&result);
    let jit = ctx.jit_stats().compiled - jit_before;
    let deferred = FRONT_COMPILES.get() - before;
    let (all_bodies, all_bytes) = FRONT_LAZY.get();
    // 版本检查独立于首执行，不能把探针脚本计入样本。
    let probe = row["probe"].as_str().ok_or("缺少版本探针")?;
    let value = ctx
        .eval(Source::from_bytes(probe))
        .map_err(|e| verve::describe(ctx, &e))?
        .as_string()
        .ok_or("版本检查没有返回字符串")?
        .to_std_string_escaped();
    FRONT_LAZY.set((all_bodies, all_bytes));
    FRONT_COMPILES.set(before + deferred);
    Ok(json!({
        "ok":row["expected"]==value, "version":value, "memory":usage, "jit":jit,
        "parse_us":parsed.as_micros(), "compile_us":(compiled-parsed).as_micros(),
        "eval_us":(total-compiled).as_micros(), "us":total.as_micros(),
        "initial_bodies":bodies, "initial_bytes":bytes, "eval_deferred":deferred
    }))
}

fn reset_counts() {
    FRONT_LAZY.set((0, 0));
    FRONT_COMPILES.set(0);
}

fn sample() -> Outcome {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [mode, case, paths @ ..] = args.as_slice() else {
        return Err("需要模式、样本和输入".into());
    };
    if paths.is_empty() {
        return Err("空输入".into());
    }
    let lazy = mode.starts_with("lazy");
    reset_counts();
    let mut output = match mode.as_str() {
        "oxc" | "lazy" | "full" => {
            let sources = paths
                .iter()
                .map(std::fs::read_to_string)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            let modules = case.starts_with("github");
            if mode == "oxc" {
                oxc(&sources, modules)
            } else {
                boa(&sources, modules, lazy)
            }
        }
        "lazy-lazy" | "full-lazy" | "lazy-eager" | "full-eager" => {
            let dir = Path::new(&paths[0]);
            let compile = mode.ends_with("-lazy");
            match case.as_str() {
                "github" => github::execute(dir, lazy, compile),
                "react" | "vue" => framework(dir, case, lazy, compile),
                _ => return Err("未知执行样本".into()),
            }
        }
        _ => return Err("未知模式".into()),
    }?;
    let (count, bytes) = FRONT_LAZY.get();
    output["lazy_bodies"] = count.into();
    output["lazy_bytes"] = bytes.into();
    output["lazy_compiles"] = FRONT_COMPILES.get().into();
    Ok(output)
}

fn main() -> Result<(), String> {
    let data = std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(sample)
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "样本线程异常")??;
    println!("{data}");
    Ok(())
}
