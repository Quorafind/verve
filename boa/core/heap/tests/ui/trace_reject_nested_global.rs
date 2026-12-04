use boa_heap::{CellHeader, Global, GlobalValue, HeapCell};

struct JsObject;

#[repr(C)]
struct Node {
    header: CellHeader,
}

impl HeapCell for Node {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

#[derive(boa_heap::Trace)]
struct BadNested {
    opt_global: Option<Global<Node>>,
    vec_obj: Vec<JsObject>,
    #[boa_heap(ignore)]
    ignored_global_val: GlobalValue,
}

fn main() {}
