//! Linux user secret-store access for encrypted Profile storage.
//!
//! Resolution order (all fail-closed; never falls back to plaintext files):
//! 1. `libsecret-1.so.0` via `dlopen` (Freedesktop Secret Service D-Bus API — GNOME Keyring,
//!    KDE Plasma 5.25+/6 KWallet Secret Service, KeePassXC, etc.).
//! 2. `secret-tool` CLI (interoperable with `libsecret` via identical attributes and
//!    `SECRET_SCHEMA_DONT_MATCH_NAME`), passing secrets strictly over `stdin`.
//! 3. `kwallet-query` CLI (legacy KDE KWallet fallback), passing secrets strictly over `stdin`.

use std::io;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::process::{Command, Stdio};

#[cfg(unix)]
const APPLICATION: &str = "verve-browser";

/// Error classification from a single Linux keyring backend.
#[derive(Debug, PartialEq, Eq)]
enum BackendError {
    /// Backend binary/library is missing or its keyring daemon is not running.
    Unavailable(String),
    /// User explicitly denied access or the keyring is locked.
    Denied(String),
    /// Unexpected operational error from an otherwise available backend.
    Failed(String),
}

trait SecretBackend {
    fn lookup(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, BackendError>;
    fn store(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), BackendError>;
}

/// Reads the secret for `(service, account)` from the Linux user keyring.
/// If no entry exists, invokes `missing` and stores the returned secret (UTF-8 safe, e.g. base64).
/// Fails closed with `io::ErrorKind::Unsupported` if no Linux keyring backend is available.
#[cfg(target_os = "linux")]
pub fn password(
    service: &str,
    account: &str,
    missing: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Vec<u8>> {
    let libsecret = libsecret::LibSecretBackend::load();
    let secret_tool = CliSecretTool::default();
    let kwallet = CliKWallet::default();
    let mut backends: Vec<&dyn SecretBackend> = Vec::with_capacity(3);
    if let Some(ref backend) = libsecret {
        backends.push(backend);
    }
    backends.push(&secret_tool);
    backends.push(&kwallet);
    resolve_with_backends(&backends, service, account, missing)
}

fn validate_label(name: &str, value: &str) -> io::Result<()> {
    if value.is_empty()
        || value.starts_with('-')
        || value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid keyring {name}"),
        ));
    }
    Ok(())
}

fn resolve_with_backends(
    backends: &[&dyn SecretBackend],
    service: &str,
    account: &str,
    missing: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Vec<u8>> {
    validate_label("service", service)?;
    validate_label("account", account)?;

    let mut available: Option<&dyn SecretBackend> = None;
    let mut last_unavailable = None;
    for &backend in backends {
        match backend.lookup(service, account) {
            Ok(Some(secret)) => return Ok(secret),
            Ok(None) => {
                if available.is_none() {
                    available = Some(backend);
                }
            }
            Err(BackendError::Unavailable(msg)) => {
                last_unavailable = Some(msg);
            }
            Err(BackendError::Denied(msg)) => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
            }
            Err(BackendError::Failed(msg)) => {
                return Err(io::Error::other(msg));
            }
        }
    }

    let Some(backend) = available else {
        let detail = last_unavailable
            .unwrap_or_else(|| "No Linux Secret Service or KWallet keyring is available".into());
        return Err(io::Error::new(io::ErrorKind::Unsupported, detail));
    };

    let mut made = missing()?;
    if made.is_empty() || made.iter().any(|&b| b == 0 || b == b'\r' || b == b'\n') {
        made.fill(0);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "keyring secret must be non-empty single-line text",
        ));
    }
    match backend.store(service, account, &made) {
        Ok(()) => Ok(made),
        Err(BackendError::Denied(msg)) => {
            made.fill(0);
            Err(io::Error::new(io::ErrorKind::PermissionDenied, msg))
        }
        Err(BackendError::Unavailable(msg)) => {
            made.fill(0);
            Err(io::Error::new(io::ErrorKind::Unsupported, msg))
        }
        Err(BackendError::Failed(msg)) => {
            // Re-check once in case a sibling process created the same key concurrently.
            if let Ok(Some(existing)) = backend.lookup(service, account) {
                made.fill(0);
                return Ok(existing);
            }
            made.fill(0);
            Err(io::Error::other(msg))
        }
    }
}

