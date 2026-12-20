//! Stage B integration tests: real compiled C `.node` addons exercising arrays, ArrayBuffers,
//! TypedArrays, DataViews, Node Buffers, object wrap/unwrap/remove_wrap, weak/strong references,
//! externals, GC finalizers, type tags, instance data, Promises, Dates, Symbols, and BigInts.

mod common;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use boa_engine::{Context, JsObject, Source, js_string};
use verve_napi::{HostCallbacks, NapiState};

const P1_ADDON_C: &str = r#"
#include "verve_napi_test.h"
#include <stdlib.h>

typedef struct {
  int32_t finalized_wraps;
  int32_t finalized_exts;
  int32_t finalized_extra;
  int32_t finalized_instance;
  napi_ref saved_ref;
  napi_deferred saved_deferred;
} AddonState;

static const napi_type_tag TAG_A = { 0x1122334455667788ULL, 0x99AABBCCDDEEFF00ULL };
static const napi_type_tag TAG_B = { 0xCAFEBABE12345678ULL, 0x87654321DEADBEEFULL };

static AddonState* get_state(napi_env env) {
  void* ptr = NULL;
  NAPI_CALL(napi_get_instance_data, env, &ptr);
  return (AddonState*)ptr;
}

static void on_instance_finalize(napi_env env, void* data, void* hint) {
  (void)env;
  (void)hint;
  AddonState* st = (AddonState*)data;
  st->finalized_instance += 1;
}

static void on_wrap_finalize(napi_env env, void* data, void* hint) {
  (void)env;
  AddonState* st = (AddonState*)hint;
  if (st) st->finalized_wraps += 1;
  free(data);
}

static void on_ext_finalize(napi_env env, void* data, void* hint) {
  (void)env;
  AddonState* st = (AddonState*)hint;
  if (st) st->finalized_exts += 1;
  free(data);
}

static void on_extra_finalize(napi_env env, void* data, void* hint) {
  (void)env;
  (void)data;
  AddonState* st = (AddonState*)hint;
  if (st) st->finalized_extra += 1;
}

