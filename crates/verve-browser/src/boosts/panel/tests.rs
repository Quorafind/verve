use super::*;
use crate::boosts::editor::tests::editor;

fn buttons(blocks: &[Block]) -> Vec<&Button> {
    blocks
        .iter()
        .flat_map(|block| match block {
            Block::Row(cells) | Block::Wrap(cells) => cells.as_slice(),
            _ => &[],
        })
        .filter_map(|cell| match cell {
            Cell::Button(button) => Some(button),
            _ => None,
        })
        .collect()
}

#[test]
fn every_section_has_unique_keys_and_names_for_screen_readers() {
    let sections = [
        Section::Design,
        Section::Custom(Field::Font),
        Section::Elements,
        Section::Element(Part::Selector),
        Section::Css,
        Section::Javascript,
        Section::Confirm,
    ]
    .into_iter()
    .chain(Property::ALL.map(|p| Section::Element(Part::Property(p))));
    for section in sections {
        let mut model = editor(section);
        if matches!(section, Section::Element(_)) {
            model.select_for_test("aside");
        }
        let panel = Panel::new(&model, "Personal");
        let footer = Block::Row(panel.footer.clone());
        let mut all = buttons(&panel.body);
        all.extend(buttons(std::slice::from_ref(&footer)));
        all.extend(&panel.sections);
        all.extend(&panel.toggle);
        all.push(&panel.close);
        let mut keys: Vec<_> = all.iter().map(|b| b.key.as_str()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), all.len(), "{section:?}");
        for button in all {
            // 只有符号的按钮也要能读出用途。
            assert!(
                button.name.chars().any(char::is_alphanumeric),
                "{section:?} {button:?}"
            );
        }
        let editors = panel
            .body
            .iter()
            .filter_map(|block| match block {
                Block::Editor { single, .. } => Some(*single),
                _ => None,
            })
            .collect::<Vec<_>>();
        let expected = model.text().map(|(_, single)| single);
        assert_eq!(editors, expected.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn elements_can_only_be_picked_while_the_boost_is_on() {
    for section in [Section::Design, Section::Elements] {
        for enabled in [true, false] {
            let mut model = editor(section);
            if !enabled {
                model.toggle_for_test();
            }
            let panel = Panel::new(&model, "Personal");
            let picks = buttons(&panel.body)
                .iter()
                .filter(|b| matches!(b.action, Action::Section(Section::Picker(_))))
                .count();
            assert_eq!(picks, if enabled { 2 } else { 0 }, "{section:?}");
        }
    }
}

#[test]
fn a_script_is_confirmed_away_from_the_save_button() {
    let panel = Panel::new(&editor(Section::Confirm), "Personal");
    assert!(panel.toggle.is_none() && panel.sections.is_empty());
    let Some(Cell::Button(first)) = panel.footer.first() else {
        panic!("no action");
    };
    assert_eq!(first.action, Action::Trust);
    let last = |panel: &Panel| match panel.footer.last() {
        Some(Cell::Button(last)) => last.action,
        _ => panic!("no action"),
    };
    assert_eq!(last(&panel), Action::Section(Section::Javascript));
    let editing = Panel::new(&editor(Section::Javascript), "Personal");
    assert_eq!(last(&editing), Action::Save);
    assert!(
        panel
            .body
            .contains(&Block::Site("https://example.test".into()))
    );
}
