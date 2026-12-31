//! 密钥是系统密钥库（macOS 登录钥匙串 / Linux Secret Service 或 KWallet）里的 256 位随机数，
//! 所有 Profile 共用。文件用 AES-256-GCM 加密，每次写入都换新的随机数。Profile 身份写在密文内部，由存储层核对。

use std::io;
use std::sync::OnceLock;

use verve::crypto_primitives::{aes_gcm_open, aes_gcm_seal};
use verve::encoding::{base64, unbase64};

const MAGIC: &[u8] = b"VSD1";
const NONCE: usize = 12;
const SERVICE: &str = "Verve Browser Safe Storage";
const ACCOUNT: &str = "Verve Browser";

pub(super) const FILE_NAME: &str = "site-data.sealed";

type Key = [u8; 32];

pub(super) struct Vault(Key);

impl Vault {
    /// 同一进程只向钥匙串要一次密钥，避免多个 Profile 反复弹出询问。
    pub(super) fn open(has_data: bool) -> io::Result<Self> {
        static KEY: OnceLock<Key> = OnceLock::new();
        if let Some(key) = KEY.get() {
            return Ok(Self(*key));
        }
        let key = if cfg!(test) {
            // 测试不读写用户的钥匙串。
            [0x5a; 32]
        } else {
            load(has_data)?
        };
        Ok(Self(*KEY.get_or_init(|| key)))
    }

    pub(super) fn protect(&self, bytes: &[u8], _: &[u8; 16]) -> io::Result<Vec<u8>> {
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).map_err(|_| io::Error::other("Random numbers unavailable"))?;
        let sealed = aes_gcm_seal(&self.0, &nonce, bytes)
            .ok_or_else(|| io::Error::other("Profile encryption failed"))?;
        Ok([MAGIC, &nonce, &sealed].concat())
    }

    pub(super) fn read<T>(
        &self,
        bytes: &[u8],
        _: &[u8; 16],
        read: impl FnOnce(&[u8]) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut plain = bytes
            .strip_prefix(MAGIC)
            .and_then(|rest| rest.split_at_checked(NONCE))
            .and_then(|(nonce, sealed)| aes_gcm_open(&self.0, nonce, sealed))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Profile data is damaged or was saved with another key",
                )
            })?;
        let result = read(&plain);
        plain.fill(0);
        result
    }
}

fn load(has_data: bool) -> io::Result<Key> {
    let text = verve_browser_components::keychain::password(SERVICE, ACCOUNT, || {
        if has_data {
            // 换一把新密钥也打不开已有的数据，还会让用户误以为登录状态仍在保存。
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The key for this profile is missing from your Keychain",
            ));
        }
        let mut key: Key = [0; 32];
        getrandom::fill(&mut key).map_err(|_| io::Error::other("Random numbers unavailable"))?;
        Ok(base64(&key, false).into_bytes())
    })?;
    std::str::from_utf8(&text)
        .ok()
        .and_then(unbase64)
        .and_then(|key| Key::try_from(key).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "The key in your Keychain is not valid",
            )
        })
}
