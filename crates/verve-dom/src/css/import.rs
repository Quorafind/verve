//! `@import` (CSS Cascade 5 §2): which sheets a sheet brings in, and what the conditions and the
//! layer of the rule that names one put around its rules.

use super::media::{Environment, MediaQuery};
use super::sheet::leading_statements;
use super::supports;
use super::syntax::split_outside;
use crate::cssom::{ImportPrelude, media_text};

/// What the `@import`s an imported sheet came through put around its rules. The default is that
/// of a sheet nothing imported: nothing.
#[derive(Clone, Debug, Default)]
pub(crate) struct ImportScope {
    /// The media queries of each rule on the way, all of which must hold.
    pub(super) media: Vec<MediaQuery>,
    /// The layer the rules are in, as the prefix of what is inside it: `""`, or `"a.b."`.
    pub(super) path: String,
    /// The layers named before the rule was, which come before the ones the sheet names.
    pub(super) before: Vec<String>,
    /// The scope() modifiers on the path from the owning sheet to this import.
    pub(super) scopes: Vec<String>,
}

impl ImportScope {
    /// Whether the media the sheet was imported for is the one there is.
    pub(crate) fn applies(&self, env: &Environment) -> bool {
        self.media.iter().all(|query| query.matches(env))
    }
}

/// One `@import` of a sheet.
#[derive(Debug)]
pub(crate) struct Import {
    /// The address, as written.
    pub href: String,
    /// The rule's own words, which tell apart two imports of one sheet into two layers.
    pub rule: String,
    pub scope: ImportScope,
}

/// The sheets `text`, itself brought in under `inside`, imports: those of its `@import`s that
/// stand before its other rules and whose `supports()` holds. `unnamed` makes the name of the
/// `nth` import's layer when the rule gives it none.
pub(crate) fn imports(
    text: &str,
    inside: &ImportScope,
    unnamed: impl Fn(usize) -> String,
) -> Vec<Import> {
    let mut found = Vec::new();
    let mut before = inside.before.clone();
    for rule in leading_statements(text) {
        let Some(statement) = rule.strip_suffix(';').and_then(|r| r.strip_prefix('@')) else {
            // An empty statement is nothing; any other rule ends the place for imports.
            if rule.trim_matches([';', ' ', '\n']).is_empty() {
                continue;
            }
            break;
        };
        let end = statement
            .find(|c: char| !c.is_ascii_alphabetic() && c != '-')
            .unwrap_or(statement.len());
        let (name, prelude) = statement.split_at(end);
        match name.to_ascii_lowercase().as_str() {
            "charset" => {}
            "layer" => before.extend(
                split_outside(prelude, ',')
                    .iter()
                    .map(|layer| format!("{}{}", inside.path, layer.trim())),
            ),
            "import" => {
                let Some(import) = ImportPrelude::parse(prelude).filter(is_supported) else {
                    continue;
                };
                let mut scope = ImportScope {
                    media: inside.media.clone(),
                    path: inside.path.clone(),
                    before: before.clone(),
                    scopes: inside.scopes.clone(),
                };
                if !import.media.is_empty() {
                    scope
                        .media
                        .push(MediaQuery::new(&media_text(&import.media)));
                }
                if let Some(layer) = &import.layer {
                    let layer = if layer.is_empty() {
                        unnamed(found.len())
                    } else {
                        before.push(format!("{}{layer}", inside.path));
                        layer.clone()
                    };
                    scope.path = format!("{}{layer}.", inside.path);
                }
                if let Some(import_scope) = import.scope {
                    scope.scopes.push(import_scope);
                }
                found.push(Import {
                    href: import.href,
                    rule,
                    scope,
                });
            }
            _ => break,
        }
    }
    found
}

/// The layer an `@import` of `prelude` puts its sheet in, when it has a name: the sheet that
/// imports declares it whether or not the other ever comes.
pub(super) fn named_layer(prelude: &str) -> Option<String> {
    ImportPrelude::parse(prelude)
        .filter(is_supported)?
        .layer
        .filter(|name| !name.is_empty())
}