static napi_value test_arrays_and_buffers(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value out;
  NAPI_CALL(napi_create_object, env, &out);

  // Arrays
  napi_value arr;
  NAPI_CALL(napi_create_array_with_length, env, 3, &arr);
  for (uint32_t i = 0; i < 3; i++) {
    napi_value elem;
    NAPI_CALL(napi_create_uint32, env, (i + 1) * 10, &elem);
    NAPI_CALL(napi_set_element, env, arr, i, elem);
  }
  bool is_arr = false;
  uint32_t arr_len = 0;
  NAPI_CALL(napi_is_array, env, arr, &is_arr);
  NAPI_CALL(napi_get_array_length, env, arr, &arr_len);
  NAPI_CALL(napi_set_named_property, env, out, "arr", arr);
  napi_value v_is_arr, v_arr_len;
  NAPI_CALL(napi_get_boolean, env, is_arr, &v_is_arr);
  NAPI_CALL(napi_create_uint32, env, arr_len, &v_arr_len);
  NAPI_CALL(napi_set_named_property, env, out, "isArr", v_is_arr);
  NAPI_CALL(napi_set_named_property, env, out, "arrLen", v_arr_len);

  // ArrayBuffer + TypedArray + DataView sharing backing memory
  void* ab_ptr = NULL;
  napi_value ab;
  NAPI_CALL(napi_create_arraybuffer, env, 16, &ab_ptr, &ab);
  uint8_t* bytes = (uint8_t*)ab_ptr;
  for (int i = 0; i < 16; i++) bytes[i] = (uint8_t)(i + 1);

  napi_value ta;
  NAPI_CALL(napi_create_typedarray, env, napi_uint32_array, 2, ab, 4, &ta);
  napi_typedarray_type ta_type;
  size_t ta_len = 0, ta_off = 0;
  void* ta_ptr = NULL;
  napi_value ta_ab = NULL;
  NAPI_CALL(napi_get_typedarray_info, env, ta, &ta_type, &ta_len, &ta_ptr, &ta_ab, &ta_off);
  // Mutate via TypedArray raw pointer
  ((uint8_t*)ta_ptr)[0] = 0xAA;

  napi_value dv;
  NAPI_CALL(napi_create_dataview, env, 8, ab, 4, &dv);
  size_t dv_len = 0, dv_off = 0;
  void* dv_ptr = NULL;
  NAPI_CALL(napi_get_dataview_info, env, dv, &dv_len, &dv_ptr, NULL, &dv_off);

  // Node Buffer + Buffer copy
  void* buf_ptr = NULL;
  napi_value buf;
  NAPI_CALL(napi_create_buffer, env, 4, &buf_ptr, &buf);
  memcpy(buf_ptr, "NODE", 4);
  napi_value buf_copy;
  NAPI_CALL(napi_create_buffer_copy, env, 4, "COPY", NULL, &buf_copy);

  bool is_buf = false;
  void* got_buf_ptr = NULL;
  size_t got_buf_len = 0;
  NAPI_CALL(napi_is_buffer, env, buf, &is_buf);
  NAPI_CALL(napi_get_buffer_info, env, buf, &got_buf_ptr, &got_buf_len);

  NAPI_CALL(napi_set_named_property, env, out, "ab", ab);
  NAPI_CALL(napi_set_named_property, env, out, "ta", ta);
  NAPI_CALL(napi_set_named_property, env, out, "dv", dv);
  NAPI_CALL(napi_set_named_property, env, out, "buf", buf);
  NAPI_CALL(napi_set_named_property, env, out, "bufCopy", buf_copy);

  napi_value v_meta;
  NAPI_CALL(napi_create_object, env, &v_meta);
  napi_value v_ta_type, v_ta_len, v_ta_off, v_dv_len, v_dv_off, v_is_buf, v_buf_len;
  NAPI_CALL(napi_create_int32, env, (int32_t)ta_type, &v_ta_type);
  NAPI_CALL(napi_create_uint32, env, (uint32_t)ta_len, &v_ta_len);
  NAPI_CALL(napi_create_uint32, env, (uint32_t)ta_off, &v_ta_off);
  NAPI_CALL(napi_create_uint32, env, (uint32_t)dv_len, &v_dv_len);
  NAPI_CALL(napi_create_uint32, env, (uint32_t)dv_off, &v_dv_off);
  NAPI_CALL(napi_get_boolean, env, is_buf, &v_is_buf);
  NAPI_CALL(napi_create_uint32, env, (uint32_t)got_buf_len, &v_buf_len);
  NAPI_CALL(napi_set_named_property, env, v_meta, "taType", v_ta_type);
  NAPI_CALL(napi_set_named_property, env, v_meta, "taLen", v_ta_len);
  NAPI_CALL(napi_set_named_property, env, v_meta, "taOff", v_ta_off);
  NAPI_CALL(napi_set_named_property, env, v_meta, "dvLen", v_dv_len);
  NAPI_CALL(napi_set_named_property, env, v_meta, "dvOff", v_dv_off);
  NAPI_CALL(napi_set_named_property, env, v_meta, "isBuf", v_is_buf);
  NAPI_CALL(napi_set_named_property, env, v_meta, "bufLen", v_buf_len);
  NAPI_CALL(napi_set_named_property, env, out, "meta", v_meta);
  return out;
}

static napi_value detach_ab_fn(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  bool before = true, after = false;
  NAPI_CALL(napi_is_detached_arraybuffer, env, argv[0], &before);
  NAPI_CALL(napi_detach_arraybuffer, env, argv[0]);
  NAPI_CALL(napi_is_detached_arraybuffer, env, argv[0], &after);
  napi_value ok;
  NAPI_CALL(napi_get_boolean, env, !before && after, &ok);
  return ok;
}

static napi_value make_wrapped(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  int32_t seed = 0;
  NAPI_CALL(napi_get_value_int32, env, argv[0], &seed);

  napi_value obj;
  NAPI_CALL(napi_create_object, env, &obj);
  int32_t* payload = (int32_t*)malloc(sizeof(int32_t));
  *payload = seed;
  AddonState* st = get_state(env);
  NAPI_CALL(napi_wrap, env, obj, payload, on_wrap_finalize, st, NULL);
  NAPI_CALL(napi_type_tag_object, env, obj, &TAG_A);
  return obj;
}

