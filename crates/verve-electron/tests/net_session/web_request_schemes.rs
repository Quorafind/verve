//! A `webRequest` filter may name a custom scheme the app registered as `standard`, and only
//! such a scheme. Electron 39.8.10 accepts `app://*/*` after
//! `registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true } }])` and throws
//! `Invalid url pattern zzz://*/*: Wrong scheme type.` for a scheme nobody registered.
#![allow(clippy::unwrap_used)]

use crate::support;
#[test]
fn a_standard_custom_scheme_is_a_valid_filter_pattern() {
    let out = support::report_of(
        r"
const { app, protocol, session } = require('electron');
globalThis.out = { results: [] };
protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }]);
app.whenReady().then(() => {
  for (const pattern of ['app://*/*', 'app://example.test/*/*', 'zzz://*/*']) {
    try {
      session.defaultSession.webRequest.onBeforeRequest({ urls: [pattern] }, (details, callback) => callback({}));
      out.results.push(pattern + ' ok');
    } catch (error) {
      out.results.push(pattern + ' ' + error.message);
    }
  }
  out.done = true;
});
",
        &[],
    );
    assert_eq!(
        out["results"],
        serde_json::json!([
            "app://*/* ok",
            "app://example.test/*/* ok",
            "zzz://*/* Invalid url pattern zzz://*/*: Wrong scheme type."
        ])
    );
}
