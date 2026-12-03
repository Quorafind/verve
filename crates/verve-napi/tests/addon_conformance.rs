//! Node v22.20.0 conformance: the behaviours Node's own `test/js-native-api` and `test/node-api`
//! suites check, each pinned with a small C addon built for the test.

mod common;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use boa_engine::object::builtins::JsArray;
use boa_engine::{Context, JsObject, JsValue, Source, js_string};
use verve_napi::{HostCallbacks, NapiState};

const ADDON_C: &str = r#"
#include "verve_napi_test.h"
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

/* `status|last code|last message` of the call that returned `st`. */
static napi_value describe(napi_env env, napi_status st) {
  const napi_extended_error_info* info = NULL;
  char buf[200];
  NAPI_CALL(napi_get_last_error_info, env, &info);
  snprintf(buf, sizeof buf, "%d|%d|%s", (int)st, (int)info->error_code,
           info->error_message ? info->error_message : "(null)");
  napi_value out;
  NAPI_CALL(napi_create_string_utf8, env, buf, NAPI_AUTO_LENGTH, &out);
  return out;
}

static napi_value arg0(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1] = { NULL };
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  return argv[0];
}

static void nop_fin(napi_env env, void* data, void* hint) { (void)env; (void)data; (void)hint; }

static napi_value null_result(napi_env env, napi_callback_info info) {
  (void)info;
  return describe(env, NAPI_CALL(napi_create_object, env, NULL));
}

static napi_value wrap_twice(napi_env env, napi_callback_info info) {
  napi_value obj = arg0(env, info);
  NAPI_CALL(napi_wrap, env, obj, NULL, nop_fin, NULL, NULL);
  napi_value out = describe(env, NAPI_CALL(napi_wrap, env, obj, NULL, nop_fin, NULL, NULL));
  NAPI_CALL(napi_remove_wrap, env, obj, NULL);
  return out;
}

static napi_value fail_number(napi_env env, napi_callback_info info) {
  int32_t out;
  return describe(env, NAPI_CALL(napi_get_value_int32, env, arg0(env, info), &out));
}

/* The last error as the callback finds it on entry: Node clears it before module code runs. */
static napi_value code_on_entry(napi_env env, napi_callback_info info) {
  (void)info;
  const napi_extended_error_info* last = NULL;
  NAPI_CALL(napi_get_last_error_info, env, &last);
  napi_value out;
  NAPI_CALL(napi_create_int32, env, (int32_t)last->error_code, &out);
  return out;
}

static void args2(napi_env env, napi_callback_info info, napi_value* argv) {
  size_t argc = 2;
  argv[0] = argv[1] = NULL;
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
}

static napi_value bool_or_status(napi_env env, napi_status st, bool value) {
  if (st != napi_ok) return describe(env, st);
  napi_value out;
  NAPI_CALL(napi_get_boolean, env, value, &out);
  return out;
}

static napi_value has_own(napi_env env, napi_callback_info info) {
  napi_value argv[2];
  args2(env, info, argv);
  bool has = false;
  /* Called first: C leaves the order of a call's arguments open (MSVC goes right to left). */
  napi_status st = NAPI_CALL(napi_has_own_property, env, argv[0], argv[1], &has);
  return bool_or_status(env, st, has);
}

static napi_value delete_prop(napi_env env, napi_callback_info info) {
  napi_value argv[2];
  args2(env, info, argv);
  bool deleted = false;
  napi_status st = NAPI_CALL(napi_delete_property, env, argv[0], argv[1], &deleted);
  return bool_or_status(env, st, deleted);
}

static napi_value int64_of(napi_env env, napi_callback_info info) {
  int64_t v = -1;
  char buf[32];
  NAPI_CALL(napi_get_value_int64, env, arg0(env, info), &v);
  snprintf(buf, sizeof buf, "%lld", (long long)v);
  napi_value out;
  NAPI_CALL(napi_create_string_utf8, env, buf, NAPI_AUTO_LENGTH, &out);
  return out;
}

