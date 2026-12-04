struct JsValue;

#[derive(boa_heap::Trace)]
struct BadCell {
    val: JsValue,
}

fn main() {}
