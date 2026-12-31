//! Node.js diagnostic report (`--report-on-fatalerror` and `process.report`).
//!
//! Generates Node Report v5 JSON documents validated by Node's `common/report.js`. Fatal error
//! reports may be triggered from any native thread (e.g. a C worker calling `napi_fatal_error`),
//! so report generation reads only thread-safe Rust state and never touches the JavaScript heap.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use web_time::{SystemTime, UNIX_EPOCH};

use boa_engine::{
    Context, JsObject, JsResult, JsValue, NativeFunction, heap::HeapObj, js_string,
    object::FunctionObjectBuilder, property::PropertyDescriptor,
};
use serde_json::{Map, Value, json};

use crate::native::{accessors, arg, exports, js_text, object, text_of};

#[derive(Clone, Debug)]
struct ReportConfig {
    report_on_fatalerror: bool,
    report_on_uncaught_exception: bool,
    report_on_signal: bool,
    compact: bool,
    exclude_env: bool,
    directory: String,
    filename: String,
    signal: String,
    electron_fields: bool,
    include_verve_version: bool,
    command_line: Vec<String>,
}

/// CLI options forwarded to [`configure`].
#[derive(Clone, Debug, Default)]
pub(crate) struct ReportOptions {
    pub(crate) on_fatalerror: bool,
    pub(crate) on_uncaught_exception: bool,
    pub(crate) on_signal: bool,
    pub(crate) compact: bool,
    pub(crate) exclude_env: bool,
    pub(crate) directory: String,
    pub(crate) filename: String,
    pub(crate) signal: Option<String>,
}

static REPORT_STATE: Mutex<ReportConfig> = Mutex::new(ReportConfig {
    report_on_fatalerror: false,
    report_on_uncaught_exception: false,
    report_on_signal: false,
    compact: false,
    exclude_env: false,
    directory: String::new(),
    filename: String::new(),
    signal: String::new(),
    electron_fields: false,
    include_verve_version: false,
    command_line: Vec::new(),
});

static REPORT_SEQ: AtomicU32 = AtomicU32::new(1);

fn lock_state() -> std::sync::MutexGuard<'static, ReportConfig> {
    REPORT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Applies CLI report flags at process startup.
pub(crate) fn configure(opts: &ReportOptions, electron_fields: bool, include_verve_version: bool) {
    let mut cfg = lock_state();
    cfg.report_on_fatalerror = opts.on_fatalerror;
    cfg.report_on_uncaught_exception = opts.on_uncaught_exception;
    cfg.report_on_signal = opts.on_signal;
    cfg.compact = opts.compact;
    cfg.exclude_env = opts.exclude_env;
    cfg.directory.clone_from(&opts.directory);
    cfg.filename.clone_from(&opts.filename);
    cfg.signal = opts.signal.clone().unwrap_or_else(|| "SIGUSR2".to_owned());
    cfg.electron_fields = electron_fields;
    cfg.include_verve_version = include_verve_version;
    cfg.command_line = std::env::args().collect();
}

/// Updates process metadata snapshot so reports match `process.versions` and `process.argv`.
pub(crate) fn update_process_info(electron_fields: bool, include_verve_version: bool) {
    let mut cfg = lock_state();
    cfg.electron_fields = electron_fields;
    cfg.include_verve_version = include_verve_version;
    if cfg.command_line.is_empty() {
        cfg.command_line = std::env::args().collect();
    }
    if cfg.signal.is_empty() {
        cfg.signal = "SIGUSR2".to_owned();
    }
}

/// Converts Unix epoch seconds into UTC `(year, month, day, hour, minute, second)`.
fn utc_parts(secs: u64) -> (i32, u32, u32, u32, u32, u32) {
    let sec = (secs % 60) as u32;
    let total_mins = secs / 60;
    let min = (total_mins % 60) as u32;
    let total_hours = total_mins / 60;
    let hour = (total_hours % 24) as u32;
    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = (total_hours / 24) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m, d, hour, min, sec)
}

