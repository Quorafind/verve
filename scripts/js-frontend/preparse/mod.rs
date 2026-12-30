//! 直编器的函数体持有策略。预解析组只保存源码范围和坐标索引。
//! Oxc 的分配区、节点号和语义表都不能跨过该次编译。
use super::*;

#[cfg(feature = "oxc-index")]
mod index;

#[cfg(feature = "oxc-preparse")]
use boa_parser::{PREPARSE_METRICS, PREPARSE_ON};

fn count_range(index: usize) {
    #[cfg(feature = "oxc-ranges")]
    {
        let mut counts = boa_parser::RANGE_METRICS.get();
        counts[index] += 1;
        boa_parser::RANGE_METRICS.set(counts);
    }
    #[cfg(not(feature = "oxc-ranges"))]
    let _ = index;
}

#[cfg(feature = "oxc-preparse")]
fn update(f: impl FnOnce(&mut [u64; 6])) {
    let mut values = PREPARSE_METRICS.get();
    f(&mut values);
    PREPARSE_METRICS.set(values);
}

pub(super) fn unit_created() {
    #[cfg(feature = "oxc-preparse")]
    update(|m| m[5] += 1);
}

#[cfg(feature = "oxc-preparse")]
impl Drop for Unit {
    fn drop(&mut self) {
        update(|m| m[5] -= 1);
    }
}

#[derive(Default)]
pub(super) struct Frame {
    enabled: bool,
    ranges: bool,
    checked: bool,
    // 重建方法时合成一个无副作用的属性名，源码回显仍用原始方法的完整范围。
    original_method: Option<(u32, LinearSpan)>,
    // 重解时在局部源码中标记当前函数的左大括号，防止根函数再次被跳过。
    root: Option<u32>,
    byte_offset: i64,
    pub(super) in_with: bool,
    summaries: Vec<OS>,
    #[cfg(feature = "oxc-index")]
    index: Option<Rc<index::Index>>,
    #[cfg(feature = "oxc-index")]
    fragment: OS,
}

fn block(kind: AstKind<'_>) -> Option<OS> {
    match kind {
        AstKind::Function(f) => Some(f.body.as_ref()?.span),
        AstKind::ArrowFunctionExpression(f) => Some(f.body.as_function_body()?.span),
        _ => None,
    }
}

impl Frame {
    pub(super) fn top(lazy: bool) -> Self {
        #[cfg(feature = "oxc-preparse")]
        let enabled = lazy && PREPARSE_ON.get();
        #[cfg(feature = "oxc-ranges")]
        let ranges = lazy && boa_parser::RANGES_ON.get();
        #[cfg(not(feature = "oxc-ranges"))]
        let ranges = false;
        #[cfg(not(feature = "oxc-preparse"))]
        let enabled = {
            let _ = lazy;
            false
        };
        Self {
            enabled,
            ranges,
            ..Self::default()
        }
    }

    pub(super) fn ranges(&self) -> bool {
        self.ranges
    }

    pub(super) fn checked_fragment(&self) -> bool {
        self.checked
    }

    pub(super) fn method_range(&self, local: OS) -> Option<LinearSpan> {
        self.original_method
            .filter(|(start, _)| *start == local.start)
            .map(|(_, span)| span)
    }

    pub(super) fn is_top_level(&self) -> bool {
        self.root.is_none()
    }

    pub(super) fn absolute(&self, byte: u32) -> u32 {
        u32::try_from(i64::from(byte) + self.byte_offset).expect("源码映射超出原始范围")
    }

