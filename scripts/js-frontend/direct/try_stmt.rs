use super::*;
use crate::bytecompiler::jump_control::JumpControlInfoFlags;

impl ByteCompiler<'_> {
    pub(super) fn ox_try(&mut self, cx: &Cx<'_, '_>, node: &o::TryStatement<'_>, use_expr: bool) {
        let Some(finalizer) = &node.finalizer else {
            let Some(catch) = &node.handler else {
                cx.fail(node.span, "try 缺少 catch 或 finally");
            };
            let handler = self.push_handler();
            self.ox_block(cx, &node.block, use_expr);
            let done = self.jump();
            self.patch_handler(handler);
            let error = self.register_allocator.alloc();
            self.bytecode.emit_exception(error.variable());
            self.ox_catch(cx, catch, &error, use_expr);
            self.register_allocator.dealloc(error);
            self.patch_jump(done);
            return;
        };

        let rethrow = self.register_allocator.alloc();
        let index = self.register_allocator.alloc();
        self.bytecode.emit_store_true(rethrow.variable());
        self.bytecode.emit_store_zero(index.variable());
        self.push_try_with_finally_control_info(&rethrow, &index, use_expr);

        let handler = self.push_handler();
        self.ox_block(cx, &node.block, use_expr);
        self.bytecode.emit_store_false(rethrow.variable());
        let normal = self.jump();
        self.patch_handler(handler);

        // catch 解构和块内抛错也必须进入 finally。生成器 return() 的空异常
        // 会被 Exception 指令直接重新抛出，需要与正常取出的异常值区分。
        let catch_handler = self.push_handler();
        let error = self.register_allocator.alloc();
        self.bytecode.emit_exception(error.variable());
        let generator_return = (node.handler.is_none() && self.is_generator())
            .then(|| self.register_allocator.alloc());
        if let Some(catch) = &node.handler {
            self.ox_catch(cx, catch, &error, use_expr);
            self.bytecode.emit_store_false(rethrow.variable());
        } else {
            if let Some(flag) = &generator_return {
                self.bytecode.emit_store_false(flag.variable());
            }
            self.bytecode.emit_store_true(rethrow.variable());
        }
        let handled = self.jump();
        self.patch_handler(catch_handler);
        if let Some(flag) = &generator_return {
            self.bytecode.emit_store_true(flag.variable());
        } else if node.handler.is_some() {
            self.bytecode.emit_store_true(rethrow.variable());
        }
        self.patch_jump(handled);
        self.patch_jump(normal);

        let start = self.next_opcode_location();
        self.jump_info
            .last_mut()
            .expect("finally 必须有跳转上下文")
            .flags |= JumpControlInfoFlags::IN_FINALLY;
        let saved = self.register_allocator.alloc();
        self.bytecode
            .emit_set_register_from_accumulator(saved.variable());
        self.ox_handler_block(cx, finalizer, false);
        self.bytecode.emit_set_accumulator(saved.variable());
        self.register_allocator.dealloc(saved);

        let done = self.jump_if_false(&rethrow);
        if node.handler.is_some() {
            self.bytecode.emit_re_throw();
        } else if let Some(flag) = generator_return {
            let empty = self.jump_if_true(&flag);
            self.bytecode.emit_throw(error.variable());
            self.patch_jump(empty);
            self.bytecode.emit_re_throw();
            self.register_allocator.dealloc(flag);
        } else {
            self.bytecode.emit_throw(error.variable());
        }
        self.register_allocator.dealloc(error);
        self.patch_jump(done);
        self.pop_try_with_finally_control_info(start);
        self.register_allocator.dealloc(rethrow);
        self.register_allocator.dealloc(index);
    }

    fn ox_catch(
        &mut self,
        cx: &Cx<'_, '_>,
        catch: &o::CatchClause<'_>,
        error: &Register,
        use_expr: bool,
    ) {
        let scope = self.ox_block_scope(cx, catch.scope_id.get());
        let outer = self.push_declarative_scope(scope.as_ref());
        if let Some(param) = &catch.param {
            self.ox_binding(cx, &param.pattern, BindingOpcode::InitLexical, error);
        }
        self.ox_handler_block(cx, &catch.body, use_expr);
        self.pop_declarative_scope(outer);
    }

    fn ox_handler_block(&mut self, cx: &Cx<'_, '_>, block: &o::BlockStatement<'_>, use_expr: bool) {
        // 首条语句直接跳出时，完成值应为 undefined，不能沿用之前的累加器。
        let mut first = block.body.first();
        while let Some(o::Statement::BlockStatement(nested)) = first {
            first = nested.body.first();
        }
        if matches!(
            first,
            Some(o::Statement::BreakStatement(_) | o::Statement::ContinueStatement(_))
        ) {
            self.bytecode
                .emit_set_accumulator(CallFrame::undefined_register().variable());
        }
        self.ox_block(cx, block, use_expr);
    }

    pub(super) fn ox_with(&mut self, cx: &Cx<'_, '_>, node: &o::WithStatement<'_>, use_expr: bool) {
        let object = self.register_allocator.alloc();
        self.ox_expr(cx, &node.object, &object);
        let outer = self.lexical_scope.clone();
        // with 即使没有静态绑定，也要为动态对象环境保留一级作用域。
        let _ = self.push_scope(&Scope::new(outer.clone(), false));
        self.bytecode
            .emit_push_object_environment(object.variable());
        self.register_allocator.dealloc(object);
        let previous = self.in_with;
        self.in_with = true;
        self.ox_stmt(cx, &node.body, use_expr, true);
        self.in_with = previous;
        self.pop_scope();
        self.lexical_scope = outer;
        self.bytecode.emit_pop_environment();
    }
}
