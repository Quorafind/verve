//! `CodeBlock`
//!
//! This module is for the `CodeBlock` which implements a function representation in the VM

use crate::{
    Context, JsBigInt, JsString, JsValue, SpannedSourceText,
    builtins::{
        OrdinaryObject,
        function::{OrdinaryFunction, ThisMode},
    },
    bytecompiler::PendingFunction,
    heap::{HeapBox, HeapOptCell, HeapRefCell, TracedValue},
    object::{JsObject, shape::WeakShape},
};
use bitflags::bitflags;
use boa_ast::scope::{BindingLocator, Scope};
use boa_heap::{
    CellPtr, Heap, Trace, WeakSlot, managed_payload_ref, mark_dirty_cell, weak_slot_ref,
};
use boa_interner::Interner;
use boa_jit_abi::ElementsKind;
use itertools::Itertools;
use std::{
    cell::{Cell, RefCell},
    fmt::Display,
    fmt::Write as _,
};
use thin_vec::ThinVec;

use super::{
    opcode::{Address, Bytecode, Instruction, InstructionIterator},
    sfi::{SharedFunctionInfo, function_kind_from_code_block, sfi_flags_from_code_block},
    source_info::{SourceInfo, SourceMap, SourcePath},
};

bitflags! {
    /// Flags for [`CodeBlock`].
    #[derive(Clone, Copy, Debug)]
    pub struct CodeBlockFlags: u16 {
        /// Is this function in strict mode.
        const STRICT = 0b0000_0001;

        /// Indicates if the function is an expression and has a binding identifier.
        const HAS_BINDING_IDENTIFIER = 0b0000_0010;

        /// The `[[IsClassConstructor]]` internal slot.
        const IS_CLASS_CONSTRUCTOR = 0b0000_0100;

        /// The `[[ClassFieldInitializerName]]` internal slot.
        const IN_CLASS_FIELD_INITIALIZER = 0b0000_1000;

        /// `[[ConstructorKind]]`
        const IS_DERIVED_CONSTRUCTOR = 0b0001_0000;

        const IS_ASYNC = 0b0010_0000;
        const IS_GENERATOR = 0b0100_0000;

        /// Arrow and method functions don't have `"prototype"` property.
        const HAS_PROTOTYPE_PROPERTY = 0b1000_0000;

        /// If the function requires a function scope.
        const HAS_FUNCTION_SCOPE = 0b1_0000_0000;

        /// Runtime-only: set whenever this `CodeBlock` executes; cleared during GC aging.
        const EXECUTED_RECENTLY = 1 << 9;

        /// Runtime-only: set after one idle GC cycle without execution; a second idle cycle
        /// allows bytecode flushing (for mmap code-cache functions) and feedback-vector eviction.
        const BYTECODE_AGE_OLD = 1 << 10;

        /// Trace instruction execution to `stdout`.
        #[cfg(feature = "trace")]
        const TRACEABLE = 0b1000_0000_0000_0000;
    }
}

impl CodeBlockFlags {
    /// Transient runtime aging bits excluded from persistent code-cache serialization.
    pub const TRANSIENT_RUNTIME: Self = Self::EXECUTED_RECENTLY.union(Self::BYTECODE_AGE_OLD);

    /// Check if the [`CodeBlock`] has a function scope.
    #[must_use]
    pub fn has_function_scope(self) -> bool {
        self.contains(Self::HAS_FUNCTION_SCOPE)
    }
}

// SAFETY: Nothing in CodeBlockFlags needs tracing, so this is safe.
impl Trace for CodeBlockFlags {
    #[inline]
    fn trace(&self, _visitor: &mut boa_heap::Visitor) {}
}

/// This represents a range in the code that handles exception throws.
///
/// When a throw happens, we search for handler in the [`CodeBlock`] using
/// the [`CodeBlock::find_handler()`] method.
///
/// If any exception happens and gets caught by this handler, the `pc` will be set to `end` of the
/// [`Handler`] and remove any environments or stack values that where pushed after the handler.
#[derive(Debug, Clone, Copy)]
pub struct Handler {
    pub start: Address,
    pub end: Address,
    pub environment_count: u32,
}

impl Handler {
    /// Get the handler address.
    pub const fn handler(&self) -> Address {
        self.end
    }