/* `word_count` past INT_MAX is refused before `words` (10 words here) is read. */
static napi_value bigint_too_big(napi_env env, napi_callback_info info) {
  (void)info;
  uint64_t words[10] = {0};
  napi_value out;
  return describe(env, NAPI_CALL(napi_create_bigint_words, env, 0, SIZE_MAX, words, &out));
}

/* `word_count` past the BigInt size: the engine's RangeError is left pending. */
static napi_value bigint_too_long(napi_env env, napi_callback_info info) {
  (void)info;
  uint64_t words[10] = {0};
  napi_value out;
  napi_status st = NAPI_CALL(napi_create_bigint_words, env, 0, INT_MAX, words, &out);
  return st == napi_pending_exception ? NULL : describe(env, st);
}

static napi_value array_size_max(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value arr;
  NAPI_CALL(napi_create_array_with_length, env, SIZE_MAX, &arr);
  return arr;
}

static napi_value ctor(napi_env env, napi_callback_info info) {
  napi_value self;
  NAPI_CALL(napi_get_cb_info, env, info, NULL, NULL, &self, NULL);
  return self;
}

static napi_value class_null_name(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value cls;
  return describe(env, NAPI_CALL(napi_define_class, env, NULL, NAPI_AUTO_LENGTH, ctor, NULL, 0,
                                 NULL, &cls));
}

#define FN(name) { #name, NULL, name, NULL, NULL, NULL, napi_default, NULL }

NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  napi_property_descriptor props[] = {
    FN(null_result), FN(wrap_twice), FN(fail_number), FN(code_on_entry),
    FN(has_own), FN(delete_prop), FN(int64_of), FN(bigint_too_big), FN(bigint_too_long),
    FN(array_size_max), FN(class_null_name),
  };
  NAPI_CALL(napi_define_properties, env, exports, sizeof(props) / sizeof(props[0]), props);
  return exports;
}
"#;