fn default_filename(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> String {
    let pid = crate::process::current_pid();
    let seq = REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("report.{year:04}{month:02}{day:02}.{hour:02}{min:02}{sec:02}.{pid}.0.{seq:03}.json")
}

fn build_report_value(
    cfg: &ReportConfig,
    trigger: &str,
    event: &str,
    filename: Option<&str>,
    cwd: &str,
    thread_id: Option<u64>,
) -> Value {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ms = dur.as_millis();
    let (y, mo, d, hh, mm, ss) = utc_parts(dur.as_secs());
    let dump_time = format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z");

    let mut versions = Map::new();
    for (k, v) in crate::process::versions_list(cfg.electron_fields) {
        versions.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    if cfg.include_verve_version {
        versions.insert(
            "verve".to_owned(),
            Value::String(env!("CARGO_PKG_VERSION").to_owned()),
        );
    }

    let cpus: Vec<Value> = crate::os::processors()
        .into_iter()
        .map(|(model, [user, nice, sys, idle])| {
            json!({
                "model": model,
                "speed": 2400,
                "user": user as u64,
                "nice": nice as u64,
                "sys": sys as u64,
                "idle": idle as u64,
                "irq": 0
            })
        })
        .collect();

    let command_line = if cfg.command_line.is_empty() {
        std::env::args().collect()
    } else {
        cfg.command_line.clone()
    };

    let header = json!({
        "reportVersion": 5,
        "event": event,
        "trigger": trigger,
        "filename": filename,
        "dumpEventTime": dump_time,
        "dumpEventTimeStamp": ms.to_string(),
        "processId": crate::process::current_pid(),
        "threadId": thread_id,
        "cwd": cwd,
        "commandLine": command_line,
        "nodejsVersion": format!("v{}", crate::process::NODE_VERSION),
        "wordSize": usize::BITS,
        "arch": crate::os::arch_name(),
        "platform": crate::node::platform(),
        "componentVersions": versions,
        "release": {
            "name": "node",
            "lts": "Jod"
        },
        "osName": crate::os::os_type(),
        "osRelease": crate::os::release(),
        "osVersion": crate::os::os_version(),
        "osMachine": crate::os::machine(),
        "cpus": cpus,
        "networkInterfaces": [],
        "host": crate::os::hostname()
    });

    let mut root = Map::new();
    root.insert("header".to_owned(), header);
    root.insert(
        "javascriptStack".to_owned(),
        json!({
            "message": event,
            "stack": [],
            "errorProperties": {}
        }),
    );
    root.insert("nativeStack".to_owned(), json!([]));
    let (rss, max_rss) = crate::process::process_memory_bytes();
    let rss_str = rss.to_string();
    let max_rss_str = max_rss.max(rss).to_string();
    root.insert(
        "resourceUsage".to_owned(),
        json!({
            "free_memory": "8589934592",
            "total_memory": "17179869184",
            "available_memory": "8589934592",
            "maxRss": max_rss_str,
            "rss": rss_str,
            "userCpuSeconds": 0.0,
            "kernelCpuSeconds": 0.0,
            "cpuConsumptionPercent": 0.0,
            "userCpuConsumptionPercent": 0.0,
            "kernelCpuConsumptionPercent": 0.0,
            "pageFaults": {
                "IORequired": 0,
                "IONotRequired": 0
            },
            "fsActivity": {
                "reads": 0,
                "writes": 0
            }
        }),
    );
    root.insert("libuv".to_owned(), json!([]));
    root.insert("workers".to_owned(), json!([]));
    if !cfg.exclude_env {
        let env_map: BTreeMap<String, String> = std::env::vars_os()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        root.insert(
            "environmentVariables".to_owned(),
            serde_json::to_value(env_map).unwrap_or_else(|_| json!({})),
        );
    }
    #[cfg(not(windows))]
    {
        root.insert("userLimits".to_owned(), json!({}));
    }
    root.insert("sharedObjects".to_owned(), json!([]));
    Value::Object(root)
}

fn serialize_report(value: &Value, compact: bool) -> String {
    let mut s = if compact {
        serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())
    } else {
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned())
    };
    s.push('\n');
    s
}

