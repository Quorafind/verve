struct JsValue;

#[derive(boa_heap::Trace)]
#[boa_heap(empty)]
struct BadEmptyCell {
    val: JsValue,
}

fn main() {}
