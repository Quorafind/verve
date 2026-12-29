//! Ergonomic SSA graph builder for constructing [`Func`] instances.

use crate::index::{AllocId, BlockId, FsId, IndexVec, InstId, ValueId};
use crate::ir::{
    Block, Def, DeoptReason, FrameState, Func, Inst, Op, Repr, Terminator, TypeSet, ValueData,
    VirtualObject,
};

/// Stateful builder for constructing block-parameter SSA [`Func`] graphs.
#[derive(Debug)]
pub struct FuncBuilder(Func, BlockId);
impl Default for FuncBuilder {
    fn default() -> Self {
        Self::new()
    }
}
impl FuncBuilder {
    /// Creates a new builder with entry block `bb0` selected as the insertion point.
    #[must_use]
    pub fn new() -> Self {
        let mut b = Self(
            Func {
                blocks: IndexVec::new(),
                insts: IndexVec::new(),
                values: IndexVec::new(),
                frame_states: IndexVec::new(),
                allocations: IndexVec::new(),
                entry: BlockId::new(0),
                osr_entry: None,
                osr_entry_fs: None,
                try_exc_pcs: Vec::new(),
                binding_stacks: Vec::new(),
            },
            BlockId::new(0),
        );
        b.create_block();
        b
    }
    /// Returns the entry [`BlockId`].
    #[must_use]
    pub const fn entry_block(&self) -> BlockId {
        self.0.entry
    }
    /// Allocates a new basic block without changing the current insertion point.
    pub fn create_block(&mut self) -> BlockId {
        self.0.blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Deopt {
                fs: FsId::new(u32::MAX),
                reason: DeoptReason::Unreached,
            },
        })
    }
    /// Switches the insertion point to `block`.
    pub fn switch_to_block(&mut self, block: BlockId) {
        self.1 = block;
    }
    /// Marks `block` as the OSR entry for the loop header at `bytecode_offset`.
    pub fn set_osr_entry(&mut self, block: BlockId, bytecode_offset: u32) {
        self.0.osr_entry = Some((block, bytecode_offset));
    }
    /// Sets the canonical [`FrameState`] used by guards hoisted into the OSR entry block.
    pub fn set_osr_entry_fs(&mut self, fs: FsId) {
        self.0.osr_entry_fs = Some(fs);
    }
    /// Appends a new SSA block parameter to `block` and returns its [`ValueId`].
    ///
    /// # Panics
    /// Panics if `block` exceeds `u16::MAX` parameters.
    pub fn add_block_param(&mut self, block: BlockId, repr: Repr, ty: TypeSet) -> ValueId {
        let idx = u16::try_from(self.0.blocks[block].params.len()).expect("param overflow");
        let val = self.0.values.push(ValueData {
            repr,
            ty,
            def: Def::Param(block, idx),
        });
        self.0.blocks[block].params.push(val);
        val
    }
    /// Registers a [`FrameState`] and returns its [`FsId`].
    pub fn create_frame_state(&mut self, state: FrameState) -> FsId {
        self.0.frame_states.push(state)
    }
    /// Associates `fs` with an enclosing outer-frame `try/catch/finally` bytecode PC.
    pub fn record_try_exc_pc(&mut self, fs: FsId, outer_pc: u32) {
        self.0.try_exc_pcs.push((fs, outer_pc));
    }
    /// Associates `fs` with active intra-block `CallFrame::binding_stack` binding indices.
    pub fn record_binding_stack(&mut self, fs: FsId, indices: Box<[u32]>) {
        self.0.binding_stacks.push((fs, indices));
    }
    /// Registers a [`VirtualObject`] description and returns its [`AllocId`].
    pub fn create_virtual_object(&mut self, obj: VirtualObject) -> AllocId {
        self.0.allocations.push(obj)
    }
    /// Emits `op` into the current block, creating a result [`ValueData`] when `op` returns one.
    pub fn emit(&mut self, op: Op, fs: Option<FsId>) -> (InstId, Option<ValueId>) {
        let (sig, ty) = (op.expected_signature(), op.default_type());
        let id = self.0.insts.push(Inst {
            op,
            result: None,
            fs,
        });
        let res = sig.result.map(|repr| {
            let v = self.0.values.push(ValueData {
                repr,
                ty,
                def: Def::Inst(id),
            });
            self.0.insts[id].result = Some(v);
            v
        });
        self.0.blocks[self.1].insts.push(id);
        (id, res)
    }
    /// Emits a value-producing `op` and returns its [`ValueId`].
    ///
    /// # Panics
    /// Panics if `op` produces no result.
    pub fn emit_val(&mut self, op: Op, fs: Option<FsId>) -> ValueId {
        self.emit(op, fs).1.expect("op has no result")
    }
    /// Emits a void `op` (guard or store) and returns its [`InstId`].
    ///
    /// # Panics
    /// Panics if `op` produces a result value.
    pub fn emit_void(&mut self, op: Op, fs: Option<FsId>) -> InstId {
        let (id, val) = self.emit(op, fs);
        assert!(val.is_none(), "op produces a result");
        id
    }
    /// Sets the [`Terminator`] of the current block.
    pub fn terminate(&mut self, term: Terminator) {
        self.0.blocks[self.1].term = term;
    }
    /// Terminates the current block with an argument-free jump to `target`.
    pub fn jmp(&mut self, target: BlockId) {
        self.terminate(Terminator::Jump {
            target,
            args: Vec::new(),
        });
    }
    /// Terminates the current block with an argument-free conditional branch.
    pub fn br(&mut self, cond: ValueId, then_target: BlockId, else_target: BlockId) {
        self.terminate(Terminator::Branch {
            cond,
            then_target,
            then_args: Vec::new(),
            else_target,
            else_args: Vec::new(),
        });
    }
    /// Returns the number of MIR instructions emitted into the function so far.
    #[must_use]
    pub fn inst_count(&self) -> usize {
        self.0.insts.len()
    }
    /// Returns the number of MIR basic blocks allocated in the function so far.
    #[must_use]
    pub fn block_count(&self) -> usize {
        self.0.blocks.len()
    }
    /// Consumes the builder and returns the constructed [`Func`].
    #[must_use]
    pub fn finish(self) -> Func {
        self.0
    }
}
