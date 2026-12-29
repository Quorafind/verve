//! Shadow trees: what is connected in one, the flat tree a drawer walks, slots and their
//! `slotchange`, styles scoped to them, and events that cross them.

use crate::common::{Page, on_page};
use verve_dom::Options;

/// A page with `hosted(light, shadow, init)`: a `<div>` in the body holding `light`, with an
/// open shadow root (unless `init` says otherwise) holding `shadow`.
fn shadow_page() -> Page {
    let mut page = Page::new(Options::default());
    page.eval(
        r#"
        function hosted(light, shadow, init) {
            const host = document.createElement('div');
            host.innerHTML = light;
            document.body.append(host);
            const root = host.attachShadow({ mode: 'open', ...init });
            root.innerHTML = shadow;
            return { host, root };
        }
        "#,
    );
    page
}

#[test]
fn a_shadow_tree_is_connected_and_rooted_at_its_host() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('', '<span id=in>in</span>');
                    const inside = root.getElementById('in');
                    return [
                        host.shadowRoot === root,
                        root.host === host,
                        root.mode,
                        root.delegatesFocus,
                        inside.getRootNode() === root,
                        inside.getRootNode({ composed: true }) === document,
                        inside.isConnected,
                        root.isConnected,
                        document.body.contains(inside),
                        host.querySelector('span') === null,
                        root.querySelectorAll('span').length,
                        inside.assignedSlot === null,
                    ].join(' ');
                })()
                "#
            ),
            "true true open false true true true true true true 1 true"
        );
    });
}

#[test]
fn a_closed_shadow_tree_is_not_handed_out() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('', '<b>x</b>', { mode: 'closed' });
                    let refused = false;
                    try { host.attachShadow({ mode: 'open' }); } catch (e) { refused = e.name === 'NotSupportedError'; }
                    let badMode = false;
                    try { document.createElement('div').attachShadow({}); } catch (e) { badMode = e instanceof TypeError; }
                    return [host.shadowRoot === null, root.host === host, root.mode,
                            host.childNodes.length, refused, badMode].join(' ');
                })()
                "#
            ),
            "true true closed 0 true true"
        );
    });
}

#[test]
fn the_flat_tree_puts_slotted_nodes_under_their_slot() {
    on_page(|| {
        let mut page = shadow_page();
        page.eval(
            r#"
            const { host, root } = hosted('<b slot="a">A</b><i>B</i><u slot="gone">C</u>', '<slot name="a"></slot><slot></slot>');
            "#,
        );
        let dom = page.document.dom();
        let host = dom.children(dom.body)[0];
        let root = dom.shadow_root(host).expect("a shadow root");
        let slots = dom.children(root).to_vec();
        let light = dom.children(host).to_vec();
        assert_eq!(dom.flat_children(host), slots);
        assert_eq!(dom.flat_children(slots[0]), vec![light[0]]);
        assert_eq!(dom.flat_children(slots[1]), vec![light[1]]);
        assert_eq!(dom.flat_parent(light[0]), Some(slots[0]));
        assert_eq!(dom.flat_parent(light[1]), Some(slots[1]));
        assert_eq!(dom.flat_parent(light[2]), None);
        assert_eq!(dom.flat_parent(slots[0]), Some(host));
        assert_eq!(dom.flat_parent(slots[1]), Some(host));
    });
}

#[test]
fn slots_answer_what_they_show_and_say_when_it_changes() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('<b slot="a">A</b><i>B</i>', '<slot name="a"></slot><slot><em>fallback</em></slot>');
                    const [named, plain] = root.querySelectorAll('slot');
                    window.seen = [];
                    for (const slot of [named, plain]) {
                        slot.addEventListener('slotchange', e => seen.push([slot === named ? 'named' : 'plain',
                            e.target === slot, e.bubbles, e.composed]));
                    }
                    window.host = host;
                    const before = [named.assignedNodes().length, plain.assignedNodes().length,
                                    host.children[0].assignedSlot === named, host.children[1].assignedSlot === plain];
                    return [before.join(','), named.assignedElements()[0].tagName].join(' ');
                })()
                "#
            ),
            "1,1,true,true B"
        );
        // What a slot holds when it comes into the tree is told once; then only what changes.
        page.runtime.run_microtasks();
        page.eval("seen.length = 0");
        assert_eq!(
            page.eval("host.append(document.createElement('s')); 'ok'"),
            "ok"
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("seen.map(s => s.join(':')).join(' ')"),
            "plain:true:true:false"
        );
    });
}

