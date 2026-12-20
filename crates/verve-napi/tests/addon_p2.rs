//! Stage C integration tests: real compiled C `.node` addons exercising `napi_async_work`
//! thread-pool execution, `napi_threadsafe_function` cross-thread delivery (bounded/unbounded,
//! ref/unref, finalize), callback scopes, LIFO cleanup hooks, external memory accounting, and
//! `napi_get_uv_event_loop`.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use boa_engine::{Context, JsObject, Source, js_string};
use verve_napi::{HostCallbacks, NapiState};

const P2_ADDON_C: &str = r#"
#include "verve_napi_test.h"
#include <stdlib.h>

#ifdef _WIN32
#include <process.h>
#else
#include <pthread.h>
#include <unistd.h>
#endif

static int g_cleanup_log[8];
static int g_cleanup_len = 0;

static void record_cleanup(int tag) {
  if (g_cleanup_len < 8) g_cleanup_log[g_cleanup_len++] = tag;
}

static void sync_hook(void* arg) {
  record_cleanup((int)(intptr_t)arg);
}

static void async_hook(napi_async_cleanup_hook_handle handle, void* arg) {
  record_cleanup((int)(intptr_t)arg);
  NAPI_CALL(napi_remove_async_cleanup_hook, handle);
}

typedef struct {
  int32_t input;
  int32_t output;
  napi_deferred deferred;
  napi_async_work work;
} WorkCtx;

static void work_execute(napi_env env, void* data) {
  (void)env;
  WorkCtx* ctx = (WorkCtx*)data;
  int32_t sum = 0;
  for (int32_t i = 1; i <= ctx->input; i++) sum += i;
  ctx->output = sum;
}

static void work_complete(napi_env env, napi_status status, void* data) {
  WorkCtx* ctx = (WorkCtx*)data;
  napi_value val;
  if (status == napi_ok) {
    NAPI_CALL(napi_create_int32, env, ctx->output, &val);
    NAPI_CALL(napi_resolve_deferred, env, ctx->deferred, val);
  } else {
    NAPI_CALL(napi_create_string_utf8, env, "cancelled", NAPI_AUTO_LENGTH, &val);
    NAPI_CALL(napi_reject_deferred, env, ctx->deferred, val);
  }
  NAPI_CALL(napi_delete_async_work, env, ctx->work);
  free(ctx);
}

static napi_value async_sum(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  int32_t n = 0;
  NAPI_CALL(napi_get_value_int32, env, argv[0], &n);

  WorkCtx* ctx = (WorkCtx*)calloc(1, sizeof(WorkCtx));
  ctx->input = n;
  napi_value promise, name;
  NAPI_CALL(napi_create_promise, env, &ctx->deferred, &promise);
  NAPI_CALL(napi_create_string_utf8, env, "async_sum", NAPI_AUTO_LENGTH, &name);
  NAPI_CALL(napi_create_async_work, env, NULL, name, work_execute, work_complete, ctx, &ctx->work);
  NAPI_CALL(napi_queue_async_work, env, ctx->work);
  return promise;
}

// ─── TSFN multi-thread producer test ────────────────────────────────────────

typedef struct {
  napi_threadsafe_function tsfn;
  int32_t count;
} ProducerArgs;

static int g_tsfn_finalized = 0;

static void tsfn_call_js(napi_env env, napi_value js_cb, void* context, void* data) {
  int32_t multiplier = (int32_t)(intptr_t)context;
  int32_t item = (int32_t)(intptr_t)data;
  napi_value recv, arg;
  NAPI_CALL(napi_get_undefined, env, &recv);
  NAPI_CALL(napi_create_int32, env, item * multiplier, &arg);
  NAPI_CALL(napi_call_function, env, recv, js_cb, 1, &arg, NULL);
}

static void tsfn_finalize(napi_env env, void* finalize_data, void* finalize_hint) {
  (void)env;
  (void)finalize_hint;
  g_tsfn_finalized += (int)(intptr_t)finalize_data;
}