    /// Check if the provided `pc` is contained in the handler range.
    pub const fn contains(&self, pc: u32) -> bool {
        pc < self.end.as_u32() && pc >= self.start.as_u32()
    }
}
#[derive(Clone, Debug, Trace)]
pub enum Constant {
    /// Property field names and private names `[[description]]`s.
    String(JsString),
    Function(HeapBox<CodeBlock>),
    BigInt(#[boa_heap(ignore)] JsBigInt),

    /// Declarative or function scope.
    // Safety: Nothing in `Scope` needs tracing, so this is safe.
    Scope(#[boa_heap(ignore)] Scope),
}

/// Binding information about a global function.
#[derive(Copy, Clone, Debug, Trace)]
#[boa_heap(empty)]
pub struct GlobalFunctionBinding {
    /// The index of the global function's name in the constants array.
    pub name_index: u32,
    /// The index of the global function in the constants array
    pub function_index: u32,
}

/// Weak `(ShapeCell, proto)` cache shared by object/array literal sites across realms.
#[derive(Debug, Default)]
pub struct LiteralShapeCache(RefCell<Option<(WeakShape, WeakSlot)>>);

impl LiteralShapeCache {
    pub fn get(&self, proto: CellPtr) -> Option<CellPtr> {
        let g = self.0.borrow();
        let (s, p) = g.as_ref()?;
        (p.get() == Some(proto)).then(|| s.upgrade_cell()).flatten()
    }

    pub fn set(&self, shape: CellPtr, proto: CellPtr) {
        *self.0.borrow_mut() = Some((WeakShape::from_cell_ptr(shape), WeakSlot::new(Some(proto))));
    }
}

impl Clone for LiteralShapeCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Trace for LiteralShapeCache {
    fn trace(&self, visitor: &mut boa_heap::Visitor) {
        visitor.note_weak_container();
        if let Some((ref s, ref p)) = *self.0.borrow() {
            s.trace(visitor);
            visitor.visit_weak_slot(weak_slot_ref(p));
        }
    }
}

/// Pre-built shape site for a plain named object literal (`1 <= keys.len() <= 64`).
#[derive(Debug, Clone, Trace)]
pub struct ObjectLiteralSite {
    pub keys: Box<[JsString]>,
    pub cached_shape: LiteralShapeCache,
}

impl ObjectLiteralSite {
    pub fn new(keys: Box<[JsString]>) -> Self {
        Self {
            keys,
            cached_shape: LiteralShapeCache::default(),
        }
    }
}

/// Compile-time constant element stored inside an [`ArrayLiteralSite`].
#[derive(Debug, Clone)]
pub enum ArrayLiteralElement {
    Hole,
    Int32(i32),
    Float64(f64),
    Bool(bool),
    Null,
    Undefined,
    String(JsString),
}

impl ArrayLiteralElement {
    pub fn to_traced_value(&self) -> TracedValue {
        match self {
            Self::Hole => TracedValue::hole(),
            Self::Int32(i) => TracedValue::from_i32(*i),
            Self::Float64(f) => TracedValue::from_f64(*f),
            Self::Bool(b) => TracedValue::from_bool(*b),
            Self::Null => TracedValue::null(),
            Self::Undefined => TracedValue::undefined(),
            Self::String(s) => TracedValue::from_string(s.clone()),
        }
    }
}

/// Copy-on-write constant array literal template site (`1 <= elements.len() <= 1024`).
#[derive(Debug, Clone, Trace)]
pub struct ArrayLiteralSite {
    #[boa_heap(ignore)]
    pub elements: Box<[ArrayLiteralElement]>,
    #[boa_heap(ignore)]
    pub elements_kind: ElementsKind,
    pub elements_template: HeapOptCell,
    pub cached_shape: LiteralShapeCache,
}

impl ArrayLiteralSite {
    pub fn new(elements: Box<[ArrayLiteralElement]>) -> Self {
        let hole = elements
            .iter()
            .any(|e| matches!(e, ArrayLiteralElement::Hole));
        let any = elements.iter().any(|e| {
            !matches!(
                e,
                ArrayLiteralElement::Hole
                    | ArrayLiteralElement::Int32(_)
                    | ArrayLiteralElement::Float64(_)
            )
        });
        let float = !any
            && elements
                .iter()
                .any(|e| matches!(e, ArrayLiteralElement::Float64(_)));
        let elements_kind = match (any, float, hole) {
            (true, _, true) => ElementsKind::HoleyAny,
            (true, _, false) => ElementsKind::PackedAny,
            (false, true, true) => ElementsKind::HoleyNumber,
            (false, true, false) => ElementsKind::PackedNumber,
            (false, false, true) => ElementsKind::HoleyInt32,
            (false, false, false) => ElementsKind::PackedInt32,
        };
        Self {
            elements,
            elements_kind,
            elements_template: HeapOptCell::none(),
            cached_shape: LiteralShapeCache::default(),
        }
    }
}

/// Aggregated off-heap telemetry across live `CodeBlock` cells (`VERVE_MEM_DUMP=1`).
#[derive(Default)]
pub(crate) struct CodeBlockOffheapAcc {
    pub comp_with_stub: usize,
    pub comp_no_stub: usize,
    pub comp_async: usize,
    pub comp_jit: usize,
    pub lazy_cached: usize,
    pub lazy_ast: usize,
    pub bytecode_bytes: usize,
    pub table_bytes: usize,
    pub scope_refs: usize,
    pub sinfo_count: usize,
    pub smap_bytes: usize,
    pub src_count: usize,
    pub src_raw_u8: usize,
    pub src_raw_u16: usize,
    pub src_comp: usize,
    pub src_seek: usize,
    pub mod_count: usize,
    pub mod_owned_bytes: usize,
    pub mod_shared_bytes: usize,
    pub mod_cache_entries: usize,
}

/// The internal representation of a JavaScript function.
///
/// A `CodeBlock` is generated for each function compiled by the
/// [`ByteCompiler`](crate::bytecompiler::ByteCompiler). It stores the bytecode and the other
/// attributes of the function.
#[derive(Clone, Debug, Trace)]
pub struct CodeBlock {
    #[boa_heap(ignore)]
    pub flags: Cell<CodeBlockFlags>,

    /// The number of arguments expected.
    pub length: u32,

    pub parameter_length: u32,

    pub register_count: u32,

    /// `[[ThisMode]]`
    pub this_mode: ThisMode,

    /// Used for constructing a `MappedArguments` object.
    #[boa_heap(ignore)]
    pub mapped_arguments_binding_indices: ThinVec<Option<u32>>,

    /// Bytecode
    #[boa_heap(ignore)]
    pub bytecode: Bytecode,

    pub constants: ThinVec<Constant>,

    /// Locators for all bindings in the codeblock.
    #[boa_heap(ignore)]
    pub bindings: Box<[BindingLocator]>,

    /// Exception [`Handler`]s.
    #[boa_heap(ignore)]
    pub handlers: ThinVec<Handler>,

    /// Property names referenced by inline-cache sites.
    pub ic: Box<[JsString]>,

    /// Static estimate of own properties assigned on `this` (or public class fields) for slack tracking.
    pub expected_properties: u16,

    /// Pre-built object literal sites referenced by `Opcode::StoreObjectLiteral`.
    pub object_literals: Box<[ObjectLiteralSite]>,

    /// Copy-on-write constant array literal sites referenced by `Opcode::StoreArrayLiteral`.
    pub array_literals: Box<[ArrayLiteralSite]>,

    /// Bytecode to source code mapping.
    pub source_info: SourceInfo,

    pub global_lexs: Box<[u32]>,
    pub global_fns: Box<[GlobalFunctionBinding]>,
    pub global_vars: Box<[u32]>,

    // Used for identifying anonymous functions in compiled output and call frames.
    pub debug_id: u64,

    #[cfg(feature = "trace")]
    #[boa_heap(ignore)]
    pub traced: Cell<bool>,

    /// For a function whose body is compiled when it is first called: what that needs, then
    /// the compiled code. Such a code block has no bytecode of its own and never runs; its
    /// function objects run the compiled one. `None` for code compiled at once.
    pub lazy: Option<Box<LazyCode>>,

    /// Lazily allocated [`SharedFunctionInfo`] cell shared by all closures of this `CodeBlock`.
    pub sfi: HeapOptCell,

    /// Back-reference to the lightweight mmap code-cache stub that decoded this `CodeBlock`,
    /// enabling V8-style bytecode flushing when this function stays idle across GC cycles.
    pub(crate) cached_stub: HeapOptCell,

    /// Feedback slot kinds registered by the bytecode compiler (JIT v2 J5-1).
    #[boa_heap(ignore)]
    pub feedback_metadata: super::feedback::FeedbackMetadata,

    /// Loop header PCs permanently rejected by T2 OSR (`0` = empty slot) so an unsupported
    /// setup loop never blocks OSR compilation of subsequent hot loops in the same function.
    #[boa_heap(ignore)]
    #[cfg_attr(not(feature = "jit"), allow(dead_code))]
    pub osr_rejected_pcs: Cell<[u32; 4]>,
}

/// The body of a function that is compiled when the function is first called (see
/// `FunctionCompiler::lazy`), or read back from a code cache then: pending until then, the
/// code after.
#[derive(Debug, Clone, Trace)]
pub struct LazyCode {
    // Safety: nothing pending needs tracing: a syntax tree, scopes, strings and bytes hold no
    // `Gc`.
    #[boa_heap(ignore)]
    pending: RefCell<Option<Pending>>,
    compiled: HeapRefCell<Option<HeapBox<CodeBlock>>>,
}

/// Where a pending function's code comes from.
#[derive(Debug, Clone)]
enum Pending {
    /// Compiled from its syntax tree.
    Ast(Box<PendingFunction>),
    /// Oxc 直编器保存的延迟函数描述符。
    #[cfg(feature = "oxc-direct")]
    Direct(Box<crate::bytecompiler::direct::Deferred>),
    /// Read back from the `n`th code block of a module read from a code cache.
    Cached(std::rc::Rc<crate::code_cache::CachedModule>, usize),
}

impl LazyCode {
    #[cfg(feature = "oxc-direct")]
    pub(crate) fn direct(function: crate::bytecompiler::direct::Deferred) -> Self {
        Self {
            pending: RefCell::new(Some(Pending::Direct(Box::new(function)))),
            compiled: HeapRefCell::new(None),
        }
    }

    pub fn new(pending: PendingFunction) -> Self {
        Self {
            pending: RefCell::new(Some(Pending::Ast(Box::new(pending)))),
            compiled: HeapRefCell::new(None),
        }
    }

    /// A function whose code block is the `index`th of `module`, made when it is first called.
    pub fn cached(module: std::rc::Rc<crate::code_cache::CachedModule>, index: usize) -> Self {
        Self {
            pending: RefCell::new(Some(Pending::Cached(module, index))),
            compiled: HeapRefCell::new(None),
        }
    }

    /// The compiled code, if the function has been compiled.
    pub fn get(&self) -> Option<HeapBox<CodeBlock>> {
        self.compiled.borrow().clone()
    }

    /// The compiled code, compiling it first if it is not yet. `eager` compiles the functions
    /// nested in it at once too. An error if it is not compiled and cannot be: a function
    /// parsed with another interner (called from another context) or, if a code cache let
    /// through what it should not have, a code block that cannot be read back.
    fn compile(
        &self,
        stub: &HeapBox<CodeBlock>,
        eager: bool,
        interner: &mut Interner,
        heap: &mut Heap,
    ) -> Result<HeapBox<CodeBlock>, &'static str> {
        if let Some(code) = self.get() {
            return Ok(code);
        }
        // Compiling runs no JavaScript, so nothing can ask for this code while it compiles.
        let (code, is_cached) = {
            let mut pending = self.pending.borrow_mut();
            match pending.as_ref() {
                #[cfg(feature = "oxc-direct")]
                Some(Pending::Direct(function)) => {
                    if !function.parsed_with(interner) {
                        return Err("Oxc lazy function belongs to a different interner");
                    }
                    // 补解析可能失败。保留原始描述符直到成功，避免重试时误报正在编译。
                    // 分配字节码期间释放借用，允许 GC 检查该桩的缓存状态。
                    let function = function.as_ref().clone();
                    drop(pending);
                    let code = function.compile(&stub.source_info, eager, interner, heap)?;
                    *self.pending.borrow_mut() = None;
                    (code, false)
                }
                Some(Pending::Ast(function)) => {
                    if !function.parsed_with(interner) {
                        return Err(
                            "a lazily compiled function cannot be first called from another \
                            context; turn lazy compilation off in the context that declares it",
                        );
                    }
                    let Some(Pending::Ast(function)) = pending.take() else {
                        return Err("a function's code is being made already");
                    };
                    drop(pending);
                    (function.compile(eager, interner, heap), false)
                }
                Some(Pending::Cached(module, index)) => {
                    let module = std::rc::Rc::clone(module);
                    let index = *index;
                    // Retain `Pending::Cached` so idle GC bytecode flushing can discard the
                    // decoded `CodeBlock` and transparently re-materialize it from the read-only
                    // mmap pack if called again later.
                    drop(pending);
                    (HeapBox::new_in(module.code(index, heap)?, heap), true)
                }
                None => return Err("a function's code is being made already"),
            }
        };
        debug_assert!(
            stub.agrees_with(&code),
            "a lazily compiled function must be what its stub said it would be"
        );
        if is_cached {
            code.cached_stub.set(stub.cell_ptr());
            code.mark_dirty();
        }
        *self.compiled.borrow_mut() = Some(code.clone());
        stub.mark_dirty();
        if let Some(sfi_cell) = stub.sfi.get() {
            let live_sfi = SharedFunctionInfo::update_compiled(sfi_cell, &code, heap);
            code.sfi.set(live_sfi);
            code.mark_dirty();
        }
        Ok(code)
    }

    /// Clears the decoded `CodeBlock` cache on a mmap-backed lazy stub so GC can reclaim it.
    pub(crate) fn flush_cached(&self) -> bool {
        if !matches!(&*self.pending.borrow(), Some(Pending::Cached(..))) {
            return false;
        }
        self.compiled.borrow_mut().take().is_some()
    }

    /// Returns `true` when this lazy stub is backed by a mmap `CachedModule`.
    pub(crate) fn is_cached(&self) -> bool {
        matches!(&*self.pending.borrow(), Some(Pending::Cached(..)))
    }

    /// Returns the backing `CachedModule` telemetry `(ptr, owned_bytes, shared_bytes, cache_entries)`.
    pub(crate) fn cached_module_memory(&self) -> Option<(usize, usize, usize, usize)> {
        if let Some(Pending::Cached(module, _)) = &*self.pending.borrow() {
            Some(module.memory_info())
        } else {
            None
        }
    }

    /// Releases transient `OnceCell`-style decoded string/scope caches on the backing
    /// [`CachedModule`], deduplicated per GC epoch.
    pub(crate) fn trim_cached_module(&self, epoch: u64) {
        if let Some(Pending::Cached(module, _)) = &*self.pending.borrow() {
            module.trim_caches(epoch);
        }
    }
}

/// ---- `CodeBlock` public API ----
impl CodeBlock {
    /// Creates a new `CodeBlock`.
    #[must_use]
    pub fn new(name: JsString, length: u32, strict: bool) -> Self {
        let source_info = SourceInfo::new(
            SourceMap::empty(SourcePath::None),
            name,
            SpannedSourceText::new_empty(),
        );
        Self::with_source_info(source_info, length, strict)
    }

