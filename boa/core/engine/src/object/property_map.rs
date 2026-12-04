use super::PropertyDescriptor;
use crate::heap::HeapVal;
use crate::value::JsVariant;
use crate::{
    JsValue,
    property::{DescriptorKind, PropertyDescriptorBuilder},
};
use boa_heap::Trace;
use rustc_hash::FxHashMap;
use std::{collections::hash_map, iter::FusedIterator};
use thin_vec::ThinVec;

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

/// In-heap storage mirror of [`PropertyDescriptor`] used by [`IndexedProperties::SparseProperty`].
#[derive(Debug, Clone, Trace)]
pub struct StoredPropertyDescriptor {
    enumerable: Option<bool>,
    configurable: Option<bool>,
    kind: StoredDescriptorKind,
}

impl StoredPropertyDescriptor {
    fn from_property_descriptor(desc: PropertyDescriptor) -> Self {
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

    const fn from_simple_value(value: HeapVal) -> Self {
        Self {
            enumerable: Some(true),
            configurable: Some(true),
            kind: StoredDescriptorKind::Data {
                value: Some(value),
                writable: Some(true),
            },
        }
    }

    fn to_property_descriptor(&self) -> PropertyDescriptor {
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
}

/// This represents all the indexed properties.
///
/// The index properties can be stored in two storage methods:
///
/// ## Dense Storage
///
/// Dense storage holds a contiguous array of properties where the index in the array is the key of the property.
/// These are known to be data descriptors with a value field, writable field set to `true`, configurable field set to `true`, enumerable field set to `true`.
///
/// Since we know the properties of the property descriptors (and they are all the same) we can omit it and just store only
/// the value field and construct the data property descriptor on demand.
///
/// ## Sparse Storage
///
/// This storage is used as a backup if the element keys are not continuous or the property descriptors
/// are not data descriptors with a value field, writable field set to `true`, configurable field set to `true`, enumerable field set to `true`.
///
/// This method uses more space, since we also have to store the property descriptors, not just the value.
/// It is also slower because we need to do a hash lookup.
///
/// `repr(u64)`: a tag word (the variants in order from 0) and the payload's word, which the
/// JIT reads.
#[derive(Debug, Trace)]
#[repr(u64)]
pub enum IndexedProperties {
    /// Dense [`i32`] storage.
    DenseI32(ThinVec<i32>),

    /// Dense [`f64`] storage.
    DenseF64(ThinVec<f64>),

    /// Dense [`HeapVal`] storage.
    DenseElement(ThinVec<HeapVal>),

    /// Sparse storage that only keeps element values.
    SparseElement(Box<FxHashMap<u32, HeapVal>>),

    /// Sparse storage that keeps full property descriptors.
    SparseProperty(Box<FxHashMap<u32, StoredPropertyDescriptor>>),
}

const _: () = {
    assert!(size_of::<IndexedProperties>() == 2 * size_of::<u64>());
    assert!(size_of::<ThinVec<HeapVal>>() == size_of::<ThinVec<JsValue>>());
};

impl Default for IndexedProperties {
    #[inline]
    fn default() -> Self {
        Self::DenseI32(ThinVec::new())
    }
}

impl IndexedProperties {
    /// Returns `true` if there are no indexed properties stored.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::DenseI32(v) => v.is_empty(),
            Self::DenseF64(v) => v.is_empty(),
            Self::DenseElement(v) => v.is_empty(),
            Self::SparseElement(m) => m.is_empty(),
            Self::SparseProperty(m) => m.is_empty(),
        }
    }

    pub(crate) fn from_dense_js_value(elements: ThinVec<JsValue>) -> Self {
        if elements.is_empty() {
            return Self::default();
        }
        Self::DenseElement(elements.into_iter().map(HeapVal::from_js_value).collect())
    }

    #[inline]
    fn property_simple_value(property: &PropertyDescriptor) -> Option<&JsValue> {
        if property.writable().unwrap_or(false)
            && property.enumerable().unwrap_or(false)
            && property.configurable().unwrap_or(false)
        {
            property.value()
        } else {
            None
        }
    }

