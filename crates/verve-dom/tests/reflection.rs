//! Reflected attributes: properties that read and write an element's content attribute by the
//! HTML standard's rules — enumerated keywords, numbers parsed out of text, the obsolete
//! attributes old pages still set.

mod common;

use common::{Page, on_page};
use verve_dom::Options;

#[test]
fn an_enumerated_attribute_gives_its_keyword_or_its_default() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                const div = document.createElement('div');
                const out = [];
                div.setAttribute('dir', 'RTL'); out.push(div.dir);
                div.setAttribute('dir', 'sideways'); out.push(JSON.stringify(div.dir));
                const img = document.createElement('img');
                out.push(String(img.crossOrigin));
                img.setAttribute('crossorigin', ''); out.push(img.crossOrigin);
                img.setAttribute('crossorigin', 'nonsense'); out.push(img.crossOrigin);
                img.crossOrigin = null; out.push(img.hasAttribute('crossorigin'));
                const video = document.createElement('video');
                out.push(video.preload);
                video.setAttribute('preload', ''); out.push(video.preload);
                const track = document.createElement('track');
                track.setAttribute('kind', 'bogus'); out.push(track.kind);
                return out.join('|');
            })()
        "#
            ),
            "rtl|\"\"|null|anonymous|anonymous|false|metadata|auto|metadata"
        );
    });
}

#[test]
fn numbers_are_parsed_out_of_the_attribute_as_the_standard_says() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                const out = [];
                const a = document.createElement('a');
                a.setAttribute('tabindex', ' 5%'); out.push(a.tabIndex);
                a.tabIndex = 2147483648; out.push(a.getAttribute('tabindex'));
                const input = document.createElement('input');
                out.push(input.size);
                input.setAttribute('size', '0'); out.push(input.size);
                try { input.size = 0; out.push('set'); } catch (e) { out.push(e.name); }
                try { input.maxLength = -1; out.push('set'); } catch (e) { out.push(e.name); }
                const td = document.createElement('td');
                td.setAttribute('colspan', '5000'); out.push(td.colSpan);
                td.setAttribute('rowspan', 'x'); out.push(td.rowSpan);
                const img = document.createElement('img');
                img.hspace = 4294967295; out.push(img.getAttribute('hspace'));
                const meter = document.createElement('meter');
                meter.setAttribute('max', '1000');
                meter.setAttribute('value', ' 1.5e2x'); out.push(meter.value);
                try { meter.value = NaN; out.push('set'); } catch (e) { out.push(e.name); }
                meter.value = 1e25; out.push(meter.getAttribute('value'));
                return out.join('|');
            })()
        "#
            ),
            "5|-2147483648|20|20|IndexSizeError|IndexSizeError|1000|1|0|150|TypeError|1e+25"
        );
    });
}

#[test]
fn obsolete_elements_have_their_interfaces_and_attributes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                const out = ['marquee', 'frameset', 'frame', 'dir', 'font', 'param']
                    .map(tag => document.createElement(tag).constructor.name);
                const div = document.createElement('div');
                div.align = 'center'; out.push(div.getAttribute('align'));
                const body = document.createElement('body');
                body.bgColor = null; out.push(JSON.stringify(body.getAttribute('bgcolor')));
                const marquee = document.createElement('marquee');
                out.push(marquee.scrollAmount, marquee.direction);
                out.push('align' in document.createElement('span'));
                return out.join('|');
            })()
        "#
            ),
            "HTMLMarqueeElement|HTMLFrameSetElement|HTMLFrameElement|HTMLDirectoryElement|HTMLFontElement|HTMLParamElement|center|\"\"|6|left|false"
        );
    });
}

#[test]
fn a_class_accessor_stands_over_the_attribute_it_reflects() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                const out = [];
                const input = document.createElement('input');
                input.setAttribute('type', 'CHECKBOX'); out.push(input.type);
                const button = document.createElement('button');
                out.push(button.type);
                const a = document.createElement('a');
                a.setAttribute('href', '/x'); out.push(a.href.endsWith('/x'));
                const area = document.createElement('area');
                area.target = '_blank'; out.push(area.getAttribute('target'));
                const div = document.createElement('div');
                div.inert = true; out.push(div.hasAttribute('inert'));
                div.inert = false; out.push(div.hasAttribute('inert'));
                return out.join('|');
            })()
        "#
            ),
            "checkbox|submit|true|_blank|true|false"
        );
    });
}

#[test]
fn class_aria_nonce_and_the_document_reflect_as_html_has_them() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                const out = [];
                const div = document.createElement('div');
                div.setAttribute('class', '  a\u00a0b   c ');
                out.push(JSON.stringify(div.getAttribute('class')), div.classList.length);
                div.classList.add('d'); out.push(div.className);
                out.push(String(div.ariaLabel)); div.ariaLabel = 'x';
                out.push(div.getAttribute('aria-label')); div.ariaLabel = undefined;
                out.push(div.hasAttribute('aria-label'), String(div.role));
                const link = document.createElement('link');
                link.setAttribute('nonce', 'abc'); link.nonce = 'def';
                out.push(link.getAttribute('nonce'), link.nonce);
                link.setAttribute('nonce', 'ghi'); out.push(link.nonce, link.cloneNode().nonce);
                const img = document.createElement('img');
                out.push(String(img.crossOrigin)); img.setAttribute('crossorigin', '');
                img.crossOrigin = undefined; out.push(img.hasAttribute('crossorigin'));
                document.body.setAttribute('bgcolor', 'red');
                out.push(document.bgColor); document.fgColor = null;
                out.push(JSON.stringify(document.body.getAttribute('text')));
                document.documentElement.setAttribute('dir', 'RTL'); out.push(document.dir);
                document.documentElement.removeAttribute('dir');
                try { document.body = document.createElement('div'); } catch (e) { out.push(e.name); }
                const p = document.createElement('progress');
                p.setAttribute('max', '-3'); p.setAttribute('value', '7');
                out.push(p.max, p.value, p.position);
                const canvas = document.createElement('canvas');
                canvas.setAttribute('width', '4294967295'); out.push(canvas.width);
                canvas.width = 4294967295; out.push(canvas.getAttribute('width'));
                div.setAttribute('data-foo-bar', 'v');
                out.push(String(div.dataset['foo-bar']), 'foo-bar' in div.dataset, div.dataset.fooBar);
                return out.join('|');
            })()
        "#
            ),
            "\"  a\u{a0}b   c \"|2|a\u{a0}b c d|null|x|false|null|abc|def|ghi|ghi|null|false|red|\"\"|rtl|HierarchyRequestError|1|1|1|300|300|undefined|false|v"
        );
    });
}
