use boa_heap::Trace;

use crate::JsString;

/// Private runtime environment.
#[derive(Clone, Debug)]
pub struct PrivateEnvironment {
    /// The unique identifier of the private names.
    id: usize,

    /// The `[[Description]]` internal slot of the private names.
    descriptions: Vec<JsString>,
}

// Safety: PrivateEnvironment does not contain any objects that need to be traced.
impl Trace for PrivateEnvironment {
    #[inline]
    fn trace(&self, _visitor: &mut boa_heap::Visitor) {}
}

impl PrivateEnvironment {
    /// Creates a new `PrivateEnvironment`.
    pub fn new(id: usize, descriptions: Vec<JsString>) -> Self {
        Self { id, descriptions }
    }

    /// Gets the id of this private environment.
    pub const fn id(&self) -> usize {
        self.id
    }

    /// Gets the descriptions of this private environment.
    pub fn descriptions(&self) -> &[JsString] {
        &self.descriptions
    }
}