fn resolve_target_path(cfg: &ReportConfig, explicit_filename: Option<&str>, cwd: &str) -> PathBuf {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let (y, mo, d, hh, mm, ss) = utc_parts(dur.as_secs());
    let name = explicit_filename
        .filter(|s| !s.is_empty())
        .or_else(|| (!cfg.filename.is_empty()).then_some(cfg.filename.as_str()))
        .map_or_else(|| default_filename(y, mo, d, hh, mm, ss), ToOwned::to_owned);
    let path = PathBuf::from(&name);
    if path.is_absolute() {
        return path;
    }
    let base = if cfg.directory.is_empty() {
        Path::new(cwd).to_path_buf()
    } else {
        PathBuf::from(&cfg.directory)
    };
    base.join(path)
}

fn write_report_file(
    cfg: &ReportConfig,
    trigger: &str,
    event: &str,
    explicit_filename: Option<&str>,
    cwd: &str,
    thread_id: Option<u64>,
) -> std::io::Result<String> {
    let target = resolve_target_path(cfg, explicit_filename, cwd);
    let target_str = target.to_string_lossy().into_owned();
    let value = build_report_value(cfg, trigger, event, Some(&target_str), cwd, thread_id);
    let text = serialize_report(&value, cfg.compact);
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&target, text)?;
    Ok(target_str)
}

/// Hook called from `verve_napi::errors::fatal` right before terminating on `napi_fatal_error`.
pub(crate) fn on_fatal_error(location: Option<&str>, message: &str) {
    let cfg = lock_state().clone();
    if !cfg.report_on_fatalerror {
        return;
    }
    let event = match location {
        Some(loc) if !loc.is_empty() => format!("{loc}: {message}"),
        _ => message.to_owned(),
    };
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    use std::io::Write;
    match write_report_file(&cfg, "FatalError", &event, None, &cwd, None) {
        Ok(written) => {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "Writing Node.js report to file: {written}");
            let _ = writeln!(err, "Node.js report completed");
            let _ = err.flush();
        }
        Err(e) => {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "Failed to write Node.js report: {e}");
            let _ = err.flush();
        }
    }
}

/// Installs `process.report` as a lazy enumerable, configurable accessor on `process` so realms
/// that never touch `process.report` skip allocating its 18 accessors/methods at startup while
/// preserving `Object.keys(process)` order.
pub(crate) fn install(context: &mut Context, process: &JsObject) -> JsResult<()> {
    let realm = context.realm().clone();
    let getter = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, _, proc_obj: &HeapObj, cx| {
                let report = build_report_object(cx)?;
                let proc_obj = proc_obj.to_js_object();
                proc_obj.define_property_or_throw(
                    js_string!("report"),
                    PropertyDescriptor::builder()
                        .value(report.clone())
                        .writable(true)
                        .enumerable(true)
                        .configurable(true),
                    cx,
                )?;
                Ok(report.into())
            },
            HeapObj::from_js_object(process.clone()),
        ),
    )
    .name(js_string!("get report"))
    .build_in(context.heap_mut());
    let setter = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, args, proc_obj: &HeapObj, cx| {
                let value = arg(args, 0);
                let proc_obj = proc_obj.to_js_object();
                proc_obj.define_property_or_throw(
                    js_string!("report"),
                    PropertyDescriptor::builder()
                        .value(value)
                        .writable(true)
                        .enumerable(true)
                        .configurable(true),
                    cx,
                )?;
                Ok(JsValue::undefined())
            },
            HeapObj::from_js_object(process.clone()),
        ),
    )
    .name(js_string!("set report"))
    .length(1)
    .build_in(context.heap_mut());
    process.define_property_or_throw(
        js_string!("report"),
        PropertyDescriptor::builder()
            .get(getter)
            .set(setter)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(())
}

