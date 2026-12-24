//! HTML's tokenizer (the HTML standard, § 13.2.5): markup read character by character into the
//! tokens the tree builder takes — doctypes, start and end tags, comments, processing
//! instructions, runs of characters and the end of the file.
//!
//! It is a state machine whose whole state lives in [`Tokenizer`], so it can stop wherever the
//! markup given so far ends and go on when more arrives: a page streams in, and what a script
//! `document.write`s is read where the parser is. Each call reads from the markup not yet
//! consumed and moves a position past what it read. The tree builder switches it into the
//! states the elements whose text is raw call for (`<script>`, `<textarea>`, `<style>`…) between
//! one token and the next.

use std::collections::VecDeque;
use std::mem::take;

use super::reference;

/// A start or end tag: its name in lower case, its attributes in the order written (the first
/// of two of one name kept), and whether it ended in `/>`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Tag {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub self_closing: bool,
}

impl Tag {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A `<!DOCTYPE>`: its name and identifiers, each missing until written, and whether it was
/// broken enough to put the document in quirks mode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Doctype {
    pub name: Option<String>,
    pub public_id: Option<String>,
    pub system_id: Option<String>,
    pub force_quirks: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Token {
    Doctype(Doctype),
    StartTag(Tag),
    EndTag(Tag),
    Comment(String),
    ProcessingInstruction {
        target: String,
        data: String,
    },
    /// A run of characters, never empty. U+0000 is passed on where the standard passes it
    /// on, for the tree builder to drop or replace as the place it is in says.
    Text(String),
    Eof,
}

/// The tokenizer's states, named as the standard names them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum State {
    #[default]
    Data,
    Rcdata,
    Rawtext,
    ScriptData,
    Plaintext,
    TagOpen,
    EndTagOpen,
    TagName,
    RcdataLessThan,
    RcdataEndTagOpen,
    RcdataEndTagName,
    RawtextLessThan,
    RawtextEndTagOpen,
    RawtextEndTagName,
    ScriptDataLessThan,
    ScriptDataEndTagOpen,
    ScriptDataEndTagName,
    ScriptDataEscapeStart,
    ScriptDataEscapeStartDash,
    ScriptDataEscaped,
    ScriptDataEscapedDash,
    ScriptDataEscapedDashDash,
    ScriptDataEscapedLessThan,
    ScriptDataEscapedEndTagOpen,
    ScriptDataEscapedEndTagName,
    ScriptDataDoubleEscapeStart,
    ScriptDataDoubleEscaped,
    ScriptDataDoubleEscapedDash,
    ScriptDataDoubleEscapedDashDash,
    ScriptDataDoubleEscapedLessThan,
    ScriptDataDoubleEscapeEnd,
    BeforeAttributeName,
    AttributeName,
    AfterAttributeName,
    BeforeAttributeValue,
    AttributeValueDoubleQuoted,
    AttributeValueSingleQuoted,
    AttributeValueUnquoted,
    AfterAttributeValueQuoted,
    SelfClosingStartTag,
    BogusComment,
    MarkupDeclarationOpen,
    CommentStart,
    CommentStartDash,
    Comment,
    CommentLessThan,
    CommentLessThanBang,
    CommentLessThanBangDash,
    CommentLessThanBangDashDash,
    CommentEndDash,
    CommentEnd,
    CommentEndBang,
    Doctype,
    BeforeDoctypeName,
    DoctypeName,
    AfterDoctypeName,
    AfterDoctypePublicKeyword,
    BeforeDoctypePublicIdentifier,
    DoctypePublicIdentifierDoubleQuoted,
    DoctypePublicIdentifierSingleQuoted,
    AfterDoctypePublicIdentifier,
    BetweenDoctypePublicAndSystemIdentifiers,
    AfterDoctypeSystemKeyword,
    BeforeDoctypeSystemIdentifier,
    DoctypeSystemIdentifierDoubleQuoted,
    DoctypeSystemIdentifierSingleQuoted,
    AfterDoctypeSystemIdentifier,
    BogusDoctype,
    CdataSection,
    CdataSectionBracket,
    CdataSectionEnd,
    ProcessingInstructionOpen,
    ProcessingInstructionTarget,
    AfterProcessingInstructionTarget,
    ProcessingInstructionData,
    ProcessingInstructionQuestionable,
}

/// What one turn of the machine came to.
enum Turn {
    /// Go on reading.
    Go,
    /// The markup given ends before what is at the position can be told apart (a `<!` before
    /// its `--`, a character reference before its end): wait for more.
    Wait,
}

/// ASCII whitespace as the tokenizer knows it: tab, line feed, form feed and space (a carriage
/// return never reaches it).
fn is_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | ' ')
}

/// How many bytes of `text` come before the first of `stops` (all ASCII), or its length.
fn run_until(text: &str, stops: &[u8]) -> usize {
    text.bytes()
        .position(|b| stops.contains(&b))
        .unwrap_or(text.len())
}

/// Appends `slice` to `dst` with ASCII uppercase letters folded to lowercase, avoiding per-byte
/// loops in the common all-lowercase case.
#[inline]
fn push_ascii_lowercased(dst: &mut String, slice: &str) {
    if !slice.bytes().any(|b| b.is_ascii_uppercase()) {
        dst.push_str(slice);
        return;
    }
    dst.reserve(slice.len());
    for c in slice.chars() {
        dst.push(c.to_ascii_lowercase());
    }
}