#[test]
fn an_empty_slot_shows_its_own_children() {
    on_page(|| {
        let mut page = shadow_page();
        page.eval(
            r#"
            const { host, root } = hosted('', '<slot><em>fallback</em></slot>');
            "#,
        );
        let dom = page.document.dom();
        let host = dom.children(dom.body)[0];
        let slot = dom.children(dom.shadow_root(host).expect("a root"))[0];
        let fallback = dom.children(slot)[0];
        assert_eq!(dom.flat_children(slot), vec![fallback]);
        assert_eq!(dom.flat_parent(fallback), Some(slot));
    });
}

#[test]
fn manual_slot_only_shows_current_host_children_and_restores_returned_nodes() {
    on_page(|| {
        let mut page = shadow_page();
        page.eval(
            r#"
            const a = hosted('words<i></i>', '<slot><em>fallback</em></slot>',
                             { slotAssignment: 'manual' });
            const b = hosted('', '<slot></slot>');
            const manual = a.root.firstChild, named = b.root.firstChild;
            const text = a.host.firstChild, wrapper = a.host.lastChild;
            manual.assign(text);
            "#,
        );
        page.runtime.run_microtasks();
        page.eval(
            r#"
            let moved = 0, automatic = 0;
            manual.addEventListener('slotchange', () => moved++);
            named.addEventListener('slotchange', () => automatic++);
            b.host.appendChild(text);
            "#,
        );
        assert_eq!(
            page.eval(
                r#"[manual.assignedNodes().length,
                    manual.assignedNodes({flatten:true})[0] === manual.firstChild,
                    named.assignedNodes()[0] === text].join(',')"#
            ),
            "0,true,true"
        );
        {
            let dom = page.document.dom();
            let hosts = dom.children(dom.body);
            let manual = dom.children(dom.shadow_root(hosts[0]).expect("manual root"))[0];
            let named = dom.children(dom.shadow_root(hosts[1]).expect("named root"))[0];
            let text = dom.children(hosts[1])[0];
            assert_eq!(dom.flat_children(manual), dom.children(manual));
            assert_eq!(dom.flat_parent(text), Some(named));
        }
        page.runtime.run_microtasks();
        assert_eq!(page.eval("[moved, automatic].join()"), "1,1");
        // 移入原宿主的后代仍不参与分配。只有回到直接子级时才恢复手工记录。
        page.eval("wrapper.appendChild(text)");
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("[manual.assignedNodes().length, moved, automatic].join()"),
            "0,1,2"
        );
        page.eval("a.host.appendChild(text)");
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("[manual.assignedNodes()[0] === text, moved, automatic].join()"),
            "true,2,2"
        );
    });
}

#[test]
fn a_manual_assignment_takes_only_what_assign_names() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('<b>A</b><i slot="x">B</i>', '<slot></slot>', { slotAssignment: 'manual' });
                    const slot = root.firstChild;
                    const before = slot.assignedNodes().length;
                    slot.assign(host.children[1], host.children[0]);
                    const after = [...slot.assignedNodes()].map(n => n.tagName).join(',');
                    return [root.slotAssignment, before, after, host.children[1].assignedSlot === slot].join(' ');
                })()
                "#
            ),
            "manual 0 I,B true"
        );
    });
}