    /// 延迟函数桩已知源码区间，直接装入最终信息，避免再分配空的源码记录。
    pub(crate) fn with_source_info(source_info: SourceInfo, length: u32, strict: bool) -> Self {
        let mut flags = CodeBlockFlags::empty();
        flags.set(CodeBlockFlags::STRICT, strict);
        Self {
            bytecode: Bytecode::default(),
            constants: ThinVec::default(),
            bindings: Box::default(),
            flags: Cell::new(flags),
            length,
            register_count: 0,
            this_mode: ThisMode::Global,
            mapped_arguments_binding_indices: ThinVec::new(),
            parameter_length: 0,
            handlers: ThinVec::default(),
            ic: Box::default(),
            expected_properties: 0,
            object_literals: Box::default(),
            array_literals: Box::default(),
            source_info,
            global_lexs: Box::default(),
            global_fns: Box::default(),
            global_vars: Box::default(),
            debug_id: CodeBlock::get_next_codeblock_id(),
            #[cfg(feature = "trace")]
            traced: Cell::new(false),
            lazy: None,
            sfi: HeapOptCell::none(),
            cached_stub: HeapOptCell::none(),
            feedback_metadata: super::feedback::FeedbackMetadata::default(),
            osr_rejected_pcs: Cell::new([0; 4]),
        }
    }

    /// Returns `true` if `loop_pc` was already permanently rejected by T2 OSR.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub fn is_osr_rejected(&self, loop_pc: u32) -> bool {
        loop_pc != 0 && self.osr_rejected_pcs.get().contains(&loop_pc)
    }