/// Which raw text an end tag being read in it goes back to when it turns out not to be one.
#[derive(Clone, Copy)]
enum Raw {
    Rcdata,
    Rawtext,
    ScriptData,
    ScriptDataEscaped,
}

impl Raw {
    fn state(self) -> State {
        match self {
            Raw::Rcdata => State::Rcdata,
            Raw::Rawtext => State::Rawtext,
            Raw::ScriptData => State::ScriptData,
            Raw::ScriptDataEscaped => State::ScriptDataEscaped,
        }
    }

    fn end_tag_name(self) -> State {
        match self {
            Raw::Rcdata => State::RcdataEndTagName,
            Raw::Rawtext => State::RawtextEndTagName,
            Raw::ScriptData => State::ScriptDataEndTagName,
            Raw::ScriptDataEscaped => State::ScriptDataEscapedEndTagName,
        }
    }
}

/// A character reference at the position, read or not.
enum Reference {
    /// What it stands for, and how many bytes after the `&` it takes.
    Chars(String, usize),
    /// There is none: the `&` is itself.
    None,
    /// The markup given ends before the reference can be told.
    Wait,
}

/// The character reference `after` (what follows a `&`) starts with, in text or in an
/// attribute's value. Unless the file has ended, a name or number that runs to the end of what
/// has come waits: more of it may follow.
fn char_ref(after: &str, eof: bool, attribute: bool) -> Reference {
    if !eof {
        let decided = match after.strip_prefix('#') {
            Some(number) => {
                let hex = number.starts_with(['x', 'X']);
                let digits = if hex { &number[1..] } else { number };
                let run = digits
                    .bytes()
                    .take_while(|b| {
                        if hex {
                            b.is_ascii_hexdigit()
                        } else {
                            b.is_ascii_digit()
                        }
                    })
                    .count();
                !number.is_empty() && run < digits.len()
            }
            None => after.bytes().take_while(u8::is_ascii_alphanumeric).count() < after.len(),
        };
        if !decided {
            return Reference::Wait;
        }
    }
    match reference(after, attribute) {
        Some((chars, used)) => Reference::Chars(chars, used),
        None => Reference::None,
    }
}

#[derive(Default)]
pub(super) struct Tokenizer {
    pub state: State,
    /// The tag being read, and whether it is an end tag.
    tag: Tag,
    end_tag: bool,
    /// The attribute being read, until it is put on the tag.
    attr: Option<(String, String)>,
    comment: String,
    doctype: Doctype,
    /// The standard's temporary buffer.
    temp: String,
    /// A processing instruction being read: its target (in `temp` until it ends) and data.
    pi_target: String,
    pi_data: String,
    /// The name of the last start tag given out: an end tag of that name ends raw text.
    last_start: String,
    /// Characters read and not yet given out.
    text: String,
    /// Tokens finished and not yet given out, in order.
    queue: VecDeque<Token>,
    /// The end of the file has been given out.
    done: bool,
}

impl Tokenizer {
    /// The next token of `input` from `*pos`, moving `*pos` past what it read; `None` when the
    /// markup given is read as far as it can be until more comes (or after the end of the
    /// file). `eof` says no more will come; `cdata` that a `<![CDATA[` here would be a CDATA
    /// section (the tree builder's adjusted current node is not an HTML element).
    pub fn next(&mut self, input: &str, pos: &mut usize, eof: bool, cdata: bool) -> Option<Token> {
        loop {
            if let Some(token) = self.queue.pop_front() {
                return Some(token);
            }
            if self.done {
                return None;
            }
            if *pos >= input.len() && !eof {
                return self.take_text();
            }
            if let Turn::Wait = self.turn(input, pos, eof, cdata) {
                return self.queue.pop_front().or_else(|| self.take_text());
            }
        }
    }

    /// Characters read so far, given out before the markup ends or waits.
    fn take_text(&mut self) -> Option<Token> {
        (!self.text.is_empty()).then(|| Token::Text(take(&mut self.text)))
    }

    /// Gives out `token`, after the characters waiting before it.
    fn emit(&mut self, token: Token) {
        if !self.text.is_empty() {
            self.queue.push_back(Token::Text(take(&mut self.text)));
        }
        self.queue.push_back(token);
    }

    fn emit_eof(&mut self) {
        self.emit(Token::Eof);
        self.done = true;
    }

    fn emit_comment(&mut self) {
        let comment = take(&mut self.comment);
        self.emit(Token::Comment(comment));
    }

    fn emit_doctype(&mut self) {
        let doctype = take(&mut self.doctype);
        self.emit(Token::Doctype(doctype));
    }

    fn emit_quirky_doctype(&mut self) {
        self.doctype.force_quirks = true;
        self.emit_doctype();
    }

    fn emit_pi(&mut self) {
        let target = take(&mut self.pi_target);
        let data = take(&mut self.pi_data);
        self.emit(Token::ProcessingInstruction { target, data });
    }

    fn new_tag(&mut self, end: bool) {
        self.tag = Tag::default();
        self.attr = None;
        self.end_tag = end;
    }

