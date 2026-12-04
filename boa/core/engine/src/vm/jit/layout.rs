//! Where compiled code finds an object's shape, properties and borrow flag, and the caches it
//! keeps for property accesses.
//!
//! The offsets come from `offset_of!` and from `boa_gc::raw`, except where a `Vec` keeps its
//! pointer and length and a `ThinVec` its length and elements, which Rust does not say and are
//! found by looking at real ones. All of them are checked against a real object, on each thread,
//! before any code relies on them: if anything does not match, property and element accesses are
//! not compiled inline (the fast helpers still run them).
//!
//! What compiled code relies on, besides the offsets:
//!
//! - an object value's pointer bits are its `GcBox`, whose first `u32` is its reference count
//!   (`GcHeader` is `repr(C)`); dropping an object is counting it down, and `inc_ref_count`
//!   panics past `0x7FFF_FFFF`;
//! - a `GcRefCell`'s flag is `0` when unborrowed and `usize::MAX` when borrowed mutably;
//! - a `Shape` is two words, equal exactly for the same shape (`Inner` is `repr(u64)`); a shared
//!   shape never changes its properties or their slots; a shape is freed only by a collection,
//!   which `boa_gc::raw::collections` counts first;
//! - an array's vtable is `ARRAY_EXOTIC_INTERNAL_METHODS`, and its `length` is its first slot;
//! - `IndexedProperties` is a tag word (`DenseI32`, `DenseF64`, `DenseElement` are 0, 1, 2) and
//!   a `ThinVec` whose header is its length and capacity, its elements after.

use std::{cell::Cell, cell::OnceCell, mem::offset_of, ptr};

use thin_vec::ThinVec;

use super::typed_elements::{self, TypedLayout};
use crate::{
    JsObject, JsValue,
    heap::{GcTraced, HeapRefCell, HeapVal},
    object::{
        ErasedObject, ErasedVTableObject, IndexedProperties, PropertyMap, VTABLE_OBJECT_OFFSETS,
    },
};

/// Byte offsets from the address an object value holds (its `GcBox`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ObjectLayout {
    /// The borrow flag of the object's `GcRefCell`, a `usize`.
    pub(crate) flag: i32,
    /// The object's vtable pointer.
    pub(crate) vtable: i32,
    /// The object's shape: two words.
    pub(crate) shape: i32,
    /// The pointer and the length of the property storage, a `Vec<JsValue>`.
    pub(crate) storage_ptr: i32,
    pub(crate) storage_len: i32,
    /// The object's `extensible` flag, a `bool`.
    pub(crate) extensible: i32,
    /// The elements: an `IndexedProperties`, a tag word ([`DENSE_I32`](Self::DENSE_I32), …)
    /// then the word of a `ThinVec` (the address of its header) for the dense kinds.
    pub(crate) indexed: i32,
    /// In a `ThinVec`'s header, where its length (a `usize`) is; its elements follow the
    /// header at `thin_data`, for `i32`, `f64` and `JsValue` alike.
    pub(crate) thin_len: i32,
    pub(crate) thin_data: i32,
    /// This thread's count of garbage collections (`boa_gc::raw::collections`).
    pub(crate) collections: *const Cell<u64>,
    /// Where the elements of typed arrays are, if that checked out too.
    pub(crate) typed: Option<TypedLayout>,
}

thread_local! {
    static LAYOUT: OnceCell<Option<ObjectLayout>> = const { OnceCell::new() };
}

/// The object layout, if it checked out on this thread.
pub(crate) fn object_layout() -> Option<ObjectLayout> {
    LAYOUT.with(|layout| *layout.get_or_init(compute))
}

impl ObjectLayout {
    /// The tags of the dense kinds of `IndexedProperties`.
    pub(crate) const DENSE_I32: i64 = 0;
    pub(crate) const DENSE_F64: i64 = 1;
    pub(crate) const DENSE_ELEMENT: i64 = 2;
}

fn offset(bytes: usize) -> Option<i32> {
    i32::try_from(bytes).ok()
}

