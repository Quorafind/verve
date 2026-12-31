//! `safeStorage`: strings encrypted so that only this user, on this machine, reads them, in the
//! format Electron's `OSCrypt` writes ([`crate::oscrypt`]) so the ciphertexts of an app moved from
//! Electron still open. The key is made on first use: Windows wraps it into `userData/Local State`,
//! macOS keeps it in the user's Keychain. Elsewhere, and in a headless shell on macOS, the module
//! says encryption is not available, as Electron does when it has no key store.

#[cfg(target_os = "macos")]
#[path = "safe_storage/keychain.rs"]
mod store;
#[cfg(not(target_os = "macos"))]
#[path = "safe_storage/local_state.rs"]
mod store;

use boa_engine::{Context, JsResult, JsValue};
use verve::encoding::bytes_of;
use verve::native::{self, arg};

use super::define::{self, Args};

use super::shared;
use crate::oscrypt::OpenError;

/// What the system answered when it was asked for the key.
struct Key(Option<store::Key>);

/// The `safeStorage` module.
///
/// # Errors
///
/// A property that could not be defined.
pub(crate) fn make(context: &mut Context) -> JsResult<JsValue> {
    let module = native::object(context);
    native::exports(
        context,
        &module,
        &[
            ("isEncryptionAvailable", 0, is_available),
            ("encryptString", 1, encrypt_string),
            ("decryptString", 1, decrypt_string),
            ("setUsePlainTextEncryption", 1, |_, a, cx| {
                Args::new(a).bool_or(0, "plain", false, cx)?;
                Ok(JsValue::undefined())
            }),
        ],
    )?;
    if cfg!(target_os = "linux") {
        native::exports(
            context,
            &module,
            &[("getSelectedStorageBackend", 0, backend)],
        )?;
    }
    Ok(module.into())
}

fn backend(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(native::js_text("basic_text"))
}

/// The app's key. `None` before `ready`, or where the system has no store to keep it in. The store
/// is asked once: it may ask the user, who should not have to refuse again on every call.
fn with_key<T>(context: &mut Context, run: impl FnOnce(&store::Key) -> T) -> Option<T> {
    let state = shared(context);
    if !state.app.is_ready() {
        return None;
    }
    if context.get_data::<Key>().is_none() {
        let key = store::read(&state);
        context.insert_data(Key(key));
    }
    context.get_data::<Key>()?.0.as_ref().map(run)
}

fn is_available(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(with_key(context, |_| ()).is_some().into())
}

fn not_ready() -> boa_engine::JsError {
    define::error("safeStorage cannot be used before app is ready")
}

fn encrypt_string(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if !shared(context).app.is_ready() {
        return Err(not_ready());
    }
    let plain = Args::new(args).string(0, "plainText", context)?;
    let Some(sealed) = with_key(context, |key| key.seal(plain.as_bytes())) else {
        return Err(define::error(
            "Error while encrypting the text provided to safeStorage.encryptString. Encryption is not available.",
        ));
    };
    define::buffer_of(context, sealed)
}

fn decrypt_string(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if !shared(context).app.is_ready() {
        return Err(not_ready());
    }
    let given = arg(args, 0);
    let bytes = if given.is_string() {
        None
    } else {
        bytes_of(&given, context)?
    };
    let Some(bytes) = bytes else {
        return Err(define::error(
            "Expected the first argument of decryptString() to be a buffer",
        ));
    };
    let failure = |detail: &str| {
        define::error(&format!(
            "Error while decrypting the ciphertext provided to safeStorage.decryptString.{detail}"
        ))
    };
    let opened = with_key(context, |key| match bytes.is_empty() {
        true => Ok(Vec::new()),
        false => key.open(&bytes),
    });
    let Some(opened) = opened else {
        return Err(failure(" Decryption is not available."));
    };
    match opened {
        Ok(plain) => Ok(native::js_text(&String::from_utf8_lossy(&plain))),
        Err(OpenError::NotEncrypted) => {
            Err(failure(" Ciphertext does not appear to be encrypted."))
        }
        Err(OpenError::Failed) => Err(failure("")),
    }
}
