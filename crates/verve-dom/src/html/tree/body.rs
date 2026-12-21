//! The "in body" insertion mode: what the start and end tags of the body's content do.

use super::{Entry, Flow, HEADINGS, Mode, Quirks, Scope, TreeBuilder, all_space, named};
use crate::dom::{Dom, Namespace, NodeId};
use crate::html::tokenizer::{State, Tag, Token};

impl TreeBuilder {
    pub(super) fn in_body(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                let text = if text.contains('\0') {
                    text.replace('\0', "")
                } else {
                    text
                };
                if text.is_empty() {
                    return Flow::Done;
                }
                self.reconstruct(dom);
                self.insert_text(dom, &text);
                if !all_space(&text) {
                    self.frameset_ok = false;
                }
                Flow::Done
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) => self.body_start(dom, tag),
            Token::EndTag(tag) => self.body_end(dom, tag),
            Token::Eof => {
                if !self.template_modes.is_empty() {
                    return self.in_template(dom, Token::Eof);
                }
                self.stop();
                Flow::Done
            }
        }
    }

    /// Puts the attributes of `tag` that `id` does not have on it.
    fn add_missing_attrs(dom: &mut Dom, id: NodeId, tag: &Tag) {
        for (key, value) in &tag.attrs {
            if dom.get_attr(id, key).is_none() {
                dom.set_attr(id, key, value);
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the start tags of the standard's \"in body\" insertion mode, kept in its order"
    )]
    fn body_start(&mut self, dom: &mut Dom, mut tag: Tag) -> Flow {
        match tag.name.as_str() {
            "html" => {
                if !self.has_template() && self.context.is_none() {
                    let root = self.stack[0].id;
                    Self::add_missing_attrs(dom, root, &tag);
                }
            }
            "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style"
            | "template" | "title" => return self.in_head(dom, Token::StartTag(tag)),
            "body" => {
                if self.stack.len() > 1 && self.stack[1].is("body") && !self.has_template() {
                    self.frameset_ok = false;
                    let body = self.stack[1].id;
                    Self::add_missing_attrs(dom, body, &tag);
                }
            }
            "frameset" => {
                if self.stack.len() > 1 && self.stack[1].is("body") && self.frameset_ok {
                    dom.detach(self.stack[1].id);
                    self.stack.truncate(1);
                    self.insert_html(dom, &tag);
                    self.mode = Mode::InFrameset;
                }
            }
            "address" | "article" | "aside" | "blockquote" | "center" | "details" | "dialog"
            | "dir" | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header"
            | "hgroup" | "main" | "menu" | "nav" | "ol" | "p" | "search" | "section"
            | "summary" | "ul" => {
                self.close_p_in_button_scope();
                self.insert_html(dom, &tag);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p_in_button_scope();
                if self.current().is_one_of(HEADINGS) {
                    self.stack.pop();
                }
                self.insert_html(dom, &tag);
            }
            "pre" | "listing" => {
                self.close_p_in_button_scope();
                self.insert_html(dom, &tag);
                self.skip_newline = true;
                self.frameset_ok = false;
            }
            "form" => {
                let template = self.forms_as_in_template();
                if self.form.is_none() || template {
                    self.close_p_in_button_scope();
                    let form = self.insert_html(dom, &tag);
                    if !template {
                        self.form = Some(form);
                    }
                }
            }
            "li" | "dd" | "dt" => {
                self.frameset_ok = false;
                let closes: &[&str] = if tag.name == "li" {
                    &["li"]
                } else {
                    &["dd", "dt"]
                };
                for index in (0..self.stack.len()).rev() {
                    let node = &self.stack[index];
                    if node.is_one_of(closes) {
                        let name = node.name.clone();
                        self.generate_implied(Some(&name));
                        self.pop_until(&[name.as_str()]);
                        break;
                    }
                    if node.is_special() && !node.is_one_of(&["address", "div", "p"]) {
                        break;
                    }
                }
                self.close_p_in_button_scope();
                self.insert_html(dom, &tag);
            }
            "plaintext" => {
                self.close_p_in_button_scope();
                self.insert_html(dom, &tag);
                self.next_state = Some(State::Plaintext);
            }
            "button" => {
                if self.in_scope(&["button"], Scope::Default) {
                    self.generate_implied(None);
                    self.pop_until(&["button"]);
                }
                self.reconstruct(dom);
                self.insert_html(dom, &tag);
                self.frameset_ok = false;
            }
            "a" => {
                let mut open_a = None;
                for entry in self.formatting.iter().rev() {
                    match entry {
                        Entry::Marker => break,
                        Entry::Element { id, tag } if tag.name == "a" => {
                            open_a = Some(*id);
                            break;
                        }
                        Entry::Element { .. } => {}
                    }
                }
                if let Some(a) = open_a {
                    if self.adoption(dom, "a") {
                        self.any_other_end(dom, "a");
                    }
                    if let Some(at) = self.formatting_position(a) {
                        self.formatting.remove(at);
                    }
                    if let Some(at) = self.stack.iter().rposition(|open| open.id == a) {
                        self.stack.remove(at);
                    }
                }
                self.reconstruct(dom);
                let id = self.insert_html(dom, &tag);
                self.push_formatting(id, tag);
            }
            "b" | "big" | "code" | "em" | "font" | "i" | "s" | "small" | "strike" | "strong"
            | "tt" | "u" => {
                self.reconstruct(dom);
                let id = self.insert_html(dom, &tag);
                self.push_formatting(id, tag);
            }
            "nobr" => {
                self.reconstruct(dom);
                if self.in_scope(&["nobr"], Scope::Default) {
                    if self.adoption(dom, "nobr") {
                        self.any_other_end(dom, "nobr");
                    }
                    self.reconstruct(dom);
                }
                let id = self.insert_html(dom, &tag);
                self.push_formatting(id, tag);
            }
            "applet" | "marquee" | "object" => {
                self.reconstruct(dom);
                self.insert_html(dom, &tag);
                self.formatting.push(Entry::Marker);
                self.frameset_ok = false;
            }
            "table" => {
                if self.quirks != Quirks::Full {
                    self.close_p_in_button_scope();
                }
                self.insert_html(dom, &tag);
                self.frameset_ok = false;
                self.mode = Mode::InTable;
            }
            "area" | "br" | "embed" | "img" | "keygen" | "wbr" => {
                self.reconstruct(dom);
                self.insert_empty(dom, &tag);
                self.frameset_ok = false;
            }
            "input" => {
                if self.select_context() {
                    return Flow::Done;
                }
                if self.in_scope(&["select"], Scope::Default) {
                    self.pop_until(&["select"]);
                }
                self.reconstruct(dom);
                self.insert_empty(dom, &tag);
                let hidden = tag
                    .attr("type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden"));
                if !hidden {
                    self.frameset_ok = false;
                }
            }
            "param" | "source" | "track" => {
                self.insert_empty(dom, &tag);
            }
            "hr" => {
                self.close_p_in_button_scope();
                if self.in_scope(&["select"], Scope::Default) {
                    self.generate_implied(None);
                }
                self.insert_empty(dom, &tag);
                self.frameset_ok = false;
            }
            "image" => {
                tag.name = "img".to_owned();
                return Flow::Again(Token::StartTag(tag));
            }
            "textarea" => {
                self.insert_html(dom, &tag);
                self.skip_newline = true;
                self.next_state = Some(State::Rcdata);
                self.original = self.mode;
                self.frameset_ok = false;
                self.mode = Mode::Text;
            }
            "xmp" => {
                self.close_p_in_button_scope();
                self.reconstruct(dom);
                self.frameset_ok = false;
                self.raw_text(dom, &tag, State::Rawtext);
            }
            "iframe" => {
                self.frameset_ok = false;
                self.raw_text(dom, &tag, State::Rawtext);
            }
            "noembed" => self.raw_text(dom, &tag, State::Rawtext),
            "noscript" if self.scripting => self.raw_text(dom, &tag, State::Rawtext),
            "select" => {
                if self.select_context() {
                    return Flow::Done;
                }
                if self.in_scope(&["select"], Scope::Default) {
                    self.pop_until(&["select"]);
                } else {
                    self.reconstruct(dom);
                    self.insert_html(dom, &tag);
                    self.frameset_ok = false;
                }
            }
            "option" => {
                if self.in_scope(&["select"], Scope::Default) {
                    self.generate_implied(Some("optgroup"));
                } else if self.current_is("option") {
                    self.stack.pop();
                }
                self.reconstruct(dom);
                self.insert_html(dom, &tag);
            }
            "optgroup" => {
                if self.in_scope(&["select"], Scope::Default) {
                    self.generate_implied(None);
                } else if self.current_is("option") {
                    self.stack.pop();
                }
                self.reconstruct(dom);
                self.insert_html(dom, &tag);
            }
            "rb" | "rtc" => {
                if self.in_scope(&["ruby"], Scope::Default) {
                    self.generate_implied(None);
                }
                self.insert_html(dom, &tag);
            }
            "rp" | "rt" => {
                if self.in_scope(&["ruby"], Scope::Default) {
                    self.generate_implied(Some("rtc"));
                }
                self.insert_html(dom, &tag);
            }
            "math" | "svg" => {
                self.reconstruct(dom);
                let ns = if tag.name == "math" {
                    Namespace::MathMl
                } else {
                    Namespace::Svg
                };
                self.insert_element(dom, &tag, ns);
                if tag.self_closing {
                    self.stack.pop();
                }
            }
            "caption" | "col" | "colgroup" | "frame" | "head" | "tbody" | "td" | "tfoot" | "th"
            | "thead" | "tr" => {}
            _ => {
                self.reconstruct(dom);
                self.insert_html(dom, &tag);
            }
        }
        Flow::Done
    }

    /// A fragment parse in a `<select>`, where `<select>` and `<input>` are dropped.
    fn select_context(&self) -> bool {
        self.context
            .as_ref()
            .is_some_and(|context| context.is("select"))
    }

    #[allow(clippy::too_many_lines)]
    fn body_end(&mut self, dom: &mut Dom, tag: Tag) -> Flow {
        let name = tag.name.as_str();
        match name {
            "template" => return self.in_head(dom, Token::EndTag(tag)),
            "body" => {
                if self.in_scope(&["body"], Scope::Default) {
                    self.mode = Mode::AfterBody;
                }
            }
            "html" => {
                if self.in_scope(&["body"], Scope::Default) {
                    self.mode = Mode::AfterBody;
                    return Flow::Again(Token::EndTag(tag));
                }
            }
            "address" | "article" | "aside" | "blockquote" | "button" | "center" | "details"
            | "dialog" | "dir" | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer"
            | "header" | "hgroup" | "listing" | "main" | "menu" | "nav" | "ol" | "pre"
            | "search" | "section" | "select" | "summary" | "ul" => {
                if self.in_scope(&[name], Scope::Default) {
                    self.generate_implied(None);
                    self.pop_until(&[name]);
                }
            }
            "form" => {
                if self.forms_as_in_template() {
                    if self.in_scope(&["form"], Scope::Default) {
                        self.generate_implied(None);
                        self.pop_until(&["form"]);
                    }
                } else {
                    let node = self.form.take();
                    if let Some(node) = node
                        && self.id_in_scope(node, Scope::Default)
                    {
                        self.generate_implied(None);
                        if let Some(at) = self.stack.iter().rposition(|open| open.id == node) {
                            self.stack.remove(at);
                        }
                    }
                }
            }
            "p" => {
                if !self.in_scope(&["p"], Scope::Button) {
                    self.insert_html(dom, &named("p"));
                }
                self.close_p();
            }
            "li" => {
                if self.in_scope(&["li"], Scope::ListItem) {
                    self.generate_implied(Some("li"));
                    self.pop_until(&["li"]);
                }
            }
            "dd" | "dt" => {
                if self.in_scope(&[name], Scope::Default) {
                    self.generate_implied(Some(name));
                    self.pop_until(&[name]);
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if self.in_scope(HEADINGS, Scope::Default) {
                    self.generate_implied(None);
                    self.pop_until(HEADINGS);
                }
            }
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small"
            | "strike" | "strong" | "tt" | "u" => {
                if self.adoption(dom, name) {
                    self.any_other_end(dom, name);
                }
            }
            "applet" | "marquee" | "object" => {
                if self.in_scope(&[name], Scope::Default) {
                    self.generate_implied(None);
                    self.pop_until(&[name]);
                    self.clear_to_marker();
                }
            }
            "br" => return self.body_start(dom, named("br")),
            _ => self.any_other_end(dom, name),
        }
        Flow::Done
    }

    fn any_other_end(&mut self, _dom: &mut Dom, name: &str) {
        for index in (0..self.stack.len()).rev() {
            let node = &self.stack[index];
            if node.is(name) {
                self.generate_implied(Some(name));
                self.stack.truncate(index);
                return;
            }
            if node.is_special() {
                return;
            }
        }
    }
}
