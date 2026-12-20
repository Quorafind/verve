// Reexports `std::time` for all other platforms. This could cause panics on
// platforms that don't support `Instant::now()`.
pub use std::time;
