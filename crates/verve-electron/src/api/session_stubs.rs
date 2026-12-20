//! Session cache/storage clearing, download path, and remaining compatibility stubs.

use std::path::{Path, PathBuf};

use boa_engine::JsString;
use boa_engine::{Context, JsObject, JsResult, JsValue};
use url::Url;
use verve::native::{self, arg, hidden, js_text};

use super::cookies;
use super::define::{Args, Fields};
use super::session::session_of;
use crate::msg::ToRenderer;

/// What the session keeps of a call that has no effect, as a hidden property of its object.
const KEPT: &str = "__kept_";

/// Puts the cache/storage/download methods and remaining stubs on the prototype of `Session`.
pub(crate) fn install(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    native::methods(
        context,
        prototype,
        &[
            ("clearCache", 0, clear_cache),
            ("clearStorageData", 0, clear_storage_data),
            ("clearData", 0, clear_data),
            ("clearAuthCache", 0, resolves),
            ("clearHostResolverCache", 0, resolves),
            ("closeAllConnections", 0, resolves),
            ("forceReloadProxyConfig", 0, resolves),
            ("flushStorageData", 0, returns_nothing),
            ("getCacheSize", 0, get_cache_size),
            ("setDownloadPath", 1, set_download_path),
            ("setSSLConfig", 1, |this, args, cx| {
                keep(this, "sslConfig", args, cx)
            }),
            ("setCertificateVerifyProc", 1, |this, args, cx| {
                keep(this, "certificateVerifyProc", args, cx)
            }),
            ("setSpellCheckerEnabled", 1, |this, args, cx| {
                keep(this, "spellCheckerEnabled", args, cx)
            }),
            ("isSpellCheckerEnabled", 0, |this, _, cx| {
                Ok(kept(this, "spellCheckerEnabled", cx)?.to_boolean().into())
            }),
            ("setSpellCheckerLanguages", 1, |this, args, cx| {
                keep(this, "spellCheckerLanguages", args, cx)
            }),
            ("getSpellCheckerLanguages", 0, |this, _, cx| {
                let languages = kept(this, "spellCheckerLanguages", cx)?;
                if languages.is_object() {
                    return Ok(languages);
                }
                Ok(native::array(cx, Vec::new()))
            }),
            (
                "setSpellCheckerDictionaryDownloadURL",
                1,
                |this, args, cx| keep(this, "spellCheckerDictionaryDownloadURL", args, cx),
            ),
            ("listWordsInSpellCheckerDictionary", 0, |this, _, cx| {
                session_of(this, cx)?;
                let none = native::array(cx, Vec::new());
                native::settled(Ok(none), cx)
            }),
            ("addWordToSpellCheckerDictionary", 1, |_, _, _| {
                Ok(true.into())
            }),
            ("removeWordFromSpellCheckerDictionary", 1, |_, _, _| {
                Ok(true.into())
            }),
        ],
    )
}

/// `netLog`: a log that cannot be started, as a session's `netLog` object.
pub(crate) fn net_log(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    session_of(this, context)?;
    let made = kept(this, "netLog", context)?;
    if made.is_object() {
        return Ok(made);
    }
    let log = native::object(context);
    native::methods(
        context,
        &log,
        &[
            ("startLogging", 1, resolves),
            ("stopLogging", 0, |_, _, cx| {
                native::settled(Ok(js_text("")), cx)
            }),
        ],
    )?;
    log.set(JsString::from("currentlyLogging"), false, false, context)?;
    if let Some(target) = this.as_object() {
        hidden(
            &target,
            JsString::from("__kept_netLog"),
            log.clone(),
            context,
        )?;
    }
    Ok(log.into())
}

/// A promise that resolves with nothing.
fn resolves(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    session_of(this, context)?;
    native::settled(Ok(JsValue::undefined()), context)
}

fn returns_nothing(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    session_of(this, context)?;
    Ok(JsValue::undefined())
}

/// Stores the first argument of a call that has no effect.
fn keep(this: &JsValue, name: &str, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    session_of(this, context)?;
    if let Some(target) = this.as_object() {
        let key = JsString::from(format!("{KEPT}{name}"));
        hidden(&target, key, arg(args, 0), context)?;
    }
    Ok(JsValue::undefined())
}

/// What [`keep`] stored under `name`, `undefined` before.
fn kept(this: &JsValue, name: &str, context: &mut Context) -> JsResult<JsValue> {
    native::get(this, &format!("{KEPT}{name}"), context)
}

/// `session.setDownloadPath(path)`: stores the default download directory on the session.
fn set_download_path(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let session = session_of(this, context)?;
    let path = Args::new(args).string(0, "path", context)?;
    let value = (!path.is_empty()).then(|| PathBuf::from(&path));
    session.set_download_path(value);
    keep(this, "downloadPath", args, context)
}