#ifdef _WIN32
static unsigned __stdcall producer_thread(void* raw) {
#else
static void* producer_thread(void* raw) {
#endif
  ProducerArgs* args = (ProducerArgs*)raw;
  void* ctx_out = NULL;
  NAPI_CALL(napi_get_threadsafe_function_context, args->tsfn, &ctx_out);
  for (int32_t i = 1; i <= args->count; i++) {
    NAPI_CALL(napi_call_threadsafe_function, args->tsfn, (void*)(intptr_t)i, napi_tsfn_blocking);
  }
  NAPI_CALL(napi_release_threadsafe_function, args->tsfn, napi_tsfn_release);
  free(args);
#ifdef _WIN32
  return 0;
#else
  return NULL;
#endif
}

static napi_value run_tsfn(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  int32_t count = 4;
  NAPI_CALL(napi_get_value_int32, env, argv[1], &count);

  napi_value name;
  NAPI_CALL(napi_create_string_utf8, env, "tsfn_test", NAPI_AUTO_LENGTH, &name);
  napi_threadsafe_function tsfn = NULL;
  NAPI_CALL(napi_create_threadsafe_function, env, argv[0], NULL, name,
            2, 1, (void*)(intptr_t)1, tsfn_finalize, (void*)(intptr_t)10, tsfn_call_js, &tsfn);

  // Exercise acquire + ref/unref
  NAPI_CALL(napi_acquire_threadsafe_function, tsfn);
  NAPI_CALL(napi_unref_threadsafe_function, env, tsfn);
  NAPI_CALL(napi_ref_threadsafe_function, env, tsfn);

  ProducerArgs* args = (ProducerArgs*)malloc(sizeof(ProducerArgs));
  args->tsfn = tsfn;
  args->count = count;
#ifdef _WIN32
  uintptr_t th = _beginthreadex(NULL, 0, producer_thread, args, 0, NULL);
  if (th) CloseHandle((HANDLE)th);
#else
  pthread_t tid;
  pthread_create(&tid, NULL, producer_thread, args);
  pthread_detach(tid);
#endif
  // Release main thread's initial acquisition so worker thread holds the last ref.
  NAPI_CALL(napi_release_threadsafe_function, tsfn, napi_tsfn_release);

  napi_value ok;
  NAPI_CALL(napi_get_boolean, env, true, &ok);
  return ok;
}

static napi_value test_bounded_queue_full(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  napi_value name;
  NAPI_CALL(napi_create_string_utf8, env, "bounded", NAPI_AUTO_LENGTH, &name);
  napi_threadsafe_function tsfn = NULL;
  NAPI_CALL(napi_create_threadsafe_function, env, argv[0], NULL, name,
            1, 1, NULL, NULL, NULL, NULL, &tsfn);
  napi_status s1 = NAPI_CALL(napi_call_threadsafe_function, tsfn, NULL, napi_tsfn_nonblocking);
  napi_status s2 = NAPI_CALL(napi_call_threadsafe_function, tsfn, NULL, napi_tsfn_nonblocking);
  NAPI_CALL(napi_release_threadsafe_function, tsfn, napi_tsfn_abort);

  napi_value ok;
  NAPI_CALL(napi_get_boolean, env, s1 == napi_ok && s2 == napi_queue_full, &ok);
  return ok;
}

static napi_value test_misc_p2(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value argv[1];
  NAPI_CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);

  // async_init + callback_scope + make_callback + async_destroy
  napi_value res_obj, res_name, recv, out_val;
  NAPI_CALL(napi_create_object, env, &res_obj);
  NAPI_CALL(napi_create_string_utf8, env, "cb_res", NAPI_AUTO_LENGTH, &res_name);
  napi_async_context actx = NULL;
  NAPI_CALL(napi_async_init, env, res_obj, res_name, &actx);
  napi_callback_scope scope = NULL;
  NAPI_CALL(napi_open_callback_scope, env, res_obj, actx, &scope);
  NAPI_CALL(napi_get_undefined, env, &recv);
  NAPI_CALL(napi_make_callback, env, actx, recv, argv[0], 0, NULL, &out_val);
  NAPI_CALL(napi_close_callback_scope, env, scope);
  NAPI_CALL(napi_async_destroy, env, actx);

  // adjust_external_memory
  int64_t mem1 = 0, mem2 = 0;
  NAPI_CALL(napi_adjust_external_memory, env, 4096, &mem1);
  NAPI_CALL(napi_adjust_external_memory, env, -1024, &mem2);

  // get_uv_event_loop returns a live libuv-shim loop handle
  void* uv_loop = NULL;
  napi_status uv_st = NAPI_CALL(napi_get_uv_event_loop, env, &uv_loop);

  int32_t cb_num = 0;
  NAPI_CALL(napi_get_value_int32, env, out_val, &cb_num);
  bool all_ok = cb_num == 123 && mem1 == 4096 && mem2 == 3072
    && uv_st == napi_ok && uv_loop != NULL;

  napi_value b;
  NAPI_CALL(napi_get_boolean, env, all_ok, &b);
  return b;
}