static napi_value read_wrapped(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  bool match_a = false, match_b = true;
  NAPI_CALL(napi_check_object_type_tag, env, argv[0], &TAG_A, &match_a);
  NAPI_CALL(napi_check_object_type_tag, env, argv[0], &TAG_B, &match_b);
  void* ptr = NULL;
  if (NAPI_CALL(napi_unwrap, env, argv[0], &ptr) != napi_ok) {
    napi_value neg;
    NAPI_CALL(napi_create_int32, env, -1, &neg);
    return neg;
  }
  int32_t val = *(int32_t*)ptr;
  napi_value out;
  NAPI_CALL(napi_create_int32, env, (match_a && !match_b) ? val : -2, &out);
  return out;
}

static napi_value remove_wrapped(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  void* ptr = NULL;
  if (NAPI_CALL(napi_remove_wrap, env, argv[0], &ptr) != napi_ok) return NULL;
  int32_t val = *(int32_t*)ptr;
  free(ptr);
  napi_value out;
  NAPI_CALL(napi_create_int32, env, val, &out);
  return out;
}

static napi_value make_external_and_finalizer(napi_env env, napi_callback_info info) {
  (void)info;
  AddonState* st = get_state(env);
  int32_t* ext_data = (int32_t*)malloc(sizeof(int32_t));
  *ext_data = 999;
  napi_value ext;
  NAPI_CALL(napi_create_external, env, ext_data, on_ext_finalize, st, &ext);
  napi_valuetype ty;
  NAPI_CALL(napi_typeof, env, ext, &ty);
  void* got = NULL;
  NAPI_CALL(napi_get_value_external, env, ext, &got);
  int32_t read_back = *(int32_t*)got;

  napi_value temp;
  NAPI_CALL(napi_create_object, env, &temp);
  NAPI_CALL(napi_add_finalizer, env, temp, NULL, on_extra_finalize, st, NULL);

  napi_value res;
  NAPI_CALL(napi_create_int32, env, (ty == napi_external) ? read_back : -1, &res);
  return res;
}

static napi_value save_ref(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  uint32_t count = 1;
  NAPI_CALL(napi_get_value_uint32, env, argv[1], &count);
  AddonState* st = get_state(env);
  if (st->saved_ref) NAPI_CALL(napi_delete_reference, env, st->saved_ref);
  NAPI_CALL(napi_create_reference, env, argv[0], count, &st->saved_ref);
  napi_value ok;
  NAPI_CALL(napi_get_boolean, env, true, &ok);
  return ok;
}

static napi_value unref_saved(napi_env env, napi_callback_info info) {
  (void)info;
  AddonState* st = get_state(env);
  uint32_t c = 99;
  NAPI_CALL(napi_reference_unref, env, st->saved_ref, &c);
  napi_value out;
  NAPI_CALL(napi_create_uint32, env, c, &out);
  return out;
}

static napi_value get_saved_ref(napi_env env, napi_callback_info info) {
  (void)info;
  AddonState* st = get_state(env);
  napi_value val = NULL;
  NAPI_CALL(napi_get_reference_value, env, st->saved_ref, &val);
  if (!val) {
    napi_value u;
    NAPI_CALL(napi_get_undefined, env, &u);
    return u;
  }
  return val;
}

static napi_value stats_fn(napi_env env, napi_callback_info info) {
  (void)info;
  AddonState* st = get_state(env);
  napi_value obj, v1, v2, v3;
  NAPI_CALL(napi_create_object, env, &obj);
  NAPI_CALL(napi_create_int32, env, st->finalized_wraps, &v1);
  NAPI_CALL(napi_create_int32, env, st->finalized_exts, &v2);
  NAPI_CALL(napi_create_int32, env, st->finalized_extra, &v3);
  NAPI_CALL(napi_set_named_property, env, obj, "wraps", v1);
  NAPI_CALL(napi_set_named_property, env, obj, "exts", v2);
  NAPI_CALL(napi_set_named_property, env, obj, "extra", v3);
  return obj;
}