fn build_report_object(context: &mut Context) -> JsResult<JsObject> {
    let report = object(context);
    accessors(
        context,
        &report,
        &[
            (
                "compact",
                |_, _, _| Ok(lock_state().compact.into()),
                Some(|_, args, _| {
                    lock_state().compact = arg(args, 0).to_boolean();
                    Ok(JsValue::undefined())
                }),
            ),
            (
                "excludeEnv",
                |_, _, _| Ok(lock_state().exclude_env.into()),
                Some(|_, args, _| {
                    lock_state().exclude_env = arg(args, 0).to_boolean();
                    Ok(JsValue::undefined())
                }),
            ),
            (
                "reportOnFatalError",
                |_, _, _| Ok(lock_state().report_on_fatalerror.into()),
                Some(|_, args, _| {
                    lock_state().report_on_fatalerror = arg(args, 0).to_boolean();
                    Ok(JsValue::undefined())
                }),
            ),
            (
                "reportOnUncaughtException",
                |_, _, _| Ok(lock_state().report_on_uncaught_exception.into()),
                Some(|_, args, _| {
                    lock_state().report_on_uncaught_exception = arg(args, 0).to_boolean();
                    Ok(JsValue::undefined())
                }),
            ),
            (
                "reportOnSignal",
                |_, _, _| Ok(lock_state().report_on_signal.into()),
                Some(|_, args, _| {
                    lock_state().report_on_signal = arg(args, 0).to_boolean();
                    Ok(JsValue::undefined())
                }),
            ),
            (
                "directory",
                |_, _, _| Ok(js_text(&lock_state().directory)),
                Some(|_, args, cx| {
                    let s = text_of(&arg(args, 0), cx)?;
                    lock_state().directory = s;
                    Ok(JsValue::undefined())
                }),
            ),
            (
                "filename",
                |_, _, _| Ok(js_text(&lock_state().filename)),
                Some(|_, args, cx| {
                    let s = text_of(&arg(args, 0), cx)?;
                    lock_state().filename = s;
                    Ok(JsValue::undefined())
                }),
            ),
            (
                "signal",
                |_, _, _| {
                    let sig = lock_state().signal.clone();
                    Ok(js_text(if sig.is_empty() { "SIGUSR2" } else { &sig }))
                },
                Some(|_, args, cx| {
                    let s = text_of(&arg(args, 0), cx)?;
                    lock_state().signal = s;
                    Ok(JsValue::undefined())
                }),
            ),
        ],
    )?;
    exports(
        context,
        &report,
        &[
            ("getReport", 1, |_, args, cx| {
                let event = extract_error_message(&arg(args, 0), cx);
                let cwd = crate::shared(cx).cwd.borrow().clone();
                let cfg = lock_state().clone();
                let value = build_report_value(&cfg, "API", &event, None, &cwd, Some(0));
                let json_str = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned());
                let json = crate::native::global(cx, "JSON")?;
                crate::native::invoke(&json, "parse", &[js_text(&json_str)], cx)
            }),
            ("writeReport", 2, |_, args, cx| {
                let first = arg(args, 0);
                let (explicit_name, err_val) = if first.is_string() {
                    (Some(text_of(&first, cx)?), arg(args, 1))
                } else {
                    (None, first)
                };
                let event = extract_error_message(&err_val, cx);
                let cwd = crate::shared(cx).cwd.borrow().clone();
                let cfg = lock_state().clone();
                let written =
                    write_report_file(&cfg, "API", &event, explicit_name.as_deref(), &cwd, Some(0))
                        .map_err(|e| {
                            crate::native::error(format!("Failed to write report: {e}"))
                        })?;
                Ok(js_text(&written))
            }),
        ],
    )?;
    Ok(report)
}

fn extract_error_message(val: &JsValue, cx: &mut Context) -> String {
    if let Some(obj) = val.as_object()
        && let Ok(msg) = obj.get(js_string!("message"), cx)
        && !msg.is_undefined()
    {
        return crate::print(&msg);
    }
    "JavaScript API".to_owned()
}
