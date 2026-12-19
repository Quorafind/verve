//! `process._linkedBinding('electron_common_v8_util')` and `('electron_common_features')`, which
//! `@electron/remote` reads in both processes. Held to what Electron 39.8.10 answered on Windows:
//! the same seven names in the same order, hidden values that no script lists (and that a frozen
//! object or a Proxy takes), gin's argument errors, one object per binding, and
//! `ERR_INVALID_MODULE` for any other name. The fixture below is written from scratch for the
//! test.
#![allow(clippy::unwrap_used)]

use crate::support;
const PROBE: &str = r#"
const out = [];
const v8 = process._linkedBinding('electron_common_v8_util');
out.push(Object.getOwnPropertyNames(v8).join());
out.push(Object.getOwnPropertyNames(v8).map((k) => v8[k].length + ':' + JSON.stringify(v8[k].name)).join());
const o = {};
out.push(String(v8.getHiddenValue(o, 'simple')));
v8.setHiddenValue(o, 'simple', true);
out.push(String(v8.getHiddenValue(o, 'simple')));
out.push(Reflect.ownKeys(o).length + ':' + Object.keys(o).length + ':' + JSON.stringify(o));
out.push(String(v8.getHiddenValue(globalThis, 'contextId')));
const argError = (f) => { try { f(); return 'none'; } catch (e) { return e.name + '|' + e.code + '|' + e.message; } };
out.push(argError(() => v8.getHiddenValue(1, 'x')));
out.push(argError(() => v8.getHiddenValue(null, 'x')));
out.push(argError(() => v8.getHiddenValue({}, 5)));
out.push(argError(() => v8.getHiddenValue({})));
out.push(argError(() => v8.setHiddenValue('s', 'x', 1)));
out.push(argError(() => v8.getObjectHash()));
const frozen = Object.freeze({});
v8.setHiddenValue(frozen, 'a', 1);
out.push(v8.getHiddenValue(frozen, 'a') + ':' + Reflect.ownKeys(frozen).length);
const target = {};
const proxy = new Proxy(target, {});
v8.setHiddenValue(proxy, 'a', 2);
out.push(v8.getHiddenValue(proxy, 'a') + ':' + v8.getHiddenValue(target, 'a'));
v8.setHiddenValue(o, '__proto__', 5);
out.push(v8.getHiddenValue(o, '__proto__') + ':' + v8.getHiddenValue({}, '__proto__'));
const copy = Object.defineProperties({}, Object.getOwnPropertyDescriptors(o));
out.push(String(v8.getHiddenValue(copy, 'simple')));
const hash = v8.getObjectHash(o);
out.push(String(Number.isInteger(hash) && hash === v8.getObjectHash(o) && hash !== v8.getObjectHash({})));
out.push(String(v8.takeHeapSnapshot()) + ':' + String(v8.runUntilIdle()) + ':' + String(v8.requestGarbageCollectionForTesting()));
out.push(argError(() => v8.triggerFatalErrorForTesting()).split('|').slice(0, 2).join('|'));
const features = process._linkedBinding('electron_common_features');
out.push(Object.keys(features).sort().join());
out.push(String(Object.keys(features).every((k) => typeof features[k]() === 'boolean')));
try { process._linkedBinding('electron_common_nope'); } catch (e) { out.push(e.name + '|' + e.code + '|' + e.message); }
out.push(String(process._linkedBinding('electron_common_v8_util') === v8));
const descriptor = Object.getOwnPropertyDescriptor(process, '_linkedBinding');
out.push(descriptor.enumerable + ':' + descriptor.writable);
out.push(typeof process.electronBinding);
return out;
"#;

const EXPECTED: [&str; 25] = [
    "getHiddenValue,setHiddenValue,getObjectHash,takeHeapSnapshot,requestGarbageCollectionForTesting,triggerFatalErrorForTesting,runUntilIdle",
    "0:\"\",0:\"\",0:\"\",0:\"\",0:\"\",0:\"\",0:\"\"",
    "undefined",
    "true",
    "0:0:{}",
    "undefined",
    "TypeError|undefined|Error processing argument at index 0, conversion failure from ",
    "TypeError|undefined|Error processing argument at index 0, conversion failure from null",
    "TypeError|undefined|Error processing argument at index 1, conversion failure from ",
    "TypeError|undefined|Insufficient number of arguments.",
    "TypeError|undefined|Error processing argument at index 0, conversion failure from s",
    "TypeError|undefined|Insufficient number of arguments.",
    "1:0",
    "2:undefined",
    "5:undefined",
    "undefined",
    "true",
    "undefined:undefined:undefined",
    "Error|ERR_NOT_SUPPORTED",
    "isBuiltinSpellCheckerEnabled,isComponentBuild,isExtensionsEnabled,isFakeLocationProviderEnabled,isPDFViewerEnabled,isPrintingEnabled",
    "true",
    "Error|ERR_INVALID_MODULE|No such binding was linked: electron_common_nope",
    "true",
    "true:true",
    "undefined",
];

fn lines_of(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap()
}

fn check(got: &[String]) {
    assert_eq!(got, EXPECTED);
}

#[test]
fn the_main_process_links_the_bindings_remote_reads() {
    let body = format!("log('R', (() => {{ {PROBE} }})());");
    let lines = support::run_main(&body);
    check(&lines_of(lines[0].strip_prefix("R ").unwrap()));
}

#[test]
fn a_renderer_with_node_links_the_same_bindings() {
    let body = format!(
        "const win = new BrowserWindow({{ show: false, webPreferences: {{ nodeIntegration: true, contextIsolation: false }} }});
await load(win, '<p>x</p>');
const got = await win.webContents.executeJavaScript(`(() => {{ {PROBE} }})()`);
log('R', got);"
    );
    let lines = support::run_main(&body);
    check(&lines_of(lines[0].strip_prefix("R ").unwrap()));
}
