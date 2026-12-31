//! A failed socket call as Node reports it: `code`, `errno`, `syscall`, and the other end as
//! `address` and `port`. Applications tell errors apart by these, not by the message.

use boa_engine::{Context, JsResult, JsValue};

use super::tcp::put;
use crate::native::{coded_error_value, get, js_text};

/// What Node adds to a failed `listen`.
fn description(code: &str) -> &'static str {
    match code {
        "EADDRINUSE" => ": address already in use",
        "EADDRNOTAVAIL" => ": address not available",
        "EACCES" => ": permission denied",
        "EAFNOSUPPORT" => ": address family not supported",
        _ => "",
    }
}

/// The error of the system call `syscall`, which failed with `code`, on `peer`.
pub(super) fn system(
    syscall: &str,
    code: &str,
    peer: Option<(&str, u16)>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let mut message = format!("{syscall} {code}");
    if syscall == "listen" {
        message.push_str(description(code));
    }
    if let Some((address, port)) = peer {
        message.push_str(&format!(" {address}"));
        if port != 0 {
            message.push_str(&format!(":{port}"));
        }
    }
    let error = coded_error_value(cx, &message, code);
    // The numbers of `os.constants` are not the ones libuv uses on Windows.
    #[cfg(all(feature = "node", not(windows)))]
    put(&error, "errno", -(crate::os::errno(code) as f64), cx)?;
    put(&error, "syscall", js_text(syscall), cx)?;
    if let Some((address, port)) = peer {
        put(&error, "address", js_text(address), cx)?;
        if port != 0 || syscall != "listen" {
            put(&error, "port", port, cx)?;
        }
    }
    Ok(error)
}

/// The host and port a socket was told to use, kept by [`remember`].
pub(super) fn target(this: &JsValue, cx: &mut Context) -> JsResult<Option<(String, u16)>> {
    let host = get(this, "__networkHost", cx)?;
    if !host.is_string() {
        return Ok(None);
    }
    let port = get(this, "__networkPort", cx)?.as_number().unwrap_or(0.) as u16;
    Ok(Some((crate::print(&host), port)))
}

pub(super) fn remember(this: &JsValue, host: &str, port: u16, cx: &mut Context) -> JsResult<()> {
    put(this, "__networkHost", js_text(host), cx)?;
    put(this, "__networkPort", port, cx)
}

/// The error of a name that could not be looked up, with the name when the caller has it.
pub(super) fn lookup(code: &str, host: Option<&str>, cx: &mut Context) -> JsResult<JsValue> {
    let mut message = format!("getaddrinfo {code}");
    if let Some(host) = host {
        message.push_str(&format!(" {host}"));
    }
    let error = coded_error_value(cx, &message, code);
    // libuv's own numbers, the same on every system.
    let number = if code == "EAI_AGAIN" { -3001 } else { -3008 };
    put(&error, "errno", number, cx)?;
    put(&error, "syscall", js_text("getaddrinfo"), cx)?;
    if let Some(host) = host {
        put(&error, "hostname", js_text(host), cx)?;
    }
    Ok(error)
}
