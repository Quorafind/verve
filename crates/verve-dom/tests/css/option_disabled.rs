use crate::common::{on_page, style, styled};

#[test]
fn select_disabled_updates_options_groups_and_has_subjects() {
    on_page(|| {
        let mut page = styled(
            "option, optgroup { color: rgb(1, 2, 3) }
             option:disabled, optgroup:disabled { color: rgb(4, 5, 6) }
             .subject:has(option:disabled), .subject:has(optgroup:disabled) { background: rgb(7, 8, 9) }
             .before:has(+ select option:disabled) { color: rgb(10, 11, 12) }",
            "<div class=subject id=subject><div class=before id=before></div>
               <select id=select><optgroup id=group label=g><option id=option>item</option></optgroup></select>
             </div>",
        );
        for disabled in [false, true, false] {
            page.eval(&format!(
                "document.getElementById('select').disabled = {disabled}"
            ));
            let color = if disabled {
                "rgb(4, 5, 6)"
            } else {
                "rgb(1, 2, 3)"
            };
            let background = if disabled {
                "rgb(7, 8, 9)"
            } else {
                "rgba(0, 0, 0, 0)"
            };
            let sibling = if disabled {
                "rgb(10, 11, 12)"
            } else {
                "rgb(0, 0, 0)"
            };
            assert_eq!(style(&mut page, "option", "color"), color);
            assert_eq!(style(&mut page, "group", "color"), color);
            assert_eq!(style(&mut page, "subject", "background-color"), background);
            assert_eq!(style(&mut page, "before", "color"), sibling);
            assert_eq!(
                page.eval("document.getElementById('option').matches(':enabled')"),
                (!disabled).to_string()
            );
            page.document.update();
            assert!(page.document.restyle_disagreements().is_empty());
        }
    });
}

#[test]
fn disabled_select_uses_first_legend_and_nearest_select() {
    on_page(|| {
        let mut page = styled(
            "",
            "<fieldset disabled>
               <legend><select><optgroup id=legend-group label=g><option id=legend-option>x</option></optgroup></select></legend>
               <legend><select><optgroup id=second-group label=g><option id=second-option>x</option></optgroup></select></legend>
             </fieldset>
             <select id=outer disabled></select><select id=inner><optgroup id=group label=g><option id=option>x</option></optgroup></select>",
        );
        for (id, disabled) in [
            ("legend-group", false),
            ("legend-option", false),
            ("second-group", true),
            ("second-option", true),
            ("group", false),
            ("option", false),
        ] {
            assert_eq!(
                page.eval(&format!(
                    "document.getElementById('{id}').matches(':disabled')"
                )),
                disabled.to_string(),
                "{id}"
            );
        }
        page.eval("document.getElementById('outer').append(document.getElementById('inner'))");
        assert_eq!(
            page.eval("document.getElementById('option').matches(':disabled')"),
            "false"
        );
        page.eval("document.getElementById('inner').disabled = true");
        assert_eq!(
            page.eval("document.getElementById('option').matches(':disabled')"),
            "true"
        );
        page.eval("globalThis.detachedGroup = document.getElementById('group'); document.getElementById('inner').remove()");
        assert_eq!(page.eval("detachedGroup.matches(':disabled')"), "true");
    });
}

#[test]
fn disabled_option_and_group_keep_their_own_state() {
    on_page(|| {
        let mut page = styled(
            "",
            "<select id=select><optgroup id=group label=g><option id=option>x</option></optgroup></select>",
        );
        page.eval("document.getElementById('group').disabled = true");
        assert_eq!(
            page.eval("document.getElementById('option').matches(':disabled')"),
            "true"
        );
        page.eval("document.getElementById('group').disabled = false; document.getElementById('option').disabled = true");
        assert_eq!(
            page.eval("document.getElementById('option').matches(':disabled')"),
            "true"
        );
        assert_eq!(
            page.eval("document.getElementById('group').matches(':enabled')"),
            "true"
        );
    });
}