    /// Returns `true` if any loop in this `CodeBlock` was rejected by T2 OSR, signaling that
    /// whole-function T2 compilation should not wait behind another loop's installed OSR entry.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub fn has_osr_rejected(&self) -> bool {
        self.osr_rejected_pcs.get().iter().any(|&pc| pc != 0)
    }

    /// Records `loop_pc` as permanently rejected by T2 OSR; returns `true` when all slots are
    /// full and the caller should fall back to setting function-wide `OSR_FAILED`.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn record_osr_rejected(&self, loop_pc: u32) -> bool {
        if loop_pc == 0 {
            return true;
        }
        let mut pcs = self.osr_rejected_pcs.get();
        for slot in &mut pcs {
            if *slot == loop_pc {
                return false;
            }
            if *slot == 0 {
                *slot = loop_pc;
                self.osr_rejected_pcs.set(pcs);
                return false;
            }
        }
        true
    }

    /// Returns this `CodeBlock`'s cached [`SharedFunctionInfo`] cell, allocating and attaching
    /// one lazily on first use so every closure of this function literal shares the same SFI.
    #[must_use]
    pub fn shared_function_info(&self, owner_cell: CellPtr, heap: &mut Heap) -> CellPtr {
        if let Some(sfi) = self.sfi.get() {
            return sfi;
        }
        let length = u16::try_from(self.length).unwrap_or(u16::MAX);
        let formal_count = u16::try_from(self.parameter_length).unwrap_or(u16::MAX);
        let expected_properties = self.expected_properties;
        let kind = function_kind_from_code_block(self);
        let flags = sfi_flags_from_code_block(self);
        let owner_root = crate::object::shape::v2::TempRoot::new(owner_cell);
        let sfi_cell = SharedFunctionInfo::alloc_in(
            owner_root.cell_ptr(),
            length,
            formal_count,
            expected_properties,
            kind,
            flags,
            heap,
        );
        let sfi_root = crate::object::shape::v2::TempRoot::new(sfi_cell);
        if !self.is_lazy() {
            let meta_cell = self.feedback_metadata.alloc_cell_in(heap);
            SharedFunctionInfo::set_feedback_metadata(sfi_root.cell_ptr(), meta_cell);
        }
        let live_sfi = sfi_root.cell_ptr();
        let live_owner = owner_root.cell_ptr();
        // SAFETY: `live_owner` is the rooted `ManagedCell<CodeBlock>` for `self`.
        unsafe { managed_payload_ref::<Self>(live_owner) }
            .sfi
            .set(live_sfi);
        mark_dirty_cell(live_owner);
        live_sfi
    }

    /// Resolves or lazily allocates the [`SharedFunctionInfo`] for a `ManagedCell<CodeBlock>`.
    #[must_use]
    pub fn shared_function_info_for_cell(owner_cell: CellPtr, heap: &mut Heap) -> CellPtr {
        // SAFETY: Caller guarantees `owner_cell` is a live `ManagedCell<CodeBlock>`.
        let code = unsafe { managed_payload_ref::<Self>(owner_cell) };
        code.shared_function_info(owner_cell, heap)
    }

    /// Marks this [`CodeBlock`] as executed in the current GC epoch (zero-write fast path when
    /// already marked recent).
    #[inline]
    pub fn mark_executed(&self) {
        let flags = self.flags.get();
        if !flags.contains(CodeBlockFlags::EXECUTED_RECENTLY)
            || flags.contains(CodeBlockFlags::BYTECODE_AGE_OLD)
        {
            self.flags.set(
                flags.difference(CodeBlockFlags::BYTECODE_AGE_OLD)
                    | CodeBlockFlags::EXECUTED_RECENTLY,
            );
        }
    }

    /// Advances two-epoch bytecode aging on a live `ManagedCell<CodeBlock>`.
    ///
    /// Returns `Some(stub_cell)` when an idle synchronous function backed by a read-only mmap
    /// code-cache stub has gone unexecuted for two GC cycles without active JIT code (or
    /// immediately when `force` is `true`, e.g. on background tab hibernation), after clearing
    /// the stub's cached `compiled` pointer.
    pub(crate) fn age_for_flush_cell(owner_cell: CellPtr, force: bool) -> Option<CellPtr> {
        // SAFETY: Caller guarantees `owner_cell` is a live `ManagedCell<CodeBlock>`.
        let code = unsafe { managed_payload_ref::<Self>(owner_cell) };
        if code.is_lazy() || code.is_async() || code.is_generator() {
            return None;
        }
        #[cfg(feature = "jit")]
        if !force && let Some(sfi_cell) = code.sfi.get() {
            let sfi = SharedFunctionInfo::from_cell(sfi_cell);
            if sfi.baseline_code_cell().is_some()
                || matches!(
                    sfi.tier(),
                    boa_jit_abi::TierState::Baseline | boa_jit_abi::TierState::Optimized
                )
            {
                code.mark_executed();
                return None;
            }
        }
        let flags = code.flags.get();
        if !force && flags.contains(CodeBlockFlags::EXECUTED_RECENTLY) {
            code.flags.set(
                flags.difference(CodeBlockFlags::EXECUTED_RECENTLY)
                    | CodeBlockFlags::BYTECODE_AGE_OLD,
            );
            return None;
        }
        if force || flags.contains(CodeBlockFlags::BYTECODE_AGE_OLD) {
            let stub_cell = code.cached_stub.get()?;
            // SAFETY: Caller ran a full GC immediately prior, so `stub_cell` is a live, relocated
            // `ManagedCell<CodeBlock>` traced via `cached_stub`.
            let stub = unsafe { managed_payload_ref::<Self>(stub_cell) };
            if let Some(lazy) = &stub.lazy
                && lazy.is_cached()
            {
                let matches_stub = lazy
                    .get()
                    .is_none_or(|compiled| compiled.cell_ptr() == owner_cell);
                if matches_stub {
                    if lazy.flush_cached() {
                        mark_dirty_cell(stub_cell);
                    }
                    if let Some(sfi_cell) = stub.sfi.get() {
                        SharedFunctionInfo::reset_to_lazy_stub(sfi_cell, stub_cell);
                    }
                    if let Some(sfi_cell) = code.sfi.get() {
                        SharedFunctionInfo::reset_to_lazy_stub(sfi_cell, stub_cell);
                    }
                }
                return Some(stub_cell);
            }
            return None;
        }
        code.flags.set(flags | CodeBlockFlags::BYTECODE_AGE_OLD);
        None
    }

    /// Returns `true` when `owner_cell` is a cold non-lazy `CodeBlock` that has remained
    /// unexecuted across two GC aging cycles (eligible for cold `FeedbackVector` eviction).
    pub(crate) fn is_cold_for_feedback_cell(owner_cell: CellPtr) -> bool {
        // SAFETY: Caller guarantees `owner_cell` is a live `ManagedCell<CodeBlock>`.
        let code = unsafe { managed_payload_ref::<Self>(owner_cell) };
        if code.is_lazy() {
            return false;
        }
        let flags = code.flags.get();
        !flags.contains(CodeBlockFlags::EXECUTED_RECENTLY)
            && flags.contains(CodeBlockFlags::BYTECODE_AGE_OLD)
    }

    /// Releases transient decoded string/scope caches held by any `CachedModule` referenced by
    /// this live `CodeBlock` stub (deduplicated per GC epoch).
    pub(crate) fn trim_cached_module_for_cell(owner_cell: CellPtr, epoch: u64) {
        // SAFETY: Caller guarantees `owner_cell` is a live `ManagedCell<CodeBlock>`.
        let code = unsafe { managed_payload_ref::<Self>(owner_cell) };
        if let Some(lazy) = &code.lazy {
            lazy.trim_cached_module(epoch);
        }
    }

    /// Estimates the direct off-heap memory owned by a live `ManagedCell<CodeBlock>` (bytecode,
    /// constants, bindings, handlers, inline-cache names, literals, feedback metadata, and lazy
    /// box) and reports whether it is a compiled block or a lazy stub.
    pub(crate) fn offheap_summary_for_cell(owner_cell: CellPtr) -> (bool, usize) {
        // SAFETY: Caller guarantees `owner_cell` is a live `ManagedCell<CodeBlock>`.
        let code = unsafe { managed_payload_ref::<Self>(owner_cell) };
        let bytes = code.bytecode.bytes.len()
            + code.constants.len() * size_of::<Constant>()
            + code.bindings.len() * size_of::<BindingLocator>()
            + code.handlers.len() * size_of::<Handler>()
            + code.ic.len() * size_of::<JsString>()
            + code.object_literals.len() * size_of::<ObjectLiteralSite>()
            + code.array_literals.len() * size_of::<ArrayLiteralSite>()
            + code.global_lexs.len() * 4
            + code.global_fns.len() * size_of::<GlobalFunctionBinding>()
            + code.global_vars.len() * 4
            + code.mapped_arguments_binding_indices.len() * size_of::<Option<u32>>()
            + code.feedback_metadata.len()
            + usize::from(code.lazy.is_some()) * size_of::<LazyCode>();
        (!code.is_lazy(), bytes)
    }

    /// Detailed off-heap breakdown for one live `ManagedCell<CodeBlock>` cell (diagnostic only).
    pub(crate) fn inspect_offheap_for_cell(
        owner_cell: CellPtr,
        seen_src: &mut rustc_hash::FxHashSet<usize>,
        seen_mod: &mut rustc_hash::FxHashSet<usize>,
        seen_sinfo: &mut rustc_hash::FxHashSet<usize>,
        acc: &mut CodeBlockOffheapAcc,
    ) {
        // SAFETY: Caller guarantees `owner_cell` is a live `ManagedCell<CodeBlock>`.
        let code = unsafe { managed_payload_ref::<Self>(owner_cell) };
        if let Some(lazy) = &code.lazy {
            if let Some((ptr, owned, shared, entries)) = lazy.cached_module_memory() {
                acc.lazy_cached += 1;
                if seen_mod.insert(ptr) {
                    acc.mod_count += 1;
                    acc.mod_owned_bytes += owned;
                    acc.mod_shared_bytes += shared;
                    acc.mod_cache_entries += entries;
                }
            } else {
                acc.lazy_ast += 1;
            }
        } else {
            if code.is_async() || code.is_generator() {
                acc.comp_async += 1;
            } else if code.cached_stub.get().is_some() {
                acc.comp_with_stub += 1;
            } else {
                acc.comp_no_stub += 1;
            }
            // Note: do not dereference `code.sfi` here because telemetry may run between GCs
            // when uncollected cells exist in `alloc_bitmap`.
            if code.sfi.get().is_some() {
                acc.comp_jit += 1;
            }
            acc.bytecode_bytes += code.bytecode.bytes.len();
            acc.table_bytes += code.constants.len() * size_of::<Constant>()
                + code.bindings.len() * size_of::<BindingLocator>()
                + code.handlers.len() * size_of::<Handler>()
                + code.ic.len() * size_of::<JsString>()
                + code.object_literals.len() * size_of::<ObjectLiteralSite>()
                + code.array_literals.len() * size_of::<ArrayLiteralSite>()
                + code.global_lexs.len() * 4
                + code.global_fns.len() * size_of::<GlobalFunctionBinding>()
                + code.global_vars.len() * 4
                + code.mapped_arguments_binding_indices.len() * size_of::<Option<u32>>()
                + code.feedback_metadata.len();
            for c in &code.constants {
                if matches!(c, Constant::Scope(_)) {
                    acc.scope_refs += 1;
                }
            }
        }
        let sinfo_addr = code.source_info.address();
        if seen_sinfo.insert(sinfo_addr) {
            acc.sinfo_count += 1;
            acc.smap_bytes += code.source_info.map().encoded_bytes().len() + 96;
        }
        if let Some((ptr, u8_raw, u16_raw, comp, seek)) =
            code.source_info.text_spanned().source_memory_info()
            && seen_src.insert(ptr)
        {
            acc.src_count += 1;
            acc.src_raw_u8 += u8_raw;
            acc.src_raw_u16 += u16_raw;
            acc.src_comp += comp;
            acc.src_seek += seek;
        }
    }

    /// Compresses the backing UTF-8 source buffer of a live `ManagedCell<CodeBlock>` when large
    /// and idle.
    pub(crate) fn compress_source_if_idle_for_cell(
        owner_cell: CellPtr,
        gc_epoch: u64,
        force: bool,
    ) {
        // SAFETY: Caller guarantees `owner_cell` is a live `ManagedCell<CodeBlock>`.
        let code = unsafe { managed_payload_ref::<Self>(owner_cell) };
        code.source_info()
            .text_spanned()
            .compress_if_idle(gc_epoch, force);
    }

    /// Whether this is the code block of a function whose body is compiled when it is first
    /// called (whether or not it has been).
    #[inline]
    pub fn is_lazy(&self) -> bool {
        self.lazy.is_some()
    }

    /// The code that runs for this function: this code block, or the body compiled from it,
    /// compiling it now if it has not been. An error, saying why, if it must be compiled and
    /// cannot be: see `LazyCode::compile`.
    pub fn compiled(
        code: &HeapBox<Self>,
        interner: &mut Interner,
        heap: &mut Heap,
    ) -> Result<HeapBox<Self>, &'static str> {
        match &code.lazy {
            None => Ok(code.clone()),
            Some(lazy) => lazy.compile(code, false, interner, heap),
        }
    }

    /// Like [`CodeBlock::compiled`], with the functions nested in the body compiled at once
    /// too; for code being compiled with the interner it was parsed with, so it always can be.
    pub fn compiled_eagerly(
        code: &HeapBox<Self>,
        interner: &mut Interner,
        heap: &mut Heap,
    ) -> HeapBox<Self> {
        match &code.lazy {
            None => code.clone(),
            Some(lazy) => lazy
                .compile(code, true, interner, heap)
                .expect("nested functions are compiled with their own interner"),
        }
    }

    /// The code that runs for this function without compiling anything: this code block, the
    /// body compiled from it, or the code block read back from a code cache for it, which is
    /// made now if it is not yet. `None` for a function still to compile from syntax or source.
    pub fn read_back(code: &HeapBox<Self>, heap: &mut Heap) -> Option<HeapBox<Self>> {
        let Some(lazy) = &code.lazy else {
            return Some(code.clone());
        };
        if let Some(compiled) = lazy.get() {
            return Some(compiled);
        }
        if !matches!(&*lazy.pending.borrow(), Some(Pending::Cached(..))) {
            return None;
        }
        // Reading back needs no interner: a cached code block holds its strings itself.
        lazy.compile(code, false, &mut Interner::default(), heap)
            .ok()
    }

    /// This code block, or the body compiled from it if it has been compiled: never compiles.
    pub fn resolved(code: &HeapBox<Self>) -> HeapBox<Self> {
        code.lazy
            .as_ref()
            .and_then(|lazy| lazy.get())
            .unwrap_or_else(|| code.clone())
    }

    /// Whether `code`, compiled from this stub, has everything the stub told of it before it
    /// was compiled: what function objects are made with and what is read of them.
    fn agrees_with(&self, code: &Self) -> bool {
        let told = CodeBlockFlags::STRICT
            | CodeBlockFlags::IS_ASYNC
            | CodeBlockFlags::IS_GENERATOR
            | CodeBlockFlags::HAS_PROTOTYPE_PROPERTY
            | CodeBlockFlags::IS_CLASS_CONSTRUCTOR
            | CodeBlockFlags::IS_DERIVED_CONSTRUCTOR
            | CodeBlockFlags::IN_CLASS_FIELD_INITIALIZER;
        self.flags.get().intersection(told).bits() == code.flags.get().intersection(told).bits()
            && self.length == code.length
            && self.parameter_length == code.parameter_length
            && self.this_mode == code.this_mode
            && (self.expected_properties == code.expected_properties
                || self.expected_properties == 0)
            && self.name() == code.name()
            && code.lazy.is_none()
    }

    /// Retrieves the name associated with this code block.
    #[must_use]
    pub fn name(&self) -> &JsString {
        self.source_info.function_name()
    }

    /// Retrieves the path of this code block.
    #[must_use]
    pub fn path(&self) -> &SourcePath {
        self.source_info.map().path()
    }

    /// Check if the function is traced.
    #[cfg(feature = "trace")]
    pub fn traceable(&self) -> bool {
        self.flags.get().contains(CodeBlockFlags::TRACEABLE)
    }
    /// Enable or disable instruction tracing to `stdout`.
    #[cfg(feature = "trace")]
    #[inline]
    pub fn set_traceable(&self, value: bool) {
        let mut flags = self.flags.get();
        flags.set(CodeBlockFlags::TRACEABLE, value);
        self.flags.set(flags);
    }

    /// Check if the function is a class constructor.
    pub fn is_class_constructor(&self) -> bool {
        self.flags
            .get()
            .contains(CodeBlockFlags::IS_CLASS_CONSTRUCTOR)
    }

    /// Check if the function is in strict mode.
    pub fn strict(&self) -> bool {
        self.flags.get().contains(CodeBlockFlags::STRICT)
    }

    /// Indicates if the function is an expression and has a binding identifier.
    pub fn has_binding_identifier(&self) -> bool {
        self.flags
            .get()
            .contains(CodeBlockFlags::HAS_BINDING_IDENTIFIER)
    }

    /// Does this function have the `[[ClassFieldInitializerName]]` internal slot set to non-empty value.
    pub fn in_class_field_initializer(&self) -> bool {
        self.flags
            .get()
            .contains(CodeBlockFlags::IN_CLASS_FIELD_INITIALIZER)
    }

    /// Returns true if this function is a derived constructor.
    pub fn is_derived_constructor(&self) -> bool {
        self.flags
            .get()
            .contains(CodeBlockFlags::IS_DERIVED_CONSTRUCTOR)
    }

    /// Returns true if this function an async function.
    pub fn is_async(&self) -> bool {
        self.flags.get().contains(CodeBlockFlags::IS_ASYNC)
    }

    /// Returns true if this function an generator function.
    pub fn is_generator(&self) -> bool {
        self.flags.get().contains(CodeBlockFlags::IS_GENERATOR)
    }

    /// Returns true if this function a async generator function.
    pub fn is_async_generator(&self) -> bool {
        self.flags
            .get()
            .contains(CodeBlockFlags::IS_ASYNC | CodeBlockFlags::IS_GENERATOR)
    }

    /// Returns true if this function an async function.
    pub fn is_ordinary(&self) -> bool {
        !self.is_async() && !self.is_generator()
    }

    /// Returns true if this function has the `"prototype"` property when function object is created.
    pub fn has_prototype_property(&self) -> bool {
        self.flags
            .get()
            .contains(CodeBlockFlags::HAS_PROTOTYPE_PROPERTY)
    }

    /// Returns true if this function requires a function scope.
    pub fn has_function_scope(&self) -> bool {
        self.flags.get().has_function_scope()
    }

    /// Find exception [`Handler`] in the code block given the current program counter (`pc`).
    #[inline]
    pub fn find_handler(&self, pc: u32) -> Option<(usize, &Handler)> {
        self.handlers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, handler)| handler.contains(pc))
    }

    /// Get the [`JsString`] constant from the [`CodeBlock`].
    ///
    /// # Panics
    ///
    /// If the type of the [`Constant`] is not [`Constant::String`].
    /// Or `index` is greater or equal to length of `constants`.
    pub fn constant_string(&self, index: usize) -> JsString {
        if let Some(Constant::String(value)) = self.constants.get(index) {
            return value.clone();
        }

        panic!("expected string constant at index {index}")
    }

    /// Get the function ([`HeapBox<CodeBlock>`]) constant from the [`CodeBlock`].
    ///
    /// # Panics
    ///
    /// If the type of the [`Constant`] is not [`Constant::Function`].
    /// Or `index` is greater or equal to length of `constants`.
    pub fn constant_function(&self, index: usize) -> HeapBox<Self> {
        if let Some(Constant::Function(value)) = self.constants.get(index) {
            return value.clone();
        }

        panic!("expected function constant at index {index}")
    }

    /// Get the [`Scope`] constant from the [`CodeBlock`].
    ///
    /// # Panics
    ///
    /// If the type of the [`Constant`] is not [`Constant::Scope`].
    /// Or `index` is greater or equal to length of `constants`.
    pub fn constant_scope(&self, index: usize) -> Scope {
        if let Some(Constant::Scope(value)) = self.constants.get(index) {
            return value.clone();
        }

        panic!("expected scope constant at index {index}")
    }

    pub fn source_info(&self) -> &SourceInfo {
        &self.source_info
    }

    pub fn get_next_codeblock_id() -> u64 {
        thread_local! {
            static CODEBLOCK_ID_COUNTER: Cell<u64> = const { Cell::new(0) };
        }

        CODEBLOCK_ID_COUNTER.with(|c| {
            let id = c.get();
            c.set(id + 1);
            id
        })
    }
}

