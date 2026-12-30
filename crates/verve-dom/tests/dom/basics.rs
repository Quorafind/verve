//! The document a script builds: nodes, queries, markup, events through the tree.

use crate::common::{Page, on_page};
use verve_dom::Options;

#[test]
fn review_entities_and_childnode_moves_do_not_lose_data() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(page.eval(r#"
            (() => {
                const text = '&' + 'a'.repeat(38) + 'é中文';
                const box = document.createElement('div');
                box.innerHTML = '<i title="' + text + '">' + text + '</i>';
                const parsed = new DOMParser().parseFromString('<p>' + text, 'text/html');
                if (box.firstChild.title !== text || box.textContent !== text || parsed.body.textContent !== text) throw Error('实体边界');
                const results = [];
                for (const move of [s => s.before(s, s.nextSibling), s => s.after(s.previousSibling, s),
                                    s => s.replaceWith(s, s.nextSibling), s => s.replaceWith(s.nextSibling, s)]) {
                    box.innerHTML = '<i></i><span></span><b></b>';
                    move(box.children[1]);
                    results.push([...box.children].map(n => n.localName).join(','));
                }
                box.innerHTML = '<i></i><span></span><b></b>';
                const s = box.children[1], b = box.lastChild;
                for (const method of ['adoptNode', 'importNode']) {
                    let refused = false;
                    try { document[method](document); } catch (e) { refused = e.name === 'NotSupportedError'; }
                    if (!refused) throw Error('文档节点不应被转移或导入');
                }
                let refused = false;
                try { document.createTextNode('x').deleteData(2, 1); } catch (e) { refused = e.name === 'IndexSizeError'; }
                if (!refused) throw Error('越界字符删除');
                try { s.replaceWith(box); } catch (e) { if (e.name !== 'HierarchyRequestError') throw e; }
                if (s.parentNode !== box) throw Error('替换失败丢节点');
                try { box.append(b, box); } catch (e) { if (e.name !== 'HierarchyRequestError') throw e; }
                if (b.parentNode !== box) throw Error('插入失败丢节点');
                return results.join('|');
            })()
        "#), "i,span,b|i,span,b|i,span,b|i,b,span");
    });
}

#[test]
fn review_hierarchy_errors_keep_original_children() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(page.eval(r#"
            (() => {
                const fragment = document.createDocumentFragment();
                const child = document.createElement('i');
                fragment.append(child);
                let refused = false;
                try { child.replaceWith(fragment); } catch (e) { refused = e.name === 'HierarchyRequestError'; }
                if (!refused || child.parentNode !== fragment) throw Error('片段祖先替换应保持原树');
                const box = document.createElement('div');
                box.append(child);
                refused = false;
                try { box.replaceChild(box, child); } catch (e) { refused = e.name === 'HierarchyRequestError'; }
                if (!refused || child.parentNode !== box) throw Error('replaceChild 应先检查层级');
                const doc = document.implementation.createHTMLDocument('x');
                const root = doc.documentElement;
                const next = doc.createElement('html');
                refused = false;
                try { doc.appendChild(next); } catch (e) { refused = e.name === 'HierarchyRequestError'; }
                if (!refused || next.parentNode) throw Error('文档只能有一个根元素');
                doc.replaceChild(next, root);
                const doctype = doc.doctype;
                refused = false;
                try { doc.replaceChildren(child, doctype); } catch (e) { refused = e.name === 'HierarchyRequestError'; }
                return refused && doc.documentElement === next && doctype.parentNode === doc && child.parentNode === box;
            })()
        "#), "true");
    });
}

#[test]
fn review_deep_clone_import_and_serialization_are_iterative() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                let root = document.createElement('i');
                for (let n = 0; n < 100000; n++) {
                    const parent = document.createElement('i');
                    parent.appendChild(root);
                    root = parent;
                }
                const size = 7 * 100001;
                return [root.outerHTML.length === size, root.innerHTML.length === size - 7,
                    root.cloneNode(true).outerHTML.length === size,
                    document.importNode(root, true).outerHTML.length === size,
                    new XMLSerializer().serializeToString(root).length === size].join('|');
            })()
        "#
            ),
            "true|true|true|true|true"
        );
    });
}

