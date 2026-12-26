//! XML documents (`docs/xhr.md` step 7): what `DOMParser` and `responseXML` read with the XML
//! parser, the names of elements in them, and XML serialization.

use crate::common::{Page, on_page};
use verve_dom::Options;

fn page() -> Page {
    let mut page = Page::new(Options::default());
    page.eval(
        "globalThis.named = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };",
    );
    page
}

#[test]
fn the_xml_parser_keeps_names_namespaces_and_what_else_a_document_holds() {
    on_page(|| {
        let mut page = page();
        page.eval(
            r#"globalThis.doc = new DOMParser().parseFromString(
                 '<?xml version="1.0"?><Root xmlns="urn:a" xmlns:p="urn:p" p:at="1"><?pi data?><!--c--><p:Child>t&amp;x</p:Child><svg xmlns="http://www.w3.org/2000/svg"><foreignObject/></svg></Root>',
                 'application/xml');
               globalThis.root = doc.documentElement;
               globalThis.child = root.childNodes[2];"#,
        );
        assert_eq!(
            page.eval(
                "[doc.constructor.name, doc.contentType, root.tagName, root.localName, root.namespaceURI, root.prefix,
                  child.tagName, child.localName, child.prefix, child.namespaceURI, child.textContent,
                  root.getAttribute('p:at'), root.childNodes[0].target, root.childNodes[1].data,
                  root.lastChild.lastChild.tagName].join('|')"
            ),
            "Document|application/xml|Root|Root|urn:a||p:Child|Child|p|urn:p|t&x|1|pi|c|foreignObject"
        );
        assert_eq!(
            page.eval("new XMLSerializer().serializeToString(doc)"),
            r#"<Root xmlns="urn:a" xmlns:p="urn:p" p:at="1"><?pi data?><!--c--><p:Child>t&amp;x</p:Child><svg xmlns="http://www.w3.org/2000/svg"><foreignObject/></svg></Root>"#
        );
        // What is not well-formed is a document saying so; a type that is none of the five a
        // TypeError.
        assert_eq!(
            page.eval(
                "const bad = new DOMParser().parseFromString('<a><b></a>', 'text/xml');
                 [bad.documentElement.localName, bad.documentElement.namespaceURI, bad.getElementsByTagName('parsererror').length,
                  named(() => new DOMParser().parseFromString('<a/>', 'text/plain'))].join('|')"
            ),
            "parsererror|http://www.mozilla.org/newlayout/xml/parsererror.xml|1|TypeError"
        );
    });
}

#[test]
fn xhtml_attributes_keep_case_for_selectors_and_dom_mutations() {
    on_page(|| {
        let mut page = page();
        assert_eq!(
            page.eval(
                r#"const xhtml = new DOMParser().parseFromString(
                     '<div xmlns="http://www.w3.org/1999/xhtml" itemName="mixed"><span/></div>',
                     'application/xhtml+xml');
                   const parent = xhtml.documentElement;
                   const child = parent.firstElementChild;
                   const parsed = [parent.getAttribute('itemName'), parent.hasAttribute('itemname'),
                                   child.matches('[itemName] > span'), child.matches('[itemname] > span')];
                   parent.setAttribute('itemname', 'lower');
                   parent.removeAttribute('itemName');
                   const html = document.createElement('div');
                   html.setAttribute('itemName', 'folded');
                   [...parsed, parent.hasAttribute('itemName'), parent.getAttribute('itemname'),
                    child.matches('[itemName] > span'), child.matches('[itemname] > span'),
                    html.getAttributeNames(), html.getAttribute('ITEMNAME')].join('|')"#
            ),
            "mixed|false|true|false|false|lower|false|true|itemname|folded"
        );
    });
}