#[test]
fn a_shadow_trees_styles_are_its_own() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const outside = document.createElement('style');
                    outside.textContent = '.x { color: rgb(1, 2, 3); }';
                    document.head.append(outside);
                    const host = document.createElement('div');
                    host.innerHTML = '<span slot="a" class="x">slotted</span>';
                    document.body.append(host);
                    const root = host.attachShadow({ mode: 'open' });
                    const shadow = document.createElement('style');
                    shadow.textContent = [
                        '.x { color: rgb(9, 9, 9); }',
                        ':host { border-top-width: 3px; border-top-style: solid; }',
                        ':host(.big) { border-bottom-width: 4px; border-bottom-style: solid; }',
                        '::slotted(.x) { font-size: 21px; }',
                    ].join('\n');
                    const inner = document.createElement('div');
                    inner.className = 'x';
                    const slot = document.createElement('slot');
                    slot.setAttribute('name', 'a');
                    root.append(shadow, inner, slot);
                    const loose = document.createElement('div');
                    loose.className = 'x';
                    document.body.append(loose);
                    const style = name => getComputedStyle(name);
                    const colour = n => style(n).color;
                    const before = [colour(inner), colour(loose),
                                    style(host).borderTopWidth, style(host).borderBottomWidth,
                                    style(host.children[0]).fontSize];
                    host.classList.add('big');
                    return [...before, style(host).borderBottomWidth,
                            style(host.children[0]).fontSize].join(' ');
                })()
                "#
            ),
            "rgb(9, 9, 9) rgb(1, 2, 3) 3px 0px 21px 4px 21px"
        );
    });
}

#[test]
fn host_in_has_keeps_ancestor_search_inside_the_shadow_tree() {
    on_page(|| {
        let mut page = shadow_page();
        let result = page.eval(
            r#"
            (() => {
                const results = [];
                for (const context of [false, true]) {
                    const parent = document.createElement('div');
                    const host = document.createElement('div');
                    parent.className = 'outer';
                    parent.append(host);
                    document.body.append(parent);
                    const root = host.attachShadow({mode: 'open'});
                    const pseudo = context ? ':host-context(.active)' : ':host(.active)';
                    root.innerHTML = `<style>
                        .subject { color: red }
                        .subject:has(:is(${pseudo} > .foo .bar)) { color: green }
                        .subject:has(:is(${pseudo} .bar)) { color: blue }
                        .subject:has(:is(${pseudo} > .foo .mid .bar)) { padding-left: 7px }
                        .subject:has(:is(.outer .bar)) { padding-right: 9px }
                    </style>
                    <div class="foo"><div class="mid"><div class="subject"><i class="bar"></i></div></div></div>
                    <div><div class="foo"><div class="mid"><div class="subject"><i class="bar"></i></div></div></div></div>`;
                    const subjects = root.querySelectorAll('.subject');
                    const target = context ? parent : host;
                    const read = () => [...subjects].map(subject => {
                        const style = getComputedStyle(subject);
                        return [style.color, style.paddingLeft, style.paddingRight].join(',');
                    }).join('|');
                    target.classList.add('active');
                    results.push(read());
                    target.classList.remove('active');
                    results.push(read());
                    target.classList.add('active');
                    results.push(read());
                }
                return results.join(';');
            })()
            "#,
        );
        let active = "rgb(0, 128, 0),7px,0px|rgb(0, 0, 255),0px,0px";
        let inactive = "rgb(255, 0, 0),0px,0px|rgb(255, 0, 0),0px,0px";
        assert_eq!(
            result,
            format!("{active};{inactive};{active};{active};{inactive};{active}")
        );
    });
}

#[test]
fn host_ancestor_search_preserves_shadow_sibling_boundaries() {
    on_page(|| {
        let mut page = shadow_page();
        let result = page.eval(
            r#"
            (() => {
                const {root} = hosted('', `<style>
                    :host > .foo + .sibling .bar { padding-left: 3px }
                    :host > .foo ~ .sibling .bar { padding-right: 5px }
                    .outer .bar { margin-left: 9px }
                </style>
                <div class="foo"></div><div class="sibling"><i class="bar"></i></div>
                <div></div><div class="sibling"><i class="bar"></i></div>`);
                document.body.classList.add('outer');
                return [...root.querySelectorAll('.bar')].map(bar => {
                    const style = getComputedStyle(bar);
                    return [style.paddingLeft, style.paddingRight, style.marginLeft].join(',');
                }).join('|');
            })()
            "#,
        );
        assert_eq!(result, "3px,5px,0px|0px,5px,0px");
    });
}

