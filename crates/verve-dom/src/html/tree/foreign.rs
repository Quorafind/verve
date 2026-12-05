//! Tokens in foreign content (SVG and MathML), and the start tags that break out of it.

use super::{Flow, TreeBuilder, is_space};
use crate::dom::{Dom, Namespace};
use crate::html::tokenizer::{Tag, Token};

/// The start tags that leave foreign content for HTML.
fn breaks_out(tag: &Tag) -> bool {
    matches!(
        tag.name.as_str(),
        "b" | "big"
            | "blockquote"
            | "body"
            | "br"
            | "center"
            | "code"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "embed"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "hr"
            | "i"
            | "img"
            | "li"
            | "listing"
            | "menu"
            | "meta"
            | "nobr"
            | "ol"
            | "p"
            | "pre"
            | "ruby"
            | "s"
            | "small"
            | "span"
            | "strong"
            | "strike"
            | "sub"
            | "sup"
            | "table"
            | "tt"
            | "u"
            | "ul"
            | "var"
    ) || (tag.name == "font"
        && tag
            .attrs
            .iter()
            .any(|(key, _)| matches!(key.as_str(), "color" | "face" | "size")))
}

impl TreeBuilder {
    /// The rules for tokens in foreign content (an SVG or MathML element is the adjusted
    /// current node).
    pub(super) fn foreign(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                if text.chars().any(|c| c != '\0' && !is_space(c)) {
                    self.frameset_ok = false;
                }
                let text = text.replace('\0', "\u{fffd}");
                self.insert_text(dom, &text);
                Flow::Done
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) if breaks_out(&tag) => {
                self.leave_foreign();
                self.in_mode(self.mode, dom, Token::StartTag(tag))
            }
            Token::EndTag(tag) if tag.name == "br" || tag.name == "p" => {
                self.leave_foreign();
                self.in_mode(self.mode, dom, Token::EndTag(tag))
            }
            Token::StartTag(tag) => {
                let ns = self
                    .adjusted_current()
                    .map_or(Namespace::Html, |node| node.ns);
                self.insert_element(dom, &tag, ns);
                if tag.self_closing {
                    self.stack.pop();
                }
                Flow::Done
            }
            Token::EndTag(tag) => {
                let mut index = self.stack.len() - 1;
                loop {
                    if index == 0 {
                        return Flow::Done;
                    }
                    if self.stack[index].name.eq_ignore_ascii_case(&tag.name) {
                        self.stack.truncate(index);
                        return Flow::Done;
                    }
                    index -= 1;
                    if self.stack[index].ns == Namespace::Html {
                        return self.in_mode(self.mode, dom, Token::EndTag(tag));
                    }
                }
            }
            Token::Eof => self.in_mode(self.mode, dom, Token::Eof),
        }
    }

    /// Pops what is foreign until an HTML element or an integration point is current.
    fn leave_foreign(&mut self) {
        while self.stack.len() > 1 {
            let current = self.current();
            if current.ns == Namespace::Html
                || current.mathml_text_integration()
                || current.html_integration()
            {
                break;
            }
            self.stack.pop();
        }
    }
}