/// Where a `Vec<HeapVal>` keeps its pointer and its length, in bytes from its start.
fn vec_words() -> Option<(usize, usize)> {
    const WORDS: usize = size_of::<Vec<HeapVal>>() / size_of::<usize>();
    if size_of::<Vec<HeapVal>>() != WORDS * size_of::<usize>() {
        return None;
    }
    let mut vec: Vec<HeapVal> = Vec::with_capacity(7);
    vec.extend([
        HeapVal::undefined(),
        HeapVal::undefined(),
        HeapVal::undefined(),
    ]);
    // SAFETY: a `Vec` is `WORDS` initialized words.
    let words = unsafe { ptr::from_ref(&vec).cast::<[usize; WORDS]>().read() };
    let find = |value: usize| {
        let mut found = words.iter().enumerate().filter(|&(_, &w)| w == value);
        match (found.next(), found.next()) {
            (Some((index, _)), None) => Some(index * size_of::<usize>()),
            _ => None,
        }
    };
    let pointer = find(vec.as_ptr() as usize)?;
    let len = find(vec.len())?;
    (pointer != len).then_some((pointer, len))
}

/// Where a `ThinVec<T>` keeps its length in its header, and how far from the header its elements
/// start, for each of the element types arrays use; `None` unless they agree.
fn thin_vec_words() -> Option<(usize, usize)> {
    fn probe<T: Clone>(value: T) -> Option<(usize, usize)> {
        if size_of::<ThinVec<T>>() != size_of::<usize>() {
            return None;
        }
        let mut vec: ThinVec<T> = ThinVec::with_capacity(9);
        vec.extend([value.clone(), value.clone(), value]);
        // SAFETY: a `ThinVec` is the address of its header.
        let header = unsafe { ptr::from_ref(&vec).cast::<usize>().read() };
        // The header is two words, length and capacity in some order.
        // SAFETY: the header is at least two initialized words.
        let words = unsafe { (header as *const [usize; 2]).read() };
        let len = match words {
            [3, capacity] if capacity >= 9 => 0,
            [capacity, 3] if capacity >= 9 => size_of::<usize>(),
            _ => return None,
        };
        let data = (vec.as_ptr() as usize).checked_sub(header)?;
        Some((len, data))
    }
    let words = probe(7i32)?;
    (probe(0.5f64)? == words && probe(HeapVal::undefined())? == words).then_some(words)
}

/// Probes `(flag_offset, value_offset)` inside `HeapRefCell<ErasedObject>` on a real cell.
fn probe_ref_cell_offsets(cell_offset: usize) -> Option<(usize, usize)> {
    let mut heap = boa_heap::Heap::new();
    let object = JsObject::with_null_proto_in(&mut heap);
    let ref_cell_base = cell_address(&object) + cell_offset;
    let total = size_of::<HeapRefCell<ErasedObject>>();
    let value_size = size_of::<ErasedObject>();
    let value_offset = {
        let guard = object.borrow();
        (ptr::from_ref(&*guard) as usize).checked_sub(ref_cell_base)?
    };
    let word_size = size_of::<usize>();
    if total < value_offset + value_size || !total.is_multiple_of(word_size) {
        return None;
    }
    let read_isize = |off: usize| -> isize {
        // SAFETY: `off` is word-aligned inside the live `HeapRefCell<ErasedObject>` metadata
        // outside the payload `ErasedObject`; `RefCell`'s borrow flag is an initialized `isize`.
        unsafe { ((ref_cell_base + off) as *const isize).read() }
    };
    let mut candidates = Vec::new();
    for off in (0..total).step_by(word_size) {
        if (value_offset..value_offset + value_size).contains(&off) {
            continue;
        }
        if read_isize(off) == 0 {
            candidates.push(off);
        }
    }
    let read_matches: Vec<usize> = {
        let _guard = object.borrow();
        candidates
            .into_iter()
            .filter(|&off| read_isize(off) == 1)
            .collect()
    };
    let write_matches: Vec<usize> = {
        let _guard = object.borrow_mut();
        read_matches
            .into_iter()
            .filter(|&off| read_isize(off) == -1)
            .collect()
    };
    drop(object);
    match write_matches.as_slice() {
        [flag_offset] => Some((*flag_offset, value_offset)),
        _ => None,
    }
}

