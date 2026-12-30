//! 仅在网页请求高熵平台版本时读取系统信息。未知版本保持为空。

use std::sync::OnceLock;

pub(super) fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| read_version().unwrap_or_default())
}

#[cfg(windows)]
fn read_version() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
    };
    use windows_sys::w;

    let mut value = 0u32;
    let mut bytes = 4u32;
    // SAFETY: 两个固定宽字符串均以零结尾，输出缓冲区可写且恰好容纳一个 DWORD。
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\WindowsRuntime\WellKnownContracts"),
            w!("Windows.Foundation.UniversalApiContract"),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            &mut bytes,
        )
    };
    if status != 0 || bytes != 4 {
        return None;
    }
    contract_version(value)
}

#[cfg(any(windows, test))]
fn contract_version(value: u32) -> Option<String> {
    // Windows 的平台版本使用 API 合约的高、低 16 位，不能从系统构建号推算。
    let major = value >> 16;
    (major != 0).then(|| format!("{major}.{}.0", value & 0xffff))
}

#[cfg(target_os = "macos")]
fn read_version() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: 只读固定的产品版本，缓冲区长度与实际容量一致，未传入新值。
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let version = std::ffi::CStr::from_bytes_with_nul(buf.get(..len)?).ok()?;
    numeric_version(version.to_str().ok()?)
}

#[cfg(target_os = "linux")]
fn read_version() -> Option<String> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    kernel_version(&release)
}

#[cfg(any(target_os = "linux", test))]
fn kernel_version(release: &str) -> Option<String> {
    // 丢弃发行版和本地构建后缀。
    numeric_version(release.trim().split(['-', '+']).next()?)
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn numeric_version(version: &str) -> Option<String> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    // WSL 等内核可能另有数字构建号，对网页仅公开前三段。
    (major != 0 && parts.all(|part| part.parse::<u32>().is_ok()))
        .then(|| format!("{major}.{minor}.{patch}"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn read_version() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_contract_keeps_both_version_words() {
        assert_eq!(contract_version(0x000f_0002).as_deref(), Some("15.2.0"));
        assert_eq!(contract_version(0), None);
    }

    #[test]
    fn platform_versions_are_numeric_triples_or_unknown() {
        assert_eq!(numeric_version("15.2").as_deref(), Some("15.2.0"));
        assert_eq!(numeric_version("6.12.03").as_deref(), Some("6.12.3"));
        assert_eq!(
            kernel_version("6.6.87.2-local\n").as_deref(),
            Some("6.6.87")
        );
        for invalid in ["", "0.0", "14.", "6.8.x", "1.2.3.abc"] {
            assert_eq!(numeric_version(invalid), None);
        }
    }
}
