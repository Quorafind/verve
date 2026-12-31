//! What Electron has on macOS only: `app.dock`, the app's place on the desktop, the user's
//! defaults and the notifications of `systemPreferences`, and the window's calls for a Mac.
//!
//! The headless shell has no desktop, so nothing here moves in the Dock, writes a preferences
//! file or is heard by another program.
#![allow(clippy::unwrap_used)]

use serde_json::json;

use crate::system_a::{CATCH, ask, launch};

#[test]
fn the_dock_answers_what_the_app_set() {
    let app = launch();
    let got = ask(
        &app,
        &format!(
            "(async () => {{ const {{ app, Menu }} = electron; const c = {CATCH}; const d = app.dock; const out = {{}};\
              out.empty = d.getBadge(); d.setBadge('3'); out.badge = d.getBadge();\
              app.setBadgeCount(7); out.count = d.getBadge(); app.setBadgeCount(0); out.none = d.getBadge();\
              const menu = Menu.buildFromTemplate([{{ label: 'New' }}]); out.before = d.getMenu();\
              d.setMenu(menu); out.menu = d.getMenu() === menu;\
              d.hide(); out.hidden = d.isVisible(); out.shown = await d.show(); out.visible = d.isVisible();\
              const first = d.bounce(); out.bounce = d.bounce('critical') - first; d.cancelBounce(first);\
              out.icon = c(() => d.setIcon('/nowhere/icon.png')); out.badBadge = c(() => d.setBadge());\
              return out; }})()"
        ),
    );
    assert_eq!(
        [&got["empty"], &got["badge"], &got["count"], &got["none"]],
        ["", "3", "7", ""]
    );
    assert_eq!((&got["before"], &got["menu"]), (&json!(null), &json!(true)));
    assert_eq!(
        (&got["hidden"], &got["visible"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(got["bounce"], 1);
    assert_eq!(
        got["icon"],
        json!([
            "Error",
            "Failed to load image from path '/nowhere/icon.png'"
        ])
    );
    assert_eq!(got["badBadge"][0], "TypeError");
}

#[test]
fn the_app_answers_its_place_on_the_desktop() {
    let app = launch();
    let got = ask(
        &app,
        &format!(
            "(() => {{ const {{ app }} = electron; const c = {CATCH}; const out = {{}};\
              app.hide(); out.hidden = app.isHidden(); app.show(); out.shown = app.isHidden();\
              out.policy = c(() => app.setActivationPolicy('nope')); app.setActivationPolicy('accessory');\
              out.dock = app.dock.isVisible(); app.setActivationPolicy('regular');\
              app.setUserActivity('com.example.read', {{ page: 2 }}); out.activity = app.getCurrentActivityType();\
              app.invalidateCurrentActivity(); out.ended = app.getCurrentActivityType();\
              app.setSecureKeyboardEntryEnabled(true); out.secure = app.isSecureKeyboardEntryEnabled();\
              app.setSecureKeyboardEntryEnabled(false); out.open = app.isSecureKeyboardEntryEnabled();\
              out.folder = app.isInApplicationsFolder(); return out; }})()"
        ),
    );
    assert_eq!(
        (&got["hidden"], &got["shown"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(got["policy"][0], "Error");
    assert_eq!(got["dock"], false);
    assert_eq!(
        (&got["activity"], &got["ended"]),
        (&json!("com.example.read"), &json!(""))
    );
    assert_eq!(
        (&got["secure"], &got["open"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(got["folder"], false);
}

#[test]
fn a_default_comes_back_as_its_type_and_a_wrong_one_is_refused() {
    let app = launch();
    let got = ask(
        &app,
        &format!(
            "(() => {{ const p = electron.systemPreferences; const c = {CATCH}; const out = {{}}; const k = 'VerveScriptDefault';\
              p.registerDefaults({{ [k]: 'first' }}); out.first = p.getUserDefault(k, 'string');\
              const keep = (type, value) => {{ p.setUserDefault(k, type, value); return p.getUserDefault(k, type); }};\
              out.kept = [keep('string', '文'), keep('boolean', true), keep('integer', 7), keep('double', 1.5),\
                keep('url', 'https://example.com/'), keep('array', [1, 'a']), keep('dictionary', {{ a: {{ b: 1 }} }})];\
              p.removeUserDefault(k); out.gone = p.getUserDefault(k, 'string');\
              out.wrong = c(() => p.setUserDefault(k, 'integer', 'x')); out.kind = c(() => p.setUserDefault(k, 'date', 1));\
              return out; }})()"
        ),
    );
    assert_eq!(got["first"], "first");
    assert_eq!(
        got["kept"],
        json!(["文", true, 7, 1.5, "https://example.com/", [1, "a"], { "a": { "b": 1 } }])
    );
    assert_eq!(got["gone"], "");
    assert_eq!(
        got["wrong"],
        json!(["TypeError", "Unable to convert value to: integer"])
    );
    assert_eq!(got["kind"], json!(["TypeError", "Invalid type: date"]));
}

#[test]
fn a_local_notification_reaches_its_listener_until_it_is_unsubscribed() {
    let app = launch();
    let got = ask(
        &app,
        "(async () => { const p = electron.systemPreferences; const heard = [];\
          const wait = async (count) => { for (let i = 0; i < 400 && heard.length < count; i++) await new Promise((r) => setTimeout(r, 5)); };\
          const id = p.subscribeLocalNotification('VerveNews', (name, info) => heard.push([name, info]));\
          const other = p.subscribeLocalNotification('VerveNews', () => heard.push('other'));\
          p.postLocalNotification('VerveNews', { a: [1, 'x'] }); await wait(2);\
          p.unsubscribeLocalNotification(id);\
          p.postLocalNotification('VerveNews', {}); await wait(3); p.unsubscribeLocalNotification(other);\
          return { ids: other - id, heard }; })()",
    );
    assert_eq!(got["ids"], 1);
    assert_eq!(
        got["heard"],
        json!([["VerveNews", { "a": [1, "x"] }], "other", "other"])
    );
}

#[test]
fn a_window_takes_the_calls_of_a_mac_and_answers_its_buttons_place() {
    let app = launch();
    let got = ask(
        &app,
        "(() => { const { BrowserWindow } = electron; const out = {};\
          const w = new BrowserWindow({ show: false, titleBarStyle: 'hidden', trafficLightPosition: { x: 12, y: 14 } });\
          out.placed = w.getWindowButtonPosition(); w.setWindowButtonPosition({ x: 20, y: 9 }); out.moved = w.getWindowButtonPosition();\
          w.setWindowButtonPosition(null); out.own = w.getWindowButtonPosition(); w.setWindowButtonVisibility(false);\
          w.setDocumentEdited(true); out.edited = w.isDocumentEdited(); w.setRepresentedFilename('/tmp/a.txt'); out.file = w.getRepresentedFilename();\
          w.setHasShadow(false); out.shadow = w.hasShadow(); w.setFullScreenable(false); out.full = w.isFullScreenable();\
          w.setVisibleOnAllWorkspaces(true); out.everywhere = w.isVisibleOnAllWorkspaces();\
          w.setHiddenInMissionControl(true); out.mission = w.isHiddenInMissionControl(); w.destroy(); return out; })()",
    );
    assert_eq!(
        got,
        json!({
            "placed": { "x": 12, "y": 14 }, "moved": { "x": 20, "y": 9 }, "own": null,
            "edited": true, "file": "/tmp/a.txt", "shadow": false, "full": false,
            "everywhere": true, "mission": true,
        })
    );
}
