//! `navigator`, as Obsidian's desktop app has it: Electron's Chromium, saying so in its user
//! agent, on the machine it runs on.
//!
//! What plugins read of it is mostly what kind of browser and machine they are in —
//! `userAgent`, `platform`, `maxTouchPoints`, `language`, `hardwareConcurrency` — and that is
//! what is here, made the first time it is read. What a page's `navigator` does beyond that
//! (`clipboard`, `geolocation`, `share`…) belongs to the host's window, which may put its own
//! `navigator` in place of this one.

use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};

use crate::native::{array, exports, js_text, object};

/// `process.versions.electron`: the Electron release this runtime answers as.
pub const ELECTRON_VERSION: &str = "39.2.0";
/// `process.versions.chrome`: the Chromium that Electron release is built on.
pub const CHROME_VERSION: &str = "142.0.7444.59";

/// What the user agent says the machine is, and what `navigator.platform` answers.
fn machine() -> (&'static str, &'static str) {
    match std::env::consts::OS {
        "windows" => ("Windows NT 10.0; Win64; x64", "Win32"),
        "macos" => ("Macintosh; Intel Mac OS X 10_15_7", "MacIntel"),
        _ => ("X11; Linux x86_64", "Linux x86_64"),
    }
}

/// What the user agent Electron's renderer sends. An app that has a name and a version puts them
/// in front of Chrome's (`MyApp/1.0 Chrome/…`), as `app.userAgentFallback` does.
pub fn electron_user_agent(app: Option<(&str, &str)>) -> String {
    let app = app.map_or(String::new(), |(name, version)| {
        format!("{name}/{version} ")
    });
    format!(
        "Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) {app}Chrome/{CHROME_VERSION} Electron/{ELECTRON_VERSION} Safari/537.36",
        machine().0
    )
}

pub(crate) fn user_agent() -> String {
    electron_user_agent(None)
}

/// `navigator.appVersion`, from the whole user agent: what follows `Mozilla/`, as browsers
/// answer it.
fn app_version(agent: &str) -> &str {
    agent.trim_start_matches("Mozilla/")
}

/// The user agent `navigator` answers: the embedder's when it set one, else Electron's.
pub(crate) fn agent_of(context: &Context) -> String {
    let set = crate::shared(context).user_agent.borrow().clone();
    set.unwrap_or_else(user_agent)
}

/// Puts `agent`, its `appVersion`, and consistent `userAgentData` on `navigator`.
fn set_agent(navigator: &JsObject, agent: &str, context: &mut Context) -> JsResult<()> {
    navigator.set(js_string!("userAgent"), js_text(agent), false, context)?;
    navigator.set(
        js_string!("appVersion"),
        js_text(app_version(agent)),
        false,
        context,
    )?;
    let data = client_hints(context, agent)?;
    navigator.set(js_string!("userAgentData"), data, false, context)?;
    Ok(())
}