#[test]
fn fieldset_disabled_restyles_nested_has_and_respects_legend() {
    on_page(|| {
        let mut page = styled(
            ".subject:has(option:disabled), .subject:has(optgroup:disabled) { color: rgb(4, 5, 6) }
             .before:has(+ .subject option:disabled) { color: rgb(7, 8, 9) }",
            "<fieldset id=fieldset>
               <legend><select><option id=legend-option>x</option></select></legend>
               <div class=before id=before></div>
               <div class=subject id=subject><select><optgroup id=group label=g><option id=option>x</option></optgroup></select></div>
             </fieldset>",
        );
        for disabled in [false, true, false] {
            page.eval(&format!(
                "document.getElementById('fieldset').disabled = {disabled}"
            ));
            assert_eq!(
                page.eval("document.getElementById('legend-option').matches(':enabled')"),
                "true"
            );
            assert_eq!(
                page.eval("document.getElementById('option').matches(':disabled')"),
                disabled.to_string()
            );
            assert_eq!(
                page.eval("document.getElementById('group').matches(':disabled')"),
                disabled.to_string()
            );
            assert_eq!(
                style(&mut page, "subject", "color"),
                if disabled {
                    "rgb(4, 5, 6)"
                } else {
                    "rgb(0, 0, 0)"
                }
            );
            assert_eq!(
                style(&mut page, "before", "color"),
                if disabled {
                    "rgb(7, 8, 9)"
                } else {
                    "rgb(0, 0, 0)"
                }
            );
            page.document.update();
            assert!(page.document.restyle_disagreements().is_empty());
        }
    });
}

#[test]
fn disabled_select_ignores_blocked_and_foreign_ancestors() {
    on_page(|| {
        let mut page = styled("", "");
        page.eval(
            "const select = document.createElement('select');
             select.disabled = true;
             document.body.append(select);
             const datalist = document.createElement('datalist');
             const blocked = document.createElement('option');
             blocked.id = 'blocked';
             select.append(datalist);
             datalist.append(blocked);
             const outer = document.createElement('optgroup');
             const inner = document.createElement('optgroup');
             const nested = document.createElement('option');
             inner.id = 'inner';
             nested.id = 'nested';
             select.append(outer);
             outer.append(inner);
             inner.append(nested);
             const foreignSelect = document.createElementNS('urn:test', 'select');
             const foreignOption = document.createElementNS('urn:test', 'option');
             const htmlOption = document.createElement('option');
             const foreignFieldset = document.createElementNS('urn:test', 'fieldset');
             const normalSelect = document.createElement('select');
             const normalOption = document.createElement('option');
             foreignOption.id = 'foreign-option';
             htmlOption.id = 'html-option';
             normalOption.id = 'normal-option';
             foreignSelect.setAttribute('disabled', '');
             foreignFieldset.setAttribute('disabled', '');
             document.body.append(foreignSelect);
             foreignSelect.append(foreignOption, htmlOption);
             document.body.append(foreignFieldset);
             foreignFieldset.append(normalSelect);
             normalSelect.append(normalOption);",
        );
        assert_eq!(
            page.eval("document.getElementById('inner').matches(':disabled')"),
            "true"
        );
        for id in [
            "blocked",
            "nested",
            "foreign-option",
            "html-option",
            "normal-option",
        ] {
            assert_eq!(
                page.eval(&format!(
                    "document.getElementById('{id}').matches(':disabled')"
                )),
                "false",
                "{id}"
            );
        }
        assert_eq!(
            page.eval("document.getElementById('foreign-option').matches(':enabled')"),
            "false"
        );
    });
}

#[test]
fn option_group_disabled_and_select_lookup_use_distinct_boundaries() {
    on_page(|| {
        let mut page = styled("", "");
        page.eval(
            "const select = document.createElement('select');
             const outer = document.createElement('optgroup');
             const inner = document.createElement('optgroup');
             const option = document.createElement('option');
             const selected = document.createElement('selectedcontent');
             const selectedOption = document.createElement('option');
             const disabledSelect = document.createElement('select');
             const otherSelected = document.createElement('selectedcontent');
             const blockedOption = document.createElement('option');
             outer.disabled = true;
             disabledSelect.disabled = true;
             inner.id = 'inner-group';
             option.id = 'inner-option';
             selectedOption.id = 'selected-option';
             blockedOption.id = 'blocked-option';
             document.body.append(select, disabledSelect);
             select.append(outer);
             outer.append(inner, selected);
             inner.append(option);
             selected.append(selectedOption);
             disabledSelect.append(otherSelected);
             otherSelected.append(blockedOption);",
        );
        for (id, disabled) in [
            ("inner-group", false),
            ("inner-option", false),
            ("selected-option", true),
            ("blocked-option", false),
        ] {
            assert_eq!(
                page.eval(&format!(
                    "document.getElementById('{id}').matches(':disabled')"
                )),
                disabled.to_string(),
                "{id}"
            );
        }
    });
}
