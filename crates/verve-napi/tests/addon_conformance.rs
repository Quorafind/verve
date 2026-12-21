//! Node v22.20.0 conformance: the behaviours Node's own `test/js-native-api` and `test/node-api`
//! suites check, each pinned with a small C addon built for the test.

mod common;

use std::path::Path;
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

/* References: `ref_weak` keeps a count-0 reference in a slot and answers the slot. */
static napi_ref refs[16];
static int refs_used = 0;

static napi_value ref_weak(napi_env env, napi_callback_info info) {
  napi_value out;
  int i = refs_used++;
  NAPI_CALL(napi_create_reference, env, arg0(env, info), 0, &refs[i]);
  NAPI_CALL(napi_create_int32, env, i, &out);
  return out;
}

static napi_value ref_value(napi_env env, napi_callback_info info) {
  int32_t i = 0;
  napi_value out = NULL;
  NAPI_CALL(napi_get_value_int32, env, arg0(env, info), &i);
  NAPI_CALL(napi_get_reference_value, env, refs[i], &out);
  return out;
}

static napi_value ref_strong(napi_env env, napi_callback_info info) {
  napi_ref r;
  napi_status st = NAPI_CALL(napi_create_reference, env, arg0(env, info), 1, &r);
  if (st == napi_ok) NAPI_CALL(napi_delete_reference, env, r);
  return describe(env, st);
}

/* Finalizers. */
static int finalized = 0, posted = 0;

static void throwing_fin(napi_env env, void* data, void* hint) {
  (void)data; (void)hint;
  NAPI_CALL(napi_throw_error, env, NULL, "finalizer error");
}

static napi_value external_throwing(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value ext;
  NAPI_CALL(napi_create_external, env, NULL, throwing_fin, NULL, &ext);
  return NULL;
}

static void posted_fin(napi_env env, void* data, void* hint) {
  (void)env; (void)data; (void)hint;
  posted++;
}

/* Only calls a finalizer running from the collector may make. */
static void counting_fin(napi_env env, void* data, void* hint) {
  void* inst = NULL;
  (void)data; (void)hint;
  NAPI_CALL(napi_get_instance_data, env, &inst);
  finalized++;
  NAPI_CALL(node_api_post_finalizer, env, posted_fin, NULL, NULL);
}

static napi_value add_counting_finalizer(napi_env env, napi_callback_info info) {
  NAPI_CALL(napi_add_finalizer, env, arg0(env, info), NULL, counting_fin, NULL, NULL);
  return NULL;
}

static void js_fin(napi_env env, void* data, void* hint) {
  napi_value obj;
  (void)data; (void)hint;
  NAPI_CALL(napi_create_object, env, &obj);
}

static napi_value add_js_finalizer(napi_env env, napi_callback_info info) {
  NAPI_CALL(napi_add_finalizer, env, arg0(env, info), NULL, js_fin, NULL, NULL);
  return NULL;
}

static napi_value finalizer_counts(napi_env env, napi_callback_info info) {
  char buf[32];
  napi_value out;
  (void)info;
  snprintf(buf, sizeof buf, "%d|%d", finalized, posted);
  NAPI_CALL(napi_create_string_utf8, env, buf, NAPI_AUTO_LENGTH, &out);
  return out;
}

static napi_value file_name(napi_env env, napi_callback_info info) {
  const char* name = NULL;
  napi_value out;
  (void)info;
  NAPI_CALL(node_api_get_module_file_name, env, &name);
  NAPI_CALL(napi_create_string_utf8, env, name, NAPI_AUTO_LENGTH, &out);
  return out;
}

NAPI_SYM(void, napi_fatal_error, (const char* location, size_t location_len, const char* message, size_t message_len))

static napi_value fatal(napi_env env, napi_callback_info info) {
  (void)env; (void)info;
  NAPI_CALL(napi_fatal_error, "test_fatal::Test", NAPI_AUTO_LENGTH, "fatal message", NAPI_AUTO_LENGTH);
  return NULL;
}

/* Thread-safe functions, driven from the main thread alone: enough for the queue's states. */
static napi_threadsafe_function tsfn;
static int tsfn_called = 0, tsfn_freed = 0, tsfn_finalized = 0;

static void tsfn_call_js(napi_env env, napi_value cb, void* ctx, void* data) {
  (void)cb; (void)ctx; (void)data;
  if (env == NULL) {
    tsfn_freed++; /* left in the queue when the function closed */
    return;
  }
  tsfn_called++;
}

