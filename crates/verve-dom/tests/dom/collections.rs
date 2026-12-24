//! Live collections: what a script holds follows the tree, and is one object.

use crate::common::{Page, on_page};
use verve_dom::Options;

#[test]
fn a_collection_follows_the_tree() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const el = document.createElement('div');
                el.innerHTML = '<p class=a>1</p>text<p class=a>2</p>';
                const kids = el.children, nodes = el.childNodes;
                const byTag = el.getElementsByTagName('p'), byClass = el.getElementsByClassName('a');
                const before = [kids.length, nodes.length, byTag.length, byClass.length];
                el.append(document.createElement('p'));
                el.firstChild.classList.remove('a');
                const after = [kids.length, nodes.length, byTag.length, byClass.length];
                el.firstChild.remove();
                const iter = [...kids].map(k => k.tagName).join();
                [before, after, kids.length, Array.from(nodes).length, iter, 1 in kids, 9 in kids].join(' | ')
                "#
            ),
            "2,3,2,2 | 3,4,3,1 | 2 | 3 | P,P | true | false"
        );
    });
}

#[test]
fn the_same_collection_is_handed_out_each_time() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const el = document.createElement('div');
                el.append(document.createElement('i'));
                [el.childNodes === el.childNodes, el.children === el.children,
                 el.querySelectorAll('i') === el.querySelectorAll('i'),
                 el.childNodes.item(0) === el.firstChild, String(el.children.item(3))].join(' ')
                "#
            ),
            "true true false true null"
        );
    });
}

#[test]
fn form_elements_and_select_options_are_live_and_named() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                document.body.innerHTML = '<form id=f><input name=user><select id=s><option>a</option></select></form>';
                const f = document.getElementById('f'), s = document.getElementById('s');
                const elements = f.elements, options = s.options;
                const input = elements.user === f.firstChild, byId = elements.s === s;
                f.append(Object.assign(document.createElement('input'), { name: 'late' }));
                s.append(new Option('b'));
                [input, byId, elements.length, elements.late.name, options.length,
                 String(elements.namedItem('nope')), document.forms.length, document.forms[0] === f].join(' ')
                "#
            ),
            "true true 3 late 2 null 1 true"
        );
    });
}

#[test]
fn an_element_with_an_id_is_a_name_on_the_window() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                document.body.innerHTML =
                    '<div id=box></div><img name=pic><span name=pic></span><p id=two></p><b id=two></b>' +
                    '<div id=addEventListener></div><span name=lonely></span><iframe name=frame></iframe>';
                const out = [];
                out.push(box === document.getElementById('box'), window.box === box, 'box' in window);
                out.push(window.hasOwnProperty('box'), typeof lonely, typeof pic, pic.tagName);
                out.push(two.length, two[1].tagName);
                // The window's and its prototypes' own come first.
                out.push(typeof addEventListener, typeof frame.document);
                document.getElementById('box').remove();
                out.push(typeof box);
                var later = 1;
                document.body.insertAdjacentHTML('beforeend', '<i id=later></i>');
                out.push(later);
                window.pic = 5;
                out.push(pic, Object.getPrototypeOf(Window.prototype) === Object.getPrototypeOf(Object.getPrototypeOf(window)),
                    Object.prototype.toString.call(Object.getPrototypeOf(Window.prototype)),
                    Object.getPrototypeOf(Object.getPrototypeOf(Window.prototype)) === EventTarget.prototype);
                out.join('|')
            "#
            ),
            "true|true|true|false|undefined|object|IMG|2|B|function|object|undefined|1|5|true|[object WindowProperties]|true"
        );
    });
}

