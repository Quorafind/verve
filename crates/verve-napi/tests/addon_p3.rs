//! Stage D integration tests: zero-copy external ArrayBuffer & Buffer backing memory
//! (bidirectional visibility, pointer identity, subarray lifetime safety, transfer/detach) and
//! Node-API v9/v10 P3 APIs.

mod common;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use boa_engine::{Context, JsObject, Source, js_string};
use verve_napi::{HostCallbacks, NapiState};

const P3_ADDON_C: &str = r#"
#include "verve_napi_test.h"
#include <stdlib.h>

static uint8_t* g_ab_mem = NULL;
static uint8_t* g_buf_mem = NULL;
static int32_t g_ab_freed = 0;
static int32_t g_buf_freed = 0;
static int32_t g_posted_count = 0;
static int32_t g_ext_str_freed = 0;

static void free_ab(napi_env env, void* data, void* hint) {
  (void)env;
  (void)hint;
  g_ab_freed += 1;
  if (data == g_ab_mem) g_ab_mem = NULL;
  free(data);
}

static void free_buf(napi_env env, void* data, void* hint) {
  (void)env;
  (void)hint;
  g_buf_freed += 1;
  if (data == g_buf_mem) g_buf_mem = NULL;
  free(data);
}

static void posted_fin(napi_env env, void* data, void* hint) {
  (void)env;
  g_posted_count += (int32_t)(intptr_t)data + (int32_t)(intptr_t)hint;
}

static void ext_str_fin(napi_env env, void* data, void* hint) {
  (void)env;
  (void)hint;
  g_ext_str_freed += 1;
  free(data);
}

static napi_value make_ext_ab(napi_env env, napi_callback_info info) {
  (void)info;
  g_ab_mem = (uint8_t*)malloc(8);
  for (int i = 0; i < 8; i++) g_ab_mem[i] = (uint8_t)(10 + i);
  napi_value ab;
  NAPI_CALL(napi_create_external_arraybuffer, env, g_ab_mem, 8, free_ab, NULL, &ab);
  void* ptr = NULL;
  size_t len = 0;
  NAPI_CALL(napi_get_arraybuffer_info, env, ab, &ptr, &len);
  if (ptr != (void*)g_ab_mem || len != 8) {
    NAPI_CALL(napi_throw_error, env, "ERR_PTR", "external ArrayBuffer pointer mismatch");
    return NULL;
  }
  return ab;
}

static napi_value mutate_and_read_ab(napi_env env, napi_callback_info info) {
  (void)info;
  // Read byte written by JS at index 0, and write 0x77 to index 7 from C.
  int32_t seen_from_js = g_ab_mem ? (int32_t)g_ab_mem[0] : -1;
  if (g_ab_mem) g_ab_mem[7] = 0x77;
  napi_value v;
  NAPI_CALL(napi_create_int32, env, seen_from_js, &v);
  return v;
}

static napi_value make_ext_buf(napi_env env, napi_callback_info info) {
  (void)info;
  g_buf_mem = (uint8_t*)malloc(6);
  memcpy(g_buf_mem, "ABCDEF", 6);
  napi_value buf;
  NAPI_CALL(napi_create_external_buffer, env, 6, g_buf_mem, free_buf, NULL, &buf);
  void* ptr = NULL;
  size_t len = 0;
  NAPI_CALL(napi_get_buffer_info, env, buf, &ptr, &len);
  if (ptr != (void*)g_buf_mem || len != 6) {
    NAPI_CALL(napi_throw_error, env, "ERR_PTR", "external Buffer pointer mismatch");
    return NULL;
  }
  return buf;
}

static napi_value read_buf_raw(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value s;
  if (!g_buf_mem) {
    NAPI_CALL(napi_create_string_utf8, env, "freed", NAPI_AUTO_LENGTH, &s);
  } else {
    NAPI_CALL(napi_create_string_utf8, env, (const char*)g_buf_mem, 6, &s);
  }
  return s;
}

