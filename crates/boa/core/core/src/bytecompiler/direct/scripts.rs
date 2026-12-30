use super::*;
use rustc_hash::FxHashSet;

pub(super) fn compile_script(
    cx: &Cx<'_, '_>,
    source: SourceText,
    path: Option<PathBuf>,
    root: Scope,
    lazy: bool,
    context: &mut Context,
) -> JsResult<HeapBox<CodeBlock>> {
    let scoping = cx.scoping();
    let strict =
        scoping.root_scope_flags().is_strict_mode() || cx.program.has_use_strict_directive();
    let (interner, heap) = context.interner_and_heap_mut();
    let mut compiler = ByteCompiler::new(
        js_string!("<main>"),
        strict,
        false,
        root.clone(),
        root.clone(),
        false,
        false,
        interner,
        heap,
        false,
        SpannedSourceText::new_source_only(source),
        path.into(),
    );
    compiler.lazy_functions = lazy;

    // 全局同名函数只有最后一个声明生效，实例化顺序仍按生效声明的源码位置。
    let mut names = FxHashSet::default();
    let mut functions = Vec::new();
    for stmt in cx.program.body.iter().rev() {
        let mut stmt = stmt;
        while let o::Statement::LabeledStatement(label) = stmt {
            stmt = &label.body;
        }
        if let o::Statement::FunctionDeclaration(function) = stmt {
            let Some(id) = &function.id else {
                cx.fail(function.span, "全局函数声明缺少名称");
            };
            let name = compiler.ox_sym(id.name.as_str());
            if names.insert(name) {
                functions.push((name, function.as_ref()));
            }
        }
    }

    // 根作用域已包含嵌套语句提升的 var 和解构绑定。先检查前序脚本留下的绑定，
    // 避免发现重名时已经向共享作用域写入了部分词法声明。
    let mut symbols: Vec<_> = scoping.iter_bindings_in(scoping.root_scope_id()).collect();
    symbols.sort_unstable_by_key(|&id| scoping.symbol_span(id).start);
    for &id in &symbols {
        let flags = scoping.symbol_flags(id);
        let name = scoping.symbol_name(id);
        let sym = compiler.ox_sym(name);
        let function = names.contains(&sym);
        let lexical = !function && (flags.is_block_scoped() || flags.is_class());
        let string = sym.to_js_string(compiler.interner());
        let duplicate = if lexical {
            root.has_binding(&string)
        } else {
            root.has_lex_binding(&string)
        };
        if duplicate {
            return Err(crate::JsNativeError::syntax()
                .with_message(format!("duplicate lexical declaration {name}"))
                .into());
        }
        if lexical {
            let index = compiler.get_or_insert_string(string);
            compiler.global_lexs.push(index);
        } else if !function {
            let index = compiler.get_or_insert_name(sym);
            compiler.global_vars.push(index);
        }
    }
    compiler.lexical_scope = compiler.ox_root_scope(cx, Some(&symbols));
    drop(symbols);
    compiler.variable_scope = compiler.lexical_scope.clone();
    compiler.global_fns.reserve(functions.len());
    for (name, function) in functions.into_iter().rev() {
        let function_index = compiler.ox_function(cx, function, None, false);
        let name_index = compiler.get_or_insert_name(name);
        compiler.global_fns.push(GlobalFunctionBinding {
            name_index,
            function_index,
        });
    }

    // Oxc 单独存放指令序言。后续语句完成值为空时保留最后一条指令的值。
    if let Some(directive) = cx.program.directives.last() {
        let literal = &directive.expression;
        let string = compiler.ox_string(literal.value.as_str(), literal.lone_surrogates);
        let value = compiler.register_allocator.alloc();
        compiler.emit_store_literal(Literal::String(string), &value);
        compiler.bytecode.emit_set_accumulator(value.variable());
        compiler.register_allocator.dealloc(value);
    }
    compiler.ox_list(cx, &cx.program.body, true, false);
    Ok(HeapBox::new_in(compiler.finish(), &mut context.heap))
}
