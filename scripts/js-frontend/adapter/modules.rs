use super::*;
use b::ModuleItem;
use b::declaration::{
    ExportDeclaration as Export, ExportSpecifier, ImportAttribute, ImportDeclaration, ImportKind,
    ImportSpecifier, ReExportKind,
};

impl Lower<'_> {
    pub(super) fn module_items(&mut self, program: &o::Program<'_>) -> L<b::ModuleItemList> {
        use o::Statement as S;

        // 模块始终严格。Oxc 把开头的指令与普通语句分开，Boa 模块中须还原其顺序。
        self.strict = true;
        let mut items = Vec::with_capacity(program.directives.len() + program.body.len());
        for directive in &program.directives {
            let string = &directive.expression;
            let value = b::expression::literal::Literal::with_linear_span(
                self.string(string)?,
                self.span(string.span),
                self.range(string.span),
            );
            items.push(ModuleItem::StatementListItem(
                b::Statement::Expression(value.into()).into(),
            ));
        }
        for stmt in &program.body {
            let export = match stmt {
                S::ImportDeclaration(import) => {
                    items.push(ModuleItem::ImportDeclaration(self.module_import(import)?));
                    continue;
                }
                S::ExportDeclaration(e) => self.export_decl(&e.declaration)?,
                S::ExportDefaultDeclaration(e) => self.export_default(&e.declaration)?,
                S::ExportNamedDeclaration(e) if e.export_kind == o::ImportOrExportKind::Value => {
                    Export::List(self.export_names(&e.specifiers)?)
                }
                S::ExportFromDeclaration(e) if e.export_kind == o::ImportOrExportKind::Value => {
                    Export::ReExport {
                        kind: ReExportKind::Named {
                            names: self.export_names(&e.specifiers)?,
                        },
                        specifier: self.string(&e.source)?.into(),
                        attributes: self.module_attributes(e.with_clause.as_deref())?,
                    }
                }
                S::ExportAllDeclaration(e) if e.export_kind == o::ImportOrExportKind::Value => {
                    let name = e
                        .exported
                        .as_ref()
                        .map(|alias| self.module_name(alias))
                        .transpose()?;
                    Export::ReExport {
                        kind: ReExportKind::Namespaced { name },
                        specifier: self.string(&e.source)?.into(),
                        attributes: self.module_attributes(e.with_clause.as_deref())?,
                    }
                }
                S::ExportNamedDeclaration(_)
                | S::ExportFromDeclaration(_)
                | S::ExportAllDeclaration(_) => {
                    return Err(self.error(stmt.span(), "不支持类型导出"));
                }
                _ => {
                    items.push(ModuleItem::StatementListItem(self.item(stmt)?));
                    continue;
                }
            };
            items.push(ModuleItem::ExportDeclaration(Box::new(export)));
        }
        Ok(items.into())
    }

    fn module_name(&mut self, name: &o::ModuleExportName<'_>) -> L<Sym> {
        match name {
            o::ModuleExportName::IdentifierName(id) => Ok(self.sym(id.name.as_str())),
            o::ModuleExportName::IdentifierReference(id) => Ok(self.sym(id.name.as_str())),
            o::ModuleExportName::StringLiteral(string) => self.string(string),
        }
    }

    fn module_attributes(
        &mut self,
        clause: Option<&o::WithClause<'_>>,
    ) -> L<Box<[ImportAttribute]>> {
        let Some(clause) = clause else {
            return Ok(Box::default());
        };
        if clause.keyword != o::WithClauseKeyword::With {
            return Err(self.error(clause.span, "Boa 只接受 with 导入属性"));
        }
        let mut attributes = Vec::with_capacity(clause.with_entries.len());
        for attr in &clause.with_entries {
            let key = match &attr.key {
                o::ImportAttributeKey::Identifier(id) => self.sym(id.name.as_str()),
                o::ImportAttributeKey::StringLiteral(string) => self.string(string)?,
            };
            attributes.push(ImportAttribute::new(key, self.string(&attr.value)?));
        }
        Ok(attributes.into())
    }

    fn module_import(&mut self, import: &o::ImportDeclaration<'_>) -> L<ImportDeclaration> {
        use o::ImportDeclarationSpecifier as Spec;
        if import.phase.is_some() || import.import_kind != o::ImportOrExportKind::Value {
            return Err(self.error(import.span, "不支持源阶段、延迟或类型导入"));
        }
        let mut default = None;
        let mut namespace = None;
        let mut names = Vec::new();
        for spec in import.specifiers.iter().flatten() {
            match spec {
                Spec::ImportDefaultSpecifier(s) => {
                    default = Some(self.id(s.local.name.as_str(), s.local.span));
                }
                Spec::ImportNamespaceSpecifier(s) => {
                    namespace = Some(self.id(s.local.name.as_str(), s.local.span));
                }
                Spec::ImportSpecifier(s) => {
                    if s.import_kind != o::ImportOrExportKind::Value {
                        return Err(self.error(s.span, "不支持类型导入"));
                    }
                    let exported = self.module_name(&s.imported)?;
                    let binding = self.id(s.local.name.as_str(), s.local.span);
                    names.push(ImportSpecifier::new(binding, exported));
                }
            }
        }
        let kind = match namespace {
            Some(binding) => ImportKind::Namespaced { binding },
            None if names.is_empty() => ImportKind::DefaultOrUnnamed,
            None => ImportKind::Named {
                names: names.into(),
            },
        };
        Ok(ImportDeclaration::new(
            default,
            kind,
            self.string(&import.source)?.into(),
            self.module_attributes(import.with_clause.as_deref())?,
        ))
    }

    fn export_names(&mut self, specs: &[o::ExportSpecifier<'_>]) -> L<Box<[ExportSpecifier]>> {
        let mut names = Vec::with_capacity(specs.len());
        for spec in specs {
            if spec.export_kind != o::ImportOrExportKind::Value {
                return Err(self.error(spec.span, "不支持类型导出"));
            }
            // Boa 先存对外别名，再存本地绑定名或转发模块中的原名。
            let local = self.module_name(&spec.local)?;
            let exported = self.module_name(&spec.exported)?;
            names.push(ExportSpecifier::new(
                exported,
                local,
                matches!(spec.local, o::ModuleExportName::StringLiteral(_)),
            ));
        }
        Ok(names.into())
    }

    fn export_decl(&mut self, decl: &o::Declaration<'_>) -> L<Export> {
        match decl {
            o::Declaration::VariableDeclaration(v) => match self.var_item(v)? {
                b::StatementListItem::Declaration(d) => Ok(Export::Declaration(*d)),
                b::StatementListItem::Statement(s) => match *s {
                    b::Statement::Var(var) => Ok(Export::VarStatement(var)),
                    _ => Err(self.error(v.span, "预期变量导出")),
                },
            },
            o::Declaration::FunctionDeclaration(f) => {
                Ok(Export::Declaration(self.function_decl(f, false)?))
            }
            o::Declaration::ClassDeclaration(c) => {
                Ok(Export::Declaration(self.class_decl(c, false)?))
            }
            _ => Err(self.error(decl.span(), "不支持此导出声明")),
        }
    }

    fn export_default(&mut self, decl: &o::ExportDefaultDeclarationKind<'_>) -> L<Export> {
        use b::Declaration as D;
        use o::ExportDefaultDeclarationKind as DefaultKind;
        // 只对直接导出的匿名声明启用 Boa 的 Sym::DEFAULT 绑定。
        let declaration = match decl {
            DefaultKind::FunctionDeclaration(f) => self.function_decl(f, true)?,
            DefaultKind::ClassDeclaration(c) => self.class_decl(c, true)?,
            _ => {
                let expr = decl
                    .as_expression()
                    .ok_or_else(|| self.error(decl.span(), "不支持此默认导出"))?;
                return Ok(Export::DefaultAssignmentExpression(self.expr(expr)?));
            }
        };
        Ok(match declaration {
            D::FunctionDeclaration(f) => Export::DefaultFunctionDeclaration(f),
            D::GeneratorDeclaration(f) => Export::DefaultGeneratorDeclaration(f),
            D::AsyncFunctionDeclaration(f) => Export::DefaultAsyncFunctionDeclaration(f),
            D::AsyncGeneratorDeclaration(f) => Export::DefaultAsyncGeneratorDeclaration(f),
            D::ClassDeclaration(c) => Export::DefaultClassDeclaration(c),
            D::Lexical(_) => return Err(self.error(decl.span(), "预期默认函数或类声明")),
        })
    }
}
