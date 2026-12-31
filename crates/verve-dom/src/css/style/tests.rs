use super::*;

fn theme() -> Style {
    let mut style = Style::new();
    for i in 0..16 {
        style.insert(format!("--theme-{i}"), i.to_string());
    }
    style
}

#[test]
fn rebase_shares_only_local_values_and_preserves_hot_summary() {
    let previous = theme();
    let mut parent = theme();
    parent.insert("--theme-1".into(), "new".into());
    parent.insert("--extra".into(), "yes".into());
    let mut local = previous.clone();
    local.insert("--local".into(), "a".into());
    local.insert("--theme-2".into(), "override".into());
    local.remove("--theme-3");
    local.intern_customs(&mut CustomsPool::default());
    let names = FxHashSet::from_iter(["--theme-1".to_owned(), "--extra".to_owned()]);
    let pair = (previous.custom_key(), parent.custom_key());
    let known = FxHashMap::from_iter([(pair, true)]);
    assert!(previous.covered_changes(&parent, &names, &FxHashMap::default()));
    let _ = parent.content_hash();
    let mut rebased = local
        .rebase_with_coverage(&previous, &parent, &names, Some(&known))
        .unwrap();
    let original = local.custom.as_ref().unwrap();
    let moved = rebased.custom.as_ref().unwrap();
    assert!(std::ptr::eq(&*original.own, &*moved.own));
    assert!(Arc::ptr_eq(
        moved.parent.as_ref().unwrap(),
        parent.custom.as_ref().unwrap()
    ));
    let mut expected = parent.clone();
    expected.insert("--local".into(), "a".into());
    expected.insert("--theme-2".into(), "override".into());
    expected.remove("--theme-3");
    assert_eq!(
        moved.summary.get().copied(),
        Some(expected.custom.as_ref().unwrap().summary())
    );
    assert_eq!(rebased, expected);
    rebased.get_mut("--local").unwrap().push('b');
    rebased.remove("--theme-2");
    rebased.insert("--theme-3".into(), "restored".into());
    assert_eq!(local.get("--local").unwrap(), "a");
    assert_eq!(local.get("--theme-2").unwrap(), "override");
    assert!(local.get("--theme-3").is_none());
    assert_ne!(rebased.content_hash(), expected.content_hash());
}

#[test]
fn rebase_never_preheats_or_guesses_a_summary() {
    let previous = theme();
    let mut parent = theme();
    parent.remove("--theme-1");
    let mut local = previous.clone();
    local.insert("--local".into(), "a".into());
    let mut names = FxHashSet::from_iter(["--theme-1".to_owned()]);
    let pair = (previous.custom_key(), parent.custom_key());
    let mut known = FxHashMap::from_iter([(pair, true)]);
    let cold = local
        .rebase_with_coverage(&previous, &parent, &names, Some(&known))
        .unwrap();
    for style in [&local, &parent, &cold] {
        assert!(style.custom.as_ref().unwrap().summary.get().is_none());
    }
    let _ = local.content_hash();
    let _ = parent.content_hash();
    known.insert(pair, false);
    let uncertain = local
        .rebase_with_coverage(&previous, &parent, &names, Some(&known))
        .unwrap();
    assert!(uncertain.custom.as_ref().unwrap().summary.get().is_none());
    assert_eq!(uncertain, cold);
    names.insert("--local".into());
    assert!(local.rebase_customs(&previous, &parent, &names).is_none());
}

#[test]
fn verified_parent_pair_skips_large_themes_at_different_depths() {
    let theme = || {
        let mut style = Style::new();
        for i in 0..512 {
            style.insert(format!("--var-{i}"), "1".into());
        }
        style
    };
    let a = theme();
    let base = theme();
    let mut b = base.clone();
    b.insert("--var-1".into(), "2".into());
    let mut before = a.clone();
    let mut after = b.clone();
    before.insert("--local".into(), "red".into());
    after.insert("--local".into(), "blue".into());
    for (old, new, from, to) in [(&a, &b, &before, &after), (&b, &a, &after, &before)] {
        let mut known = FxHashMap::default();
        known.insert((old.custom_key(), new.custom_key()), true);
        let mut visits = 0;
        assert!(from.check_custom_layers(to, &known, |_| {
            visits += 1;
            true
        }));
        assert_eq!(visits, 2);
        assert!(!from.covered_changes(to, &FxHashSet::default(), &known));
    }
}

