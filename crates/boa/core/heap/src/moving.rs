//! Moving garbage collection support: [`PinGuard`], evacuation candidate selection, cell
//! relocation, and in-place reference updates.

#![forbid(unsafe_code)]

use core::cell::{Cell, RefCell};
use core::fmt;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use boa_jit_abi::RawValue;

use crate::gc::{FinalizationToken, Visitor};
use crate::global::GlobalTable;
use crate::immix::{BlockAddr, BlockMap, BlockSet, ImmixSpace, set_cell_bitmap_bit};
use crate::raw::{
    BITMAP_WORDS, BLOCK_SIZE, CellPtr, GlobalSlab, GlobalSlabPtr, IMMIX_HEADER_BYTES, LINE_SIZE,
    LINES_PER_BLOCK, ScopeArena, read_forwarding, relocate_cell_bytes, relocate_heap_shape_header,
};

#[derive(Debug)]
struct PinEntry {
    count: u32,
    epoch: u64,
    bitmap: Option<(Rc<[Cell<u64>; BITMAP_WORDS]>, usize)>,
}

/// Interior-mutable reference-counted pin registry shared by [`crate::Heap`] and [`PinGuard`].
#[derive(Debug, Default)]
pub(crate) struct PinTable {
    next_epoch: u64,
    entries: HashMap<usize, PinEntry>,
}

