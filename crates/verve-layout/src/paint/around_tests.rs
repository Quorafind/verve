use super::{Painter, Text, around};
use crate::{HeadlessMeasurer, LayoutEngine};
use std::sync::Arc;

#[test]
fn cached_around_matches_direct_walk_across_branches_and_clips() {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(check_branches)
        .expect("spawn layout test")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn check_branches() {
    let mut runtime = verve::Runtime::new();
    let document =
        verve_dom::install(&mut runtime, verve_dom::Options::default()).expect("document");
    runtime
        .eval(
            r#"document.body.innerHTML = `
            <main style="overflow:auto;width:220px;height:80px">
              <section><div><p id="first">first</p></div></section>
              <section><div><p id="second">second</p></div></section>
              <section style="overflow:hidden;height:20px">
                <div><p id="nested">clipped</p></div>
              </section>
              <section style="clip-path:inset(3px)"><div>clip</div></section>
              <aside style="position:sticky;top:0"><div>sticky</div></aside>
              <aside style="position:fixed;top:30px"><div>fixed</div></aside>
              <fieldset style="overflow:hidden"><legend>legend</legend><div>field</div></fieldset>
              <div style="height:500px"></div>
            </main>`"#,
        )
        .expect("install page");
    let update = document.update();
    let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    engine.update(&update.snapshot, &update.changes);
    let state = engine.state.as_ref().expect("layout");
    let tree = &state.tree;
    let text = Text {
        measurer: &*engine.measurer,
        snapshot: &state.snapshot,
        selection: &Default::default(),
        caret: None,
    };
    let mut painter = Painter::new(
        tree,
        &state.laid,
        &state.painted,
        &text,
        state.drawings.as_ref().expect("drawings"),
        None,
        None,
    );
    let dom = document.dom();
    let [first, second, nested] = ["#first", "#second", "#nested"].map(|selector| {
        let id = dom.query(dom.document, selector).expect("paragraph");
        tree.boxes.iter().position(|b| b.node == id).expect("box")
    });
    assert!(painter.fill_around_of(first));
    let (a, outer) = painter.cached_parent.unwrap();
    assert!(painter.fill_around_of(second));
    let (b, other) = painter.cached_parent.unwrap();
    assert_ne!(a, b);
    assert_eq!(outer, other);
    assert!(painter.fill_around_of(nested));
    assert_ne!(outer, painter.cached_parent.unwrap().1);

    let indices = 0..tree.boxes.len();
    for i in indices.clone().chain(indices.rev()) {
        let expected = around(tree, &state.laid, &state.painted, i);
        let actual = if painter.fill_around_of(i) {
            &painter.cached_parent_around
        } else {
            &painter.around_buf
        };
        assert_eq!(actual, &expected, "box {i}");
    }
}
