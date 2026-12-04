use core::mem::size_of;
use boa_heap::{CellHeader, CellKind, CellShape, Heap, HeapCell, SizeRule};

#[repr(C)]
struct Node {
    header: CellHeader,
    id: u64,
}

impl HeapCell for Node {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

static KIND: CellKind = CellKind {
    name: "Node",
    size: SizeRule::Fixed(size_of::<Node>()),
    trace: |_, _| {},
    finalize: None, type_id: boa_heap::untyped_cell_type_id,
};
static SHAPE: CellShape = CellShape { kind: &KIND };

fn main() {
    let mut heap = Heap::new();
    let _escaped = heap.scope(|heap, scope| {
        heap.alloc(
            scope,
            &SHAPE,
            Node {
                header: CellHeader::new(&SHAPE),
                id: 1,
            },
        )
    });
}
