//! 直接调用未归一化的 Taffy 求解，确认落在同一测量键的每个请求
//! 在尺寸、基线、折叠外边距上完全等价。不能用两次有缓存的调用互证。
use super::*;
use taffy::{RequestedAxis, SizingMode};

fn text(
    known: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    _: NodeId,
    _: Option<&mut ()>,
    _: &Style,
    _: &[taffy::FloatBand],
    _: RunMode,
) -> LeafOutput {
    let width = known.width.unwrap_or(match available.width {
        AvailableSpace::MinContent => 31.,
        AvailableSpace::MaxContent => 119.,
        AvailableSpace::Definite(w) => w.clamp(31., 119.),
    });
    let height = known.height.unwrap_or(if width < 86. { 33. } else { 16. });
    let mut result = LeafOutput::from_size(Size { width, height });
    result.first_baselines.y = Some(11.);
    result.last_baselines.y = Some(height - 5.);
    result
}

fn requests() -> Vec<LayoutInput> {
    use AvailableSpace::{Definite, MaxContent, MinContent};
    let mut inputs = Vec::new();
    for (width, height) in [
        (None, None),
        (Some(71.), None),
        (None, Some(41.)),
        (Some(152.), Some(32.)),
    ] {
        for (w, h) in [
            (None, None),
            (Some(123.), Some(82.)),
            (Some(400.), Some(200.)),
        ] {
            for (x, y) in [
                (MaxContent, MinContent),
                (MaxContent, MaxContent),
                (MinContent, MaxContent),
                (Definite(99.), MinContent),
                (Definite(99.), MaxContent),
                (Definite(99.), Definite(53.)),
                (Definite(200.), Definite(34.)),
            ] {
                for sizing_mode in [
                    SizingMode::ContentSize,
                    SizingMode::ContentSizeIndefiniteHeight,
                    SizingMode::InherentSize,
                ] {
                    for axis in [
                        RequestedAxis::Both,
                        RequestedAxis::Horizontal,
                        RequestedAxis::Vertical,
                    ] {
                        for margins in [Line::FALSE, Line::TRUE] {
                            inputs.push(LayoutInput {
                                run_mode: RunMode::ComputeSize,
                                axis,
                                sizing_mode,
                                known_dimensions: Size { width, height },
                                parent_size: Size {
                                    width: w,
                                    height: h,
                                },
                                available_space: Size {
                                    width: x,
                                    height: y,
                                },
                                vertical_margins_are_collapsible: margins,
                            });
                        }
                    }
                }
            }
        }
    }
    inputs
}

fn variants(display: Display) -> Vec<Style> {
    let base = Style {
        display,
        ..Style::default()
    };
    let mut styles = vec![base.clone(); 6];
    styles[1].size.width = Dimension::length(91.);
    styles[1].min_size.width = Dimension::percent(0.5);
    styles[1].max_size.height = Dimension::length(50.);
    styles[2].size.height = Dimension::length(34.);
    styles[2].size.width = Dimension::percent(0.8);
    styles[2].padding.top = LengthPercentage::percent(0.07);
    styles[3].aspect_ratio = Some(2.);
    styles[3].min_size.height = Dimension::percent(0.2);
    styles[4].min_size.width = Dimension::length(102.);
    styles[4].max_size.width = Dimension::length(81.);
    styles[4].flex_direction = taffy::FlexDirection::Column;
    styles[5].size.height = Dimension::percent(0.4);
    styles[5].aspect_ratio = Some(1.2);
    styles[5].flex_wrap = taffy::FlexWrap::Wrap;
    styles
}

fn probe_key(style: &Style, container: bool, input: LayoutInput) -> [u32; 7] {
    let input = dependencies::Dependencies::read(style).key(input, style, container, !container);
    let key = CacheKey::from_input(&input);
    [
        key.kd_w,
        key.kd_h,
        key.parent_w,
        key.parent_h,
        available_space_cache_key(input.available_space.width),
        available_space_cache_key(input.available_space.height),
        u32::from(dependencies::modes(&input, false)),
    ]
}

