//! This module implements lexing for identifiers (foo, myvar, etc.) used in ECMAScript.

use crate::lexer::{
    Cursor, Error, StringLiteral, Token, TokenKind, Tokenizer, token::ContainsEscapeSequence,
};
use crate::source::ReadChar;
use boa_ast::PositionGroup;
use boa_interner::Interner;
use icu_properties::props::{IdContinue, IdStart};
use icu_properties::{CodePointSetData, CodePointSetDataBorrowed};

/// Lookup table for ASCII `IdentifierStart` characters (`A-Z`, `a-z`, `_`, `$`).
pub(super) const ASCII_ID_START: [bool; 128] = {
    let mut table = [false; 128];
    let mut b = 0u8;
    while b < 128 {
        table[b as usize] = b.is_ascii_alphabetic() || b == b'_' || b == b'$';
        b += 1;
    }
    table
};

/// Lookup table for ASCII `IdentifierPart` characters (`A-Z`, `a-z`, `0-9`, `_`, `$`).
pub(super) const ASCII_ID_PART: [bool; 128] = {
    let mut table = [false; 128];
    let mut b = 0u8;
    while b < 128 {
        table[b as usize] = b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
        b += 1;
    }
    table
};
/// Identifier lexing.
///
/// More information:
///  - [ECMAScript reference][spec]
///  - [MDN documentation][mdn]
///
/// [spec]: https://tc39.es/ecma262/#prod-Identifier
/// [mdn]: https://developer.mozilla.org/en-US/docs/Glossary/Identifier
#[derive(Debug, Clone, Copy)]
pub(super) struct Identifier {
    init: char,
}

impl Identifier {
    /// Creates a new identifier/keyword lexer.
    pub(super) const fn new(init: char) -> Self {
        Self { init }
    }

    /// Checks if a character is `IdentifierStart` as per ECMAScript standards.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-names-and-keywords
    #[inline]
    pub(super) fn is_identifier_start(ch: u32) -> bool {
        const ID_START: CodePointSetDataBorrowed<'static> = CodePointSetData::new::<IdStart>();
        if ch < 128 {
            return ASCII_ID_START[ch as usize];
        }
        ID_START.contains32(ch)
    }

    /// Checks if a character is `IdentifierPart` as per ECMAScript standards.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-names-and-keywords
    #[inline]
    fn is_identifier_part(ch: u32) -> bool {
        const ID_CONTINUE: CodePointSetDataBorrowed<'static> =
            CodePointSetData::new::<IdContinue>();
        if ch < 128 {
            return ASCII_ID_PART[ch as usize];
        }
        matches!(ch, 0x200C /* <ZWNJ> */ | 0x200D /* <ZWJ> */) || ID_CONTINUE.contains32(ch)
    }
}

/// Fast inline keyword / `true` / `false` / `null` classifier for unescaped ASCII identifiers,
/// avoiding cross-crate `Keyword::from_str` calls on every identifier token.
#[inline]
fn classify_ascii_keyword_or_literal(ident: &str) -> Option<TokenKind> {
    use boa_ast::Keyword;
    let bytes = ident.as_bytes();
    let len = bytes.len();
    if !(2..=10).contains(&len) || !bytes[0].is_ascii_lowercase() {
        return None;
    }
    let kw = match bytes[0] {
        b'a' => match ident {
            "async" => Keyword::Async,
            "await" => Keyword::Await,
            _ => return None,
        },
        b'b' if ident == "break" => Keyword::Break,
        b'c' => match ident {
            "case" => Keyword::Case,
            "catch" => Keyword::Catch,
            "class" => Keyword::Class,
            "const" => Keyword::Const,
            "continue" => Keyword::Continue,
            _ => return None,
        },
        b'd' => match ident {
            "do" => Keyword::Do,
            "default" => Keyword::Default,
            "delete" => Keyword::Delete,
            "debugger" => Keyword::Debugger,
            _ => return None,
        },
        b'e' => match ident {
            "else" => Keyword::Else,
            "enum" => Keyword::Enum,
            "export" => Keyword::Export,
            "extends" => Keyword::Extends,
            _ => return None,
        },
        b'f' => match ident {
            "false" => {
                return Some(TokenKind::BooleanLiteral((
                    false,
                    ContainsEscapeSequence(false),
                )));
            }
            "for" => Keyword::For,
            "function" => Keyword::Function,
            "finally" => Keyword::Finally,
            _ => return None,
        },
        b'i' => match ident {
            "if" => Keyword::If,
            "in" => Keyword::In,
            "import" => Keyword::Import,
            "instanceof" => Keyword::InstanceOf,
            _ => return None,
        },
        b'l' if ident == "let" => Keyword::Let,
        b'n' => match ident {
            "new" => Keyword::New,
            "null" => return Some(TokenKind::NullLiteral(ContainsEscapeSequence(false))),
            _ => return None,
        },
        b'o' if ident == "of" => Keyword::Of,
        b'r' if ident == "return" => Keyword::Return,
        b's' => match ident {
            "super" => Keyword::Super,
            "switch" => Keyword::Switch,
            _ => return None,
        },
        b't' => match ident {
            "this" => Keyword::This,
            "true" => {
                return Some(TokenKind::BooleanLiteral((
                    true,
                    ContainsEscapeSequence(false),
                )));
            }
            "try" => Keyword::Try,
            "throw" => Keyword::Throw,
            "typeof" => Keyword::TypeOf,
            _ => return None,
        },
        b'u' if ident == "using" => Keyword::Using,
        b'v' => match ident {
            "var" => Keyword::Var,
            "void" => Keyword::Void,
            _ => return None,
        },
        b'w' => match ident {
            "while" => Keyword::While,
            "with" => Keyword::With,
            _ => return None,
        },
        b'y' if ident == "yield" => Keyword::Yield,
        _ => return None,
    };
    Some(TokenKind::Keyword((kw, false)))
}