#[test]
fn an_outer_tree_styles_a_part_and_wins_normal_cascades() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const style = document.createElement('style');
                    style.textContent = [
                        'my-el::part(label) { color: rgb(5, 5, 5); }',
                        'my-el { color: rgb(2, 2, 2); border-left-width: 7px; border-left-style: solid; }',
                    ].join('\n');
                    document.head.append(style);
                    const host = document.createElement('my-el');
                    document.body.append(host);
                    const root = host.attachShadow({ mode: 'open' });
                    root.innerHTML = '<span part="label">x</span><style>:host { color: rgb(3, 3, 3); border-left-width: 9px; border-left-style: solid; }</style>';
                    const part = root.querySelector('span');
                    const normal = [getComputedStyle(part).color, getComputedStyle(host).color,
                                    getComputedStyle(host).borderLeftWidth];
                    // `!important` in the shadow tree beats the outer tree's.
                    root.lastChild.textContent = ':host { color: rgb(4, 4, 4) !important; }';
                    return [...normal, getComputedStyle(host).color].join(' ');
                })()
                "#
            ),
            "rgb(5, 5, 5) rgb(2, 2, 2) 7px rgb(4, 4, 4)"
        );
    });
}

#[test]
fn language_ranges_cross_the_host_but_not_singleton_subtags() {
    on_page(|| {
        let mut page = shadow_page();
        let result = page.eval(
            r#"
            const {host, root} = hosted('', '<span></span>');
            const inner = root.firstChild;
            host.lang = 'zh-Hant-TW';
            const results = [inner.matches(':lang(fr, zh-TW)'), inner.matches(':lang("*-TW")')];
            inner.lang = 'fr-x-private';
            results.push(inner.matches(':lang(fr-private)'), inner.matches(':lang(fr-X)'));
            inner.lang = 'fr-ninechars';
            results.push(inner.matches(':lang(fr)'));
            inner.lang = '';
            results.push(inner.matches(':lang("")'), inner.matches(':lang("*")'));
            results.join('|')
            "#,
        );
        assert_eq!(result, "true|true|false|true|false|true|false");
    });
}

#[test]
fn shadow_arguments_keep_their_selector_restrictions() {
    on_page(|| {
        let mut page = shadow_page();
        let result = page.eval(
            r#"
            const section = document.createElement('section');
            const host = document.createElement('my-host');
            section.append(host);
            document.body.append(section);
            const root = host.attachShadow({mode: 'open'});
            root.innerHTML = `<style>
                :host(:is(section my-host)) { padding-left: 5px }
                :host(:where(section my-host, my-host)) { padding-right: 7px }
            </style>`;
            const style = getComputedStyle(host);
            const supports = selector => CSS.supports(`selector(${selector})`);
            [style.paddingLeft, style.paddingRight, ...[
                ':host(:is(section my-host))', ':host(:not(section my-host))',
                ':host(:is(my-host))', '::slotted(div > span)', '::slotted(div, span)',
                '::slotted(span):hover', '::slotted(span:hover)', '::slotted(*)::before',
                ':not(::before)', ':nth-child(1 of ::after)'
            ].map(supports)].join('|')
            "#,
        );
        assert_eq!(
            result,
            "0px|7px|false|false|true|false|false|false|true|true|false|false"
        );
    });
}

#[test]
fn part_names_and_states_apply_to_the_exposed_element() {
    on_page(|| {
        let mut page = shadow_page();
        let result = page.eval(
            r#"
            const sheet = document.createElement('style');
            sheet.textContent = 'div::part(action primary):disabled { padding-left: 22px }';
            document.head.append(sheet);
            const {root} = hosted('', '<button part="primary action" disabled></button>');
            const button = root.firstChild;
            const matches = () => getComputedStyle(button).paddingLeft === '22px';
            const results = [sheet.sheet.cssRules[0].selectorText, matches()];
            button.disabled = false;
            results.push(matches());
            button.disabled = true;
            button.setAttribute('part', 'action');
            results.push(matches());
            results.join('|')
            "#,
        );
        assert_eq!(
            result,
            "div::part(action primary):disabled|true|false|false"
        );
    });
}

