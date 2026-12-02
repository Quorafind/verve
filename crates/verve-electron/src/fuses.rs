//! Electron's fuses: the switches a packager flips in the executable after the build
//! (`@electron/fuses`), which `launcher::boot` and the launch's environment obey, except
//! `EnableCookieEncryption` and `GrantFileProtocolExtraPrivileges`: they are read, and nothing is
//! wired to them yet (docs P40, status).
//!
//! The executable carries the fuse wire where `@electron/fuses` 2.1.3 looks for it: the 32-byte
//! sentinel, a version byte (`1`), a length byte, and one byte per fuse (`'0'` off, `'1'` on,
//! `'r'` removed). Electron 39.8.10's wire is 8 bytes long, `10110001` as shipped; the tool
//! writes the bytes in the file, so they are read with a volatile load that the optimiser cannot
//! fold into the constant they were built with. The sentinel appears once in the executable (the
//! tool refuses a third copy), which is why nothing else spells it out outside the tests.

use std::ptr::read_volatile;

/// The text `@electron/fuses` searches for.
const SENTINEL: [u8; 32] = *b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX";

/// The wire format's version; `@electron/fuses` 2.1.3 writes and reads only this one.
const WIRE_VERSION: u8 = 1;

/// Electron 39.8.10's wire as built: `RunAsNode`, `EnableNodeOptionsEnvironmentVariable`,
/// `EnableNodeCliInspectArguments` and `GrantFileProtocolExtraPrivileges` on, the rest off.
const DEFAULT_WIRE: [u8; WIRE_LEN] = *b"10110001";

/// How many fuses Electron 39 has. `WasmTrapHandlers`, which `@electron/fuses` 2.1.3 knows at
/// index 8, is not in a 39 wire.
const WIRE_LEN: usize = 8;

const ON: u8 = b'1';

/// What a build writes into its executable and a packager edits there.
#[repr(C)]
struct Section {
    sentinel: [u8; 32],
    version: u8,
    length: u8,
    wire: [u8; WIRE_LEN],
}

// The sections are named alike where the format allows: PE names have 8 characters at most, and
// Mach-O wants a segment and a section.
#[used]
#[cfg_attr(not(target_os = "macos"), unsafe(link_section = ".fuses"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__fuses"))]
static SECTION: Section = Section {
    sentinel: SENTINEL,
    version: WIRE_VERSION,
    length: WIRE_LEN as u8,
    wire: DEFAULT_WIRE,
};

/// A fuse, in the order of the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fuse {
    /// `ELECTRON_RUN_AS_NODE` makes the executable Node.
    RunAsNode,
    /// Cookies are to be encrypted on disk with `safeStorage`'s key. Read, not obeyed: the cookie
    /// jar writes them in the clear.
    EnableCookieEncryption,
    /// `NODE_OPTIONS` and `NODE_EXTRA_CA_CERTS` are read.
    EnableNodeOptionsEnvironmentVariable,
    /// `--inspect` and its relatives are honoured.
    EnableNodeCliInspectArguments,
    /// A packed app's `app.asar` is checked against the integrity record in the executable.
    EnableEmbeddedAsarIntegrityValidation,
    /// The app is `resources/app.asar` and nothing else.
    OnlyLoadAppFromAsar,
    /// Chromium's browser-process V8 snapshot is used: there is none here, so it is read and
    /// ignored.
    LoadBrowserProcessSpecificV8Snapshot,
    /// `file:` pages get more rights than other origins (P16's rule for them).
    GrantFileProtocolExtraPrivileges,
}

/// The fuses of one executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fuses {
    wire: [u8; WIRE_LEN],
}

impl Fuses {
    /// The fuses `bytes` say, the wire after its version and length. A fuse the wire is too
    /// short to hold has Electron 39's default.
    pub fn from_wire(bytes: &[u8]) -> Self {
        let mut wire = DEFAULT_WIRE;
        let known = bytes.len().min(WIRE_LEN);
        wire[..known].copy_from_slice(&bytes[..known]);
        Self { wire }
    }

    /// The fuses of this executable, as the file has them now.
    pub fn embedded() -> Self {
        // SAFETY: each pointer is to a field of the static, which lives for the whole program;
        // the loads are volatile because the bytes may differ from the constant they were
        // initialised with.
        let (version, length, wire) = unsafe {
            (
                read_volatile(&raw const SECTION.version),
                read_volatile(&raw const SECTION.length),
                read_volatile(&raw const SECTION.wire),
            )
        };
        if version != WIRE_VERSION {
            return Self::from_wire(&[]);
        }
        Self::from_wire(&wire[..usize::from(length).min(WIRE_LEN)])
    }

