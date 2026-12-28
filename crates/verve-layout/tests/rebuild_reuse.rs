//! DOM 结构变化后，未变化的分支可以保留盒和求解结果。

mod common;

use common::incremental::{Tables, carets_agree, engine, run, same, wheel_agrees};
use common::{Laid, lay_out, on_page};
use verve_dom::Changes;
use verve_layout::UpdateStats;

/// 以同一份快照从零求解。脚本读几何时还未生成绘制列表，两个阶段分别核对。
fn check(page: &mut Laid, script: &str) -> (UpdateStats, usize) {
    check_with_changes(page, script, |_| {})
}

fn check_with_changes(
    page: &mut Laid,
    script: &str,
    adjust: impl FnOnce(&mut Changes),
) -> (UpdateStats, usize) {
    run(&mut page.runtime, script);
    let mut update = page.document.update();
    adjust(&mut update.changes);
    let mut fresh = engine();
    let cold = fresh.update_with_stats(&update.snapshot, &Changes::default());
    let stats = page
        .engine
        .update_geometry(&update.snapshot, &update.changes);
    Tables::of(&page.engine)
        .agree(&fresh)
        .unwrap_or_else(|why| panic!("before paint {script}: {why}"));
    let _ = page.engine.ensure_display_list();
    same(&page.engine, &fresh)
        .and_then(|()| carets_agree(&page.document, &page.engine, &fresh))
        .and_then(|()| wheel_agrees(&page.engine))
        .unwrap_or_else(|why| panic!("after paint {script}: {why}"));
    for (x, y) in [(10., 10.), (26., 50.), (140., 72.), (21., 325.)] {
        assert_eq!(page.engine.hit_test(x, y), fresh.hit_test(x, y), "{script}");
    }
    page.snapshot = update.snapshot;
    (stats, cold.relayout_nodes)
}

#[test]
fn uncontained_insert_rebuilds_boxes_without_solving_static_siblings() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>body,p{margin:0} main{width:240px} section{width:340px}
            p{height:22px} main div::before{content:"before"}</style>
            <main><div>first</div></main><section></section>"#,
            "const feed=document.querySelector('main');
             document.querySelector('section').innerHTML='<p>unchanged</p>'.repeat(80)",
        );
        for i in 0..3 {
            let script = format!(
                "{{const row=document.createElement('div');row.textContent='new {i}';
                feed.insertBefore(row,feed.firstChild)}}"
            );
            let (stats, total) = check(&mut page, &script);
            assert!(stats.full && stats.moved, "{stats:?}");
            assert!(stats.relayout_nodes < total / 2, "{stats:?} of {total}");
        }
        check(&mut page, "feed.removeChild(feed.firstChild)");
        check(&mut page, "feed.style.width='96px'");
    });
}

#[test]
fn named_slots_rebuild_both_hosts_and_keep_static_siblings() {
    on_page(|| {
        let mut page = lay_out(
            r#"<main><div>feed</div></main>
            <x-one style="display:block"><div id="item" slot="a" style="width:100%">item</div></x-one>
            <section><x-two style="display:contents"></x-two></section><aside></aside>"#,
            r#"const feed=document.querySelector('main'), item=document.getElementById('item'),
                one=document.querySelector('x-one'), two=document.querySelector('x-two');
            const root=one.attachShadow({mode:'open'}), other=two.attachShadow({mode:'open'});
            root.innerHTML='<div style="width:84px;color:red"><slot name="a"><div>fallback</div></slot></div><div style="width:120px;font-size:22px"><slot name="b"></slot></div>';
            other.innerHTML='<div style="width:63px"><slot name="a"></slot></div>';
            const first=root.querySelector('div');
            document.querySelector('aside').innerHTML='<p>unchanged</p>'.repeat(80)"#,
        );
        assert_eq!(page.rect("item")[2], 84.);
        for (script, width) in [
            ("item.setAttribute('slot','b')", Some(120.)),
            ("item.setAttribute('slot','missing')", None),
            ("item.setAttribute('slot','a')", Some(84.)),
            ("root.querySelector('slot').setAttribute('name','b')", None),
            ("item.setAttribute('slot','b')", Some(84.)),
            ("root.appendChild(first)", Some(120.)),
            (
                "item.setAttribute('slot','a'); two.appendChild(item)",
                Some(63.),
            ),
            (
                "one.appendChild(item); item.setAttribute('slot','b')",
                Some(120.),
            ),
        ] {
            let script = format!("{script}; feed.appendChild(document.createElement('div'))");
            let (stats, total) = check(&mut page, &script);
            assert!(
                stats.full && stats.relayout_nodes < total / 2,
                "{script}: {stats:?}"
            );
            assert_eq!(
                page.engine.rect(page.node("item")).map(|r| r.width),
                width,
                "{script}"
            );
        }
    });
}

