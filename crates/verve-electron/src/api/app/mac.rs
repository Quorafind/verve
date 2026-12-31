//! What `app` has on macOS only: `app.dock`, hiding the app, its place in the Dock and the calls of
//! Handoff and the sandbox. An app that runs on macOS calls these without asking whether they are
//! there, so each is a function that does what it can and answers as Electron does.
//!
//! What AppKit does is the shell's ([`AppOp`]); what is asked back is answered here from what was
//! set, as Electron answers most of it.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use boa_engine::native_function::NativeFunctionPointer;
use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, js_text};

use super::shared;
use crate::api::define::{self, Args, Fields};
use crate::api::{menu_state, native_image};
use crate::msg::{AboutPanel, Activation, AppOp, MenuOp, ToShell};
use crate::pixels::NativeImage;

/// What the app set of its own standing with the system.
#[derive(Default)]
struct Standing {
    bounces: Cell<u32>,
    badge: RefCell<String>,
    menu: RefCell<Option<JsObject>>,
    activation: Cell<Option<Activation>>,
    hidden: Cell<bool>,
    secure_input: Cell<bool>,
    activity: RefCell<String>,
    about: RefCell<AboutPanel>,
}

fn standing(context: &mut Context) -> &Standing {
    if context.get_data::<Standing>().is_none() {
        context.insert_data(Standing::default());
    }
    context.get_data::<Standing>().expect("inserted above")
}

fn tell(context: &mut Context, op: AppOp) {
    shared(context).hub.to_shell(ToShell::App(op));
}

pub(super) const METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("hide", 0, |_, _, cx| {
        standing(cx).hidden.set(true);
        tell(cx, AppOp::Hide);
        Ok(JsValue::undefined())
    }),
    ("show", 0, |_, _, cx| {
        standing(cx).hidden.set(false);
        tell(cx, AppOp::Unhide);
        Ok(JsValue::undefined())
    }),
    ("isHidden", 0, |_, _, cx| {
        let told = standing(cx).hidden.get();
        // The person hides the app too, which only the system knows of.
        Ok(crate::os::app_hidden().unwrap_or(told).into())
    }),
    ("isActive", 0, |_, _, cx| Ok(is_active(cx).into())),
    ("setActivationPolicy", 1, set_activation_policy),
    ("isInApplicationsFolder", 0, |_, _, _| {
        Ok(in_applications_folder(&crate::launcher::exe_path()).into())
    }),
    // The person is not asked to let the app move itself, so it never has.
    ("moveToApplicationsFolder", 0, |_, _, _| Ok(false.into())),
    ("setUserActivity", 2, set_user_activity),
    ("getCurrentActivityType", 0, |_, _, cx| {
        Ok(js_text(&standing(cx).activity.borrow()))
    }),
    ("invalidateCurrentActivity", 0, end_user_activity),
    ("resignCurrentActivity", 0, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    ("updateCurrentActivity", 2, |_, args, cx| {
        let kind = Args::new(args).string(0, "type", cx)?;
        Args::new(args).require(2)?;
        // Only the activity that is current can be updated.
        let current = standing(cx).activity.borrow().clone();
        if kind != current {
            return Err(define::error(&format!(
                "Activity type '{kind}' is not current"
            )));
        }
        Ok(JsValue::undefined())
    }),
    ("isSecureKeyboardEntryEnabled", 0, |_, _, cx| {
        Ok(standing(cx).secure_input.get().into())
    }),
    ("setSecureKeyboardEntryEnabled", 1, |_, args, cx| {
        let on = arg(args, 0).to_boolean();
        if standing(cx).secure_input.replace(on) != on {
            tell(cx, AppOp::SecureInput(on));
        }
        Ok(JsValue::undefined())
    }),
    // Only an app in the App Store's sandbox has bookmarks to open; the answer ends the access.
    ("startAccessingSecurityScopedResource", 1, |_, args, cx| {
        Args::new(args).string(0, "bookmarkData", cx)?;
        let stop = native::function(cx, "", 0, |_, _, _| Ok(JsValue::undefined()));
        Ok(stop.into())
    }),
];

/// `app.dock`.
pub(super) fn dock(context: &mut Context) -> JsResult<JsObject> {
    let dock = native::object(context);
    native::exports(
        context,
        &dock,
        &[
            ("bounce", 0, bounce),
            ("cancelBounce", 1, |_, args, cx| {
                let id = Args::new(args).f64(0, "id", cx)? as i64;
                if let Ok(id) = u32::try_from(id) {
                    tell(cx, AppOp::CancelBounce(id));
                }
                Ok(JsValue::undefined())
            }),
            ("downloadFinished", 1, |_, args, cx| {
                let path = Args::new(args).string(0, "filePath", cx)?;
                tell(cx, AppOp::DownloadFinished(path));
                Ok(JsValue::undefined())
            }),
            ("setBadge", 1, |_, args, cx| {
                let text = Args::new(args).string(0, "text", cx)?;
                set_badge(cx, text);
                Ok(JsValue::undefined())
            }),
            ("getBadge", 0, |_, _, cx| {
                Ok(js_text(&standing(cx).badge.borrow()))
            }),
            ("hide", 0, |_, _, cx| {
                activate(cx, Activation::Accessory);
                Ok(JsValue::undefined())
            }),
            ("show", 0, |_, _, cx| {
                activate(cx, Activation::Regular);
                native::settled(Ok(JsValue::undefined()), cx)
            }),
            ("isVisible", 0, |_, _, cx| {
                let set = standing(cx).activation.get();
                let in_dock = set.map(|set| set == Activation::Regular);
                Ok(in_dock.unwrap_or_else(crate::os::app_in_dock).into())
            }),
            ("setMenu", 1, set_menu),
            ("getMenu", 0, |_, _, cx| {
                let menu = standing(cx).menu.borrow().clone();
                Ok(menu.map_or(JsValue::null(), JsValue::from))
            }),
            ("setIcon", 1, set_icon),
        ],
    )?;
    Ok(dock)
}