#[test]
fn xhtml_public_identifiers_resolve_named_entities_without_loading_external_dtds() {
    on_page(|| {
        let mut page = page();
        assert_eq!(
            page.eval(
                r#"const ids = [
                    '-//W3C//DTD XHTML 1.0 Transitional//EN',
                    '-//W3C//DTD XHTML 1.1//EN',
                    '-//W3C//DTD XHTML 1.0 Strict//EN',
                    '-//W3C//DTD XHTML 1.0 Frameset//EN',
                    '-//W3C//DTD XHTML Basic 1.0//EN',
                    '-//W3C//DTD XHTML 1.1 plus MathML 2.0//EN',
                    '-//W3C//DTD XHTML 1.1 plus MathML 2.0 plus SVG 1.1//EN',
                    '-//W3C//DTD MathML 2.0//EN',
                    '-//WAPFORUM//DTD XHTML Mobile 1.0//EN',
                    '-//WAPFORUM//DTD XHTML Mobile 1.1//EN',
                    '-//WAPFORUM//DTD XHTML Mobile 1.2//EN'
                 ];
                 const parse = source => new DOMParser().parseFromString(source, 'application/xml');
                 const docs = ids.map(id => parse(
                   `<!DOCTYPE root PUBLIC "${id}" "https://invalid.example/never.dtd">
                    <root value="&nbsp;&NotEqualTilde;">&copy;</root>`));
                 const known = docs.every(doc =>
                   doc.documentElement.localName === 'root' &&
                   doc.documentElement.getAttribute('value') === '\u00a0\u2242\u0338' &&
                   doc.documentElement.textContent === '\u00a9');
                 const other = parse('<!DOCTYPE root PUBLIC "-//OTHER//DTD Test//EN" "https://invalid.example/never.dtd"><root>&nbsp;</root>');
                 const none = parse('<root>&nbsp;</root>');
                 const system = parse('<!DOCTYPE root SYSTEM "https://invalid.example/never.dtd"><root>&nbsp;</root>');
                 const unknown = parse(`<!DOCTYPE root PUBLIC "${ids[2]}" "unreachable"><root>&notAnEntity;</root>`);
                 [known, other.documentElement.localName, none.documentElement.localName,
                  system.documentElement.localName, unknown.documentElement.localName].join('|')"#
            ),
            "true|parsererror|parsererror|parsererror|parsererror"
        );
    });
}