impl<R> Tokenizer<R> for Identifier {
    fn lex(
        &mut self,
        cursor: &mut Cursor<R>,
        start_pos: PositionGroup,
        interner: &mut Interner,
    ) -> Result<Token, Error>
    where
        R: ReadChar,
    {
        if self.init.is_ascii() && self.init != '\\' {
            let fast_kind = cursor.take_ascii_ident_slice(self.init as u8).map(|ident| {
                classify_ascii_keyword_or_literal(ident).unwrap_or_else(|| {
                    TokenKind::IdentifierName((
                        interner.get_or_intern(ident),
                        ContainsEscapeSequence(false),
                    ))
                })
            });
            if let Some(token_kind) = fast_kind {
                return Ok(Token::new_by_position_group(
                    token_kind,
                    start_pos,
                    cursor.pos_group(),
                ));
            }
        }

        let (identifier_name, contains_escaped_chars) =
            Self::take_identifier_name(cursor, start_pos, self.init)?;

        let token_kind = match identifier_name.parse() {
            Ok(keyword) => TokenKind::Keyword((keyword, contains_escaped_chars)),
            Err(_) if identifier_name == "true" => {
                TokenKind::BooleanLiteral((true, ContainsEscapeSequence(contains_escaped_chars)))
            }
            Err(_) if identifier_name == "false" => {
                TokenKind::BooleanLiteral((false, ContainsEscapeSequence(contains_escaped_chars)))
            }
            Err(_) if identifier_name == "null" => {
                TokenKind::NullLiteral(ContainsEscapeSequence(contains_escaped_chars))
            }
            Err(_) => TokenKind::IdentifierName((
                interner.get_or_intern(identifier_name.as_str()),
                ContainsEscapeSequence(contains_escaped_chars),
            )),
        };

        Ok(Token::new_by_position_group(
            token_kind,
            start_pos,
            cursor.pos_group(),
        ))
    }
}

impl Identifier {
    pub(super) fn take_identifier_name<R>(
        cursor: &mut Cursor<R>,
        start_pos: PositionGroup,
        init: char,
    ) -> Result<(String, bool), Error>
    where
        R: ReadChar,
    {
        let mut contains_escaped_chars = false;
        let mut identifier_name = if init == '\\' && cursor.next_if(0x75 /* u */)? {
            let ch = StringLiteral::take_unicode_escape_sequence(cursor, start_pos.position())?;

            if Self::is_identifier_start(ch) {
                contains_escaped_chars = true;
                String::from(
                    char::try_from(ch)
                        .expect("all identifier starts must be convertible to strings"),
                )
            } else {
                return Err(Error::syntax("invalid identifier start", start_pos));
            }
        } else {
            // The caller guarantees that `init` is a valid identifier start
            String::from(init)
        };

        loop {
            let ch = match cursor.peek_char()? {
                Some(0x005C /* \ */) if cursor.peek_n(2)?[1] == Some(0x75) /* u */ => {
                    let pos = cursor.pos();
                    let _next = cursor.next_char();
                    let _next = cursor.next_char();
                    let ch = StringLiteral::take_unicode_escape_sequence(cursor, pos)?;

                    if Self::is_identifier_part(ch) {
                        contains_escaped_chars = true;
                        ch
                    } else {
                        return Err(Error::Syntax("invalid identifier part".into(), pos));
                    }
                }
                Some(ch) if Self::is_identifier_part(ch) => {
                    cursor.next_char()?;
                    ch
                },
                _ => break,
            };

            identifier_name.push(char::try_from(ch).expect("checked character value"));
        }

        Ok((identifier_name, contains_escaped_chars))
    }
}
