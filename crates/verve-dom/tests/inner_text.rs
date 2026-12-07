//! `innerText` as the rendered text collection steps give it. The expectations come from the
//! HTML specification's algorithm (blocks break lines, paragraphs leave a blank one, whitespace
//! collapses), not from a run in Chrome.

mod common;

use common::{Page, on_page};
use verve_dom::Options;

fn inner_text_of(html: &str) -> String {
    let html = html.to_owned();
    on_page(move || {
        let mut page = Page::new(Options::default());
        page.eval(&format!(
            "document.body.innerHTML = `{html}`; window.box = document.body.firstElementChild"
        ));
        page.eval("JSON.stringify(box.innerText)")
    })
}

#[test]
fn rendered_text_follows_the_boxes() {
    let samples: [(&str, &str); 10] = [
        ("<div>a<div>b</div>c</div>", r#""a\nb\nc""#),
        ("<div><p>one</p><p>two</p></div>", r#""one\n\ntwo""#),
        ("<div>a<br>b<br><br>c</div>", r#""a\nb\n\nc""#),
        ("<div>  lots   of\n  space  </div>", r#""lots of space""#),
        ("<div>a <b> b</b> <i>c </i>d</div>", r#""a b c d""#),
        (
            "<div>shown<span style='display:none'>hidden</span><script>x</script></div>",
            r#""shown""#,
        ),
        (
            "<div style='text-transform:uppercase'>up <em>and</em> away</div>",
            r#""UP AND AWAY""#,
        ),
        ("<pre>  keep\n  this</pre>", r#""  keep\n  this""#),
        (
            "<table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>",
            r#""a\tb\nc\td""#,
        ),
        ("<ul><li>one</li><li>two</li></ul>", r#""one\ntwo""#),
    ];
    for (html, expected) in samples {
        assert_eq!(inner_text_of(html), expected, "{html}");
    }
}

#[test]
fn text_that_is_not_rendered_reads_as_its_text_content() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const el = document.createElement('div');
                el.innerHTML = 'a  <b>b</b>\n';
                const detached = JSON.stringify(el.innerText);
                el.style.display = 'none';
                document.body.append(el);
                detached + JSON.stringify(el.innerText)
                "#
            ),
            r#""a  b\n""a  b\n""#
        );
    });
}

#[test]
fn spaces_go_at_line_edges_and_unrendered_content_is_left_out() {
    let samples: [(&str, &str); 14] = [
        ("<div>abc <br> def</div>", r#""abc\ndef""#),
        ("<div>abc <img> def</div>", r#""abc  def""#),
        (
            "<div>123<span style='display:inline-block'> abc </span>def</div>",
            r#""123abcdef""#,
        ),
        ("<div><p>abc</p> <p>def</p></div>", r#""abc\n\ndef""#),
        (
            "<div style='white-space:pre-line'>abc \n def</div>",
            r#""abc\ndef""#,
        ),
        (
            "<div><textarea>abc</textarea><video>def</video></div>",
            r#""""#,
        ),
        (
            "<div><select><option>one</option><option>two</option></select></div>",
            r#""one\ntwo""#,
        ),
        ("<div>a<option>123</option>bc</div>", r#""a\n123\nbc""#),
        (
            "<div><details><summary>abc</summary>123</details></div>",
            r#""abc""#,
        ),
        (
            "<div><table><tr><td>abc<tr><td>def</table></div>",
            r#""abc\ndef""#,
        ),
        (
            "<div>abc<span style='float:left'>123</span>def</div>",
            r#""abc\n123\ndef""#,
        ),
        (
            "<div style='display:flex'><span>1</span> <span>2</span></div>",
            r#""1\n2""#,
        ),
        (
            "<div><ruby>abc<rp>(</rp><rt>def</rt><rp>)</rp></ruby></div>",
            r#""abcdef""#,
        ),
        (
            "<div lang=tr style='text-transform:uppercase'>i \u{131}</div>",
            "\"\u{130} I\"",
        ),
    ];
    for (html, expected) in samples {
        assert_eq!(inner_text_of(html), expected, "{html}");
    }
}

#[test]
fn the_parser_reads_a_carriage_return_as_a_newline() {
    assert_eq!(
        inner_text_of("<pre>abc\rdef\r\nghi</pre>"),
        r#""abc\ndef\nghi""#
    );
}

#[test]
fn setting_the_text_makes_lines_and_joins_neighbouring_text() {
    let out = on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.body.innerHTML = '<div id=a></div><p>x<b>old</b>y</p>';
            const a = document.getElementById('a');
            a.innerText = 'one\r\ntwo\rthree\n';
            const set = a.innerHTML;
            a.innerText = undefined;
            const p = document.querySelector('p');
            p.querySelector('b').outerText = 'new';
            let threw = '';
            try { document.createElement('i').outerText = ''; } catch (e) { threw = e.name; }
            window.result = [set, a.innerHTML, p.innerHTML, p.childNodes.length, threw].join('|');
            "#,
        );
        page.eval("result")
    });
    assert_eq!(
        out,
        "one<br>two<br>three<br>|undefined|xnewy|1|NoModificationAllowedError"
    );
}
