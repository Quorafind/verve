//! What a selector reads beside its own element: what comes after it among its siblings, and
//! what its ancestors must have.

use super::{Combinator, Compound, Pseudo, Selector};
use crate::css::scope::Reach;

/// What a compound asks of the siblings after its element.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reads {
    /// Nothing.
    No,
    /// Only whether there is one (`:last-child`, `:only-child`).
    Edge,
    /// How many there are, or which of a kind (`:nth-last-child(2n)`, `:last-of-type`).
    Count,
    /// Something about some other element than the compound's own (`:is(.a .b:last-child)`).
    Elsewhere,
}

impl Compound {
    fn reads_after(&self) -> Reads {
        let mut out = Reads::No;
        let mut note = |reads: Reads| {
            out = match (out, reads) {
                (Reads::Elsewhere, _) | (_, Reads::Elsewhere) => Reads::Elsewhere,
                (Reads::Count, _) | (_, Reads::Count) => Reads::Count,
                (Reads::Edge, _) | (_, Reads::Edge) => Reads::Edge,
                _ => Reads::No,
            };
        };
        for pseudo in &self.pseudo {
            match pseudo {
                Pseudo::Nth {
                    a,
                    b,
                    last: true,
                    of_type,
                    of,
                } => note(if *a == 0 && *b == 1 && !*of_type && of.is_none() {
                    Reads::Edge
                } else {
                    Reads::Count
                }),
                Pseudo::Not(list) | Pseudo::Is(list) | Pseudo::Where(list) => {
                    for selector in &list.0 {
                        for (compound, _) in &selector.parts {
                            let inner = compound.reads_after();
                            note(if selector.parts.len() > 1 && inner != Reads::No {
                                Reads::Elsewhere
                            } else {
                                inner
                            });
                        }
                    }
                }
                Pseudo::Nth { of: Some(list), .. } => {
                    if list
                        .0
                        .iter()
                        .any(|s| s.parts.iter().any(|(c, _)| c.reads_after() != Reads::No))
                    {
                        note(Reads::Elsewhere);
                    }
                }
                _ => {}
            }
        }
        out
    }
}

impl Selector {
    /// The compounds of the selector that read what comes after their element among its
    /// siblings, as what each says of the element (the elements it could be), and whether it
    /// asks no more than whether anything does.
    pub(in crate::css) fn after_readers(&self) -> Vec<(Compound, bool)> {
        self.parts
            .iter()
            .filter_map(|(compound, _)| match compound.reads_after() {
                Reads::No => None,
                Reads::Edge => Some((compound.anchor(), true)),
                Reads::Count => Some((compound.anchor(), false)),
                Reads::Elsewhere => Some((Compound::default(), false)),
            })
            .collect()
    }

    /// The ids, classes and tags the elements above the subject must have for the selector to
    /// match: those of the compounds joined by descendant and child combinators, which are the
    /// subject's ancestors. Empty for a selector that reaches beyond its own tree.
    pub(in crate::css) fn ancestor_tokens(&self) -> Vec<u64> {
        use crate::css::bloom::{Kind, token};
        let mut out = Vec::new();
        if self.relative.is_some() || self.parts.iter().any(|(c, _)| c.reach != Reach::Own) {
            return out;
        }
        for pair in self.parts.windows(2) {
            if !matches!(pair[0].1, Combinator::Child | Combinator::Descendant) {
                break;
            }
            let ancestor = &pair[1].0;
            if let Some(tag) = &ancestor.tag {
                out.push(token(Kind::Tag, tag));
            }
            if let Some(id) = &ancestor.id {
                out.push(token(Kind::Id, id));
            }
            out.extend(ancestor.classes.iter().map(|c| token(Kind::Class, c)));
        }
        out
    }

    /// How many compounds the selector has.
    pub(in crate::css) fn part_count(&self) -> usize {
        self.parts.len()
    }
}