fn compute() -> Option<ObjectLayout> {
    let (vtable, cell) = VTABLE_OBJECT_OFFSETS;
    let base = boa_heap::cell_header_payload_offset::<GcTraced<ErasedVTableObject>>();
    let cell = base + cell;
    let (flag_offset, value_offset) = probe_ref_cell_offsets(cell)?;
    let object = cell + value_offset;
    let properties = object + offset_of!(ErasedObject, properties);
    let storage = properties + offset_of!(PropertyMap, storage);
    let (vec_pointer, vec_len) = vec_words()?;
    let (thin_len, thin_data) = thin_vec_words()?;
    let layout = ObjectLayout {
        flag: offset(cell + flag_offset)?,
        vtable: offset(base + vtable)?,
        shape: offset(properties + offset_of!(PropertyMap, shape))?,
        storage_ptr: offset(storage + vec_pointer)?,
        storage_len: offset(storage + vec_len)?,
        extensible: offset(object + offset_of!(ErasedObject, extensible))?,
        indexed: offset(properties + offset_of!(PropertyMap, indexed_properties))?,
        thin_len: offset(thin_len)?,
        thin_data: offset(thin_data)?,
        collections: boa_heap::collection_epoch_ptr(),
        typed: None,
    };
    if !check(&layout) {
        return None;
    }
    Some(ObjectLayout {
        typed: typed_elements::compute(&layout),
        ..layout
    })
}

/// Returns the heap cell address of `object` by dereferencing its `RawGlobalSlot` at `+8`,
/// matching the sequence emitted by [`super::compiler`].
pub(super) fn cell_address(object: &JsObject) -> usize {
    let slot = (JsValue::from(object.clone()).raw_bits() & 0x0000_FFFF_FFFF_FFFF) as usize;
    // SAFETY: `object` is a live `JsObject` whose `RawGlobalSlot` stores its `RawValue` at `+8`.
    let raw = unsafe { ((slot + 8) as *const u64).read() };
    let address = (raw & 0x0000_FFFF_FFFF_FFFF) as usize;
    debug_assert_eq!(address, object.cell_ptr().addr());
    address
}

/// Reads a word at `offset` from an object's cell allocation.
///
/// # Safety
///
/// `offset` must be within the object's cell allocation, at a word-aligned initialized field.
pub(super) unsafe fn word(object: &JsObject, offset: i32) -> u64 {
    let address = cell_address(object) + offset as usize;
    // SAFETY: guaranteed by the caller.
    unsafe { (address as *const u64).read() }
}

/// Reads a byte at `offset` from an object's cell allocation.
///
/// # Safety
///
/// `offset` must be within the object's cell allocation, at an initialized byte.
unsafe fn byte(object: &JsObject, offset: i32) -> u8 {
    let address = cell_address(object) + offset as usize;
    // SAFETY: guaranteed by the caller.
    unsafe { (address as *const u8).read() }
}

/// Whether `layout` reads what Rust says is in a real object.
fn check(layout: &ObjectLayout) -> bool {
    let mut heap = boa_heap::Heap::new();
    let object = JsObject::with_null_proto_in(&mut heap);
    object.borrow_mut().properties_mut().storage.extend([
        HeapVal::from_js_value(JsValue::from(1)),
        HeapVal::from_js_value(JsValue::from(2)),
    ]);
    // SAFETY: the offsets were computed for this type; what they find is checked below.
    let ok = unsafe {
        let unused = word(&object, layout.flag) == 0;
        let reading = {
            let _borrow = object.borrow();
            word(&object, layout.flag) == 1
        };
        let writing = {
            let _borrow = object.borrow_mut();
            word(&object, layout.flag) == u64::MAX
        };
        let borrowed = object.borrow();
        let properties = borrowed.properties();
        let shape = properties.shape.words()
            == [word(&object, layout.shape), word(&object, layout.shape + 8)];
        let storage = word(&object, layout.storage_ptr) == properties.storage.as_ptr() as u64
            && word(&object, layout.storage_len) == 2;
        let vtable = word(&object, layout.vtable) == ptr::from_ref(object.vtable()) as u64;
        let extensible = byte(&object, layout.extensible) == 1;
        drop(borrowed);
        let elements = check_elements(&object, layout);
        unused && reading && writing && shape && storage && vtable && extensible && elements
    };
    drop(object);
    ok
}