    /// Get a property descriptor if it exists.
    pub(crate) fn get(&self, key: u32) -> Option<PropertyDescriptor> {
        let value = match self {
            Self::DenseI32(vec) => vec.get(key as usize).copied()?.into(),
            Self::DenseF64(vec) => vec.get(key as usize).copied()?.into(),
            Self::DenseElement(vec) => vec.get(key as usize)?.to_js_value(),
            Self::SparseElement(map) => map.get(&key)?.to_js_value(),
            Self::SparseProperty(map) => {
                return map
                    .get(&key)
                    .map(StoredPropertyDescriptor::to_property_descriptor);
            }
        };

        Some(
            PropertyDescriptorBuilder::new()
                .writable(true)
                .enumerable(true)
                .configurable(true)
                .value(value)
                .build(),
        )
    }

    /// Helper function for converting from a dense storage type to sparse storage type.
    fn convert_dense_to_sparse<T>(
        vec: &mut ThinVec<T>,
        to_heap: fn(T) -> HeapVal,
    ) -> FxHashMap<u32, StoredPropertyDescriptor> {
        let data = std::mem::take(vec);

        data.into_iter()
            .enumerate()
            .map(|(index, value)| {
                (
                    index as u32,
                    StoredPropertyDescriptor::from_simple_value(to_heap(value)),
                )
            })
            .collect()
    }

    fn convert_dense_to_sparse_values<T>(
        vec: &mut ThinVec<T>,
        to_heap: fn(T) -> HeapVal,
    ) -> FxHashMap<u32, HeapVal> {
        let data = std::mem::take(vec);

        data.into_iter()
            .enumerate()
            .map(|(index, value)| (index as u32, to_heap(value)))
            .collect()
    }

    fn convert_to_sparse_and_insert(&mut self, key: u32, property: PropertyDescriptor) -> bool {
        let stored = StoredPropertyDescriptor::from_property_descriptor(property);
        let mut descriptors = match self {
            Self::DenseI32(vec) => {
                Self::convert_dense_to_sparse(vec, |v| HeapVal::from_js_value(JsValue::from(v)))
            }
            Self::DenseF64(vec) => {
                Self::convert_dense_to_sparse(vec, |v| HeapVal::from_js_value(JsValue::from(v)))
            }
            Self::DenseElement(vec) => Self::convert_dense_to_sparse(vec, std::convert::identity),
            Self::SparseElement(map) => map
                .iter()
                .map(|(&index, value)| {
                    (
                        index,
                        StoredPropertyDescriptor::from_simple_value(value.clone()),
                    )
                })
                .collect(),
            Self::SparseProperty(map) => {
                return map.insert(key, stored).is_some();
            }
        };

        let replaced = descriptors.insert(key, stored).is_some();
        *self = Self::SparseProperty(Box::new(descriptors));
        replaced
    }

