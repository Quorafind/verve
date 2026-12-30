//! 在首次收集作用域信息时拦截直编后端无法处理的语法，避免延迟到执行时才失败。

use crate::{JsNativeError, JsResult};
use boa_parser::lexer::regex::RegExpFlags;
use oxc_ast::{AstKind, ast as o};
use oxc_span::GetSpan;

#[inline]
pub(super) fn check_node(kind: AstKind<'_>) -> JsResult<()> {
    use o::VariableDeclarationKind::{AwaitUsing, Using};

    let reason = match kind {
        AstKind::VariableDeclaration(decl) if matches!(decl.kind, Using | AwaitUsing) => {
            "Explicit resource management is not supported"
        }
        AstKind::Decorator(_) => "Decorators are not supported",
        AstKind::AccessorProperty(_) => "Class auto-accessors are not supported",
        AstKind::ImportDeclaration(import) if import.phase.is_some() => {
            "Phased static imports are not supported"
        }
        AstKind::WithClause(clause) if clause.keyword != o::WithClauseKeyword::With => {
            "Import attributes must use 'with'"
        }
        AstKind::RegExpLiteral(literal) => return check_regexp(literal),
        _ => return Ok(()),
    };
    Err(JsNativeError::syntax()
        .with_message(format!("{reason} at byte {}", kind.span().start))
        .into())
}

// Oxc 默认只扫描字面量边界。使用和虚拟机相同的正则解析器，未调用的函数也要报告早期错误。
fn check_regexp(literal: &o::RegExpLiteral<'_>) -> JsResult<()> {
    let invalid = |reason: String| {
        JsNativeError::syntax().with_message(format!(
            "Invalid regular expression at byte {}: {reason}",
            literal.span.start
        ))
    };
    let flags = literal.regex.flags.to_inline_string();
    let flags = flags.as_str().parse::<RegExpFlags>().map_err(invalid)?;
    let pattern = literal.regex.pattern.text.as_str();
    regress::backends::try_parse(pattern.chars().map(u32::from), flags.into())
        .map_err(|error| invalid(error.to_string()))?;
    Ok(())
}
