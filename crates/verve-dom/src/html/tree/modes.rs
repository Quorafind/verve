//! The insertion modes around the body: initial through after head, text, in template,
//! after body and the frameset modes.

use super::{
    Entry, Flow, Mode, Open, Quirks, TreeBuilder, is_space, named, quirks_of, split_space,
};
use crate::dom::{Dom, Namespace, ShadowMode, SlotAssignment};
use crate::html::tokenizer::{State, Tag, Token};

impl TreeBuilder {
    /// The document's mode is known, by its doctype or by what came in its place.
    fn set_quirks(&mut self, dom: &mut Dom, quirks: Quirks) {
        self.quirks = quirks;
        dom.set_quirks_mode(self.document, quirks == Quirks::Full);
    }

    pub(super) fn initial(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                let (_, rest) = split_space(&text);
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.set_quirks(dom, Quirks::Full);
                self.mode = Mode::BeforeHtml;
                Flow::Again(Token::Text(rest.to_owned()))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, Some(self.document));
                Flow::Done
            }
            Token::Doctype(doctype) => {
                self.set_quirks(dom, quirks_of(&doctype));
                let node = dom.create_doctype(doctype.name.as_deref().unwrap_or(""));
                dom.set_doctype_ids(
                    node,
                    doctype.public_id.as_deref().unwrap_or(""),
                    doctype.system_id.as_deref().unwrap_or(""),
                );
                dom.append(self.document, node);
                self.mode = Mode::BeforeHtml;
                Flow::Done
            }
            other => {
                self.set_quirks(dom, Quirks::Full);
                self.mode = Mode::BeforeHtml;
                Flow::Again(other)
            }
        }
    }

    fn insert_root(&mut self, dom: &mut Dom, tag: &Tag) {
        let id = self.create_element(dom, tag, Namespace::Html);
        dom.append(self.document, id);
        self.stack.push(Open {
            id,
            name: "html".to_owned(),
            ns: Namespace::Html,
            html_annotation: false,
        });
        self.mode = Mode::BeforeHead;
    }

    pub(super) fn before_html(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Doctype(_) => Flow::Done,
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, Some(self.document));
                Flow::Done
            }
            Token::Text(text) => {
                let (_, rest) = split_space(&text);
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.insert_root(dom, &named("html"));
                Flow::Again(Token::Text(rest.to_owned()))
            }
            Token::StartTag(tag) if tag.name == "html" => {
                self.insert_root(dom, &tag);
                Flow::Done
            }
            Token::EndTag(tag) if !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") => {
                Flow::Done
            }
            other => {
                self.insert_root(dom, &named("html"));
                Flow::Again(other)
            }
        }
    }

    pub(super) fn before_head(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                let (_, rest) = split_space(&text);
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.implied_head(dom);
                Flow::Again(Token::Text(rest.to_owned()))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(dom, Token::StartTag(tag)),
            Token::StartTag(tag) if tag.name == "head" => {
                let head = self.insert_html(dom, &tag);
                self.head = Some(head);
                self.mode = Mode::InHead;
                Flow::Done
            }
            Token::EndTag(tag) if !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") => {
                Flow::Done
            }
            other => {
                self.implied_head(dom);
                Flow::Again(other)
            }
        }
    }

    fn implied_head(&mut self, dom: &mut Dom) {
        let head = self.insert_html(dom, &named("head"));
        self.head = Some(head);
        self.mode = Mode::InHead;
    }

    pub(super) fn in_head(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                let (space, rest) = split_space(&text);
                self.insert_text(dom, space);
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.stack.pop();
                self.mode = Mode::AfterHead;
                Flow::Again(Token::Text(rest.to_owned()))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) => match tag.name.as_str() {
                "html" => self.in_body(dom, Token::StartTag(tag)),
                "base" | "basefont" | "bgsound" | "link" | "meta" => {
                    self.insert_empty(dom, &tag);
                    Flow::Done
                }
                "title" => {
                    self.raw_text(dom, &tag, State::Rcdata);
                    Flow::Done
                }
                "noscript" if self.scripting => {
                    self.raw_text(dom, &tag, State::Rawtext);
                    Flow::Done
                }
                "noframes" | "style" => {
                    self.raw_text(dom, &tag, State::Rawtext);
                    Flow::Done
                }
                "noscript" => {
                    self.insert_html(dom, &tag);
                    self.mode = Mode::InHeadNoscript;
                    Flow::Done
                }
                "script" => {
                    self.raw_text(dom, &tag, State::ScriptData);
                    Flow::Done
                }
                "template" => {
                    self.template_start(dom, &tag);
                    Flow::Done
                }
                "head" => Flow::Done,
                _ => self.leave_head(Token::StartTag(tag)),
            },
            Token::EndTag(tag) => match tag.name.as_str() {
                "head" => {
                    self.stack.pop();
                    self.mode = Mode::AfterHead;
                    Flow::Done
                }
                "body" | "html" | "br" => self.leave_head(Token::EndTag(tag)),
                "template" => {
                    self.template_end();
                    Flow::Done
                }
                _ => Flow::Done,
            },
            Token::Eof => self.leave_head(Token::Eof),
        }
    }

    fn leave_head(&mut self, token: Token) -> Flow {
        self.stack.pop();
        self.mode = Mode::AfterHead;
        Flow::Again(token)
    }

    fn template_start(&mut self, dom: &mut Dom, tag: &Tag) {
        self.formatting.push(Entry::Marker);
        self.frameset_ok = false;
        self.mode = Mode::InTemplate;
        self.template_modes.push(Mode::InTemplate);
        // A declarative shadow root: its content goes in the shadow root of the element the
        // template is in, which takes the template's place on the stack.
        let mode = tag
            .attr("shadowrootmode")
            .and_then(|mode| ShadowMode::parse(&mode.to_ascii_lowercase()));
        if self.allow_shadow
            && let Some(mode) = mode
            && self.stack.len() > 1
        {
            let host = self.current().id;
            let delegates = tag.attr("shadowrootdelegatesfocus").is_some();
            if dom.can_host_shadow(host)
                && let Some(root) = dom.attach_shadow(host, mode, delegates, SlotAssignment::Named)
            {
                self.stack.push(Open {
                    id: root,
                    name: "template".to_owned(),
                    ns: Namespace::Html,
                    html_annotation: false,
                });
                return;
            }
        }
        self.insert_html(dom, tag);
    }

    fn template_end(&mut self) {
        if !self.has_template() {
            return;
        }
        self.generate_implied_thoroughly();
        self.pop_until(&["template"]);
        self.clear_to_marker();
        self.template_modes.pop();
        self.reset_mode();
    }

    pub(super) fn in_head_noscript(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(dom, Token::StartTag(tag)),
            Token::EndTag(tag) if tag.name == "noscript" => {
                self.stack.pop();
                self.mode = Mode::InHead;
                Flow::Done
            }
            Token::Text(text) => {
                let (space, rest) = split_space(&text);
                if !space.is_empty() {
                    self.in_head(dom, Token::Text(space.to_owned()));
                }
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.leave_noscript(Token::Text(rest.to_owned()))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.in_head(dom, token)
            }
            Token::StartTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "basefont" | "bgsound" | "link" | "meta" | "noframes" | "style"
                ) =>
            {
                self.in_head(dom, Token::StartTag(tag))
            }
            Token::StartTag(tag) if matches!(tag.name.as_str(), "head" | "noscript") => Flow::Done,
            Token::EndTag(tag) if tag.name != "br" => Flow::Done,
            other => self.leave_noscript(other),
        }
    }

    fn leave_noscript(&mut self, token: Token) -> Flow {
        self.stack.pop();
        self.mode = Mode::InHead;
        Flow::Again(token)
    }

    pub(super) fn after_head(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                let (space, rest) = split_space(&text);
                self.insert_text(dom, space);
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.implied_body(dom);
                Flow::Again(Token::Text(rest.to_owned()))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) => match tag.name.as_str() {
                "html" => self.in_body(dom, Token::StartTag(tag)),
                "body" => {
                    self.insert_html(dom, &tag);
                    self.frameset_ok = false;
                    self.mode = Mode::InBody;
                    Flow::Done
                }
                "frameset" => {
                    self.insert_html(dom, &tag);
                    self.mode = Mode::InFrameset;
                    Flow::Done
                }
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                | "style" | "template" | "title" => {
                    let Some(head) = self.head else {
                        return Flow::Done;
                    };
                    self.stack.push(Open {
                        id: head,
                        name: "head".to_owned(),
                        ns: Namespace::Html,
                        html_annotation: false,
                    });
                    let flow = self.in_head(dom, Token::StartTag(tag));
                    if let Some(at) = self.stack.iter().rposition(|open| open.id == head) {
                        self.stack.remove(at);
                    }
                    flow
                }
                "head" => Flow::Done,
                _ => {
                    self.implied_body(dom);
                    Flow::Again(Token::StartTag(tag))
                }
            },
            Token::EndTag(tag) => match tag.name.as_str() {
                "template" => self.in_head(dom, Token::EndTag(tag)),
                "body" | "html" | "br" => {
                    self.implied_body(dom);
                    Flow::Again(Token::EndTag(tag))
                }
                _ => Flow::Done,
            },
            Token::Eof => {
                self.implied_body(dom);
                Flow::Again(Token::Eof)
            }
        }
    }

    fn implied_body(&mut self, dom: &mut Dom) {
        self.insert_html(dom, &named("body"));
        self.mode = Mode::InBody;
    }

    pub(super) fn text(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                self.insert_text(dom, &text);
                Flow::Done
            }
            Token::Eof => {
                if self.current_is("script") {
                    dom.mark_started(self.current().id);
                }
                self.stack.pop();
                self.mode = self.original;
                Flow::Again(Token::Eof)
            }
            Token::EndTag(tag) => {
                let popped = self.stack.pop();
                self.mode = self.original;
                if tag.name == "script"
                    && self.streaming
                    && !self.has_template()
                    && let Some(script) = popped.filter(|open| open.is("script"))
                {
                    self.paused = Some(script.id);
                }
                Flow::Done
            }
            _ => Flow::Done,
        }
    }

    pub(super) fn in_template(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(_)
            | Token::Comment(_)
            | Token::ProcessingInstruction { .. }
            | Token::Doctype(_) => self.in_body(dom, token),
            Token::StartTag(tag) => {
                let mode = match tag.name.as_str() {
                    "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                    | "style" | "template" | "title" => {
                        return self.in_head(dom, Token::StartTag(tag));
                    }
                    "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => Mode::InTable,
                    "col" => Mode::InColumnGroup,
                    "tr" => Mode::InTableBody,
                    "td" | "th" => Mode::InRow,
                    _ => Mode::InBody,
                };
                self.template_modes.pop();
                self.template_modes.push(mode);
                self.mode = mode;
                Flow::Again(Token::StartTag(tag))
            }
            Token::EndTag(tag) if tag.name == "template" => self.in_head(dom, Token::EndTag(tag)),
            Token::EndTag(_) => Flow::Done,
            Token::Eof => {
                if !self.has_template() {
                    self.stop();
                    return Flow::Done;
                }
                self.pop_until(&["template"]);
                self.clear_to_marker();
                self.template_modes.pop();
                self.reset_mode();
                Flow::Again(Token::Eof)
            }
        }
    }

    pub(super) fn after_body(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                let (space, rest) = split_space(&text);
                if !space.is_empty() {
                    self.in_body(dom, Token::Text(space.to_owned()));
                }
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.mode = Mode::InBody;
                Flow::Again(Token::Text(rest.to_owned()))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                let root = self.stack.first().map(|open| open.id);
                self.insert_comment(dom, token, root);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(dom, Token::StartTag(tag)),
            Token::EndTag(tag) if tag.name == "html" => {
                if self.context.is_none() {
                    self.mode = Mode::AfterAfterBody;
                }
                Flow::Done
            }
            Token::Eof => {
                self.stop();
                Flow::Done
            }
            other => {
                self.mode = Mode::InBody;
                Flow::Again(other)
            }
        }
    }

    /// Inserts the whitespace of `text` and drops the rest, as the frameset modes do.
    fn frameset_text(&mut self, dom: &mut Dom, text: &str) {
        let space: String = text.chars().filter(|c| is_space(*c)).collect();
        self.insert_text(dom, &space);
    }

    pub(super) fn in_frameset(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => self.frameset_text(dom, &text),
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
            }
            Token::StartTag(tag) => match tag.name.as_str() {
                "html" => return self.in_body(dom, Token::StartTag(tag)),
                "frameset" => {
                    self.insert_html(dom, &tag);
                }
                "frame" => {
                    self.insert_empty(dom, &tag);
                }
                "noframes" => return self.in_head(dom, Token::StartTag(tag)),
                _ => {}
            },
            // The root `<html>` alone is open: the fragment case, ignored.
            Token::EndTag(tag) if tag.name == "frameset" && self.stack.len() > 1 => {
                self.stack.pop();
                if self.context.is_none() && !self.current_is("frameset") {
                    self.mode = Mode::AfterFrameset;
                }
            }
            Token::Eof => self.stop(),
            _ => {}
        }
        Flow::Done
    }

    pub(super) fn after_frameset(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => self.frameset_text(dom, &text),
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
            }
            Token::StartTag(tag) if tag.name == "html" => {
                return self.in_body(dom, Token::StartTag(tag));
            }
            Token::StartTag(tag) if tag.name == "noframes" => {
                return self.in_head(dom, Token::StartTag(tag));
            }
            Token::EndTag(tag) if tag.name == "html" => self.mode = Mode::AfterAfterFrameset,
            Token::Eof => self.stop(),
            _ => {}
        }
        Flow::Done
    }

    pub(super) fn after_after_body(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, Some(self.document));
                Flow::Done
            }
            Token::Doctype(_) => self.in_body(dom, token),
            Token::Text(text) => {
                let (space, rest) = split_space(&text);
                if !space.is_empty() {
                    self.in_body(dom, Token::Text(space.to_owned()));
                }
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.mode = Mode::InBody;
                Flow::Again(Token::Text(rest.to_owned()))
            }
            Token::StartTag(tag) if tag.name == "html" => self.in_body(dom, Token::StartTag(tag)),
            Token::Eof => {
                self.stop();
                Flow::Done
            }
            other => {
                self.mode = Mode::InBody;
                Flow::Again(other)
            }
        }
    }

    pub(super) fn after_after_frameset(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, Some(self.document));
            }
            Token::Doctype(_) => return self.in_body(dom, token),
            Token::Text(text) => {
                let space: String = text.chars().filter(|c| is_space(*c)).collect();
                if !space.is_empty() {
                    return self.in_body(dom, Token::Text(space));
                }
            }
            Token::StartTag(tag) if tag.name == "html" => {
                return self.in_body(dom, Token::StartTag(tag));
            }
            Token::StartTag(tag) if tag.name == "noframes" => {
                return self.in_head(dom, Token::StartTag(tag));
            }
            Token::Eof => self.stop(),
            _ => {}
        }
        Flow::Done
    }
}