#[test]
fn review_wide_fragment_and_text_conversion_preserve_order() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(page.eval(r#"
            (() => {
                const p = document.createElement('div');
                p.innerHTML = 'a<!---->'.repeat(20000);
                if (p.childNodes.length !== 40000 || p.textContent.length !== 20000) throw Error('批量插入');
                p.replaceChildren(...p.childNodes);
                if (p.childNodes.length !== 40000) throw Error('批量转换');
                p.innerHTML = '';
                p.innerHTML = '<textarea></textarea>'.repeat(8000) + 'x'.repeat(200000);
                if (p.children.length !== 8000 || p.textContent.length !== 200000) throw Error('原始文本扫描');
                p.innerHTML = '<'.repeat(80000);
                return p.textContent.length === 80000;
            })()
        "#), "true");
    });
}

#[test]
fn review_deep_parsing_and_unwrapped_ancestor_links() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(page.eval(r#"
            (() => {
                const root = document.createElement('section');
                root.innerHTML = '<div>'.repeat(20000) + '<b id=leaf>x</b>';
                const leaf = root.querySelector('#leaf');
                return leaf.textContent + '|' + (leaf.getRootNode() === root) + '|' + root.textContent;
            })()
        "#), "x|true|x");
    });
}

#[test]
fn a_script_builds_queries_and_writes_out_the_document() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            const list = document.createElement('ul');
            list.id = 'items';
            for (const word of ['one', 'two', 'three']) {
                const item = document.createElement('li');
                item.className = 'item ' + word;
                item.textContent = word;
                list.appendChild(item);
            }
            document.body.append(list, 'tail');
            [
                document.querySelectorAll('#items > li.item').length,
                document.querySelector('li:nth-child(2)').textContent,
                list.firstChild.nextSibling.classList.contains('two'),
                list.lastElementChild.previousElementSibling === list.children[1],
                document.body.innerHTML,
                list instanceof HTMLUListElement && list instanceof Element && list instanceof Node && list instanceof EventTarget,
                document.body.lastChild.nodeType,
                typeof window.addEventListener, window === globalThis, document.defaultView === window,
            ].join('|')
            "#,
        );
        assert_eq!(
            out,
            "3|two|true|true|<ul id=\"items\"><li class=\"item one\">one</li><li class=\"item two\">two</li><li class=\"item three\">three</li></ul>tail|true|3|function|true|true"
        );
    });
}

#[test]
fn event_accessors_share_only_static_names_across_worlds() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let inspect = "Object.getOwnPropertyDescriptor(Document.prototype, 'onclick').get.name";
        let name = page.runtime.eval(inspect).unwrap().as_string().unwrap();
        assert_eq!(name.refcount(), None);
        let world = page.document.create_world(&mut page.runtime).unwrap();
        let main = page.runtime.enter_world(world);
        let other = page.runtime.eval(inspect).unwrap().as_string().unwrap();
        assert!(name.ptr_eq(&other));
        page.eval(
            "Object.defineProperty(Object.getOwnPropertyDescriptor(Document.prototype, 'onclick').get, 'name', { value: 'local' })",
        );
        assert_eq!(page.eval(inspect), "local");
        page.runtime.enter_world(main);
        assert_eq!(page.eval(inspect), "get onclick");
    });
}

#[test]
fn event_accessors_keep_their_receiver_name_and_function_identity() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            const owners = [HTMLElement, SVGElement, MathMLElement, Document, Window];
            const slots = owners.map(C => Object.getOwnPropertyDescriptor(C.prototype, 'onclick'));
            const valid = slots.every(d => d.enumerable && d.configurable
                && d.get.name === 'get onclick' && d.get.length === 0
                && d.set.name === 'set onclick' && d.set.length === 1);
            const unique = new Set(slots.flatMap(d => [d.get, d.set])).size;
            const el = document.createElement('span'), log = [];
            el.addEventListener('click', () => log.push(1));
            const first = () => log.push(2);
            slots[3].set.call(el, first);
            el.addEventListener('click', () => log.push(3));
            const assigned = slots[0].get.call(el) === first && document.onclick === null;
            Object.defineProperty(slots[3].set, 'name', {value: 'set onkeyup'});
            slots[3].set.call(el, () => log.push(4));
            el.dispatchEvent(new Event('click'));
            el.onclick = 42;
            el.dispatchEvent(new Event('click'));
            let illegal = false;
            try { slots[0].get.call({}); } catch (e) { illegal = e instanceof TypeError; }
            [valid, unique, assigned, log.join(''), el.onclick === null, illegal,
                'onfreeze' in document, 'onmessage' in window].join('|')
            "#,
        );
        assert_eq!(out, "true|10|true|14313|true|true|true|true");
    });
}

