use boa_macros::{Finalize, Trace};

use super::SharedShape;

/// This is a wrapper around [`SharedShape`] that ensures it's root shape.
///
/// Represent the root shape that [`SharedShape`] transitions start from.
#[derive(Debug, Clone, Trace, Finalize)]
pub struct RootShape {
    shape: SharedShape,
}

impl Default for RootShape {
    #[inline]
    fn default() -> Self {
        let mut heap = boa_heap::Heap::new();
        Self::new_in(&mut heap)
    }
}

impl RootShape {
    /// Creates a new [`RootShape`] allocated in `heap`.
    #[inline]
    #[must_use]
    pub fn new_in(heap: &mut boa_heap::Heap) -> Self {
        Self {
            shape: SharedShape::root_in(heap),
        }
    }

    /// Gets the inner [`SharedShape`].
    #[must_use]
    pub const fn shape(&self) -> &SharedShape {
        &self.shape
    }
}
