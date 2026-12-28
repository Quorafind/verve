//! Pieces of the module loader that do not depend on Node being compiled in.

use std::path::{Component, Path, PathBuf};

use boa_engine::{Context, JsResult, JsValue, js_string};

use crate::native::js_text;

/// What a module is made from: its format, and its source (none for a builtin).
pub(crate) struct Loaded {
    pub(crate) format: String,
    pub(crate) source: Option<std::string::String>,
}

/// `path` with `.` and `..` worked out and its separators made the system's, so a file has one
/// key however it was named — `C:/vault/a.js`, `C:\vault\lib\..\a.js`.
pub(crate) fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// JSON 模块的默认导出，走引擎自带的 `JSON.parse`，不经过 CJS 缓存。
pub(crate) fn parse_json(source: &str, context: &mut Context) -> JsResult<JsValue> {
    let parse = context
        .intrinsics()
        .objects()
        .json()
        .get(js_string!("parse"), context)?;
    crate::call(
        context,
        &parse,
        &JsValue::undefined(),
        &[js_text(source.trim_start_matches('\u{feff}'))],
    )
}
