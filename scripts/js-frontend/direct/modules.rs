use super::*;
use crate::module::{
    ModuleRequest,
    source::{CompiledModule, ModuleCode},
};
use boa_ast::declaration::{
    ImportAttribute, ImportEntry, ImportName, IndirectExportEntry, LocalExportEntry,
    ReExportImportName,
};
use o::Statement as S;
use std::path::PathBuf;

pub(super) fn compile_module(
    cx: &Cx<'_, '_>,
    source: SourceText,
    path: Option<PathBuf>,
    root: Scope,
    lazy: bool,
    context: &mut Context,
) -> JsResult<(ModuleCode, CompiledModule)> {
    // 顶层 await 会改变入口的持久寄存器布局，须在创建编译器前判定。
    let has_tla = cx.semantic.nodes().iter().any(|node| {
        let awaits = match node.kind() {
            AstKind::AwaitExpression(_) => true,
            AstKind::ForOfStatement(stmt) => stmt.r#await,
            _ => false,
        };
        awaits
            && !cx
                .scoping()
                .scope_ancestors(node.scope_id())
                .any(|scope| cx.scoping().scope_flags(scope).is_function())
    });
    let (interner, heap) = context.interner_and_heap_mut();
    let mut compiler = ByteCompiler::new(
        js_string!("<main>"),
        true,
        false,
        root.clone(),
        root,
        has_tla,
        false,
        interner,
        heap,
        false,
        SpannedSourceText::new_source_only(source),
        path.clone().into(),
    );
    let scope = compiler.ox_root_scope(cx, true);
    compiler.variable_scope = scope.clone();
    compiler.lexical_scope = scope.clone();
    compiler.lazy_functions = lazy;
    compiler.async_handler = has_tla.then(|| compiler.push_handler());
    let mut code = ModuleCode {
        has_tla,
        path,
        requested_modules: Default::default(),
        import_entries: Vec::new(),
        local_export_entries: Vec::new(),
        indirect_export_entries: Vec::new(),
        star_export_entries: Vec::new(),
    };
    compiler.ox_module_requests(cx, &mut code);
    compiler.ox_init_vars(cx, cx.scoping().root_scope_id());
    let mut functions = vec![];
    // 链接器在执行模块体前从常量池实例化这些函数，支持循环导入。
    for stmt in &cx.program.body {
        let f = match stmt {
            S::FunctionDeclaration(f) => f,
            S::ExportDeclaration(e) => match &e.declaration {
                o::Declaration::FunctionDeclaration(f) => f,
                _ => continue,
            },
            S::ExportDefaultDeclaration(e) => match &e.declaration {
                o::ExportDefaultDeclarationKind::FunctionDeclaration(f) => f,
                _ => continue,
            },
            _ => continue,
        };
        let binding = f.id.as_ref().map_or("*default*", |id| id.name.as_str());
        let locator = scope
            .get_binding(&compiler.ox_name(binding))
            .unwrap_or_else(|| cx.fail(f.span, "模块函数没有可供链接器使用的绑定"));
        let inferred = f.id.is_none().then_some(Sym::DEFAULT);
        functions.push((compiler.ox_function(cx, f, inferred, false), locator));
    }
    for directive in &cx.program.directives {
        let string = &directive.expression;
        let value = compiler.ox_string(string.value.as_str(), string.lone_surrogates);
        let dst = compiler.register_allocator.alloc();
        compiler.emit_store_literal(Literal::String(value), &dst);
        compiler.register_allocator.dealloc(dst);
    }
    for stmt in &cx.program.body {
        match stmt {
            S::ImportDeclaration(_)
            | S::FunctionDeclaration(_)
            | S::ExportNamedDeclaration(_)
            | S::ExportAllDeclaration(_)
            | S::ExportFromDeclaration(_) => {}
            S::ExportDeclaration(e) => compiler.ox_export_decl(cx, &e.declaration, &mut code),
            S::ExportDefaultDeclaration(e) => {
                compiler.ox_export_default(cx, &e.declaration, &mut code)
            }
            _ => compiler.ox_stmt(cx, stmt, false, false),
        }
    }
    let codeblock = HeapBox::new_in(compiler.finish(), &mut context.heap);
    Ok((
        code,
        CompiledModule {
            scope,
            codeblock,
            functions,
            eager: !lazy,
        },
    ))
}

