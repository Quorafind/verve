//! Stage A integration tests: real compiled C `.node` addons exercising modern and legacy
//! registration, handle scopes, primitives, strings, objects, properties, functions, classes,
//! and error/exception propagation.

mod common;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use boa_engine::{Context, JsObject, JsValue, Source, js_string};
use verve_napi::{HostCallbacks, NapiState};

fn make_state() -> NapiState {
    NapiState::new(Arc::new(HostCallbacks {
        wake: Arc::new(|| {}),
        report_exception: |_cx, _val| {},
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

fn eval_str(context: &mut Context, code: &str) -> String {
    let val = context
        .eval(Source::from_bytes(code))
        .expect("eval succeeded");
    val.to_string(context)
        .expect("to_string")
        .to_std_string_escaped()
}

const MODERN_P0_C: &str = r#"
#include "verve_napi_test.h"

static napi_value add_fn(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  void* data = NULL;
  if (NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, &data) != napi_ok) return NULL;
  int32_t a = 0, b = 0;
  if (NAPI_CALL(napi_get_value_int32, env, argv[0], &a) != napi_ok) {
    NAPI_CALL(napi_throw_type_error, env, "ERR_BAD_ARG", "expected int32");
    return NULL;
  }
  if (NAPI_CALL(napi_get_value_int32, env, argv[1], &b) != napi_ok) {
    NAPI_CALL(napi_throw_type_error, env, "ERR_BAD_ARG", "expected int32");
    return NULL;
  }
  int32_t bias = (int32_t)(intptr_t)data;
  napi_value out;
  NAPI_CALL(napi_create_int32, env, a + b + bias, &out);
  return out;
}

static napi_value strings_fn(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);

  size_t utf8_len = 0;
  NAPI_CALL(napi_get_value_string_utf8, env, argv[0], NULL, 0, &utf8_len);
  char buf[128];
  size_t copied = 0;
  NAPI_CALL(napi_get_value_string_utf8, env, argv[0], buf, sizeof(buf), &copied);

  size_t utf16_len = 0;
  NAPI_CALL(napi_get_value_string_utf16, env, argv[0], NULL, 0, &utf16_len);
  uint16_t u16[128];
  size_t u16_copied = 0;
  NAPI_CALL(napi_get_value_string_utf16, env, argv[0], u16, 128, &u16_copied);

  napi_value obj;
  NAPI_CALL(napi_create_object, env, &obj);

  napi_value v_utf8, v_utf16, v_latin1, v_u8len, v_u16len;
  NAPI_CALL(napi_create_string_utf8, env, buf, copied, &v_utf8);
  NAPI_CALL(napi_create_string_utf16, env, u16, u16_copied, &v_utf16);
  const char latin1_bytes[3] = { 'A', (char)0xE9, '!' };
  NAPI_CALL(napi_create_string_latin1, env, latin1_bytes, 3, &v_latin1);
  NAPI_CALL(napi_create_uint32, env, (uint32_t)utf8_len, &v_u8len);
  NAPI_CALL(napi_create_uint32, env, (uint32_t)utf16_len, &v_u16len);

  NAPI_CALL(napi_set_named_property, env, obj, "utf8", v_utf8);
  NAPI_CALL(napi_set_named_property, env, obj, "utf16", v_utf16);
  NAPI_CALL(napi_set_named_property, env, obj, "latin1", v_latin1);
  NAPI_CALL(napi_set_named_property, env, obj, "utf8Len", v_u8len);
  NAPI_CALL(napi_set_named_property, env, obj, "utf16Len", v_u16len);
  return obj;
}

static napi_value scopes_fn(napi_env env, napi_callback_info info) {
  (void)info;
  napi_escapable_handle_scope esc;
  NAPI_CALL(napi_open_escapable_handle_scope, env, &esc);

  napi_handle_scope inner;
  NAPI_CALL(napi_open_handle_scope, env, &inner);
  for (int i = 0; i < 64; i++) {
    napi_value tmp;
    NAPI_CALL(napi_create_int32, env, i, &tmp);
  }
  NAPI_CALL(napi_close_handle_scope, env, inner);

  napi_value val, escaped;
  NAPI_CALL(napi_create_string_utf8, env, "escaped-ok", NAPI_AUTO_LENGTH, &val);
  NAPI_CALL(napi_escape_handle, env, esc, val, &escaped);
  napi_status twice = NAPI_CALL(napi_escape_handle, env, esc, val, &escaped);
  NAPI_CALL(napi_close_escapable_handle_scope, env, esc);

  if (twice != napi_escape_called_twice) {
    NAPI_CALL(napi_throw_error, env, "ERR_SCOPE", "expected escape_called_twice");
    return NULL;
  }
  return escaped;
}

/* node-addon-api's common shape: `Napi::HandleScope scope(env)` first, then return a value made
   inside it. V8 keeps the closed scope's slot until something else takes it (node-pty does this). */
static napi_value closed_scope_return_fn(napi_env env, napi_callback_info info) {
  (void)info;
  napi_handle_scope scope;
  napi_value obj, num;
  NAPI_CALL(napi_open_handle_scope, env, &scope);
  NAPI_CALL(napi_create_object, env, &obj);
  NAPI_CALL(napi_create_int32, env, 42, &num);
  NAPI_CALL(napi_set_named_property, env, obj, "pty", num);
  NAPI_CALL(napi_close_handle_scope, env, scope);
  return obj;
}

static napi_value call_cb_fn(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  napi_value recv;
  NAPI_CALL(napi_get_undefined, env, &recv);
  napi_value res;
  napi_status st = NAPI_CALL(napi_call_function, env, recv, argv[0], 1, &argv[1], &res);
  if (st == napi_pending_exception) {
    bool pending = false;
    NAPI_CALL(napi_is_exception_pending, env, &pending);
    napi_value caught;
    NAPI_CALL(napi_get_and_clear_last_exception, env, &caught);
    bool is_err = false;
    NAPI_CALL(napi_is_error, env, caught, &is_err);
    napi_value out;
    NAPI_CALL(napi_create_object, env, &out);
    napi_value b1, b2;
    NAPI_CALL(napi_get_boolean, env, pending, &b1);
    NAPI_CALL(napi_get_boolean, env, is_err, &b2);
    NAPI_CALL(napi_set_named_property, env, out, "pending", b1);
    NAPI_CALL(napi_set_named_property, env, out, "isError", b2);
    NAPI_CALL(napi_set_named_property, env, out, "caught", caught);
    return out;
  }
  return res;
}

static napi_value counter_ctor(napi_env env, napi_callback_info info) {
  napi_value new_target;
  NAPI_CALL(napi_get_new_target, env, info, &new_target);
  if (!new_target) {
    NAPI_CALL(napi_throw_type_error, env, NULL, "Counter must be called with new");
    return NULL;
  }
  size_t argc = 1;
  napi_value argv[1];
  napi_value self;
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, &self, NULL);
  int32_t init = 0;
  if (argc >= 1) {
    NAPI_CALL(napi_get_value_int32, env, argv[0], &init);
  }
  napi_value v;
  NAPI_CALL(napi_create_int32, env, init, &v);
  NAPI_CALL(napi_set_named_property, env, self, "_value", v);
  return self;
}

static napi_value counter_inc(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  napi_value self;
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, &self, NULL);
  napi_value cur;
  NAPI_CALL(napi_get_named_property, env, self, "_value", &cur);
  int32_t n = 0, delta = 1;
  NAPI_CALL(napi_get_value_int32, env, cur, &n);
  if (argc >= 1) NAPI_CALL(napi_get_value_int32, env, argv[0], &delta);
  napi_value next;
  NAPI_CALL(napi_create_int32, env, n + delta, &next);
  NAPI_CALL(napi_set_named_property, env, self, "_value", next);
  return next;
}

