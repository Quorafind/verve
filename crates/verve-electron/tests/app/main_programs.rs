//! Electron's main process has all of Node (`child_process` and N-API native addons included),
//! including loading `.node` addons packed in `app.asar` or `app.asar.unpacked`. Unsandboxed
//! renderers may load native addons while `sandbox: true` renderers cannot.

use crate::support::{App, TIMEOUT, report_of, try_compile_test_addon};

const NAPI_ADDON_C: &str = r#"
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
  napi_value fn;
  CALL(napi_create_function, env, "mul", (size_t)-1, mul_fn, NULL, &fn);
  CALL(napi_set_named_property, env, exports, "mul", fn);
  return exports;
}
"#;

fn wait_out(app: &App) -> serde_json::Value {
    let finished = |app: &App| {
        app.eval_main("globalThis.out && (globalThis.out.done || globalThis.out.threw) || false")
            != "false"
    };
    assert!(
        app.run_until(finished, TIMEOUT),
        "console: {:?}",
        app.console()
    );
    let out: serde_json::Value =
        serde_json::from_str(&app.eval_main("globalThis.out")).expect("out is JSON");
    assert!(
        out.get("threw").is_none(),
        "{out}; console: {:?}",
        app.console()
    );
    out
}

/// The main process runs a program and reads what it printed; a page with `nodeIntegration` asks
/// for the same and is refused.
#[test]
fn the_main_process_starts_programs_and_a_page_realm_does_not() {
    let main = r#"
        const { BrowserWindow } = require('electron');
        const cp = require('child_process');
        const [file, args] = process.platform === 'win32'
            ? ['cmd', ['/c', 'echo', 'spawned']]
            : ['sh', ['-c', 'echo spawned']];
        globalThis.out = { main: cp.execFileSync(file, args).toString().trim() };
        const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
        win.webContents.on('page-title-updated', (event, title) => {
            if (title.startsWith('R:')) { out.page = title; out.done = true; }
        });
        const page = "<script>let r; try { const cp = require('child_process'); const run = process.platform === 'win32' ? cp.spawnSync('cmd', ['/c', 'echo', 'x']) : cp.spawnSync('sh', ['-c', 'echo x']); r = run.error ? 'denied' : 'spawned'; } catch (e) { r = 'denied'; } document.title = 'R:' + r;</script>";
        win.loadURL('data:text/html,' + page);
    "#;
    let out = report_of(main, &[]);
    assert_eq!(out["main"], "spawned");
    assert_eq!(out["page"], "R:denied", "{out} (timeout {TIMEOUT:?})");
}

/// Main process loads a `.node` addon from disk, packed inside `app.asar` (materialized through
/// `AsarOverlay::materialize()`), and from `app.asar.unpacked`.
#[test]
fn main_process_loads_disk_asar_packed_and_unpacked_napi_addons() {
    let build = App::scratch_dir("napi-main");
    let Some(built) = try_compile_test_addon(&build, "calc", NAPI_ADDON_C) else {
        let _ = std::fs::remove_dir_all(&build);
        return;
    };
    let bytes = std::fs::read(&built).expect("read compiled .node");
    let _ = std::fs::remove_dir_all(&build);

    let main = r#"
        const path = require('node:path');
        globalThis.out = {};
        try {
          const disk = require(path.join(__dirname, 'plain.node'));
          const packedPath = path.join(__dirname, 'app.asar', 'native', 'packed.node');
          const unpackedPath = path.join(__dirname, 'app.asar', 'native', 'unpacked.node');
          const packed = require(packedPath);
          const unpacked = require(unpackedPath);
          const manual = { exports: {} };
          process.dlopen(manual, packedPath);
          out.disk = disk.mul(6, 7);
          out.packed = packed.mul(3, 9);
          out.unpacked = unpacked.mul(4, 8);
          out.dlopenPacked = manual.exports.mul(5, 5);
          out.done = true;
        } catch (e) {
          out.threw = `${e.code || e.name}: ${e.message}`;
        }
    "#;
    let app = App::launch_script_with_asar_entries(
        main,
        &[("plain.node", &bytes)],
        &[
            ("native/packed.node", &bytes, false),
            ("native/unpacked.node", &bytes, true),
        ],
    );
    let out = wait_out(&app);
    assert_eq!(out["disk"], 42);
    assert_eq!(out["packed"], 27);
    assert_eq!(out["unpacked"], 32);
    assert_eq!(out["dlopenPacked"], 25);
}