    /// Puts the attribute read on the tag, unless it has one of that name already.
    fn finish_attr(&mut self) {
        if let Some((name, value)) = self.attr.take()
            && !self.tag.attrs.iter().any(|(key, _)| *key == name)
        {
            self.tag.attrs.push((name, value));
        }
    }

    fn new_attr(&mut self, name: &str) {
        self.finish_attr();
        self.attr = Some((name.to_owned(), String::new()));
    }

    fn attr_name(&mut self) -> &mut String {
        &mut self.attr.get_or_insert_default().0
    }

    fn attr_value(&mut self) -> &mut String {
        &mut self.attr.get_or_insert_default().1
    }

    fn emit_tag(&mut self) {
        self.finish_attr();
        let tag = take(&mut self.tag);
        if self.end_tag {
            self.emit(Token::EndTag(tag));
        } else {
            self.last_start.clone_from(&tag.name);
            self.emit(Token::StartTag(tag));
        }
    }

    /// Whether the end tag being read closes the raw text it is in.
    fn appropriate(&self) -> bool {
        self.end_tag && !self.last_start.is_empty() && self.tag.name == self.last_start
    }

    /// A character reference in text, the `&` read: what it stands for goes to the text.
    fn reference_in_text(&mut self, input: &str, pos: &mut usize, eof: bool) -> Turn {
        match char_ref(&input[*pos..], eof, false) {
            Reference::Chars(chars, used) => {
                self.text.push_str(&chars);
                *pos += used;
            }
            Reference::None => self.text.push('&'),
            Reference::Wait => {
                *pos -= 1;
                return Turn::Wait;
            }
        }
        Turn::Go
    }

    /// A character reference in an attribute's value, the `&` read.
    fn reference_in_attr(&mut self, input: &str, pos: &mut usize, eof: bool) -> Turn {
        match char_ref(&input[*pos..], eof, true) {
            Reference::Chars(chars, used) => {
                self.attr_value().push_str(&chars);
                *pos += used;
            }
            Reference::None => self.attr_value().push('&'),
            Reference::Wait => {
                *pos -= 1;
                return Turn::Wait;
            }
        }
        Turn::Go
    }

    /// The end tag name states of the raw texts: an appropriate end tag ends the text; anything
    /// else turns out to be text.
    fn raw_end_tag_name(&mut self, c: Option<char>, pos: &mut usize, width: usize, raw: Raw) {
        match c {
            Some(c) if is_space(c) && self.appropriate() => self.state = State::BeforeAttributeName,
            Some('/') if self.appropriate() => self.state = State::SelfClosingStartTag,
            Some('>') if self.appropriate() => {
                self.state = State::Data;
                self.emit_tag();
            }
            Some(c) if c.is_ascii_alphabetic() => {
                self.tag.name.push(c.to_ascii_lowercase());
                self.temp.push(c);
            }
            _ => {
                self.text.push_str("</");
                let temp = take(&mut self.temp);
                self.text.push_str(&temp);
                self.state = raw.state();
                *pos -= width;
            }
        }
    }

    /// `</` followed by a letter in raw text begins an end tag that may end it.
    fn raw_end_tag_open(&mut self, c: Option<char>, pos: &mut usize, width: usize, raw: Raw) {
        *pos -= width;
        if c.is_some_and(|c| c.is_ascii_alphabetic()) {
            self.new_tag(true);
            self.state = raw.end_tag_name();
        } else {
            self.text.push_str("</");
            self.state = raw.state();
        }
    }

    /// Whether `rest` might yet turn out to begin with `word` (ASCII case ignored when `fold`),
    /// being too short to tell.
    fn may_begin(rest: &str, word: &str, fold: bool) -> bool {
        rest.len() < word.len()
            && word.as_bytes()[..rest.len()]
                .iter()
                .zip(rest.as_bytes())
                .all(|(a, b)| {
                    if fold {
                        a.eq_ignore_ascii_case(b)
                    } else {
                        a == b
                    }
                })
    }

    fn begins(rest: &str, word: &str, fold: bool) -> bool {
        rest.get(..word.len()).is_some_and(|head| {
            if fold {
                head.eq_ignore_ascii_case(word)
            } else {
                head == word
            }
        })
    }