static napi_value counter_get_value(napi_env env, napi_callback_info info) {
  napi_value self;
  size_t argc = 0;
  NAPI_CALL(napi_get_cb_info, env, info, &argc, NULL, &self, NULL);
  napi_value cur;
  NAPI_CALL(napi_get_named_property, env, self, "_value", &cur);
  return cur;
}

static napi_value counter_static_tag(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value s;
  NAPI_CALL(napi_create_string_utf8, env, "CounterClass", NAPI_AUTO_LENGTH, &s);
  return s;
}

static napi_value version_info_fn(napi_env env, napi_callback_info info) {
  (void)info;
  uint32_t napi_ver = 0;
  const napi_node_version* node_ver = NULL;
  NAPI_CALL(napi_get_version, env, &napi_ver);
  NAPI_CALL(napi_get_node_version, env, &node_ver);

  napi_value obj, v1, v2, v3;
  NAPI_CALL(napi_create_object, env, &obj);
  NAPI_CALL(napi_create_uint32, env, napi_ver, &v1);
  NAPI_CALL(napi_create_uint32, env, node_ver->major, &v2);
  NAPI_CALL(napi_create_string_utf8, env, node_ver->release, NAPI_AUTO_LENGTH, &v3);
  NAPI_CALL(napi_set_named_property, env, obj, "napi", v1);
  NAPI_CALL(napi_set_named_property, env, obj, "major", v2);
  NAPI_CALL(napi_set_named_property, env, obj, "release", v3);
  return obj;
}

