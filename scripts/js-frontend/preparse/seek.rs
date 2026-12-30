//! 隔离版 Oxc 的补解析游标。函数头和形参照常解析，只允许命中同一源码的嵌套函数体。
use crate::{Kind, ParserConfig, ParserImpl};
use oxc_allocator::{ArenaBox, ArenaVec};
use oxc_ast::ast::{Expression, FunctionBody};
use oxc_span::Span;
use std::rc::Rc;

/// 全部使用原文的 UTF-8 字节偏移，既不保存节点也不保存源码切片。
pub struct Boundary {
    pub function: u32,
    pub body: Span,
}

pub struct Cursor {
    table: Rc<[Boundary]>,
    offset: i64,
    root: u32,
    end: u32,
    pub(crate) hits: Vec<Span>,
}

impl Cursor {
    pub fn new(table: Rc<[Boundary]>, offset: i64, root: u32, end: u32) -> Self {
        Self {
            table,
            offset,
            root,
            end,
            hits: Vec::new(),
        }
    }

    fn find(&self, function: u32, body: u32) -> Option<u32> {
        // 包装函数和待编译的根函数始终由解析器读取，包含根形参内的嵌套函数可命中。
        if function <= self.root {
            return None;
        }
        let key = u32::try_from(i64::from(function) + self.offset).ok()?;
        let i = self
            .table
            .binary_search_by_key(&key, |entry| entry.function)
            .ok()?;
        let span = self.table[i].body;
        if i64::from(span.start) != i64::from(body) + self.offset {
            return None;
        }
        let end = u32::try_from(i64::from(span.end) - self.offset).ok()?;
        (end <= self.end).then_some(end)
    }

    pub(crate) fn rewind(&mut self, position: u32) {
        // Oxc 可能试探箭头形参后回退，计数必须与最终采用的语法树一致。
        while self.hits.last().is_some_and(|hit| hit.end > position) {
            self.hits.pop();
        }
    }
}

impl<'a, C: ParserConfig> ParserImpl<'a, C> {
    pub(crate) fn verve_known_block(
        &mut self,
        function: u32,
    ) -> Option<ArenaBox<'a, FunctionBody<'a>>> {
        let start = self.cur_start();
        let token_end = self.cur_token().end();
        let cursor = self.known.as_deref_mut()?;
        let end = cursor.find(function, start)?;
        if self.token.kind() != Kind::LCurly
            || end <= token_end + 1
            || self.source_text.as_bytes().get(end as usize - 1) != Some(&b'}')
        {
            return None;
        }
        cursor.hits.push(Span::new(token_end, end - 1));
        self.lexer
            .verve_seek_close(self.source_text.len() - (end as usize - 1));
        self.bump_any();
        self.expect(Kind::RCurly);
        Some(FunctionBody::boxed(
            Span::new(start, end),
            ArenaVec::new_in(self),
            ArenaVec::new_in(self),
            self,
        ))
    }

    pub(crate) fn verve_known_expression(&mut self, function: u32) -> Option<Expression<'a>> {
        let start = self.cur_start();
        let token_end = self.cur_token().end();
        let cursor = self.known.as_deref_mut()?;
        let end = cursor.find(function, start)?;
        if end <= token_end || !self.source_text.is_char_boundary(end as usize) {
            return None;
        }
        // 终点来自原来的表达式节点，不能按逗号、右括号等字符猜测。首个词已被读取。
        cursor.hits.push(Span::new(token_end, end));
        self.lexer
            .verve_seek_close(self.source_text.len() - end as usize);
        self.prev_token_end = end;
        self.token = self.lexer.next_token();
        Some(Expression::new_null_literal(Span::new(start, end), self))
    }
}