fn verify(style: Style, container: bool, inputs: &[LayoutInput]) {
    let mut tree = LayoutTree::<()>::with_capacity(3);
    let style = Rc::new(style);
    let root = if container {
        let child = Rc::new(Style {
            display: Display::Block,
            ..Style::default()
        });
        let a = tree.new_leaf_with_context(child, ()).unwrap();
        let mut relative = Style {
            display: Display::Block,
            ..Style::default()
        };
        relative.size.height = Dimension::percent(0.7);
        relative.margin.top = LengthPercentageAuto::length(5.);
        let b = tree.new_leaf_with_context(Rc::new(relative), ()).unwrap();
        tree.new_with_children(style.clone(), &[a, b]).unwrap()
    } else {
        tree.new_leaf_with_context(style.clone(), ()).unwrap()
    };
    let mut entries = FxHashMap::default();
    for &input in inputs {
        let mut view = LayoutView {
            tree: &mut tree,
            measure_function: text,
            page: false,
            probes: false,
            trial: false,
            measures: FxHashMap::default(),
        };
        let result = view.compute_own(root, input, None);
        let key = probe_key(&style, container, input);
        if let Some((original, expected)) = entries.insert(key, (input, result)) {
            assert_eq!(
                expected, result,
                "container={container} style={style:?}\n{original:?}\n{input:?}"
            );
        }
    }
    assert!(
        entries.len() < inputs.len(),
        "no shared measurements for {:?}",
        style.display
    );
}

#[test]
fn equivalent_constraints_produce_the_same_uncached_answer() {
    let inputs = requests();
    for (display, container) in [
        (Display::Block, false),
        (Display::Block, true),
        (Display::Flex, true),
        (Display::Grid, true),
    ] {
        for style in variants(display) {
            verify(style, container, &inputs);
        }
    }
}

#[test]
fn detached_subtree_does_not_discard_flow_measurements() {
    for display in [Display::Block, Display::Grid, Display::Flex] {
        let mut tree = LayoutTree::<()>::with_capacity(4);
        let leaf = tree.new_leaf(Rc::new(Style::default())).unwrap();
        let popup = tree
            .new_with_children(
                Rc::new(Style {
                    position: Position::Absolute,
                    display: Display::Block,
                    ..Style::default()
                }),
                &[leaf],
            )
            .unwrap();
        let root = tree
            .new_with_children(
                Rc::new(Style {
                    display,
                    ..Style::default()
                }),
                &[popup],
            )
            .unwrap();
        let root_id = usize::from(root);
        tree.page_probes.begin(3);
        let input = LayoutInput {
            run_mode: RunMode::ComputeSize,
            ..LayoutInput::HIDDEN
        };
        let measure = |tree: &mut LayoutTree<()>| {
            let mut view = LayoutView {
                tree,
                page: true,
                probes: true,
                trial: false,
                measures: FxHashMap::default(),
                measure_function: text,
            };
            view.tree.solved = vec![0; 3];
            let result = view.compute_child_layout(root, input);
            (result, view.tree.solved(root))
        };
        let (empty, miss) = measure(&mut tree);
        assert!(miss);
        tree.mark_dirty(leaf).unwrap();
        assert_eq!(measure(&mut tree), (empty, false), "{display:?}");
        let mut style = tree.style(popup).unwrap().clone();
        style.size.width = Dimension::length(111.);
        style.size.height = Dimension::length(41.);
        tree.set_style(popup, style.clone()).unwrap();
        assert_eq!(measure(&mut tree), (empty, false), "{display:?}");
        let room = Size {
            width: AvailableSpace::Definite(150.),
            height: AvailableSpace::Definite(80.),
        };
        tree.compute_layout_with_measure(root, room, MeasureScope::Page, text)
            .unwrap();
        assert_eq!(tree.layout(popup).unwrap().size.width, 111.);
        style.size.width = Dimension::length(121.);
        tree.set_style(popup, style.clone()).unwrap();
        assert!(tree.nodes[root_id].cache.is_empty());
        tree.compute_layout_with_measure(root, room, MeasureScope::Page, text)
            .unwrap();
        assert_eq!(tree.layout(popup).unwrap().size.width, 121.);
        style.position = Position::Relative;
        tree.set_style(popup, style.clone()).unwrap();
        let (flow, miss) = measure(&mut tree);
        assert!(miss);
        assert_ne!(flow.size, empty.size);
        style.position = Position::Absolute;
        tree.set_style(popup, style).unwrap();
        assert_eq!(measure(&mut tree), (empty, true));
    }
}