#[test]
fn manual_and_nested_slot_changes_match_cold_layout() {
    on_page(|| {
        let mut page = lay_out(
            r#"<main><div>feed</div></main><div id="host"><p>assigned</p></div>
            <div id="outer"></div><aside>unchanged</aside>"#,
            r#"const feed=document.querySelector('main'), host=document.getElementById('host');
            const manual=host.attachShadow({mode:'open',slotAssignment:'manual'});
            manual.innerHTML='<slot>fallback</slot>';
            const slot=manual.querySelector('slot');
            const outer=document.getElementById('outer').attachShadow({mode:'open'});
            outer.innerHTML='<div><span>inside</span></div>';
            const nested=outer.querySelector('div').attachShadow({mode:'open'});
            nested.innerHTML='<slot></slot>'"#,
        );
        for script in [
            "slot.assign(host.firstChild)",
            "slot.assign()",
            "nested.querySelector('slot').setAttribute('name','missing')",
            "outer.querySelector('span').setAttribute('slot','missing')",
        ] {
            check(
                &mut page,
                &format!("{script}; feed.appendChild(document.createElement('div'))"),
            );
        }
    });
}

#[test]
fn moving_text_out_of_a_manual_slot_drops_the_old_assignment() {
    on_page(|| {
        let mut page = lay_out(
            r#"<main><div>feed</div></main>
            <div id="a" style="width:96px;line-height:18px">short</div>
            <div id="b"></div><aside>unchanged</aside>"#,
            r#"const feed=document.querySelector('main'), a=document.getElementById('a'),
                b=document.getElementById('b'), t=a.firstChild;
            const manual=a.attachShadow({mode:'open',slotAssignment:'manual'});
            manual.innerHTML='<slot id="manual"><div id="fallback" style="height:33px"></div></slot>';
            manual.querySelector('slot').assign(t);
            b.attachShadow({mode:'open'}).innerHTML='<slot name="other"></slot>'"#,
        );
        let slot = page.node("manual");
        let fallback = page.node("fallback");
        let text = page.snapshot.dom.children(page.node("a"))[0];
        assert_eq!(page.snapshot.dom.flat_children(slot), vec![text]);
        assert!(page.engine.rect(fallback).is_none());
        for script in [
            "b.appendChild(t)",
            "t.data='long text that should never be laid out in the old slot '.repeat(10)",
        ] {
            let script = format!("{script}; feed.appendChild(document.createElement('div'))");
            let (stats, _) = check(&mut page, &script);
            assert!(stats.full, "{stats:?}");
            assert_eq!(page.snapshot.dom.flat_parent(text), None);
            assert_eq!(page.snapshot.dom.flat_children(slot), vec![fallback]);
            assert_eq!(page.rect("fallback")[3], 33.);
            assert_eq!(page.rect("a")[3], 33.);
        }
    });
}

