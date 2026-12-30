use crate::{
    bytecompiler::{Access, ByteCompiler, Literal, Register, ToJsString},
    vm::opcode::BindingOpcode,
};
use boa_ast::{
    pattern::{ArrayPatternElement, ObjectPatternElement, Pattern},
    property::PropertyName,
};
use thin_vec::ThinVec;

enum ObjectPatternKey {
    Literal(boa_interner::Sym),
    Computed(Register),
}

impl ByteCompiler<'_> {
    fn compile_object_pattern_key(&mut self, name: &PropertyName) -> ObjectPatternKey {
        match name {
            PropertyName::Literal(ident) => ObjectPatternKey::Literal(ident.sym()),
            PropertyName::Computed(expr) => {
                let key = self.register_allocator.alloc();
                self.compile_expr(expr, &key);
                ObjectPatternKey::Computed(key)
            }
        }
    }

    // 绑定、嵌套解构和属性赋值共用同一条读取路径。仅在需要复制剩余属性时
    // 保留排除键，计算属性须复用本次读取已转换的键，以免重复求值。
    fn emit_object_pattern_get(
        &mut self,
        dst: &Register,
        object: &Register,
        key: ObjectPatternKey,
        excluded: Option<&mut Vec<Register>>,
    ) {
        match key {
            ObjectPatternKey::Literal(name) => {
                self.emit_get_property_by_name(dst, None, object, name);
                if let Some(excluded) = excluded {
                    let reg = self.register_allocator.alloc();
                    let text = self.interner().resolve_expect(name).into_common(false);
                    self.emit_store_literal(Literal::String(text), &reg);
                    excluded.push(reg);
                }
            }
            ObjectPatternKey::Computed(reg) => {
                if let Some(excluded) = excluded {
                    self.emit_get_property_by_value_push(dst, &reg, object, object);
                    excluded.push(reg);
                } else {
                    self.emit_get_property_by_value(dst, &reg, object, object);
                    self.register_allocator.dealloc(reg);
                }
            }
        }
    }

    fn emit_object_pattern_rest(
        &mut self,
        dst: &Register,
        object: &Register,
        excluded: &mut Vec<Register>,
    ) {
        self.bytecode.emit_store_empty_object(dst.variable());
        let mut keys = ThinVec::with_capacity(excluded.len());
        for reg in excluded.iter() {
            keys.push(reg.variable());
        }
        self.bytecode
            .emit_copy_data_properties(dst.variable(), object.variable(), keys);
        while let Some(reg) = excluded.pop() {
            self.register_allocator.dealloc(reg);
        }
    }

    pub(crate) fn compile_declaration_pattern_impl(
        &mut self,
        pattern: &Pattern,
        def: BindingOpcode,
        object: &Register,
    ) {
        match pattern {
            Pattern::Object(pattern) => {
                self.bytecode
                    .emit_value_not_null_or_undefined(object.variable());

                let mut excluded_keys_registers = Vec::new();
                let has_rest = pattern.has_rest();

                for binding in pattern.bindings() {
                    use ObjectPatternElement::{
                        AssignmentPropertyAccess, AssignmentRestPropertyAccess, Pattern,
                        RestProperty, SingleName,
                    };

                    match binding {
                        //  SingleNameBinding : BindingIdentifier Initializer[opt]
                        SingleName {
                            ident,
                            name,
                            default_init,
                        } => {
                            let dst = self.register_allocator.alloc();
                            let key = self.compile_object_pattern_key(name);
                            self.emit_object_pattern_get(
                                &dst,
                                object,
                                key,
                                has_rest.then_some(&mut excluded_keys_registers),
                            );

                            if let Some(init) = default_init {
                                let skip = self.jump_if_not_undefined(&dst);
                                self.compile_expr(init, &dst);
                                self.patch_jump(skip);
                            }

                            self.emit_binding(def, ident.to_js_string(self.interner()), &dst);
                            self.register_allocator.dealloc(dst);
                        }
                        //  BindingRestProperty : ... BindingIdentifier
                        RestProperty { ident } => {
                            let value = self.register_allocator.alloc();
                            self.emit_object_pattern_rest(
                                &value,
                                object,
                                &mut excluded_keys_registers,
                            );
                            self.emit_binding(def, ident.to_js_string(self.interner()), &value);
                            self.register_allocator.dealloc(value);
                        }
                        AssignmentRestPropertyAccess { access } => {
                            let value = self.register_allocator.alloc();
                            // 目标引用若抛错，不能先触发剩余属性的 getter。
                            self.access_set(Access::Property { access }, |compiler| {
                                compiler.emit_object_pattern_rest(
                                    &value,
                                    object,
                                    &mut excluded_keys_registers,
                                );
                                &value
                            });
                            self.register_allocator.dealloc(value);
                        }
                        AssignmentPropertyAccess {
                            name,
                            access,
                            default_init,
                        } => {
                            let key = self.compile_object_pattern_key(name);
                            // 先转换计算键，再求赋值目标的引用，最后才从源对象读取。
                            if let ObjectPatternKey::Computed(reg) = &key {
                                self.bytecode
                                    .emit_to_property_key(reg.variable(), reg.variable());
                            }
                            let dst = self.register_allocator.alloc();
                            self.access_set(
                                Access::Property { access },
                                |compiler: &mut ByteCompiler<'_>| {
                                    compiler.emit_object_pattern_get(
                                        &dst,
                                        object,
                                        key,
                                        has_rest.then_some(&mut excluded_keys_registers),
                                    );

                                    if let Some(init) = default_init {
                                        let skip = compiler.jump_if_not_undefined(&dst);
                                        compiler.compile_expr(init, &dst);
                                        compiler.patch_jump(skip);
                                    }

                                    &dst
                                },
                            );
                            self.register_allocator.dealloc(dst);
                        }
                        Pattern {
                            name,
                            pattern,
                            default_init,
                        } => {
                            let dst = self.register_allocator.alloc();
                            let key = self.compile_object_pattern_key(name);
                            self.emit_object_pattern_get(
                                &dst,
                                object,
                                key,
                                has_rest.then_some(&mut excluded_keys_registers),
                            );

                            if let Some(init) = default_init {
                                let skip = self.jump_if_not_undefined(&dst);
                                self.compile_expr(init, &dst);
                                self.patch_jump(skip);
                            }
                            self.compile_declaration_pattern(pattern, def, &dst);
                            self.register_allocator.dealloc(dst);
                        }
                    }
                }

                while let Some(r) = excluded_keys_registers.pop() {
                    self.register_allocator.dealloc(r);
                }
            }
            Pattern::Array(pattern) => {
                self.bytecode
                    .emit_value_not_null_or_undefined(object.variable());
                self.bytecode.emit_get_iterator(object.variable());

                let handler_index = self.push_handler();
                for element in pattern.bindings() {
                    self.compile_array_pattern_element(element, def);
                }

                let no_exception_thrown = self.jump();
                self.patch_handler(handler_index);

                let has_exception = self.register_allocator.alloc();
                let exception = self.register_allocator.alloc();
                self.bytecode
                    .emit_maybe_exception(has_exception.variable(), exception.variable());

                let iterator_close_handler = self.push_handler();
                self.iterator_close(false);
                self.patch_handler(iterator_close_handler);

                let jump = self.jump_if_false(&has_exception);
                self.register_allocator.dealloc(has_exception);

                self.bytecode.emit_throw(exception.variable());
                self.register_allocator.dealloc(exception);

                self.patch_jump(jump);
                self.bytecode.emit_re_throw();

                self.patch_jump(no_exception_thrown);

                self.iterator_close(false);
            }
        }
    }

    fn compile_array_pattern_element(&mut self, element: &ArrayPatternElement, def: BindingOpcode) {
        use ArrayPatternElement::{
            Elision, Pattern, PatternRest, PropertyAccess, PropertyAccessRest, SingleName,
            SingleNameRest,
        };

        match element {
            // ArrayBindingPattern : [ Elision ]
            Elision => {
                self.bytecode.emit_iterator_next();
            }
            // SingleNameBinding : BindingIdentifier Initializer[opt]
            SingleName {
                ident,
                default_init,
            } => {
                self.bytecode.emit_iterator_next();
                let value = self.register_allocator.alloc();
                self.bytecode.emit_iterator_done(value.variable());
                self.if_else(
                    &value,
                    |compiler| compiler.bytecode.emit_store_undefined(value.variable()),
                    |compiler| compiler.bytecode.emit_iterator_value(value.variable()),
                );

                if let Some(init) = default_init {
                    let skip = self.jump_if_not_undefined(&value);
                    self.compile_expr(init, &value);
                    self.patch_jump(skip);
                }

                self.emit_binding(def, ident.to_js_string(self.interner()), &value);
                self.register_allocator.dealloc(value);
            }
            PropertyAccess {
                access,
                default_init,
            } => {
                let value = self.register_allocator.alloc();
                self.access_set(Access::Property { access }, |compiler| {
                    compiler.bytecode.emit_iterator_next();
                    compiler.bytecode.emit_iterator_done(value.variable());
                    compiler.if_else(
                        &value,
                        |compiler| compiler.bytecode.emit_store_undefined(value.variable()),
                        |compiler| compiler.bytecode.emit_iterator_value(value.variable()),
                    );

                    if let Some(init) = default_init {
                        let skip = compiler.jump_if_not_undefined(&value);
                        compiler.compile_expr(init, &value);
                        compiler.patch_jump(skip);
                    }

                    &value
                });
                self.register_allocator.dealloc(value);
            }
            // BindingElement : BindingPattern Initializer[opt]
            Pattern {
                pattern,
                default_init,
            } => {
                self.bytecode.emit_iterator_next();
                let value = self.register_allocator.alloc();
                self.bytecode.emit_iterator_done(value.variable());
                self.if_else(
                    &value,
                    |compiler| compiler.bytecode.emit_store_undefined(value.variable()),
                    |compiler| compiler.bytecode.emit_iterator_value(value.variable()),
                );

                if let Some(init) = default_init {
                    let skip = self.jump_if_not_undefined(&value);
                    self.compile_expr(init, &value);
                    self.patch_jump(skip);
                }
                self.compile_declaration_pattern(pattern, def, &value);
                self.register_allocator.dealloc(value);
            }
            // BindingRestElement : ... BindingIdentifier
            SingleNameRest { ident } => {
                let value = self.register_allocator.alloc();
                self.bytecode.emit_iterator_to_array(value.variable());
                self.emit_binding(def, ident.to_js_string(self.interner()), &value);
                self.register_allocator.dealloc(value);
            }
            PropertyAccessRest { access } => {
                let value = self.register_allocator.alloc();
                self.access_set(Access::Property { access }, |compiler| {
                    compiler.bytecode.emit_iterator_to_array(value.variable());
                    &value
                });
                self.register_allocator.dealloc(value);
            }
            // BindingRestElement : ... BindingPattern
            PatternRest { pattern } => {
                let value = self.register_allocator.alloc();
                self.bytecode.emit_iterator_to_array(value.variable());
                self.compile_declaration_pattern(pattern, def, &value);
                self.register_allocator.dealloc(value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Context, Script, Source, vm::opcode::Instruction};

    #[test]
    fn object_pattern_exclusion_keys_only_for_rest() {
        for (source, stores, excluded) in [
            ("const { x, y: alias } = obj;", 0, 0),
            ("({ x: dst.value } = obj);", 0, 0),
            ("const { x: { y } } = obj;", 0, 0),
            ("const { x, y: alias, ...rest } = obj;", 2, 2),
            ("({ x: dst.value, ...rest } = obj);", 1, 1),
            ("const { [key]: value, ...rest } = obj;", 0, 1),
            ("const { x: { y }, ...rest } = obj;", 1, 1),
            ("const { [key]: { y }, ...rest } = obj;", 0, 1),
            ("({ x: a, ...dst.rest } = obj);", 1, 1),
            ("({ [key]: dst.value, ...dst.rest } = obj);", 0, 1),
        ] {
            let mut ctx = Context::default();
            let script = Script::parse(Source::from_bytes(source), None, &mut ctx).expect("parse");
            let code = script.codeblock(&mut ctx).expect("compile");
            let mut counts = (0, 0);
            let mut pc = 0;
            while pc < code.bytecode.bytes.len() {
                let (op, next) = code.bytecode.next_instruction(pc);
                match op {
                    Instruction::StoreLiteral { .. } => counts.0 += 1,
                    Instruction::CopyDataProperties { excluded_keys, .. } => {
                        counts.1 += excluded_keys.len();
                    }
                    _ => {}
                }
                pc = next;
            }
            assert_eq!(counts, (stores, excluded), "{source}");
        }
    }

    #[test]
    fn object_pattern_exclusion_keys_keep_evaluation_order() {
        let mut ctx = Context::default();
        let result = ctx
            .eval(Source::from_bytes(
                r#"
            let log = "";
            const src = { get x() { log += "x"; }, get y() { log += "y"; return 2; }, z: 3 };
            const { x = (log += "d", 1), [(log += "k", "y")]: v, ...rest } = src;
            log === "xdky" && x === 1 && v === 2 &&
                !("x" in rest) && !("y" in rest) && rest.z === 3
        "#,
            ))
            .expect("destructure");
        assert_eq!(result.as_boolean(), Some(true));
    }

    #[test]
    fn object_pattern_exclusion_keys_with_rest_assignment_target() {
        let mut ctx = Context::default();
        let result = ctx
            .eval(Source::from_bytes(
                r#"
            let log = "", a;
            const key = { toString() { log += "k"; return "y"; } };
            const dst = {};
            const src = {
                get x() { log += "x"; return 1; },
                get y() { log += "y"; return 2; },
                z: 3
            };
            ({ x: a, [key]: dst[(log += "d", "value")], ...dst.rest } = src);
            log === "xkdy" && a === 1 && dst.value === 2 &&
                !("x" in dst.rest) && !("y" in dst.rest) && dst.rest.z === 3
        "#,
            ))
            .expect("assignment rest property");
        assert_eq!(result.as_boolean(), Some(true));
    }

    #[test]
    fn object_pattern_exclusion_keys_nested_getters_run_once() {
        let mut ctx = Context::default();
        let result = ctx
            .eval(Source::from_bytes(
                r#"
            let log = "";
            const key = "nested";
            const src = {
                get x() { log += "x"; return { a: 1 }; },
                get nested() { log += "s"; return { b: 2 }; },
                get z() { log += "z"; return 3; }
            };
            const { x: { a }, [(log += "k", key)]: { b }, ...rest } = src;
            log === "xksz" && a === 1 && b === 2 &&
                !("x" in rest) && !(key in rest) && rest.z === 3
        "#,
            ))
            .expect("nested destructure");
        assert_eq!(result.as_boolean(), Some(true));
    }

    #[test]
    fn object_rest_target_precedes_property_copy() {
        let mut ctx = Context::default();
        let result = ctx
            .eval(Source::from_bytes(
                r#"
            let log = "", x;
            const dst = {};
            const key = { toString() { log += "k"; return "a"; } };
            const src = {
                get a() { log += "a"; },
                get b() { log += "b"; return 2; }
            };
            ({ [key]: x = (log += "d", 3), ...dst[(log += "t", "rest")] } = src);
            function fail() { log += "f"; throw 1; }
            try { ({ ...dst[fail()] } = src); } catch (e) { log += e; }
            log === "kadtbf1" && x === 3 && !("a" in dst.rest) && dst.rest.b === 2
            "#,
            ))
            .expect("rest assignment order");
        assert_eq!(result.as_boolean(), Some(true));
    }

    #[test]
    fn object_pattern_strict_assignment_checks_the_target() {
        for source in [
            "({ [k]: { x: eval } } = obj);",
            "({ [k]: [eval] } = obj);",
            "({ [k]: { ...arguments } } = obj);",
            "({ [k]: [...eval] } = obj);",
            "({ [k]: arguments = 1 } = obj);",
        ] {
            let mut ctx = Context::default();
            let strict = format!("'use strict'; {source}");
            assert!(
                Script::parse(Source::from_bytes(&strict), None, &mut ctx).is_err(),
                "{source}"
            );
            Script::parse(Source::from_bytes(source), None, &mut ctx)
                .expect("non-strict assignment");
        }
        let mut ctx = Context::default();
        let legal = "'use strict'; ({ [k]: { eval: dst.eval, arguments: dst.arguments } } = obj);";
        Script::parse(Source::from_bytes(legal), None, &mut ctx).expect("legal property names");
    }
}