#[test]
fn event_accessors_dispatch_in_the_assigning_world() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let world = page.document.create_world(&mut page.runtime).unwrap();
        let main = page.runtime.enter_world(world);
        page.eval("document.body.onclick = e => { globalThis.hit = e.target === document.body; }");
        page.runtime.enter_world(main);
        assert_eq!(page.eval("document.body.click(); typeof hit"), "undefined");
        page.runtime.enter_world(world);
        assert_eq!(page.eval("globalThis.hit"), "true");
        page.runtime.enter_world(main);
    });
}

#[test]
fn events_are_captured_down_the_tree_and_bubble_back_up() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            document.body.innerHTML = '<div id="outer"><p id="inner"><b id="leaf">x</b></p></div>';
            const outer = document.getElementById('outer');
            const inner = document.getElementById('inner');
            const leaf = document.getElementById('leaf');
            const heard = [];
            const note = (name) => (e) => heard.push(name + ':' + e.eventPhase + ':' + e.currentTarget.id);
            window.addEventListener('ping', (e) => heard.push('window:' + e.eventPhase + ':' + (e.currentTarget === window)), true);
            document.addEventListener('ping', note('document'));
            outer.addEventListener('ping', note('outer-capture'), { capture: true });
            outer.addEventListener('ping', note('outer'));
            inner.addEventListener('ping', (e) => { heard.push('inner'); });
            leaf.addEventListener('ping', note('leaf'));
            leaf.dispatchEvent(new Event('ping', { bubbles: true }));
            const stopped = [];
            inner.addEventListener('pong', (e) => { stopped.push('inner'); e.stopPropagation(); });
            outer.addEventListener('pong', () => stopped.push('outer'));
            leaf.dispatchEvent(new CustomEvent('pong', { bubbles: true, detail: 7 }));
            const click = new MouseEvent('click', { bubbles: true, clientX: 3 });
            let target;
            document.addEventListener('click', (e) => { target = e.target.id + ':' + e.clientX + ':' + (e instanceof UIEvent); });
            leaf.dispatchEvent(click);
            [heard.join(','), stopped.join(','), target, leaf.onclick === null, 'oninput' in document].join(' | ')
            "#,
        );
        assert_eq!(
            out,
            "window:1:true,outer-capture:1:outer,leaf:2:leaf,inner,outer:3:outer,document:3:undefined | inner | leaf:3:true | true | true"
        );
    });
}

#[test]
fn markup_is_read_into_the_document_and_dom_parser_makes_documents() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            const doc = new DOMParser().parseFromString('<!doctype html><title>T</title><p>Hello <em>there</em></p>', 'text/html');
            const made = document.implementation.createHTMLDocument('x');
            made.body.innerHTML = '<span>y</span>';
            [doc.title, doc.body.innerHTML, doc.querySelector('em').textContent, doc.documentElement.nodeName,
             made.body.firstChild.tagName, doc.doctype.name, new XMLSerializer().serializeToString(doc.body)].join('|')
            "#,
        );
        assert_eq!(
            out,
            "T|<p>Hello <em>there</em></p>|there|HTML|SPAN|html|<body><p>Hello <em>there</em></p></body>"
        );
    });
}

#[test]
fn remove_attribute_node_removes_the_attribute_and_answers_it() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            const el = document.createElement('div');
            el.setAttribute('a', '1'); el.setAttribute('b', '2');
            const first = el.attributes[0];
            const gone = el.removeAttributeNode(first);
            let n = 0;
            while (el.attributes.length) { el.removeAttributeNode(el.attributes[0]); n++; }
            let err = 'none';
            try { el.removeAttributeNode(gone); } catch (e) { err = e.name; }
            [gone.name, gone.value, n, el.hasAttributes(), err].join('|')
            "#,
        );
        assert_eq!(out, "a|1|1|false|NotFoundError");
    });
}

