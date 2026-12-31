//! `app`'s protocol clients on macOS, as Electron's `browser_mac.mm` has them: Launch Services keeps
//! the app that opens each URL scheme, by its bundle identifier. An app that is not in a bundle has
//! none and cannot be a client, and a shell without a desktop changes nothing.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{self, js_text};
use verve_browser_components::default_app::{self, Handler};

use crate::api::define::{self, Args};
use crate::os::on_desktop;

/// The handler of the scheme given as `protocol`; an empty one has none.
fn handler_of(args: &[JsValue], context: &mut Context) -> JsResult<(String, Option<Handler>)> {
    let protocol = Args::new(args).string(0, "protocol", context)?;
    let handler = default_app::handler(&format!("{protocol}://"));
    Ok((protocol, handler))
}

pub(super) fn set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let protocol = Args::new(args).string(0, "protocol", context)?;
    let may = !protocol.is_empty() && on_desktop();
    Ok((may && default_app::register(&protocol)).into())
}

pub(super) fn is_default(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (_, handler) = handler_of(args, context)?;
    Ok(handler.is_some_and(|app| app.ours).into())
}

pub(super) fn remove(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (protocol, handler) = handler_of(args, context)?;
    let may = handler.is_some_and(|app| app.ours) && on_desktop();
    Ok((may && default_app::unregister(&protocol)).into())
}

pub(super) fn name_for(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let url = Args::new(args).string(0, "url", context)?;
    let name = default_app::handler(&url).map(|app| app.name);
    Ok(js_text(&name.unwrap_or_default()))
}

pub(super) fn info_for(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let url = Args::new(args).string(0, "url", context)?;
    let outcome = match default_app::handler(&url) {
        Some(app) => {
            let path = js_text(&app.path.to_string_lossy());
            let info = define::record(context, &[("name", js_text(&app.name)), ("path", path)])?;
            Ok(info.into())
        }
        None => Err(define::error("Unable to retrieve installation path to app")),
    };
    native::settled(outcome, context)
}