#[test]
fn verified_theme_pair_covers_offset_chains_without_visiting_theme_entries() {
    let mut old = Style::new();
    let mut new = Style::new();
    for i in 0..512 {
        old.insert(format!("--k{i}"), "1".into());
        new.insert(format!("--k{i}"), "1".into());
    }
    let previous = new.clone();
    new.insert("--k1".into(), "2".into());
    let mut local = old.clone();
    local.insert("--extra".into(), "red".into());
    let mut deep = local.clone();
    deep.remove("--k2");
    for (left, right, a, b) in [(&deep, &new, &old, &new), (&new, &deep, &new, &old)] {
        let mut known = FxHashMap::default();
        known.insert((a.custom_key(), b.custom_key()), true);
        let mut count = 0;
        assert!(left.check_custom_layers(right, &known, |_| {
            count += 1;
            true
        }));
        assert_eq!(count, 2);
        let mut names = FxHashSet::default();
        names.insert("--extra".into());
        assert!(!left.covered_changes(right, &names, &known));
        names.insert("--k2".into());
        assert!(left.covered_changes(right, &names, &known));
    }
    assert_eq!(previous.get("--k1").map(String::as_str), Some("1"));
}

#[test]
fn rebasing_customs_shares_ordinary_properties_until_a_write() {
    let mut base = Style::new();
    assert!(base.own().is_empty());
    base.insert("left".into(), "2px".into());
    base.insert("top".into(), "3px".into());
    base.share_own();
    let original_hash = base.content_hash();
    let mut parent = Style::new();
    parent.insert("--theme".into(), "dark".into());
    let mut next = base.replace_customs(&parent);
    assert!(std::ptr::eq(next.own(), base.own()));
    assert!(next.get_mut("right").is_none());
    assert!(next.remove("right").is_none());
    assert!(std::ptr::eq(next.own(), base.own()));
    let previous_hash = next.content_hash();
    next.get_mut("left").expect("left").push('0');
    assert_ne!(previous_hash, next.content_hash());
    assert_eq!(base.get("left").map(String::as_str), Some("2px"));
    let mut copied = base.clone();
    copied.retain_own(|name| name != "top");
    assert_ne!(copied, base);
    assert_eq!(base.len(), 2);
    assert_eq!(base.content_hash(), original_hash);
    let entries: FxHashMap<_, _> = base.clone().into_iter().collect();
    assert_eq!(&entries, base.own());
    base.retain_own(|_| false);
    assert_eq!(base, Style::new());
    assert_eq!(base.content_hash(), Style::new().content_hash());
}

#[test]
fn registered_initials_keep_shared_customs_until_a_real_override() {
    let mut parent = Style::new();
    for i in 0..32 {
        parent.insert(format!("--theme-{i}"), format!("v{i}"));
    }
    parent.insert("--line".into(), "solid".into());
    parent.insert("--accent-color".into(), "currentColor".into());
    parent.clear_touched();
    let before = parent.content_hash();
    let mut child = parent.inherit_from();
    child.seed_registered("--line", false, Some("solid"));
    child.seed_registered("--accent-color", false, Some("currentColor"));
    child.seed_registered("--theme-0", true, Some("initial"));
    child.seed_registered("--absent", false, None);
    assert!(matches!((&parent.custom, &child.custom),
            (Some(a), Some(b)) if Arc::ptr_eq(a, b)));
    assert_eq!(child.touched(), ["--line", "--accent-color"]);
    assert_eq!(child.content_hash(), before);
    child.seed_registered("--theme-1", false, Some("replacement"));
    child.seed_registered("--theme-2", false, None);
    child.seed_registered("--absent", true, Some("fallback"));
    assert_eq!(child.get("--theme-0").map(String::as_str), Some("v0"));
    assert_eq!(
        child.get("--theme-1").map(String::as_str),
        Some("replacement")
    );
    assert_eq!(child.get("--theme-2"), None);
    assert_eq!(child.get("--absent").map(String::as_str), Some("fallback"));
    assert_ne!(child.content_hash(), before);
    assert_eq!(parent.content_hash(), before);
    assert!(parent.touched().is_empty());
}

#[test]
fn registered_override_detaches_the_only_owner_from_interned_customs() {
    let mut pool = CustomsPool::default();
    let mut style = Style::new();
    style.insert("--line".into(), "solid".into());
    style.intern_customs(&mut pool);
    let old = style.content_hash();
    style.seed_registered("--line", false, Some("dotted"));
    assert_eq!(style.get("--line").map(String::as_str), Some("dotted"));
    assert_ne!(old, style.content_hash());
}