/// CLI fallback using `secret-tool` (from `libsecret-tools`), sharing the exact attribute schema
/// used by `libsecret-1.so.0`.
#[cfg(unix)]
struct CliSecretTool {
    program: String,
}

#[cfg(unix)]
impl Default for CliSecretTool {
    fn default() -> Self {
        Self {
            program: "secret-tool".to_owned(),
        }
    }
}

#[cfg(unix)]
impl SecretBackend for CliSecretTool {
    fn lookup(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, BackendError> {
        let output = Command::new(&self.program)
            .args([
                "lookup",
                "application",
                APPLICATION,
                "service",
                service,
                "account",
                account,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|err| classify_spawn_error("secret-tool", err))?;

        if output.status.success() {
            let trimmed = trim_trailing_newlines(output.stdout);
            return Ok((!trimmed.is_empty()).then_some(trimmed));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() && output.status.code() == Some(1) {
            return Ok(None);
        }
        Err(classify_keyring_stderr("secret-tool", &stderr))
    }

    fn store(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), BackendError> {
        let child = Command::new(&self.program)
            .args([
                "store",
                "--label",
                service,
                "application",
                APPLICATION,
                "service",
                service,
                "account",
                account,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| classify_spawn_error("secret-tool", err))?;

        write_stdin_and_wait(child, secret, "secret-tool")
    }
}

/// CLI fallback using `kwallet-query` (KDE Plasma KWallet).
#[cfg(unix)]
struct CliKWallet {
    program: String,
    wallet: String,
}

#[cfg(unix)]
impl Default for CliKWallet {
    fn default() -> Self {
        Self {
            program: "kwallet-query".to_owned(),
            wallet: "kdewallet".to_owned(),
        }
    }
}

#[cfg(unix)]
impl SecretBackend for CliKWallet {
    fn lookup(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, BackendError> {
        let output = Command::new(&self.program)
            .args(["-r", account, "-f", service, &self.wallet])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|err| classify_spawn_error("kwallet-query", err))?;

        if output.status.success() {
            let trimmed = trim_trailing_newlines(output.stdout);
            return Ok((!trimmed.is_empty()).then_some(trimmed));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("failed to read entry")
            || lower.contains("not found")
            || lower.contains("does not exist")
        {
            return Ok(None);
        }
        Err(classify_keyring_stderr("kwallet-query", &stderr))
    }

    fn store(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), BackendError> {
        let child = Command::new(&self.program)
            .args(["-w", account, "-f", service, &self.wallet])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| classify_spawn_error("kwallet-query", err))?;

        write_stdin_and_wait(child, secret, "kwallet-query")
    }
}

#[cfg(unix)]
fn write_stdin_and_wait(
    mut child: std::process::Child,
    secret: &[u8],
    tool: &str,
) -> Result<(), BackendError> {
    if let Some(mut stdin) = child.stdin.take() {
        let write_res = stdin.write_all(secret).and_then(|()| stdin.flush());
        drop(stdin);
        if let Err(err) = write_res {
            let _ = child.kill();
            let _ = child.wait();
            return Err(BackendError::Failed(format!(
                "{tool} stdin write failed: {err}"
            )));
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|err| BackendError::Failed(format!("{tool} wait failed: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(classify_keyring_stderr(tool, &stderr))
}

#[cfg(unix)]
fn trim_trailing_newlines(mut bytes: Vec<u8>) -> Vec<u8> {
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    bytes
}

#[cfg(unix)]
fn classify_spawn_error(tool: &str, err: io::Error) -> BackendError {
    if err.kind() == io::ErrorKind::NotFound {
        BackendError::Unavailable(format!("{tool} not installed"))
    } else {
        BackendError::Unavailable(format!("{tool} unavailable: {err}"))
    }
}

fn classify_keyring_stderr(tool: &str, stderr: &str) -> BackendError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("denied")
        || lower.contains("dismissed")
        || lower.contains("cancel")
        || lower.contains("locked")
        || lower.contains("rejected")
    {
        return BackendError::Denied(format!("Access to the Linux keyring was denied ({tool})"));
    }
    if lower.contains("cannot autolaunch")
        || lower.contains("org.freedesktop.secrets")
        || lower.contains("no such file")
        || lower.contains("could not connect")
        || lower.contains("cannot open display")
        || lower.contains("dbus")
        || lower.contains("wallet is disabled")
        || lower.contains("failed to open")
        || lower.contains("serviceunknown")
    {
        return BackendError::Unavailable(format!("{tool} keyring daemon unavailable: {stderr}"));
    }
    BackendError::Failed(if stderr.is_empty() {
        format!("{tool} exited with an error")
    } else {
        format!("{tool} error: {stderr}")
    })
}

/// Runtime-loaded `libsecret-1.so.0` backend using the stable C ABI.
///
/// The shared library handle is intentionally kept loaded for the process lifetime because GLib /
/// GObject registers global static types that must not be `dlclose`d.
#[cfg(target_os = "linux")]
mod libsecret {
    use super::{APPLICATION, BackendError, SecretBackend, classify_keyring_stderr};
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::ptr;
    use std::sync::OnceLock;

    const RTLD_LAZY: c_int = 0x0001;
    const RTLD_LOCAL: c_int = 0x0000;
    const SECRET_SCHEMA_DONT_MATCH_NAME: u32 = 1 << 1;
    const SECRET_SCHEMA_ATTRIBUTE_STRING: u32 = 0;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    #[repr(C)]
    struct GError {
        domain: u32,
        code: c_int,
        message: *const c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SecretSchemaAttribute {
        name: *const c_char,
        attr_type: u32,
    }

    #[repr(C)]
    struct SecretSchema {
        name: *const c_char,
        flags: u32,
        attributes: [SecretSchemaAttribute; 32],
        reserved: i32,
        reserved1: *mut c_void,
        reserved2: *mut c_void,
        reserved3: *mut c_void,
        reserved4: *mut c_void,
        reserved5: *mut c_void,
        reserved6: *mut c_void,
        reserved7: *mut c_void,
    }

    // SAFETY: `SecretSchema` holds only static C string pointers and null reserved pointers.
    unsafe impl Sync for SecretSchema {}

    static SCHEMA: SecretSchema = {
        let empty = SecretSchemaAttribute {
            name: ptr::null(),
            attr_type: 0,
        };
        let mut attrs = [empty; 32];
        attrs[0] = SecretSchemaAttribute {
            name: c"application".as_ptr(),
            attr_type: SECRET_SCHEMA_ATTRIBUTE_STRING,
        };
        attrs[1] = SecretSchemaAttribute {
            name: c"service".as_ptr(),
            attr_type: SECRET_SCHEMA_ATTRIBUTE_STRING,
        };
        attrs[2] = SecretSchemaAttribute {
            name: c"account".as_ptr(),
            attr_type: SECRET_SCHEMA_ATTRIBUTE_STRING,
        };
        SecretSchema {
            name: c"org.freedesktop.Secret.Generic".as_ptr(),
            flags: SECRET_SCHEMA_DONT_MATCH_NAME,
            attributes: attrs,
            reserved: 0,
            reserved1: ptr::null_mut(),
            reserved2: ptr::null_mut(),
            reserved3: ptr::null_mut(),
            reserved4: ptr::null_mut(),
            reserved5: ptr::null_mut(),
            reserved6: ptr::null_mut(),
            reserved7: ptr::null_mut(),
        }
    };

    type LookupFn = unsafe extern "C" fn(
        *const SecretSchema,
        *mut c_void,
        *mut *mut GError,
        ...
    ) -> *mut c_char;
    type StoreFn = unsafe extern "C" fn(
        *const SecretSchema,
        *const c_char,
        *const c_char,
        *const c_char,
        *mut c_void,
        *mut *mut GError,
        ...
    ) -> c_int;
    type FreePasswordFn = unsafe extern "C" fn(*mut c_char);
    type FreeErrorFn = unsafe extern "C" fn(*mut GError);

    #[derive(Clone, Copy)]
    struct Api {
        lookup: LookupFn,
        store: StoreFn,
        free_password: FreePasswordFn,
        free_error: FreeErrorFn,
    }

    pub(super) struct LibSecretBackend(Api);

    impl LibSecretBackend {
        pub(super) fn load() -> Option<Self> {
            static LOADED: OnceLock<Option<Api>> = OnceLock::new();
            (*LOADED.get_or_init(load_api)).map(Self)
        }

        fn take_error(&self, err: *mut GError) -> BackendError {
            if err.is_null() {
                return BackendError::Failed("libsecret reported an unknown error".into());
            }
            // SAFETY: `err` is a valid `GError` pointer returned by libsecret; freed via `g_error_free`.
            let message = unsafe {
                let msg = if (*err).message.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr((*err).message)
                        .to_string_lossy()
                        .into_owned()
                };
                (self.0.free_error)(err);
                msg
            };
            classify_keyring_stderr("libsecret", &message)
        }
    }

    fn load_api() -> Option<Api> {
        let mut handle = ptr::null_mut();
        for soname in [c"libsecret-1.so.0", c"libsecret-1.so"] {
            // SAFETY: `soname` is a static NUL-terminated library name; handle stays loaded for process lifetime.
            handle = unsafe { dlopen(soname.as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }
        // SAFETY: Resolving documented C symbols from `libsecret-1.so.0` and its linked GLib dependency.
        unsafe {
            let lookup = dlsym(handle, c"secret_password_lookup_sync".as_ptr());
            let store = dlsym(handle, c"secret_password_store_sync".as_ptr());
            let free_password = dlsym(handle, c"secret_password_free".as_ptr());
            let free_error = dlsym(handle, c"g_error_free".as_ptr());
            if lookup.is_null()
                || store.is_null()
                || free_password.is_null()
                || free_error.is_null()
            {
                return None;
            }
            Some(Api {
                lookup: std::mem::transmute::<*mut c_void, LookupFn>(lookup),
                store: std::mem::transmute::<*mut c_void, StoreFn>(store),
                free_password: std::mem::transmute::<*mut c_void, FreePasswordFn>(free_password),
                free_error: std::mem::transmute::<*mut c_void, FreeErrorFn>(free_error),
            })
        }
    }

    impl SecretBackend for LibSecretBackend {
        fn lookup(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, BackendError> {
            let c_app = CString::new(APPLICATION)
                .map_err(|_| BackendError::Failed("invalid app label".into()))?;
            let c_service = CString::new(service)
                .map_err(|_| BackendError::Failed("invalid service label".into()))?;
            let c_account = CString::new(account)
                .map_err(|_| BackendError::Failed("invalid account label".into()))?;
            let mut err: *mut GError = ptr::null_mut();
            // SAFETY: All variadic key/value pairs are NUL-terminated C strings terminated by NULL.
            let raw = unsafe {
                (self.0.lookup)(
                    &SCHEMA,
                    ptr::null_mut(),
                    &mut err,
                    c"application".as_ptr(),
                    c_app.as_ptr(),
                    c"service".as_ptr(),
                    c_service.as_ptr(),
                    c"account".as_ptr(),
                    c_account.as_ptr(),
                    ptr::null::<c_char>(),
                )
            };
            if !err.is_null() {
                return Err(self.take_error(err));
            }
            if raw.is_null() {
                return Ok(None);
            }
            // SAFETY: `raw` is a NUL-terminated password allocated by libsecret; freed via `secret_password_free`.
            let bytes = unsafe {
                let slice = CStr::from_ptr(raw).to_bytes().to_vec();
                (self.0.free_password)(raw);
                slice
            };
            Ok((!bytes.is_empty()).then_some(bytes))
        }

        fn store(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), BackendError> {
            let c_app = CString::new(APPLICATION)
                .map_err(|_| BackendError::Failed("invalid app label".into()))?;
            let c_service = CString::new(service)
                .map_err(|_| BackendError::Failed("invalid service label".into()))?;
            let c_account = CString::new(account)
                .map_err(|_| BackendError::Failed("invalid account label".into()))?;
            let c_secret = CString::new(secret)
                .map_err(|_| BackendError::Failed("invalid secret encoding".into()))?;
            let mut err: *mut GError = ptr::null_mut();
            // SAFETY: All arguments are NUL-terminated C strings and variadic list ends with NULL.
            let ok = unsafe {
                (self.0.store)(
                    &SCHEMA,
                    c"default".as_ptr(),
                    c_service.as_ptr(),
                    c_secret.as_ptr(),
                    ptr::null_mut(),
                    &mut err,
                    c"application".as_ptr(),
                    c_app.as_ptr(),
                    c"service".as_ptr(),
                    c_service.as_ptr(),
                    c"account".as_ptr(),
                    c_account.as_ptr(),
                    ptr::null::<c_char>(),
                )
            };
            if !err.is_null() {
                return Err(self.take_error(err));
            }
            if ok == 0 {
                return Err(BackendError::Failed(
                    "libsecret refused to store key".into(),
                ));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    struct UnavailableBackend;
    impl SecretBackend for UnavailableBackend {
        fn lookup(&self, _: &str, _: &str) -> Result<Option<Vec<u8>>, BackendError> {
            Err(BackendError::Unavailable("no dbus".into()))
        }
        fn store(&self, _: &str, _: &str, _: &[u8]) -> Result<(), BackendError> {
            Err(BackendError::Unavailable("no dbus".into()))
        }
    }

    struct DeniedBackend;
    impl SecretBackend for DeniedBackend {
        fn lookup(&self, _: &str, _: &str) -> Result<Option<Vec<u8>>, BackendError> {
            Err(BackendError::Denied("user dismissed unlock dialog".into()))
        }
        fn store(&self, _: &str, _: &str, _: &[u8]) -> Result<(), BackendError> {
            Err(BackendError::Denied("user dismissed unlock dialog".into()))
        }
    }

    #[derive(Default)]
    struct MemoryBackend {
        entries: RefCell<HashMap<(String, String), Vec<u8>>>,
    }

    impl SecretBackend for MemoryBackend {
        fn lookup(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, BackendError> {
            Ok(self
                .entries
                .borrow()
                .get(&(service.to_owned(), account.to_owned()))
                .cloned())
        }

        fn store(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), BackendError> {
            self.entries
                .borrow_mut()
                .insert((service.to_owned(), account.to_owned()), secret.to_vec());
            Ok(())
        }
    }

    #[test]
    fn falls_back_across_unavailable_backends_and_preserves_existing_keys() {
        let unavailable = UnavailableBackend;
        let memory = MemoryBackend::default();
        let chain: [&dyn SecretBackend; 2] = [&unavailable, &memory];

        // Existing encrypted data must fail with NotFound instead of overwriting with a new key.
        let lost = resolve_with_backends(&chain, "Verve Safe Storage", "Verve", || {
            Err(io::ErrorKind::NotFound.into())
        });
        assert_eq!(lost.map_err(|e| e.kind()), Err(io::ErrorKind::NotFound));

        // First creation stores the key once; subsequent reads return the exact same key.
        let first = resolve_with_backends(&chain, "Verve Safe Storage", "Verve", || {
            Ok(b"base64-key-one".to_vec())
        })
        .expect("store key");
        assert_eq!(first, b"base64-key-one");

        let second = resolve_with_backends(&chain, "Verve Safe Storage", "Verve", || {
            panic!("should not regenerate existing key")
        })
        .expect("read existing key");
        assert_eq!(second, b"base64-key-one");
    }

    #[test]
    fn fails_closed_when_denied_or_all_backends_unavailable_or_labels_invalid() {
        let unavailable = UnavailableBackend;
        let denied = DeniedBackend;
        let memory = MemoryBackend::default();

        let none: [&dyn SecretBackend; 1] = [&unavailable];
        let err = resolve_with_backends(&none, "Verve", "Account", || Ok(b"secret".to_vec()))
            .expect_err("must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);

        let deny_chain: [&dyn SecretBackend; 2] = [&denied, &memory];
        let err = resolve_with_backends(&deny_chain, "Verve", "Account", || Ok(b"secret".to_vec()))
            .expect_err("denied must not fall through");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let ok_chain: [&dyn SecretBackend; 1] = [&memory];
        for bad in ["", "-flag", "bad\nline", "bad\0nul"] {
            assert_eq!(
                resolve_with_backends(&ok_chain, bad, "Account", || Ok(b"secret".to_vec()))
                    .expect_err("invalid service")
                    .kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                resolve_with_backends(&ok_chain, "Verve", bad, || Ok(b"secret".to_vec()))
                    .expect_err("invalid account")
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn classifies_keyring_errors_before_choosing_a_fallback() {
        for message in ["keyring locked", "user dismissed prompt"] {
            assert!(matches!(
                classify_keyring_stderr("secret-tool", message),
                BackendError::Denied(_)
            ));
        }
        assert!(matches!(
            classify_keyring_stderr("secret-tool", "Cannot autolaunch D-Bus"),
            BackendError::Unavailable(_)
        ));
        assert!(matches!(
            classify_keyring_stderr("secret-tool", "unexpected response"),
            BackendError::Failed(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn cli_secret_tool_and_kwallet_pass_secrets_only_via_stdin() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("verve-linux-keyring-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir");
        let db = dir.join("secret.txt");
        let args_log = dir.join("args.txt");

        let make_script = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).expect("write script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("chmod script");
            path.to_string_lossy().into_owned()
        };

        let secret_tool_script = make_script(
            "mock-secret-tool.sh",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"lookup\" ]; then\n  [ -f '{}' ] && cat '{}' && exit 0\n  exit 1\nelif [ \"$1\" = \"store\" ]; then\n  cat > '{}'\n  exit 0\nfi\nexit 2\n",
                args_log.display(),
                db.display(),
                db.display(),
                db.display(),
            ),
        );

        let tool = CliSecretTool {
            program: secret_tool_script,
        };
        assert_eq!(tool.lookup("Verve Storage", "Verve").expect("lookup"), None);
        tool.store("Verve Storage", "Verve", b"super-secret-token")
            .expect("store");
        assert_eq!(
            tool.lookup("Verve Storage", "Verve").expect("lookup after"),
            Some(b"super-secret-token".to_vec())
        );
        // Secret must NEVER appear in command-line arguments.
        let logged_args = std::fs::read_to_string(&args_log).expect("args log");
        assert!(!logged_args.contains("super-secret-token"));

        let kwallet_db = dir.join("kwallet.txt");
        let kwallet_script = make_script(
            "mock-kwallet-query.sh",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"-r\" ]; then\n  if [ -f '{}' ]; then cat '{}'; printf '\\n'; exit 0; fi\n  printf 'Failed to read entry\\n' >&2; exit 1\nelif [ \"$1\" = \"-w\" ]; then\n  cat > '{}'\n  exit 0\nfi\nexit 2\n",
                kwallet_db.display(),
                kwallet_db.display(),
                kwallet_db.display(),
            ),
        );
        let kwallet = CliKWallet {
            program: kwallet_script,
            wallet: "kdewallet".to_owned(),
        };
        assert_eq!(
            kwallet
                .lookup("Verve Storage", "Verve")
                .expect("kwallet miss"),
            None
        );
        kwallet
            .store("Verve Storage", "Verve", b"kwallet-secret-key")
            .expect("kwallet store");
        assert_eq!(
            kwallet
                .lookup("Verve Storage", "Verve")
                .expect("kwallet hit"),
            Some(b"kwallet-secret-key".to_vec())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