    /// Inserts a property descriptor with the specified key.
    pub(crate) fn insert(&mut self, key: u32, property: PropertyDescriptor) -> bool {
        let Some(value) = Self::property_simple_value(&property) else {
            return self.convert_to_sparse_and_insert(key, property);
        };

        match self {
            // Fast Path: contiguous array access without creating holes.
            Self::DenseI32(vec) if key <= vec.len() as u32 => {
                let len = vec.len() as u32;

                if let Some(val) = value.as_i32() {
                    // If the key is pointing one past the last element, we push it!
                    //
                    // Since the previous key is the current key - 1. Meaning that the elements are continuous.
                    if key == len {
                        vec.push(val);
                        return false;
                    }

                    // If the key points at an already taken index, set it.
                    vec[key as usize] = val;
                    return true;
                }

                if let Some(num) = value.as_number() {
                    let mut vec = vec.iter().copied().map(f64::from).collect::<ThinVec<_>>();

                    // If the key is pointing one past the last element, we push it!
                    //
                    // Since the previous key is the current key - 1. Meaning that the elements are continuous.
                    if key == len {
                        vec.push(num);
                        *self = Self::DenseF64(vec);
                        return false;
                    }

                    // If the key points at an already taken index, set it.
                    vec[key as usize] = num;
                    *self = Self::DenseF64(vec);
                    return true;
                }

                let mut vec = vec
                    .iter()
                    .copied()
                    .map(|v| HeapVal::from_js_value(JsValue::from(v)))
                    .collect::<ThinVec<HeapVal>>();

                // If the key is pointing one past the last element, we push it!
                //
                // Since the previous key is the current key - 1. Meaning that the elements are continuous.
                if key == len {
                    vec.push(HeapVal::from_js_value(value.clone()));
                    *self = Self::DenseElement(vec);
                    return false;
                }

                // If the key points at an already taken index, set it.
                vec[key as usize] = HeapVal::from_js_value(value.clone());
                *self = Self::DenseElement(vec);
                true
            }
            Self::DenseF64(vec) if key <= vec.len() as u32 => {
                let len = vec.len() as u32;

                if let Some(num) = value.as_number() {
                    // If the key is pointing one past the last element, we push it!
                    //
                    // Since the previous key is the current key - 1. Meaning that the elements are continuous.
                    if key == len {
                        vec.push(num);
                        return false;
                    }

                    // If the key points at an already taken index, swap and return it.
                    vec[key as usize] = num;
                    return true;
                }

                let mut vec = vec
                    .iter()
                    .copied()
                    .map(|v| HeapVal::from_js_value(JsValue::from(v)))
                    .collect::<ThinVec<HeapVal>>();

                // If the key is pointing one past the last element, we push it!
                //
                // Since the previous key is the current key - 1. Meaning that the elements are continuous.
                if key == len {
                    vec.push(HeapVal::from_js_value(value.clone()));
                    *self = Self::DenseElement(vec);
                    return false;
                }

                // If the key points at an already taken index, set it.
                vec[key as usize] = HeapVal::from_js_value(value.clone());
                *self = Self::DenseElement(vec);
                true
            }
            Self::DenseElement(vec) if key <= vec.len() as u32 => {
                let len = vec.len() as u32;

                // If the key is pointing one past the last element, we push it!
                //
                // Since the previous key is the current key - 1. Meaning that the elements are continuous.
                if key == len {
                    vec.push(HeapVal::from_js_value(value.clone()));
                    return false;
                }

                // If the key points at an already taken index, set it.
                vec[key as usize] = HeapVal::from_js_value(value.clone());
                true
            }
            // Creating a hole: transition dense storage into sparse element storage.
            Self::DenseI32(vec) => {
                let mut values = Self::convert_dense_to_sparse_values(vec, |v| {
                    HeapVal::from_js_value(JsValue::from(v))
                });
                let replaced = values
                    .insert(key, HeapVal::from_js_value(value.clone()))
                    .is_some();
                *self = Self::SparseElement(Box::new(values));
                replaced
            }
            Self::DenseF64(vec) => {
                let mut values = Self::convert_dense_to_sparse_values(vec, |v| {
                    HeapVal::from_js_value(JsValue::from(v))
                });
                let replaced = values
                    .insert(key, HeapVal::from_js_value(value.clone()))
                    .is_some();
                *self = Self::SparseElement(Box::new(values));
                replaced
            }
            Self::DenseElement(vec) => {
                let mut values = Self::convert_dense_to_sparse_values(vec, std::convert::identity);
                let replaced = values
                    .insert(key, HeapVal::from_js_value(value.clone()))
                    .is_some();
                *self = Self::SparseElement(Box::new(values));
                replaced
            }
            Self::SparseElement(map) => map
                .insert(key, HeapVal::from_js_value(value.clone()))
                .is_some(),
            Self::SparseProperty(map) => map
                .insert(
                    key,
                    StoredPropertyDescriptor::from_simple_value(HeapVal::from_js_value(
                        value.clone(),
                    )),
                )
                .is_some(),
        }
    }