static napi_value run_script_fn(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  napi_value out;
  if (NAPI_CALL(napi_run_script, env, argv[0], &out) != napi_ok) return NULL;
  return out;
}

static napi_value freeze_seal_fn(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  NAPI_CALL(napi_object_freeze, env, argv[0]);
  NAPI_CALL(napi_object_seal, env, argv[1]);
  napi_value ok;
  NAPI_CALL(napi_get_boolean, env, true, &ok);
  return ok;
}

NAPI_EXPORT int32_t node_api_module_get_api_version_v1(void) {
  return 10;
}

NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  napi_value fn_add;
  NAPI_CALL(napi_create_function, env, "addWithBias", NAPI_AUTO_LENGTH, add_fn, (void*)(intptr_t)10, &fn_add);
  NAPI_CALL(napi_set_named_property, env, exports, "addWithBias", fn_add);

  napi_property_descriptor props[] = {
    { "strings", NULL, strings_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "scopes", NULL, scopes_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "closed", NULL, closed_scope_return_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "callCb", NULL, call_cb_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "versionInfo", NULL, version_info_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "runScript", NULL, run_script_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "freezeSeal", NULL, freeze_seal_fn, NULL, NULL, NULL, napi_default_method, NULL },
  };
  NAPI_CALL(napi_define_properties, env, exports, sizeof(props) / sizeof(props[0]), props);

  napi_property_descriptor cls_props[] = {
    { "inc", NULL, counter_inc, NULL, NULL, NULL, napi_default_method, NULL },
    { "value", NULL, NULL, counter_get_value, NULL, NULL, napi_default_jsproperty, NULL },
    { "tag", NULL, counter_static_tag, NULL, NULL, NULL, (napi_property_attributes)(napi_static | napi_default_method), NULL },
  };
  napi_value counter_cls;
  NAPI_CALL(napi_define_class, env, "Counter", NAPI_AUTO_LENGTH, counter_ctor, NULL,
            sizeof(cls_props) / sizeof(cls_props[0]), cls_props, &counter_cls);
  NAPI_CALL(napi_set_named_property, env, exports, "Counter", counter_cls);

  return exports;
}
"#;

const LEGACY_P0_C: &str = r#"
#include "verve_napi_test.h"

static napi_value init_legacy(napi_env env, napi_value exports) {
  (void)exports;
  napi_value replacement, greeting;
  NAPI_CALL(napi_create_object, env, &replacement);
  NAPI_CALL(napi_create_string_utf8, env, "from-legacy-ctor", NAPI_AUTO_LENGTH, &greeting);
  NAPI_CALL(napi_set_named_property, env, replacement, "greeting", greeting);
  return replacement;
}

static napi_module legacy_mod = {
  1,
  0,
  __FILE__,
  init_legacy,
  "p0_legacy",
  NULL,
  {0}
};

#ifdef _WIN32
BOOL WINAPI DllMain(HINSTANCE hinst, DWORD reason, LPVOID reserved) {
  (void)hinst;
  (void)reserved;
  if (reason == DLL_PROCESS_ATTACH) {
    NAPI_CALL(napi_module_register, &legacy_mod);
  }
  return TRUE;
}
#else
__attribute__((constructor)) static void register_legacy(void) {
  NAPI_CALL(napi_module_register, &legacy_mod);
}
#endif
"#;

fn load_addon_into_global(state: &NapiState, context: &mut Context, addon_path: &std::path::Path) {
    let proto = context.intrinsics().constructors().object().prototype();
    let module = JsObject::with_object_proto_in(proto.clone(), context.heap_mut());
    let exports = JsObject::with_object_proto_in(proto, context.heap_mut());
    module
        .set(js_string!("exports"), exports.clone(), false, context)
        .expect("set exports");
    state
        .load_addon(context, addon_path, &module, &exports, 0)
        .expect("load modern addon");
    let loaded_exports = module
        .get(js_string!("exports"), context)
        .expect("get exports");
    context
        .global_object()
        .set(js_string!("addon"), loaded_exports, false, context)
        .expect("set global addon");
}