#[test]
fn what_is_slotted_inherits_from_its_slot() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('<b>light</b>', '<style>slot { color: rgb(6, 6, 6); }</style><slot></slot>');
                    return getComputedStyle(host.firstChild).color;
                })()
                "#
            ),
            "rgb(6, 6, 6)"
        );
    });
}

#[test]
fn outside_a_shadow_tree_the_target_is_its_host() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('', '<button id=b>go</button>');
                    host.id = 'host';
                    const button = root.getElementById('b');
                    const seen = [];
                    root.addEventListener('click', e => seen.push('root:' + e.target.id));
                    document.body.addEventListener('click', e => seen.push('body:' + e.target.id));
                    button.dispatchEvent(new Event('click', { bubbles: true, composed: true }));
                    button.dispatchEvent(new Event('click', { bubbles: true }));
                    return seen.join(' ');
                })()
                "#
            ),
            "root:b body:host root:b"
        );
    });
}

#[test]
fn a_closed_tree_is_left_out_of_the_path_seen_from_outside() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('', '<p><slot></slot></p>', { mode: 'closed' });
                    const p = root.firstChild;
                    host.innerHTML = '<i>slotted</i>';
                    const names = path => path.map(n => n.nodeName || 'window').join('>');
                    let outer, inner;
                    document.body.addEventListener('x', e => { outer = names(e.composedPath()); });
                    p.addEventListener('x', e => { inner = names(e.composedPath()); });
                    p.firstChild.dispatchEvent(new Event('x', { bubbles: true, composed: true }));
                    host.firstChild.dispatchEvent(new Event('x', { bubbles: true, composed: true }));
                    return [outer, inner].join(' | ');
                })()
                "#
            ),
            // The slotted node goes through its slot, which body cannot see inside a closed tree.
            "I>DIV>BODY>HTML>#document>window | I>SLOT>P>#document-fragment>DIV>BODY>HTML>#document>window"
        );
    });
}

#[test]
fn the_focus_is_the_host_from_outside() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('', '<input id=i>', { delegatesFocus: true });
                    host.focus();
                    return [document.activeElement === host, root.activeElement.id,
                            host.matches(':focus')].join(' ');
                })()
                "#
            ),
            "true i true"
        );
    });
}

#[test]
fn a_template_with_shadowrootmode_in_a_page_is_its_parents_shadow_root() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const page = new DOMParser().parseFromString(
                        '<div id=h><template shadowrootmode=open shadowrootdelegatesfocus><b>x</b><slot></slot></template><i>light</i></div>' +
                        '<p id=c><template shadowrootmode=closed><u></u></template></p>', 'text/html');
                    const host = page.getElementById('h');
                    return [host.shadowRoot.mode, host.shadowRoot.delegatesFocus, host.shadowRoot.innerHTML,
                            host.children.length, String(host.querySelector('template')),
                            String(page.getElementById('c').shadowRoot)].join(' ');
                })()
                "#
            ),
            "open true <b>x</b><slot></slot> 1 null null"
        );
    });
}

#[test]
fn only_the_elements_the_specification_lists_take_a_shadow_root() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const names = [];
                    for (const tag of ['button', 'input', 'a', 'x', 'x-y', 'section', 'h3', 'span']) {
                        try { document.createElement(tag).attachShadow({ mode: 'open' }); names.push(tag + ':ok'); }
                        catch (e) { names.push(tag + ':' + e.name); }
                    }
                    return names.join(' ');
                })()
                "#
            ),
            concat!(
                "button:NotSupportedError input:NotSupportedError a:NotSupportedError ",
                "x:NotSupportedError x-y:ok section:ok h3:ok span:ok"
            )
        );
    });
}

