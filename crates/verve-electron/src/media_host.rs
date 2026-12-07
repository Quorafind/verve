//! Re-exports the shared async media backend abstraction from [`verve_page::media`].
//!
//! Electron keeps `Unsupported` as its default backend (reporting `MEDIA_ERR_SRC_NOT_SUPPORTED`
//! code 4) unless the optional `media` feature is enabled in later phases.

pub(crate) use verve_page::media::{MediaBackend, UnsupportedMedia as Unsupported};