    fn convert_to_sparse_and_remove(&mut self, key: u32) -> bool {
        let mut descriptors = match self {
            IndexedProperties::DenseI32(vec) => Self::convert_dense_to_sparse_values(vec, |v| {
                HeapVal::from_js_value(JsValue::from(v))
            }),
            IndexedProperties::DenseF64(vec) => Self::convert_dense_to_sparse_values(vec, |v| {
                HeapVal::from_js_value(JsValue::from(v))
            }),
            IndexedProperties::DenseElement(vec) => {
                Self::convert_dense_to_sparse_values(vec, std::convert::identity)
            }
            IndexedProperties::SparseProperty(map) => return map.remove(&key).is_some(),
            IndexedProperties::SparseElement(map) => {
                return map.remove(&key).is_some();
            }
        };

        let removed = descriptors.remove(&key).is_some();
        *self = Self::SparseElement(Box::new(descriptors));
        removed
    }

    /// Removes a property descriptor with the specified key.
    pub(crate) fn remove(&mut self, key: u32) -> bool {
        match self {
            // Fast Paths: contiguous storage.
            //
            // If the key is pointing at the last element, then we pop it.
            Self::DenseI32(vec) if (key + 1) == vec.len() as u32 => {
                vec.pop();
                true
            }
            // If the key is out of range then don't do anything.
            Self::DenseI32(vec) if key >= vec.len() as u32 => false,
            Self::DenseF64(vec) if (key + 1) == vec.len() as u32 => {
                vec.pop();
                true
            }
            Self::DenseF64(vec) if key >= vec.len() as u32 => false,
            Self::DenseElement(vec) if (key + 1) == vec.len() as u32 => {
                vec.pop();
                true
            }
            Self::DenseElement(vec) if key >= vec.len() as u32 => false,
            // Slow Paths: non-contiguous storage.
            Self::SparseElement(map) => map.remove(&key).is_some(),
            Self::SparseProperty(map) => map.remove(&key).is_some(),
            _ => self.convert_to_sparse_and_remove(key),
        }
    }

    /// Check if we contain the key to a property descriptor.
    pub(crate) fn contains_key(&self, key: u32) -> bool {
        match self {
            Self::DenseI32(vec) => (0..vec.len() as u32).contains(&key),
            Self::DenseF64(vec) => (0..vec.len() as u32).contains(&key),
            Self::DenseElement(vec) => (0..vec.len() as u32).contains(&key),
            Self::SparseElement(map) => map.contains_key(&key),
            Self::SparseProperty(map) => map.contains_key(&key),
        }
    }

    /// Pushes a value to the end of the dense indexed properties.
    ///
    /// Returns `true` if the push succeeded (storage is dense), `false` if
    /// the storage is sparse and the caller should fall back to the slow path.
    ///
    /// Handles type transitions: `DenseI32` → `DenseF64` → `DenseElement`.
    pub(crate) fn push_dense(&mut self, value: &JsValue) -> bool {
        match self {
            Self::DenseI32(vec) => {
                if let Some(i) = value.as_i32() {
                    vec.push(i);
                } else if let Some(n) = value.as_number() {
                    let mut new_vec: ThinVec<f64> = vec.iter().copied().map(f64::from).collect();
                    new_vec.push(n);
                    *self = Self::DenseF64(new_vec);
                } else {
                    let mut new_vec: ThinVec<HeapVal> = vec
                        .iter()
                        .copied()
                        .map(|v| HeapVal::from_js_value(JsValue::from(v)))
                        .collect();
                    new_vec.push(HeapVal::from_js_value(value.clone()));
                    *self = Self::DenseElement(new_vec);
                }
                true
            }
            Self::DenseF64(vec) => {
                if let Some(n) = value.as_number() {
                    vec.push(n);
                } else {
                    let mut new_vec: ThinVec<HeapVal> = vec
                        .iter()
                        .copied()
                        .map(|v| HeapVal::from_js_value(JsValue::from(v)))
                        .collect();
                    new_vec.push(HeapVal::from_js_value(value.clone()));
                    *self = Self::DenseElement(new_vec);
                }
                true
            }
            Self::DenseElement(vec) => {
                vec.push(HeapVal::from_js_value(value.clone()));
                true
            }
            Self::SparseElement(_) | Self::SparseProperty(_) => false,
        }
    }

