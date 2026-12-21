//! Grammars read from their text in the value definition syntax: types and their ranges,
//! keywords, combinators and multipliers.

/// A grammar in the value definition syntax.
#[derive(Clone, Debug)]
pub(super) enum Node {
    Keyword(String),
    /// `<length [0,∞]>`: a type, and the range a literal value of it must be in.
    Type(String, Option<(f64, f64)>),
    /// `<'margin-top'>`: the grammar of another property.
    Property(String),
    /// `,` or `/` as written.
    Literal(char),
    /// `name( … )`: a function whose arguments the grammar inside takes.
    Function(String, Box<Node>),
    Sequence(Vec<Node>),
    /// `&&`: all of them, in any order.
    All(Vec<Node>),
    /// `||`: one or more of them, in any order.
    Any(Vec<Node>),
    /// `|`: one of them.
    One(Vec<Node>),
    /// A multiplier: from `min` to `max` of it, separated by commas when `comma` (`#`).
    Repeat {
        node: Box<Node>,
        min: usize,
        max: usize,
        comma: bool,
    },
    /// `!`: the group must take at least one value.
    Required(Box<Node>),
}

/// The pieces of a grammar's text.
#[derive(Clone, Debug, PartialEq)]
enum Piece {
    Word(String),
    Angle(String),
    Quoted(String),
    Function(String),
    Open,
    Close,
    CloseParen,
    Bar,
    Bars,
    Ands,
    Star,
    Plus,
    Question,
    Hash,
    Bang,
    Braces(usize, usize),
    Literal(char),
}

#[allow(clippy::too_many_lines)]
fn pieces(text: &str) -> Vec<Piece> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c.is_whitespace() {
            at += 1;
            continue;
        }
        match c {
            '<' => {
                let end = chars[at..].iter().position(|c| *c == '>').map(|e| at + e);
                let end = end.expect("a closed <type>");
                let inner: String = chars[at + 1..end].iter().collect();
                at = end + 1;
                if let Some(name) = inner.strip_prefix('\'') {
                    out.push(Piece::Quoted(name.trim_end_matches('\'').to_owned()));
                } else {
                    out.push(Piece::Angle(inner));
                }
            }
            '[' => {
                out.push(Piece::Open);
                at += 1;
            }
            ']' => {
                out.push(Piece::Close);
                at += 1;
            }
            ')' => {
                out.push(Piece::CloseParen);
                at += 1;
            }
            '|' if chars.get(at + 1) == Some(&'|') => {
                out.push(Piece::Bars);
                at += 2;
            }
            '|' => {
                out.push(Piece::Bar);
                at += 1;
            }
            '&' => {
                out.push(Piece::Ands);
                at += 2;
            }
            '*' => {
                out.push(Piece::Star);
                at += 1;
            }
            '+' => {
                out.push(Piece::Plus);
                at += 1;
            }
            '?' => {
                out.push(Piece::Question);
                at += 1;
            }
            '#' => {
                out.push(Piece::Hash);
                at += 1;
            }
            '!' => {
                out.push(Piece::Bang);
                at += 1;
            }
            '{' => {
                let end = at
                    + chars[at..]
                        .iter()
                        .position(|c| *c == '}')
                        .expect("a closed {}");
                let inner: String = chars[at + 1..end].iter().collect();
                let (min, max) = match inner.split_once(',') {
                    Some((min, "")) => (min.trim().parse().unwrap_or(0), usize::MAX),
                    Some((min, max)) => (
                        min.trim().parse().unwrap_or(0),
                        max.trim().parse().unwrap_or(usize::MAX),
                    ),
                    None => {
                        let n = inner.trim().parse().unwrap_or(1);
                        (n, n)
                    }
                };
                out.push(Piece::Braces(min, max));
                at = end + 1;
            }
            '\'' => {
                // A quoted literal: `'['`, `','`.
                let end = at
                    + 1
                    + chars[at + 1..]
                        .iter()
                        .position(|c| *c == '\'')
                        .expect("closed");
                let inner: String = chars[at + 1..end].iter().collect();
                out.push(Piece::Literal(inner.chars().next().unwrap_or(' ')));
                at = end + 1;
            }
            ',' | '/' | ':' | ';' => {
                out.push(Piece::Literal(c));
                at += 1;
            }
            _ => {
                let start = at;
                while at < chars.len()
                    && (chars[at].is_alphanumeric() || chars[at] == '-' || chars[at] == '_')
                {
                    at += 1;
                }
                if at == start {
                    at += 1;
                    continue;
                }
                let word: String = chars[start..at].iter().collect();
                if chars.get(at) == Some(&'(') {
                    at += 1;
                    out.push(Piece::Function(word.to_ascii_lowercase()));
                } else {
                    out.push(Piece::Word(word.to_ascii_lowercase()));
                }
            }
        }
    }
    out
}