#[test]
fn selected_image_url_and_density_invalidate_only_the_image_branch() {
    on_page(|| {
        let small = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAACCAYAAAB/qH1jAAAAEklEQVR4nGP4z8DwHxkzoAsAAA8hD/EEN8afAAAAAElFTkSuQmCC";
        let large = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAACgAAAAUCAYAAAD/Rn+7AAAAL0lEQVR4nO3OMQ0AAAjAsPk3DSrIOHb0LwPzGXagYEE7ULCgHShY0A4ULGgHCl5biXs6G0TdvUkAAAAASUVORK5CYII=";
        let mut page = lay_out(
            &format!(
                r#"<main><div>feed</div></main><img src="{small}"><img src="{large}">
            <section><img id="photo" style="display:block" srcset="{small} 1x"></section><aside></aside>"#
            ),
            "const feed=document.querySelector('main'), photo=document.getElementById('photo');
             document.querySelector('aside').innerHTML='<p>unchanged</p>'.repeat(80)",
        );
        let photo = page.node("photo");
        assert_eq!(page.rect("photo")[2], 4.);
        for source in [
            Some((large, 1, 40.)),
            Some((large, 2, 20.)),
            None,
            Some((large, 2, 20.)),
            Some((small, 1, 4.)),
        ] {
            let mutation = match source {
                Some((url, density, _)) => {
                    format!("photo.setAttribute('srcset','{url} {density}x')")
                }
                None => "photo.removeAttribute('srcset')".to_owned(),
            };
            let script = format!("{mutation}; feed.appendChild(document.createElement('div'))");
            let before = page.snapshot.clone();
            // 模拟资源独立提交，不能靠 img 属性变更碰巧使该分支失效。
            let (stats, total) = check_with_changes(&mut page, &script, |changes| {
                changes.nodes.retain(|&id| id != photo);
                changes.restyled.retain(|&id| id != photo);
            });
            assert!(stats.full && stats.relayout_nodes < total / 2, "{stats:?}");
            let selected = page.snapshot.image_sources.get(&photo);
            assert_eq!(
                selected.map(|(url, density)| (url.as_str(), *density)),
                source.map(|(url, density, _)| (url, density as f32))
            );
            if let Some((_, _, width)) = source {
                assert_eq!(page.rect("photo")[2], width);
            } else {
                // 两个资源仍在缓存中，但此元素不能沿用已撤销的 2x 来源。
                assert_eq!(before.image_sources[&photo].1, 2.);
                assert_ne!(page.rect("photo")[2], 20.);
            }
            for key in [small, large] {
                assert!(std::sync::Arc::ptr_eq(
                    &before.images[key].bytes,
                    &page.snapshot.images[key].bytes
                ));
            }
        }
    });
}

#[test]
fn inserting_atoms_and_restyling_a_sibling_matches_cold_geometry_and_paint() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
            main, aside { width:130px }
            main.active + aside { font-size:27px; color:green; text-decoration:underline }
            main.active + aside span::before { content:"new prefix" }
            .contents { display:contents }
            .atom { display:inline-block; width:45%; height:18px }
            </style><main>start</main><aside><div class="contents"><span>text wraps here</span>
            <div id="hidden" hidden>hidden</div></div></aside>
            <section>static <i class="atom"></i> tail</section>"#,
            "const feed=document.querySelector('main'), hiddenBox=document.getElementById('hidden')",
        );
        for script in [
            "feed.innerHTML='a<i class=atom>item</i>b'; feed.className='active'",
            "hiddenBox.textContent='longer content'; feed.appendChild(document.createElement('div'))",
            "hiddenBox.hidden=false; feed.className=''; feed.innerHTML='plain'",
            "feed.appendChild(hiddenBox); feed.className='active'",
            "document.querySelector('.contents').appendChild(hiddenBox); hiddenBox.hidden=true",
        ] {
            check(&mut page, script);
        }
    });
}