/// Cache directories associated with `session` (HTTP cache + code cache).
fn cache_dirs(session: &crate::hub::Session, context: &Context) -> Vec<PathBuf> {
    let state = super::shared(context);
    let user_data = state.app.user_data();
    let mut dirs = Vec::new();
    if let Some(root) = session.storage_path(&user_data) {
        dirs.push(root.join("Cache"));
        dirs.push(root.join("HTTP Cache"));
        dirs.push(root.join("Code Cache"));
    }
    if session.partition().is_empty()
        && let Some(code_cache) = state.hub.code_cache_dir()
        && !dirs.iter().any(|d| d == &code_cache)
    {
        dirs.push(code_cache);
    }
    dirs
}

/// `session.clearCache()`: clears disk/code cache directories associated with this session.
fn clear_cache(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let session = session_of(this, context)?;
    for dir in cache_dirs(&session, context) {
        clear_dir_contents(&dir);
    }
    native::settled(Ok(JsValue::undefined()), context)
}

/// `session.getCacheSize()`: total bytes stored in the session's cache directories.
fn get_cache_size(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let session = session_of(this, context)?;
    let total: u64 = cache_dirs(&session, context)
        .iter()
        .map(|dir| dir_size(dir))
        .sum();
    native::settled(Ok((total as f64).into()), context)
}

/// `session.clearStorageData([options])`: clears cookies, localStorage, IndexedDB, and caches.
fn clear_storage_data(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let session = session_of(this, context)?;
    let options = Args::new(args).object_opt(0, "options", context)?;
    let fields = Fields::new(options.as_ref());
    let origin = fields
        .string("origin", context)?
        .and_then(|o| Url::parse(&o).ok());
    let origins: Vec<Url> = origin.into_iter().collect();
    let types = read_string_list(options.as_ref(), "storages", context)?;
    apply_clear_storage(&session, &types, &origins, context);
    native::settled(Ok(JsValue::undefined()), context)
}

/// `session.clearData([options])`: Electron 32+ unified storage clearing API.
fn clear_data(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let session = session_of(this, context)?;
    let options = Args::new(args).object_opt(0, "options", context)?;
    let types = read_string_list(options.as_ref(), "dataTypes", context)?;
    let origin_strs = read_string_list(options.as_ref(), "origins", context)?;
    let origins: Vec<Url> = origin_strs
        .iter()
        .filter_map(|o| Url::parse(o).ok())
        .collect();
    apply_clear_storage(&session, &types, &origins, context);
    native::settled(Ok(JsValue::undefined()), context)
}

fn read_string_list(
    options: Option<&JsObject>,
    field: &str,
    context: &mut Context,
) -> JsResult<Vec<String>> {
    let Some(options) = options else {
        return Ok(Vec::new());
    };
    let value = options.get(JsString::from(field), context)?;
    if value.is_null_or_undefined() {
        return Ok(Vec::new());
    }
    let Some(obj) = value.as_object().filter(|o| o.is_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in native::list_of(&obj.into(), context)? {
        if let Some(s) = item.as_string() {
            out.push(s.to_std_string_escaped().to_ascii_lowercase());
        }
    }
    Ok(out)
}

fn apply_clear_storage(
    session: &std::sync::Arc<crate::hub::Session>,
    types: &[String],
    origins: &[Url],
    context: &mut Context,
) {
    let all = types.is_empty();
    let wants = |names: &[&str]| all || types.iter().any(|t| names.iter().any(|n| t == n));

    let clear_cookies = wants(&["cookies"]);
    let clear_local = wants(&["localstorage"]);
    let clear_idb = wants(&["indexdb", "indexeddb"]);
    let clear_caches = wants(&["cache", "cachestorage", "shadercache", "serviceworkers"]);

    let hub = std::sync::Arc::clone(&super::shared(context).hub);
    if clear_cookies {
        let store = hub.cookies_of(session);
        let origin_filter = (!origins.is_empty()).then_some(origins);
        let changes = store.clear(origin_filter);
        cookies::emit_changes(context, session.id(), changes);
    }

    let user_data = super::shared(context).app.user_data();
    if let Some(storage_root) = session.storage_path(&user_data) {
        if clear_local {
            let _ = std::fs::remove_dir_all(storage_root.join("Local Storage"));
        }
        if clear_idb {
            let _ = std::fs::remove_dir_all(storage_root.join("IndexedDB"));
        }
        if clear_caches {
            for sub in [
                "Cache",
                "HTTP Cache",
                "CacheStorage",
                "GPUCache",
                "Code Cache",
            ] {
                clear_dir_contents(&storage_root.join(sub));
            }
        }
    }

    if clear_local || clear_idb {
        for contents in hub.contents_in_session(session.id()) {
            hub.to_renderer(
                contents,
                ToRenderer::ClearStorage {
                    local_storage: clear_local,
                    indexed_db: clear_idb,
                },
            );
        }
    }
}

fn clear_dir_contents(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some(if meta.is_dir() {
                dir_size(&entry.path())
            } else {
                meta.len()
            })
        })
        .sum()
}
