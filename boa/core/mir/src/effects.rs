//! Side-effect and memory-alias summaries for MIR operations.

use bitflags::bitflags;
macro_rules! define_alias_kinds {
    ($($c:ident = $v:expr, $doc:literal;)*) => {
        bitflags! {
            /// Coarse memory regions that MIR instructions may read or write.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
            pub struct AliasKinds: u8 { $(#[doc = $doc] const $c = $v;)* }
        }
    };
}
define_alias_kinds! {
    FIXED_SLOT = 1 << 0, "Fixed in-object slots."; DYNAMIC_SLOT = 1 << 1, "Dynamic property slots.";
    ELEMENTS = 1 << 2, "Dense elements storage."; ARRAY_LENGTH = 1 << 3, "Array `length` field.";
    TYPED_DATA = 1 << 4, "`TypedArray` buffer."; CONTEXT_SLOT = 1 << 5, "Closure context slots.";
    GLOBAL = 1 << 6, "Global, validity, protector, shape."; ANY = 0b0111_1111, "All memory regions.";
}
/// Set of heap memory locations accessed by a MIR operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AliasSet {
    /// Coarse memory classes accessed.
    pub kinds: AliasKinds,
    /// Exact slot offset when narrowed to a single `FIXED_SLOT` or `CONTEXT_SLOT` (`None` = any).
    pub slot: Option<u32>,
}
impl AliasSet {
    /// Empty alias set representing no heap reads or writes.
    pub const NONE: Self = Self::new(AliasKinds::empty(), None);
    /// Universal alias set conflicting with every non-empty memory access.
    pub const ANY: Self = Self::new(AliasKinds::ANY, None);
    const fn new(kinds: AliasKinds, slot: Option<u32>) -> Self {
        Self { kinds, slot }
    }
    /// Creates an alias set covering `kinds` without per-slot narrowing.
    #[must_use]
    pub const fn from_kinds(kinds: AliasKinds) -> Self {
        Self::new(kinds, None)
    }
    /// Creates an alias set narrowed to a single in-object fixed slot `offset`.
    #[must_use]
    pub const fn fixed_slot(offset: u32) -> Self {
        Self::new(AliasKinds::FIXED_SLOT, Some(offset))
    }
    /// Creates an alias set narrowed to a single closure context slot `offset`.
    #[must_use]
    pub const fn context_slot(offset: u32) -> Self {
        Self::new(AliasKinds::CONTEXT_SLOT, Some(offset))
    }
    /// Returns `true` if no memory locations are included.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }
    /// Returns `true` if `self` and `other` may refer to overlapping memory locations.
    #[must_use]
    pub const fn intersects(&self, other: &Self) -> bool {
        let (a, b) = (self.kinds.bits(), other.kinds.bits());
        let sh = a & b;
        match (sh != 0, sh == a && sh == b, self.slot, other.slot) {
            (false, _, _, _) => false,
            (true, true, Some(x), Some(y)) => x == y,
            (true, true | false, _, _) => true,
        }
    }
    /// Computes the conservative union of two alias sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        let same = self.kinds.bits() == other.kinds.bits();
        let slot = match (same, self.slot, other.slot) {
            (true, Some(x), Some(y)) if x == y => Some(x),
            (true | false, _, _) => None,
        };
        Self::new(self.kinds.union(other.kinds), slot)
    }
}
/// Complete side-effect summary of a MIR instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Effects {
    /// Memory locations read by this instruction.
    pub reads: AliasSet,
    /// Memory locations written by this instruction.
    pub writes: AliasSet,
    /// Whether execution may trigger garbage collection (must lower to a safepoint).
    pub can_gc: bool,
    /// Whether execution may throw a JavaScript exception.
    pub can_throw: bool,
    /// Whether execution may deoptimize back to T0/T1.
    pub can_deopt: bool,
}
impl Effects {
    /// Pure computation with no memory accesses, GC, exceptions, or deopt exits.
    pub const PURE: Self = Self::mk(AliasSet::NONE, AliasSet::NONE, false, false, false);
    /// Guard or overflow check adding only a deoptimization exit.
    pub const DEOPT: Self = Self::mk(AliasSet::NONE, AliasSet::NONE, false, false, true);
    /// Arbitrary call effect: may read/write any memory, trigger GC, throw, or lazy-deopt.
    pub const CALL: Self = Self::mk(AliasSet::ANY, AliasSet::ANY, true, true, true);
    pub(crate) const fn mk(r: AliasSet, w: AliasSet, gc: bool, thr: bool, deopt: bool) -> Self {
        Self {
            reads: r,
            writes: w,
            can_gc: gc,
            can_throw: thr,
            can_deopt: deopt,
        }
    }
    /// Creates a pure read effect for `reads`.
    #[must_use]
    pub const fn read(reads: AliasSet) -> Self {
        Self::mk(reads, AliasSet::NONE, false, false, false)
    }
    /// Creates a pure write effect for `writes`.
    #[must_use]
    pub const fn write(writes: AliasSet) -> Self {
        Self::mk(AliasSet::NONE, writes, false, false, false)
    }
    /// Returns `true` if this instruction must carry `Inst::fs`.
    ///
    /// Pure GC-only allocations (`can_gc && !can_deopt && !can_throw`) root live tagged values
    /// exclusively through Cranelift `user_stack_maps` and never deoptimize or throw.
    #[must_use]
    pub const fn requires_frame_state(&self) -> bool {
        self.can_deopt || self.can_throw
    }
    /// Returns `true` if this instruction has no observable side effects or memory reads.
    #[must_use]
    pub const fn is_pure(&self) -> bool {
        self.reads.is_empty()
            && self.writes.is_empty()
            && !self.can_gc
            && !self.can_deopt
            && !self.can_throw
    }
}