#[test]
fn flattened_assigned_nodes_pass_through_nested_slots_and_fallback() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    // inner's host sits in outer's shadow tree, and is given to outer's slot.
                    const { host: outer, root } = hosted('<b slot="s">x</b>', '<div id=in><slot name="s"></slot></div>');
                    const inner = root.getElementById('in');
                    const innerRoot = inner.attachShadow({ mode: 'open' });
                    innerRoot.innerHTML = '<slot id=pass></slot><slot id=empty name=none><i>fallback</i></slot>';
                    const tags = list => [...list].map(n => n.nodeName).join(',');
                    const pass = innerRoot.getElementById('pass'), empty = innerRoot.getElementById('empty');
                    const names = {
                        plain: tags(empty.assignedNodes()),
                        flat: tags(empty.assignedNodes({ flatten: true })),
                        elements: tags(empty.assignedElements({ flatten: true })),
                        passPlain: tags(pass.assignedNodes()),
                        passFlat: tags(pass.assignedNodes({ flatten: true })),
                    };
                    return JSON.stringify(names);
                })()
                "#
            ),
            r#"{"plain":"","flat":"I","elements":"I","passPlain":"SLOT","passFlat":"B"}"#
        );
    });
}

#[test]
fn an_unknown_mode_is_a_type_error() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    try { document.createElement('div').attachShadow({ mode: 'bogus' }); return 'no error'; }
                    catch (e) { return [e instanceof TypeError, e.name].join(' '); }
                })()
                "#
            ),
            "true TypeError"
        );
    });
}

#[test]
fn closed_shadow_hides_assigned_slot_and_text_assigned_slot_works() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const closed = hosted('txt<span id=c>C</span>', '<slot></slot>', { mode: 'closed' });
                    const open = hosted('txt<span id=o>O</span>', '<slot></slot>', { mode: 'open' });
                    const openSlot = open.root.querySelector('slot');
                    return [
                        closed.host.firstChild.assignedSlot === null,
                        closed.host.firstElementChild.assignedSlot === null,
                        open.host.firstChild.assignedSlot === openSlot,
                        open.host.firstElementChild.assignedSlot === openSlot,
                    ].join(' ');
                })()
                "#
            ),
            "true true true true"
        );
    });
}

#[test]
fn non_composed_events_from_slotted_light_dom_bubble_out_to_light_ancestors() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('<span id=light>L</span>', '<div id=wrap><slot></slot><b id=inner>I</b></div>', { mode: 'closed' });
                    host.id = 'host';
                    const light = host.firstElementChild;
                    const inner = root.getElementById('inner');
                    const wrap = root.getElementById('wrap');
                    const log = [];
                    let outerPath = '';
                    wrap.addEventListener('ping', e => log.push('wrap:' + e.target.id));
                    host.addEventListener('ping', e => log.push('host:' + e.target.id));
                    document.body.addEventListener('ping', e => {
                        log.push('body:' + e.target.id);
                        outerPath = e.composedPath().map(n => n.id || n.nodeName || 'window').join('>');
                    });
                    // Light DOM slotted node with composed:false still bubbles to light ancestors
                    light.dispatchEvent(new CustomEvent('ping', { bubbles: true, composed: false }));
                    // Inner shadow node with composed:false must stop at the shadow root
                    inner.dispatchEvent(new CustomEvent('ping', { bubbles: true, composed: false }));
                    return log.join(',') + ' | ' + outerPath;
                })()
                "#
            ),
            "wrap:light,host:light,body:light,wrap:inner | light>host>BODY>HTML>#document>window"
        );
    });
}

#[test]
fn retarget_sets_at_target_phase_and_skips_collapsed_related_target() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const { host, root } = hosted('', '<i id=a></i><i id=b></i>', { mode: 'closed' });
                    host.id = 'host';
                    const a = root.getElementById('a');
                    const b = root.getElementById('b');
                    const phases = [];
                    host.addEventListener('click', e => phases.push('cap:' + e.eventPhase + ':' + e.target.id), true);
                    host.addEventListener('click', e => phases.push('bub:' + e.eventPhase + ':' + e.target.id));
                    a.dispatchEvent(new Event('click', { bubbles: true, composed: true }));

                    let outerOver = 0;
                    let innerOver = 0;
                    root.addEventListener('mouseover', () => innerOver++);
                    host.addEventListener('mouseover', () => outerOver++);
                    document.body.addEventListener('mouseover', () => outerOver++);
                    // Moving between two nodes inside the same closed shadow collapses target === relatedTarget
                    // at host/body and must be suppressed outside the shadow tree.
                    a.dispatchEvent(new MouseEvent('mouseover', { bubbles: true, composed: true, relatedTarget: b }));
                    // Moving from outside body into the shadow must fire at host with relatedTarget === body.
                    let seenRel = '';
                    host.addEventListener('mouseover', e => { seenRel = e.relatedTarget ? e.relatedTarget.tagName : 'null'; });
                    a.dispatchEvent(new MouseEvent('mouseover', { bubbles: true, composed: true, relatedTarget: document.body }));
                    return [phases.join(','), innerOver, outerOver, seenRel].join(' | ');
                })()
                "#
            ),
            "cap:2:host,bub:2:host | 2 | 2 | BODY"
        );
    });
}

