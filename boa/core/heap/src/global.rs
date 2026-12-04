//! Persistent reference-counted root table: [`GlobalTable`], [`Global`], and [`GlobalValue`].

#![forbid(unsafe_code)]

use core::cell::{Cell, RefCell};
use core::fmt;
use core::marker::PhantomData;
use std::rc::Rc;

use boa_jit_abi::RawValue;

use crate::handle::{Gc, HeapCell, NoGc, Value};
use crate::raw::CellPtr;

const FREE_NONE: u32 = u32::MAX;

struct GlobalSlot(Cell<RawValue>, u32, u32);

struct Slab {
    slots: Vec<GlobalSlot>,
    free_head: u32,
    live_count: usize,
}

impl Slab {
    fn insert(&mut self, raw: RawValue) -> u32 {
        self.live_count += 1;
        if self.free_head != FREE_NONE {
            let idx = self.free_head;
            let slot = &mut self.slots[idx as usize];
            (self.free_head, slot.1, slot.2) = (slot.2, 1, FREE_NONE);
            slot.0.set(raw);
            return idx;
        }
        let idx = u32::try_from(self.slots.len()).expect("GlobalTable slot count exceeds u32");
        assert!(idx < FREE_NONE, "GlobalTable slot capacity exhausted");
        self.slots.push(GlobalSlot(Cell::new(raw), 1, FREE_NONE));
        idx
    }

    fn dec_ref(&mut self, idx: u32) {
        let (head, slot) = (self.free_head, &mut self.slots[idx as usize]);
        debug_assert!(slot.1 > 0);
        if slot.1 > 1 {
            slot.1 -= 1;
        } else {
            slot.0.set(RawValue::HOLE);
            (slot.1, slot.2, self.free_head, self.live_count) = (0, head, idx, self.live_count - 1);
        }
    }
}

struct GlobalTableInner(u64, RefCell<Slab>);

/// Slab of persistent, reference-counted GC root slots owned by a [`crate::Heap`].
pub struct GlobalTable(Rc<GlobalTableInner>);

impl GlobalTable {
    pub(crate) fn new(heap_id: u64) -> Self {
        let slab = Slab {
            slots: Vec::new(),
            free_head: FREE_NONE,
            live_count: 0,
        };
        Self(Rc::new(GlobalTableInner(heap_id, RefCell::new(slab))))
    }

    pub(crate) fn insert_typed<T: HeapCell>(&self, ptr: CellPtr) -> Global<T> {
        let raw = ptr.to_raw_value().expect("live cell fits in 48-bit ptr");
        Global(self.insert_value(raw), PhantomData)
    }

    pub(crate) fn insert_value(&self, raw: RawValue) -> GlobalValue {
        let idx = self.0.1.borrow_mut().insert(raw);
        GlobalValue(Rc::clone(&self.0), idx)
    }

    pub(crate) fn visit_live_slots(&self, mut f: impl FnMut(&Cell<RawValue>)) {
        for slot in &self.0.1.borrow().slots {
            if slot.1 > 0 {
                f(&slot.0);
            }
        }
    }

    /// Returns the number of currently active global root slots (`count > 0`).
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.0.1.borrow().live_count
    }

    /// Returns the total number of allocated slab slots (active plus reusable free slots).
    #[must_use]
    pub fn slot_count(&self) -> usize {
        self.0.1.borrow().slots.len()
    }
}

impl fmt::Debug for GlobalTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GlobalTable(live={}, slots={})",
            self.live_count(),
            self.slot_count()
        )
    }
}

/// Persistent, reference-counted root handle to an arbitrary NaN-boxed value.
pub struct GlobalValue(Rc<GlobalTableInner>, u32);

impl GlobalValue {
    /// Reads the rooted value as [`Value<'g>`] bound to `no_gc`.
    ///
    /// # Panics
    /// Panics if `no_gc` comes from a different [`crate::Heap`].
    #[must_use]
    pub fn get<'g>(&self, no_gc: NoGc<'g>) -> Value<'g> {
        assert_eq!(self.0.0, no_gc.heap_id(), "Global wrong Heap");
        Value::from_raw_in_window(self.raw(), no_gc)
    }

    /// Returns the underlying [`RawValue`] currently stored in this global slot.
    #[must_use]
    pub fn raw(&self) -> RawValue {
        let s = self.0.1.borrow();
        debug_assert!(s.slots[self.1 as usize].1 > 0);
        s.slots[self.1 as usize].0.get()
    }

    /// Returns the current reference count of this handle's slab slot.
    #[must_use]
    pub fn ref_count(&self) -> u32 {
        self.0.1.borrow().slots[self.1 as usize].1
    }

    /// Returns the slab slot index backing this global value.
    #[must_use]
    pub const fn slot_index(&self) -> u32 {
        self.1
    }
}

/// Persistent, reference-counted root handle to a heap cell of type `T`.
pub struct Global<T: HeapCell>(GlobalValue, PhantomData<*const T>);

impl<T: HeapCell> Global<T> {
    /// Reads the rooted cell as [`Gc<'g, T>`] bound to `no_gc`.
    ///
    /// # Panics
    /// Panics if `no_gc` comes from a different [`crate::Heap`].
    #[must_use]
    pub fn get<'g>(&self, no_gc: NoGc<'g>) -> Gc<'g, T> {
        assert_eq!(self.0.0.0, no_gc.heap_id(), "Global wrong Heap");
        Gc::from_live(self.cell_ptr(), no_gc)
    }

    /// Returns the current [`CellPtr`] stored in this global root slot.
    ///
    /// # Panics
    /// Panics if the slot does not hold a valid object pointer.
    #[must_use]
    pub fn cell_ptr(&self) -> CellPtr {
        CellPtr::from_object_raw_value(self.0.raw()).expect("Global<T> holds object CellPtr")
    }

    /// Returns the current reference count of this handle's slab slot.
    #[must_use]
    pub fn ref_count(&self) -> u32 {
        self.0.ref_count()
    }

    /// Returns the slab slot index backing this global handle.
    #[must_use]
    pub const fn slot_index(&self) -> u32 {
        self.0.slot_index()
    }
}

macro_rules! impl_global_traits {
    ($v:ident, $g:ident) => {
        impl Clone for $v {
            fn clone(&self) -> Self {
                let mut slab = self.0.1.borrow_mut();
                let slot = &mut slab.slots[self.1 as usize];
                assert!(slot.1 > 0, "cannot clone a freed Global slot");
                slot.1 = slot.1.checked_add(1).expect("Global refcount overflow");
                Self(Rc::clone(&self.0), self.1)
            }
        }
        impl Drop for $v {
            fn drop(&mut self) {
                self.0.1.borrow_mut().dec_ref(self.1);
            }
        }
        impl PartialEq for $v {
            fn eq(&self, o: &Self) -> bool {
                self.0.0 == o.0.0 && self.raw() == o.raw()
            }
        }
        impl Eq for $v {}
        impl fmt::Debug for $v {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple("GlobalValue").field(&self.raw()).finish()
            }
        }
        impl<T: HeapCell> Clone for $g<T> {
            fn clone(&self) -> Self {
                Self(self.0.clone(), PhantomData)
            }
        }
        impl<T: HeapCell> PartialEq for $g<T> {
            fn eq(&self, o: &Self) -> bool {
                self.0 == o.0
            }
        }
        impl<T: HeapCell> Eq for $g<T> {}
        impl<T: HeapCell> fmt::Debug for $g<T> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple("Global").field(&self.cell_ptr()).finish()
            }
        }
    };
}
impl_global_traits!(GlobalValue, Global);
