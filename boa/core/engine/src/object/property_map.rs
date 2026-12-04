use super::PropertyDescriptor;
use crate::heap::HeapVal;
use crate::property::{DescriptorKind, PropertyDescriptorBuilder};
use boa_heap::Trace;

#[derive(Debug, Clone, Trace)]
enum StoredDescriptorKind {
    Data {
        value: Option<HeapVal>,
        writable: Option<bool>,
    },
    Accessor {
        get: Option<HeapVal>,
        set: Option<HeapVal>,
    },
    Generic,
}

/// In-heap storage mirror of [`PropertyDescriptor`] used by dictionary-mode sparse elements.
#[derive(Debug, Clone, Trace)]
pub struct StoredPropertyDescriptor {
    enumerable: Option<bool>,
    configurable: Option<bool>,
    kind: StoredDescriptorKind,
}

impl StoredPropertyDescriptor {
    pub(crate) fn from_property_descriptor(desc: PropertyDescriptor) -> Self {
        let (enumerable, configurable, mut kind) = desc.into_parts();
        let kind = match &mut kind {
            DescriptorKind::Data { value, writable } => StoredDescriptorKind::Data {
                value: value.take().map(HeapVal::from_js_value),
                writable: *writable,
            },
            DescriptorKind::Accessor { get, set } => StoredDescriptorKind::Accessor {
                get: get.take().map(HeapVal::from_js_value),
                set: set.take().map(HeapVal::from_js_value),
            },
            DescriptorKind::Generic => StoredDescriptorKind::Generic,
        };
        Self {
            enumerable,
            configurable,
            kind,
        }
    }

    pub(crate) fn to_property_descriptor(&self) -> PropertyDescriptor {
        let builder = PropertyDescriptorBuilder::new()
            .maybe_enumerable(self.enumerable)
            .maybe_configurable(self.configurable);
        match &self.kind {
            StoredDescriptorKind::Data { value, writable } => builder
                .maybe_value(value.as_ref().map(HeapVal::to_js_value))
                .maybe_writable(*writable)
                .build(),
            StoredDescriptorKind::Accessor { get, set } => builder
                .maybe_get(get.as_ref().map(HeapVal::to_js_value))
                .maybe_set(set.as_ref().map(HeapVal::to_js_value))
                .build(),
            StoredDescriptorKind::Generic => builder.build(),
        }
    }

    pub(crate) fn has_heap_object(&self) -> bool {
        match &self.kind {
            StoredDescriptorKind::Data { value, .. } => {
                value.as_ref().is_some_and(HeapVal::is_object)
            }
            StoredDescriptorKind::Accessor { get, set } => {
                get.as_ref().is_some_and(HeapVal::is_object)
                    || set.as_ref().is_some_and(HeapVal::is_object)
            }
            StoredDescriptorKind::Generic => false,
        }
    }
}