#[test]
fn attach_internals_exposes_closed_shadow_root_and_rejects_second_call() {
    on_page(|| {
        let mut page = shadow_page();
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const form = document.createElement('form');
                    const host = document.createElement('x-widget');
                    form.append(host);
                    document.body.append(form);
                    const internals = host.attachInternals();
                    const before = internals.shadowRoot === null;
                    const closed = host.attachShadow({ mode: 'closed' });
                    let secondErr = '';
                    try { host.attachInternals(); } catch (e) { secondErr = e.name; }
                    let ctorErr = '';
                    try { new ElementInternals(); } catch (e) { ctorErr = e.name; }
                    return [
                        internals instanceof ElementInternals,
                        before,
                        host.shadowRoot === null,
                        internals.shadowRoot === closed,
                        internals.form === form,
                        internals.validity.valid,
                        secondErr,
                        ctorErr,
                    ].join(' ');
                })()
                "#
            ),
            "true true true true true true NotSupportedError TypeError"
        );
    });
}

#[test]
fn element_from_point_retargets_closed_shadow_and_shadow_root_method_works() {
    on_page(|| {
        let mut page = shadow_page();
        page.eval(
            r#"
            window.outside = document.createElement('div');
            window.outside.id = 'outside';
            document.body.append(window.outside);
            const { host, root } = hosted('', '<span id=secret>S</span>', { mode: 'closed' });
            host.id = 'host';
            window.host = host;
            window.root = root;
            "#,
        );
        let (outside, host, secret, body, html) = {
            let dom = page.document.dom();
            let outside = dom.query(dom.document, "#outside").expect("outside");
            let host = dom.query(dom.document, "#host").expect("host");
            let root = dom.shadow_root(host).expect("shadow root");
            let secret = dom.query(root, "#secret").expect("secret");
            (outside, host, secret, dom.body, dom.html)
        };
        let r = verve_dom::Rect::new;
        page.document.set_layout(
            &mut page.runtime,
            [
                (html, r(0., 0., 800., 600.)),
                (body, r(0., 0., 800., 600.)),
                (outside, r(200., 10., 100., 40.)),
                (host, r(10., 10., 120., 40.)),
                (secret, r(20., 15., 80., 25.)),
            ],
        );
        assert_eq!(
            page.eval(
                r#"
                [
                    document.elementFromPoint(40, 25)?.id,
                    document.elementsFromPoint(40, 25).map(e => e.id || e.tagName).join(','),
                    root.elementFromPoint(40, 25)?.id,
                    root.elementsFromPoint(40, 25).map(e => e.id || e.tagName).join(','),
                    String(root.elementFromPoint(240, 25)),
                    document.elementFromPoint(240, 25)?.id,
                ].join(' | ')
                "#
            ),
            "host | host,BODY,HTML | secret | secret | null | outside"
        );
    });
}

#[test]
fn slotchange_bubbles_inside_shadow_root_without_crossing_host() {
    on_page(|| {
        let mut page = shadow_page();
        page.eval(
            r#"
            const { host, root } = hosted('', '<div><slot></slot></div>', { mode: 'closed' });
            window.seen = [];
            root.addEventListener('slotchange', e => seen.push('root:' + e.bubbles + ':' + e.composed));
            host.addEventListener('slotchange', () => seen.push('host'));
            window.host = host;
            "#,
        );
        page.runtime.run_microtasks();
        page.eval("seen.length = 0; host.append(document.createElement('span'));");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("seen.join(',')"), "root:true:false");
    });
}