static napi_value tsfn_finalized_count(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value v;
  NAPI_CALL(napi_create_int32, env, g_tsfn_finalized, &v);
  return v;
}

static napi_value cleanup_order_fn(napi_env env, napi_callback_info info) {
  (void)info;
  napi_value arr;
  NAPI_CALL(napi_create_array_with_length, env, (size_t)g_cleanup_len, &arr);
  for (int i = 0; i < g_cleanup_len; i++) {
    napi_value v;
    NAPI_CALL(napi_create_int32, env, g_cleanup_log[i], &v);
    NAPI_CALL(napi_set_element, env, arr, (uint32_t)i, v);
  }
  return arr;
}

static int g_uv_once_hits = 0;
static void uv_once_init_cb(void) { g_uv_once_hits++; }

NAPI_SYM(void*, uv_default_loop, (void))
NAPI_SYM(void*, uv_thread_self, (void))
NAPI_SYM(void, uv_once, (void* guard, void (*cb)(void)))
NAPI_SYM(int, uv_cond_init, (void* cond))
NAPI_SYM(void, uv_cond_destroy, (void* cond))
NAPI_SYM(void, uv_cond_signal, (void* cond))
NAPI_SYM(void, uv_cond_broadcast, (void* cond))
NAPI_SYM(int, uv_rwlock_init, (void* rwlock))
NAPI_SYM(void, uv_rwlock_destroy, (void* rwlock))
NAPI_SYM(int, uv_rwlock_tryrdlock, (void* rwlock))
NAPI_SYM(void, uv_rwlock_rdunlock, (void* rwlock))
NAPI_SYM(int, uv_rwlock_trywrlock, (void* rwlock))
NAPI_SYM(void, uv_rwlock_wrunlock, (void* rwlock))
NAPI_SYM(int, uv_sem_init, (void* sem, unsigned int value))
NAPI_SYM(void, uv_sem_destroy, (void* sem))
NAPI_SYM(void, uv_sem_post, (void* sem))
NAPI_SYM(int, uv_sem_trywait, (void* sem))
NAPI_SYM(int, uv_key_create, (void* key))
NAPI_SYM(void, uv_key_delete, (void* key))
NAPI_SYM(void*, uv_key_get, (void* key))
NAPI_SYM(void, uv_key_set, (void* key, void* value))
NAPI_SYM(int, uv_timer_init, (void* loop, void* handle))
NAPI_SYM(int, uv_timer_start, (void* handle, void (*cb)(void*), uint64_t timeout, uint64_t repeat))
NAPI_SYM(int, uv_timer_stop, (void* handle))
NAPI_SYM(int, uv_timer_again, (void* handle))
NAPI_SYM(void, uv_timer_set_repeat, (void* handle, uint64_t repeat))
NAPI_SYM(uint64_t, uv_timer_get_repeat, (const void* handle))
NAPI_SYM(void, uv_close, (void* handle, void (*cb)(void*)))
NAPI_SYM(int, uv_cancel, (void* req))

static void dummy_timer_cb(void* handle) { (void)handle; }