    pub(super) fn parse<'a>(
        &mut self,
        input: &'a Input,
        ty: SourceType,
    ) -> oxc_parser::ParserReturn<'a> {
        let parser = oxc_parser::Parser::new(&input.arena, &input.source, ty);
        #[cfg(feature = "oxc-index")]
        if self.checked
            && self.ranges
            && let Some(index) = &self.index
        {
            return index.replay(parser, self.byte_offset, self.fragment);
        }
        #[cfg(feature = "oxc-preparse")]
        if self.enabled {
            let (parsed, spans) = parser.parse_preparsed(self.root);
            debug_assert!(spans.windows(2).all(|p| p[0].end <= p[1].start));
            update(|m| {
                m[0] += spans.len() as u64;
                m[1] += spans
                    .iter()
                    .map(|s| u64::from(s.end - s.start - 2))
                    .sum::<u64>();
            });
            self.summaries = spans;
            return parsed;
        }
        parser.parse()
    }

    pub(super) fn is_summary(&self, kind: AstKind<'_>) -> bool {
        self.enabled
            && block(kind).is_some_and(|span| {
                #[cfg(feature = "oxc-index")]
                if self.checked
                    && let Some(index) = &self.index
                {
                    return index.was_summary(self.absolute(span.start));
                }
                self.summaries
                    .binary_search_by_key(&span.start, |s| s.start)
                    .is_ok_and(|i| self.summaries[i].end == span.end)
            })
    }

    pub(super) fn defer(&self, cx: &Cx<'_, '_>, node: NodeId) -> bool {
        let nodes = cx.semantic.nodes();
        let kind = nodes.kind(node);
        if self.is_summary(kind) {
            return true;
        }
        if !self.ranges {
            return !self.enabled;
        }
        !direct_call(cx.semantic, node)
    }

    #[cfg(not(feature = "oxc-index"))]
    pub(super) fn captured(&self, _: u32) -> bool {
        false
    }

    #[cfg(not(feature = "oxc-index"))]
    pub(super) fn implicit(&self, _: &Cx<'_, '_>, _: ScopeId, _: bool) -> bool {
        false
    }
}

// 直接调用的函数表达式就地编译。区间索引须与生成字节码时使用完全相同的判据。
fn direct_call(semantic: &Semantic<'_>, node: NodeId) -> bool {
    let nodes = semantic.nodes();
    let parent = nodes
        .ancestor_kinds(node)
        .find(|p| !matches!(p, AstKind::ParenthesizedExpression(_)));
    matches!(parent, Some(AstKind::CallExpression(call))
        if call.callee.without_parentheses().span() == nodes.kind(node).span())
}

#[derive(Clone, Copy)]
enum Form {
    Declaration,
    AnonymousDefault,
    Expression,
    Arrow,
    Method { async_: bool, generator: bool },
}

#[derive(Clone)]
pub(super) struct Fragment {
    coords: Rc<positions::Coordinates>,
    #[cfg(feature = "oxc-index")]
    index: Option<Rc<index::Index>>,
    source_type: SourceType,
    identifier: u32,
    bytes: OS,
    display_start: u32,
    open: u32,
    form: Form,
    in_with: bool,
    scan: bool,
    ranges: bool,
    checked: bool,
}

#[derive(Clone)]
pub(super) enum Body {
    Retained(Rc<Unit>, NodeId),
    Detached(Fragment),
}

impl Body {
    pub(super) fn capture(cx: &Cx<'_, '_>, node: NodeId, display: OS, method: bool) -> Self {
        let frame = &cx.unit.frame;
        if !frame.enabled && !frame.ranges {
            return Self::Retained(Rc::clone(cx.unit), node);
        }
        let nodes = cx.semantic.nodes();
        let kind = nodes.kind(node);
        let span = kind.span();
        let checked = frame.ranges && !frame.is_summary(kind);
        if checked {
            count_range(0);
        }
        let form = match kind {
            AstKind::Function(f) if method => Form::Method {
                async_: f.r#async,
                generator: f.generator,
            },
            AstKind::Function(f) if f.is_declaration() && f.id.is_none() => Form::AnonymousDefault,
            AstKind::Function(f) if f.is_declaration() => Form::Declaration,
            AstKind::ArrowFunctionExpression(_) if checked => Form::Arrow,
            _ => Form::Expression,
        };
        Self::Detached(Fragment {
            coords: Rc::clone(&cx.unit.coords),
            #[cfg(feature = "oxc-index")]
            index: if checked { frame.index.clone() } else { None },
            source_type: cx.program.source_type,
            identifier: cx.identifier,
            bytes: OS::new(frame.absolute(span.start), frame.absolute(span.end)),
            display_start: frame.absolute(display.start),
            // 表达式箭头没有左大括号。选取末尾位置，嵌套函数的预解析仍然生效。
            open: block(kind).map_or(span.end, |b| b.start) - span.start,
            form,
            scan: frame.enabled,
            ranges: frame.ranges,
            checked,
            in_with: frame.in_with
                || nodes
                    .ancestor_kinds(node)
                    .any(|k| matches!(k, AstKind::WithStatement(_))),
        })
    }