    /// The processing instruction's target turns out not to be one: what was read of it is a
    /// bogus comment's, which goes on from the character at the position.
    fn pi_to_comment(&mut self, pos: &mut usize, width: usize) {
        self.comment = format!("?{}", take(&mut self.temp));
        self.pi_target.clear();
        self.pi_data.clear();
        self.state = State::BogusComment;
        *pos -= width;
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one arm per state of the standard's tokenizer, kept in its order"
    )]
    fn turn(&mut self, input: &str, pos: &mut usize, eof: bool, cdata: bool) -> Turn {
        let rest = &input[*pos..];
        let c = rest.chars().next();
        let width = c.map_or(0, char::len_utf8);
        // The character is consumed; the states that reconsume it step back.
        *pos += width;
        match self.state {
            State::Data => match c {
                Some('&') => return self.reference_in_text(input, pos, eof),
                Some('<') => self.state = State::TagOpen,
                Some('\0') => self.text.push('\0'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"<&\0");
                    self.text.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::Rcdata => match c {
                Some('&') => return self.reference_in_text(input, pos, eof),
                Some('<') => self.state = State::RcdataLessThan,
                Some('\0') => self.text.push('\u{fffd}'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"<&\0");
                    self.text.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::Rawtext | State::ScriptData => match c {
                Some('<') => {
                    self.state = if self.state == State::Rawtext {
                        State::RawtextLessThan
                    } else {
                        State::ScriptDataLessThan
                    };
                }
                Some('\0') => self.text.push('\u{fffd}'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"<\0");
                    self.text.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::Plaintext => match c {
                Some('\0') => self.text.push('\u{fffd}'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"\0");
                    self.text.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::TagOpen => match c {
                Some('!') => self.state = State::MarkupDeclarationOpen,
                Some('/') => self.state = State::EndTagOpen,
                Some(c) if c.is_ascii_alphabetic() => {
                    self.new_tag(false);
                    self.state = State::TagName;
                    *pos -= width;
                }
                Some('?') => {
                    self.temp.clear();
                    self.pi_target.clear();
                    self.pi_data.clear();
                    self.state = State::ProcessingInstructionOpen;
                }
                None => {
                    self.text.push('<');
                    self.emit_eof();
                }
                Some(_) => {
                    self.text.push('<');
                    self.state = State::Data;
                    *pos -= width;
                }
            },
            State::EndTagOpen => match c {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.new_tag(true);
                    self.state = State::TagName;
                    *pos -= width;
                }
                Some('>') => self.state = State::Data,
                None => {
                    self.text.push_str("</");
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.clear();
                    self.state = State::BogusComment;
                    *pos -= width;
                }
            },
            State::TagName => match c {
                Some(c) if is_space(c) => self.state = State::BeforeAttributeName,
                Some('/') => self.state = State::SelfClosingStartTag,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_tag();
                }
                Some('\0') => self.tag.name.push('\u{fffd}'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"\t\n\x0C />\0");
                    push_ascii_lowercased(&mut self.tag.name, &rest[..run]);
                    *pos += run - width;
                }
            },
            State::RcdataLessThan | State::RawtextLessThan => {
                let (raw, open) = if self.state == State::RcdataLessThan {
                    (Raw::Rcdata, State::RcdataEndTagOpen)
                } else {
                    (Raw::Rawtext, State::RawtextEndTagOpen)
                };
                if c == Some('/') {
                    self.temp.clear();
                    self.state = open;
                } else {
                    self.text.push('<');
                    self.state = raw.state();
                    *pos -= width;
                }
            }
            State::RcdataEndTagOpen => self.raw_end_tag_open(c, pos, width, Raw::Rcdata),
            State::RawtextEndTagOpen => self.raw_end_tag_open(c, pos, width, Raw::Rawtext),
            State::ScriptDataEndTagOpen => self.raw_end_tag_open(c, pos, width, Raw::ScriptData),
            State::ScriptDataEscapedEndTagOpen => {
                self.raw_end_tag_open(c, pos, width, Raw::ScriptDataEscaped);
            }
            State::RcdataEndTagName => self.raw_end_tag_name(c, pos, width, Raw::Rcdata),
            State::RawtextEndTagName => self.raw_end_tag_name(c, pos, width, Raw::Rawtext),
            State::ScriptDataEndTagName => self.raw_end_tag_name(c, pos, width, Raw::ScriptData),
            State::ScriptDataEscapedEndTagName => {
                self.raw_end_tag_name(c, pos, width, Raw::ScriptDataEscaped);
            }
            State::ScriptDataLessThan => match c {
                Some('/') => {
                    self.temp.clear();
                    self.state = State::ScriptDataEndTagOpen;
                }
                Some('!') => {
                    self.state = State::ScriptDataEscapeStart;
                    self.text.push_str("<!");
                }
                _ => {
                    self.text.push('<');
                    self.state = State::ScriptData;
                    *pos -= width;
                }
            },
            State::ScriptDataEscapeStart | State::ScriptDataEscapeStartDash => {
                if c == Some('-') {
                    self.state = if self.state == State::ScriptDataEscapeStart {
                        State::ScriptDataEscapeStartDash
                    } else {
                        State::ScriptDataEscapedDashDash
                    };
                    self.text.push('-');
                } else {
                    self.state = State::ScriptData;
                    *pos -= width;
                }
            }
            State::ScriptDataEscaped => match c {
                Some('-') => {
                    self.state = State::ScriptDataEscapedDash;
                    self.text.push('-');
                }
                Some('<') => self.state = State::ScriptDataEscapedLessThan,
                Some('\0') => self.text.push('\u{fffd}'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"-<\0");
                    self.text.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::ScriptDataEscapedDash | State::ScriptDataEscapedDashDash => match c {
                Some('-') => {
                    self.state = State::ScriptDataEscapedDashDash;
                    self.text.push('-');
                }
                Some('<') => self.state = State::ScriptDataEscapedLessThan,
                Some('>') if self.state == State::ScriptDataEscapedDashDash => {
                    self.state = State::ScriptData;
                    self.text.push('>');
                }
                Some('\0') => {
                    self.state = State::ScriptDataEscaped;
                    self.text.push('\u{fffd}');
                }
                None => self.emit_eof(),
                Some(c) => {
                    self.state = State::ScriptDataEscaped;
                    self.text.push(c);
                }
            },
            State::ScriptDataEscapedLessThan => match c {
                Some('/') => {
                    self.temp.clear();
                    self.state = State::ScriptDataEscapedEndTagOpen;
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.temp.clear();
                    self.text.push('<');
                    self.state = State::ScriptDataDoubleEscapeStart;
                    *pos -= width;
                }
                _ => {
                    self.text.push('<');
                    self.state = State::ScriptDataEscaped;
                    *pos -= width;
                }
            },
            State::ScriptDataDoubleEscapeStart | State::ScriptDataDoubleEscapeEnd => {
                let start = self.state == State::ScriptDataDoubleEscapeStart;
                match c {
                    Some(c) if is_space(c) || c == '/' || c == '>' => {
                        let script = self.temp == "script";
                        self.state = match (start, script) {
                            (true, true) | (false, false) => State::ScriptDataDoubleEscaped,
                            _ => State::ScriptDataEscaped,
                        };
                        self.text.push(c);
                    }
                    Some(c) if c.is_ascii_alphabetic() => {
                        self.temp.push(c.to_ascii_lowercase());
                        self.text.push(c);
                    }
                    _ => {
                        self.state = if start {
                            State::ScriptDataEscaped
                        } else {
                            State::ScriptDataDoubleEscaped
                        };
                        *pos -= width;
                    }
                }
            }
            State::ScriptDataDoubleEscaped => match c {
                Some('-') => {
                    self.state = State::ScriptDataDoubleEscapedDash;
                    self.text.push('-');
                }
                Some('<') => {
                    self.state = State::ScriptDataDoubleEscapedLessThan;
                    self.text.push('<');
                }
                Some('\0') => self.text.push('\u{fffd}'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"-<\0");
                    self.text.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::ScriptDataDoubleEscapedDash | State::ScriptDataDoubleEscapedDashDash => {
                match c {
                    Some('-') => {
                        self.state = State::ScriptDataDoubleEscapedDashDash;
                        self.text.push('-');
                    }
                    Some('<') => {
                        self.state = State::ScriptDataDoubleEscapedLessThan;
                        self.text.push('<');
                    }
                    Some('>') if self.state == State::ScriptDataDoubleEscapedDashDash => {
                        self.state = State::ScriptData;
                        self.text.push('>');
                    }
                    Some('\0') => {
                        self.state = State::ScriptDataDoubleEscaped;
                        self.text.push('\u{fffd}');
                    }
                    None => self.emit_eof(),
                    Some(c) => {
                        self.state = State::ScriptDataDoubleEscaped;
                        self.text.push(c);
                    }
                }
            }
            State::ScriptDataDoubleEscapedLessThan => {
                if c == Some('/') {
                    self.temp.clear();
                    self.state = State::ScriptDataDoubleEscapeEnd;
                    self.text.push('/');
                } else {
                    self.state = State::ScriptDataDoubleEscaped;
                    *pos -= width;
                }
            }
            State::BeforeAttributeName => match c {
                Some(c) if is_space(c) => {}
                Some('/' | '>') | None => {
                    self.state = State::AfterAttributeName;
                    *pos -= width;
                }
                Some('=') => {
                    self.new_attr("=");
                    self.state = State::AttributeName;
                }
                Some(_) => {
                    self.new_attr("");
                    self.state = State::AttributeName;
                    *pos -= width;
                }
            },
            State::AttributeName => match c {
                Some(c) if is_space(c) || c == '/' || c == '>' => {
                    self.state = State::AfterAttributeName;
                    *pos -= width;
                }
                None => {
                    self.state = State::AfterAttributeName;
                }
                Some('=') => self.state = State::BeforeAttributeValue,
                Some('\0') => self.attr_name().push('\u{fffd}'),
                Some(_) => {
                    let run = run_until(rest, b"\t\n\x0C /=>\0");
                    push_ascii_lowercased(self.attr_name(), &rest[..run]);
                    *pos += run - width;
                }
            },
            State::AfterAttributeName => match c {
                Some(c) if is_space(c) => {}
                Some('/') => self.state = State::SelfClosingStartTag,
                Some('=') => self.state = State::BeforeAttributeValue,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.new_attr("");
                    self.state = State::AttributeName;
                    *pos -= width;
                }
            },
            State::BeforeAttributeValue => match c {
                Some(c) if is_space(c) => {}
                Some('"') => self.state = State::AttributeValueDoubleQuoted,
                Some('\'') => self.state = State::AttributeValueSingleQuoted,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_tag();
                }
                _ => {
                    self.state = State::AttributeValueUnquoted;
                    *pos -= width;
                }
            },
            State::AttributeValueDoubleQuoted | State::AttributeValueSingleQuoted => {
                let quote = if self.state == State::AttributeValueDoubleQuoted {
                    '"'
                } else {
                    '\''
                };
                match c {
                    Some(q) if q == quote => self.state = State::AfterAttributeValueQuoted,
                    Some('&') => return self.reference_in_attr(input, pos, eof),
                    Some('\0') => self.attr_value().push('\u{fffd}'),
                    None => self.emit_eof(),
                    Some(_) => {
                        let stops: &[u8] = if quote == '"' { b"\"&\0" } else { b"'&\0" };
                        let run = run_until(rest, stops);
                        self.attr_value().push_str(&rest[..run]);
                        *pos += run - width;
                    }
                }
            }
            State::AttributeValueUnquoted => match c {
                Some(c) if is_space(c) => self.state = State::BeforeAttributeName,
                Some('&') => return self.reference_in_attr(input, pos, eof),
                Some('>') => {
                    self.state = State::Data;
                    self.emit_tag();
                }
                Some('\0') => self.attr_value().push('\u{fffd}'),
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"\t\n\x0C &>\0");
                    self.attr_value().push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::AfterAttributeValueQuoted => match c {
                Some(c) if is_space(c) => self.state = State::BeforeAttributeName,
                Some('/') => self.state = State::SelfClosingStartTag,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.state = State::BeforeAttributeName;
                    *pos -= width;
                }
            },
            State::SelfClosingStartTag => match c {
                Some('>') => {
                    self.tag.self_closing = true;
                    self.state = State::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.state = State::BeforeAttributeName;
                    *pos -= width;
                }
            },
            State::BogusComment => match c {
                Some('>') => {
                    self.state = State::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some('\0') => self.comment.push('\u{fffd}'),
                Some(_) => {
                    let run = run_until(rest, b">\0");
                    self.comment.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::MarkupDeclarationOpen => {
                *pos -= width;
                if Self::begins(rest, "--", false) {
                    *pos += 2;
                    self.comment.clear();
                    self.state = State::CommentStart;
                } else if Self::begins(rest, "doctype", true) {
                    *pos += 7;
                    self.state = State::Doctype;
                } else if Self::begins(rest, "[CDATA[", false) {
                    *pos += 7;
                    if cdata {
                        self.state = State::CdataSection;
                    } else {
                        self.comment = "[CDATA[".to_owned();
                        self.state = State::BogusComment;
                    }
                } else if !eof
                    && (Self::may_begin(rest, "--", false)
                        || Self::may_begin(rest, "doctype", true)
                        || Self::may_begin(rest, "[CDATA[", false))
                {
                    return Turn::Wait;
                } else {
                    self.comment.clear();
                    self.state = State::BogusComment;
                }
            }
            State::CommentStart => match c {
                Some('-') => self.state = State::CommentStartDash,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_comment();
                }
                _ => {
                    self.state = State::Comment;
                    *pos -= width;
                }
            },
            State::CommentStartDash => match c {
                Some('-') => self.state = State::CommentEnd,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.state = State::Comment;
                    *pos -= width;
                }
            },
            State::Comment => match c {
                Some('<') => {
                    self.comment.push('<');
                    self.state = State::CommentLessThan;
                }
                Some('-') => self.state = State::CommentEndDash,
                Some('\0') => self.comment.push('\u{fffd}'),
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    let run = run_until(rest, b"<-\0");
                    self.comment.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::CommentLessThan => match c {
                Some('!') => {
                    self.comment.push('!');
                    self.state = State::CommentLessThanBang;
                }
                Some('<') => self.comment.push('<'),
                _ => {
                    self.state = State::Comment;
                    *pos -= width;
                }
            },
            State::CommentLessThanBang => {
                if c == Some('-') {
                    self.state = State::CommentLessThanBangDash;
                } else {
                    self.state = State::Comment;
                    *pos -= width;
                }
            }
            State::CommentLessThanBangDash => {
                if c == Some('-') {
                    self.state = State::CommentLessThanBangDashDash;
                } else {
                    self.state = State::CommentEndDash;
                    *pos -= width;
                }
            }
            State::CommentLessThanBangDashDash => {
                self.state = State::CommentEnd;
                *pos -= width;
            }
            State::CommentEndDash => match c {
                Some('-') => self.state = State::CommentEnd,
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.state = State::Comment;
                    *pos -= width;
                }
            },
            State::CommentEnd => match c {
                Some('>') => {
                    self.state = State::Data;
                    self.emit_comment();
                }
                Some('!') => self.state = State::CommentEndBang,
                Some('-') => self.comment.push('-'),
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--");
                    self.state = State::Comment;
                    *pos -= width;
                }
            },
            State::CommentEndBang => match c {
                Some('-') => {
                    self.comment.push_str("--!");
                    self.state = State::CommentEndDash;
                }
                Some('>') => {
                    self.state = State::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--!");
                    self.state = State::Comment;
                    *pos -= width;
                }
            },
            State::Doctype => match c {
                Some(c) if is_space(c) => self.state = State::BeforeDoctypeName,
                None => {
                    self.doctype = Doctype::default();
                    self.emit_quirky_doctype();
                    self.emit_eof();
                }
                Some(_) => {
                    self.state = State::BeforeDoctypeName;
                    *pos -= width;
                }
            },
            State::BeforeDoctypeName => match c {
                Some(c) if is_space(c) => {}
                Some('>') => {
                    self.doctype = Doctype::default();
                    self.state = State::Data;
                    self.emit_quirky_doctype();
                }
                None => {
                    self.doctype = Doctype::default();
                    self.emit_quirky_doctype();
                    self.emit_eof();
                }
                Some(c) => {
                    let c = if c == '\0' {
                        '\u{fffd}'
                    } else {
                        c.to_ascii_lowercase()
                    };
                    self.doctype = Doctype {
                        name: Some(c.to_string()),
                        ..Doctype::default()
                    };
                    self.state = State::DoctypeName;
                }
            },
            State::DoctypeName => match c {
                Some(c) if is_space(c) => self.state = State::AfterDoctypeName,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_doctype();
                }
                None => {
                    self.emit_quirky_doctype();
                    self.emit_eof();
                }
                Some(c) => {
                    let c = if c == '\0' {
                        '\u{fffd}'
                    } else {
                        c.to_ascii_lowercase()
                    };
                    self.doctype.name.get_or_insert_default().push(c);
                }
            },
            State::AfterDoctypeName => match c {
                Some(c) if is_space(c) => {}
                Some('>') => {
                    self.state = State::Data;
                    self.emit_doctype();
                }
                None => {
                    self.emit_quirky_doctype();
                    self.emit_eof();
                }
                Some(_) => {
                    *pos -= width;
                    if Self::begins(rest, "public", true) {
                        *pos += 6;
                        self.state = State::AfterDoctypePublicKeyword;
                    } else if Self::begins(rest, "system", true) {
                        *pos += 6;
                        self.state = State::AfterDoctypeSystemKeyword;
                    } else if !eof
                        && (Self::may_begin(rest, "public", true)
                            || Self::may_begin(rest, "system", true))
                    {
                        return Turn::Wait;
                    } else {
                        self.doctype.force_quirks = true;
                        self.state = State::BogusDoctype;
                    }
                }
            },
            State::AfterDoctypePublicKeyword
            | State::BeforeDoctypePublicIdentifier
            | State::AfterDoctypeSystemKeyword
            | State::BeforeDoctypeSystemIdentifier => {
                let public = matches!(
                    self.state,
                    State::AfterDoctypePublicKeyword | State::BeforeDoctypePublicIdentifier
                );
                let keyword = matches!(
                    self.state,
                    State::AfterDoctypePublicKeyword | State::AfterDoctypeSystemKeyword
                );
                match c {
                    Some(c) if is_space(c) => {
                        if keyword {
                            self.state = if public {
                                State::BeforeDoctypePublicIdentifier
                            } else {
                                State::BeforeDoctypeSystemIdentifier
                            };
                        }
                    }
                    Some(q @ ('"' | '\'')) => {
                        let double = q == '"';
                        if public {
                            self.doctype.public_id = Some(String::new());
                            self.state = if double {
                                State::DoctypePublicIdentifierDoubleQuoted
                            } else {
                                State::DoctypePublicIdentifierSingleQuoted
                            };
                        } else {
                            self.doctype.system_id = Some(String::new());
                            self.state = if double {
                                State::DoctypeSystemIdentifierDoubleQuoted
                            } else {
                                State::DoctypeSystemIdentifierSingleQuoted
                            };
                        }
                    }
                    Some('>') => {
                        self.state = State::Data;
                        self.emit_quirky_doctype();
                    }
                    None => {
                        self.emit_quirky_doctype();
                        self.emit_eof();
                    }
                    Some(_) => {
                        self.doctype.force_quirks = true;
                        self.state = State::BogusDoctype;
                        *pos -= width;
                    }
                }
            }
            State::DoctypePublicIdentifierDoubleQuoted
            | State::DoctypePublicIdentifierSingleQuoted
            | State::DoctypeSystemIdentifierDoubleQuoted
            | State::DoctypeSystemIdentifierSingleQuoted => {
                let (public, quote) = match self.state {
                    State::DoctypePublicIdentifierDoubleQuoted => (true, '"'),
                    State::DoctypePublicIdentifierSingleQuoted => (true, '\''),
                    State::DoctypeSystemIdentifierDoubleQuoted => (false, '"'),
                    _ => (false, '\''),
                };
                match c {
                    Some(q) if q == quote => {
                        self.state = if public {
                            State::AfterDoctypePublicIdentifier
                        } else {
                            State::AfterDoctypeSystemIdentifier
                        };
                    }
                    Some('>') => {
                        self.state = State::Data;
                        self.emit_quirky_doctype();
                    }
                    None => {
                        self.emit_quirky_doctype();
                        self.emit_eof();
                    }
                    Some(c) => {
                        let c = if c == '\0' { '\u{fffd}' } else { c };
                        let id = if public {
                            &mut self.doctype.public_id
                        } else {
                            &mut self.doctype.system_id
                        };
                        id.get_or_insert_default().push(c);
                    }
                }
            }
            State::AfterDoctypePublicIdentifier
            | State::BetweenDoctypePublicAndSystemIdentifiers => match c {
                Some(c) if is_space(c) => {
                    self.state = State::BetweenDoctypePublicAndSystemIdentifiers;
                }
                Some('>') => {
                    self.state = State::Data;
                    self.emit_doctype();
                }
                Some(q @ ('"' | '\'')) => {
                    self.doctype.system_id = Some(String::new());
                    self.state = if q == '"' {
                        State::DoctypeSystemIdentifierDoubleQuoted
                    } else {
                        State::DoctypeSystemIdentifierSingleQuoted
                    };
                }
                None => {
                    self.emit_quirky_doctype();
                    self.emit_eof();
                }
                Some(_) => {
                    self.doctype.force_quirks = true;
                    self.state = State::BogusDoctype;
                    *pos -= width;
                }
            },
            State::AfterDoctypeSystemIdentifier => match c {
                Some(c) if is_space(c) => {}
                Some('>') => {
                    self.state = State::Data;
                    self.emit_doctype();
                }
                None => {
                    self.emit_quirky_doctype();
                    self.emit_eof();
                }
                Some(_) => {
                    self.state = State::BogusDoctype;
                    *pos -= width;
                }
            },
            State::BogusDoctype => match c {
                Some('>') => {
                    self.state = State::Data;
                    self.emit_doctype();
                }
                None => {
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(_) => {}
            },
            State::CdataSection => match c {
                Some(']') => self.state = State::CdataSectionBracket,
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"]");
                    self.text.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::CdataSectionBracket => {
                if c == Some(']') {
                    self.state = State::CdataSectionEnd;
                } else {
                    self.text.push(']');
                    self.state = State::CdataSection;
                    *pos -= width;
                }
            }
            State::CdataSectionEnd => match c {
                Some(']') => self.text.push(']'),
                Some('>') => self.state = State::Data,
                _ => {
                    self.text.push_str("]]");
                    self.state = State::CdataSection;
                    *pos -= width;
                }
            },
            State::ProcessingInstructionOpen => match c {
                Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                    self.state = State::ProcessingInstructionTarget;
                    *pos -= width;
                }
                None => self.emit_eof(),
                Some(_) => self.pi_to_comment(pos, width),
            },
            State::ProcessingInstructionTarget => match c {
                Some(c) if is_space(c) || c == '?' || c == '>' => {
                    let reserved = self.temp.eq_ignore_ascii_case("xml")
                        || self.temp.eq_ignore_ascii_case("xml-stylesheet");
                    if reserved {
                        self.pi_to_comment(pos, width);
                    } else {
                        self.pi_target = take(&mut self.temp);
                        match c {
                            '?' => self.state = State::ProcessingInstructionQuestionable,
                            '>' => {
                                self.state = State::Data;
                                self.emit_pi();
                            }
                            _ => self.state = State::AfterProcessingInstructionTarget,
                        }
                    }
                }
                Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_' => self.temp.push(c),
                None => self.emit_eof(),
                Some(_) => self.pi_to_comment(pos, width),
            },
            State::AfterProcessingInstructionTarget => match c {
                Some(c) if is_space(c) => {}
                None => self.emit_eof(),
                Some(_) => {
                    self.state = State::ProcessingInstructionData;
                    *pos -= width;
                }
            },
            State::ProcessingInstructionData => match c {
                Some('?') => self.state = State::ProcessingInstructionQuestionable,
                Some('>') => {
                    self.state = State::Data;
                    self.emit_pi();
                }
                None => self.emit_eof(),
                Some(_) => {
                    let run = run_until(rest, b"?>");
                    self.pi_data.push_str(&rest[..run]);
                    *pos += run - width;
                }
            },
            State::ProcessingInstructionQuestionable => match c {
                Some('>') => {
                    self.state = State::Data;
                    self.emit_pi();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.pi_data.push('?');
                    self.state = State::ProcessingInstructionData;
                    *pos -= width;
                }
            },
        }
        Turn::Go
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(markup: &str) -> Vec<Token> {
        let mut tokenizer = Tokenizer::default();
        let mut pos = 0;
        let mut out = Vec::new();
        while let Some(token) = tokenizer.next(markup, &mut pos, true, false) {
            out.push(token);
        }
        out
    }

    fn start(name: &str, attrs: &[(&str, &str)]) -> Token {
        Token::StartTag(Tag {
            name: name.into(),
            attrs: attrs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            self_closing: false,
        })
    }

    #[test]
    fn tags_attributes_and_text_are_told_apart() {
        assert_eq!(
            tokens("a<B id=x CLASS='y z' id=w checked>&amp;</b>"),
            vec![
                Token::Text("a".into()),
                start("b", &[("id", "x"), ("class", "y z"), ("checked", "")]),
                Token::Text("&".into()),
                Token::EndTag(Tag {
                    name: "b".into(),
                    ..Tag::default()
                }),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn comments_doctypes_and_instructions_are_read_as_the_standard_reads_them() {
        assert_eq!(
            tokens("<!-- a -- b --!><!---><?t d?><?xml v?><!DOCTYPE HTML PUBLIC \"p\">"),
            vec![
                Token::Comment(" a -- b ".into()),
                Token::Comment(String::new()),
                Token::ProcessingInstruction {
                    target: "t".into(),
                    data: "d".into()
                },
                Token::Comment("?xml v?".into()),
                Token::Doctype(Doctype {
                    name: Some("html".into()),
                    public_id: Some("p".into()),
                    system_id: None,
                    force_quirks: false,
                }),
                Token::Eof,
            ]
        );
    }

    #[test]
    fn markup_cut_off_waits_for_the_rest() {
        let mut tokenizer = Tokenizer::default();
        let mut text = String::from("x &am");
        let mut pos = 0;
        assert_eq!(
            tokenizer.next(&text, &mut pos, false, false),
            Some(Token::Text("x ".into()))
        );
        assert_eq!(tokenizer.next(&text, &mut pos, false, false), None);
        text.push_str("p;<!-");
        assert_eq!(
            tokenizer.next(&text, &mut pos, false, false),
            Some(Token::Text("&".into()))
        );
        assert_eq!(tokenizer.next(&text, &mut pos, false, false), None);
        text.push_str("-c-->");
        assert_eq!(
            tokenizer.next(&text, &mut pos, false, false),
            Some(Token::Comment("c".into()))
        );
    }
}