static napi_value test_uv_exports(napi_env env, napi_callback_info info) {
  (void)info;
  void* def_loop = NAPI_CALL(uv_default_loop);
  void* self_tid = NAPI_CALL(uv_thread_self);
  uint64_t once_guard[4] = {0, 0, 0, 0};
  NAPI_CALL(uv_once, once_guard, uv_once_init_cb);
  NAPI_CALL(uv_once, once_guard, uv_once_init_cb);

  uint64_t cond[12] = {0};
  uint64_t rw[12] = {0};
  uint64_t sem[4] = {0};
  uint64_t key[2] = {0};
  void* timer_hdr[4] = {0, 0, 0, 0};

  bool ok = def_loop != NULL && self_tid != NULL && g_uv_once_hits == 1;
  ok = ok && NAPI_CALL(uv_cond_init, cond) == 0;
  NAPI_CALL(uv_cond_signal, cond);
  NAPI_CALL(uv_cond_broadcast, cond);
  NAPI_CALL(uv_cond_destroy, cond);

  ok = ok && NAPI_CALL(uv_rwlock_init, rw) == 0
    && NAPI_CALL(uv_rwlock_tryrdlock, rw) == 0;
  NAPI_CALL(uv_rwlock_rdunlock, rw);
  ok = ok && NAPI_CALL(uv_rwlock_trywrlock, rw) == 0;
  NAPI_CALL(uv_rwlock_wrunlock, rw);
  NAPI_CALL(uv_rwlock_destroy, rw);

  ok = ok && NAPI_CALL(uv_sem_init, sem, 0) == 0
    && NAPI_CALL(uv_sem_trywait, sem) != 0;
  NAPI_CALL(uv_sem_post, sem);
  ok = ok && NAPI_CALL(uv_sem_trywait, sem) == 0;
  NAPI_CALL(uv_sem_destroy, sem);

  ok = ok && NAPI_CALL(uv_key_create, key) == 0 && NAPI_CALL(uv_key_get, key) == NULL;
  NAPI_CALL(uv_key_set, key, (void*)(intptr_t)0xBEEF);
  ok = ok && NAPI_CALL(uv_key_get, key) == (void*)(intptr_t)0xBEEF;
  NAPI_CALL(uv_key_delete, key);

  void* env_loop = NULL;
  NAPI_CALL(napi_get_uv_event_loop, env, &env_loop);
  ok = ok && NAPI_CALL(uv_timer_init, env_loop, timer_hdr) == 0
    && NAPI_CALL(uv_timer_start, timer_hdr, dummy_timer_cb, 1000, 25) == 0
    && NAPI_CALL(uv_timer_get_repeat, timer_hdr) == 25;
  NAPI_CALL(uv_timer_set_repeat, timer_hdr, 50);
  ok = ok && NAPI_CALL(uv_timer_get_repeat, timer_hdr) == 50
    && NAPI_CALL(uv_timer_again, timer_hdr) == 0
    && NAPI_CALL(uv_timer_stop, timer_hdr) == 0;
  NAPI_CALL(uv_close, timer_hdr, NULL);

  ok = ok && NAPI_CALL(uv_cancel, NULL) != 0;

  napi_value res;
  NAPI_CALL(napi_get_boolean, env, ok, &res);
  return res;
}

NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  // Register sync hooks (1, 2, 3), remove 2, plus async hook 10 -> LIFO order: 10, 3, 1.
  NAPI_CALL(napi_add_env_cleanup_hook, env, sync_hook, (void*)(intptr_t)1);
  NAPI_CALL(napi_add_env_cleanup_hook, env, sync_hook, (void*)(intptr_t)2);
  NAPI_CALL(napi_add_env_cleanup_hook, env, sync_hook, (void*)(intptr_t)3);
  NAPI_CALL(napi_remove_env_cleanup_hook, env, sync_hook, (void*)(intptr_t)2);
  NAPI_CALL(napi_add_async_cleanup_hook, env, async_hook, (void*)(intptr_t)10, NULL);

  napi_property_descriptor props[] = {
    { "asyncSum", NULL, async_sum, NULL, NULL, NULL, napi_default_method, NULL },
    { "runTsfn", NULL, run_tsfn, NULL, NULL, NULL, napi_default_method, NULL },
    { "testBoundedQueueFull", NULL, test_bounded_queue_full, NULL, NULL, NULL, napi_default_method, NULL },
    { "testMiscP2", NULL, test_misc_p2, NULL, NULL, NULL, napi_default_method, NULL },
    { "testUvExports", NULL, test_uv_exports, NULL, NULL, NULL, napi_default_method, NULL },
    { "tsfnFinalizedCount", NULL, tsfn_finalized_count, NULL, NULL, NULL, napi_default_method, NULL },
    { "cleanupOrder", NULL, cleanup_order_fn, NULL, NULL, NULL, napi_default_method, NULL },
  };
  NAPI_CALL(napi_define_properties, env, exports, sizeof(props) / sizeof(props[0]), props);
  return exports;
}
"#;

#[derive(Default)]
struct WakeSignal {
    fired: Mutex<bool>,
    cv: Condvar,
}

impl WakeSignal {
    fn wake(&self) {
        if let Ok(mut g) = self.fired.lock() {
            *g = true;
            self.cv.notify_all();
        }
    }