    pub(super) fn materialize(
        self,
        source: &SourceText,
        strict: bool,
        lazy_nested: bool,
    ) -> Result<(Rc<Unit>, NodeId), &'static str> {
        match self {
            Self::Retained(unit, node) => Ok((unit, node)),
            Self::Detached(fragment) => fragment.parse(source, strict, lazy_nested),
        }
    }
}

impl Fragment {
    fn parse(
        self,
        source: &SourceText,
        strict: bool,
        lazy_nested: bool,
    ) -> Result<(Rc<Unit>, NodeId), &'static str> {
        #[cfg(feature = "oxc-preparse")]
        let start = Instant::now();
        let span = LinearSpan::new(
            self.coords.linear(self.bytes.start),
            self.coords.linear(self.bytes.end),
        );
        let input = SpannedSourceText::new(source.clone(), Some(span));
        // 在原脚本的严格上下文下重建函数。声明不能包成命名表达式，否则会多出名字环境。
        let directive = if strict && !self.source_type.is_module() {
            "\"use strict\";\n"
        } else {
            ""
        };
        let (prefix, suffix) = match self.form {
            Form::Declaration => ("", ""),
            Form::AnonymousDefault => ("export default ", ""),
            Form::Expression => ("(", "\n)"),
            // 恢复箭头的 new.target 语法上下文。只编译精确匹配原范围的节点。
            Form::Arrow => ("(function(){return (", "\n)})"),
            // 原始范围始于形参左括号。计算属性名和类定义不能重复求值。
            Form::Method { async_, generator } => (
                match (async_, generator) {
                    (false, false) => "({m",
                    (false, true) => "({*m",
                    (true, false) => "({async m",
                    (true, true) => "({async *m",
                },
                "\n})",
            ),
        };
        let offset = (directive.len() + prefix.len()) as u32;
        let wrap = |text: &str| {
            let mut out = String::with_capacity(offset as usize + text.len() + suffix.len());
            out.push_str(directive);
            out.push_str(prefix);
            out.push_str(text);
            out.push_str(suffix);
            out.into_boxed_str()
        };
        let wrapped = match input.with_utf8_slice(wrap) {
            Some(s) => s,
            None => {
                let units = input.to_code_points().ok_or("缺少延迟函数源码")?;
                wrap(&String::from_utf16(units).map_err(|_| "延迟函数源码边界无效")?)
            }
        };
        let size = self.bytes.end - self.bytes.start;
        if wrapped.len() != offset as usize + size as usize + suffix.len() {
            return Err("重解函数的源码长度不符");
        }
        let frame = Frame {
            enabled: lazy_nested && self.scan,
            ranges: lazy_nested && self.ranges,
            checked: self.checked,
            original_method: matches!(self.form, Form::Method { .. }).then(|| {
                (
                    offset,
                    LinearSpan::new(self.coords.linear(self.display_start), span.end()),
                )
            }),
            root: Some(offset + self.open),
            byte_offset: i64::from(self.bytes.start) - i64::from(offset),
            in_with: self.in_with,
            summaries: Vec::new(),
            #[cfg(feature = "oxc-index")]
            index: self.index,
            #[cfg(feature = "oxc-index")]
            fragment: OS::new(offset, offset + size),
        };
        let unit = Unit::parse(
            wrapped,
            self.source_type,
            self.identifier,
            frame,
            Some(self.coords),
        )
        .map_err(|_| "Oxc 未能重解析已预检的函数体")?;
        let node = unit
            .with(|cx| {
                cx.semantic.nodes().iter().find_map(|node| {
                    let kind = node.kind();
                    (matches!(
                        kind,
                        AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
                    ) && kind.span() == OS::new(offset, offset + size)
                        && !cx.unit.frame.is_summary(kind))
                    .then(|| node.id())
                })
            })
            .ok_or("重解未能定位原始函数")?;
        #[cfg(feature = "oxc-preparse")]
        update(|m| {
            m[2] += 1;
            m[3] += u64::from(size);
            m[4] += start.elapsed().as_nanos() as u64;
        });
        if self.checked {
            count_range(1);
        }
        Ok((unit, node))
    }
}
