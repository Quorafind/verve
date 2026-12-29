//! Dominator tree construction and full SSA MIR verifier.

use crate::index::{AllocId, BlockId, FsId, InstId, ValueId};
use crate::ir::{Block, Def, FsValue, Func, Repr, Terminator};
use core::fmt;
/// Dominator tree computed via the iterative Cooper-Harvey-Kennedy algorithm.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomTree {
    rpo: Vec<BlockId>,
    idom: Vec<Option<BlockId>>,
}
impl DomTree {
    /// Computes the dominator tree rooted at `func.entry`.
    #[must_use]
    pub fn compute(func: &Func) -> Self {
        let n = func.blocks.len();
        if func.blocks.get(func.entry).is_none() {
            return Self::default();
        }
        let (mut vis, mut rpo, mut stk) = (vec![false; n], Vec::new(), vec![(func.entry, false)]);
        while let Some((b, done)) = stk.pop() {
            if done {
                rpo.push(b);
            } else if !core::mem::replace(&mut vis[b.index()], true) {
                stk.push((b, true));
                func.blocks[b].term.visit_edges(|s, _| {
                    if s.index() < n && !vis[s.index()] {
                        stk.push((s, false));
                    }
                });
            }
        }
        rpo.reverse();
        let (mut rpo_of, mut preds) = (vec![usize::MAX; n], vec![Vec::new(); rpo.len()]);
        for (i, &b) in rpo.iter().enumerate() {
            rpo_of[b.index()] = i;
        }
        for (p, &b) in rpo.iter().enumerate() {
            func.blocks[b].term.visit_edges(|s, _| {
                if s.index() < n && rpo_of[s.index()] != usize::MAX {
                    preds[rpo_of[s.index()]].push(p);
                }
            });
        }
        let (mut id, mut changed) = (vec![usize::MAX; rpo.len()], true);
        id[0] = 0;
        while core::mem::take(&mut changed) {
            for b in 1..rpo.len() {
                let mut next = usize::MAX;
                for &p in &preds[b] {
                    if id[p] != usize::MAX {
                        next = intersect(next, p, &id);
                    }
                }
                if next != usize::MAX && id[b] != next {
                    id[b] = next;
                    changed = true;
                }
            }
        }
        let mut idom = vec![None; n];
        for (i, &p) in id.iter().enumerate().skip(1) {
            idom[rpo[i].index()] = (p != usize::MAX).then(|| rpo[p]);
        }
        Self { rpo, idom }
    }
    /// Returns reachable blocks in reverse postorder (RPO).
    #[must_use]
    pub fn rpo(&self) -> &[BlockId] {
        &self.rpo
    }
    /// Returns `true` if `block` is reachable from `func.entry`.
    #[must_use]
    pub fn is_reachable(&self, block: BlockId) -> bool {
        self.rpo.first() == Some(&block) || self.idom(block).is_some()
    }
    /// Returns the immediate dominator of `block`, or `None` for the entry or unreachable blocks.
    #[must_use]
    pub fn idom(&self, block: BlockId) -> Option<BlockId> {
        self.idom.get(block.index()).copied().flatten()
    }
    /// Returns `true` if `dominator` dominates `dominated` (reflexive on reachable blocks).
    #[must_use]
    pub fn dominates(&self, dominator: BlockId, mut dominated: BlockId) -> bool {
        while dominated != dominator {
            let Some(p) = self.idom(dominated) else {
                return false;
            };
            dominated = p;
        }
        self.is_reachable(dominator)
    }
    /// Returns `true` if `dominator` strictly dominates `dominated`.
    #[must_use]
    pub fn strictly_dominates(&self, dominator: BlockId, dominated: BlockId) -> bool {
        dominator != dominated && self.dominates(dominator, dominated)
    }
}
fn intersect(mut a: usize, mut b: usize, id: &[usize]) -> usize {
    if a == usize::MAX {
        return b;
    }
    while a != b {
        while a > b {
            a = id[a];
        }
        while b > a {
            b = id[b];
        }
    }
    a
}
macro_rules! define_verify_errors {
    ($($name:ident($($ty:ty),*) => $doc:literal;)*) => {
        /// Violation detected while validating a [`Func`] with [`verify`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum VerifyError { $(#[doc = $doc] $name($($ty),*),)* }
    };
}
define_verify_errors! {
    InvalidEntryBlock(BlockId) => "`func.entry` does not refer to a valid block.";
    InvalidOsrBlock(BlockId) => "`func.osr_entry` does not refer to a valid block.";
    InvalidBlockRef(BlockId, BlockId) => "Edge `(from, target)` targets an out-of-bounds block.";
    InvalidInstRef(BlockId, InstId) => "Block references an out-of-bounds instruction `(block, inst)`.";
    DuplicateInst(InstId) => "Instruction appears more than once in block lists.";
    InvalidValueRef(ValueId) => "Out-of-bounds SSA value reference.";
    InvalidFrameStateRef(FsId) => "Out-of-bounds frame state reference.";
    InvalidAllocRef(AllocId) => "Out-of-bounds virtual allocation reference.";
    ValueDefMismatch(ValueId) => "Bidirectional mismatch between `ValueData::def` and its owner.";
    BlockArgCountMismatch(BlockId, BlockId, usize, usize) => "Edge `(from, target, expected, found)` argument count mismatch.";
    BlockArgReprMismatch(BlockId, BlockId, usize, Repr, Repr) => "Edge `(from, target, idx, expected, found)` argument repr mismatch.";
    ResultReprMismatch(InstId, Option<Repr>, Option<Repr>) => "Instruction `(inst, expected, found)` result repr mismatch.";
    OperandReprMismatch(InstId, usize, Repr, Repr) => "Instruction `(inst, idx, expected, found)` operand repr mismatch.";
    TerminatorReprMismatch(BlockId, Repr, Repr) => "Terminator `(block, expected, found)` operand repr mismatch.";
    MissingFrameState(BlockId, InstId) => "Instruction `(block, inst)` requires `fs: Some(FsId)`.";
    UseNotDominated(ValueId, BlockId, Option<InstId>) => "SSA use `(value, block, inst)` is not dominated by its definition.";
    FrameStateValueNotDominated(FsId, ValueId, BlockId, Option<InstId>) => "Frame-state value `(fs, value, block, inst)` is not dominated.";
    FrameStateCycle(FsId) => "`FrameState::outer` parent chain contains a cycle.";
    VirtualObjectCycle(AllocId) => "`VirtualObject::fields` materialization graph contains a cycle.";
}
impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
use FsValue as F;
use VerifyError as E;
type Site = (BlockId, Option<(InstId, usize)>);
/// Validates structural integrity, representations, frame states, and SSA dominance of `func`.
///
/// # Errors
/// Returns every [`VerifyError`] discovered across the function if any invariant is violated.
pub fn verify(func: &Func) -> Result<(), Vec<VerifyError>> {
    let mut v = Verifier(func, vec![None; func.insts.len()], Vec::new());
    v.check_blocks_and_defs();
    v.check_fs_and_allocs();
    if func.blocks.get(func.entry).is_some() {
        v.check_dominance(&DomTree::compute(func));
    }
    if v.2.is_empty() { Ok(()) } else { Err(v.2) }
}
struct Verifier<'a>(&'a Func, Vec<Option<(BlockId, usize)>>, Vec<VerifyError>);
impl Verifier<'_> {
    fn expect_repr(&mut self, val: ValueId, exp: Option<Repr>) -> Option<(Repr, Repr)> {
        let Some(d) = self.0.values.get(val) else {
            self.2.push(E::InvalidValueRef(val));
            return None;
        };
        exp.filter(|&e| d.repr != e).map(|e| (e, d.repr))
    }
    fn check_blocks_and_defs(&mut self) {
        let (f, bs, is) = (self.0, &self.0.blocks, &self.0.insts);
        if bs.get(f.entry).is_none() {
            self.2.push(E::InvalidEntryBlock(f.entry));
        }
        if let Some((osr, _)) = f.osr_entry
            && bs.get(osr).is_none()
        {
            self.2.push(E::InvalidOsrBlock(osr));
        }
        if let Some(fs_id) = f.osr_entry_fs
            && f.frame_states.get(fs_id).is_none()
        {
            self.2.push(E::InvalidFrameStateRef(fs_id));
        }
        for (bid, blk) in bs.iter_enumerated() {
            self.check_block(bid, blk);
        }
        for (val, data) in f.values.iter_enumerated() {
            let ok = match data.def {
                Def::Param(b, i) => {
                    bs.get(b).and_then(|x| x.params.get(usize::from(i))) == Some(&val)
                }
                Def::Inst(id) => is
                    .get(id)
                    .is_some_and(|x| x.result == Some(val) && self.1[id.index()].is_some()),
            };
            if !ok {
                self.2.push(E::ValueDefMismatch(val));
            }
        }
    }
    fn check_block(&mut self, bid: BlockId, blk: &Block) {
        let f = self.0;
        for (i, &val) in blk.params.iter().enumerate() {
            let exp = u16::try_from(i).ok().map(|k| Def::Param(bid, k));
            match f.values.get(val) {
                None => self.2.push(E::InvalidValueRef(val)),
                Some(d) if Some(d.def) != exp => self.2.push(E::ValueDefMismatch(val)),
                Some(_) => {}
            }
        }
        for (pos, &iid) in blk.insts.iter().enumerate() {
            if f.insts.get(iid).is_none() {
                self.2.push(E::InvalidInstRef(bid, iid));
            } else if self.1[iid.index()].replace((bid, pos)).is_some() {
                self.2.push(E::DuplicateInst(iid));
            } else {
                self.check_inst(bid, iid);
            }
        }
        let req = match blk.term {
            Terminator::Branch { cond, .. } => Some((cond, Repr::Bool)),
            Terminator::Switch { discr, .. } => Some((discr, Repr::Int32)),
            Terminator::Return(val) => Some((val, Repr::Tagged)),
            Terminator::Deopt { fs, .. } => {
                if f.frame_states.get(fs).is_none() {
                    self.2.push(E::InvalidFrameStateRef(fs));
                }
                None
            }
            Terminator::Jump { .. } => None,
        };
        if let Some((v, r)) = req
            && let Some((e, g)) = self.expect_repr(v, Some(r))
        {
            self.2.push(E::TerminatorReprMismatch(bid, e, g));
        }
        blk.term
            .visit_edges(|dst, args| self.check_edge(bid, dst, args));
    }
    fn check_edge(&mut self, from: BlockId, dst: BlockId, args: &[ValueId]) {
        let f = self.0;
        let Some(db) = f.blocks.get(dst) else {
            self.2.push(E::InvalidBlockRef(from, dst));
            return;
        };
        let (ps, n) = (&db.params, db.params.len());
        if args.len() != n {
            self.2
                .push(E::BlockArgCountMismatch(from, dst, n, args.len()));
        }
        for (idx, &arg) in args.iter().enumerate() {
            let er = ps.get(idx).and_then(|&p| f.values.get(p)).map(|d| d.repr);
            if let Some((e, g)) = self.expect_repr(arg, er) {
                self.2.push(E::BlockArgReprMismatch(from, dst, idx, e, g));
            }
        }
    }
    fn check_inst(&mut self, bid: BlockId, iid: InstId) {
        let (f, inst) = (self.0, &self.0.insts[iid]);
        let sig = inst.op.expected_signature();
        let exp = sig.result;
        if let Some(v) = inst.result {
            match f.values.get(v) {
                None => self.2.push(E::InvalidValueRef(v)),
                Some(d) => {
                    if d.def != Def::Inst(iid) {
                        self.2.push(E::ValueDefMismatch(v));
                    }
                    if Some(d.repr) != exp {
                        self.2.push(E::ResultReprMismatch(iid, exp, Some(d.repr)));
                    }
                }
            }
        } else if exp.is_some() {
            self.2.push(E::ResultReprMismatch(iid, exp, None));
        }
        let mut idx = 0;
        inst.op.visit_operands(|val| {
            if let Some((e, g)) = self.expect_repr(val, sig.operand_repr(idx)) {
                self.2.push(E::OperandReprMismatch(iid, idx, e, g));
            }
            idx += 1;
        });
        if let Some(fs_id) = inst.fs {
            if f.frame_states.get(fs_id).is_none() {
                self.2.push(E::InvalidFrameStateRef(fs_id));
            }
        } else if inst.op.effects().requires_frame_state() {
            self.2.push(E::MissingFrameState(bid, iid));
        }
    }
    fn check_fs_and_allocs(&mut self) {
        let f = self.0;
        for (fs_id, st) in f.frame_states.iter_enumerated() {
            st.visit_values(|v| self.check_fs_ref(v));
            let mut cur = st.outer;
            for step in 0..=f.frame_states.len() {
                let Some(next) = cur else { break };
                let Some(ns) = f.frame_states.get(next) else {
                    if step == 0 {
                        self.2.push(E::InvalidFrameStateRef(next));
                    }
                    break;
                };
                if next == fs_id {
                    self.2.push(E::FrameStateCycle(fs_id));
                    break;
                }
                cur = ns.outer;
            }
        }
        let mut mark = vec![0u8; f.allocations.len()];
        for (aid, obj) in f.allocations.iter_enumerated() {
            obj.visit_values(|fv| self.check_fs_ref(fv));
            if mark[aid.index()] == 0 {
                self.dfs_alloc(aid, &mut mark);
            }
        }
    }
    fn check_fs_ref(&mut self, val: FsValue) {
        let (vs, al) = (&self.0.values, &self.0.allocations);
        match val {
            F::Value(v) if vs.get(v).is_none() => self.2.push(E::InvalidValueRef(v)),
            F::Materialize(a) if al.get(a).is_none() => self.2.push(E::InvalidAllocRef(a)),
            F::Value(_) | F::Materialize(_) | F::Const(_) | F::Undefined | F::OptimizedOut => {}
        }
    }
    fn dfs_alloc(&mut self, cur: AllocId, mark: &mut [u8]) {
        let al = &self.0.allocations;
        mark[cur.index()] = 1;
        let mut nexts = Vec::new();
        al[cur].visit_values(|fv| {
            if let F::Materialize(n) = fv
                && al.get(n).is_some()
            {
                nexts.push(n);
            }
        });
        for n in nexts {
            if mark[n.index()] == 0 {
                self.dfs_alloc(n, mark);
            } else if mark[n.index()] == 1 {
                self.2.push(E::VirtualObjectCycle(n));
            }
        }
        mark[cur.index()] = 2;
    }
    fn check_dominance(&mut self, dom: &DomTree) {
        let f = self.0;
        for &bid in dom.rpo() {
            let blk = &f.blocks[bid];
            for (pos, &iid) in blk.insts.iter().enumerate() {
                if let Some(inst) = f.insts.get(iid) {
                    inst.op.visit_operands(|v| {
                        if !self.dom_ok(dom, v, bid, Some(pos)) {
                            self.2.push(E::UseNotDominated(v, bid, Some(iid)));
                        }
                    });
                    if let Some(fs) = inst.fs {
                        self.check_fs_dom(dom, fs, (bid, Some((iid, pos))));
                    }
                }
            }
            blk.term.visit_operands(|v| {
                if !self.dom_ok(dom, v, bid, None) {
                    self.2.push(E::UseNotDominated(v, bid, None));
                }
            });
            if let Terminator::Deopt { fs, .. } = blk.term {
                self.check_fs_dom(dom, fs, (bid, None));
            }
        }
    }
    fn dom_ok(&self, dom: &DomTree, val: ValueId, blk: BlockId, pos: Option<usize>) -> bool {
        let Some(data) = self.0.values.get(val) else {
            return true;
        };
        match data.def {
            Def::Param(def_blk, _) => dom.dominates(def_blk, blk),
            Def::Inst(id) => match self.1.get(id.index()).copied().flatten() {
                Some((b, p)) if b == blk => pos.is_none_or(|u| p < u),
                Some((b, _)) => dom.strictly_dominates(b, blk),
                None => false,
            },
        }
    }
    fn check_fs_dom(&mut self, dom: &DomTree, root: FsId, (blk, at): Site) {
        let (f, pos, inst) = (self.0, at.map(|x| x.1), at.map(|x| x.0));
        let (mut sf, mut sa, mut work) = (Vec::new(), Vec::new(), Vec::new());
        let mut cur = Some(root);
        while let Some(fid) = cur.filter(|id| !sf.contains(id)) {
            let Some(fs) = f.frame_states.get(fid) else {
                break;
            };
            sf.push(fid);
            fs.visit_values(|v| work.push(v));
            while let Some(fv) = work.pop() {
                if let F::Value(v) = fv {
                    if !self.dom_ok(dom, v, blk, pos) {
                        self.2
                            .push(E::FrameStateValueNotDominated(fid, v, blk, inst));
                    }
                } else if let F::Materialize(a) = fv
                    && !sa.contains(&a)
                    && let Some(o) = f.allocations.get(a)
                {
                    sa.push(a);
                    o.visit_values(|v| work.push(v));
                }
            }
            cur = fs.outer;
        }
    }
}
