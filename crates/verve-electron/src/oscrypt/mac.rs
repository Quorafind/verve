//! `OSCrypt` as Chromium has it on macOS: `"v10"` and the text under AES-128-CBC, with sixteen
//! spaces as the first block. The key is stretched from a password in the user's Keychain.

use verve::crypto_primitives::{aes_cbc_decrypt, aes_cbc_encrypt, pbkdf2_sha1};

use super::{OpenError, VERSION};

const SALT: &[u8] = b"saltysalt";
const ROUNDS: u32 = 1003;
const KEY: usize = 16;
const FIRST: [u8; 16] = [b' '; 16];

/// The key made of the Keychain's password.
pub(crate) struct Key(Vec<u8>);

impl Key {
    pub(crate) fn new(password: &[u8]) -> Self {
        Self(pbkdf2_sha1(password, SALT, ROUNDS, KEY))
    }

    /// `plain` sealed. No text is no bytes, as Chromium has it.
    pub(crate) fn seal(&self, plain: &[u8]) -> Vec<u8> {
        if plain.is_empty() {
            return Vec::new();
        }
        let sealed = aes_cbc_encrypt(&self.0, &FIRST, plain).expect("a 16-byte key seals");
        [VERSION, &sealed].concat()
    }

    /// What `data` holds, sealed by [`Key::seal`] or by Chromium.
    pub(crate) fn open(&self, data: &[u8]) -> Result<Vec<u8>, OpenError> {
        let sealed = data.strip_prefix(VERSION).ok_or(OpenError::NotEncrypted)?;
        aes_cbc_decrypt(&self.0, &FIRST, sealed).ok_or(OpenError::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve::encoding::hex;

    /// Made with Node's `crypto`: `pbkdf2Sync(password, 'saltysalt', 1003, 16, 'sha1')` and
    /// `aes-128-cbc`.
    #[test]
    fn a_sealed_text_is_the_one_chromium_makes() {
        let key = Key::new(b"AAECAwQFBgcICQoLDA0ODw==");
        for (plain, sealed) in [
            ("hello", "2d7df62fbc97a7456c3776db1a1b33d2"),
            ("héllo ✓", "a858b5dc5ce576cd4effc8d937f32e84"),
            (
                "0123456789abcdef",
                "5d645a0d992f6102f761c2f44763d64ea0473f619acb58eb4c3eeee61f5491d6",
            ),
        ] {
            let made = key.seal(plain.as_bytes());
            assert_eq!(made.strip_prefix(b"v10").map(hex).as_deref(), Some(sealed));
            assert_eq!(key.open(&made).unwrap(), plain.as_bytes());
        }
        assert!(key.seal(b"").is_empty());
    }

    #[test]
    fn what_does_not_open_says_why() {
        let key = Key::new(b"password");
        assert_eq!(key.open(b"plain text"), Err(OpenError::NotEncrypted));
        assert_eq!(key.open(b"v10abc"), Err(OpenError::Failed));
        assert_eq!(key.open(b"v10"), Err(OpenError::Failed));
    }
}
