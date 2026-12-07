//! GLSL ES 1.00 / 3.00 preprocessor supporting `#version`, `#define` (object & function-like),
//! `#undef`, `#ifdef`/`#ifndef`/`#if`/`#elif`/`#else`/`#endif`, `defined()`, line continuations,
//! and comment stripping.

use std::collections::{HashMap, HashSet};

/// Result of preprocessing a single GLSL ES shader source.
#[derive(Clone, Debug)]
pub struct Preprocessed {
    /// GLSL ES version (100 for WebGL 1, 300 for WebGL 2).
    pub version: u32,
    pub source: String,
}

#[derive(Clone, Debug)]
struct Macro {
    params: Option<Vec<String>>,
    body: String,
}

#[derive(Clone, Copy)]
struct CondFrame {
    parent_active: bool,
    active: bool,
    taken: bool,
}

/// Preprocesses GLSL ES source code into clean macro-expanded text.
pub fn preprocess(source: &str) -> Result<Preprocessed, String> {
    let joined = join_continuations(source);
    let cleaned = strip_comments(&joined);
    let mut version = 100u32;
    let mut macros = default_macros(100);
    let mut stack: Vec<CondFrame> = Vec::new();
    let mut out = String::with_capacity(cleaned.len());

    for raw_line in cleaned.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('#') {
            handle_directive(rest.trim(), &mut version, &mut macros, &mut stack)?;
            out.push('\n');
            continue;
        }
        if is_active(&stack) {
            let expanded = expand_line(raw_line, &macros, &mut HashSet::new());
            out.push_str(&expanded);
        }
        out.push('\n');
    }

    Ok(Preprocessed {
        version,
        source: out,
    })
}

fn default_macros(version: u32) -> HashMap<String, Macro> {
    let mut map = HashMap::new();
    for (name, val) in [
        ("GL_ES", "1"),
        ("GL_FRAGMENT_PRECISION_HIGH", "1"),
        ("__VERSION__", if version >= 300 { "300" } else { "100" }),
        ("__LINE__", "1"),
        ("__FILE__", "0"),
    ] {
        map.insert(
            name.to_owned(),
            Macro {
                params: None,
                body: val.to_owned(),
            },
        );
    }
    map
}

fn is_active(stack: &[CondFrame]) -> bool {
    stack.last().is_none_or(|f| f.active)
}

fn handle_directive(
    rest: &str,
    version: &mut u32,
    macros: &mut HashMap<String, Macro>,
    stack: &mut Vec<CondFrame>,
) -> Result<(), String> {
    let (cmd, arg) = split_word(rest);
    let parent_active = is_active(stack);
    match cmd {
        "" => {}
        "ifdef" => {
            let (name, _) = split_word(arg);
            let cond = parent_active && macros.contains_key(name);
            stack.push(CondFrame {
                parent_active,
                active: cond,
                taken: cond,
            });
        }
        "ifndef" => {
            let (name, _) = split_word(arg);
            let cond = parent_active && !macros.contains_key(name);
            stack.push(CondFrame {
                parent_active,
                active: cond,
                taken: cond,
            });
        }
        "if" => {
            let cond = parent_active && eval_if_expr(arg, macros);
            stack.push(CondFrame {
                parent_active,
                active: cond,
                taken: cond,
            });
        }
        "elif" => {
            let Some(top) = stack.last_mut() else {
                return Err("Unexpected #elif without matching #if".into());
            };
            let cond = top.parent_active && !top.taken && eval_if_expr(arg, macros);
            top.active = cond;
            top.taken |= cond;
        }
        "else" => {
            let Some(top) = stack.last_mut() else {
                return Err("Unexpected #else without matching #if".into());
            };
            top.active = top.parent_active && !top.taken;
            top.taken = true;
        }
        "endif" if stack.pop().is_none() => {
            return Err("Unexpected #endif without matching #if".into());
        }
        "endif" => {}
        _ if !parent_active => {}
        "version" => {
            let (num, _) = split_word(arg);
            if let Ok(v) = num.parse::<u32>() {
                *version = v;
                macros.insert(
                    "__VERSION__".into(),
                    Macro {
                        params: None,
                        body: v.to_string(),
                    },
                );
            }
        }
        "define" => parse_define(arg, macros),
        "undef" => {
            let (name, _) = split_word(arg);
            macros.remove(name);
        }
        "extension" | "pragma" | "line" => {}
        "error" => return Err(format!("GLSL #error: {arg}")),
        _ => {}
    }
    Ok(())
}