static void tsfn_fin(napi_env env, void* data, void* hint) {
  (void)env; (void)data; (void)hint;
  tsfn_finalized++;
}

static napi_value tsfn_name(napi_env env) {
  napi_value name;
  NAPI_CALL(napi_create_string_utf8, env, "tsfn", NAPI_AUTO_LENGTH, &name);
  return name;
}

/* Two holders; one queues two items and releases with abort while the other still holds. */
static napi_value tsfn_abort_held(napi_env env, napi_callback_info info) {
  (void)info;
  NAPI_CALL(napi_create_threadsafe_function, env, NULL, NULL, tsfn_name(env), 0, 2, NULL,
            tsfn_fin, NULL, tsfn_call_js, &tsfn);
  NAPI_CALL(napi_call_threadsafe_function, tsfn, (void*)1, napi_tsfn_nonblocking);
  NAPI_CALL(napi_call_threadsafe_function, tsfn, (void*)2, napi_tsfn_nonblocking);
  NAPI_CALL(napi_release_threadsafe_function, tsfn, napi_tsfn_abort);
  return NULL;
}

/* Node's `Ref` of a closed function does nothing (`uv_ref` of a closed handle). */
static napi_value tsfn_ref_closed(napi_env env, napi_callback_info info) {
  napi_value out;
  napi_status st = NAPI_CALL(napi_ref_threadsafe_function, env, tsfn);
  (void)info;
  NAPI_CALL(napi_create_int32, env, (int32_t)st, &out);
  return out;
}

/* The other holder calls the closed function twice. */
static napi_value tsfn_late_calls(napi_env env, napi_callback_info info) {
  char buf[32];
  napi_value out;
  (void)info;
  napi_status a = NAPI_CALL(napi_call_threadsafe_function, tsfn, (void*)3, napi_tsfn_nonblocking);
  napi_status b = NAPI_CALL(napi_call_threadsafe_function, tsfn, (void*)4, napi_tsfn_nonblocking);
  snprintf(buf, sizeof buf, "%d|%d", (int)a, (int)b);
  NAPI_CALL(napi_create_string_utf8, env, buf, NAPI_AUTO_LENGTH, &out);
  return out;
}

static napi_value tsfn_counts(napi_env env, napi_callback_info info) {
  char buf[48];
  napi_value out;
  (void)info;
  snprintf(buf, sizeof buf, "%d|%d|%d", tsfn_called, tsfn_freed, tsfn_finalized);
  NAPI_CALL(napi_create_string_utf8, env, buf, NAPI_AUTO_LENGTH, &out);
  return out;
}

/* One call of the JS function given, through Node's default `CallJs`, then the last release. */
static napi_value tsfn_call_once(napi_env env, napi_callback_info info) {
  napi_threadsafe_function t;
  NAPI_CALL(napi_create_threadsafe_function, env, arg0(env, info), NULL, tsfn_name(env), 0, 1,
            NULL, NULL, NULL, NULL, &t);
  NAPI_CALL(napi_call_threadsafe_function, t, NULL, napi_tsfn_nonblocking);
  NAPI_CALL(napi_release_threadsafe_function, t, napi_tsfn_release);
  return NULL;
}

/* External strings and buffers over no memory. */
static int str_freed = 0, null_freed = 0;

static void str_fin(napi_env env, void* data, void* hint) {
  (void)env; (void)hint;
  if (data != NULL) str_freed++;
}

/* `copied|finalizer calls so far`, read before the call that made the string returns. */
static napi_value external_string(napi_env env, napi_callback_info info) {
  static char text[] = "abc";
  char buf[32];
  bool copied = true;
  napi_value s, out;
  (void)info;
  NAPI_CALL(node_api_create_external_string_latin1, env, text, 3, str_fin, NULL, &s, &copied);
  snprintf(buf, sizeof buf, "%d|%d", (int)copied, str_freed);
  NAPI_CALL(napi_create_string_utf8, env, buf, NAPI_AUTO_LENGTH, &out);
  return out;
}

static napi_value external_string_freed_count(napi_env env, napi_callback_info info) {
  napi_value out;
  (void)info;
  NAPI_CALL(napi_create_int32, env, str_freed, &out);
  return out;
}

static void null_fin(napi_env env, void* data, void* hint) {
  (void)env; (void)hint;
  if (data == NULL) null_freed++;
}

static napi_value null_arraybuffer(napi_env env, napi_callback_info info) {
  napi_value ab;
  (void)info;
  NAPI_CALL(napi_create_external_arraybuffer, env, NULL, 0, null_fin, NULL, &ab);
  return ab;
}