    fn wait_timeout(&self, dur: Duration) {
        if let Ok(mut g) = self.fired.lock() {
            if !*g {
                let _ = self.cv.wait_timeout(g, dur);
            } else {
                *g = false;
            }
        }
    }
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

fn pump_until(
    context: &mut Context,
    state: &NapiState,
    signal: &WakeSignal,
    cond: impl Fn(&mut Context, &NapiState) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond(context, state) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for async N-API work"
        );
        state.poll(context);
        let _ = context.run_jobs();
        if !cond(context, state) {
            signal.wait_timeout(Duration::from_millis(10));
        }
    }
}

fn load_into_global(state: &NapiState, path: &std::path::Path, name: &str) -> Context {
    let mut context = Context::default();
    let proto = context.intrinsics().constructors().object().prototype();
    let module = JsObject::with_object_proto_in(proto.clone(), context.heap_mut());
    let exports = JsObject::with_object_proto_in(proto, context.heap_mut());
    module
        .set(js_string!("exports"), exports.clone(), false, &mut context)
        .expect("set exports");
    state
        .load_addon(&mut context, path, &module, &exports, 0)
        .expect("load p2 addon");
    let loaded = module
        .get(js_string!("exports"), &mut context)
        .expect("get exports");
    context
        .global_object()
        .set(
            boa_engine::JsString::from(name),
            loaded,
            false,
            &mut context,
        )
        .expect("set global");
    context
}

#[test]
fn p2_async_work_tsfn_scopes_and_cleanup_hooks() {
    let dir = temp_dir("p2-async");
    let addon_path = common::compile_addon(&dir, "p2_async", P2_ADDON_C);
    let signal = Arc::new(WakeSignal::default());
    let wake_called = Arc::new(AtomicBool::new(false));
    let wake_sig = Arc::clone(&signal);
    let wake_flag = Arc::clone(&wake_called);

    let state = NapiState::new(Arc::new(HostCallbacks {
        wake: Arc::new(move || {
            wake_flag.store(true, Ordering::SeqCst);
            wake_sig.wake();
        }),
        report_exception: |_cx, _val| {},
        make_buffer: |cx, bytes| {
            let arr = boa_engine::object::builtins::JsUint8Array::from_iter(bytes, cx)?;
            Ok(arr.into())
        },
        make_buffer_from_ab: |cx, ab| {
            let arr = boa_engine::object::builtins::JsUint8Array::from_array_buffer(ab, cx)?;
            Ok(arr.into())
        },
        is_buffer: |_, _| false,
    }));

    let mut context = load_into_global(&state, &addon_path, "p2");

    // 1. Misc P2: async_init, callback_scope, make_callback, external_memory, get_uv_event_loop, uv_* exports
    assert_eq!(eval_str(&mut context, "p2.testMiscP2(() => 123)"), "true");
    assert_eq!(eval_str(&mut context, "p2.testUvExports()"), "true");
    assert_eq!(
        eval_str(&mut context, "p2.testBoundedQueueFull(() => {})"),
        "true"
    );

    // 2. Async work on background thread pool + keep-alive tracking
    eval_str(
        &mut context,
        "globalThis.sumRes = 0; p2.asyncSum(100).then((v) => { globalThis.sumRes = v; });",
    );
    pump_until(&mut context, &state, &signal, |cx, st| {
        eval_str(cx, "globalThis.sumRes") == "5050" && !st.has_active()
    });
    assert!(wake_called.load(Ordering::SeqCst));

    // 3. TSFN cross-thread delivery, bounded backpressure, and finalize
    eval_str(
        &mut context,
        "globalThis.tsfnLog = []; p2.runTsfn((v) => globalThis.tsfnLog.push(v), 5);",
    );
    pump_until(&mut context, &state, &signal, |cx, st| {
        eval_str(cx, "p2.tsfnFinalizedCount()") == "1" && !st.has_active()
    });
    assert_eq!(
        eval_str(&mut context, "globalThis.tsfnLog.join(',')"),
        "10,20,30,40,50"
    );

    // 4. Shutdown runs async + sync cleanup hooks in LIFO order (10, 3, 1).
    state.shutdown(&mut context);
    assert!(!state.has_active());
    let mut context2 = load_into_global(&state, &addon_path, "p2");
    assert_eq!(
        eval_str(&mut context2, "p2.cleanupOrder().join(',')"),
        "10,3,1"
    );
    state.shutdown(&mut context2);
    let _ = std::fs::remove_dir_all(&dir);
}
