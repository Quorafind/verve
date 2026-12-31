//! `systemPreferences`, as Electron 39 has it: the accent colour, the system colours, the animation
//! settings and the media-access status, on an `EventEmitter`. What macOS has besides is [`mac`]'s;
//! elsewhere it is not defined, as in Electron (`typeof systemPreferences.getUserDefault` is
//! `'undefined'` on Windows), so code that feature-detects it takes its other branch.

#[cfg(target_os = "macos")]
pub(crate) mod mac;

use boa_engine::{Context, JsResult, JsValue};
use verve::native;

use super::define::{self, Args};
use super::shared;
use crate::os::SystemColor;

/// The `systemPreferences` module.
///
/// # Errors
///
/// A property that could not be defined.
pub(crate) fn make(context: &mut Context) -> JsResult<JsValue> {
    let emitter = define::emitter(context)?;
    let module = emitter.construct(&[], None, context)?;
    native::exports(
        context,
        &module,
        &[
            ("getAccentColor", 0, |_, _, _| {
                Ok(native::js_text(&crate::os::accent_color()))
            }),
            ("getColor", 1, color),
            ("getAnimationSettings", 0, animation_settings),
            ("getMediaAccessStatus", 1, media_access_status),
        ],
    )?;
    #[cfg(target_os = "macos")]
    {
        native::exports(context, &module, mac::METHODS)?;
        native::accessors(context, &module, mac::ACCESSORS)?;
    }
    Ok(module.into())
}

/// `getColor(name)`: `#RRGGBBAA`; a name Electron does not know is `Unknown color: <name>`.
fn color(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = Args::new(args).string(0, "color", context)?;
    match SystemColor::named(&name) {
        Some(color) => {
            let dark = shared(context).hub.dark();
            Ok(native::js_text(&crate::os::system_color(color, dark)))
        }
        None => Err(define::error(&format!("Unknown color: {name}"))),
    }
}

fn animation_settings(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let rich = crate::os::animations_enabled();
    let fields = [
        ("shouldRenderRichAnimation", rich.into()),
        ("scrollAnimationsEnabledBySystem", rich.into()),
        ("prefersReducedMotion", (!rich).into()),
    ];
    Ok(define::record(context, &fields)?.into())
}

/// `getMediaAccessStatus(mediaType)`: Windows asks the user per app in its own settings, which
/// Verve does not read, so access is `'granted'`; macOS says what the person answered.
fn media_access_status(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = Args::new(args).string(0, "mediaType", context)?;
    #[cfg(target_os = "macos")]
    if let Some(status) = crate::os::media_access(&kind) {
        return Ok(native::js_text(status));
    }
    match kind.as_str() {
        "microphone" | "camera" | "screen" => Ok(native::js_text("granted")),
        _ => Err(define::error("Invalid media type")),
    }
}