/// The host: what a finalizer or callback leaves uncaught is kept in `globalThis.reported`.
fn make_state() -> NapiState {
    NapiState::new(Arc::new(HostCallbacks {
        wake: Arc::new(|| {}),
        report_exception: |cx, val| {
            let global = cx.global_object();
            let list = global
                .get(js_string!("reported"), cx)
                .ok()
                .and_then(|v| v.as_object())
                .and_then(|o| JsArray::from_object(o).ok());
            if let Some(list) = list {
                let _ = list.push(val, cx);
            }
        },
        make_buffer: |cx, bytes| {
            let arr = boa_engine::object::builtins::JsUint8Array::from_iter(bytes, cx)?;
            Ok(arr.into())
        },
        make_buffer_from_ab: |cx, ab| {
            let arr = boa_engine::object::builtins::JsUint8Array::from_array_buffer(ab, cx)?;
            Ok(arr.into())
        },
        is_buffer: |val, _cx| {
            val.as_object()
                .and_then(|o| boa_engine::object::builtins::JsUint8Array::from_object(o).ok())
                .is_some()
        },
    }))
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("verve-napi-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

/// A realm with the addon at `globalThis.addon` and an empty `globalThis.reported`.
fn load(state: &NapiState, path: &std::path::Path) -> Context {
    let mut context = Context::default();
    let module = JsObject::with_object_proto(context.intrinsics());
    let exports = JsObject::with_object_proto(context.intrinsics());
    module
        .set(js_string!("exports"), exports.clone(), false, &mut context)
        .expect("set exports");
    state
        .load_addon(&mut context, path, &module, &exports, 0)
        .expect("load conformance addon");
    let loaded = module
        .get(js_string!("exports"), &mut context)
        .expect("get exports");
    let global = context.global_object();
    global
        .set(js_string!("addon"), loaded, false, &mut context)
        .expect("set addon");
    let reported: JsValue = JsArray::new(&mut context).expect("array").into();
    global
        .set(js_string!("reported"), reported, false, &mut context)
        .expect("set reported");
    context
}

fn eval_str(context: &mut Context, code: &str) -> String {
    let val = context
        .eval(Source::from_bytes(code))
        .expect("eval succeeded");
    let _ = context.run_jobs();
    val.to_string(context)
        .expect("to_string")
        .to_std_string_escaped()
}

/// Builds the addon once per test into a folder of its own and loads it into a fresh realm.
fn with_addon(tag: &str, test: impl FnOnce(&NapiState, &mut Context)) {
    let dir = temp_dir(tag);
    let path = common::compile_addon(&dir, "conformance", ADDON_C);
    let state = make_state();
    let mut context = load(&state, &path);
    test(&state, &mut context);
    state.shutdown(&mut context);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A1: a failure returned for a bad argument is the last error, with Node's message for it;
/// A2: module code finds no last error left from an earlier call when it is entered.
#[test]
fn last_error_is_recorded_and_cleared_on_entry() {
    with_addon("last-error", |_, cx| {
        assert_eq!(eval_str(cx, "addon.null_result()"), "1|1|Invalid argument");
        assert_eq!(eval_str(cx, "addon.wrap_twice({})"), "1|1|Invalid argument");
        assert_eq!(
            eval_str(cx, "addon.fail_number('x')"),
            "6|6|A number was expected"
        );
        assert_eq!(
            eval_str(cx, "addon.fail_number('x'); addon.code_on_entry()"),
            "0"
        );
    });
}

/// A3: `napi_has_own_property` takes a name (string or symbol) and never coerces the key.
#[test]
fn has_own_property_wants_a_name() {
    with_addon("has-own", |_, cx| {
        assert_eq!(
            eval_str(cx, "addon.has_own({ 1: 1 }, 1)"),
            "4|4|A string or symbol was expected"
        );
        assert_eq!(
            eval_str(cx, "addon.has_own({}, {})"),
            "4|4|A string or symbol was expected"
        );
        assert_eq!(eval_str(cx, "addon.has_own({ a: 1 }, 'a')"), "true");
        assert_eq!(
            eval_str(cx, "const s = Symbol(); addon.has_own({ [s]: 1 }, s)"),
            "true"
        );
    });
}

/// A4: `napi_delete_property` answers `false` for a property that cannot be deleted.
#[test]
fn delete_property_answers_false_when_it_cannot_delete() {
    with_addon("delete", |_, cx| {
        assert_eq!(
            eval_str(
                cx,
                "const o = {}; Object.defineProperty(o, 'foo', { value: 1 }); \
                 [addon.delete_prop(o, 'foo'), 'foo' in o].join('|')"
            ),
            "false|true"
        );
        assert_eq!(
            eval_str(
                cx,
                "const p = { foo: 1 }; [addon.delete_prop(p, 'foo'), 'foo' in p].join('|')"
            ),
            "true|false"
        );
    });
}

/// A7: `napi_get_value_int64` answers 0 for every non-finite number, and saturates finite ones.
#[test]
fn int64_of_infinity_is_zero() {
    with_addon("int64", |_, cx| {
        assert_eq!(
            eval_str(
                cx,
                "[Infinity, -Infinity, NaN, 1e300, -1e300, -3.7]                  .map(addon.int64_of).join('|')"
            ),
            "0|0|0|9223372036854775807|-9223372036854775808|-3"
        );
    });
}

/// A8: `napi_create_bigint_words` bounds `word_count` before it reads a word.
#[test]
fn bigint_words_bound_the_word_count() {
    with_addon("bigint-words", |_, cx| {
        assert_eq!(
            eval_str(cx, "addon.bigint_too_big()"),
            "1|1|Invalid argument"
        );
        assert_eq!(
            eval_str(
                cx,
                "try { addon.bigint_too_long(); 'no throw' }                  catch (e) { `${e.name}: ${e.message}` }"
            ),
            "RangeError: Maximum BigInt size exceeded"
        );
    });
}

/// A9: `napi_create_array_with_length(SIZE_MAX)` makes an empty array, as Node's `int` cut does;
/// A10: `napi_define_class` refuses a NULL name.
#[test]
fn array_length_and_class_name_follow_node() {
    with_addon("array-class", |_, cx| {
        assert_eq!(
            eval_str(
                cx,
                "const a = addon.array_size_max(); `${Array.isArray(a)}|${a.length}`"
            ),
            "true|0"
        );
        assert_eq!(
            eval_str(cx, "addon.class_null_name()"),
            "1|1|Invalid argument"
        );
    });
}
