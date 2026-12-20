//! Integration tests for `utilityProcess.fork()` and `process.parentPort`:
//! spawning, bidirectional `postMessage`, transferring `MessagePortMain`, `args`/`env`/`cwd`,
//! ESM entry scripts, `kill()`, normal exit code 0, explicit `process.exit(code)`, and
//! uncaught exception exit code 1.
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use serde_json::json;

use crate::support::{App, TIMEOUT};

const INSPECT_WORKER: &str = r#"
const path = require('node:path');

process.parentPort.on('message', (e) => {
  const msg = e.data;
  if (msg && msg.cmd === 'inspect') {
    process.parentPort.postMessage({
      kind: 'info',
      type: process.type,
      args: process.argv.slice(2),
      execArgv: process.execArgv,
      envVal: process.env.UTIL_TEST_VAR,
      cwdBase: path.basename(process.cwd()),
    });
  } else if (msg && msg.cmd === 'port' && e.ports.length === 1) {
    const port = e.ports[0];
    port.on('message', (pe) => {
      port.postMessage({ echoed: pe.data, from: 'utility' });
      port.close();
      process.parentPort.close();
    });
    port.start();
    process.parentPort.postMessage({ kind: 'port-ready' });
  }
});
process.parentPort.start();
"#;

const INSPECT_MAIN_TEMPLATE: &str = r#"
const path = require('node:path');
const { app, utilityProcess, MessageChannelMain } = require('electron');

globalThis.events = [];
globalThis.info = null;
globalThis.portReply = null;
globalThis.pids = [];
globalThis.done = false;

app.whenReady().then(() => {
  const child = utilityProcess.fork(
    path.join(__dirname, 'worker.js'),
    ['--alpha', 'beta'],
    {
      cwd: __CWD__,
      env: { UTIL_TEST_VAR: 'hello-env' },
      execArgv: ['--custom-flag'],
      serviceName: 'test-worker',
      allowLoadingUnsignedLibraries: true,
    },
  );
  globalThis.pids.push(child.pid);
  child.on('spawn', () => {
    globalThis.events.push('spawn');
    globalThis.pids.push(child.pid);
    child.postMessage({ cmd: 'inspect' });
  });
  const ch = new MessageChannelMain();
  ch.port1.on('message', (e) => { globalThis.portReply = e.data; ch.port1.close(); });
  ch.port1.start();
  child.on('message', (msg) => {
    globalThis.events.push('msg:' + msg.kind);
    if (msg.kind === 'info') {
      globalThis.info = msg;
      child.postMessage({ cmd: 'port' }, [ch.port2]);
    } else if (msg.kind === 'port-ready') {
      ch.port1.postMessage('ping-via-port');
    }
  });
  child.on('exit', (code) => {
    globalThis.events.push('exit:' + code);
    globalThis.pids.push(child.pid === undefined ? null : child.pid);
    globalThis.done = true;
  });
});
"#;

#[test]
fn utility_process_fork_bidirectional_messages_ports_args_env_and_cwd() {
    let work_dir = App::scratch_dir("utility-cwd");
    let work_dir_json = serde_json::to_string(&work_dir.to_string_lossy()).unwrap();
    let main = INSPECT_MAIN_TEMPLATE.replace("__CWD__", &work_dir_json);

    let app = App::launch_script(&main, &[("worker.js", INSPECT_WORKER)]);
    assert!(
        app.run_until(|app| app.eval_main("done") == "true", TIMEOUT),
        "console: {:?}",
        app.console()
    );
    let events: serde_json::Value = serde_json::from_str(&app.eval_main("events")).unwrap();
    assert_eq!(
        events,
        json!(["spawn", "msg:info", "msg:port-ready", "exit:0"])
    );
    let info: serde_json::Value = serde_json::from_str(&app.eval_main("info")).unwrap();
    assert_eq!(
        info,
        json!({
            "kind": "info",
            "type": "utility",
            "args": ["--alpha", "beta"],
            "execArgv": ["--custom-flag"],
            "envVal": "hello-env",
            "cwdBase": work_dir.file_name().unwrap().to_string_lossy(),
        })
    );
    let port_reply: serde_json::Value = serde_json::from_str(&app.eval_main("portReply")).unwrap();
    assert_eq!(
        port_reply,
        json!({ "echoed": "ping-via-port", "from": "utility" })
    );
    let pids: serde_json::Value = serde_json::from_str(&app.eval_main("pids")).unwrap();
    let arr = pids.as_array().unwrap();
    assert!(arr[0].as_u64().unwrap() > 0 && arr[0] == arr[1] && arr[2].is_null());
    let _ = std::fs::remove_dir_all(&work_dir);
}

#[test]
fn utility_process_supports_esm_kill_explicit_exit_and_uncaught_exception() {
    let esm_worker = r#"
const value = await Promise.resolve(42);
process.parentPort.postMessage({ esm: value });
"#;
    let hang_worker = r#"
process.parentPort.start();
process.parentPort.postMessage('ready-to-die');
setInterval(() => {}, 1000);
"#;
    let crash_worker = r#"
throw new Error('utility boom');
"#;
    let code_worker = r#"
process.exit(7);
"#;

    let main = r#"
const path = require('node:path');
const { app, utilityProcess } = require('electron');

globalThis.out = { esm: null, killed: null, crash: null, explicit: null };

app.whenReady().then(() => {
  const esm = utilityProcess.fork(path.join(__dirname, 'esm.mjs'));
  let esmMsg = null;
  esm.on('message', (m) => { esmMsg = m; });
  esm.on('exit', (code) => { globalThis.out.esm = { msg: esmMsg, code }; });

  const hang = utilityProcess.fork(path.join(__dirname, 'hang.js'));
  let killRet = [];
  hang.on('message', () => {
    killRet.push(hang.kill());
    killRet.push(hang.kill());
  });
  hang.on('exit', (code) => { globalThis.out.killed = { ret: killRet, code, pid: hang.pid === undefined }; });

  const crash = utilityProcess.fork(path.join(__dirname, 'crash.js'));
  crash.on('exit', (code) => { globalThis.out.crash = code; });

  const explicit = utilityProcess.fork(path.join(__dirname, 'code.js'));
  explicit.on('exit', (code) => { globalThis.out.explicit = code; });
});
"#;

    let app = App::launch_script(
        main,
        &[
            ("esm.mjs", esm_worker),
            ("hang.js", hang_worker),
            ("crash.js", crash_worker),
            ("code.js", code_worker),
        ],
    );
    assert!(
        app.run_until(
            |app| app.eval_main(
                "out.esm !== null && out.killed !== null && out.crash !== null && out.explicit !== null"
            ) == "true",
            Duration::from_secs(15)
        ),
        "out: {}, console: {:?}",
        app.eval_main("out"),
        app.console()
    );
    let out: serde_json::Value = serde_json::from_str(&app.eval_main("out")).unwrap();
    assert_eq!(out["esm"], json!({ "msg": { "esm": 42 }, "code": 0 }));
    assert_eq!(
        out["killed"],
        json!({ "ret": [true, false], "code": 1, "pid": true })
    );
    assert_eq!(out["crash"], json!(1));
    assert_eq!(out["explicit"], json!(7));
}