struct Parser {
    pieces: Vec<Piece>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Piece> {
        self.pieces.get(self.at)
    }

    fn one_of(&mut self) -> Node {
        let mut items = vec![self.any_of()];
        while self.peek() == Some(&Piece::Bar) {
            self.at += 1;
            items.push(self.any_of());
        }
        one_or(items, Node::One)
    }

    fn any_of(&mut self) -> Node {
        let mut items = vec![self.all_of()];
        while self.peek() == Some(&Piece::Bars) {
            self.at += 1;
            items.push(self.all_of());
        }
        one_or(items, Node::Any)
    }

    fn all_of(&mut self) -> Node {
        let mut items = vec![self.sequence()];
        while self.peek() == Some(&Piece::Ands) {
            self.at += 1;
            items.push(self.sequence());
        }
        one_or(items, Node::All)
    }

    fn sequence(&mut self) -> Node {
        let mut items = Vec::new();
        while let Some(piece) = self.peek() {
            if matches!(
                piece,
                Piece::Bar | Piece::Bars | Piece::Ands | Piece::Close | Piece::CloseParen
            ) {
                break;
            }
            items.push(self.term());
        }
        one_or(items, Node::Sequence)
    }

    fn term(&mut self) -> Node {
        let piece = self.pieces[self.at].clone();
        self.at += 1;
        let mut node = match piece {
            Piece::Word(word) => Node::Keyword(word),
            Piece::Literal(c) => Node::Literal(c),
            Piece::Quoted(name) => Node::Property(name),
            Piece::Angle(inner) => type_node(&inner),
            Piece::Open => {
                let inner = self.one_of();
                assert_eq!(self.peek(), Some(&Piece::Close), "a closed group");
                self.at += 1;
                inner
            }
            Piece::Function(name) => {
                let inner = if self.peek() == Some(&Piece::CloseParen) {
                    Node::Sequence(Vec::new())
                } else {
                    self.one_of()
                };
                assert_eq!(self.peek(), Some(&Piece::CloseParen), "a closed function");
                self.at += 1;
                Node::Function(name, Box::new(inner))
            }
            other => panic!("a term, not {other:?}"),
        };
        loop {
            let (min, max, comma) = match self.peek() {
                Some(Piece::Star) => (0, usize::MAX, false),
                Some(Piece::Plus) => (1, usize::MAX, false),
                Some(Piece::Question) => (0, 1, false),
                Some(Piece::Braces(min, max)) => (*min, *max, false),
                Some(Piece::Hash) => {
                    self.at += 1;
                    if let Some(Piece::Braces(min, max)) = self.peek().cloned() {
                        self.at += 1;
                        node = Node::Repeat {
                            node: Box::new(node),
                            min,
                            max,
                            comma: true,
                        };
                    } else {
                        node = Node::Repeat {
                            node: Box::new(node),
                            min: 1,
                            max: usize::MAX,
                            comma: true,
                        };
                    }
                    continue;
                }
                Some(Piece::Bang) => {
                    self.at += 1;
                    node = Node::Required(Box::new(node));
                    continue;
                }
                _ => break,
            };
            let _ = comma;
            self.at += 1;
            node = Node::Repeat {
                node: Box::new(node),
                min,
                max,
                comma: false,
            };
        }
        node
    }
}

/// `<length [0,∞]>` as a node: the type's name and its range.
fn type_node(inner: &str) -> Node {
    let inner = inner.trim();
    let Some((name, range)) = inner.split_once('[') else {
        return Node::Type(inner.to_owned(), None);
    };
    let range = range.trim_end_matches(']');
    let (low, high) = range.split_once(',').expect("a range");
    let bound = |text: &str| -> f64 {
        let text = text
            .trim()
            .trim_end_matches(|c: char| c.is_ascii_alphabetic());
        match text {
            "∞" | "+∞" => f64::INFINITY,
            "-∞" => f64::NEG_INFINITY,
            other => other.parse().expect("a bound"),
        }
    };
    Node::Type(name.trim().to_owned(), Some((bound(low), bound(high))))
}

pub(super) fn parse_grammar(text: &str) -> Node {
    let mut parser = Parser {
        pieces: pieces(text),
        at: 0,
    };
    let node = parser.one_of();
    assert_eq!(
        parser.at,
        parser.pieces.len(),
        "the whole grammar of {text}"
    );
    node
}

/// The one node of `items`, or `many` of them.
fn one_or(mut items: Vec<Node>, many: fn(Vec<Node>) -> Node) -> Node {
    if items.len() == 1
        && let Some(only) = items.pop()
    {
        return only;
    }
    many(items)
}