#[test]
fn remove_attribute_node_takes_only_an_attr_of_this_element() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            const kind = (f) => { try { f(); return 'none'; } catch (e) { return e.name; } };
            const a = document.createElement('div'), b = document.createElement('div');
            a.setAttribute('x', '1'); b.setAttribute('x', '2');
            const other = kind(() => a.removeAttributeNode(b.getAttributeNode('x')));
            const fake = kind(() => a.removeAttributeNode({ name: 'x' }));
            const nothing = kind(() => a.removeAttributeNode(null));
            const fresh = kind(() => a.removeAttributeNode(document.createAttribute('x')));
            const forged = kind(() => a.removeAttributeNode(Object.assign(Object.create(Object.getPrototypeOf(a.getAttributeNode('x'))), { name: 'x', __owner: a })));
            const mine = a.getAttributeNode('x');
            const back = a.removeAttributeNode(mine);
            [other, fake, nothing, fresh, forged, back === mine, back.ownerElement === null,
             a.hasAttribute('x'), b.getAttribute('x'), kind(() => a.removeAttributeNode(mine))].join('|')
            "#,
        );
        assert_eq!(
            out,
            "NotFoundError|TypeError|TypeError|NotFoundError|TypeError|true|true|false|2|NotFoundError"
        );
    });
}

#[test]
fn remove_attribute_node_refuses_an_attr_of_an_attribute_that_was_removed_and_set_again() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            const el = document.createElement('div');
            el.setAttribute('x', '1');
            const stale = el.getAttributeNode('x');
            const same = el.getAttributeNode('X');
            el.setAttribute('x', '1b');
            const stillThere = (() => { try { return el.removeAttributeNode(same).value; } catch (e) { return e.name; } })();
            el.setAttribute('x', '2');
            const again = el.getAttributeNode('x');
            el.removeAttribute('x');
            el.setAttribute('x', '3');
            const outcome = (() => { try { el.removeAttributeNode(stale); return 'removed'; } catch (e) { return e.name; } })();
            [stillThere, outcome, el.getAttribute('x'), again.value].join('|')
            "#,
        );
        // Electron 39.8.10: an `Attr` of an attribute that was removed is a NotFoundError, and a
        // new attribute of the same name is another one.
        assert_eq!(out, "1|NotFoundError|3|2");
    });
}

#[test]
fn element_attributes_is_a_live_same_object_named_node_map() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let out = page.eval(
            r#"
            const el = document.createElement('div');
            el.setAttribute('a', '1');
            el.setAttribute('b', '2');
            el.setAttribute('c', '3');
            const attrs = el.attributes;
            const sameRef = attrs === el.attributes;
            let removed = 0;
            while (attrs.length > 0) {
              el.removeAttributeNode(attrs[0]);
              removed++;
            }
            const custom = document.createAttribute('data-k');
            custom.value = 'v';
            el.setAttributeNode(custom);
            const afterSet = attrs.length + ':' + attrs['data-k'].value;
            el.removeAttributeNode(custom);
            [sameRef, removed, attrs.length, afterSet, el.hasAttributes()].join('|')
            "#,
        );
        assert_eq!(out, "true|3|0|1:v|false");
    });
}

#[test]
fn webidl_install_keeps_distinct_names_for_accessors_and_classes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const descriptor = Object.getOwnPropertyDescriptor;
                const long = descriptor(HTMLElement.prototype, 'onwebkitfullscreenchange');
                const short = descriptor(HTMLElement.prototype, 'oncut');
                const readOnly = descriptor(Node.prototype, 'nodeType');
                const tag = descriptor(Node.prototype, Symbol.toStringTag);
                [long.get.name, long.set.name, short.get.name, short.set.name,
                 readOnly.get.name, readOnly.set === undefined,
                 tag.value, tag.writable, tag.enumerable, tag.configurable,
                 window[tag.value] === Node].join('|')
                "#,
            ),
            "get onwebkitfullscreenchange|set onwebkitfullscreenchange|get oncut|set oncut|\
             get nodeType|true|Node|false|false|true|true"
        );
    });
}

