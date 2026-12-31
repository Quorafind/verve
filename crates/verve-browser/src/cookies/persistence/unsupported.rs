//! 没有接入系统密钥存储的平台。打开总是失败，因此不会有明文写入磁盘。

use std::io;

pub(super) const FILE_NAME: &str = "site-data.unavailable";

pub(super) enum Vault {}

impl Vault {
    pub(super) fn open(_: bool) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn protect(&self, _: &[u8], _: &[u8; 16]) -> io::Result<Vec<u8>> {
        match *self {}
    }

    pub(super) fn read<T>(
        &self,
        _: &[u8],
        _: &[u8; 16],
        _: impl FnOnce(&[u8]) -> io::Result<T>,
    ) -> io::Result<T> {
        match *self {}
    }
}