    /// Transform this array into a sparse array if it isn't so already.
    pub(crate) fn transform_to_sparse(&mut self) {
        match &*self {
            Self::DenseI32(v) => {
                *self = Self::SparseElement(Box::new(
                    v.into_iter()
                        .copied()
                        .enumerate()
                        .map(|(i, v)| (i as u32, HeapVal::from_js_value(JsValue::from(v))))
                        .collect(),
                ));
            }
            Self::DenseF64(v) => {
                *self = Self::SparseElement(Box::new(
                    v.into_iter()
                        .copied()
                        .enumerate()
                        .map(|(i, v)| (i as u32, HeapVal::from_js_value(JsValue::from(v))))
                        .collect(),
                ));
            }
            Self::DenseElement(v) => {
                *self = Self::SparseElement(Box::new(
                    v.into_iter()
                        .enumerate()
                        .map(|(i, v)| (i as u32, v.clone()))
                        .collect(),
                ));
            }
            _ => {}
        }
    }

    pub(crate) fn get_dense_property(&self, index: u32) -> Option<JsValue> {
        let index = index as usize;
        match self {
            Self::DenseI32(properties) => properties.get(index).copied().map(JsValue::from),
            Self::DenseF64(properties) => properties.get(index).copied().map(JsValue::from),
            Self::DenseElement(properties) => properties.get(index).map(HeapVal::to_js_value),
            Self::SparseProperty(_) | Self::SparseElement(_) => None,
        }
    }

    pub(crate) fn set_dense_property(&mut self, index: u32, value: &JsValue) -> bool {
        let index = index as usize;
        match self {
            Self::DenseI32(properties) => {
                let Some(element) = properties.get_mut(index) else {
                    return false;
                };
                let is_rational_integer = |n: f64| n.to_bits() == f64::from(n as i32).to_bits();
                let value = match value.variant() {
                    JsVariant::Integer32(n) => n,
                    JsVariant::Float64(n) if is_rational_integer(n) => n as i32,
                    JsVariant::Float64(value) => {
                        let mut properties = properties
                            .iter()
                            .copied()
                            .map(f64::from)
                            .collect::<ThinVec<_>>();
                        properties[index] = value;
                        *self = Self::DenseF64(properties);
                        return true;
                    }
                    _ => {
                        let mut properties = properties
                            .iter()
                            .copied()
                            .map(|v| HeapVal::from_js_value(JsValue::from(v)))
                            .collect::<ThinVec<HeapVal>>();
                        properties[index] = HeapVal::from_js_value(value.clone());
                        *self = Self::DenseElement(properties);
                        return true;
                    }
                };
                *element = value;
                true
            }
            Self::DenseF64(properties) => {
                let Some(element) = properties.get_mut(index) else {
                    return false;
                };
                let Some(value) = value.as_number() else {
                    let mut properties = properties
                        .iter()
                        .copied()
                        .map(|v| HeapVal::from_js_value(JsValue::from(v)))
                        .collect::<ThinVec<HeapVal>>();
                    properties[index] = HeapVal::from_js_value(value.clone());
                    *self = Self::DenseElement(properties);
                    return true;
                };
                *element = value;
                true
            }
            Self::DenseElement(properties) => {
                let Some(element) = properties.get_mut(index) else {
                    return false;
                };
                *element = HeapVal::from_js_value(value.clone());
                true
            }
            Self::SparseProperty(_) | Self::SparseElement(_) => false,
        }
    }

    pub(crate) fn to_dense_indexed_properties(&self) -> Option<ThinVec<JsValue>> {
        match self {
            Self::DenseI32(properties) => {
                Some(properties.iter().copied().map(JsValue::from).collect())
            }
            Self::DenseF64(properties) => {
                Some(properties.iter().copied().map(JsValue::from).collect())
            }
            Self::DenseElement(properties) => {
                Some(properties.iter().map(HeapVal::to_js_value).collect())
            }
            Self::SparseProperty(_) | Self::SparseElement(_) => None,
        }
    }