/// Whether the app is the one in front: what the system says, or without a desktop whether one of
/// its windows has the focus.
fn is_active(context: &mut Context) -> bool {
    crate::os::app_active().unwrap_or_else(|| {
        let windows = shared(context).windows.newest_first();
        windows.iter().any(|window| window.state.borrow().focused)
    })
}

/// `app.dock.bounce([type])`: the request's id, or -1 while the app is in front, which the system
/// does not bounce.
fn bounce(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = match arg(args, 0) {
        given if given.is_undefined() => "informational".into(),
        _ => Args::new(args).string(0, "type", context)?,
    };
    if is_active(context) {
        return Ok((-1).into());
    }
    let id = standing(context).bounces.get() + 1;
    standing(context).bounces.set(id);
    let critical = kind == "critical";
    tell(context, AppOp::Bounce { id, critical });
    Ok(id.into())
}

/// The text on the Dock icon, which `app.setBadgeCount` writes too.
pub(super) fn set_badge(context: &mut Context, text: String) {
    standing(context).badge.replace(text.clone());
    tell(context, AppOp::Badge(text));
}

fn set_menu(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let menu = arg(args, 0);
    let id = match menu.is_null() {
        true => None,
        false => Some(menu_state::attach(&menu, context)?),
    };
    standing(context).menu.replace(menu.as_object());
    menu_state::send(context, MenuOp::SetDockMenu(id));
    Ok(JsValue::undefined())
}

/// `app.dock.setIcon(image)`: a `NativeImage` or the path of a picture.
fn set_icon(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let given = arg(args, 0);
    let image = match given.as_string() {
        Some(path) => {
            let path = path.to_std_string_escaped();
            let image = NativeImage::from_path(Path::new(&path));
            if image.is_empty() {
                let message = format!("Failed to load image from path '{path}'");
                return Err(define::error(&message));
            }
            Some(image)
        }
        None if given.is_null() => None,
        None => {
            let image = native_image::image_of(&given);
            Some(image.ok_or_else(|| Args::new(args).conversion_failure(0))?)
        }
    };
    tell(context, AppOp::DockIcon(image.map(Arc::new)));
    Ok(JsValue::undefined())
}

fn activate(context: &mut Context, activation: Activation) {
    standing(context).activation.set(Some(activation));
    tell(context, AppOp::Activation(activation));
}

fn set_activation_policy(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let policy = Args::new(args).string(0, "policy", context)?;
    let activation = match policy.as_str() {
        "regular" => Activation::Regular,
        "accessory" => Activation::Accessory,
        "prohibited" => Activation::Prohibited,
        _ => {
            return Err(define::error(
                "Invalid activation policy: must be one of 'regular', 'accessory', or 'prohibited'",
            ));
        }
    };
    activate(context, activation);
    Ok(JsValue::undefined())
}

/// Whether the program at `exe` is in the `Applications` folder of the system or of the user.
fn in_applications_folder(exe: &Path) -> bool {
    let home = std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Applications"));
    let system = Some(PathBuf::from("/Applications"));
    [system, home]
        .into_iter()
        .flatten()
        .any(|folder| exe.starts_with(folder))
}

/// `app.setUserActivity(type, userInfo[, webpageURL])`: remembered, for `getCurrentActivityType`;
/// it is not offered to the user's other devices.
fn set_user_activity(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = Args::new(args).string(0, "type", context)?;
    Args::new(args).require(2)?;
    standing(context).activity.replace(kind);
    Ok(JsValue::undefined())
}

fn end_user_activity(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    standing(context).activity.take();
    Ok(JsValue::undefined())
}

/// `app.setAboutPanelOptions(options)`.
pub(super) fn set_about(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let options = Args::new(args).object_opt(0, "options", context)?;
    let fields = Fields::new(options.as_ref());
    let panel = AboutPanel {
        application_name: fields.string("applicationName", context)?,
        application_version: fields.string("applicationVersion", context)?,
        version: fields.string("version", context)?,
        copyright: fields.string("copyright", context)?,
        credits: fields.string("credits", context)?,
    };
    standing(context).about.replace(panel);
    Ok(JsValue::undefined())
}

/// `app.showAboutPanel()`. A program that is no bundle has nothing the system could say of it, so
/// the app's own name and version stand in for what was not set.
pub(super) fn show_about(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut panel = standing(context).about.borrow().clone();
    let state = shared(context);
    let name = || state.app.name();
    let version = || state.app.version.borrow().clone();
    panel.application_name.get_or_insert_with(name);
    panel.application_version.get_or_insert_with(version);
    tell(context, AppOp::About(Box::new(panel)));
    Ok(JsValue::undefined())
}

/// Puts `dock` on the app object.
pub(super) fn install(context: &mut Context, app: &JsObject) -> JsResult<()> {
    native::methods(context, app, METHODS)?;
    let dock = dock(context)?;
    native::hidden(app, js_string!("dock"), dock, context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_is_installed_when_it_is_in_an_applications_folder() {
        let inside = Path::new("/Applications/App.app/Contents/MacOS/app");
        assert!(in_applications_folder(inside));
        assert!(!in_applications_folder(Path::new(
            "/Volumes/App/App.app/Contents/MacOS/app"
        )));
        assert!(!in_applications_folder(Path::new("/ApplicationsOld/app")));
    }
}