#[test]
fn hidden_mask_definitions_refresh_unchanged_boxes_and_pseudos() {
    on_page(|| {
        let mut page = lay_out(
            r##"<style>
            #target, #host::before { display:block; width:64px; height:32px;
                background:red; mask-image:url(#m) }
            #host::before { content:"" }
            </style>
            <header><svg style="display:none"><defs>
              <mask id="m" maskUnits="userSpaceOnUse" width="64" height="32">
                <rect width="16" height="16" fill="white"/>
              </mask>
              <mask id="m" maskUnits="userSpaceOnUse" width="64" height="32">
                <rect x="32" width="16" height="16" fill="white"/>
              </mask>
            </defs></svg></header>
            <section><div id="target"></div><div id="host"></div></section>
            <main><div>feed</div></main><aside></aside>"##,
            "const defs=document.querySelector('defs'), feed=document.querySelector('main');
             const a=defs.removeChild(defs.querySelector('mask'));
             const b=defs.removeChild(defs.querySelector('mask'));
             document.querySelector('aside').innerHTML='<p>unchanged</p>'.repeat(80)",
        );
        let mut previous = None;
        for (script, visible) in [
            ("defs.appendChild(a)", true),
            ("defs.insertBefore(b,a)", true),
            ("defs.appendChild(b)", true),
            ("defs.removeChild(a)", true),
            ("defs.removeChild(b)", false),
        ] {
            let script = format!("{script}; feed.appendChild(document.createElement('div'))");
            let (stats, total) = check(&mut page, &script);
            assert!(
                stats.full && stats.relayout_nodes < total / 2,
                "{script}: {stats:?}"
            );
            let list = page.list();
            let current = list
                .vectors
                .iter()
                .find(|v| String::from_utf8_lossy(&v.source).contains("url(#m)"))
                .map(|v| verve_layout::rasterize_svg(&v.source, 64, 32).expect("mask pixels"));
            assert_eq!(current.is_some(), visible, "{script}");
            if visible {
                let count = list
                    .items
                    .iter()
                    .filter(|item| matches!(item, verve_layout::PaintItem::PushMask(_)))
                    .count();
                assert_eq!(count, 2, "ordinary and generated boxes: {script}");
            }
            assert!(current != previous, "{script}");
            previous = current;
        }
    });
}

#[test]
fn shrinking_the_tree_or_adding_a_float_discards_the_solver() {
    on_page(|| {
        let mut page = lay_out(
            "<main></main><aside>static</aside>",
            "const feed=document.querySelector('main');
             feed.innerHTML='<div>long list</div>'.repeat(80)",
        );
        for script in [
            "feed.innerHTML='<div>only one left</div>'",
            "feed.innerHTML='<div style=\"float:left;width:52px\">float</div><p>wrapped text</p>'",
        ] {
            let (stats, total) = check(&mut page, script);
            assert!(stats.full, "{stats:?}");
            assert_eq!(stats.relayout_nodes, total);
        }
    });
}

#[test]
fn reversing_parent_and_child_reuses_the_solver_for_static_siblings() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>body,p{margin:0} main{width:320px} p{height:22px}
            #a{width:80%;padding:5px} #b{width:60%;padding:3px}</style>
            <main><div id="a"><div id="b">nested text that wraps</div></div></main>
            <section></section>"#,
            "const host=document.querySelector('main'),a=document.getElementById('a'),
             b=document.getElementById('b');
             document.querySelector('section').innerHTML='<p>unchanged</p>'.repeat(80)",
        );
        // 两步移动合为一次快照更新，旧父子边与新父子边方向相反。
        for script in [
            "host.appendChild(b); b.appendChild(a)",
            "host.appendChild(a); a.appendChild(b)",
        ] {
            let (stats, total) = check(&mut page, script);
            assert!(stats.full && stats.moved, "{script}: {stats:?}");
            assert!(
                (1..total / 2).contains(&stats.relayout_nodes),
                "{script}: {stats:?} of {total}"
            );
        }
    });
}

#[test]
fn moving_ancestors_and_replacing_generated_content_matches_a_fresh_tree() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
            body{margin:0} main{position:relative;width:230px}
            #outer{position:relative;padding:7px} #inner{width:75%}
            #outer::before{content:"first";display:block}
            #outer.alt::before{content:"different wrapping content";display:block}
            span{position:absolute;top:12px;left:11px}
            </style><main><div id="outer">prefix<div id="inner">text<span>pin</span></div>
            suffix</div></main><aside>after</aside>"#,
            "const host=document.querySelector('main'),a=document.getElementById('outer'),
             b=document.getElementById('inner')",
        );
        for script in [
            "host.appendChild(b); b.appendChild(a)",
            "a.className='alt'; b.firstChild.nodeValue='a much longer text that wraps'",
            "a.style.width='calc(100% - 22px)'; a.appendChild(document.createElement('p'))",
            "host.appendChild(a); a.appendChild(b); a.className=''",
            "b.innerHTML='x<div>inserted block</div>tail'; host.style.width='104px'",
            "a.style.display='contents'; b.appendChild(document.createElement('div'))",
            "a.style.display='block'; b.innerHTML='<i>back to inline</i>'",
        ] {
            check(&mut page, script);
        }
        page.document.set_viewport(&mut page.runtime, 560., 340.);
        check(&mut page, "");
    });
}