#[test]
fn modern_p0_addon_covers_values_strings_objects_functions_classes_and_errors() {
    let dir = temp_dir("p0-modern");
    let addon_path = common::compile_addon(&dir, "p0_modern", MODERN_P0_C);

    let mut context = Context::default();
    let state = make_state();
    load_addon_into_global(&state, &mut context, &addon_path);

    // Arithmetic + closure data + typed error on invalid arg
    assert_eq!(eval_str(&mut context, "addon.addWithBias(15, 17)"), "42");
    assert_eq!(
        eval_str(
            &mut context,
            "(() => { try { addon.addWithBias('bad', 1); return 'no'; } catch (e) { return e.name + ':' + e.code; } })()"
        ),
        "TypeError:ERR_BAD_ARG"
    );

    // UTF-8, UTF-16, Latin-1 strings (including emoji surrogate pair)
    assert_eq!(
        eval_str(
            &mut context,
            "const s = addon.strings('héllo🚀'); [s.utf8, s.utf16, s.latin1, s.utf8Len, s.utf16Len].join('|')"
        ),
        "héllo🚀|héllo🚀|Aé!|10|7"
    );

    // Handle scopes, escape_called_twice, and a value returned from a closed scope (V8's slot)
    assert_eq!(
        eval_str(&mut context, "addon.scopes() + addon.closed().pty"),
        "escaped-ok42"
    );

    // Callback invocation + exception capture and clearing
    assert_eq!(
        eval_str(&mut context, "addon.callCb((x) => x * 3, 14)"),
        "42"
    );
    assert_eq!(
        eval_str(
            &mut context,
            "const r = addon.callCb(() => { throw new RangeError('boom'); }, 0); [r.pending, r.isError, r.caught.name, r.caught.message].join('|')"
        ),
        "true|true|RangeError|boom"
    );

    // define_class: constructor, new.target guard, prototype methods, getters, static methods, instanceof
    assert_eq!(
        eval_str(
            &mut context,
            "const c = new addon.Counter(5); [c instanceof addon.Counter, c.value, c.inc(3), c.value, addon.Counter.tag()].join('|')"
        ),
        "true|5|8|8|CounterClass"
    );
    assert_eq!(
        eval_str(
            &mut context,
            "(() => { try { addon.Counter(1); return 'no'; } catch (e) { return e.name; } })()"
        ),
        "TypeError"
    );

    // Version info, run_script, freeze/seal
    assert_eq!(
        eval_str(
            &mut context,
            "const v = addon.versionInfo(); [v.napi, v.major >= 20, v.release].join('|')"
        ),
        "10|true|node"
    );
    assert_eq!(eval_str(&mut context, "addon.runScript('6 * 7')"), "42");
    assert_eq!(
        eval_str(
            &mut context,
            "const a = {x:1}, b = {y:2}; addon.freezeSeal(a, b); [Object.isFrozen(a), Object.isSealed(b)].join('|')"
        ),
        "true|true"
    );

    state.shutdown(&mut context);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_napi_module_register_constructor_loads_and_replaces_exports() {
    let dir = temp_dir("p0-legacy");
    let addon_path = common::compile_addon(&dir, "p0_legacy", LEGACY_P0_C);

    let mut context = Context::default();
    let state = make_state();
    let proto = context.intrinsics().constructors().object().prototype();
    let module = JsObject::with_object_proto_in(proto.clone(), context.heap_mut());
    let exports = JsObject::with_object_proto_in(proto, context.heap_mut());
    module
        .set(js_string!("exports"), exports.clone(), false, &mut context)
        .expect("set exports");

    state
        .load_addon(&mut context, &addon_path, &module, &exports, 0)
        .expect("load legacy addon");

    let loaded: JsValue = module
        .get(js_string!("exports"), &mut context)
        .expect("get exports");
    context
        .global_object()
        .set(js_string!("legacy"), loaded, false, &mut context)
        .expect("set global");

    assert_eq!(
        eval_str(&mut context, "legacy.greeting"),
        "from-legacy-ctor"
    );

    // Loading the same library into a second isolate reuses the cached OS handle and runs init
    // again for the new isolate's NapiEnv.
    let mut context2 = Context::default();
    let state2 = make_state();
    let proto2 = context2.intrinsics().constructors().object().prototype();
    let module2 = JsObject::with_object_proto_in(proto2.clone(), context2.heap_mut());
    let exports2 = JsObject::with_object_proto_in(proto2, context2.heap_mut());
    module2
        .set(
            js_string!("exports"),
            exports2.clone(),
            false,
            &mut context2,
        )
        .expect("set exports2");
    state2
        .load_addon(&mut context2, &addon_path, &module2, &exports2, 0)
        .expect("load legacy addon in second isolate");
    let loaded2 = module2
        .get(js_string!("exports"), &mut context2)
        .expect("get exports2");
    context2
        .global_object()
        .set(js_string!("legacy"), loaded2, false, &mut context2)
        .expect("set global2");
    assert_eq!(
        eval_str(&mut context2, "legacy.greeting"),
        "from-legacy-ctor"
    );

    state.shutdown(&mut context);
    state2.shutdown(&mut context2);
    let _ = std::fs::remove_dir_all(&dir);
}