#[test]
fn collections_are_objects_whose_items_and_names_are_their_own() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const el = document.createElement('div');
                el.innerHTML = '<p id=x name=y>1</p><a name=z>2</a>';
                const kids = el.children, found = el.querySelectorAll('p');
                const tampered = Object.defineProperty(el.querySelectorAll('*'), 'length', { get() { return 0 } });
                [Object.getOwnPropertyNames(kids).join(), Object.keys(kids).join(), kids.x === kids[0], 'z' in kids,
                 Array.isArray(found), found instanceof NodeList, Object.getPrototypeOf(NodeList.prototype) === Object.prototype,
                 NodeList.prototype.forEach === Array.prototype.forEach,
                 HTMLCollection.prototype[Symbol.iterator] === Array.prototype.values,
                 tampered.length, [...found].length].join(' ')
                "#
            ),
            "0,1,x,y,z 0,1 true true false true true true true 0 1"
        );
    });
}

#[test]
fn a_document_has_its_named_elements_before_its_own_methods() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                document.body.innerHTML = '<form name=login></form><img name=pic id=picture><img id=nameless>' +
                    '<div id=plain></div><form name=title></form><embed name=twice><embed name=twice><img name=location>' +
                    '<template><img name=kept></template>';
                [document.login instanceof HTMLFormElement, document.pic === document.picture, typeof document.nameless,
                 typeof document.plain, document.title.tagName, document.twice instanceof HTMLCollection, document.twice.length,
                 typeof document.location.href, Object.getOwnPropertyDescriptor(document, 'location').configurable,
                 typeof document.createElement, Object.keys(document).includes('login'), typeof document.kept].join(' ')
                "#
            ),
            "true true undefined undefined FORM true 2 string false function true undefined"
        );
    });
}

#[test]
fn a_form_has_its_controls_by_index_and_name_and_remembers_past_names() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                document.body.innerHTML = '<form id=f><input name=a><input name=action id=b><input type=image name=pic>' +
                    '<input name=r type=radio value=1><input name=r type=radio value=2 checked></form>';
                const f = document.getElementById('f');
                const a = f.a, out = [f.length, f[0] === a, Object.keys(f).join(), f.action === f.b, f.r instanceof RadioNodeList,
                    f.r.value, f.elements instanceof HTMLFormControlsCollection, f.elements.r.length];
                f.r.value = '1';
                out.push(f.r[0].checked);
                a.name = 'renamed';
                out.push(f.a === a, f.renamed === a);
                a.remove();
                out.push(typeof f.a);
                out.join(' ')
                "#
            ),
            "4 true 0,1,2,3 true true 2 true 2 true true true undefined"
        );
    });
}

#[test]
fn a_select_and_its_options_set_options_at_an_index() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                document.body.innerHTML = '<select id=s><option>x</option></select>';
                const s = document.getElementById('s'), o = document.createElement('option');
                s[2] = o;
                const out = [s.length, s[1].text === '', s[2] === o, s.options[2] === o];
                s[0] = null;
                out.push(s.length);
                s.length = 4;
                out.push(s.length);
                s.options.length = 1;
                out.push(s.length, s[0] === o);
                s.length = 100001;
                s.options.length = -1;
                out.push(s.length);
                out.join()
                "#
            ),
            "3,true,true,true,2,4,1,false,1"
        );
    });
}

#[test]
fn static_node_list_keeps_detached_nodes_and_expandos_alive_until_gc() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.body.innerHTML = '<div id="box"><span class="k">a</span><span class="k">b</span></div>';
            globalThis.__list = document.querySelectorAll('.k');
            globalThis.__list[0].expando = 42;
            document.getElementById('box').remove();
            "#,
        );
        // Detached nodes referenced by `__list` must survive sweep, including both the lazily
        // wrapped `[0]` (with its expando) and the never-wrapped `[1]`.
        let _ = page.document.sweep(&mut page.runtime);
        assert_eq!(
            page.eval("`${__list.length}:${__list[0].expando}:${__list[1].textContent}`"),
            "2:42:b"
        );
        // Once the static list is dropped, sweep reclaims the detached subtree.
        page.eval("delete globalThis.__list;");
        let freed = page.document.sweep(&mut page.runtime);
        assert!(
            freed >= 3,
            "expected detached subtree to be freed, got {freed}"
        );
    });
}