#[test]
fn inherited_cow_shares_parent_and_forks_on_override() {
    let mut parent = Style::new();
    parent.insert("color".into(), "rgb(1, 2, 3)".into());
    parent.insert("font-size".into(), "14px".into());
    parent.insert("padding-left".into(), "8px".into());

    let mut child = parent.inherit_from();
    assert!(child.shares_inherited_with(&parent));
    assert_eq!(child.get("color").map(String::as_str), Some("rgb(1, 2, 3)"));
    assert_eq!(child.get("padding-left"), None);

    // Inserting the same inherited value keeps sharing the parent Arc.
    child.insert("color".into(), "rgb(1, 2, 3)".into());
    assert!(child.shares_inherited_with(&parent));

    // Non-inherited own property keeps sharing the parent inherited Arc.
    child.insert("margin-top".into(), "4px".into());
    assert!(child.shares_inherited_with(&parent));

    // Overriding an inherited property forks COW without affecting parent.
    child.insert("color".into(), "rgb(9, 8, 7)".into());
    assert!(!child.shares_inherited_with(&parent));
    assert_eq!(
        parent.get("color").map(String::as_str),
        Some("rgb(1, 2, 3)")
    );
    assert_eq!(child.get("color").map(String::as_str), Some("rgb(9, 8, 7)"));
    assert_eq!(child.get("font-size").map(String::as_str), Some("14px"));
}

#[test]
fn custom_overlay_chain_matches_flat_style_across_overrides_tombstones_and_flatten() {
    let mut root = Style::new();
    for i in 0..24 {
        root.insert(format!("--v{i}"), format!("val-{i}"));
    }
    root.insert("color".into(), "rgb(1, 2, 3)".into());

    // Share `root`'s custom map across a chain deeper than MAX_OVERLAY_DEPTH.
    let mut cur = root.inherit_from();
    let _keep_root_shared = root.clone();

    let mut expected = HashMap::new();
    for i in 0..24 {
        expected.insert(format!("--v{i}"), format!("val-{i}"));
    }
    for step in 0..=(MAX_OVERLAY_DEPTH as usize + 2) {
        let mut next = cur.inherit_from();
        let _keep_parent_shared = cur.clone();

        let k_override = format!("--v{}", step % 24);
        let v_override = format!("step-{step}");
        next.insert(k_override.clone(), v_override.clone());
        expected.insert(k_override, v_override);

        let k_remove = format!("--v{}", (step + 5) % 24);
        let removed = next.remove(&k_remove);
        assert_eq!(removed, expected.remove(&k_remove));

        let k_new = format!("--extra-{step}");
        next.insert(k_new.clone(), format!("e-{step}"));
        expected.insert(k_new, format!("e-{step}"));

        let mut flat = Style::new();
        flat.insert("color".into(), "rgb(1, 2, 3)".into());
        for (k, v) in &expected {
            flat.insert(k.clone(), v.clone());
        }

        assert_eq!(next.len(), flat.len());
        assert_eq!(next.content_hash(), flat.content_hash());
        assert_eq!(next, flat);
        assert_eq!(flat, next);
        assert!(next.same_customs(&flat));
        for (k, v) in &expected {
            assert_eq!(next.get(k), Some(v));
        }
        assert_eq!(next.get(&k_remove), None);

        cur = next;
    }

    // Re-inserting a tombstoned key and mutating via `get_mut` must keep hash/equality exact.
    let mut edited = cur.inherit_from();
    let _keep_cur = cur.clone();
    edited.insert("--v0".into(), "restored".into());
    expected.insert("--v0".into(), "restored".into());
    if let Some(slot) = edited.get_mut("--v1") {
        slot.push_str("-mut");
        expected.get_mut("--v1").unwrap().push_str("-mut");
    }
    let mut flat = Style::new();
    flat.insert("color".into(), "rgb(1, 2, 3)".into());
    for (k, v) in &expected {
        flat.insert(k.clone(), v.clone());
    }
    assert_eq!(edited.content_hash(), flat.content_hash());
    assert_eq!(edited, flat);

    // Interning an identically-valued freshly constructed custom map reuses the same Arc.
    let mut pool = CustomsPool::default();
    let mut first = flat.clone();
    first.intern_customs(&mut pool);
    let mut rebuilt = Style::new();
    rebuilt.insert("color".into(), "rgb(1, 2, 3)".into());
    for (k, v) in &expected {
        rebuilt.insert(k.clone(), v.clone());
    }
    rebuilt.intern_customs(&mut pool);
    assert!(Arc::ptr_eq(
        first.custom.as_ref().unwrap(),
        rebuilt.custom.as_ref().unwrap()
    ));
}
