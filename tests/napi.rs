//! End-to-end tests for loading native `.node` addons through the `verve` CLI binary:
//! permission flags (`--allow-addons`, `-A`, `--no-addons`, `--allow-read`), `require()` with and
//! without `.node` extension, `require.cache`, `process.dlopen`, and error codes.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Dir, verve};

const ADDON_C: &str = r#"
#include <stddef.h>
#include <stdint.h>

typedef struct napi_env__* napi_env;
typedef struct napi_value__* napi_value;
typedef struct napi_callback_info__* napi_callback_info;
typedef int napi_status;
typedef napi_value (*napi_callback)(napi_env, napi_callback_info);

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#define EXPORT __declspec(dllexport)
#define SYM(ret, name, args) \
  typedef ret (*p_##name) args; \
  static p_##name get_##name(void) { \
    static p_##name fn = NULL; \
    if (!fn) fn = (p_##name)(void*)GetProcAddress(GetModuleHandleW(NULL), #name); \
    return fn; \
  }
#define CALL(name, ...) (get_##name()(__VA_ARGS__))
#else
#define EXPORT __attribute__((visibility("default")))
#define SYM(ret, name, args) extern ret name args;
#define CALL(name, ...) (name(__VA_ARGS__))
#endif

SYM(napi_status, napi_create_int32, (napi_env, int32_t, napi_value*))
SYM(napi_status, napi_get_value_int32, (napi_env, napi_value, int32_t*))
SYM(napi_status, napi_get_cb_info, (napi_env, napi_callback_info, size_t*, napi_value*, napi_value*, void**))
SYM(napi_status, napi_create_function, (napi_env, const char*, size_t, napi_callback, void*, napi_value*))
SYM(napi_status, napi_set_named_property, (napi_env, napi_value, const char*, napi_value))

static int init_count = 0;

static napi_value mul_fn(napi_env env, napi_callback_info info) {
  size_t argc = 2;
  napi_value argv[2];
  CALL(napi_get_cb_info, env, info, &argc, argv, NULL, NULL);
  int32_t a = 0, b = 0;
  CALL(napi_get_value_int32, env, argv[0], &a);
  CALL(napi_get_value_int32, env, argv[1], &b);
  napi_value out;
  CALL(napi_create_int32, env, a * b, &out);
  return out;
}

EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
  init_count += 1;
  napi_value fn, count;
  CALL(napi_create_function, env, "mul", (size_t)-1, mul_fn, NULL, &fn);
  CALL(napi_set_named_property, env, exports, "mul", fn);
  CALL(napi_create_int32, env, init_count, &count);
  CALL(napi_set_named_property, env, exports, "initCount", count);
  return exports;
}
"#;

fn compile_cli_addon(dir: &Path, name: &str) -> PathBuf {
    let src = dir.join(format!("{name}.c"));
    let out = dir.join(format!("{name}.node"));
    std::fs::write(&src, ADDON_C).expect("write addon C source");

    let compiler = ["clang", "gcc", "cc"]
        .into_iter()
        .find(|c| Command::new(c).arg("--version").output().is_ok())
        .expect("a C compiler (clang/gcc/cc) is required for N-API CLI tests");

    let mut cmd = Command::new(compiler);
    cmd.arg("-shared");
    #[cfg(not(windows))]
    cmd.arg("-fPIC");
    #[cfg(target_os = "macos")]
    cmd.args(["-undefined", "dynamic_lookup"]);
    cmd.arg(&src).arg("-o").arg(&out);
    #[cfg(windows)]
    cmd.arg("-lkernel32");

    let res = cmd.output().expect("run C compiler");
    assert!(
        res.status.success(),
        "failed to compile addon:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    out
}

#[test]
fn cli_addon_permissions_require_cache_and_dlopen() {
    let dir = Dir::new("napi-cli");
    let addon = compile_cli_addon(&dir.0, "calc");
    let addon_lit = serde_json::to_string(&addon.to_string_lossy().into_owned()).unwrap();

    // 1. Default permission mode: addon disabled -> ERR_DLOPEN_DISABLED, permission.has('addon') === false.
    let denied = verve(
        &[
            "--allow-read",
            "-e",
            &format!(
                "let c1 = '', c2 = ''; \
                 try {{ require({addon_lit}); }} catch (e) {{ c1 = e.code; }} \
                 try {{ process.dlopen({{ exports: {{}} }}, {addon_lit}); }} catch (e) {{ c2 = e.code; }} \
                 console.log(process.permission.has('addon'), c1, c2);"
            ),
        ],
        &dir.0,
        b"",
    );
    assert_eq!(denied.code, 0, "{}", denied.stderr);
    assert_eq!(
        denied.stdout.trim(),
        "false ERR_DLOPEN_DISABLED ERR_DLOPEN_DISABLED"
    );

    // 2. --allow-addons without --allow-read: filesystem permission still enforced (ERR_ACCESS_DENIED).
    let no_read = verve(
        &[
            "--allow-addons",
            "-e",
            &format!(
                "try {{ process.dlopen({{ exports: {{}} }}, {addon_lit}); console.log('ok'); }} \
                 catch (e) {{ console.log(process.permission.has('addon'), e.code); }}"
            ),
        ],
        &dir.0,
        b"",
    );
    assert_eq!(no_read.code, 0, "{}", no_read.stderr);
    assert_eq!(no_read.stdout.trim(), "true ERR_ACCESS_DENIED");

    // 3. -A --no-addons disables addons even under -A.
    let no_addons = verve(
        &[
            "-A",
            "--no-addons",
            "-e",
            &format!(
                "try {{ require({addon_lit}); }} catch (e) {{ console.log(process.permission.has('addon'), e.code); }}"
            ),
        ],
        &dir.0,
        b"",
    );
    assert_eq!(no_addons.code, 0, "{}", no_addons.stderr);
    assert_eq!(no_addons.stdout.trim(), "false ERR_DLOPEN_DISABLED");

    // 4. --allow-addons --allow-read: require('./calc.node'), require('./calc'), require.cache, process.dlopen.
    let allowed = verve(
        &[
            "--allow-addons",
            "--allow-read",
            "-e",
            &format!(
                "const a = require('./calc.node'); \
                 const b = require('./calc'); \
                 const m = {{ exports: {{}} }}; \
                 process.dlopen(m, {addon_lit}); \
                 console.log(process.permission.has('addon'), a === b, a.mul(6, 7), a.initCount, m.exports.mul(3, 9), m.exports.initCount);"
            ),
        ],
        &dir.0,
        b"",
    );
    assert_eq!(allowed.code, 0, "{}", allowed.stderr);
    assert_eq!(allowed.stdout.trim(), "true true 42 1 27 2");

    // 5. Missing/invalid addon under -A throws ERR_DLOPEN_FAILED.
    let bad = dir.file("broken.node", "not a shared library");
    let bad_lit = serde_json::to_string(&bad.to_string_lossy().into_owned()).unwrap();
    let failed = verve(
        &[
            "-A",
            "-e",
            &format!(
                "try {{ require({bad_lit}); console.log('ok'); }} catch (e) {{ console.log(e.code); }}"
            ),
        ],
        &dir.0,
        b"",
    );
    assert_eq!(failed.code, 0, "{}", failed.stderr);
    assert_eq!(failed.stdout.trim(), "ERR_DLOPEN_FAILED");
}