static napi_value make_promise_fn(napi_env env, napi_callback_info info) {
  (void)info;
  AddonState* st = get_state(env);
  napi_value promise;
  NAPI_CALL(napi_create_promise, env, &st->saved_deferred, &promise);
  bool is_p = false;
  NAPI_CALL(napi_is_promise, env, promise, &is_p);
  if (!is_p) return NULL;
  return promise;
}

static napi_value settle_promise_fn(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  bool ok = true;
  NAPI_CALL(napi_get_value_bool, env, argv[0], &ok);
  AddonState* st = get_state(env);
  if (ok) {
    NAPI_CALL(napi_resolve_deferred, env, st->saved_deferred, argv[1]);
  } else {
    NAPI_CALL(napi_reject_deferred, env, st->saved_deferred, argv[1]);
  }
  st->saved_deferred = NULL;
  napi_value res;
  NAPI_CALL(napi_get_boolean, env, true, &res);
  return res;
}

static napi_value test_date_symbol_bigint(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value out;
  NAPI_CALL(napi_create_object, env, &out);

  // Date
  napi_value dt;
  NAPI_CALL(napi_create_date, env, 1700000000000.0, &dt);
  bool is_dt = false;
  double dt_ms = 0.0;
  NAPI_CALL(napi_is_date, env, dt, &is_dt);
  NAPI_CALL(napi_get_date_value, env, dt, &dt_ms);

  // Symbol
  napi_value desc, sym;
  NAPI_CALL(napi_create_string_utf8, env, "my-sym", NAPI_AUTO_LENGTH, &desc);
  NAPI_CALL(napi_create_symbol, env, desc, &sym);

  // BigInt int64 / uint64 / multi-word
  napi_value bi_neg, bi_u64, bi_big;
  NAPI_CALL(napi_create_bigint_int64, env, -9007199254740993LL, &bi_neg);
  NAPI_CALL(napi_create_bigint_uint64, env, 18446744073709551615ULL, &bi_u64);
  uint64_t words_in[2] = { 0x0000000000000001ULL, 0x0000000000000002ULL };
  NAPI_CALL(napi_create_bigint_words, env, 1, 2, words_in, &bi_big);

  int64_t got_i64 = 0;
  bool lossless_i64 = false;
  NAPI_CALL(napi_get_value_bigint_int64, env, bi_neg, &got_i64, &lossless_i64);

  uint64_t got_u64 = 0;
  bool lossless_u64 = false;
  NAPI_CALL(napi_get_value_bigint_uint64, env, bi_u64, &got_u64, &lossless_u64);

  int64_t trunc_i64 = 0;
  bool lossless_big = true;
  NAPI_CALL(napi_get_value_bigint_int64, env, bi_big, &trunc_i64, &lossless_big);

  int sign_out = 0;
  size_t wcount = 4;
  uint64_t words_out[4] = {0};
  NAPI_CALL(napi_get_value_bigint_words, env, bi_big, &sign_out, &wcount, words_out);

  bool bi_ok = lossless_i64 && got_i64 == -9007199254740993LL
    && lossless_u64 && got_u64 == 18446744073709551615ULL
    && !lossless_big
    && sign_out == 1 && wcount == 2
    && words_out[0] == 1ULL && words_out[1] == 2ULL;

  napi_value v_dt_ok, v_bi_ok;
  NAPI_CALL(napi_get_boolean, env, is_dt && dt_ms == 1700000000000.0, &v_dt_ok);
  NAPI_CALL(napi_get_boolean, env, bi_ok, &v_bi_ok);
  NAPI_CALL(napi_set_named_property, env, out, "date", dt);
  NAPI_CALL(napi_set_named_property, env, out, "dateOk", v_dt_ok);
  NAPI_CALL(napi_set_named_property, env, out, "sym", sym);
  NAPI_CALL(napi_set_named_property, env, out, "biNeg", bi_neg);
  NAPI_CALL(napi_set_named_property, env, out, "biU64", bi_u64);
  NAPI_CALL(napi_set_named_property, env, out, "biBig", bi_big);
  NAPI_CALL(napi_set_named_property, env, out, "biOk", v_bi_ok);
  return out;
}

