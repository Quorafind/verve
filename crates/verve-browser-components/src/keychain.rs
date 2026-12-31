//! 用户登录钥匙串里的密码。浏览器和 Electron 用它保护写入磁盘的数据。
//!
//! 首次使用的应用自动获准读取自己写入的条目。应用换了签名后，系统会先询问用户。

use std::io;

use security_framework::base::Error;
use security_framework::os::macos::keychain::SecKeychain;
use security_framework::os::macos::passwords::find_generic_password;

const NOT_FOUND: i32 = -25300;
const DUPLICATE: i32 = -25299;
const AUTH_FAILED: i32 = -25293;
const CANCELED: i32 = -128;

/// 读取密码。没有条目时保存 `missing` 给出的内容，它返回错误则不写入。
///
/// 只新增，从不覆盖：两个进程同时首次启动时，后写入的一方改用已有的密码。
///
/// # Errors
///
/// 用户拒绝访问、钥匙串不可用，或 `missing` 失败。
pub fn password(
    service: &str,
    account: &str,
    missing: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Vec<u8>> {
    if let Some(found) = find(service, account)? {
        return Ok(found);
    }
    let made = missing()?;
    let added = SecKeychain::default()
        .and_then(|keychain| keychain.add_generic_password(service, account, &made));
    match added {
        Ok(()) => Ok(made),
        Err(error) if error.code() == DUPLICATE => {
            find(service, account)?.ok_or_else(|| explain(&error))
        }
        Err(error) => Err(explain(&error)),
    }
}

fn find(service: &str, account: &str) -> io::Result<Option<Vec<u8>>> {
    match find_generic_password(None, service, account) {
        Ok((password, _)) => Ok(Some(password.to_vec())),
        Err(error) if error.code() == NOT_FOUND => Ok(None),
        Err(error) => Err(explain(&error)),
    }
}

fn explain(error: &Error) -> io::Error {
    match error.code() {
        AUTH_FAILED | CANCELED => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Access to the key in your Keychain was denied",
        ),
        code => io::Error::other(match error.message() {
            Some(message) => format!("Keychain unavailable · {message}"),
            None => format!("Keychain unavailable · {code}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只在 `HOME` 指向带有临时钥匙串的目录时运行，不接触用户自己的钥匙串。
    #[test]
    #[ignore = "需要 VERVE_SCRATCH_KEYCHAIN 和临时 HOME"]
    fn a_password_is_made_once_and_read_back() {
        let Some(home) = std::env::var_os("VERVE_SCRATCH_KEYCHAIN") else {
            return;
        };
        assert_eq!(std::env::var_os("HOME"), Some(home));
        let service = format!("Verve test {}", std::process::id());
        let lost = password(&service, "test", || Err(io::ErrorKind::NotFound.into()));
        assert_eq!(
            lost.map_err(|error| error.kind()),
            Err(io::ErrorKind::NotFound)
        );
        let make = |text: &'static str| move || Ok(text.as_bytes().to_vec());
        assert_eq!(
            password(&service, "test", make("first")).expect("made"),
            b"first"
        );
        assert_eq!(
            password(&service, "test", make("second")).expect("read"),
            b"first"
        );
        // 另一个进程在读取之后、写入之前抢先保存。
        let raced = password(&service, "raced", || {
            password(&service, "raced", make("theirs"))?;
            Ok(b"ours".to_vec())
        });
        assert_eq!(raced.expect("their key"), b"theirs");
    }
}
