//! 直接布局和页面布局提供器使用相同的离线样本、尺寸与预热顺序。

pub type Size = (f32, f32);
pub const SCENES: [&str; 4] = ["width", "height", "both", "breakpoint"];
pub const VERIFY: [Size; 7] = [
    (960., 660.),
    (961., 660.),
    (961., 665.),
    (961., 670.),
    (961., 669.),
    (740., 711.),
    (965., 700.),
];
pub const ROUTES: [&[Size]; 2] = [
    &[
        (740., 660.),
        (767., 660.),
        (768., 660.),
        (769., 660.),
        (975., 660.),
        (975., 695.),
        (1011., 695.),
        (1012., 695.),
        (1013., 695.),
        (1190., 748.),
        (1279., 748.),
        (1280., 748.),
        (1281., 748.),
        (1366., 768.),
    ],
    &[(740., 660.), (975., 660.)],
];

pub fn steps(route: &[Size]) -> impl Iterator<Item = (&'static str, Size, Size)> + Clone {
    route
        .windows(2)
        .map(|pair| ("first", pair[0], pair[1]))
        .chain(
            route
                .windows(2)
                .rev()
                .map(|pair| ("return", pair[1], pair[0])),
        )
}

pub fn sizes(name: &str) -> impl Iterator<Item = Size> {
    (0..34).map(move |i| {
        let d = (i % 16) as f32;
        match name {
            "width" => (960. + d, 660.),
            "height" => (960., 660. + d),
            "both" => (960. + d, 660. + d),
            "breakpoint" => (if i % 2 == 0 { 740. } else { 975. }, 660.),
            _ => unreachable!(),
        }
    })
}

pub fn cards() -> String {
    let mut page = String::from(
        r"<style>
        body {margin: 0; font: 15px sans-serif}
        main {display: flex; flex-wrap: wrap; padding: 42px 6vw; gap: 8px}
        article {box-sizing: border-box; padding: 10px 15px; width: calc(33.33% - 8px)}
        b {display: block}
        @media (max-width: 830px) { article {width: calc(50% - 8px)} }
        </style><main>",
    );
    for i in 1..=600 {
        page.push_str(&format!(
            "<article><b>Web layout {i}</b>Resize preview</article>"
        ));
    }
    page.push_str("</main>");
    page
}

pub fn run(allow_mutations: bool, measure: fn(&str, bool, bool, bool)) {
    let mut args = std::env::args_os().skip(1);
    let mut verify = false;
    let mut mutate = false;
    let mut sweep_sizes = false;
    let mut fragment = None;
    let mut trace = None;
    while let Some(arg) = args.next() {
        if arg == "--verify" {
            verify = true;
        } else if arg == "--mutate" {
            assert!(allow_mutations, "mutations require viewport_bench");
            mutate = true;
        } else if arg == "--sweep" {
            sweep_sizes = true;
        } else if arg == "--trace" {
            trace = Some(args.next().expect("trace path"));
        } else {
            assert!(fragment.is_none(), "only one HTML fragment is accepted");
            fragment = Some(arg);
        }
    }
    assert!(
        !(mutate && sweep_sizes),
        "--mutate and --sweep are exclusive"
    );
    let html = fragment.map_or_else(cards, |path| {
        std::fs::read_to_string(path).expect("read local HTML fragment")
    });
    if let Some(path) = trace {
        verve_layout::trace::start_new(std::path::Path::new(&path)).expect("create new trace");
    }
    const STACK: usize = 64 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            measure(&html, verify, mutate, sweep_sizes);
        })
        .expect("page thread")
        .join()
        .expect("benchmark");
    verve_layout::trace::finish();
}