static napi_value null_buffer(napi_env env, napi_callback_info info) {
  napi_value b;
  (void)info;
  NAPI_CALL(napi_create_external_buffer, env, 0, NULL, null_fin, NULL, &b);
  return b;
}

static napi_value null_freed_count(napi_env env, napi_callback_info info) {
  napi_value out;
  (void)info;
  NAPI_CALL(napi_create_int32, env, null_freed, &out);
  return out;
}

/* The statuses of the number and boolean getters given a value of the wrong type and no
   `result`. */
static napi_value getters_without_result(napi_env env, napi_callback_info info) {
  napi_value v = arg0(env, info), out;
  char buf[64];
  snprintf(buf, sizeof buf, "%d|%d|%d|%d|%d",
           (int)NAPI_CALL(napi_get_value_bool, env, v, NULL),
           (int)NAPI_CALL(napi_get_value_int32, env, v, NULL),
           (int)NAPI_CALL(napi_get_value_uint32, env, v, NULL),
           (int)NAPI_CALL(napi_get_value_int64, env, v, NULL),
           (int)NAPI_CALL(napi_get_value_double, env, v, NULL));
  NAPI_CALL(napi_create_string_utf8, env, buf, NAPI_AUTO_LENGTH, &out);
  return out;
}

/* Teardown: what the finalizers run as the env ends find. */
static int teardown_count = 0;

static void teardown_data_fin(napi_env env, void* data, void* hint) {
  (void)env; (void)hint;
  fprintf(stderr, "instance data finalized after %d\n", *(int*)data);
  fflush(stderr);
}

static void teardown_obj_fin(napi_env env, void* data, void* hint) {
  int* inst = NULL;
  (void)data; (void)hint;
  NAPI_CALL(napi_get_instance_data, env, (void**)&inst);
  fprintf(stderr, "object finalizer: instance data %s\n", inst != NULL ? "set" : "NULL");
  fflush(stderr);
  if (inst != NULL) (*inst)++;
}

static void replaced_data_fin(napi_env env, void* data, void* hint) {
  (void)env; (void)data; (void)hint;
  fprintf(stderr, "replaced instance data finalized\n");
  fflush(stderr);
}

static napi_value teardown_setup(napi_env env, napi_callback_info info) {
  /* Instance data that is replaced is dropped, its finalizer never called, as in Node. */
  NAPI_CALL(napi_set_instance_data, env, &teardown_count, replaced_data_fin, NULL);
  NAPI_CALL(napi_set_instance_data, env, &teardown_count, teardown_data_fin, NULL);
  NAPI_CALL(napi_wrap, env, arg0(env, info), &teardown_count, teardown_obj_fin, NULL, NULL);
  return NULL;
}

#define FN(name) { #name, NULL, name, NULL, NULL, NULL, napi_default, NULL }

NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  napi_property_descriptor props[] = {
    FN(null_result), FN(wrap_twice), FN(fail_number), FN(code_on_entry),
    FN(has_own), FN(delete_prop), FN(int64_of), FN(bigint_too_big), FN(bigint_too_long),
    FN(array_size_max), FN(class_null_name), FN(ref_weak), FN(ref_value), FN(ref_strong),
    FN(external_throwing), FN(add_counting_finalizer), FN(add_js_finalizer),
    FN(finalizer_counts), FN(file_name), FN(fatal), FN(tsfn_abort_held), FN(tsfn_late_calls),
    FN(tsfn_counts), FN(tsfn_call_once), FN(tsfn_ref_closed), FN(external_string),
    FN(external_string_freed_count), FN(null_arraybuffer),
    FN(null_buffer), FN(null_freed_count), FN(teardown_setup), FN(getters_without_result),
  };
  NAPI_CALL(napi_define_properties, env, exports, sizeof(props) / sizeof(props[0]), props);
  return exports;
}

#ifdef CONF_API_VERSION
NAPI_EXPORT int32_t node_api_module_get_api_version_v1(void) { return CONF_API_VERSION; }
#endif
"#;

/// The line that builds the addon for Node-API 10 (`node_api_module_get_api_version_v1`).
const API_10: &str = "#define CONF_API_VERSION 10";
/// The line that builds the addon as `NAPI_EXPERIMENTAL` does (`NAPI_VERSION_EXPERIMENTAL`).
const EXPERIMENTAL: &str = "#define CONF_API_VERSION 2147483647";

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

