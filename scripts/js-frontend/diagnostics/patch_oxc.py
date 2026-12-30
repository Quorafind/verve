"""只向实验副本中的 oxc_parser 0.146.0 添加显式的预解析入口。"""
from pathlib import Path

from prepare_bridge import change


def patch(oxc: Path, here: Path) -> None:
    src = oxc / "src"
    lib = src / "lib.rs"
    hook = (here / "preparse/oxc.rs").resolve().as_posix()
    change(oxc / "Cargo.toml", "[dependencies.bitflags]", """[dependencies]
boa_parser = "=0.22.0"
boa_interner = "=0.22.0"
boa_ast = "=0.22.0"

[dependencies.bitflags]""")
    change(lib, "pub mod config;", f'pub mod config;\n#[path = r"{hook}"]\npub mod verve;')
    change(lib, "    state: ParserState<'a>,", """    state: ParserState<'a>,
    verve: Option<Box<verve::Scan>>,""")
    change(lib, "            state: ParserState::new(),", """            state: ParserState::new(),
            verve: None,""")
    change(lib, "    // Non-generic parse helpers, one per known `ParserConfig`.", """
    impl<'a> Parser<'a> {
        /// 仅供直编器按需解析使用，命中的函数体只包含作用域摘要。
        pub fn parse_preparsed(self, skip_body: Option<u32>) -> (ParserReturn<'a>, Vec<Span>) {
            if self.source_type.is_typescript() || self.source_type.is_jsx()
                || self.source_type.is_unambiguous()
            {
                return (self.parse(), Vec::new());
            }
            let mut parser = ParserImpl::<NoTokensParserConfig>::new(
                self.allocator, self.source_text, self.source_type, self.options,
                self.config, UniquePromise::new(),
            );
            parser.verve = Some(Box::new(verve::Scan::new(skip_body)));
            let mut hits = Vec::new();
            let parsed = parser.parse_recorded(&mut hits);
            (parsed, hits)
        }
    }

    // Non-generic parse helpers, one per known `ParserConfig`.""")
    change(lib, "    pub fn parse(mut self) -> ParserReturn<'a> {", """    pub fn parse(self) -> ParserReturn<'a> {
        self.parse_recorded(&mut Vec::new())
    }

    fn parse_recorded(mut self, hits: &mut Vec<Span>) -> ParserReturn<'a> {""")
    change(lib, "        program.comments = self.lexer.trivia_builder.comments;", """        program.comments = self.lexer.trivia_builder.comments;
        if let Some(scan) = self.verve {
            *hits = scan.hits;
        }""")
    # 向前试探的函数若没有被采用，摘要也应随解析器游标一起回滚。
    change(src / "cursor.rs", "        self.lexer.rewind(lexer);", """        if let Some(scan) = &mut self.verve {
            while scan.hits.last().is_some_and(|span| span.end > cur_token.start()) {
                scan.hits.pop();
            }
        }
        self.lexer.rewind(lexer);""")
    change(src / "lexer/mod.rs", "    /// Read next token in file.", """    pub(crate) fn verve_seek_close(&mut self, from_end: usize) {
        self.source.advance_to_end();
        self.source.back(from_end);
    }

    /// Read next token in file.""")
    change(src / "js/function.rs", "            Some(self.parse_function_body())", """            let summary = if self.verve.is_some()
                && !r#async && generator.is_none()
                && matches!(func_kind, FunctionKind::Expression | FunctionKind::Declaration | FunctionKind::DefaultExport)
            {
                self.verve_body(start, &params)
            } else {
                None
            };
            Some(summary.unwrap_or_else(|| self.parse_function_body()))""")
    change(src / "js/arrow.rs", "            ArrowFunctionBody::FunctionBody(self.parse_function_body())", """            let summary = if self.verve.is_some() && !r#async {
                self.verve_body(start, &params)
            } else {
                None
            };
            ArrowFunctionBody::FunctionBody(summary.unwrap_or_else(|| self.parse_function_body()))""")