fn is_supported(import: &ImportPrelude) -> bool {
    (import.supports.as_deref()).is_none_or(supports::evaluate_bare)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<Import> {
        imports(text, &ImportScope::default(), |nth| {
            format!("unnamed-{nth}")
        })
    }

    #[test]
    fn an_import_is_put_in_its_layer_after_the_layers_named_before_it() {
        let found =
            read("@layer base, theme; @import 'a.css' layer(theme.dark); @import 'b.css' layer;");
        assert_eq!(found[0].href, "a.css");
        assert_eq!(found[0].scope.path, "theme.dark.");
        assert_eq!(found[0].scope.before, ["base", "theme"]);
        assert_eq!(found[1].scope.path, "unnamed-1.");
        assert_eq!(found[1].scope.before, ["base", "theme", "theme.dark"]);
    }

    #[test]
    fn an_import_inside_an_import_is_inside_its_layer_and_its_media() {
        let outer = read("@import 'a.css' layer(a) screen;").remove(0).scope;
        let inner = imports("@import 'b.css' layer(b) print;", &outer, |_| String::new());
        assert_eq!(inner[0].scope.path, "a.b.");
        assert_eq!(inner[0].scope.media.len(), 2);
        assert!(outer.applies(&Environment::default()));
        assert!(!inner[0].scope.applies(&Environment::default()));
    }

    #[test]
    fn an_import_that_is_not_supported_or_not_first_is_none() {
        assert_eq!(read("@import 'a.css' supports(display: grid);").len(), 1);
        assert_eq!(
            read("@import 'a.css' supports(not (display: grid));").len(),
            0
        );
        assert_eq!(
            read("@import 'a.css'; p { color: red } @import 'b.css';").len(),
            1
        );
    }

    #[test]
    fn leading_imports_stop_at_the_first_block_and_preserve_comment_boundaries() {
        let found = read(
            "/* header; { */ @layer base; /* } */ @ImPoRt /* ; { */ 'a.css' layer(a); @layer base { p {} } @import 'late.css';",
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].href, "a.css");
        assert_eq!(found[0].scope.before, ["base"]);
        assert!(leading_statements("/* notes */ @layer theme { p { color: red } }").is_empty());
        assert!(leading_statements("div {} @import 'late.css';").is_empty());
        assert_eq!(read("/* ignored */ @import 'last.css'")[0].href, "last.css");
        assert_eq!(
            read("@import 'semi;{in-name}.css'; /* unterminated").len(),
            1
        );
    }

    #[test]
    fn a_semicolon_inside_a_url_does_not_end_the_import() {
        let found = read("@import url(data:text/css;charset=utf-8,p%7B%7D) layer(a)");
        assert_eq!(found[0].href, "data:text/css;charset=utf-8,p%7B%7D");
        assert_eq!(found[0].scope.path, "a.");
    }

    #[test]
    fn scope_modifiers_are_preserved_and_nested() {
        let outer = read("@import 'a.css' scope((.outer) to (.limit));").remove(0);
        assert_eq!(outer.scope.scopes, ["(.outer) to (.limit)"]);
        let inner = imports("@import 'b.css' scope();", &outer.scope, |_| String::new());
        assert_eq!(inner[0].scope.scopes, ["(.outer) to (.limit)", ""]);
        assert!(read("@import 'bad.css' scope(not-a-scope);").is_empty());
        assert!(read("@import 'bad.css' scope((.root,));").is_empty());
    }

    #[test]
    fn import_modifiers_can_appear_in_any_order_once_each() {
        for tail in [
            "layer(theme) scope((.root)) supports(display: grid) screen",
            "supports(display: grid) scope((.root)) layer(theme) screen",
            "scope((.root)) supports(display: grid) layer(theme) screen",
        ] {
            let parsed = ImportPrelude::parse(&format!("'a.css' {tail}"))
                .expect("valid import modifiers parse");
            assert_eq!(parsed.layer.as_deref(), Some("theme"));
            assert_eq!(parsed.scope.as_deref(), Some("(.root)"));
            assert_eq!(parsed.supports.as_deref(), Some("display: grid"));
            assert_eq!(parsed.media, ["screen"]);
        }
        assert!(ImportPrelude::parse("'a.css' scope((.root)) scope((.other))").is_none());
    }
}
