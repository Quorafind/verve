//! Generic code that is shared between multiple layout algorithms
pub(crate) mod alignment;

#[cfg(any(feature = "flexbox", feature = "grid"))]
pub(crate) mod baseline;

pub(crate) mod content_size;

#[cfg(feature = "block_layout")]
pub(crate) mod turned;
