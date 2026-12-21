//! The table insertion modes: in table, in table text, in caption, in column group, in
//! table body, in row and in cell.

use std::mem::take;

use super::{Entry, Flow, Mode, Scope, TreeBuilder, all_space, named, split_space};
use crate::dom::Dom;
use crate::html::tokenizer::Token;

impl TreeBuilder {
    #[allow(clippy::too_many_lines)]
    pub(super) fn in_table(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(_)
                if self
                    .current()
                    .is_one_of(&["table", "tbody", "template", "tfoot", "thead", "tr"]) =>
            {
                self.table_text.clear();
                self.original = self.mode;
                self.mode = Mode::InTableText;
                Flow::Again(token)
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) => match tag.name.as_str() {
                "caption" => {
                    self.clear_to_table();
                    self.formatting.push(Entry::Marker);
                    self.insert_html(dom, &tag);
                    self.mode = Mode::InCaption;
                    Flow::Done
                }
                "colgroup" => {
                    self.clear_to_table();
                    self.insert_html(dom, &tag);
                    self.mode = Mode::InColumnGroup;
                    Flow::Done
                }
                "col" => {
                    self.clear_to_table();
                    self.insert_html(dom, &named("colgroup"));
                    self.mode = Mode::InColumnGroup;
                    Flow::Again(Token::StartTag(tag))
                }
                "tbody" | "tfoot" | "thead" => {
                    self.clear_to_table();
                    self.insert_html(dom, &tag);
                    self.mode = Mode::InTableBody;
                    Flow::Done
                }
                "td" | "th" | "tr" => {
                    self.clear_to_table();
                    self.insert_html(dom, &named("tbody"));
                    self.mode = Mode::InTableBody;
                    Flow::Again(Token::StartTag(tag))
                }
                "table" => {
                    if !self.in_scope(&["table"], Scope::Table) {
                        return Flow::Done;
                    }
                    self.pop_until(&["table"]);
                    self.reset_mode();
                    Flow::Again(Token::StartTag(tag))
                }
                "style" | "script" | "template" => self.in_head(dom, Token::StartTag(tag)),
                "input"
                    if tag
                        .attr("type")
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden")) =>
                {
                    self.insert_empty(dom, &tag);
                    Flow::Done
                }
                // In a template the form is kept, and no form element pointer set.
                "form" => {
                    let template = self.forms_as_in_template();
                    if self.form.is_some() && !template {
                        return Flow::Done;
                    }
                    let form = self.insert_empty(dom, &tag);
                    if !template {
                        self.form = Some(form);
                    }
                    Flow::Done
                }
                _ => self.foster_in_body(dom, Token::StartTag(tag)),
            },
            Token::EndTag(tag) => match tag.name.as_str() {
                "table" => {
                    if self.in_scope(&["table"], Scope::Table) {
                        self.pop_until(&["table"]);
                        self.reset_mode();
                    }
                    Flow::Done
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot"
                | "th" | "thead" | "tr" => Flow::Done,
                "template" => self.in_head(dom, Token::EndTag(tag)),
                _ => self.foster_in_body(dom, Token::EndTag(tag)),
            },
            Token::Eof => self.in_body(dom, Token::Eof),
            Token::Text(_) => self.foster_in_body(dom, token),
        }
    }

    /// "Anything else" in a table: read as in body, what it puts in the table put before it.
    fn foster_in_body(&mut self, dom: &mut Dom, token: Token) -> Flow {
        self.foster = true;
        let flow = self.in_body(dom, token);
        self.foster = false;
        flow
    }

    pub(super) fn in_table_text(&mut self, dom: &mut Dom, token: Token) -> Flow {
        if let Token::Text(text) = &token {
            self.table_text.extend(text.chars().filter(|c| *c != '\0'));
            return Flow::Done;
        }
        let pending = take(&mut self.table_text);
        if !all_space(&pending) {
            self.foster_in_body(dom, Token::Text(pending));
        } else {
            self.insert_text(dom, &pending);
        }
        self.mode = self.original;
        Flow::Again(token)
    }