impl PinTable {
    pub(crate) fn pin(
        table: &Rc<RefCell<Self>>,
        cell: CellPtr,
        bitmap: Option<(Rc<[Cell<u64>; BITMAP_WORDS]>, usize)>,
    ) -> PinGuard {
        let addr = cell.addr();
        let (epoch, guard_bitmap) = {
            let mut inner = table.borrow_mut();
            if let Some(entry) = inner.entries.get_mut(&addr) {
                entry.count = entry.count.checked_add(1).expect("PinGuard count overflow");
                (entry.epoch, entry.bitmap.clone())
            } else {
                inner.next_epoch = inner
                    .next_epoch
                    .checked_add(1)
                    .expect("PinGuard epoch overflow");
                let epoch = inner.next_epoch;
                if let Some((ref bm, off)) = bitmap {
                    set_cell_bitmap_bit(bm, off, true);
                }
                inner.entries.insert(
                    addr,
                    PinEntry {
                        count: 1,
                        epoch,
                        bitmap: bitmap.clone(),
                    },
                );
                (epoch, bitmap)
            }
        };
        PinGuard {
            cell,
            epoch,
            table: Rc::clone(table),
            bitmap: guard_bitmap,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn is_pinned(&self, addr: usize) -> bool {
        self.entries.contains_key(&addr)
    }

    pub(crate) fn prune_dead(&mut self, is_live: impl Fn(usize) -> bool) {
        self.entries.retain(|&addr, entry| {
            let live = is_live(addr);
            if !live && let Some((ref bm, off)) = entry.bitmap {
                set_cell_bitmap_bit(bm, off, false);
            }
            live
        });
    }
}

/// RAII guard pinning a heap cell at its current address against moving GC.
///
/// Multiple guards may pin the same cell concurrently (nested/re-entrant pinning); the cell
/// remains immobile across all full, minor, and `move_all` collections until the final guard
/// for that cell is dropped.
pub struct PinGuard {
    cell: CellPtr,
    epoch: u64,
    table: Rc<RefCell<PinTable>>,
    bitmap: Option<(Rc<[Cell<u64>; BITMAP_WORDS]>, usize)>,
}

impl PinGuard {
    /// Returns the pinned cell's stable [`CellPtr`].
    #[must_use]
    pub const fn cell_ptr(&self) -> CellPtr {
        self.cell
    }

    /// Returns the pinned cell's stable byte address.
    #[must_use]
    pub fn addr(&self) -> usize {
        self.cell.addr()
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        let mut inner = self.table.borrow_mut();
        let addr = self.cell.addr();
        let remove = if let Some(entry) = inner.entries.get_mut(&addr) {
            if entry.epoch != self.epoch {
                false
            } else if entry.count > 1 {
                entry.count -= 1;
                false
            } else {
                true
            }
        } else {
            false
        };
        if remove {
            inner.entries.remove(&addr);
            if let Some((ref bm, off)) = self.bitmap {
                set_cell_bitmap_bit(bm, off, false);
            }
        }
    }
}

impl fmt::Debug for PinGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinGuard")
            .field("cell", &self.cell)
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct YoungBlockSnapshot {
    has_preexisting_old: bool,
    young_lines_before: usize,
}

pub(crate) fn snapshot_young_blocks(immix: &ImmixSpace) -> BlockMap<YoungBlockSnapshot> {
    let mut out = BlockMap::with_capacity_and_hasher(
        immix.young_blocks().len(),
        crate::immix::BlockAddrBuildHasher,
    );
    for &id in immix.young_blocks() {
        if let Some(block) = immix.blocks.get(&id) {
            out.insert(
                id,
                YoungBlockSnapshot {
                    has_preexisting_old: block.side.has_any_marked(),
                    young_lines_before: block.side.count_young_lines(),
                },
            );
        }
    }
    out
}

pub(crate) fn select_full_candidates(immix: &ImmixSpace, move_all: bool) -> BlockSet {
    if move_all {
        return immix
            .blocks
            .iter()
            .filter(|(_, b)| !b.in_free_pool && b.side.has_any_marked())
            .map(|(&id, _)| id)
            .collect();
    }
    // 每行都可能只有少量存活对象，仍需按标记时累计的实际字节数判断碎片。
    let usable_block_bytes = BLOCK_SIZE - IMMIX_HEADER_BYTES;
    let sparse_byte_limit = usable_block_bytes * 5 / 8;

    let mut live_blocks = 0usize;
    let mut frag = Vec::new();
    for (&id, block) in &immix.blocks {
        if block.in_free_pool {
            continue;
        }
        let (live_lines, holes) = block.side.line_fragmentation();
        if live_lines == 0 {
            continue;
        }
        live_blocks += 1;
        let block_live_bytes = block.side.marked_bytes();
        let sparse_lines = live_lines <= LINES_PER_BLOCK * 3 / 4
            && (holes >= 1 || live_lines <= LINES_PER_BLOCK / 2);
        let sparse_bytes = block_live_bytes > 0 && block_live_bytes <= sparse_byte_limit;
        if sparse_lines || sparse_bytes {
            frag.push((id, live_lines, holes));
        }
    }
    if live_blocks >= 2 && (frag.len() >= 2 || frag.iter().any(|&(_, _, holes)| holes >= 4)) {
        return frag.into_iter().map(|(id, _, _)| id).collect();
    }
    if live_blocks == 1 {
        return frag
            .into_iter()
            .filter(|&(_, live_lines, holes)| live_lines <= LINES_PER_BLOCK / 2 && holes >= 8)
            .map(|(id, _, _)| id)
            .collect();
    }
    BlockSet::default()
}

pub(crate) fn select_minor_candidates(
    live_young: &[CellPtr],
    snapshots: &BlockMap<YoungBlockSnapshot>,
    move_all: bool,
    evacuate_young: bool,
) -> BlockSet {
    if move_all || evacuate_young {
        return live_young
            .iter()
            .map(|cell| BlockAddr::from_addr(cell.addr()))
            .collect();
    }
    let mut line_masks: BlockMap<[u64; 2]> =
        BlockMap::with_capacity_and_hasher(snapshots.len(), crate::immix::BlockAddrBuildHasher);
    for &cell in live_young {
        let id = BlockAddr::from_addr(cell.addr());
        let off = cell.addr() - id.base();
        let size = cell.as_cell_ref().byte_size();
        let mask = line_masks.entry(id).or_insert([0; 2]);
        for line in off / LINE_SIZE..=(off + size - 1) / LINE_SIZE {
            mask[line / 64] |= 1u64 << (line % 64);
        }
    }
    let mut candidates = BlockSet::default();
    for (id, mask) in line_masks {
        let Some(&snap) = snapshots.get(&id) else {
            continue;
        };
        let survived = (mask[0].count_ones() + mask[1].count_ones()) as usize;
        if !snap.has_preexisting_old
            && snap.young_lines_before >= 16
            && survived > 0
            && survived * 2 <= snap.young_lines_before
        {
            candidates.insert(id);
        }
    }
    candidates
}

#[derive(Default)]
struct EvacBump {
    cur_block: Option<BlockAddr>,
    cursor_off: usize,
    evac_blocks: Vec<BlockAddr>,
}

impl EvacBump {
    fn reserve(
        &mut self,
        immix: &mut ImmixSpace,
        owner_slab: GlobalSlabPtr,
        size: usize,
    ) -> (BlockAddr, usize) {
        if let Some(id) = self.cur_block
            && let Some(end) = self.cursor_off.checked_add(size)
            && end <= BLOCK_SIZE
        {
            let off = self.cursor_off;
            self.cursor_off = end;
            return (id, off);
        }
        let id = immix.take_free_block(owner_slab);
        self.evac_blocks.push(id);
        self.cur_block = Some(id);
        self.cursor_off = IMMIX_HEADER_BYTES + size;
        (id, IMMIX_HEADER_BYTES)
    }
}

#[derive(Debug, Default)]
pub(crate) struct EvacSummary {
    pub(crate) moved_objects: u64,
    pub(crate) moved_bytes: usize,
    pub(crate) evac_blocks: Vec<BlockAddr>,
}

pub(crate) fn evacuate_immix_cells(
    immix: &mut ImmixSpace,
    owner_slab: GlobalSlabPtr,
    live_immix: &mut [CellPtr],
    candidates: &BlockSet,
    unmovable: &HashSet<CellPtr>,
    pin_table: &PinTable,
) -> EvacSummary {
    if candidates.is_empty() {
        return EvacSummary::default();
    }
    let mut evac = EvacBump::default();
    let mut touched_sources = BlockSet::default();
    let mut moved_objects = 0u64;
    let mut moved_bytes = 0usize;
    let has_unmovable = !unmovable.is_empty();
    let has_pins = !pin_table.is_empty();

    for slot in live_immix.iter_mut() {
        let old = *slot;
        let src_id = BlockAddr::from_addr(old.addr());
        if !candidates.contains(&src_id)
            || (has_unmovable && unmovable.contains(&old))
            || (has_pins && pin_table.is_pinned(old.addr()))
            || immix
                .side_at(old.addr())
                .is_some_and(|(t, o)| t.is_pinned(o))
        {
            continue;
        }
        let cell_ref = old.as_cell_ref();
        let size = cell_ref.byte_size();
        let has_finalize = immix
            .blocks
            .get(&src_id)
            .expect("evac src block")
            .side
            .has_finalizer(old.addr() - src_id.base());
        let (dst_id, dst_off) = evac.reserve(immix, owner_slab, size);
        debug_assert!(dst_id != src_id && !candidates.contains(&dst_id));

        let dst = immix.blocks.get_mut(&dst_id).expect("evac dst block");
        let new_ptr = relocate_cell_bytes(old, &mut dst.mem, dst_off, size);
        dst.side.record_evacuated(dst_off, size, has_finalize);

        let src = immix.blocks.get_mut(&src_id).expect("evac src block");
        src.side.unmark(old.addr() - src_id.base());
        touched_sources.insert(src_id);

        *slot = new_ptr;
        moved_objects += 1;
        moved_bytes += size;
    }

    for src_id in touched_sources {
        let src = immix.blocks.get_mut(&src_id).expect("touched src block");
        src.rebuild_lines_and_finalizers_from_marks();
    }
    EvacSummary {
        moved_objects,
        moved_bytes,
        evac_blocks: evac.evac_blocks,
    }
}

fn relocate_raw_value_cell(slot: &Cell<RawValue>) {
    let raw = slot.get();
    if let Some(old) = CellPtr::from_gc_raw_value(raw)
        && let Some(new_ptr) = read_forwarding(old)
    {
        slot.set(
            new_ptr
                .to_relocated_raw_value(raw)
                .expect("relocated cell fits in 48-bit aligned RawValue"),
        );
    }
}

pub(crate) fn relocate_visitor_slots(visitor: &Visitor) {
    for slot in &visitor.value_slots {
        let raw = slot.get();
        if let Some(old) = CellPtr::from_gc_raw_value(raw)
            && let Some(new_ptr) = read_forwarding(old)
        {
            slot.set(
                new_ptr
                    .to_relocated_raw_value(raw)
                    .expect("relocated cell fits in 48-bit aligned RawValue"),
            );
        }
    }
    for slot in &visitor.weak_slots {
        if let Some(old) = slot.get()
            && let Some(new_ptr) = read_forwarding(old)
        {
            slot.update(new_ptr);
        }
    }
    for (k, v) in &visitor.ephemeron_slots {
        if let Some(old) = k.get()
            && let Some(new_ptr) = read_forwarding(old)
        {
            k.update(new_ptr);
        }
        if let Some(old) = v.get()
            && let Some(new_ptr) = read_forwarding(old)
        {
            v.update(new_ptr);
        }
    }
    for (k, v, _) in &visitor.ephemeron_value_slots {
        if let Some(old) = k.get()
            && let Some(new_ptr) = read_forwarding(old)
        {
            k.update(new_ptr);
        }
        if let Some(old) = CellPtr::from_gc_raw_value(v.get())
            && let Some(new_ptr) = read_forwarding(old)
        {
            v.update_gc_cell(new_ptr);
        }
    }
}

pub(crate) fn relocate_root_tables(
    scope_arena: &ScopeArena,
    global_table: &GlobalTable,
    global_slab: &GlobalSlab,
    finalization_regs: &mut [(CellPtr, FinalizationToken)],
    weak_owners: &mut [CellPtr],
    weak_owners_set: &mut HashSet<CellPtr>,
) {
    scope_arena.0.visit_active_slots(relocate_raw_value_cell);
    global_table.visit_live_slots(relocate_raw_value_cell);
    global_slab.visit_live_slots(relocate_raw_value_cell);
    global_slab.relocate_weak_slots(read_forwarding);
    for (target, _) in finalization_regs.iter_mut() {
        if let Some(new_ptr) = read_forwarding(*target) {
            *target = new_ptr;
        }
    }
    weak_owners_set.clear();
    for owner in weak_owners.iter_mut() {
        if let Some(new_ptr) = read_forwarding(*owner) {
            *owner = new_ptr;
        }
        weak_owners_set.insert(*owner);
    }
}

pub(crate) fn relocate_cell_list(cells: &[CellPtr], visitor: &mut Visitor) {
    for &cell in cells {
        relocate_heap_shape_header(cell);
        visitor.clear(true);
        let r = cell.as_cell_ref();
        (r.kind().trace)(r, visitor);
        relocate_visitor_slots(visitor);
    }
}

#[cfg(test)]
pub(crate) fn assert_marked_bytes(immix: &ImmixSpace, live_immix: &[CellPtr]) {
    // 仅在测试中重放原选块算法的逐对象汇总，同时核对迁移源和目标。
    let mut expected = BlockMap::<usize>::default();
    for &cell in live_immix {
        let id = BlockAddr::from_addr(cell.addr());
        *expected.entry(id).or_default() += cell.as_cell_ref().byte_size();
    }
    for (&id, block) in &immix.blocks {
        let bytes = expected.remove(&id).unwrap_or_default();
        assert_eq!(block.side.marked_bytes(), bytes, "block {id:?}");
    }
    assert!(expected.is_empty());
}

#[test]
fn full_candidates_use_marked_bytes_for_dense_lines() {
    use crate::immix::ImmixMarkResult;

    let slab = Box::<GlobalSlab>::default();
    let mut space = ImmixSpace::default();
    let mut expected = BlockSet::default();
    // 128 行各存活 160 字节，末行缩短后分别落在 20,470 字节阈值两侧。
    for last in [144, 144, 152] {
        let id = space.take_free_block(slab.owner_ptr());
        for line in 0..LINES_PER_BLOCK {
            let offset = line * LINE_SIZE + IMMIX_HEADER_BYTES;
            let size = if line + 1 == LINES_PER_BLOCK {
                last
            } else {
                160
            };
            space.blocks[&id].side.record_alloc(offset, size, false);
            let addr = id.base() + offset;
            assert_eq!(
                space.mark_with_size_status(addr, || size),
                ImmixMarkResult::MarkedNew(size)
            );
            assert_eq!(
                space.mark_with_size_status(addr, || panic!("duplicate mark")),
                ImmixMarkResult::AlreadyMarked
            );
        }
        let side = &space.blocks[&id].side;
        assert_eq!(side.line_fragmentation(), (LINES_PER_BLOCK, 0));
        assert_eq!(side.marked_bytes(), 127 * 160 + last);
        if last == 144 {
            expected.insert(id);
        }
    }
    assert_eq!(select_full_candidates(&space, false), expected);
    assert_eq!(select_full_candidates(&space, true).len(), 3);
    space.prepare_gc();
    assert!(space.blocks.values().all(|b| b.side.marked_bytes() == 0));
    assert!(select_full_candidates(&space, false).is_empty());
}