/// Parses brand entries `(brand, major_version)` and full Chromium version from `agent` so
/// `navigator.userAgentData` stays strictly consistent with `navigator.userAgent`.
fn parse_ua_hints(agent: &str) -> (Vec<(String, String)>, Vec<(String, String)>, String) {
    let token_ver = |prefix: &str| -> Option<String> {
        agent.split_whitespace().find_map(|tok| {
            tok.strip_prefix(prefix)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
    };
    let chrome_full = token_ver("Chrome/").unwrap_or_else(|| CHROME_VERSION.to_owned());
    let chrome_major = chrome_full
        .split('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("142")
        .to_owned();
    let mut brands = vec![
        ("Not)A;Brand".to_owned(), "8".to_owned()),
        ("Chromium".to_owned(), chrome_major),
    ];
    let mut full_list = vec![
        ("Not)A;Brand".to_owned(), "8.0.0.0".to_owned()),
        ("Chromium".to_owned(), chrome_full.clone()),
    ];
    if let Some(verve_full) = token_ver("Verve/") {
        let verve_major = verve_full
            .split('.')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("0")
            .to_owned();
        brands.push(("Verve".to_owned(), verve_major));
        full_list.push(("Verve".to_owned(), verve_full));
    }
    (brands, full_list, chrome_full)
}

/// Formats an RFC 9110 `Accept-Language` header value from the realm's `navigator.language`.
pub(crate) fn accept_language(context: &mut Context) -> String {
    let lang = crate::native::lazy_value(context, "navigator")
        .and_then(|nav| nav.as_object())
        .and_then(|nav| nav.get(js_string!("language"), context).ok())
        .and_then(|val| val.as_string())
        .map(|s| s.to_std_string_escaped())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 35
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .unwrap_or_else(|| "en-US".to_owned());
    let primary = lang.replace('_', "-");
    if let Some((base, _)) = primary.split_once('-') {
        if base.eq_ignore_ascii_case("en") {
            format!("{primary},{base};q=0.9")
        } else {
            format!("{primary},{base};q=0.9,en;q=0.8")
        }
    } else if primary.eq_ignore_ascii_case("en") {
        "en-US,en;q=0.9".to_owned()
    } else {
        format!("{primary},en;q=0.8")
    }
}

/// The user agent `navigator` answers from now on, whole. The realm's own record is replaced,
/// and a `navigator` the scripts already read is mended in place; one they never read is made
/// from the record when they do, so this makes nothing they do not ask for.
pub(crate) fn set_user_agent(context: &mut Context, agent: String) {
    crate::shared(context)
        .user_agent
        .borrow_mut()
        .replace(agent);
    let Some(navigator) = crate::native::lazy_value(context, "navigator") else {
        return;
    };
    let Some(navigator) = navigator.as_object() else {
        return;
    };
    let agent = agent_of(context);
    // The scripts' own `navigator` can have been frozen; it then keeps the agent it had, and the
    // record above is what a `navigator` made later answers.
    let _ = set_agent(&navigator, &agent, context);
}

/// `navigator.userAgentData`: W3C User-Agent Client Hints derived from `agent`.
fn client_hints(context: &mut Context, agent: &str) -> JsResult<JsObject> {
    let (brand_pairs, full_pairs, ua_full) = parse_ua_hints(agent);
    let data = object(context);
    let make_brands = |pairs: &[(String, String)], cx: &mut Context| -> JsResult<JsValue> {
        let mut out = Vec::with_capacity(pairs.len());
        for (brand, version) in pairs {
            let entry = object(cx);
            entry.set(js_string!("brand"), js_text(brand), false, cx)?;
            entry.set(js_string!("version"), js_text(version), false, cx)?;
            out.push(entry.into());
        }
        Ok(array(cx, out))
    };
    let brands = make_brands(&brand_pairs, context)?;
    let full_list = make_brands(&full_pairs, context)?;
    data.set(js_string!("brands"), brands, false, context)?;
    data.set(js_string!("mobile"), false, false, context)?;
    let hint_platform = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        _ => "Linux",
    };
    data.set(
        js_string!("platform"),
        js_text(hint_platform),
        false,
        context,
    )?;
    crate::native::hidden(
        &data,
        js_string!("__uaFullVersion"),
        js_text(&ua_full),
        context,
    )?;
    crate::native::hidden(&data, js_string!("__fullVersionList"), full_list, context)?;
    exports(
        context,
        &data,
        &[
            ("getHighEntropyValues", 1, |this, _, cx| {
                let values = object(cx);
                for key in ["brands", "mobile", "platform"] {
                    let value = crate::native::get(this, key, cx)?;
                    values.set(JsString::from(key), value, false, cx)?;
                }
                let arch = if std::env::consts::ARCH == "aarch64" {
                    "arm"
                } else {
                    "x86"
                };
                values.set(js_string!("architecture"), js_text(arch), false, cx)?;
                values.set(js_string!("bitness"), js_text("64"), false, cx)?;
                let full_ver = crate::native::get(this, "__uaFullVersion", cx)?;
                values.set(js_string!("uaFullVersion"), full_ver, false, cx)?;
                let full_list = crate::native::get(this, "__fullVersionList", cx)?;
                values.set(js_string!("fullVersionList"), full_list, false, cx)?;
                values.set(js_string!("platformVersion"), js_text(""), false, cx)?;
                values.set(js_string!("model"), js_text(""), false, cx)?;
                crate::native::settled(Ok(values.into()), cx)
            }),
            ("toJSON", 0, |this, _, cx| {
                let values = object(cx);
                for key in ["brands", "mobile", "platform"] {
                    let value = crate::native::get(this, key, cx)?;
                    values.set(JsString::from(key), value, false, cx)?;
                }
                Ok(values.into())
            }),
        ],
    )?;
    Ok(data)
}

fn make(context: &mut Context) -> JsResult<JsValue> {
    let navigator = object(context);
    let agent = agent_of(context);
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let platform = machine().1;
    let values: [(&str, JsValue); 18] = [
        ("userAgent", js_text(&agent)),
        ("appVersion", js_text(app_version(&agent))),
        ("appName", js_text("Netscape")),
        ("appCodeName", js_text("Mozilla")),
        ("product", js_text("Gecko")),
        ("productSub", js_text("20030107")),
        ("vendor", js_text("Google Inc.")),
        ("vendorSub", js_text("")),
        ("platform", js_text(platform)),
        ("language", js_text("en-US")),
        ("hardwareConcurrency", cores.into()),
        ("deviceMemory", 8.into()),
        ("maxTouchPoints", 0.into()),
        ("onLine", true.into()),
        ("cookieEnabled", true.into()),
        ("pdfViewerEnabled", true.into()),
        ("webdriver", false.into()),
        ("doNotTrack", JsValue::null()),
    ];
    for (key, value) in values {
        navigator.set(JsString::from(key), value, false, context)?;
    }
    let languages = array(context, vec![js_text("en-US"), js_text("en")]);
    navigator.set(js_string!("languages"), languages, false, context)?;

    let data = client_hints(context, &agent)?;
    navigator.set(js_string!("userAgentData"), data, false, context)?;
    exports(
        context,
        &navigator,
        &[
            ("javaEnabled", 0, |_, _, _| Ok(false.into())),
            ("vibrate", 1, |_, _, _| Ok(false.into())),
            ("sendBeacon", 2, |_, _, _| Ok(false.into())),
        ],
    )?;
    Ok(navigator.into())
}

pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    crate::native::lazy_global(context, "navigator", make)
}