#[test]
fn interface_constants_are_on_the_interface_and_its_prototype() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const range = document.createRange();
                [Range.START_TO_START, Range.END_TO_START, range.START_TO_END, CSSRule.MEDIA_RULE,
                 KeyboardEvent.DOM_KEY_LOCATION_NUMPAD, HTMLMediaElement.HAVE_ENOUGH_DATA,
                 document.createElement('video').NETWORK_EMPTY,
                 Object.getOwnPropertyDescriptor(Range, 'END_TO_END').writable].join()
            "#
            ),
            "0,3,1,4,3,4,0,false"
        );
    });
}

#[test]
fn node_iterators_move_only_on_what_they_accept_and_with_removals() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.body.innerHTML = '<div id=r><p id=a>x</p><p id=b>y</p><p id=c>z</p></div>';
            globalThis.r = document.getElementById('r');
            "#,
        );
        let cases = [
            // An iterator is a NodeIterator, its attributes read-only.
            (
                "(() => { const it = document.createNodeIterator(r); it.root = null; \
                  return String(it) + ' ' + (it.root === r) + ' ' + it.whatToShow + ' ' + it.filter; })()",
                "[object NodeIterator] true 4294967295 null",
            ),
            // Nothing accepted: nextNode() answers null and the iterator stays where it was.
            (
                "(() => { const it = document.createNodeIterator(r, 0); \
                  return [it.nextNode(), it.referenceNode === r, it.pointerBeforeReferenceNode].join(' '); })()",
                " true true",
            ),
            (
                "(() => { const it = document.createNodeIterator(r, NodeFilter.SHOW_ELEMENT); \
                  const ids = []; let n; while ((n = it.nextNode())) ids.push(n.id); \
                  ids.push(it.previousNode().id, it.pointerBeforeReferenceNode); return ids.join(' '); })()",
                "r a b c c true",
            ),
            // Removing the reference node moves the iterator: to the node after it when the
            // pointer is before it, else to the node before it.
            (
                "(() => { const it = document.createNodeIterator(r, NodeFilter.SHOW_ELEMENT); \
                  it.nextNode(); it.nextNode(); it.previousNode(); document.getElementById('a').remove(); \
                  const before = it.referenceNode.id + ' ' + it.pointerBeforeReferenceNode; \
                  it.nextNode(); document.getElementById('b').remove(); \
                  return before + ' ' + it.referenceNode.id + ' ' + it.pointerBeforeReferenceNode; })()",
                "b true r false",
            ),
            // Walking from inside the filter is refused.
            (
                "(() => { const it = document.createNodeIterator(r, NodeFilter.SHOW_ALL, \
                  () => { it.nextNode(); return 1; }); \
                  try { it.nextNode(); return 'no error'; } catch (e) { return e.name; } })()",
                "InvalidStateError",
            ),
        ];
        for (script, expected) in cases {
            assert_eq!(page.eval(script), expected, "{script}");
        }
    });
}

#[test]
fn tree_walkers_look_into_what_they_skip_and_not_into_what_they_reject() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.body.innerHTML =
                '<div id=r><section id=s><p id=a>x</p></section><aside id=z><p id=b>y</p></aside><p id=c>z</p></div>';
            globalThis.r = document.getElementById('r');
            globalThis.walker = (filter) =>
                document.createTreeWalker(r, NodeFilter.SHOW_ELEMENT, (n) => filter[n.id] || 1);
            "#,
        );
        let cases = [
            (
                "String(document.createTreeWalker(r))",
                "[object TreeWalker]",
            ),
            // A skipped <section> is looked into; a rejected <aside> is not.
            (
                "(() => { const w = walker({ s: 3, z: 2 }); const ids = []; let n; \
                  while ((n = w.nextNode())) ids.push(n.id); return ids.join(' '); })()",
                "a c",
            ),
            (
                "(() => { const w = walker({ s: 3 }); return w.firstChild().id + ' ' + w.nextSibling().id; })()",
                "a z",
            ),
            (
                "(() => { const w = walker({ z: 2 }); w.currentNode = document.getElementById('c'); \
                  return w.previousNode().id + ' ' + w.previousNode().id + ' ' + w.parentNode().id; })()",
                "a s r",
            ),
            (
                "(() => { const w = walker({}); try { w.currentNode = null; } catch (e) { return e.name; } })()",
                "TypeError",
            ),
        ];
        for (script, expected) in cases {
            assert_eq!(page.eval(script), expected, "{script}");
        }
    });
}