fn parse_define(arg: &str, macros: &mut HashMap<String, Macro>) {
    let bytes = arg.as_bytes();
    let mut i = 0;
    while i < bytes.len() && is_ident_char(bytes[i]) {
        i += 1;
    }
    if i == 0 {
        return;
    }
    let name = arg[..i].to_owned();
    if i < bytes.len()
        && bytes[i] == b'('
        && let Some(close) = arg[i + 1..].find(')')
    {
        let param_str = &arg[i + 1..i + 1 + close];
        let params: Vec<String> = param_str
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let body = arg[i + 2 + close..].trim().to_owned();
        macros.insert(
            name,
            Macro {
                params: Some(params),
                body,
            },
        );
        return;
    }
    let body = arg[i..].trim().to_owned();
    macros.insert(name, Macro { params: None, body });
}

fn expand_line(
    input: &str,
    macros: &HashMap<String, Macro>,
    visiting: &mut HashSet<String>,
) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let ident = &input[start..i];
            if let Some(mac) = macros.get(ident)
                && !visiting.contains(ident)
            {
                if let Some(params) = &mac.params {
                    if let Some((args, next_i)) = parse_macro_call(input, i) {
                        i = next_i;
                        let substituted = substitute_params(&mac.body, params, &args, macros);
                        visiting.insert(ident.to_owned());
                        let expanded = expand_line(&substituted, macros, visiting);
                        visiting.remove(ident);
                        out.push_str(&expanded);
                        continue;
                    }
                } else {
                    visiting.insert(ident.to_owned());
                    let expanded = expand_line(&mac.body, macros, visiting);
                    visiting.remove(ident);
                    out.push_str(&expanded);
                    continue;
                }
            }
            out.push_str(ident);
        } else {
            let ch = input[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn parse_macro_call(input: &str, start: usize) -> Option<(Vec<String>, usize)> {
    let bytes = input.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'(' {
        return None;
    }
    i += 1;
    let mut args = Vec::new();
    let mut depth = 1usize;
    let mut cur = String::new();
    while i < bytes.len() {
        let ch = input[i..].chars().next()?;
        i += ch.len_utf8();
        match ch {
            '(' => {
                depth += 1;
                cur.push(ch);
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    if !cur.trim().is_empty() || !args.is_empty() {
                        args.push(cur.trim().to_owned());
                    }
                    return Some((args, i));
                }
                cur.push(ch);
            }
            ',' if depth == 1 => {
                args.push(cur.trim().to_owned());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    None
}

fn substitute_params(
    body: &str,
    params: &[String],
    args: &[String],
    macros: &HashMap<String, Macro>,
) -> String {
    let mut expanded_args = Vec::with_capacity(args.len());
    for a in args {
        expanded_args.push(expand_line(a, macros, &mut HashSet::new()));
    }
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let ident = &body[start..i];
            if let Some(pos) = params.iter().position(|p| p == ident) {
                if let Some(val) = expanded_args.get(pos) {
                    out.push_str(val);
                }
            } else {
                out.push_str(ident);
            }
        } else {
            let ch = body[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn join_continuations(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
                continue;
            }
        }
        let ch = source[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            out.push(' ');
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        let ch = source[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn split_word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    let end = s
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(s.len());
    (&s[..end], s[end..].trim_start())
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

// ─── #if / #elif integer constant expression evaluator ──────────────────────────────────────

fn eval_if_expr(expr: &str, macros: &HashMap<String, Macro>) -> bool {
    let resolved = resolve_defined(expr, macros);
    let expanded = expand_line(&resolved, macros, &mut HashSet::new());
    let tokens = lex_if_tokens(&expanded);
    let mut p = IfParser {
        tokens: &tokens,
        pos: 0,
    };
    p.parse_ternary() != 0
}

fn resolve_defined(expr: &str, macros: &HashMap<String, Macro>) -> String {
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &expr[start..i];
            if word == "defined" {
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let paren = i < bytes.len() && bytes[i] == b'(';
                if paren {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                }
                let nstart = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                let name = &expr[nstart..i];
                if paren {
                    while i < bytes.len() && bytes[i] != b')' {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                out.push(if macros.contains_key(name) { '1' } else { '0' });
            } else {
                out.push_str(word);
            }
        } else {
            let ch = expr[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum IfTok {
    Num(i64),
    LParen,
    RParen,
    Quest,
    Colon,
    OrOr,
    AndAnd,
    BitOr,
    BitXor,
    BitAnd,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Shl,
    Shr,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Not,
    BitNot,
}

fn lex_if_tokens(src: &str) -> Vec<IfTok> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let s = src[start..i].trim_end_matches(['u', 'U', 'l', 'L']);
            let val = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                i64::from_str_radix(hex, 16).unwrap_or(0)
            } else if s.len() > 1 && s.starts_with('0') {
                i64::from_str_radix(&s[1..], 8).unwrap_or(0)
            } else {
                s.parse::<i64>().unwrap_or(0)
            };
            out.push(IfTok::Num(val));
            continue;
        }
        if is_ident_start(b[i]) {
            while i < b.len() && is_ident_char(b[i]) {
                i += 1;
            }
            // Undefined identifiers evaluate to 0 in C/GLSL #if expressions.
            out.push(IfTok::Num(0));
            continue;
        }
        let two = if i + 1 < b.len() { &src[i..i + 2] } else { "" };
        if let Some(tok) = match two {
            "||" => Some(IfTok::OrOr),
            "&&" => Some(IfTok::AndAnd),
            "==" => Some(IfTok::Eq),
            "!=" => Some(IfTok::Ne),
            "<=" => Some(IfTok::Le),
            ">=" => Some(IfTok::Ge),
            "<<" => Some(IfTok::Shl),
            ">>" => Some(IfTok::Shr),
            _ => None,
        } {
            out.push(tok);
            i += 2;
            continue;
        }
        if let Some(tok) = match b[i] {
            b'(' => Some(IfTok::LParen),
            b')' => Some(IfTok::RParen),
            b'?' => Some(IfTok::Quest),
            b':' => Some(IfTok::Colon),
            b'|' => Some(IfTok::BitOr),
            b'^' => Some(IfTok::BitXor),
            b'&' => Some(IfTok::BitAnd),
            b'<' => Some(IfTok::Lt),
            b'>' => Some(IfTok::Gt),
            b'+' => Some(IfTok::Add),
            b'-' => Some(IfTok::Sub),
            b'*' => Some(IfTok::Mul),
            b'/' => Some(IfTok::Div),
            b'%' => Some(IfTok::Rem),
            b'!' => Some(IfTok::Not),
            b'~' => Some(IfTok::BitNot),
            _ => None,
        } {
            out.push(tok);
        }
        i += 1;
    }
    out
}

struct IfParser<'a> {
    tokens: &'a [IfTok],
    pos: usize,
}

impl IfParser<'_> {
    fn peek(&self) -> Option<&IfTok> {
        self.tokens.get(self.pos)
    }

    fn eat(&mut self, tok: &IfTok) -> bool {
        if self.peek() == Some(tok) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_ternary(&mut self) -> i64 {
        let cond = self.parse_or();
        if self.eat(&IfTok::Quest) {
            let t = self.parse_ternary();
            let _ = self.eat(&IfTok::Colon);
            let f = self.parse_ternary();
            if cond != 0 { t } else { f }
        } else {
            cond
        }
    }

    fn parse_or(&mut self) -> i64 {
        let mut lhs = self.parse_and();
        while self.eat(&IfTok::OrOr) {
            let rhs = self.parse_and();
            lhs = i64::from(lhs != 0 || rhs != 0);
        }
        lhs
    }

    fn parse_and(&mut self) -> i64 {
        let mut lhs = self.parse_bitor();
        while self.eat(&IfTok::AndAnd) {
            let rhs = self.parse_bitor();
            lhs = i64::from(lhs != 0 && rhs != 0);
        }
        lhs
    }

    fn parse_bitor(&mut self) -> i64 {
        let mut lhs = self.parse_bitxor();
        while self.eat(&IfTok::BitOr) {
            lhs |= self.parse_bitxor();
        }
        lhs
    }

    fn parse_bitxor(&mut self) -> i64 {
        let mut lhs = self.parse_bitand();
        while self.eat(&IfTok::BitXor) {
            lhs ^= self.parse_bitand();
        }
        lhs
    }

    fn parse_bitand(&mut self) -> i64 {
        let mut lhs = self.parse_eq();
        while self.eat(&IfTok::BitAnd) {
            lhs &= self.parse_eq();
        }
        lhs
    }

    fn parse_eq(&mut self) -> i64 {
        let mut lhs = self.parse_rel();
        loop {
            if self.eat(&IfTok::Eq) {
                lhs = i64::from(lhs == self.parse_rel());
            } else if self.eat(&IfTok::Ne) {
                lhs = i64::from(lhs != self.parse_rel());
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_rel(&mut self) -> i64 {
        let mut lhs = self.parse_shift();
        loop {
            if self.eat(&IfTok::Lt) {
                lhs = i64::from(lhs < self.parse_shift());
            } else if self.eat(&IfTok::Le) {
                lhs = i64::from(lhs <= self.parse_shift());
            } else if self.eat(&IfTok::Gt) {
                lhs = i64::from(lhs > self.parse_shift());
            } else if self.eat(&IfTok::Ge) {
                lhs = i64::from(lhs >= self.parse_shift());
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_shift(&mut self) -> i64 {
        let mut lhs = self.parse_add();
        loop {
            if self.eat(&IfTok::Shl) {
                lhs = lhs.wrapping_shl(self.parse_add() as u32);
            } else if self.eat(&IfTok::Shr) {
                lhs = lhs.wrapping_shr(self.parse_add() as u32);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_add(&mut self) -> i64 {
        let mut lhs = self.parse_mul();
        loop {
            if self.eat(&IfTok::Add) {
                lhs = lhs.wrapping_add(self.parse_mul());
            } else if self.eat(&IfTok::Sub) {
                lhs = lhs.wrapping_sub(self.parse_mul());
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_mul(&mut self) -> i64 {
        let mut lhs = self.parse_unary();
        loop {
            if self.eat(&IfTok::Mul) {
                lhs = lhs.wrapping_mul(self.parse_unary());
            } else if self.eat(&IfTok::Div) {
                let r = self.parse_unary();
                lhs = if r == 0 { 0 } else { lhs.wrapping_div(r) };
            } else if self.eat(&IfTok::Rem) {
                let r = self.parse_unary();
                lhs = if r == 0 { 0 } else { lhs.wrapping_rem(r) };
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_unary(&mut self) -> i64 {
        if self.eat(&IfTok::Add) {
            return self.parse_unary();
        }
        if self.eat(&IfTok::Sub) {
            return self.parse_unary().wrapping_neg();
        }
        if self.eat(&IfTok::Not) {
            return i64::from(self.parse_unary() == 0);
        }
        if self.eat(&IfTok::BitNot) {
            return !self.parse_unary();
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> i64 {
        match self.peek().cloned() {
            Some(IfTok::Num(n)) => {
                self.pos += 1;
                n
            }
            Some(IfTok::LParen) => {
                self.pos += 1;
                let v = self.parse_ternary();
                let _ = self.eat(&IfTok::RParen);
                v
            }
            _ => 0,
        }
    }
}
