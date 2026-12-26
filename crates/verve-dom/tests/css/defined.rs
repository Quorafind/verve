use crate::common::{on_page, style, styled};

#[test]
fn defined_restyles_cached_custom_elements_after_registration() {
    on_page(|| {
        let mut page = styled(
            "x-defined { color: rgb(1, 2, 3) } x-defined:defined { color: rgb(4, 5, 6) }
             div:defined { background-color: rgb(7, 8, 9) }",
            "<x-defined id=before></x-defined><div id=ordinary></div>",
        );
        assert_eq!(style(&mut page, "before", "color"), "rgb(1, 2, 3)");
        assert_eq!(
            page.eval("document.getElementById('before').matches(':defined')"),
            "false"
        );
        assert_eq!(
            page.eval("document.getElementById('ordinary').matches(':defined')"),
            "true"
        );
        assert_eq!(
            style(&mut page, "ordinary", "background-color"),
            "rgb(7, 8, 9)"
        );

        page.eval("customElements.define('x-defined', class extends HTMLElement {})");

        assert_eq!(style(&mut page, "before", "color"), "rgb(4, 5, 6)");
        assert_eq!(
            page.eval("document.getElementById('before').matches(':defined')"),
            "true"
        );
        page.eval("const after = document.createElement('x-defined'); after.id = 'after'; document.body.append(after)");
        assert_eq!(style(&mut page, "after", "color"), "rgb(4, 5, 6)");
    });
}

#[test]
fn failed_upgrade_remains_undefined_after_registration() {
    on_page(|| {
        let mut page = styled(
            "x-failure { color: rgb(1, 2, 3) } x-failure:defined { color: rgb(4, 5, 6) }",
            "<x-failure id=failed></x-failure>",
        );
        assert_eq!(style(&mut page, "failed", "color"), "rgb(1, 2, 3)");
        page.eval(
            "globalThis.failureAttempts = 0;
             customElements.define('x-failure', class extends HTMLElement {
                constructor() { super(); failureAttempts++; throw new Error('upgrade failed'); }
            })",
        );
        assert_eq!(
            page.eval("document.getElementById('failed').matches(':defined')"),
            "false"
        );
        assert_eq!(style(&mut page, "failed", "color"), "rgb(1, 2, 3)");
        page.eval("const failed = document.getElementById('failed'); failed.remove(); document.body.append(failed)");
        assert_eq!(page.eval("failureAttempts"), "1");
        assert_eq!(
            page.eval("document.getElementById('failed').matches(':defined')"),
            "false"
        );
    });
}