    /// Whether `fuse` is on: only `'1'` is.
    pub fn is_enabled(&self, fuse: Fuse) -> bool {
        self.wire[fuse as usize] == ON
    }

    /// The environment variables that are ignored under these fuses, and that Electron removes
    /// from `process.env` (observed on 39.8.10 with the fuse off).
    pub fn ignored_env(&self) -> &'static [&'static str] {
        let mut names: &'static [&'static str] = &[];
        if !self.is_enabled(Fuse::EnableNodeOptionsEnvironmentVariable) {
            names = &["NODE_OPTIONS", "NODE_EXTRA_CA_CERTS"];
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_wire_is_electron_39s() {
        let fuses = Fuses::from_wire(&DEFAULT_WIRE);
        let on = [
            Fuse::RunAsNode,
            Fuse::EnableNodeOptionsEnvironmentVariable,
            Fuse::EnableNodeCliInspectArguments,
            Fuse::GrantFileProtocolExtraPrivileges,
        ];
        let off = [
            Fuse::EnableCookieEncryption,
            Fuse::EnableEmbeddedAsarIntegrityValidation,
            Fuse::OnlyLoadAppFromAsar,
            Fuse::LoadBrowserProcessSpecificV8Snapshot,
        ];
        assert!(on.iter().all(|fuse| fuses.is_enabled(*fuse)));
        assert!(off.iter().all(|fuse| !fuses.is_enabled(*fuse)));
    }

    #[test]
    fn only_a_one_is_on() {
        let fuses = Fuses::from_wire(b"0r11\x90000");
        assert!(!fuses.is_enabled(Fuse::RunAsNode));
        assert!(!fuses.is_enabled(Fuse::EnableCookieEncryption));
        assert!(fuses.is_enabled(Fuse::EnableNodeOptionsEnvironmentVariable));
        assert!(fuses.is_enabled(Fuse::EnableNodeCliInspectArguments));
        assert!(!fuses.is_enabled(Fuse::EnableEmbeddedAsarIntegrityValidation));
    }

    #[test]
    fn a_short_wire_leaves_the_rest_at_the_default() {
        let fuses = Fuses::from_wire(b"00");
        assert!(!fuses.is_enabled(Fuse::RunAsNode));
        assert!(!fuses.is_enabled(Fuse::EnableCookieEncryption));
        assert!(fuses.is_enabled(Fuse::EnableNodeCliInspectArguments));
        assert!(fuses.is_enabled(Fuse::GrantFileProtocolExtraPrivileges));
        assert_eq!(Fuses::from_wire(b""), Fuses::from_wire(&DEFAULT_WIRE));
    }

    #[test]
    fn a_longer_wire_is_read_as_far_as_electron_39_goes() {
        let fuses = Fuses::from_wire(b"111111110");
        assert!(fuses.is_enabled(Fuse::GrantFileProtocolExtraPrivileges));
    }

    #[test]
    fn node_options_and_the_extra_certificates_are_ignored_with_their_fuse_off() {
        assert!(Fuses::from_wire(b"11110000").ignored_env().is_empty());
        assert_eq!(
            Fuses::from_wire(b"10010000").ignored_env(),
            ["NODE_OPTIONS", "NODE_EXTRA_CA_CERTS"]
        );
    }

    #[test]
    fn this_build_carries_the_default_wire() {
        // Nothing has edited the test binary, so what the volatile loads read is what was built.
        assert_eq!(Fuses::embedded(), Fuses::from_wire(&DEFAULT_WIRE));
    }

    /// The section is laid out as `@electron/fuses` reads it: the sentinel, then the version
    /// byte (the number 1), the length byte and the wire.
    #[test]
    fn the_section_is_the_sentinel_a_version_a_length_and_the_wire() {
        assert_eq!(std::mem::size_of::<Section>(), 32 + 2 + WIRE_LEN);
        assert_eq!(&SECTION.sentinel, b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX");
        assert_eq!((SECTION.version, usize::from(SECTION.length)), (1, 8));
        assert_eq!(&SECTION.wire, b"10110001");
    }
}