static napi_value test_sab_and_float16(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);

  napi_typedarray_type ta_type;
  size_t ta_len = 0, ta_off = 0;
  void* ta_ptr = NULL;
  napi_value ta_buf = NULL;
  napi_status s_ta = NAPI_CALL(napi_get_typedarray_info, env, argv[0],
                               &ta_type, &ta_len, &ta_ptr, &ta_buf, &ta_off);
  bool sab_is_ab = true;
  if (ta_buf) {
    NAPI_CALL(napi_is_arraybuffer, env, ta_buf, &sab_is_ab);
  }
  bool ta_ok = s_ta == napi_ok && ta_type == napi_uint8_array && ta_len == 8
    && ta_off == 4 && ta_ptr != NULL && !sab_is_ab
    && ((uint8_t*)ta_ptr)[0] == 5;
  if (ta_ptr) ((uint8_t*)ta_ptr)[0] = 0xCC;

  size_t dv_len = 0, dv_off = 0;
  void* dv_ptr = NULL;
  napi_status s_dv = NAPI_CALL(napi_get_dataview_info, env, argv[1],
                               &dv_len, &dv_ptr, NULL, &dv_off);
  bool dv_ok = s_dv == napi_ok && dv_len == 6 && dv_off == 6 && dv_ptr != NULL
    && ((uint8_t*)dv_ptr)[0] == 7;
  if (dv_ptr) ((uint8_t*)dv_ptr)[1] = 0xDD;

  void* buf_ptr = NULL;
  size_t buf_len = 0;
  napi_status s_buf = NAPI_CALL(napi_get_buffer_info, env, argv[0], &buf_ptr, &buf_len);
  bool buf_ok = s_buf == napi_ok && buf_ptr == ta_ptr && buf_len == 8;

  napi_value ab = NULL, f16 = NULL;
  NAPI_CALL(napi_create_arraybuffer, env, 8, NULL, &ab);
  napi_status s_f16 = NAPI_CALL(napi_create_typedarray, env, napi_float16_array, 4, ab, 0, &f16);
  bool f16_ok = (s_f16 == napi_invalid_arg && f16 == NULL);

  napi_value ok;
  NAPI_CALL(napi_get_boolean, env, ta_ok && dv_ok && buf_ok && f16_ok, &ok);
  return ok;
}

NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  AddonState* st = (AddonState*)calloc(1, sizeof(AddonState));
  NAPI_CALL(napi_set_instance_data, env, st, on_instance_finalize, NULL);

  napi_property_descriptor props[] = {
    { "arraysAndBuffers", NULL, test_arrays_and_buffers, NULL, NULL, NULL, napi_default_method, NULL },
    { "sabAndFloat16", NULL, test_sab_and_float16, NULL, NULL, NULL, napi_default_method, NULL },
    { "detachAb", NULL, detach_ab_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "makeWrapped", NULL, make_wrapped, NULL, NULL, NULL, napi_default_method, NULL },
    { "readWrapped", NULL, read_wrapped, NULL, NULL, NULL, napi_default_method, NULL },
    { "removeWrapped", NULL, remove_wrapped, NULL, NULL, NULL, napi_default_method, NULL },
    { "makeExternalAndFinalizer", NULL, make_external_and_finalizer, NULL, NULL, NULL, napi_default_method, NULL },
    { "saveRef", NULL, save_ref, NULL, NULL, NULL, napi_default_method, NULL },
    { "unrefSaved", NULL, unref_saved, NULL, NULL, NULL, napi_default_method, NULL },
    { "getSavedRef", NULL, get_saved_ref, NULL, NULL, NULL, napi_default_method, NULL },
    { "stats", NULL, stats_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "makePromise", NULL, make_promise_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "settlePromise", NULL, settle_promise_fn, NULL, NULL, NULL, napi_default_method, NULL },
    { "dateSymbolBigInt", NULL, test_date_symbol_bigint, NULL, NULL, NULL, napi_default_method, NULL },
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

fn verify_buffers_and_lifecycle(context: &mut Context, state: &NapiState) {
    assert_eq!(
        eval_str(
            context,
            "const b = p1.arraysAndBuffers(); \
             [b.isArr, b.arrLen, b.arr.join(','), b.meta.taType, b.meta.taLen, b.meta.taOff, \
              b.meta.dvLen, b.meta.dvOff, b.meta.isBuf, b.meta.bufLen, \
              b.dv.getUint8(0), new Uint8Array(b.ab)[4], \
              String.fromCharCode(...b.buf), String.fromCharCode(...b.bufCopy), \
              p1.detachAb(b.ab), b.ab.byteLength].join('|')"
        ),
        "true|3|10,20,30|6|2|4|8|4|true|4|170|170|NODE|COPY|true|0"
    );

    assert_eq!(
        eval_str(
            context,
            "let keep = p1.makeWrapped(77); \
             let rem = p1.makeWrapped(88); \
             const r1 = p1.readWrapped(keep); \
             const r2 = p1.removeWrapped(rem); \
             const r3 = p1.readWrapped(rem); \
             p1.makeWrapped(99); \
             const extVal = p1.makeExternalAndFinalizer(); \
             rem = null; \
             [r1, r2, r3, extVal].join('|')"
        ),
        "77|88|-1|999"
    );
    context.collect_gc();
    assert!(state.poll(context));
    assert_eq!(
        eval_str(
            context,
            "const s = p1.stats(); [s.wraps, s.exts, s.extra].join('|')"
        ),
        "1|1|1"
    );
}

fn verify_refs_promises_and_scalars(context: &mut Context) {
    assert_eq!(
        eval_str(
            context,
            "let target = { label: 'alive' }; \
             p1.saveRef(target, 1); \
             target = null; \
             p1.getSavedRef().label"
        ),
        "alive"
    );
    context.collect_gc();
    assert_eq!(eval_str(context, "p1.getSavedRef().label"), "alive");
    assert_eq!(eval_str(context, "p1.unrefSaved()"), "0");
    context.collect_gc();
    assert_eq!(eval_str(context, "typeof p1.getSavedRef()"), "undefined");

    assert_eq!(
        eval_str(
            context,
            "globalThis.pLog = []; \
             const pr1 = p1.makePromise(); \
             pr1.then((v) => globalThis.pLog.push('ok:' + v)); \
             p1.settlePromise(true, 'hello'); \
             const pr2 = p1.makePromise(); \
             pr2.catch((e) => globalThis.pLog.push('err:' + e)); \
             p1.settlePromise(false, 'nope'); \
             'queued'"
        ),
        "queued"
    );
    assert_eq!(
        eval_str(context, "globalThis.pLog.join('|')"),
        "ok:hello|err:nope"
    );

    assert_eq!(
        eval_str(
            context,
            "const d = p1.dateSymbolBigInt(); \
             [d.dateOk, d.date.getTime(), typeof d.sym, d.sym.description, \
              d.biNeg.toString(), d.biU64.toString(), d.biBig.toString(16), d.biOk].join('|')"
        ),
        "true|1700000000000|symbol|my-sym|-9007199254740993|18446744073709551615|-20000000000000001|true"
    );
}

#[test]
fn p1_arrays_buffers_wrap_refs_finalizers_promises_dates_symbols_and_bigints() {
    let dir = temp_dir("p1-full");
    let addon_path = common::compile_addon(&dir, "p1_full", P1_ADDON_C);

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
        .expect("load p1 addon");
    let loaded = module
        .get(js_string!("exports"), &mut context)
        .expect("get exports");
    context
        .global_object()
        .set(js_string!("p1"), loaded, false, &mut context)
        .expect("set global");

    verify_buffers_and_lifecycle(&mut context, &state);
    assert_eq!(
        eval_str(
            &mut context,
            "const sab = new SharedArrayBuffer(16); \
             const full = new Uint8Array(sab); \
             for (let i = 0; i < 16; i++) full[i] = i + 1; \
             const ok = p1.sabAndFloat16(new Uint8Array(sab, 4, 8), new DataView(sab, 6, 6)); \
             `${ok}|${full[4].toString(16)}|${full[7].toString(16)}`"
        ),
        "true|cc|dd"
    );
    verify_refs_promises_and_scalars(&mut context);

    state.shutdown(&mut context);
    let _ = std::fs::remove_dir_all(&dir);
}