#[test]
fn defined_upgrade_restyles_has_ancestors_and_following_siblings() {
    on_page(|| {
        let mut page = styled(
            ".container { color: rgb(1, 2, 3) }
             .container:has(x-related:defined) { color: rgb(4, 5, 6) }
             .sibling { background-color: rgb(7, 8, 9) }
             x-related:defined + .sibling { background-color: rgb(10, 11, 12) }",
            "<div class=container id=container><x-related></x-related><div class=sibling id=sibling></div></div>",
        );
        assert_eq!(style(&mut page, "container", "color"), "rgb(1, 2, 3)");
        assert_eq!(
            style(&mut page, "sibling", "background-color"),
            "rgb(7, 8, 9)"
        );
        page.eval("customElements.define('x-related', class extends HTMLElement {})");
        assert_eq!(style(&mut page, "container", "color"), "rgb(4, 5, 6)");
        assert_eq!(
            style(&mut page, "sibling", "background-color"),
            "rgb(10, 11, 12)"
        );
        page.document.update();
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn defined_keeps_distinct_states_for_identical_siblings() {
    on_page(|| {
        let mut page = styled(
            "x-mixed { color: rgb(1, 2, 3) }
             x-mixed:defined { color: rgb(4, 5, 6) }",
            "<x-mixed></x-mixed><x-mixed></x-mixed>",
        );
        let colours = || "[...document.querySelectorAll('x-mixed')].map(e => getComputedStyle(e).color).join('|')";
        assert_eq!(page.eval(colours()), "rgb(1, 2, 3)|rgb(1, 2, 3)");
        page.eval(
            "let attempts = 0;
             customElements.define('x-mixed', class extends HTMLElement {
                 constructor() {
                     super();
                     if (++attempts === 2) throw new Error('upgrade failed');
                 }
             })",
        );
        assert_eq!(page.eval(colours()), "rgb(4, 5, 6)|rgb(1, 2, 3)");
    });
}

#[test]
fn defined_upgrade_restyles_preceding_has_sibling() {
    on_page(|| {
        let mut page = styled(
            ".anchor { color: rgb(1, 2, 3) }
             .anchor:has(+ x-next:defined) { color: rgb(4, 5, 6) }",
            "<div class=anchor id=anchor></div><x-next></x-next>",
        );
        assert_eq!(style(&mut page, "anchor", "color"), "rgb(1, 2, 3)");
        page.eval("customElements.define('x-next', class extends HTMLElement {})");
        assert_eq!(style(&mut page, "anchor", "color"), "rgb(4, 5, 6)");
        page.document.update();
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn defined_can_upgrade_a_disconnected_element() {
    on_page(|| {
        let mut page = styled("", "");
        assert_eq!(
            page.eval("globalThis.detached = document.createElement('x-detached'); detached.matches(':defined')"),
            "false"
        );
        page.eval("customElements.define('x-detached', class extends HTMLElement {})");
        assert_eq!(page.eval("detached.matches(':defined')"), "false");
        page.eval("customElements.upgrade(detached)");
        assert_eq!(page.eval("detached.matches(':defined')"), "true");
    });
}

#[test]
fn defined_upgrade_does_not_reenter_when_constructor_moves_element() {
    on_page(|| {
        let mut page = styled("", "<x-moving id=moving></x-moving>");
        page.eval(
            "globalThis.moveAttempts = 0;
             globalThis.definedDuringMove = null;
             customElements.define('x-moving', class extends HTMLElement {
                 constructor() {
                     super();
                     moveAttempts++;
                     definedDuringMove = this.matches(':defined');
                     if (moveAttempts < 3) {
                         this.remove();
                         document.body.append(this);
                     }
                 }
             })",
        );
        assert_eq!(page.eval("moveAttempts"), "1");
        assert_eq!(page.eval("definedDuringMove"), "false");
        assert_eq!(
            page.eval("document.getElementById('moving').matches(':defined')"),
            "true"
        );
        page.eval("customElements.upgrade(document.getElementById('moving'))");
        assert_eq!(page.eval("moveAttempts"), "1");
    });
}

#[test]
fn defined_copies_use_the_destination_registry_after_building_the_tree() {
    on_page(|| {
        let mut page = styled("", "<div id=source><b></b><x-copy></x-copy><i></i></div>");
        page.eval(
            "const frame = document.body.appendChild(document.createElement('iframe'));
             const other = frame.contentWindow;
             const inert = document.implementation.createHTMLDocument();
             const rawForeign = inert.createElement('x-foreign');
             const source = document.getElementById('source');
             class CopyElement extends HTMLElement {
                 constructor() {
                     super();
                     this.surroundings = [this.previousElementSibling?.localName,
                                          this.nextElementSibling?.localName].join('/');
                 }
             }
             const borrowedDefine = other.CustomElementRegistry.prototype.define;
             borrowedDefine.call(customElements, 'x-copy', CopyElement);
             borrowedDefine.call(other.customElements, 'x-foreign', class extends other.HTMLElement {});
             const original = source.querySelector('x-copy');
             const clone = source.cloneNode(true).querySelector('x-copy');
             const toInert = inert.importNode(original, false);
             const imported = document.importNode(toInert, false);
             const foreign = document.importNode(rawForeign, false);",
        );
        assert_eq!(
            page.eval(
                "[clone !== original, clone instanceof CopyElement, clone.matches(':defined'),
                  clone.surroundings, toInert.matches(':defined'),
                  imported instanceof CopyElement, imported.matches(':defined'),
                  foreign.matches(':defined')].join('|')"
            ),
            "true|true|true|b/i|false|true|true|false"
        );
    });
}