static napi_value test_v10_apis(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value out;
  NAPI_CALL(napi_create_object, env, &out);

  // node_api_symbol_for
  napi_value sym;
  NAPI_CALL(node_api_symbol_for, env, "verve.global.sym", NAPI_AUTO_LENGTH, &sym);
  NAPI_CALL(napi_set_named_property, env, out, "sym", sym);

  // node_api_create_property_key_{utf8,latin1,utf16}
  napi_value k_utf8, k_latin1, k_utf16, v1, v2, v3;
  NAPI_CALL(node_api_create_property_key_utf8, env, "kUtf8", NAPI_AUTO_LENGTH, &k_utf8);
  const char lat[3] = { 'k', (char)0xE9, 'y' };
  NAPI_CALL(node_api_create_property_key_latin1, env, lat, 3, &k_latin1);
  const uint16_t u16[3] = { 'u', '1', '6' };
  NAPI_CALL(node_api_create_property_key_utf16, env, u16, 3, &k_utf16);
  NAPI_CALL(napi_create_int32, env, 1, &v1);
  NAPI_CALL(napi_create_int32, env, 2, &v2);
  NAPI_CALL(napi_create_int32, env, 3, &v3);
  NAPI_CALL(napi_set_property, env, out, k_utf8, v1);
  NAPI_CALL(napi_set_property, env, out, k_latin1, v2);
  NAPI_CALL(napi_set_property, env, out, k_utf16, v3);

  // node_api_post_finalizer
  NAPI_CALL(node_api_post_finalizer, env, posted_fin, (void*)(intptr_t)20, (void*)(intptr_t)22);

  // node_api_create_external_string_{latin1,utf16}
  char* ext_lat = (char*)malloc(4);
  memcpy(ext_lat, "Hi!", 4);
  bool copied_lat = false;
  napi_value s_lat;
  NAPI_CALL(node_api_create_external_string_latin1, env, ext_lat, 3, ext_str_fin, NULL, &s_lat, &copied_lat);

  uint16_t* ext_u16 = (uint16_t*)malloc(4 * sizeof(uint16_t));
  ext_u16[0] = 'O'; ext_u16[1] = 'K'; ext_u16[2] = '!'; ext_u16[3] = 0;
  bool copied_u16 = true;
  napi_value s_u16;
  NAPI_CALL(node_api_create_external_string_utf16, env, ext_u16, NAPI_AUTO_LENGTH, ext_str_fin, NULL, &s_u16, &copied_u16);

  // node_api_get_module_file_name
  const char* fname = NULL;
  NAPI_CALL(node_api_get_module_file_name, env, &fname);
  napi_value v_fname, v_copied;
  NAPI_CALL(napi_create_string_utf8, env, fname ? fname : "", NAPI_AUTO_LENGTH, &v_fname);
  NAPI_CALL(napi_get_boolean, env, copied_lat || copied_u16, &v_copied);

  NAPI_CALL(napi_set_named_property, env, out, "extLat", s_lat);
  NAPI_CALL(napi_set_named_property, env, out, "extU16", s_u16);
  NAPI_CALL(napi_set_named_property, env, out, "copied", v_copied);
  NAPI_CALL(napi_set_named_property, env, out, "filename", v_fname);
  return out;
}

/* bufFromAb(ab, offset, length): the Buffer, a thrown RangeError, or the failing status. */
static napi_value buf_from_ab(napi_env env, napi_callback_info info) {
  size_t argc = 3;
  napi_value argv[3], out;
  uint32_t off, len;
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  NAPI_CALL(napi_get_value_uint32, env, argv[1], &off);
  NAPI_CALL(napi_get_value_uint32, env, argv[2], &len);
  napi_status st = NAPI_CALL(node_api_create_buffer_from_arraybuffer, env, argv[0], off, len, &out);
  if (st == napi_ok) return out;
  bool pending = false;
  NAPI_CALL(napi_is_exception_pending, env, &pending);
  if (pending) return NULL;
  NAPI_CALL(napi_create_int32, env, (int32_t)st, &out);
  return out;
}

static napi_value counters_fn(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value obj, v1, v2, v3, v4;
  NAPI_CALL(napi_create_object, env, &obj);
  NAPI_CALL(napi_create_int32, env, g_ab_freed, &v1);
  NAPI_CALL(napi_create_int32, env, g_buf_freed, &v2);
  NAPI_CALL(napi_create_int32, env, g_posted_count, &v3);
  NAPI_CALL(napi_create_int32, env, g_ext_str_freed, &v4);
  NAPI_CALL(napi_set_named_property, env, obj, "abFreed", v1);
  NAPI_CALL(napi_set_named_property, env, obj, "bufFreed", v2);
  NAPI_CALL(napi_set_named_property, env, obj, "posted", v3);
  NAPI_CALL(napi_set_named_property, env, obj, "extStrFreed", v4);
  return obj;
}

NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  napi_property_descriptor props[] = {
    { "makeExtAb", NULL, make_ext_ab, NULL, NULL, NULL, napi_default_method, NULL },
    { "mutateAndReadAb", NULL, mutate_and_read_ab, NULL, NULL, NULL, napi_default_method, NULL },
    { "makeExtBuf", NULL, make_ext_buf, NULL, NULL, NULL, napi_default_method, NULL },
    { "readBufRaw", NULL, read_buf_raw, NULL, NULL, NULL, napi_default_method, NULL },
    { "testV10", NULL, test_v10_apis, NULL, NULL, NULL, napi_default_method, NULL },
    { "counters", NULL, counters_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "bufFromAb", NULL, buf_from_ab, NULL, NULL, NULL, napi_default_method, NULL },
  };
  NAPI_CALL(napi_define_properties, env, exports, sizeof(props) / sizeof(props[0]), props);
  return exports;
}
"#;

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
    let _ = context.run_jobs();
    val.to_string(context)
        .expect("to_string")
        .to_std_string_escaped()
}

fn verify_external_buffers(context: &mut Context, state: &NapiState) {
    assert_eq!(
        eval_str(
            context,
            "let ab = p3.makeExtAb(); \
             let u8 = new Uint8Array(ab); \
             const initial = u8[0] + ',' + u8[7]; \
             u8[0] = 0x5A; \
             const cSaw = p3.mutateAndReadAb(); \
             const jsSaw = u8[7]; \
             const moved = ab.transfer(4); \
             const moved0 = new Uint8Array(moved)[0]; \
             const detachedLen = ab.byteLength; \
             u8 = null; ab = null; \
             [initial, cSaw, jsSaw, moved0, detachedLen].join('|')"
        ),
        "10,17|90|119|90|0"
    );

    assert_eq!(
        eval_str(
            context,
            "let buf = p3.makeExtBuf(); \
             let sub = buf.subarray(1, 4); \
             sub[0] = 90; /* 'Z' */ \
             const cStr = p3.readBufRaw(); \
             buf = null; \
             cStr"
        ),
        "AZCDEF"
    );
    context.collect_gc();
    state.poll(context);
    assert_eq!(
        eval_str(
            context,
            "const c1 = p3.counters(); [c1.abFreed, c1.bufFreed].join('|')"
        ),
        "1|0"
    );
    eval_str(context, "sub = null;");
    context.collect_gc();
    state.poll(context);
    assert_eq!(
        eval_str(
            context,
            "const c2 = p3.counters(); [c2.abFreed, c2.bufFreed].join('|')"
        ),
        "1|1"
    );
}

#[test]
fn p3_zero_copy_external_buffers_and_node_api_v10() {
    let dir = temp_dir("p3-v10");
    let addon_path = common::compile_addon(&dir, "p3_v10", P3_ADDON_C);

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
        .expect("load p3 addon");
    let loaded = module
        .get(js_string!("exports"), &mut context)
        .expect("get exports");
    context
        .global_object()
        .set(js_string!("p3"), loaded, false, &mut context)
        .expect("set global");

    verify_external_buffers(&mut context, &state);

    assert_eq!(
        eval_str(
            &mut context,
            "let r = p3.testV10(); \
             [r.sym === Symbol.for('verve.global.sym'), r.kUtf8, r['k\u{00e9}y'], r.u16, \
              r.extLat, r.extU16, r.copied, r.filename.endsWith('p3_v10.node')].join('|')"
        ),
        "true|1|2|3|Hi!|OK!|false|true"
    );
    // node_api_create_buffer_from_arraybuffer: a view sharing the memory, a RangeError past the
    // end, and napi_arraybuffer_expected (19) for anything else.
    assert_eq!(
        eval_str(
            &mut context,
            "(() => { const ab = new ArrayBuffer(8); const u = new Uint8Array(ab); \
             u.set([1, 2, 3, 4, 5, 6, 7, 8]); const b = p3.bufFromAb(ab, 2, 4); b[1] = 99; \
             let past; try { p3.bufFromAb(ab, 6, 4); past = 'no throw'; } \
             catch (e) { past = e instanceof RangeError && e.code; } \
             return [b.length, b[0], b[3], b.buffer === ab, u[3], past, \
                     p3.bufFromAb({}, 0, 0)].join('|'); })()"
        ),
        "4|3|6|true|99|ERR_OUT_OF_RANGE|19"
    );
    assert!(state.poll(&mut context));
    assert_eq!(
        eval_str(
            &mut context,
            "const c3 = p3.counters(); [c3.posted, c3.extStrFreed].join('|')"
        ),
        "42|0"
    );
    eval_str(&mut context, "r = null;");
    context.collect_gc();
    state.poll(&mut context);
    assert_eq!(
        eval_str(&mut context, "String(p3.counters().extStrFreed)"),
        "2"
    );

    state.shutdown(&mut context);
    let _ = std::fs::remove_dir_all(&dir);
}
