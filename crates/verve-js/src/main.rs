//! 从文件或命令行运行一个脚本。标准输出只写结果，计时和诊断走标准错误。

use std::error::Error;
use std::ffi::OsStr;
use std::io::Read;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use verve_js::{Limits, MAX_SOURCE_BYTES, Program, Value};

const USAGE: &str = "用法 verve-js [-p 源码 | [--measure] 文件.js]";

fn read_script(path: &OsStr) -> Result<String, Box<dyn Error>> {
    let mut source = String::new();
    std::fs::File::open(path)?
        .take((MAX_SOURCE_BYTES + 1) as u64)
        .read_to_string(&mut source)?;
    Ok(source)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (source, measure) = match args.as_slice() {
        [flag, code] if flag == "-p" => (code.to_str().ok_or("需要 UTF-8 源码")?.to_owned(), false),
        [flag, path] if flag == "--measure" => (read_script(path)?, true),
        [flag] if flag == "--help" => {
            println!("{USAGE}");
            return Ok(());
        }
        [path] if !path.to_string_lossy().starts_with('-') => (read_script(path)?, false),
        _ => return Err(USAGE.into()),
    };
    let start = Instant::now();
    let program = Program::compile(&source)?;
    let compile = start.elapsed();
    let start = Instant::now();
    let value = program.run(Limits::default())?;
    let first = start.elapsed();
    if measure {
        let mut samples = [Duration::ZERO; 9];
        for sample in &mut samples {
            let start = Instant::now();
            let repeated = program.run(Limits::default())?;
            *sample = start.elapsed();
            if !same_value(value, repeated) {
                return Err("复用字节码时结果不一致".into());
            }
        }
        samples.sort_unstable();
        eprintln!(
            "compile_us={} first_us={} reuse_median_us={} runs={}",
            compile.as_micros(),
            first.as_micros(),
            samples[samples.len() / 2].as_micros(),
            samples.len()
        );
    }
    match value {
        Value::Null => println!("null"),
        Value::Undefined => println!("undefined"),
        Value::Boolean(b) => println!("{b}"),
        Value::Number(f64::INFINITY) => println!("Infinity"),
        Value::Number(f64::NEG_INFINITY) => println!("-Infinity"),
        Value::Number(n) => println!("{n}"),
    }
    Ok(())
}

fn same_value(a: Value, b: Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            a.to_bits() == b.to_bits() || a.is_nan() && b.is_nan()
        }
        _ => a == b,
    }
}
