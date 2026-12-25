use super::*;

#[test]
fn node_data_size_stays_compact() {
    assert!(
        std::mem::size_of::<NodeData>() <= 176,
        "NodeData grew to {} bytes",
        std::mem::size_of::<NodeData>()
    );
}

#[test]
fn style_pool_deduplicates_identical_styles() {
    let mut pool = StylePool::default();
    let a = pool.intern_ref(&Style::default());
    let b = pool.intern_ref(&Style::default());
    assert!(Rc::ptr_eq(&a, &b));

    let other = Style {
        display: Display::Block,
        ..Style::default()
    };
    let c = pool.intern_ref(&other);
    assert!(!Rc::ptr_eq(&a, &c));
    let d = pool.intern_rc(Rc::new(other));
    assert!(Rc::ptr_eq(&c, &d));
}

#[test]
fn style_pool_resists_aba_address_reuse_across_temporary_rcs() {
    let mut pool = StylePool::default();
    let abs_style = Style {
        display: Display::Block,
        position: Position::Absolute,
        size: Size {
            width: Dimension::percent(1.0),
            height: Dimension::auto(),
        },
        ..Style::default()
    };
    let info_style = Style {
        display: Display::Block,
        position: Position::Relative,
        margin: Rect {
            left: LengthPercentageAuto::length(10.0),
            right: LengthPercentageAuto::length(0.0),
            top: LengthPercentageAuto::length(0.0),
            bottom: LengthPercentageAuto::length(0.0),
        },
        ..Style::default()
    };

    // 预先将 `abs_style` 放入池中作为 canonical，随后反复用临时 `Rc` 命中它再立即释放，
    // 迫使分配器把刚释放的 `RcBox` 地址复用于随后分配的 `info_style`。
    let abs_canonical = pool.intern_owned(abs_style.clone());
    for _ in 0..64 {
        let dup = Rc::new(abs_style.clone());
        let dup_hold = Rc::clone(&dup);
        let got = pool.intern_rc(dup);
        assert!(Rc::ptr_eq(&got, &abs_canonical));
        drop(dup_hold);

        let distinct = Rc::new(info_style.clone());
        let distinct_got = pool.intern_rc(distinct);
        assert_eq!(distinct_got.as_ref(), &info_style);
        assert_ne!(distinct_got.position, Position::Absolute);

        let owned_got = pool.intern_owned(info_style.clone());
        assert_eq!(owned_got.as_ref(), &info_style);
        assert!(Rc::ptr_eq(&distinct_got, &owned_got));
    }
}

#[test]
fn materialize_style_rc_pooled_with_local_calcs_never_aliases_distinct_styles() {
    let mut tree: LayoutTree<()> = LayoutTree::with_capacity(64);
    let mut pool = StylePool::default();
    let calc_a = vec![
        CalcExpr::Linear {
            px: -10.0,
            share: 1.0,
        }
        .non_negative(),
    ];
    let calc_b = vec![
        CalcExpr::Linear {
            px: -151.0,
            share: 1.0,
        }
        .non_negative(),
    ];
    let style_a = Rc::new(Style {
        display: Display::Block,
        position: Position::Absolute,
        size: Size {
            width: Dimension::calc(encode_calc_handle(0)),
            height: Dimension::auto(),
        },
        ..Style::default()
    });
    let style_b = Rc::new(Style {
        display: Display::Block,
        position: Position::Relative,
        size: Size {
            width: Dimension::calc(encode_calc_handle(0)),
            height: Dimension::auto(),
        },
        margin: Rect {
            left: LengthPercentageAuto::length(10.0),
            right: LengthPercentageAuto::length(0.0),
            top: LengthPercentageAuto::length(0.0),
            bottom: LengthPercentageAuto::length(0.0),
        },
        ..Style::default()
    });

    let canon_a = tree.materialize_style_rc_pooled(&style_a, &calc_a, &mut pool);
    let canon_b = tree.materialize_style_rc_pooled(&style_b, &calc_b, &mut pool);
    assert_ne!(canon_a.as_ref(), canon_b.as_ref());
    for _ in 0..64 {
        let got_a = tree.materialize_style_rc_pooled(&style_a, &calc_a, &mut pool);
        let got_b = tree.materialize_style_rc_pooled(&style_b, &calc_b, &mut pool);
        assert!(Rc::ptr_eq(&got_a, &canon_a));
        assert!(Rc::ptr_eq(&got_b, &canon_b));
        assert_eq!(got_b.position, Position::Relative);
        assert_eq!(got_b.margin.left, LengthPercentageAuto::length(10.0));
    }
}