#[test]
fn xhtml_local_entities_preserve_xml_contexts_and_internal_precedence() {
    on_page(|| {
        let mut page = page();
        assert_eq!(
            page.eval(
                r#"const source = `<?xml version="1.0"?>
                  <!-- <!DOCTYPE fake PUBLIC "-//W3C//DTD XHTML 1.0 Strict//EN" "fake"> -->
                  <!DOCTYPE root PUBLIC "-//W3C//DTD XHTML 1.0 Strict//EN" "unreachable" [
                    <!ENTITY nbsp "internal">
                    <!ENTITY custom "&copy;">
                  ]>
                  <root value="&nbsp;|&copy;"><!-- &nbsp; -->
                    <?probe &copy;?><script><![CDATA[const text = "&nbsp;";]]></script>
                    <text>&nbsp;|&custom;|&NotEqualTilde;</text>
                  </root>`;
                 const doc = new DOMParser().parseFromString(source, 'application/xml');
                 const root = doc.documentElement;
                 [root.localName, root.getAttribute('value'),
                  Array.from(root.childNodes).find(node => node.nodeType === 8).data,
                  Array.from(root.childNodes).find(node => node.nodeType === 7).data,
                  root.getElementsByTagName('script')[0].textContent,
                  root.getElementsByTagName('text')[0].textContent].join('|')"#
            ),
            "root|internal|\u{a9}| &nbsp; |&copy;|const text = \"&nbsp;\";|internal|\u{a9}|\u{2242}\u{338}"
        );
    });
}

#[test]
fn an_xml_document_made_by_script_keeps_its_names_and_is_written_as_xml() {
    on_page(|| {
        let mut page = page();
        assert_eq!(
            page.eval(
                "const doc = document.implementation.createDocument(null, null, null);
                 const e = doc.createElement('test:test');
                 doc.appendChild(e);
                 const empty = new XMLSerializer().serializeToString(doc);
                 e.setAttribute('test:test', 'gee');
                 const named = doc.createElementNS('urn:x', 'x:Item');
                 e.appendChild(named);
                 const br = doc.createElementNS('http://www.w3.org/1999/xhtml', 'br');
                 e.appendChild(br);
                 e.appendChild(doc.createTextNode('a\\u00a0<b>'));
                 const svg = document.implementation.createDocument('http://www.w3.org/2000/svg', 'svg', null);
                 [doc.constructor.name, doc.contentType, e.tagName, e.localName, e.prefix, e.namespaceURI,
                  named.tagName, named.localName, named.prefix, named.namespaceURI, br.tagName, empty,
                  new XMLSerializer().serializeToString(doc), svg.contentType, svg.rootElement.localName,
                  document.createElementNS(null, 'q').namespaceURI, new Document().constructor.name,
                  new Document().contentType, document.rootElement].join('|')"
            ),
            "XMLDocument|application/xml|test:test|test:test|||x:Item|Item|x|urn:x|br|<test:test/>|<test:test test:test=\"gee\"><x:Item xmlns:x=\"urn:x\"/><br xmlns=\"http://www.w3.org/1999/xhtml\" />a\u{a0}&lt;b&gt;</test:test>|image/svg+xml|svg||Document|application/xml|"
        );
    });
}

#[test]
fn response_xml_is_read_by_the_xml_parser_and_its_scripts_never_run() {
    on_page(|| {
        let mut page = page();
        page.runtime.set_permissions(verve::Permissions::all());
        page.eval(
            r#"globalThis.out = [];
               window.mark = 0;
               const get = (type, body) => {
                 const x = new XMLHttpRequest();
                 x.open('GET', 'data:' + type + ',' + encodeURIComponent(body), false);
                 x.send();
                 return x.responseXML;
               };
               const svg = get('text/xml', "<svg xmlns='http://www.w3.org/2000/svg'><script>window.mark = 1;</script></svg>");
               document.body.appendChild(svg.rootElement);
               const xhtml = get('application/xhtml+xml', "<html xmlns='http://www.w3.org/1999/xhtml'><body><script>window.mark = 2;</script></body></html>");
               document.body.appendChild(document.importNode(xhtml.getElementsByTagName('script')[0], true));
               const template = get('text/xml', "<template xmlns='http://www.w3.org/1999/xhtml'><test/></template>").documentElement;
               const plain = get('text/xml', '<test><message>Hi</message></test>');
               out.push(window.mark, svg.constructor.name, svg.contentType, xhtml.contentType,
                        template.childElementCount, template.content.firstChild.localName,
                        plain.documentElement.tagName + plain.documentElement.firstChild.tagName,
                        get('text/xml', '<a><b></a>'));"#,
        );
        page.settle();
        assert_eq!(
            page.eval("out.join('|')"),
            "0|Document|text/xml|application/xhtml+xml|0|test|testmessage|"
        );
    });
}

#[test]
fn a_qualified_name_is_validated_and_elements_are_found_by_it() {
    on_page(|| {
        let mut page = page();
        assert_eq!(
            page.eval(
                "const ns = 'http://example.com/';
                 const cases = [[null, 'f:oo'], [null, 'foo:'], [ns, 'f:o:o'], [ns, 'a:0'], [ns, '0:a'], [null, 'xmlns'],
                                [ns, 'xml:test'], ['http://www.w3.org/2000/xmlns/', 'xmlns:a'], [null, '\\u037Efoo'], [null, '}foo']];
                 const made = cases.map(([uri, name]) => named(() => document.createElementNS(uri, name)));
                 const odd = document.createElementNS(ns, 'f:o:o');
                 const box = document.createElement('div');
                 for (const [uri, name] of [[ns, 'a:abc'], [ns, 'abc'], ['http://www.w3.org/1999/xhtml', 'Abc'], ['http://www.w3.org/2000/svg', 'foreignObject']]) {
                   box.appendChild(document.createElementNS(uri, name));
                 }
                 const count = (name) => box.getElementsByTagName(name).length;
                 [made.join(), odd.prefix, odd.localName, count('a:abc'), count('abc'), count('ABC'), count('Abc'),
                  count('foreignObject'), count('foreignobject'), box.getElementsByTagNameNS(ns, 'abc').length,
                  box.getElementsByTagNameNS('', 'abc').length, named(() => document.implementation.createDocument(null, 'a:b'))].join('|')"
            ),
            "NamespaceError,InvalidCharacterError,ok,InvalidCharacterError,ok,NamespaceError,NamespaceError,ok,ok,InvalidCharacterError|f|o:o|1|1|0|0|1|0|2|0|NamespaceError"
        );
    });
}

#[test]
fn a_document_a_frame_makes_is_of_the_frames_classes() {
    on_page(|| {
        let mut page = page();
        page.document
            .load_html(&mut page.runtime, "http://page/", "<body></body>");
        page.settle();
        page.eval("var f = document.createElement('iframe'); document.body.appendChild(f);");
        page.settle();
        assert_eq!(
            page.eval(
                "const w = f.contentWindow;
                 w.eval(`var made = document.implementation.createDocument(null, 'x', document.implementation.createDocumentType('q', 'a', 'b'));`);
                 [w.made instanceof w.XMLDocument, w.made instanceof XMLDocument, w.made.doctype.name].join()"
            ),
            "true,false,q"
        );
    });
}

#[test]
fn a_frame_loads_xml_with_the_xml_parser_and_runs_its_scripts() {
    use std::collections::HashMap;
    use verve_dom::{LoadRequest, LoadResult, Loader};

    struct Served(HashMap<String, (Vec<u8>, &'static str)>);
    impl Loader for Served {
        fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
            let name = request.url.path().trim_start_matches('/');
            let (status, body, mime) = match self.0.get(name) {
                Some((body, mime)) => (200, body.clone(), *mime),
                None => (404, b"".to_vec(), "text/plain"),
            };
            done(LoadResult {
                status,
                url: request.url,
                mime: Some(mime.to_owned()),
                headers: Vec::new(),
                body: Ok(body),
            });
        }
        fn handles(&self, scheme: &str) -> bool {
            scheme == "http"
        }
    }

    on_page(|| {
        let mut files = HashMap::new();
        files.insert(
            "a.html".to_owned(),
            (
                br#"<!doctype html><body>
                  <iframe id="win" src="win1252.xml"></iframe>
                  <iframe id="xhtml" src="scripts.xhtml"></iframe>
                  <iframe id="bad" src="bad.xml"></iframe>
                </body>"#
                    .to_vec(),
                "text/html",
            ),
        );
        files.insert(
            "win1252.xml".to_owned(),
            (b"<\xff/>".to_vec(), "application/xml;charset=windows-1252"),
        );
        files.insert(
            "scripts.xhtml".to_owned(),
            (
                br#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
                  <div><script>parent.log.push('1');</script></div>
                  <template><script>parent.log.push('inert');</script></template>
                  <script>parent.log.push('2:' + document.contentType);</script>
                </body></html>"#
                    .to_vec(),
                "application/xhtml+xml",
            ),
        );
        files.insert("bad.xml".to_owned(), (b"<a><b></a>".to_vec(), "text/xml"));

        let mut page = Page::new(Options {
            loader: Some(Box::new(Served(files))),
            ..Options::default()
        });
        page.eval("globalThis.log = [];");
        page.document
            .navigate_initial(&mut page.runtime, "http://page/a.html");
        // A pump stops once the page can be shown: the frames load on the next ones.
        for _ in 0..50 {
            page.document.pump_loads(&mut page.runtime);
            page.settle();
            if !page.document.is_loading() {
                break;
            }
        }
        assert_eq!(
            page.eval(
                "const win = document.getElementById('win').contentDocument;
                 const xhtml = document.getElementById('xhtml').contentDocument;
                 const bad = document.getElementById('bad').contentDocument;
                 [win.constructor.name, win.contentType, win.characterSet,
                  new XMLSerializer().serializeToString(win),
                  xhtml.constructor.name, xhtml.contentType, log.join(','),
                  bad.documentElement.localName].join('|')"
            ),
            "XMLDocument|application/xml|windows-1252|<\u{00ff}/>|XMLDocument|application/xhtml+xml|1,2:application/xhtml+xml|parsererror"
        );
    });
}

#[test]
fn top_level_svg_and_xhtml_documents_load_their_scripts() {
    use std::collections::HashMap;
    use verve_dom::{LoadRequest, LoadResult, Loader};

    struct Served(HashMap<String, (Vec<u8>, &'static str)>);
    impl Loader for Served {
        fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
            let name = request.url.path().trim_start_matches('/');
            let (status, body, mime) = match self.0.get(name) {
                Some((body, mime)) => (200, body.clone(), *mime),
                None => (404, Vec::new(), "text/plain"),
            };
            done(LoadResult {
                status,
                url: request.url,
                mime: Some(mime.to_owned()),
                headers: Vec::new(),
                body: Ok(body),
            });
        }
        fn handles(&self, scheme: &str) -> bool {
            scheme == "http"
        }
    }

    on_page(|| {
        let mut files = HashMap::new();
        files.insert(
            "test.svg".to_owned(),
            (
                br#"<svg xmlns="http://www.w3.org/2000/svg"
                     xmlns:h="http://www.w3.org/1999/xhtml">
                  <h:script src="/report.js"></h:script>
                  <h:script>globalThis.svgOrder.push('inline');</h:script>
                  <rect width="1" height="1"/>
                </svg>"#
                    .to_vec(),
                "image/svg+xml",
            ),
        );
        files.insert(
            "report.js".to_owned(),
            (
                b"globalThis.svgScriptRan = true; globalThis.svgOrder.push('external');".to_vec(),
                "text/javascript",
            ),
        );
        let mut page = Page::new(Options {
            loader: Some(Box::new(Served(files))),
            ..Options::default()
        });
        page.eval(
            "globalThis.svgScriptRan = false; globalThis.svgOrder = [];
             document.addEventListener('DOMContentLoaded', () => svgOrder.push('dcl'));",
        );
        page.document
            .navigate_initial(&mut page.runtime, "http://page/test.svg");
        for _ in 0..50 {
            page.document.pump_loads(&mut page.runtime);
            page.settle();
            if !page.document.is_loading() {
                break;
            }
        }
        assert_eq!(
            page.eval(
                "String(globalThis.svgScriptRan) + '|' + document.documentElement.localName
                 + '|' + document.contentType + '|' + globalThis.svgOrder.join(',')"
            ),
            "true|svg|image/svg+xml|external,inline,dcl",
            "console: {}, events: {:?}",
            page.console(),
            page.document.take_load_events()
        );
    });

    on_page(|| {
        let mut files = HashMap::new();
        files.insert(
            "image.svg".to_owned(),
            (
                br#"<svg xmlns="http://www.w3.org/2000/svg"
                     xmlns:h="http://www.w3.org/1999/xhtml">
                  <h:script>globalThis.svgImageScriptRan = true;</h:script>
                </svg>"#
                    .to_vec(),
                "image/svg+xml",
            ),
        );
        let mut page = Page::new(Options {
            loader: Some(Box::new(Served(files))),
            ..Options::default()
        });
        page.document.load_html(
            &mut page.runtime,
            "http://page/index.html",
            "<script>globalThis.svgImageScriptRan = false;</script>\
             <img src='http://page/image.svg'>",
        );
        for _ in 0..50 {
            page.document.pump_loads(&mut page.runtime);
            page.settle();
            if !page.document.is_loading() {
                break;
            }
        }
        assert_eq!(page.eval("String(globalThis.svgImageScriptRan)"), "false");
    });

    on_page(|| {
        let mut files = HashMap::new();
        files.insert(
            "test.xhtml".to_owned(),
            (
                br#"<?xml version="1.0"?>
                <html xmlns="http://www.w3.org/1999/xhtml">
                  <head>
                    <style media="screen, print" id="test-style"></style>
                    <script src="/report.js"/>
                    <script>globalThis.xhtmlOrder.push('inline');</script>
                  </head>
                  <body><div id="log"/></body>
                </html>"#
                    .to_vec(),
                "application/xhtml+xml",
            ),
        );
        files.insert(
            "report.js".to_owned(),
            (
                b"globalThis.xhtmlOrder.push('external');".to_vec(),
                "text/javascript",
            ),
        );
        let mut page = Page::new(Options {
            loader: Some(Box::new(Served(files))),
            ..Options::default()
        });
        page.eval(
            "globalThis.xhtmlOrder = [];
             document.addEventListener('DOMContentLoaded', () => xhtmlOrder.push('dcl'));",
        );
        page.document
            .navigate_initial(&mut page.runtime, "http://page/test.xhtml");
        for _ in 0..50 {
            page.document.pump_loads(&mut page.runtime);
            page.settle();
            if !page.document.is_loading() {
                break;
            }
        }
        {
            let dom = page.document.dom();
            assert!(dom.is_connected(dom.head));
            assert!(dom.is_connected(dom.body));
            assert_eq!(dom.parent(dom.head), Some(dom.html));
            assert_eq!(dom.parent(dom.body), Some(dom.html));
        }
        assert_eq!(
            page.eval(
                "document.contentType + '|' + document.documentElement.localName
                 + '|' + document.getElementById('test-style').media
                 + '|' + globalThis.xhtmlOrder.join(',')"
            ),
            "application/xhtml+xml|html|screen, print|external,inline,dcl",
            "console: {}, events: {:?}",
            page.console(),
            page.document.take_load_events()
        );
    });
}