fn check_kernel_dlopen_disabled(addon_path: &std::path::Path) {
    // Kernel permission gate matching `sandbox: true` (`addon: false`): even with filesystem read
    // allowed, both `require` and `process.dlopen` throw ERR_DLOPEN_DISABLED.
    let mut rt = verve::Runtime::new();
    rt.set_permissions(verve::Permissions {
        fs_read: verve::FsAccess::All,
        addon: false,
        ..verve::Permissions::default()
    });
    let req = rt.global_require_in(addon_path.parent().expect("addon dir"));
    rt.context()
        .register_global_property(
            boa_engine::js_string!("require"),
            req,
            boa_engine::property::Attribute::all(),
        )
        .expect("register require");
    let lit = serde_json::to_string(&addon_path.to_string_lossy().into_owned()).expect("json path");
    let code = format!(
        "(() => {{ \
           let c1 = '', c2 = ''; \
           try {{ require({lit}); }} catch (e) {{ c1 = e.code; }} \
           try {{ process.dlopen({{ exports: {{}} }}, {lit}); }} catch (e) {{ c2 = e.code; }} \
           return c1 + '|' + c2; \
         }})()"
    );
    let result = rt
        .eval(&code)
        .expect("eval succeeded")
        .to_string(rt.context())
        .expect("to_string")
        .to_std_string_escaped();
    assert_eq!(result, "ERR_DLOPEN_DISABLED|ERR_DLOPEN_DISABLED");
}

const PRELOAD_SANDBOX_JS: &str = r#"
const { ipcRenderer } = require('electron');
let err = '';
try { require('./plain.node'); } catch (e) { err = `${e.name}:${e.message}`; }
ipcRenderer.send('sandbox-preload', {
  sandboxed: process.sandboxed,
  dlopenType: typeof process.dlopen,
  err,
});
"#;

const UNSANDBOXED_HTML: &str = r#"<!doctype html><script>
const { ipcRenderer } = require('electron');
const path = require('node:path');
const dir = ipcRenderer.sendSync('app-dir');
const disk = require(path.join(dir, 'plain.node'));
const packed = require(path.join(dir, 'app.asar', 'native', 'packed.node'));
ipcRenderer.send('unsandboxed-page', { disk: disk.mul(5, 8), packed: packed.mul(7, 9) });
</script>"#;

const SANDBOXED_HTML: &str = r#"<!doctype html><script>
document.title = 'SB:' + typeof require + ':' + typeof process;
</script>"#;

const RENDERER_NAPI_MAIN_JS: &str = r#"
const { app, BrowserWindow, ipcMain } = require('electron');
const path = require('node:path');
globalThis.out = {};
const checkDone = () => {
  if (out.unsandboxed && out.sandboxPage && out.sandboxPreload) out.done = true;
};
ipcMain.on('app-dir', (event) => { event.returnValue = __dirname; });
ipcMain.on('unsandboxed-page', (_e, data) => { out.unsandboxed = data; checkDone(); });
ipcMain.on('sandbox-preload', (_e, data) => { out.sandboxPreload = data; checkDone(); });
app.whenReady().then(() => {
  const w1 = new BrowserWindow({
    show: false,
    webPreferences: { nodeIntegration: true, contextIsolation: false, sandbox: false },
  });
  w1.loadFile(path.join(__dirname, 'unsandboxed.html'));

  const w2 = new BrowserWindow({
    show: false,
    webPreferences: {
      nodeIntegration: true,
      contextIsolation: false,
      sandbox: true,
      preload: path.join(__dirname, 'preload_sb.js'),
    },
  });
  w2.webContents.on('page-title-updated', (_e, title) => {
    if (title.startsWith('SB:')) { out.sandboxPage = title; checkDone(); }
  });
  w2.loadFile(path.join(__dirname, 'sandboxed.html'));
});
"#;

/// An unsandboxed renderer with `nodeIntegration` loads `.node` addons (both from disk and packed
/// inside `app.asar`), while a `sandbox: true` renderer has no access and the kernel's sandbox
/// permission gate rejects `dlopen` with `ERR_DLOPEN_DISABLED`.
#[test]
fn unsandboxed_renderer_loads_napi_while_sandboxed_renderer_refuses() {
    let build = App::scratch_dir("napi-renderer");
    let Some(built) = try_compile_test_addon(&build, "calc_r", NAPI_ADDON_C) else {
        let _ = std::fs::remove_dir_all(&build);
        return;
    };
    let bytes = std::fs::read(&built).expect("read compiled .node");
    let app = App::launch_script_with_asar_entries(
        RENDERER_NAPI_MAIN_JS,
        &[
            ("plain.node", &bytes),
            ("preload_sb.js", PRELOAD_SANDBOX_JS.as_bytes()),
            ("unsandboxed.html", UNSANDBOXED_HTML.as_bytes()),
            ("sandboxed.html", SANDBOXED_HTML.as_bytes()),
        ],
        &[("native/packed.node", &bytes, false)],
    );
    let out = wait_out(&app);
    assert_eq!(out["unsandboxed"]["disk"], 40);
    assert_eq!(out["unsandboxed"]["packed"], 63);
    assert_eq!(out["sandboxPage"], "SB:undefined:undefined");
    assert_eq!(out["sandboxPreload"]["sandboxed"], true);
    assert_eq!(out["sandboxPreload"]["dlopenType"], "undefined");
    assert!(
        out["sandboxPreload"]["err"]
            .as_str()
            .is_some_and(|s| s.contains("module not found")),
        "sandboxed preload must refuse requiring .node: {out}"
    );
    check_kernel_dlopen_disabled(&built);
    let _ = std::fs::remove_dir_all(&build);
}
