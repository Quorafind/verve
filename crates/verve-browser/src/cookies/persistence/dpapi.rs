//! 使用当前 Windows 用户的 DPAPI。额外熵绑定 Profile 身份，不使用机器范围密钥。

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

pub(super) const FILE_NAME: &str = "site-data.dpapi";

/// 密钥由系统保管，没有需要持有的状态。
pub(super) struct Vault;

impl Vault {
    pub(super) fn open(_: bool) -> io::Result<Self> {
        Ok(Self)
    }

    pub(super) fn protect(&self, bytes: &[u8], identity: &[u8; 16]) -> io::Result<Vec<u8>> {
        with_blob(bytes, identity, true, |data| Ok(data.to_owned()))
    }

    pub(super) fn read<T>(
        &self,
        bytes: &[u8],
        identity: &[u8; 16],
        read: impl FnOnce(&[u8]) -> io::Result<T>,
    ) -> io::Result<T> {
        with_blob(bytes, identity, false, read)
    }
}

struct Output(CRYPT_INTEGER_BLOB);

impl Drop for Output {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            // SAFETY: DPAPI 分配的输出由 LocalFree 释放，回调的借用已结束。
            unsafe {
                std::ptr::write_bytes(self.0.pbData, 0, self.0.cbData as usize);
                LocalFree(self.0.pbData.cast());
            }
        }
    }
}

fn with_blob<T>(
    bytes: &[u8],
    identity: &[u8; 16],
    encrypt: bool,
    read: impl FnOnce(&[u8]) -> io::Result<T>,
) -> io::Result<T> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into().map_err(io::Error::other)?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: identity.len() as u32,
        pbData: identity.as_ptr().cast_mut(),
    };
    let mut output = Output(CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    });
    // SAFETY: 两个输入在调用期间有效，DPAPI 仅写入独占的 output，不触发交互提示。
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if output.0.pbData.is_null() || output.0.cbData == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Empty DPAPI output",
        ));
    }
    // SAFETY: 成功时系统保证输出缓冲区长度为 cbData，借用不会逃逸回调。
    read(unsafe { std::slice::from_raw_parts(output.0.pbData, output.0.cbData as usize) })
}
