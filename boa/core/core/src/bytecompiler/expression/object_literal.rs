use crate::{
    JsString,
    bytecompiler::{Access, ByteCompiler, FunctionSpec, MethodKind, Register, ToJsString},
    property::PropertyKey,
};
use boa_ast::{
    Expression,
    expression::literal::{ObjectLiteral, PropertyDefinition},
    property::{MethodDefinitionKind, PropertyName},
};
use boa_interner::Sym;
use rustc_hash::FxHashSet;
use thin_vec::ThinVec;

/// Maximum number of own named properties eligible for pre-built object literal fast path.
const MAX_FAST_OBJECT_LITERAL_PROPS: usize = 64;

impl ByteCompiler<'_> {
    fn try_extract_fast_object_keys(&self, literal: &ObjectLiteral) -> Option<Box<[JsString]>> {
        let props = literal.properties();
        if props.is_empty() || props.len() > MAX_FAST_OBJECT_LITERAL_PROPS {
            return None;
        }
        let mut seen = FxHashSet::default();
        props
            .iter()
            .map(|p| {
                let sym = match p {
                    PropertyDefinition::IdentifierReference(id) => id.sym(),
                    PropertyDefinition::Property(PropertyName::Literal(n), _)
                        if *n != Sym::__PROTO__ || self.json_parse =>
                    {
                        n.sym()
                    }
                    _ => return None,
                };
                let key = sym.to_js_string(self.interner());
                (!matches!(PropertyKey::from(key.clone()), PropertyKey::Index(_))
                    && seen.insert(key.clone()))
                .then_some(key)
            })
            .collect::<Option<Vec<_>>>()
            .map(Vec::into_boxed_slice)
    }

    pub(crate) fn compile_object_literal(&mut self, literal: &ObjectLiteral, dst: &Register) {
        const MAX_PRE_EVAL_OBJECT_LITERAL_PROPS: usize = 16;
        if let Some(keys) = self.try_extract_fast_object_keys(literal) {
            let site_idx = u32::try_from(self.object_literals.len()).expect("object literal count");
            self.object_literals
                .push(crate::vm::ObjectLiteralSite::new(keys));
            if literal.properties().len() <= MAX_PRE_EVAL_OBJECT_LITERAL_PROPS {
                // Evaluate all property expressions before allocating the object so nested calls
                // or allocations cannot intervene between `StoreObjectLiteral` and `InitInObjectSlot`
                // (enables 100% young write-barrier elimination and avoids premature old promotion).
                let mut vals = Vec::with_capacity(literal.properties().len());
                for prop in literal.properties() {
                    let value = self.register_allocator.alloc();
                    match prop {
                        PropertyDefinition::IdentifierReference(id) => {
                            self.access_get(Access::Variable { name: *id }, &value);
                        }
                        PropertyDefinition::Property(PropertyName::Literal(_), expr) => {
                            self.compile_expr(expr, &value);
                        }
                        _ => unreachable!("verified by try_extract_fast_object_keys"),
                    }
                    vals.push(value);
                }
                self.bytecode
                    .emit_store_object_literal(dst.variable(), site_idx.into());
                for (slot, value) in vals.into_iter().enumerate() {
                    let slot = u32::try_from(slot).expect("fast literal slot fits in u32");
                    self.bytecode.emit_init_in_object_slot(
                        dst.variable(),
                        value.variable(),
                        slot.into(),
                    );
                    self.register_allocator.dealloc(value);
                }
            } else {
                self.bytecode
                    .emit_store_object_literal(dst.variable(), site_idx.into());
                for (slot, prop) in literal.properties().iter().enumerate() {
                    let value = self.register_allocator.alloc();
                    match prop {
                        PropertyDefinition::IdentifierReference(id) => {
                            self.access_get(Access::Variable { name: *id }, &value);
                        }
                        PropertyDefinition::Property(PropertyName::Literal(_), expr) => {
                            self.compile_expr(expr, &value);
                        }
                        _ => unreachable!("verified by try_extract_fast_object_keys"),
                    }
                    let slot = u32::try_from(slot).expect("fast literal slot fits in u32");
                    self.bytecode.emit_init_in_object_slot(
                        dst.variable(),
                        value.variable(),
                        slot.into(),
                    );
                    self.register_allocator.dealloc(value);
                }
            }
            return;
        }

        self.bytecode.emit_store_empty_object(dst.variable());

        for property in literal.properties() {
            match property {
                PropertyDefinition::IdentifierReference(ident) => {
                    let value = self.register_allocator.alloc();
                    self.access_get(Access::Variable { name: *ident }, &value);
                    let index = self.get_or_insert_name(ident.sym());
                    self.bytecode.emit_define_own_property_by_name(
                        dst.variable(),
                        value.variable(),
                        index.into(),
                    );
                    self.register_allocator.dealloc(value);
                }
                PropertyDefinition::Property(name, expr) => match name {
                    PropertyName::Literal(name) => {
                        let value = self.register_allocator.alloc();
                        self.compile_expr(expr, &value);
                        if *name == Sym::__PROTO__ && !self.json_parse {
                            self.bytecode
                                .emit_set_prototype(dst.variable(), value.variable());
                        } else {
                            let index = self.get_or_insert_name(name.sym());
                            self.bytecode.emit_define_own_property_by_name(
                                dst.variable(),
                                value.variable(),
                                index.into(),
                            );
                        }
                        self.register_allocator.dealloc(value);
                    }
                    PropertyName::Computed(name_node) => {
                        let key = self.register_allocator.alloc();
                        self.compile_expr(name_node, &key);
                        self.bytecode
                            .emit_to_property_key(key.variable(), key.variable());
                        let function = self.register_allocator.alloc();
                        self.compile_expr(expr, &function);
                        if expr.is_anonymous_function_definition() {
                            self.bytecode.emit_set_function_name(
                                function.variable(),
                                key.variable(),
                                0u32.into(),
                            );
                        }
                        self.bytecode.emit_define_own_property_by_value(
                            function.variable(),
                            key.variable(),
                            dst.variable(),
                        );
                        self.register_allocator.dealloc(key);
                        self.register_allocator.dealloc(function);
                    }
                },
                PropertyDefinition::MethodDefinition(m) => {
                    let kind = match m.kind() {
                        MethodDefinitionKind::Get => MethodKind::Get,
                        MethodDefinitionKind::Set => MethodKind::Set,
                        _ => MethodKind::Ordinary,
                    };
                    match m.name() {
                        PropertyName::Literal(name) => {
                            let method = self.object_method(m.into(), kind);
                            self.bytecode
                                .emit_set_home_object(method.variable(), dst.variable());
                            let index = self.get_or_insert_name(name.sym());
                            match kind {
                                MethodKind::Get => self.bytecode.emit_set_property_getter_by_name(
                                    dst.variable(),
                                    method.variable(),
                                    index.into(),
                                ),
                                MethodKind::Set => self.bytecode.emit_set_property_setter_by_name(
                                    dst.variable(),
                                    method.variable(),
                                    index.into(),
                                ),
                                MethodKind::Ordinary => {
                                    self.bytecode.emit_define_own_property_by_name(
                                        dst.variable(),
                                        method.variable(),
                                        index.into(),
                                    );
                                }
                            }
                            self.register_allocator.dealloc(method);
                        }
                        PropertyName::Computed(name_node) => {
                            self.compile_object_literal_computed_method(
                                name_node,
                                m.into(),
                                kind,
                                dst,
                            );
                        }
                    }
                }
                PropertyDefinition::SpreadObject(expr) => {
                    let source = self.register_allocator.alloc();
                    self.compile_expr(expr, &source);
                    self.bytecode.emit_copy_data_properties(
                        dst.variable(),
                        source.variable(),
                        ThinVec::new(),
                    );
                    self.register_allocator.dealloc(source);
                }
                PropertyDefinition::CoverInitializedName(_, _) => {
                    unreachable!("invalid assignment pattern in object literal")
                }
            }
        }
    }

    fn compile_object_literal_computed_method(
        &mut self,
        expr: &Expression,
        function: FunctionSpec<'_>,
        kind: MethodKind,
        object: &Register,
    ) {
        let key = self.register_allocator.alloc();
        self.compile_expr(expr, &key);

        self.bytecode
            .emit_to_property_key(key.variable(), key.variable());

        let method = self.object_method(function, kind);
        let value: u32 = match kind {
            MethodKind::Get => 1,
            MethodKind::Set => 2,
            MethodKind::Ordinary => 0,
        };

        self.bytecode
            .emit_set_function_name(method.variable(), key.variable(), value.into());
        self.bytecode
            .emit_set_home_object(method.variable(), object.variable());

        match kind {
            MethodKind::Get => self.bytecode.emit_set_property_getter_by_value(
                method.variable(),
                key.variable(),
                object.variable(),
            ),
            MethodKind::Set => self.bytecode.emit_set_property_setter_by_value(
                method.variable(),
                key.variable(),
                object.variable(),
            ),
            MethodKind::Ordinary => self.bytecode.emit_define_own_property_by_value(
                method.variable(),
                key.variable(),
                object.variable(),
            ),
        }

        self.register_allocator.dealloc(key);
        self.register_allocator.dealloc(method);
    }
}