/// Whether `layout` finds each dense kind of elements where Rust puts them.
///
/// # Safety
///
/// As [`word`].
unsafe fn check_elements(object: &JsObject, layout: &ObjectLayout) -> bool {
    let kinds = [
        (
            ObjectLayout::DENSE_I32,
            IndexedProperties::DenseI32(ThinVec::from([4, 5])),
            u64::from(5u32),
        ),
        (
            ObjectLayout::DENSE_F64,
            IndexedProperties::DenseF64(ThinVec::from([0.25, 2.5])),
            2.5f64.to_bits(),
        ),
        (
            ObjectLayout::DENSE_ELEMENT,
            IndexedProperties::DenseElement(ThinVec::from([
                HeapVal::null(),
                HeapVal::from_js_value(JsValue::from(9)),
            ])),
            JsValue::from(9).raw_bits(),
        ),
    ];
    let mut ok = true;
    for (tag, elements, second) in kinds {
        object.borrow_mut().properties_mut().indexed_properties = elements;
        // SAFETY: as the caller guarantees; the header and elements are read as Rust made them.
        unsafe {
            let header = word(object, layout.indexed + 8) as usize;
            let len = (header as *const u64)
                .byte_add(layout.thin_len as usize)
                .read();
            let data = (header as *const u8).byte_add(layout.thin_data as usize);
            let value = if tag == ObjectLayout::DENSE_I32 {
                u64::from(data.byte_add(4).cast::<u32>().read_unaligned())
            } else {
                data.byte_add(8).cast::<u64>().read_unaligned()
            };
            ok &= word(object, layout.indexed) == tag as u64 && len == 2 && value == second;
        }
    }
    object.borrow_mut().properties_mut().indexed_properties = IndexedProperties::default();
    ok
}

/// What compiled code remembers about one property access: the shape of the last object whose
/// own data property it was, the property's storage slot, and the count of collections then.
/// The shape is still that shape as long as no collection has run since (shapes are freed only
/// by collections), and only shared shapes are kept, whose properties never change.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct SiteCache {
    pub(crate) shape: [Cell<u64>; 2],
    pub(crate) collections: Cell<u64>,
    pub(crate) slot: Cell<u64>,
    /// For a typed array's `length` (`typed_length.rs`): the shapes of the prototypes down to the
    /// one with the accessor, how many there are (none while nothing is remembered), and the
    /// length of the property storage of the receiver and of each of them. The receiver's shape
    /// and the accessor's slot are the fields above.
    pub(crate) chain: [[Cell<u64>; 2]; Self::CHAIN],
    pub(crate) lens: [Cell<u32>; Self::CHAIN + 1],
    /// The prototypes themselves (addresses of their `GcBox`es) and the bits of the intrinsic
    /// getter found in the last of them.
    pub(crate) objects: [Cell<u64>; Self::CHAIN],
    pub(crate) getter: Cell<u64>,
    pub(crate) depth: Cell<u32>,
}

impl SiteCache {
    pub(crate) const SHAPE: i32 = offset_of!(Self, shape) as i32;
    pub(crate) const COLLECTIONS: i32 = offset_of!(Self, collections) as i32;
    pub(crate) const SLOT: i32 = offset_of!(Self, slot) as i32;

    pub(crate) fn new() -> Self {
        Self {
            shape: [Cell::new(0), Cell::new(0)],
            // Never a count of collections: matches nothing until filled.
            collections: Cell::new(u64::MAX),
            slot: Cell::new(0),
            chain: std::array::from_fn(|_| [Cell::new(0), Cell::new(0)]),
            lens: std::array::from_fn(|_| Cell::new(0)),
            objects: std::array::from_fn(|_| Cell::new(0)),
            getter: Cell::new(0),
            depth: Cell::new(0),
        }
    }

    /// Remembers that `object`'s own data property at `slot` is the one accessed, if its shape
    /// is shared.
    pub(crate) fn fill(&self, object: &JsObject, slot: u32, layout: &ObjectLayout) {
        let Ok(borrowed) = object.try_borrow() else {
            return;
        };
        let shape = borrowed.shape();
        if !shape.is_shared() {
            return;
        }
        let [tag, pointer] = shape.words();
        self.shape[0].set(tag);
        self.shape[1].set(pointer);
        self.slot.set(u64::from(slot));
        // SAFETY: the cell lives as long as the thread, which runs this code.
        self.collections.set(unsafe { (*layout.collections).get() });
        #[cfg(test)]
        FILLS.with(|fills| fills.set(fills.get() + 1));
    }
}

#[cfg(test)]
thread_local! {
    /// How many times a site was filled on this thread: each is a miss of the inline path.
    pub(crate) static FILLS: Cell<u64> = const { Cell::new(0) };
}