/// A `module` object with an empty `exports`, and `filename` when one is given.
fn module_object(context: &mut Context, filename: Option<&str>) -> (JsObject, JsObject) {
    let proto = context.intrinsics().constructors().object().prototype();
    let module = JsObject::with_object_proto_in(proto.clone(), context.heap_mut());
    let exports = JsObject::with_object_proto_in(proto, context.heap_mut());
    module
        .set(js_string!("exports"), exports.clone(), false, context)
        .expect("set exports");
    if let Some(filename) = filename {
        module
            .set(js_string!("filename"), js_string!(filename), false, context)
            .expect("set filename");
    }
    (module, exports)
}

/// A realm with the addon at `globalThis.addon` and an empty `globalThis.reported`.
fn load(state: &NapiState, path: &Path, filename: Option<&str>) -> Context {
    let mut context = Context::default();
    let (module, exports) = module_object(&mut context, filename);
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

/// Builds the addon once per test into a folder of its own, with `config` (a `#define` line)
/// before the source, and loads it into a fresh realm.
fn with_addon(tag: &str, config: Option<&str>, test: impl FnOnce(&NapiState, &mut Context)) {
    let dir = temp_dir(tag);
    let source = format!("{}\n{ADDON_C}", config.unwrap_or_default());
    let path = common::compile_addon(&dir, "conformance", &source);
    let state = make_state();
    let mut context = load(&state, &path, None);
    test(&state, &mut context);
    state.shutdown(&mut context);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What loading `source` fails with: `code|message` of the error.
fn load_error(tag: &str, source: &str) -> String {
    let dir = temp_dir(tag);
    let path = common::compile_addon(&dir, "broken", source);
    let state = make_state();
    let mut context = Context::default();
    let (module, exports) = module_object(&mut context, None);
    let err = state
        .load_addon(&mut context, &path, &module, &exports, 0)
        .expect_err("the module should not load");
    let err = err.into_opaque(&mut context).expect("opaque error");
    let obj = err.as_object().expect("an Error object");
    let mut field = |name| {
        obj.get(js_string!(name), &mut context)
            .expect("get")
            .to_string(&mut context)
            .expect("to_string")
            .to_std_string_escaped()
    };
    let out = format!("{}|{}", field("code"), field("message"));
    let _ = std::fs::remove_dir_all(&dir);
    out.replace(&*path.display().to_string(), "<path>")
}

const CHILD_VAR: &str = "VERVE_NAPI_CONFORMANCE_CHILD";

/// Runs a scenario that ends the process in a child copy of this test binary
/// ([`fatal_child`]); answers its exit code and what it wrote to stderr.
fn run_child(scenario: &str) -> (Option<i32>, String) {
    let exe = std::env::current_exe().expect("test binary");
    let out = std::process::Command::new(exe)
        .args(["fatal_child", "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_VAR, scenario)
        .output()
        .expect("spawn child");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Whether a child ended as Node's `ABORT()` ends a process: exit code 134 on Windows, SIGABRT
/// elsewhere.
fn aborted(code: Option<i32>) -> bool {
    if cfg!(windows) {
        code == Some(134)
    } else {
        code.is_none()
    }
}

/// A1: a failure returned for a bad argument is the last error, with Node's message for it;
/// A2: module code finds no last error left from an earlier call when it is entered.
#[test]
fn last_error_is_recorded_and_cleared_on_entry() {
    with_addon("last-error", None, |_, cx| {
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
    with_addon("has-own", None, |_, cx| {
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
    with_addon("delete", None, |_, cx| {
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

/// A1: the number and boolean getters check for a missing `result` before the value's type:
/// `napi_invalid_arg` (1), not `napi_number_expected` / `napi_boolean_expected`.
#[test]
fn getters_check_the_result_before_the_type() {
    with_addon("getters", None, |_, cx| {
        assert_eq!(
            eval_str(cx, "addon.getters_without_result({})"),
            "1|1|1|1|1"
        );
    });
}

/// A7: `napi_get_value_int64` answers 0 for every non-finite number, and saturates finite ones.
#[test]
fn int64_of_infinity_is_zero() {
    with_addon("int64", None, |_, cx| {
        assert_eq!(
            eval_str(
                cx,
                "[Infinity, -Infinity, NaN, 1e300, -1e300, -3.7] \
                 .map(addon.int64_of).join('|')"
            ),
            "0|0|0|9223372036854775807|-9223372036854775808|-3"
        );
    });
}

/// A8: `napi_create_bigint_words` bounds `word_count` before it reads a word.
#[test]
fn bigint_words_bound_the_word_count() {
    with_addon("bigint-words", None, |_, cx| {
        assert_eq!(
            eval_str(cx, "addon.bigint_too_big()"),
            "1|1|Invalid argument"
        );
        assert_eq!(
            eval_str(
                cx,
                "try { addon.bigint_too_long(); 'no throw' } \
                 catch (e) { `${e.name}: ${e.message}` }"
            ),
            "RangeError: Maximum BigInt size exceeded"
        );
    });
}

/// A9: `napi_create_array_with_length(SIZE_MAX)` makes an empty array, as Node's `int` cut does;
/// A10: `napi_define_class` refuses a NULL name.
#[test]
fn array_length_and_class_name_follow_node() {
    with_addon("array-class", None, |_, cx| {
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

/// A11: a reference with no count left holds a symbol weakly, as an object: it reads the symbol
/// while something holds it (always for a registered or well-known one), nothing after.
#[test]
fn weak_references_hold_symbols() {
    with_addon("weak-symbol", Some(API_10), |_, cx| {
        eval_str(
            cx,
            "globalThis.kept = Symbol('kept'); \
             globalThis.slots = [addon.ref_weak(kept), addon.ref_weak(Symbol.for('registered')), \
             addon.ref_weak(Symbol('dropped')), addon.ref_weak(Symbol.iterator)];",
        );
        cx.collect_gc();
        assert_eq!(
            eval_str(
                cx,
                "const [a, b, c, d] = slots; [addon.ref_value(a) === kept, \
                 addon.ref_value(b) === Symbol.for('registered'), typeof addon.ref_value(c), \
                 addon.ref_value(d) === Symbol.iterator].join('|')"
            ),
            "true|true|undefined|true"
        );
    });
}

/// A17: a module built for an API version below 10 may refer only to objects, functions and
/// symbols; from 10 on any value.
#[test]
fn references_follow_the_module_api_version() {
    with_addon("ref-v8", None, |_, cx| {
        assert_eq!(eval_str(cx, "addon.ref_strong(1)"), "1|1|Invalid argument");
        assert_eq!(
            eval_str(cx, "addon.ref_strong('s')"),
            "1|1|Invalid argument"
        );
        assert_eq!(eval_str(cx, "addon.ref_strong(Symbol())"), "0|0|(null)");
        assert_eq!(eval_str(cx, "addon.ref_strong(() => 1)"), "0|0|(null)");
    });
    with_addon("ref-v10", Some(API_10), |_, cx| {
        assert_eq!(eval_str(cx, "addon.ref_strong(1)"), "0|0|(null)");
        assert_eq!(eval_str(cx, "addon.ref_strong(undefined)"), "0|0|(null)");
    });
}

/// A6: what a finalizer throws is reported as uncaught, as Node's `CallFinalizer` does.
#[test]
fn finalizer_exceptions_are_uncaught() {
    with_addon("fin-throw", None, |state, cx| {
        eval_str(cx, "addon.external_throwing()");
        cx.collect_gc();
        state.poll(cx);
        assert_eq!(
            eval_str(cx, "reported.map((e) => e.message).join()"),
            "finalizer error"
        );
    });
}

/// A5: an experimental module's object finalizers run when the collection the script asked for
/// ends, before the event loop turns; what they post waits for the loop.
#[test]
fn experimental_finalizers_run_at_collection() {
    with_addon("fin-gc", Some(EXPERIMENTAL), |state, cx| {
        eval_str(cx, "addon.add_counting_finalizer({})");
        cx.collect_gc();
        state.collected(cx);
        assert_eq!(eval_str(cx, "addon.finalizer_counts()"), "1|0");
        state.poll(cx);
        assert_eq!(eval_str(cx, "addon.finalizer_counts()"), "1|1");
    });
    // A module built for a released version keeps its finalizers for the event loop.
    with_addon("fin-loop", Some(API_10), |state, cx| {
        eval_str(cx, "addon.add_counting_finalizer({})");
        cx.collect_gc();
        state.collected(cx);
        assert_eq!(eval_str(cx, "addon.finalizer_counts()"), "0|0");
        state.poll(cx);
        assert_eq!(eval_str(cx, "addon.finalizer_counts()"), "1|0");
    });
}

/// A15: the module file name is the `file://` URL of `module.filename`.
#[test]
fn module_file_name_is_a_file_url() {
    with_addon("file-name", None, |_, cx| {
        assert_eq!(
            eval_str(
                cx,
                "const f = addon.file_name(); \
                 `${f.startsWith('file:///')}|${f.endsWith('/conformance.node')}|${f.includes('\\\\')}`"
            ),
            "true|true|false"
        );
    });
    let dir = temp_dir("file-name-module");
    let path = common::compile_addon(&dir, "conformance", ADDON_C);
    let state = make_state();
    let mut context = load(&state, &path, Some(r"C:\some dir\50%\m.node"));
    assert_eq!(
        eval_str(&mut context, "addon.file_name()"),
        "file:///C:/some%20dir/50%25/m.node"
    );
    state.shutdown(&mut context);
    let _ = std::fs::remove_dir_all(&dir);
}

const NULL_INIT_C: &str = r#"
#include "verve_napi_test.h"
static napi_module null_mod = { 1, 0, __FILE__, NULL, "null_init", NULL, {0} };
#ifdef _WIN32
BOOL WINAPI DllMain(HINSTANCE h, DWORD reason, LPVOID r) {
  (void)h; (void)r;
  if (reason == DLL_PROCESS_ATTACH) NAPI_CALL(napi_module_register, &null_mod);
  return TRUE;
}
#else
__attribute__((constructor)) static void register_null(void) {
  NAPI_CALL(napi_module_register, &null_mod);
}
#endif
"#;

const NO_REGISTRATION_C: &str = r#"
#include "verve_napi_test.h"
NAPI_EXPORT int not_an_addon = 1;
"#;

const TOO_NEW_C: &str = r#"
#include "verve_napi_test.h"
NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  (void)env;
  return exports;
}
NAPI_EXPORT int32_t node_api_module_get_api_version_v1(void) { return 11; }
"#;

/// A16, A17: a module with no entry point, one that never registers, and one built for a later
/// API version fail with Node's errors.
#[test]
fn modules_that_cannot_load_fail_as_in_node() {
    assert_eq!(
        load_error("null-init", NULL_INIT_C),
        "undefined|Module has no declared entry point."
    );
    assert_eq!(
        load_error("no-register", NO_REGISTRATION_C),
        "ERR_DLOPEN_FAILED|Module did not self-register: '<path>'."
    );
    let too_new = load_error("too-new", TOO_NEW_C);
    let suffix = " requires Node-API version 11, but this version of Node.js only supports \
                  version 10 add-ons.";
    let too_new_ok = if cfg!(windows) {
        too_new.starts_with("undefined|file:///")
            && too_new.ends_with(&format!("/broken.node{suffix}"))
    } else {
        too_new == format!("undefined|file://<path>{suffix}")
    };
    assert!(too_new_ok, "{too_new}");
}

/// The child side of [`run_child`]: a scenario that ends the process, or whose finalizers write
/// to stderr as the env ends. Does nothing in a normal test run.
#[test]
fn fatal_child() {
    let Ok(scenario) = std::env::var(CHILD_VAR) else {
        return;
    };
    match scenario.as_str() {
        "fatal_error" => with_addon("child-fatal", None, |_, cx| {
            eval_str(cx, "addon.fatal()");
        }),
        "gc_access" => with_addon("child-gc", Some(EXPERIMENTAL), |state, cx| {
            eval_str(cx, "addon.add_js_finalizer({})");
            cx.collect_gc();
            state.collected(cx);
        }),
        "teardown" => {
            with_addon("child-teardown", None, |_, cx| {
                eval_str(cx, "globalThis.kept = {}; addon.teardown_setup(kept)");
            });
            return;
        }
        _ => {}
    }
    panic!("the scenario {scenario} should have ended the process");
}

/// A finalizer run as the env ends still finds the instance data, whose own finalizer runs
/// last, as in Node (node's js-native-api/6_object_wrap does `*data += 1` in its destructor).
/// Instance data the module replaced is never finalized: Node only drops it.
#[test]
fn instance_data_is_finalized_last_at_teardown() {
    let (code, stderr) = run_child("teardown");
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains("replaced instance data finalized"),
        "{stderr}"
    );
    let object = stderr.find("object finalizer: instance data set");
    let data = stderr.find("instance data finalized after 1");
    assert!(
        object.is_some() && data.is_some() && object < data,
        "{stderr}"
    );
}

/// A14: `napi_fatal_error` prints Node's `FATAL ERROR: <location> <message>` and aborts as Node
/// does (exit code 134 on Windows).
#[test]
fn fatal_error_prints_node_text_and_aborts() {
    let (code, stderr) = run_child("fatal_error");
    assert!(aborted(code), "exit code {code:?}, stderr: {stderr}");
    assert!(
        stderr.contains("FATAL ERROR: test_fatal::Test fatal message"),
        "{stderr}"
    );
}

/// A5: a finalizer an experimental module runs from the collector may not call into the
/// engine; doing so is Node's fatal error.
#[test]
fn gc_finalizer_calling_the_engine_is_fatal() {
    let (code, stderr) = run_child("gc_access");
    assert!(aborted(code), "exit code {code:?}, stderr: {stderr}");
    assert!(
        stderr.contains("FATAL ERROR: Finalizer is calling a function that may affect GC state."),
        "{stderr}"
    );
}

/// A18, A19: an aborting release closes the function while another thread still holds it: the
/// finalizer runs, items left are handed back with no env, and the other holder's later calls
/// get `napi_closing` (counting it as gone), then `napi_invalid_arg`. A `ref` of the closed
/// function keeps nothing alive.
#[test]
fn tsfn_abort_closes_while_others_hold_it() {
    with_addon("tsfn-abort", None, |state, cx| {
        eval_str(cx, "addon.tsfn_abort_held()");
        state.poll(cx);
        assert_eq!(eval_str(cx, "addon.tsfn_counts()"), "0|2|1");
        assert_eq!(eval_str(cx, "addon.tsfn_ref_closed()"), "0");
        assert!(
            !state.has_active(),
            "a closed function keeps the isolate alive"
        );
        assert_eq!(eval_str(cx, "addon.tsfn_late_calls()"), "16|1");
    });
}

/// A17: what a thread-safe function's call leaves uncaught is uncaught from Node-API 10 on;
/// below it, only the DEP0168 warning is emitted (without the policy flag).
#[test]
fn tsfn_exceptions_follow_the_uncaught_policy() {
    let throw_once = "globalThis.warnings = []; \
        globalThis.process = { emitWarning: (...a) => warnings.push(a.join('|')) }; \
        addon.tsfn_call_once(() => { throw new Error('callback error'); });";
    with_addon("tsfn-v8", None, |state, cx| {
        eval_str(cx, throw_once);
        state.poll(cx);
        assert_eq!(eval_str(cx, "reported.length"), "0");
        assert_eq!(
            eval_str(cx, "warnings.join()"),
            "Uncaught N-API callback exception detected, please run node with option \
             --force-node-api-uncaught-exceptions-policy=true to handle those exceptions \
             properly.|DeprecationWarning|DEP0168"
        );
    });
    with_addon("tsfn-v10", Some(API_10), |state, cx| {
        eval_str(cx, throw_once);
        state.poll(cx);
        assert_eq!(
            eval_str(
                cx,
                "reported.map((e) => e.message).join() + '|' + warnings.length"
            ),
            "callback error|0"
        );
    });
}

/// A12: an external string is zero-copy (`copied == false`), so its finalizer is deferred until
/// the string is dropped and polled.
#[test]
fn external_strings_are_zero_copy_and_finalized_after_drop() {
    with_addon("ext-string", None, |state, cx| {
        assert_eq!(eval_str(cx, "addon.external_string()"), "0|0");
        state.poll(cx);
        assert_eq!(eval_str(cx, "addon.external_string_freed_count()"), "1");
    });
}

/// A13: an external buffer over no memory is detached, and its finalizer still runs, on a later
/// turn.
#[test]
fn external_buffers_over_no_memory_are_detached() {
    with_addon("null-buffer", None, |state, cx| {
        assert_eq!(
            eval_str(
                cx,
                "const ab = addon.null_arraybuffer(); const b = addon.null_buffer(); \
                 [ab instanceof ArrayBuffer, ab.byteLength, ab.detached, b.length, \
                 b.buffer.detached, addon.null_freed_count()].join('|')"
            ),
            "true|0|true|0|true|0"
        );
        state.poll(cx);
        assert_eq!(eval_str(cx, "addon.null_freed_count()"), "2");
    });
}

const MULTI_ISOLATE_AND_THREAD_C: &str = r#"
#include "verve_napi_test.h"
#include <stdlib.h>

typedef struct {
  int32_t value;
  int32_t finalized_slot;
} PerIsolate;

static volatile int32_t g_finalized = 0;

static void free_instance_data(napi_env env, void* data, void* hint) {
  (void)env;
  (void)hint;
  g_finalized += 1;
  free(data);
}

static napi_value set_and_inc(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  int32_t delta = 1;
  if (argc >= 1) {
    NAPI_CALL(napi_get_value_int32, env, argv[0], &delta);
  }
  PerIsolate* inst = NULL;
  NAPI_CALL(napi_get_instance_data, env, (void**)&inst);
  inst->value += delta;
  napi_value out;
  NAPI_CALL(napi_create_int32, env, inst->value, &out);
  return out;
}

typedef struct {
  napi_env env;
  napi_status s_create_i32;
  napi_status s_get_undef;
  napi_status s_get_inst;
  napi_status s_pending;
} CrossThreadArgs;

static void illegal_worker(void* arg) {
  CrossThreadArgs* a = (CrossThreadArgs*)arg;
  napi_value v = NULL;
  void* inst = NULL;
  bool pending = false;
  a->s_create_i32 = NAPI_CALL(napi_create_int32, a->env, 7, &v);
  a->s_get_undef = NAPI_CALL(napi_get_undefined, a->env, &v);
  a->s_get_inst = NAPI_CALL(napi_get_instance_data, a->env, &inst);
  a->s_pending = NAPI_CALL(napi_is_exception_pending, a->env, &pending);
}

static napi_value probe_cross_thread(napi_env env, napi_callback_info info) {
  (void)info;
  CrossThreadArgs a = { env, napi_ok, napi_ok, napi_ok, napi_ok };
  unsigned char tid[32] = { 0 };
  NAPI_CALL(uv_thread_create, tid, illegal_worker, &a);
  NAPI_CALL(uv_thread_join, tid);
  int32_t all_generic_failure =
    (a.s_create_i32 == napi_generic_failure &&
     a.s_get_undef == napi_generic_failure &&
     a.s_get_inst == napi_generic_failure &&
     a.s_pending == napi_generic_failure) ? 1 : 0;
  napi_value out;
  NAPI_CALL(napi_create_int32, env, all_generic_failure, &out);
  return out;
}

NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  PerIsolate* inst = (PerIsolate*)calloc(1, sizeof(PerIsolate));
  NAPI_CALL(napi_set_instance_data, env, inst, free_instance_data, NULL);
  napi_value f1, f2;
  NAPI_CALL(napi_create_function, env, "inc", NAPI_AUTO_LENGTH, set_and_inc, NULL, &f1);
  NAPI_CALL(napi_create_function, env, "probeCrossThread", NAPI_AUTO_LENGTH, probe_cross_thread, NULL, &f2);
  NAPI_CALL(napi_set_named_property, env, exports, "inc", f1);
  NAPI_CALL(napi_set_named_property, env, exports, "probeCrossThread", f2);
  return exports;
}
"#;

#[test]
fn multiple_isolates_reuse_one_addon_with_isolated_instance_data() {
    let dir = temp_dir("multi-isolate");
    let Some(path) = common::try_compile_addon(&dir, "multi_iso", MULTI_ISOLATE_AND_THREAD_C)
    else {
        return;
    };

    // Load the same `.node` concurrently across three independent isolate threads and verify each
    // isolate retains private `napi_set_instance_data` even after peers shut down.
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let mut handles = Vec::new();
    for id in 1i32..=3 {
        let addon_path = path.clone();
        let sync = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let state = make_state();
            let mut cx = load(&state, &addon_path, None);
            assert_eq!(
                eval_str(&mut cx, &format!("addon.inc({id})")),
                id.to_string()
            );
            sync.wait();
            if id == 1 {
                // Shut down isolate 1 while isolates 2 and 3 keep calling into the same `.node`.
                state.shutdown(&mut cx);
                sync.wait();
            } else {
                sync.wait();
                let next = eval_str(&mut cx, &format!("addon.inc({})", id * 10));
                assert_eq!(next, (id + id * 10).to_string());
                state.shutdown(&mut cx);
            }
        }));
    }
    for h in handles {
        h.join().expect("isolate thread completed cleanly");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cross_thread_napi_calls_return_generic_failure_without_corrupting_env() {
    let dir = temp_dir("cross-thread");
    let Some(path) = common::try_compile_addon(&dir, "xthread", MULTI_ISOLATE_AND_THREAD_C) else {
        return;
    };
    let state = make_state();
    let mut cx = load(&state, &path, None);
    assert_eq!(eval_str(&mut cx, "addon.probeCrossThread()"), "1");
    // Owner thread continues functioning normally after rejected off-thread calls.
    assert_eq!(eval_str(&mut cx, "addon.inc(5)"), "5");
    state.shutdown(&mut cx);
    let _ = std::fs::remove_dir_all(&dir);
}