#[test]
fn grid_track_distribution_terminates_on_f32_ulp_rounding() {
    // Reproduces the exact Hacker News comment table f32 pair where `a + (b - a) < b`
    // (47.76185 + (218.84532 - 47.76185) < 218.84532), which trapped upstream taffy 0.13.0
    // in an infinite loop inside `distribute_space_up_to_limits`.
    let mut tree: LayoutTree<(f32, f32)> = LayoutTree::with_capacity(4);
    let leaf_style = Rc::new(Style {
        display: Display::Block,
        ..Style::default()
    });
    let c0 = tree
        .new_leaf_with_context(Rc::clone(&leaf_style), (42.0, 42.0))
        .expect("c0");
    let c1 = tree
        .new_leaf_with_context(Rc::clone(&leaf_style), (16.0, 16.0))
        .expect("c1");
    let c2 = tree
        .new_leaf_with_context(leaf_style, (47.76185_f32, 218.84532_f32))
        .expect("c2");
    let grid_style = Rc::new(Style {
        display: Display::Grid,
        grid_template_columns: vec![
            taffy::GridTemplateComponent::Single(taffy::style_helpers::minmax(
                taffy::style_helpers::min_content(),
                taffy::style_helpers::max_content(),
            )),
            taffy::GridTemplateComponent::Single(taffy::style_helpers::minmax(
                taffy::style_helpers::min_content(),
                taffy::style_helpers::max_content(),
            )),
            taffy::GridTemplateComponent::Single(taffy::style_helpers::auto()),
        ],
        ..Style::default()
    });
    let grid = tree
        .new_with_children(grid_style, &[c0, c1, c2])
        .expect("grid");
    tree.compute_layout_with_measure(
        grid,
        Size {
            width: AvailableSpace::Definite(468.11584),
            height: AvailableSpace::MaxContent,
        },
        |known, available, _, ctx, _, _, _| {
            let (min_w, max_w) = ctx.copied().unwrap_or((0., 0.));
            let width = known.width.unwrap_or(match available.width {
                AvailableSpace::MinContent => min_w,
                AvailableSpace::MaxContent => max_w,
                AvailableSpace::Definite(w) => w.min(max_w).max(min_w),
            });
            taffy::LeafOutput::from_size(Size {
                width,
                height: known.height.unwrap_or(18.0),
            })
        },
    )
    .expect("grid layout must terminate");
    let layout = tree.layout(grid).expect("grid layout");
    assert!(layout.size.width > 200.0);
}

#[test]
fn free_node_reuses_slots_without_growing_table() {
    let mut tree: LayoutTree<()> = LayoutTree::with_capacity(8);
    let style = Rc::new(Style::default());
    let parent = tree.new_leaf(Rc::clone(&style)).expect("parent");
    let kept = tree.new_leaf(Rc::clone(&style)).expect("kept");
    let mut batch = Vec::new();
    for _ in 0..8 {
        batch.push(tree.new_leaf(Rc::clone(&style)).expect("child"));
    }
    tree.set_children(parent, &batch).expect("set initial");
    let peak_after_first = tree.nodes.len();
    for _ in 0..50 {
        tree.set_children(parent, &[]).expect("detach");
        for id in batch.drain(..) {
            tree.free_node(id);
        }
        for _ in 0..8 {
            batch.push(tree.new_leaf(Rc::clone(&style)).expect("reused"));
        }
        tree.set_children(parent, &batch).expect("reattach");
        tree.compact_child_pool_if_needed();
    }
    assert_eq!(tree.nodes.len(), peak_after_first);
    assert!(tree.layout(kept).is_ok());
}