    pub(crate) fn iter(&self) -> IndexProperties<'_> {
        match self {
            Self::DenseI32(vec) => IndexProperties::DenseI32(vec.iter().enumerate()),
            Self::DenseF64(vec) => IndexProperties::DenseF64(vec.iter().enumerate()),
            Self::DenseElement(vec) => IndexProperties::DenseElement(vec.iter().enumerate()),
            Self::SparseElement(map) => IndexProperties::SparseElement(map.iter()),
            Self::SparseProperty(map) => IndexProperties::SparseProperty(map.iter()),
        }
    }

    pub(crate) fn keys(&self) -> IndexPropertyKeys<'_> {
        match self {
            Self::DenseI32(vec) => IndexPropertyKeys::Dense(0..vec.len() as u32),
            Self::DenseF64(vec) => IndexPropertyKeys::Dense(0..vec.len() as u32),
            Self::DenseElement(vec) => IndexPropertyKeys::Dense(0..vec.len() as u32),
            Self::SparseElement(map) => IndexPropertyKeys::SparseElement(map.keys()),
            Self::SparseProperty(map) => IndexPropertyKeys::SparseProperty(map.keys()),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn values(&self) -> IndexPropertyValues<'_> {
        match self {
            Self::DenseI32(vec) => IndexPropertyValues::DenseI32(vec.iter()),
            Self::DenseF64(vec) => IndexPropertyValues::DenseF64(vec.iter()),
            Self::DenseElement(vec) => IndexPropertyValues::DenseElement(vec.iter()),
            Self::SparseElement(map) => IndexPropertyValues::SparseElement(map.values()),
            Self::SparseProperty(map) => IndexPropertyValues::SparseProperty(map.values()),
        }
    }
}

impl<'a> IntoIterator for &'a IndexedProperties {
    type IntoIter = IndexProperties<'a>;
    type Item = (u32, PropertyDescriptor);
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// An iterator over the indexed property entries of an `Object`.
#[derive(Debug, Clone)]
pub enum IndexProperties<'a> {
    /// An iterator over dense i32, Vec backed indexed property entries of an `Object`.
    DenseI32(std::iter::Enumerate<std::slice::Iter<'a, i32>>),

    /// An iterator over dense f64, Vec backed indexed property entries of an `Object`.
    DenseF64(std::iter::Enumerate<std::slice::Iter<'a, f64>>),

    /// An iterator over dense, Vec backed indexed property entries of an `Object`.
    DenseElement(std::iter::Enumerate<std::slice::Iter<'a, HeapVal>>),

    /// An iterator over sparse, `HashMap` backed indexed property entries storing raw values.
    SparseElement(hash_map::Iter<'a, u32, HeapVal>),

    /// An iterator over sparse, `HashMap` backed indexed property entries storing descriptors.
    SparseProperty(hash_map::Iter<'a, u32, StoredPropertyDescriptor>),
}

impl Iterator for IndexProperties<'_> {
    type Item = (u32, PropertyDescriptor);

    fn next(&mut self) -> Option<Self::Item> {
        let (index, value) = match self {
            Self::DenseI32(vec) => vec
                .next()
                .map(|(index, value)| (index, JsValue::from(*value)))?,
            Self::DenseF64(vec) => vec
                .next()
                .map(|(index, value)| (index, JsValue::from(*value)))?,
            Self::DenseElement(vec) => vec
                .next()
                .map(|(index, value)| (index, value.to_js_value()))?,
            Self::SparseProperty(map) => {
                return map
                    .next()
                    .map(|(index, value)| (*index, value.to_property_descriptor()));
            }
            Self::SparseElement(map) => map
                .next()
                .map(|(index, value)| (*index as usize, value.to_js_value()))?,
        };

        Some((
            index as u32,
            PropertyDescriptorBuilder::new()
                .writable(true)
                .configurable(true)
                .enumerable(true)
                .value(value)
                .build(),
        ))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::DenseI32(vec) => vec.size_hint(),
            Self::DenseF64(vec) => vec.size_hint(),
            Self::DenseElement(vec) => vec.size_hint(),
            Self::SparseProperty(map) => map.size_hint(),
            Self::SparseElement(map) => map.size_hint(),
        }
    }
}

impl ExactSizeIterator for IndexProperties<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::DenseI32(vec) => vec.len(),
            Self::DenseF64(vec) => vec.len(),
            Self::DenseElement(vec) => vec.len(),
            Self::SparseProperty(map) => map.len(),
            Self::SparseElement(map) => map.len(),
        }
    }
}