    pub(super) fn in_caption(&mut self, dom: &mut Dom, token: Token) -> Flow {
        let closes = match &token {
            Token::EndTag(tag) if tag.name == "caption" => Some(false),
            Token::StartTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "caption"
                        | "col"
                        | "colgroup"
                        | "tbody"
                        | "td"
                        | "tfoot"
                        | "th"
                        | "thead"
                        | "tr"
                ) =>
            {
                Some(true)
            }
            Token::EndTag(tag) if tag.name == "table" => Some(true),
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "body"
                        | "col"
                        | "colgroup"
                        | "html"
                        | "tbody"
                        | "td"
                        | "tfoot"
                        | "th"
                        | "thead"
                        | "tr"
                ) =>
            {
                return Flow::Done;
            }
            _ => None,
        };
        let Some(again) = closes else {
            return self.in_body(dom, token);
        };
        if !self.in_scope(&["caption"], Scope::Table) {
            return Flow::Done;
        }
        self.generate_implied(None);
        self.pop_until(&["caption"]);
        self.clear_to_marker();
        self.mode = Mode::InTable;
        if again {
            Flow::Again(token)
        } else {
            Flow::Done
        }
    }

    pub(super) fn in_column_group(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match token {
            Token::Text(text) => {
                let (space, rest) = split_space(&text);
                self.insert_text(dom, space);
                if rest.is_empty() {
                    return Flow::Done;
                }
                self.leave_column_group(Token::Text(rest.to_owned()))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.insert_comment(dom, token, None);
                Flow::Done
            }
            Token::Doctype(_) => Flow::Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(dom, Token::StartTag(tag)),
            Token::StartTag(tag) if tag.name == "col" => {
                self.insert_empty(dom, &tag);
                Flow::Done
            }
            Token::EndTag(tag) if tag.name == "colgroup" => {
                if self.current_is("colgroup") {
                    self.stack.pop();
                    self.mode = Mode::InTable;
                }
                Flow::Done
            }
            Token::EndTag(tag) if tag.name == "col" => Flow::Done,
            Token::StartTag(tag) if tag.name == "template" => {
                self.in_head(dom, Token::StartTag(tag))
            }
            Token::EndTag(tag) if tag.name == "template" => self.in_head(dom, Token::EndTag(tag)),
            Token::Eof => self.in_body(dom, Token::Eof),
            other => self.leave_column_group(other),
        }
    }

    fn leave_column_group(&mut self, token: Token) -> Flow {
        if !self.current_is("colgroup") {
            return Flow::Done;
        }
        self.stack.pop();
        self.mode = Mode::InTable;
        Flow::Again(token)
    }

    pub(super) fn in_table_body(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match &token {
            Token::StartTag(tag) if tag.name == "tr" => {
                self.clear_to_table_body();
                self.insert_html(dom, tag);
                self.mode = Mode::InRow;
                Flow::Done
            }
            Token::StartTag(tag) if tag.name == "th" || tag.name == "td" => {
                self.clear_to_table_body();
                self.insert_html(dom, &named("tr"));
                self.mode = Mode::InRow;
                Flow::Again(token)
            }
            Token::EndTag(tag) if matches!(tag.name.as_str(), "tbody" | "tfoot" | "thead") => {
                if self.in_scope(&[tag.name.as_str()], Scope::Table) {
                    self.clear_to_table_body();
                    self.stack.pop();
                    self.mode = Mode::InTable;
                }
                Flow::Done
            }
            Token::StartTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead"
                ) =>
            {
                self.leave_table_body(token)
            }
            Token::EndTag(tag) if tag.name == "table" => self.leave_table_body(token),
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" | "tr"
                ) =>
            {
                Flow::Done
            }
            _ => self.in_table(dom, token),
        }
    }

    fn leave_table_body(&mut self, token: Token) -> Flow {
        if !self.in_scope(&["tbody", "thead", "tfoot"], Scope::Table) {
            return Flow::Done;
        }
        self.clear_to_table_body();
        self.stack.pop();
        self.mode = Mode::InTable;
        Flow::Again(token)
    }

    pub(super) fn in_row(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match &token {
            Token::StartTag(tag) if tag.name == "th" || tag.name == "td" => {
                self.clear_to_row();
                self.insert_html(dom, tag);
                self.mode = Mode::InCell;
                self.formatting.push(Entry::Marker);
                Flow::Done
            }
            Token::EndTag(tag) if tag.name == "tr" => {
                if self.in_scope(&["tr"], Scope::Table) {
                    self.clear_to_row();
                    self.stack.pop();
                    self.mode = Mode::InTableBody;
                }
                Flow::Done
            }
            Token::StartTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr"
                ) =>
            {
                self.leave_row(token)
            }
            Token::EndTag(tag) if tag.name == "table" => self.leave_row(token),
            Token::EndTag(tag) if matches!(tag.name.as_str(), "tbody" | "tfoot" | "thead") => {
                if !self.in_scope(&[tag.name.as_str()], Scope::Table) {
                    return Flow::Done;
                }
                self.leave_row(token)
            }
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th"
                ) =>
            {
                Flow::Done
            }
            _ => self.in_table(dom, token),
        }
    }

    fn leave_row(&mut self, token: Token) -> Flow {
        if !self.in_scope(&["tr"], Scope::Table) {
            return Flow::Done;
        }
        self.clear_to_row();
        self.stack.pop();
        self.mode = Mode::InTableBody;
        Flow::Again(token)
    }

    pub(super) fn in_cell(&mut self, dom: &mut Dom, token: Token) -> Flow {
        match &token {
            Token::EndTag(tag) if tag.name == "td" || tag.name == "th" => {
                let name = tag.name.as_str();
                if self.in_scope(&[name], Scope::Table) {
                    self.generate_implied(None);
                    self.pop_until(&[name]);
                    self.clear_to_marker();
                    self.mode = Mode::InRow;
                }
                Flow::Done
            }
            Token::StartTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "caption"
                        | "col"
                        | "colgroup"
                        | "tbody"
                        | "td"
                        | "tfoot"
                        | "th"
                        | "thead"
                        | "tr"
                ) =>
            {
                if !self.in_scope(&["td", "th"], Scope::Table) {
                    return Flow::Done;
                }
                self.close_cell();
                Flow::Again(token)
            }
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "body" | "caption" | "col" | "colgroup" | "html"
                ) =>
            {
                Flow::Done
            }
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "table" | "tbody" | "tfoot" | "thead" | "tr"
                ) =>
            {
                if !self.in_scope(&[tag.name.as_str()], Scope::Table) {
                    return Flow::Done;
                }
                self.close_cell();
                Flow::Again(token)
            }
            _ => self.in_body(dom, token),
        }
    }
}