/// ---- `CodeBlock` private API ----
impl CodeBlock {
    /// Get the operands after the `Opcode` pointed to by `pc` as a `String`.
    /// Modifies the `pc` to point to the next instruction.
    ///
    /// Returns an empty `String` if no operands are present.
    pub fn instruction_operands(&self, instruction: &Instruction) -> String {
        match instruction {
            Instruction::SetRegisterFromAccumulator { dst }
            | Instruction::PopIntoRegister { dst }
            | Instruction::StoreZero { dst }
            | Instruction::StoreOne { dst }
            | Instruction::StoreNan { dst }
            | Instruction::StorePositiveInfinity { dst }
            | Instruction::StoreNegativeInfinity { dst }
            | Instruction::StoreNull { dst }
            | Instruction::StoreTrue { dst }
            | Instruction::StoreFalse { dst }
            | Instruction::StoreUndefined { dst }
            | Instruction::Exception { dst }
            | Instruction::This { dst }
            | Instruction::NewTarget { dst }
            | Instruction::ImportMeta { dst }
            | Instruction::CreateMappedArgumentsObject { dst }
            | Instruction::CreateUnmappedArgumentsObject { dst }
            | Instruction::RestParameterInit { dst }
            | Instruction::StoreNewArray { dst } => format!("dst:{dst}"),
            Instruction::Add {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::Sub {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::Div {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::Mul {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::Mod {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::Pow {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::ShiftRight {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::ShiftLeft {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::UnsignedShiftRight {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::BitOr {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::BitAnd {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::BitXor {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::Eq {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::StrictEq {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::NotEq {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::StrictNotEq {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::GreaterThan {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::GreaterThanOrEq {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::LessThan {
                lhs,
                rhs,
                dst,
                slot,
            }
            | Instruction::LessThanOrEq {
                lhs,
                rhs,
                dst,
                slot,
            } => {
                format!("lhs:{lhs}, rhs:{rhs}, dst:{dst}, fb:{slot}")
            }
            Instruction::In { lhs, rhs, dst } | Instruction::InstanceOf { lhs, rhs, dst } => {
                format!("lhs:{lhs}, rhs:{rhs}, dst:{dst}")
            }
            Instruction::InPrivate { dst, index, rhs } => {
                format!("rhs:{rhs}, index:{index}, dst:{dst}")
            }
            Instruction::Inc { src, dst }
            | Instruction::Dec { src, dst }
            | Instruction::Move { src, dst }
            | Instruction::ToPropertyKey { src, dst } => {
                format!("src:{src}, dst:{dst}")
            }
            Instruction::SetFunctionName {
                function,
                name,
                prefix,
            } => {
                format!(
                    "function:{function}, name:{name}, prefix:{}",
                    match u32::from(*prefix) {
                        0 => "prefix:",
                        1 => "prefix: get",
                        2 => "prefix: set",
                        _ => unreachable!(),
                    }
                )
            }
            Instruction::StoreInt8 { value, dst } => {
                format!("value:{value}, dst:{dst}")
            }
            Instruction::StoreInt16 { value, dst } => {
                format!("value:{value}, dst:{dst}")
            }
            Instruction::StoreInt32 { value, dst } => {
                format!("value:{value}, dst:{dst}")
            }
            Instruction::StoreFloat { value, dst } => {
                format!("value:{value}, dst:{dst}")
            }
            Instruction::StoreDouble { value, dst } => {
                format!("value:{value}, dst:{dst}")
            }
            Instruction::StoreLiteral { index, dst }
            | Instruction::StoreObjectLiteral { index, dst }
            | Instruction::StoreArrayLiteral { index, dst }
            | Instruction::ThisForObjectEnvironmentName { index, dst }
            | Instruction::GetArgument { index, dst } => {
                format!("index:{index}, dst:{dst}")
            }
            Instruction::GetFunction { index, dst, slot } => {
                format!("index:{index}, dst:{dst}, fb:{slot}")
            }
            Instruction::InitInObjectSlot {
                object,
                value,
                index,
            } => {
                format!("object:{object}, value:{value}, slot:{index}")
            }
            Instruction::ThrowNewTypeError { message }
            | Instruction::ThrowNewReferenceError { message } => format!("message:{message}"),
            Instruction::StoreRegexp {
                pattern_index,
                flags_index,
                dst,
            } => {
                format!("pattern:{pattern_index}, flags:{flags_index}, dst:{dst}")
            }
            Instruction::Jump { address } | Instruction::JumpLoop { address } => {
                format!("address:{address}")
            }
            Instruction::CallReg {
                dst,
                this,
                func,
                args_start,
                argument_count,
                slot,
            } => {
                format!(
                    "dst:{dst}, this:{this}, func:{func}, args:{args_start}+{argument_count}, fb:{slot}"
                )
            }
            Instruction::ConstructReg {
                dst,
                func,
                args_start,
                argument_count,
                slot,
            } => format!("dst:{dst}, func:{func}, args:{args_start}+{argument_count}, fb:{slot}"),
            Instruction::JumpIfTrue { address, value }
            | Instruction::JumpIfFalse { address, value }
            | Instruction::JumpIfNotUndefined { address, value }
            | Instruction::JumpIfNullOrUndefined { address, value }
            | Instruction::LogicalAnd { address, value }
            | Instruction::LogicalOr { address, value }
            | Instruction::Coalesce { address, value } => {
                format!("value:{value}, address:{address}")
            }
            Instruction::JumpIfNotLessThan {
                address,
                lhs,
                rhs,
                slot,
            }
            | Instruction::JumpIfNotLessThanOrEqual {
                address,
                lhs,
                rhs,
                slot,
            }
            | Instruction::JumpIfNotGreaterThan {
                address,
                lhs,
                rhs,
                slot,
            }
            | Instruction::JumpIfNotGreaterThanOrEqual {
                address,
                lhs,
                rhs,
                slot,
            } => {
                format!("lhs:{lhs}, rhs:{rhs}, address:{address}, fb:{slot}")
            }
            Instruction::JumpIfNotEqual { address, lhs, rhs } => {
                format!("lhs:{lhs}, rhs:{rhs}, address:{address}")
            }
            Instruction::Case {
                address,
                value,
                condition,
            } => {
                format!("value:{value}, condition:{condition}, address:{address}")
            }
            Instruction::CallEval {
                argument_count,
                scope_index,
            } => {
                format!("argument_count:{argument_count}, scope_index:{scope_index}")
            }
            Instruction::CallEvalSpread { scope_index }
            | Instruction::PushScope { scope_index } => {
                format!("scope_index:{scope_index}")
            }
            Instruction::Call { argument_count }
            | Instruction::New { argument_count }
            | Instruction::SuperCall { argument_count } => {
                format!("argument_count:{argument_count}")
            }
            Instruction::DefVar { binding_index }
            | Instruction::DefEvalVar { binding_index }
            | Instruction::GetLocator { binding_index } => format!("binding_index:{binding_index}"),
            Instruction::DefInitVar { src, binding_index }
            | Instruction::PutLexicalValue { src, binding_index }
            | Instruction::SetName { src, binding_index } => {
                format!("src:{src}, binding_index:{binding_index}")
            }
            Instruction::GetName { dst, binding_index }
            | Instruction::GetNameAndLocator { dst, binding_index }
            | Instruction::GetNameOrUndefined { dst, binding_index }
            | Instruction::DeleteName { dst, binding_index } => {
                format!("dst:{dst}, binding_index:{binding_index}")
            }
            Instruction::GetNameGlobal {
                dst,
                binding_index,
                ic_index,
                slot,
            } => {
                format!(
                    "dst:{dst}, binding_index:{binding_index}, ic_index:{ic_index}, slot:{slot}"
                )
            }
            Instruction::DefineOwnPropertyByName {
                object,
                value,
                name_index,
            }
            | Instruction::SetPropertyGetterByName {
                object,
                value,
                name_index,
            }
            | Instruction::SetPropertySetterByName {
                object,
                value,
                name_index,
            }
            | Instruction::DefinePrivateField {
                object,
                value,
                name_index,
            }
            | Instruction::SetPrivateMethod {
                object,
                value,
                name_index,
            }
            | Instruction::SetPrivateSetter {
                object,
                value,
                name_index,
            }
            | Instruction::SetPrivateGetter {
                object,
                value,
                name_index,
            }
            | Instruction::PushClassPrivateGetter {
                object,
                value,
                name_index,
            }
            | Instruction::PushClassPrivateSetter {
                object,
                value,
                name_index,
            }
            | Instruction::DefineClassStaticMethodByName {
                object,
                value,
                name_index,
            }
            | Instruction::DefineClassMethodByName {
                object,
                value,
                name_index,
            }
            | Instruction::DefineClassStaticGetterByName {
                object,
                value,
                name_index,
            }
            | Instruction::DefineClassGetterByName {
                object,
                value,
                name_index,
            }
            | Instruction::DefineClassStaticSetterByName {
                object,
                value,
                name_index,
            }
            | Instruction::DefineClassSetterByName {
                object,
                value,
                name_index,
            }
            | Instruction::SetPrivateField {
                object,
                value,
                name_index,
            }
            | Instruction::PushClassFieldPrivate {
                object,
                value,
                name_index,
            } => {
                format!("object:{object}, value:{value}, name_index:{name_index}")
            }
            Instruction::GetPrivateField {
                dst,
                object,
                name_index,
            } => {
                format!("dst:{dst}, object:{object}, name_index:{name_index}")
            }
            Instruction::PushClassPrivateMethod {
                object,
                proto,
                value,
                name_index,
            } => {
                format!("object:{object}, proto:{proto}, value:{value}, name_index:{name_index}")
            }
            Instruction::ThrowMutateImmutable { index } => {
                format!("index:{index}")
            }
            Instruction::DeletePropertyByName { object, name_index }
            | Instruction::GetMethod { object, name_index } => {
                format!("object:{object}, name_index:{name_index}")
            }
            Instruction::GetLengthProperty {
                dst,
                value,
                ic_index,
                slot,
            }
            | Instruction::GetPropertyByName {
                dst,
                value,
                ic_index,
                slot,
            } => {
                let ic = self.ic[u32::from(*ic_index) as usize].display_escaped();
                format!("dst:{dst}, value:{value}, ic:{ic}, slot:{slot}")
            }
            Instruction::GetPropertyByNameWithThis {
                dst,
                receiver,
                value,
                ic_index,
                slot,
            } => {
                let ic = self.ic[u32::from(*ic_index) as usize].display_escaped();
                format!("dst:{dst}, receiver:{receiver}, value:{value}, ic:{ic}, slot:{slot}")
            }
            Instruction::SetPropertyByName {
                value,
                object,
                ic_index,
                slot,
            } => {
                let ic = self.ic[u32::from(*ic_index) as usize].display_escaped();
                format!("object:{object}, value:{value}, ic:{ic}, slot:{slot}")
            }
            Instruction::SetPropertyByNameWithThis {
                value,
                receiver,
                object,
                ic_index,
                slot,
            } => {
                let ic = self.ic[u32::from(*ic_index) as usize].display_escaped();
                format!("object:{object}, receiver:{receiver}, value:{value}, ic:{ic}, slot:{slot}")
            }
            Instruction::GetPropertyByValue {
                dst,
                key,
                receiver,
                object,
                slot,
            }
            | Instruction::GetPropertyByValuePush {
                dst,
                key,
                receiver,
                object,
                slot,
            } => {
                format!("dst:{dst}, object:{object}, receiver:{receiver}, key:{key}, slot:{slot}")
            }
            Instruction::SetPropertyByValue {
                value,
                key,
                receiver,
                object,
                slot,
            } => {
                format!(
                    "object:{object}, receiver:{receiver}, key:{key}, value:{value}, slot:{slot}"
                )
            }
            Instruction::DefineOwnPropertyByValue { value, key, object }
            | Instruction::DefineClassStaticMethodByValue { value, key, object }
            | Instruction::DefineClassMethodByValue { value, key, object }
            | Instruction::SetPropertyGetterByValue { value, key, object }
            | Instruction::DefineClassStaticGetterByValue { value, key, object }
            | Instruction::DefineClassGetterByValue { value, key, object }
            | Instruction::SetPropertySetterByValue { value, key, object }
            | Instruction::DefineClassStaticSetterByValue { value, key, object }
            | Instruction::DefineClassSetterByValue { value, key, object } => {
                format!("object:{object}, key:{key}, value:{value}")
            }
            Instruction::DeletePropertyByValue { key, object } => {
                format!("object:{object}, key:{key}")
            }
            Instruction::CreateIteratorResult { value, done } => {
                format!("value:{value}, done:{done}")
            }
            Instruction::StoreClassPrototype {
                dst,
                class,
                superclass,
            } => {
                format!("dst:{dst}, class:{class}, superclass:{superclass}")
            }
            Instruction::SetClassPrototype {
                dst,
                prototype,
                class,
            } => {
                format!("dst:{dst}, prototype:{prototype}, class:{class}")
            }
            Instruction::SetHomeObject { function, home } => {
                format!("function:{function}, home:{home}")
            }
            Instruction::GetHomeObject { function } => {
                format!("function:{function}")
            }
            Instruction::SetPrototype { object, prototype } => {
                format!("object:{object}, prototype:{prototype}")
            }
            Instruction::GetPrototype { object } => {
                format!("object:{object}")
            }
            Instruction::PushValueToArray { value, array } => {
                format!("value:{value}, array:{array}")
            }
            Instruction::PushElisionToArray { array }
            | Instruction::PushIteratorToArray { array } => {
                format!("array:{array}")
            }
            Instruction::TypeOf { value }
            | Instruction::LogicalNot { value }
            | Instruction::Pos { value }
            | Instruction::Neg { value }
            | Instruction::IsObject { value }
            | Instruction::BindThisValue { value }
            | Instruction::BitNot { value } => {
                format!("value:{value}")
            }
            Instruction::ImportCall {
                specifier,
                options,
                phase,
            } => {
                let phase_str = match u32::from(*phase) {
                    0 => "evaluation",
                    1 => "defer",
                    2 => "source",
                    _ => "unknown",
                };
                format!("specifier:{specifier}, options:{options}, phase:{phase_str}")
            }
            Instruction::PushClassField {
                object,
                name,
                value,
                is_anonymous_function,
            } => {
                format!(
                    "object:{object}, value:{value}, name:{name}, is_anonymous_function:{is_anonymous_function}"
                )
            }
            Instruction::MaybeException {
                has_exception,
                exception,
            } => {
                format!("has_exception:{has_exception}, exception:{exception}")
            }
            Instruction::SetAccumulator { src }
            | Instruction::PushFromRegister { src }
            | Instruction::Throw { src }
            | Instruction::SetNameByLocator { src }
            | Instruction::PushObjectEnvironment { src }
            | Instruction::CreateForInIterator { src }
            | Instruction::GetIterator { src }
            | Instruction::GetAsyncIterator { src }
            | Instruction::ValueNotNullOrUndefined { src }
            | Instruction::GeneratorYield { src }
            | Instruction::AsyncGeneratorYield { src }
            | Instruction::Await { src } => {
                format!("src:{src}")
            }
            Instruction::IteratorPush { iterator, next }
            | Instruction::IteratorPop { iterator, next } => {
                format!("iterator:{iterator}, next:{next}")
            }
            Instruction::IteratorUpdateResult { result } => {
                format!("result:{result}")
            }
            Instruction::IteratorDone { dst }
            | Instruction::IteratorValue { dst }
            | Instruction::IteratorResult { dst }
            | Instruction::IteratorToArray { dst }
            | Instruction::IteratorStackEmpty { dst }
            | Instruction::StoreEmptyObject { dst } => {
                format!("dst:{dst}")
            }
            Instruction::IteratorFinishAsyncNext { resume_kind, value } => {
                format!("resume_kind:{resume_kind}, value:{value}")
            }
            Instruction::IteratorReturn { value, called } => {
                format!("value:{value}, called:{called}")
            }
            Instruction::IteratorEntry { key, value, fast } => {
                format!("key:{key}, value:{value}, fast:{fast}")
            }
            Instruction::PushPrivateEnvironment {
                class,
                name_indices,
            } => {
                format!("class:{class}, names:{name_indices:?}")
            }
            Instruction::TemplateLookup { address, site, dst } => {
                format!("address:{address}, site:{site}, dst:{dst}")
            }
            Instruction::JumpTable { index, addresses } => {
                format!(
                    "index:{index}, jump_table:({})",
                    addresses.iter().format(", ")
                )
            }
            Instruction::ConcatToString { dst, values } => {
                format!("dst:{dst}, values:{values:?}")
            }
            Instruction::CopyDataProperties {
                object,
                source,
                excluded_keys,
            } => {
                format!("object:{object}, source:{source}, excluded_keys:{excluded_keys:?}")
            }
            Instruction::TemplateCreate { site, dst, values } => {
                format!("site:{site}, dst:{dst}, values:{values:?}")
            }
            Instruction::GetFunctionObject { function_object } => {
                format!("function_object:{function_object}")
            }
            Instruction::Pop
            | Instruction::DeleteSuperThrow
            | Instruction::ReThrow
            | Instruction::CheckReturn
            | Instruction::Return
            | Instruction::AsyncGeneratorClose
            | Instruction::CreatePromiseCapability
            | Instruction::PopEnvironment
            | Instruction::IncrementLoopIteration
            | Instruction::IteratorNext
            | Instruction::SuperCallDerived
            | Instruction::CallSpread
            | Instruction::NewSpread
            | Instruction::SuperCallSpread
            | Instruction::PopPrivateEnvironment
            | Instruction::Generator
            | Instruction::AsyncGenerator => String::new(),
            Instruction::Reserved1
            | Instruction::Reserved2
            | Instruction::Reserved3
            | Instruction::Reserved4
            | Instruction::Reserved5
            | Instruction::Reserved6
            | Instruction::Reserved7
            | Instruction::Reserved8
            | Instruction::Reserved9
            | Instruction::Reserved10
            | Instruction::Reserved11
            | Instruction::Reserved12
            | Instruction::Reserved13
            | Instruction::Reserved14
            | Instruction::Reserved15
            | Instruction::Reserved16
            | Instruction::Reserved17
            | Instruction::Reserved18
            | Instruction::Reserved19
            | Instruction::Reserved20
            | Instruction::Reserved21
            | Instruction::Reserved22
            | Instruction::Reserved23
            | Instruction::Reserved24
            | Instruction::Reserved25
            | Instruction::Reserved26
            | Instruction::Reserved27
            | Instruction::Reserved28
            | Instruction::Reserved29
            | Instruction::Reserved30
            | Instruction::Reserved31
            | Instruction::Reserved32
            | Instruction::Reserved33
            | Instruction::Reserved34
            | Instruction::Reserved35
            | Instruction::Reserved36
            | Instruction::Reserved37
            | Instruction::Reserved38
            | Instruction::Reserved39
            | Instruction::Reserved40
            | Instruction::Reserved41
            | Instruction::Reserved42
            | Instruction::Reserved43
            | Instruction::Reserved44
            | Instruction::Reserved45
            | Instruction::Reserved46
            | Instruction::Reserved47
            | Instruction::Reserved48
            | Instruction::Reserved49
            | Instruction::Reserved50
            | Instruction::Reserved51
            | Instruction::Reserved52 => unreachable!("Reserved opcodes are unreachable"),
        }
    }
}

impl Display for CodeBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = self.name();
        writeln!(
            f,
            "{:-^80}",
            format!(
                " Compiled Output: {} ",
                if name.is_empty() {
                    format!("[anon#{}]", self.debug_id)
                } else {
                    format!("'{}'", name.to_std_string_escaped())
                }
            ),
        )?;
        writeln!(
            f,
            "Location     Handler      Opcode                            Operands"
        )?;
        let mut iterator = InstructionIterator::new(&self.bytecode);
        while let Some((instruction_start_pc, opcode, instruction)) = iterator.next() {
            let opcode = opcode.as_str();
            let operands = self.instruction_operands(&instruction);
            let pc = iterator.pc();
            let handler = if let Some((i, handler)) = self.find_handler(instruction_start_pc as u32)
            {
                let border_char = if instruction_start_pc as u32 == u32::from(handler.start) {
                    '>'
                } else if pc as u32 == u32::from(handler.end) {
                    '<'
                } else {
                    ' '
                };
                format!("{border_char}{i:2}: {}", handler.handler())
            } else {
                "           ".to_string()
            };
            writeln!(
                f,
                "  {instruction_start_pc:>06x}    {handler}     {opcode:<32}  {operands}",
            )?;
        }
        writeln!(
            f,
            "\nRegister Count: {}, Flags: {:?}",
            self.register_count,
            self.flags.get()
        )?;
        f.write_str("Constants:")?;
        if self.constants.is_empty() {
            f.write_str(" <empty>\n")?;
        } else {
            f.write_char('\n')?;
            for (i, value) in self.constants.iter().enumerate() {
                write!(f, "    {i:04}: ")?;
                match value {
                    Constant::String(v) => {
                        writeln!(
                            f,
                            "[STRING] \"{}\"",
                            v.to_std_string_escaped().escape_debug()
                        )?;
                    }
                    Constant::BigInt(v) => writeln!(f, "[BIGINT] {v}n")?,
                    Constant::Function(code) => writeln!(
                        f,
                        "[FUNCTION] name: '{}' (length: {})",
                        code.name().to_std_string_escaped(),
                        code.length
                    )?,
                    Constant::Scope(v) => {
                        writeln!(
                            f,
                            "[SCOPE] index: {}, bindings: {}",
                            v.scope_index(),
                            v.num_bindings()
                        )?;
                    }
                }
            }
        }
        f.write_str("Bindings:")?;
        if self.bindings.is_empty() {
            f.write_str(" <empty>\n")?;
        } else {
            f.write_char('\n')?;
            for (i, binding_locator) in self.bindings.iter().enumerate() {
                writeln!(
                    f,
                    "    {i:04}: {}, scope: {:?}",
                    binding_locator.name().to_std_string_escaped(),
                    binding_locator.scope()
                )?;
            }
        }
        f.write_str("Handlers:")?;
        if self.handlers.is_empty() {
            f.write_str(" <empty>\n")?;
        } else {
            f.write_char('\n')?;
            for (i, handler) in self.handlers.iter().enumerate() {
                writeln!(
                    f,
                    "    {i:04}: Range: [{:04}, {:04}): Handler: {:04}, Environment: {:02}",
                    handler.start,
                    handler.end,
                    handler.handler(),
                    handler.environment_count,
                )?;
            }
        }
        f.write_str("Source Map:")?;
        let source_entries = self.source_info().map().decode_entries();
        if source_entries.is_empty() {
            f.write_str(" <empty>\n")?;
        } else {
            f.write_char('\n')?;

            let bytecode_len = self.bytecode.bytes.len() as u32;
            for (i, handler) in source_entries.windows(2).enumerate() {
                let current = handler[0];
                let next = handler.get(1);

                write!(
                    f,
                    "    {i:04}: {:?}: ",
                    current.pc..next.map_or(bytecode_len, |entry| entry.pc),
                )?;

                if let Some(position) = current.position {
                    writeln!(
                        f,
                        "({}, {})",
                        position.line_number(),
                        position.column_number()
                    )?;
                } else {
                    f.write_str("unknown")?;
                }
            }
        }
        Ok(())
    }
}

/// Creates a new function object.
///
/// This is used in cases that the prototype is not known if it's [`None`] or [`Some`].
///
/// If the prototype given is [`None`] it will use [`create_function_object_fast`]. Otherwise
/// it will construct the function from template objects that have all the fields except the
/// prototype, and will perform a prototype transition change to set the prototype.
///
/// This is slower than direct object template construction that is done in [`create_function_object_fast`].
pub fn create_function_object(
    code: HeapBox<CodeBlock>,
    prototype: JsObject,
    context: &mut Context,
) -> JsObject {
    // Once a function's body is compiled, its new function objects start with that code.
    let code = if code.is_lazy() {
        CodeBlock::resolved(&code)
    } else {
        code
    };
    let name: JsValue = code.name().clone().into();
    let length: JsValue = code.length.into();

    let script_or_module = context.get_active_script_or_module();

    let is_async = code.is_async();
    let is_generator = code.is_generator();
    let function = OrdinaryFunction::new(
        code,
        context.vm.frame().environments.snapshot_for_closure(),
        script_or_module,
        context.realm().clone(),
    );

    let (mut template, storage, constructor_prototype) = if is_generator {
        let gen_proto = if is_async {
            context.intrinsics().objects().async_generator()
        } else {
            context.intrinsics().objects().generator()
        };
        let prototype = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            gen_proto,
            OrdinaryObject,
            &mut context.heap,
        );

        (
            context
                .intrinsics()
                .templates()
                .function_with_prototype_without_proto()
                .clone(),
            vec![length, name, prototype.into()],
            None,
        )
    } else if is_async {
        (
            context
                .intrinsics()
                .templates()
                .function_without_proto()
                .clone(),
            vec![length, name],
            None,
        )
    } else {
        let constructor_prototype = context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .function_prototype()
            .create_in(
                OrdinaryObject,
                vec![JsValue::undefined()],
                &mut context.heap,
            );

        let template = context
            .intrinsics()
            .templates()
            .function_with_prototype_without_proto()
            .clone();

        (
            template,
            vec![length, name, constructor_prototype.clone().into()],
            Some(constructor_prototype),
        )
    };

    template.set_prototype(prototype, &mut context.heap);

    let constructor = template.create_in(function, storage, &mut context.heap);

    if let Some(constructor_prototype) = &constructor_prototype {
        constructor_prototype
            .borrow_mut()
            .properties_mut()
            .set_slot_value(0, constructor.clone().into());
    }
    constructor
}

/// Creates a new function object.
///
/// This is preferred over [`create_function_object`] if prototype is [`None`],
/// because it constructs the function from a pre-initialized object template,
/// with all the properties and prototype set.
pub fn create_function_object_fast(code: HeapBox<CodeBlock>, context: &mut Context) -> JsObject {
    // Once a function's body is compiled, its new function objects start with that code.
    let code = if code.is_lazy() {
        CodeBlock::resolved(&code)
    } else {
        code
    };
    let name: JsValue = code.name().clone().into();
    let length: JsValue = code.length.into();

    let script_or_module = context.get_active_script_or_module();

    let is_async = code.is_async();
    let is_generator = code.is_generator();
    let has_prototype_property = code.has_prototype_property();
    let function = OrdinaryFunction::new(
        code,
        context.vm.frame().environments.snapshot_for_closure(),
        script_or_module,
        context.realm().clone(),
    );

    if is_generator {
        let gen_proto = if is_async {
            context.intrinsics().objects().async_generator()
        } else {
            context.intrinsics().objects().generator()
        };
        let prototype = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            gen_proto,
            OrdinaryObject,
            &mut context.heap,
        );
        let template = if is_async {
            context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .async_generator_function()
        } else {
            context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .generator_function()
        };

        template.create_in(
            function,
            vec![length, name, prototype.into()],
            &mut context.heap,
        )
    } else if is_async {
        context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .async_function()
            .create_in(function, vec![length, name], &mut context.heap)
    } else if !has_prototype_property {
        context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .function()
            .create_in(function, vec![length, name], &mut context.heap)
    } else {
        let prototype = context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .function_prototype()
            .create_in(
                OrdinaryObject,
                vec![JsValue::undefined()],
                &mut context.heap,
            );

        let constructor = context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .function_with_prototype()
            .create_in(
                function,
                vec![length, name, prototype.clone().into()],
                &mut context.heap,
            );

        prototype
            .borrow_mut()
            .properties_mut()
            .set_slot_value(0, constructor.clone().into());

        constructor
    }
}