impl FusedIterator for IndexProperties<'_> {}

/// An iterator over the index keys (`u32`) of an `Object`.
#[derive(Debug, Clone)]
pub enum IndexPropertyKeys<'a> {
    /// An iterator over dense, Vec backed indexed property entries of an `Object`.
    Dense(std::ops::Range<u32>),

    /// An iterator over sparse, `HashMap` backed indexed property entries of an `Object`.
    SparseProperty(hash_map::Keys<'a, u32, StoredPropertyDescriptor>),

    /// An iterator over sparse, `HashMap` backed indexed property entries storing values.
    SparseElement(hash_map::Keys<'a, u32, HeapVal>),
}

impl Iterator for IndexPropertyKeys<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Dense(vec) => vec.next(),
            Self::SparseProperty(map) => map.next().copied(),
            Self::SparseElement(map) => map.next().copied(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Dense(vec) => vec.size_hint(),
            Self::SparseProperty(map) => map.size_hint(),
            Self::SparseElement(map) => map.size_hint(),
        }
    }
}

impl ExactSizeIterator for IndexPropertyKeys<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Dense(vec) => vec.len(),
            Self::SparseProperty(map) => map.len(),
            Self::SparseElement(map) => map.len(),
        }
    }
}

impl FusedIterator for IndexPropertyKeys<'_> {}

/// An iterator over the index values (`Property`) of an `Object`.
#[derive(Debug, Clone)]
#[allow(variant_size_differences)]
pub enum IndexPropertyValues<'a> {
    /// An iterator over dense, Vec backed indexed property entries of an `Object`.
    DenseI32(std::slice::Iter<'a, i32>),

    /// An iterator over dense, Vec backed indexed property entries of an `Object`.
    DenseF64(std::slice::Iter<'a, f64>),

    /// An iterator over dense, Vec backed indexed property entries of an `Object`.
    DenseElement(std::slice::Iter<'a, HeapVal>),

    /// An iterator over sparse, `HashMap` backed indexed property entries of an `Object`.
    SparseProperty(hash_map::Values<'a, u32, StoredPropertyDescriptor>),

    /// An iterator over sparse, `HashMap` backed indexed property entries storing values.
    SparseElement(hash_map::Values<'a, u32, HeapVal>),
}

impl Iterator for IndexPropertyValues<'_> {
    type Item = PropertyDescriptor;

    fn next(&mut self) -> Option<Self::Item> {
        let value = match self {
            Self::DenseI32(vec) => vec.next().copied()?.into(),
            Self::DenseF64(vec) => vec.next().copied()?.into(),
            Self::DenseElement(vec) => vec.next().map(HeapVal::to_js_value)?,
            Self::SparseProperty(map) => {
                return map
                    .next()
                    .map(StoredPropertyDescriptor::to_property_descriptor);
            }
            Self::SparseElement(map) => map.next().map(HeapVal::to_js_value)?,
        };

        Some(
            PropertyDescriptorBuilder::new()
                .writable(true)
                .configurable(true)
                .enumerable(true)
                .value(value)
                .build(),
        )
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::DenseI32(vec) => vec.size_hint(),
            Self::DenseF64(vec) => vec.size_hint(),
            Self::DenseElement(vec) => vec.size_hint(),
            Self::SparseProperty(map) => map.size_hint(),
            Self::SparseElement(map) => map.size_hint(),
        }
    }
}

impl ExactSizeIterator for IndexPropertyValues<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::DenseI32(vec) => vec.len(),
            Self::DenseF64(vec) => vec.len(),
            Self::DenseElement(vec) => vec.len(),
            Self::SparseProperty(map) => map.len(),
            Self::SparseElement(map) => map.len(),
        }
    }
}