impl ByteCompiler<'_> {
    fn ox_module_string(&mut self, literal: &o::StringLiteral<'_>) -> Sym {
        if !literal.lone_surrogates {
            return self.ox_sym(literal.value.as_str());
        }
        let value = self.ox_string(literal.value.as_str(), true);
        self.interner.get_or_intern(value.to_vec().as_slice())
    }

    fn ox_module_name(&mut self, name: &o::ModuleExportName<'_>) -> Sym {
        match name {
            o::ModuleExportName::IdentifierName(id) => self.ox_sym(id.name.as_str()),
            o::ModuleExportName::IdentifierReference(id) => self.ox_sym(id.name.as_str()),
            o::ModuleExportName::StringLiteral(lit) => self.ox_module_string(lit),
        }
    }

    fn ox_module_request(
        &mut self,
        cx: &Cx<'_, '_>,
        code: &mut ModuleCode,
        source: &o::StringLiteral<'_>,
        clause: Option<&o::WithClause<'_>>,
    ) -> (Sym, Box<[ImportAttribute]>) {
        let specifier = self.ox_module_string(source);
        let mut attributes = Vec::new();
        if let Some(clause) = clause {
            if clause.keyword != o::WithClauseKeyword::With {
                cx.fail(clause.span, "模块链接器仅支持 with 导入属性");
            }
            for attr in &clause.with_entries {
                let key = match &attr.key {
                    o::ImportAttributeKey::Identifier(id) => self.ox_sym(id.name.as_str()),
                    o::ImportAttributeKey::StringLiteral(lit) => self.ox_module_string(lit),
                };
                attributes.push(ImportAttribute::new(
                    key,
                    self.ox_module_string(&attr.value),
                ));
            }
        }
        code.requested_modules.insert(ModuleRequest::from_ast(
            specifier.to_js_string(self.interner()),
            &attributes,
            self.interner(),
        ));
        (specifier, attributes.into())
    }

    fn ox_module_import(
        &mut self,
        cx: &Cx<'_, '_>,
        code: &mut ModuleCode,
        import: &o::ImportDeclaration<'_>,
    ) {
        use o::ImportDeclarationSpecifier as Spec;
        if import.phase.is_some() || import.import_kind != o::ImportOrExportKind::Value {
            cx.fail(import.span, "模块链接器不支持分阶段或类型导入");
        }
        let (request, attrs) =
            self.ox_module_request(cx, code, &import.source, import.with_clause.as_deref());
        for spec in import.specifiers.iter().flatten() {
            let (local, name) = match spec {
                Spec::ImportDefaultSpecifier(s) => (&s.local, ImportName::Name(Sym::DEFAULT)),
                Spec::ImportNamespaceSpecifier(s) => (&s.local, ImportName::Namespace),
                Spec::ImportSpecifier(s) => {
                    if s.import_kind != o::ImportOrExportKind::Value {
                        cx.fail(s.span, "不支持类型导入");
                    }
                    (&s.local, ImportName::Name(self.ox_module_name(&s.imported)))
                }
            };
            // ImportEntry 的本地标识仅携带链接器需要的名称和位置。
            let binding = Identifier::new(self.ox_sym(local.name.as_str()), cx.span(local.span));
            code.import_entries
                .push(ImportEntry::new(request, name, binding, attrs.clone()));
        }
    }

    fn ox_module_requests(&mut self, cx: &Cx<'_, '_>, code: &mut ModuleCode) {
        // 请求按源码顺序去重，副作用导入和空的 export {} from 也必须加载。
        for stmt in &cx.program.body {
            match stmt {
                S::ImportDeclaration(import) => self.ox_module_import(cx, code, import),
                S::ExportFromDeclaration(e) => {
                    if e.export_kind != o::ImportOrExportKind::Value {
                        cx.fail(e.span, "不支持类型转发");
                    }
                    let (request, attrs) =
                        self.ox_module_request(cx, code, &e.source, e.with_clause.as_deref());
                    for spec in &e.specifiers {
                        if spec.export_kind != o::ImportOrExportKind::Value {
                            cx.fail(spec.span, "不支持类型转发");
                        }
                        code.indirect_export_entries.push(IndirectExportEntry::new(
                            request,
                            ReExportImportName::Name(self.ox_module_name(&spec.local)),
                            self.ox_module_name(&spec.exported),
                            attrs.clone(),
                        ));
                    }
                }
                S::ExportAllDeclaration(e) => {
                    if e.export_kind != o::ImportOrExportKind::Value {
                        cx.fail(e.span, "不支持类型转发");
                    }
                    let (request, attrs) =
                        self.ox_module_request(cx, code, &e.source, e.with_clause.as_deref());
                    if let Some(alias) = &e.exported {
                        code.indirect_export_entries.push(IndirectExportEntry::new(
                            request,
                            ReExportImportName::Star,
                            self.ox_module_name(alias),
                            attrs,
                        ));
                    } else {
                        code.star_export_entries.push(ModuleRequest::from_ast(
                            request.to_js_string(self.interner()),
                            &attrs,
                            self.interner(),
                        ));
                    }
                }
                _ => {}
            }
        }
        // 导出可在导入之前出现。所有绑定收齐后再判断是否转发，保留活绑定和命名空间身份。
        let imports: FxHashMap<_, _> = code
            .import_entries
            .iter()
            .map(|entry| (entry.local_name().sym(), entry))
            .collect();
        for stmt in &cx.program.body {
            let S::ExportNamedDeclaration(e) = stmt else {
                continue;
            };
            if e.export_kind != o::ImportOrExportKind::Value {
                cx.fail(e.span, "不支持类型导出");
            }
            for spec in &e.specifiers {
                if spec.export_kind != o::ImportOrExportKind::Value {
                    cx.fail(spec.span, "不支持类型导出");
                }
                let local = self.ox_module_name(&spec.local);
                let alias = self.ox_module_name(&spec.exported);
                if let Some(entry) = imports.get(&local) {
                    let name = match entry.import_name() {
                        ImportName::Name(sym) => ReExportImportName::Name(sym),
                        ImportName::Namespace => ReExportImportName::Star,
                    };
                    code.indirect_export_entries.push(IndirectExportEntry::new(
                        entry.module_request(),
                        name,
                        alias,
                        entry.attributes().into(),
                    ));
                } else {
                    code.local_export_entries
                        .push(LocalExportEntry::new(local, alias));
                }
            }
        }
    }

    fn ox_export_decl(
        &mut self,
        cx: &Cx<'_, '_>,
        decl: &o::Declaration<'_>,
        code: &mut ModuleCode,
    ) {
        let sym = match decl {
            o::Declaration::VariableDeclaration(v) => {
                for declarator in &v.declarations {
                    for id in declarator.id.get_binding_identifiers() {
                        let name = self.ox_sym(id.name.as_str());
                        code.local_export_entries
                            .push(LocalExportEntry::new(name, name));
                    }
                }
                self.ox_variables(cx, v);
                return;
            }
            o::Declaration::FunctionDeclaration(f) => {
                let Some(id) = &f.id else {
                    cx.fail(f.span, "导出函数缺少名称")
                };
                self.ox_sym(id.name.as_str())
            }
            o::Declaration::ClassDeclaration(c) => {
                let Some(id) = &c.id else {
                    cx.fail(c.span, "导出类缺少名称")
                };
                self.ox_module_class(cx, c);
                self.ox_sym(id.name.as_str())
            }
            _ => cx.fail(decl.span(), "不支持此导出声明"),
        };
        code.local_export_entries
            .push(LocalExportEntry::new(sym, sym));
    }

    fn ox_module_class(&mut self, cx: &Cx<'_, '_>, class: &o::Class<'_>) {
        let dst = self.register_allocator.alloc();
        self.ox_class(cx, class, class.id.is_none().then_some(Sym::DEFAULT), &dst);
        let binding = class.id.as_ref().map_or("*default*", |id| id.name.as_str());
        self.ox_bind(BindingOpcode::InitLexical, binding, &dst);
        self.register_allocator.dealloc(dst);
    }

    fn ox_export_default(
        &mut self,
        cx: &Cx<'_, '_>,
        decl: &o::ExportDefaultDeclarationKind<'_>,
        code: &mut ModuleCode,
    ) {
        use o::ExportDefaultDeclarationKind as DefaultKind;
        // 具名声明导出活绑定。匿名声明和表达式只使用内部 *default* 槽。
        let local = match decl {
            DefaultKind::FunctionDeclaration(f) => {
                f.id.as_ref()
                    .map_or(Sym::DEFAULT_EXPORT, |id| self.ox_sym(id.name.as_str()))
            }
            DefaultKind::ClassDeclaration(c) => {
                self.ox_module_class(cx, c);
                c.id.as_ref()
                    .map_or(Sym::DEFAULT_EXPORT, |id| self.ox_sym(id.name.as_str()))
            }
            _ => {
                let Some(expr) = decl.as_expression() else {
                    cx.fail(decl.span(), "不支持此默认导出")
                };
                let dst = self.register_allocator.alloc();
                self.ox_named(cx, expr, Some(Sym::DEFAULT), &dst);
                self.ox_bind(BindingOpcode::InitLexical, "*default*", &dst);
                self.register_allocator.dealloc(dst);
                Sym::DEFAULT_EXPORT
            }
        };
        code.local_export_entries
            .push(LocalExportEntry::new(local, Sym::DEFAULT));
    }
}
