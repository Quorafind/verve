//! WGSL module emitter for linked GLSL ES 1.00 / 3.00 vertex and fragment shaders.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use super::ast::*;
use super::sema::*;
use super::wgsl_expr::*;

/// Translates one parsed stage (`vs` or `fs`) into a complete, standalone WGSL module using the
/// shared cross-stage [`ProgramReflection`].
pub fn emit_stage(
    stage: ShaderStage,
    unit: &TranslationUnit,
    refl: &ProgramReflection,
) -> Result<String, String> {
    let mut ctx = build_emit_ctx(stage, unit, refl);
    let mut funcs_code = String::new();

    for item in &unit.items {
        if let TopItem::Function(func) = item
            && let Some(body) = &func.body
        {
            emit_function(&mut ctx, func, body, &mut funcs_code)?;
        }
    }

    let mut out = String::with_capacity(funcs_code.len() + 2048);
    emit_structs(&ctx, unit, &mut out);
    emit_uniforms_and_samplers(refl, &mut out);
    emit_private_globals(&ctx, unit, &mut out)?;
    emit_math_helpers(&ctx, &mut out);
    out.push_str(&funcs_code);
    match stage {
        ShaderStage::Vertex => emit_vs_entry(refl, &mut out),
        ShaderStage::Fragment => emit_fs_entry(refl, &mut out),
    }
    Ok(out)
}

#[allow(clippy::too_many_lines)]
fn build_emit_ctx<'a>(
    stage: ShaderStage,
    unit: &TranslationUnit,
    refl: &'a ProgramReflection,
) -> EmitCtx<'a> {
    let mut consts = HashMap::new();
    for item in &unit.items {
        if let TopItem::GlobalVar(v) = item
            && v.quals.storage == StorageQual::Const
        {
            for d in &v.declarators {
                if let Some(init) = &d.init
                    && let Some(val) = eval_const_int(init, &consts)
                {
                    consts.insert(d.name.clone(), val);
                }
            }
        }
    }
    let mut globals = HashMap::new();
    // Register packed uniforms.
    for f in &refl.packed_uniforms {
        globals.insert(
            f.name.clone(),
            VarBinding::Uniform {
                field: escape_ident(&f.name),
                ty: f.ty.clone(),
            },
        );
    }
    // Register samplers.
    let mut sampler_arrays: HashMap<String, (SamplerKind, u32)> = HashMap::new();
    for s in &refl.samplers {
        if let Some((base, _)) = s.name.split_once('[') {
            let entry = sampler_arrays.entry(base.to_owned()).or_insert((s.kind, 0));
            entry.1 += 1;
        } else {
            let esc = escape_ident(&s.name);
            globals.insert(
                s.name.clone(),
                VarBinding::Sampler {
                    tex_var: format!("_tex_{esc}"),
                    smp_var: format!("_smp_{esc}"),
                    kind: s.kind,
                },
            );
        }
    }
    for (base, (kind, len)) in sampler_arrays {
        let esc = escape_ident(&base);
        globals.insert(
            base,
            VarBinding::SamplerArray {
                base_name: esc,
                kind,
                len,
            },
        );
    }
    // Register uniform blocks.
    for blk in &refl.uniform_blocks {
        let bvar = format!("_ubo_{}", escape_ident(&blk.block_name));
        if let Some(inst) = &blk.instance_name {
            globals.insert(
                inst.clone(),
                VarBinding::UboInstance {
                    block_var: bvar,
                    block_name: blk.block_name.clone(),
                },
            );
        } else {
            for (fname, fty, _) in &blk.fields {
                globals.insert(
                    fname.clone(),
                    VarBinding::UboField {
                        block_var: bvar.clone(),
                        field: escape_ident(fname),
                        ty: fty.clone(),
                    },
                );
            }
        }
    }
    // Register stage inputs, outputs, varyings, and private/const globals.
    register_stage_globals(stage, unit, refl, &consts, &mut globals);
    let funcs = collect_func_sigs(unit, &consts);

    EmitCtx {
        stage,
        refl,
        consts,
        globals,
        scopes: Vec::new(),
        funcs,
        need_mat3_from_4: false,
        need_mat4_from_3: false,
        need_mat2_diag: false,
        need_mat3_diag: false,
        need_mat4_diag: false,
        need_mat3_from_2: false,
        need_mat2_from_3: false,
        need_mat2_from_4: false,
        temp_counter: 0,
    }
}

fn register_stage_globals(
    stage: ShaderStage,
    unit: &TranslationUnit,
    refl: &ProgramReflection,
    consts: &HashMap<String, i64>,
    globals: &mut HashMap<String, VarBinding>,
) {
    if stage == ShaderStage::Vertex {
        for a in &refl.attribs {
            globals.insert(
                a.name.clone(),
                VarBinding::Private {
                    wgsl: format!("_verve_in_{}", escape_ident(&a.name)),
                    ty: a.ty.clone(),
                },
            );
        }
        for v in &refl.varyings {
            globals.insert(
                v.name.clone(),
                VarBinding::Private {
                    wgsl: format!("_verve_out_{}", escape_ident(&v.name)),
                    ty: v.ty.clone(),
                },
            );
        }
    } else {
        for v in &refl.varyings {
            globals.insert(
                v.name.clone(),
                VarBinding::Private {
                    wgsl: format!("_verve_in_{}", escape_ident(&v.name)),
                    ty: v.ty.clone(),
                },
            );
        }
        for o in &refl.frag_outputs {
            if o.name != "_verve_frag_color" {
                globals.insert(
                    o.name.clone(),
                    VarBinding::Private {
                        wgsl: format!("_verve_out_{}", o.location),
                        ty: o.ty.clone(),
                    },
                );
            }
        }
    }
    // Also register unmatched varyings, plain mutable globals, and const globals as private vars.
    for item in &unit.items {
        if let TopItem::GlobalVar(v) = item
            && v.quals.storage != StorageQual::Uniform
        {
            for d in &v.declarators {
                if globals.contains_key(&d.name) {
                    continue;
                }
                let ty = resolve_type(&v.ty, d.array_size.as_deref(), consts);
                let wgsl = format!("_g_{}", escape_ident(&d.name));
                let binding = if v.quals.storage == StorageQual::Const {
                    VarBinding::Const { wgsl, ty }
                } else {
                    VarBinding::Private { wgsl, ty }
                };
                globals.insert(d.name.clone(), binding);
            }
        }
    }
}

fn collect_func_sigs(
    unit: &TranslationUnit,
    consts: &HashMap<String, i64>,
) -> HashMap<String, Vec<FuncSig>> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for item in &unit.items {
        if let TopItem::Function(f) = item
            && f.body.is_some()
        {
            *counts.entry(f.name.clone()).or_default() += 1;
        }
    }
    let mut map: HashMap<String, Vec<FuncSig>> = HashMap::new();
    for item in &unit.items {
        if let TopItem::Function(f) = item
            && f.body.is_some()
        {
            let ret_ty = resolve_type(&f.ret_ty, None, consts);
            let params: Vec<(StorageQual, GlType)> = f
                .params
                .iter()
                .map(|p| (p.qual, resolve_type(&p.ty, None, consts)))
                .collect();
            let overloaded = counts.get(&f.name).copied().unwrap_or(0) > 1;
            let wgsl_name = if f.name == "main" {
                "_verve_user_main".to_owned()
            } else if overloaded {
                mangle_func_name(&f.name, &params)
            } else {
                escape_ident(&f.name)
            };
            map.entry(f.name.clone()).or_default().push(FuncSig {
                wgsl_name,
                ret_ty,
                params,
            });
        }
    }
    map
}

fn mangle_func_name(name: &str, params: &[(StorageQual, GlType)]) -> String {
    let mut out = format!("_fn_{}", escape_ident(name));
    for (_, ty) in params {
        out.push('_');
        match ty {
            GlType::Scalar(Scalar::Float) => out.push('f'),
            GlType::Scalar(Scalar::Int) => out.push('i'),
            GlType::Scalar(Scalar::Uint) => out.push('u'),
            GlType::Scalar(Scalar::Bool) => out.push('b'),
            GlType::Vec(Scalar::Float, n) => {
                let _ = write!(out, "v{n}f");
            }
            GlType::Vec(Scalar::Int, n) => {
                let _ = write!(out, "v{n}i");
            }
            GlType::Vec(Scalar::Uint, n) => {
                let _ = write!(out, "v{n}u");
            }
            GlType::Vec(Scalar::Bool, n) => {
                let _ = write!(out, "v{n}b");
            }
            GlType::Mat(c, r) => {
                let _ = write!(out, "m{c}x{r}");
            }
            GlType::Struct(s) => out.push_str(&escape_ident(s)),
            _ => out.push('x'),
        }
    }
    out
}

fn emit_structs(ctx: &EmitCtx<'_>, unit: &TranslationUnit, out: &mut String) {
    let uniform_structs = collect_uniform_structs(ctx.refl);
    let mut emitted = HashSet::new();
    for item in &unit.items {
        if let TopItem::StructDef(def) = item
            && emitted.insert(def.name.clone())
        {
            let _ = writeln!(out, "struct {} {{", escape_ident(&def.name));
            for f in &def.fields {
                let ty = resolve_type(&f.ty, None, &ctx.consts);
                let _ = writeln!(out, "    {}: {},", escape_ident(&f.name), ty.wgsl_type());
            }
            out.push_str("};\n");
            if uniform_structs.contains(&def.name) {
                emit_uniform_struct(&def.name, &ctx.refl.structs, out);
            }
        }
    }
    // Emit uniform struct versions for structs referenced across stages.
    for name in &uniform_structs {
        if emitted.insert(format!("_u_{name}")) && !emitted.contains(name) {
            emit_uniform_struct(name, &ctx.refl.structs, out);
        }
    }
}

fn emit_uniform_struct(
    name: &str,
    structs: &HashMap<String, Vec<(String, GlType)>>,
    out: &mut String,
) {
    if let Some(fields) = structs.get(name) {
        let _ = writeln!(out, "struct _u_{} {{", escape_ident(name));
        for (fname, fty) in fields {
            let _ = writeln!(
                out,
                "    {}: {},",
                escape_ident(fname),
                fty.wgsl_uniform_type()
            );
        }
        out.push_str("};\n");
    }
}

fn emit_uniforms_and_samplers(refl: &ProgramReflection, out: &mut String) {
    out.push_str("struct _VerveUniforms {\n");
    out.push_str("    _verve_sys: vec4<f32>,\n");
    for f in &refl.packed_uniforms {
        let _ = writeln!(
            out,
            "    {}: {},",
            escape_ident(&f.name),
            f.ty.wgsl_uniform_type()
        );
    }
    out.push_str("};\n");
    out.push_str("@group(0) @binding(0) var<uniform> _verve_u: _VerveUniforms;\n");

    for s in &refl.samplers {
        let base = if let Some((b, idx)) = s.name.split_once('[') {
            format!("{}_{}", escape_ident(b), idx.trim_end_matches(']'))
        } else {
            escape_ident(&s.name)
        };
        let smp_ty = if s.kind.is_shadow() {
            "sampler_comparison"
        } else {
            "sampler"
        };
        let _ = writeln!(
            out,
            "@group(0) @binding({}) var _tex_{base}: {};",
            s.tex_binding,
            s.kind.wgsl_texture_type()
        );
        let _ = writeln!(
            out,
            "@group(0) @binding({}) var _smp_{base}: {smp_ty};",
            s.smp_binding
        );
    }

    for blk in &refl.uniform_blocks {
        let esc = escape_ident(&blk.block_name);
        let _ = writeln!(out, "struct _Ubo_{esc} {{");
        for (fname, fty, _) in &blk.fields {
            let _ = writeln!(
                out,
                "    {}: {},",
                escape_ident(fname),
                fty.wgsl_uniform_type()
            );
        }
        out.push_str("};\n");
        let _ = writeln!(
            out,
            "@group(1) @binding({}) var<uniform> _ubo_{esc}: _Ubo_{esc};",
            blk.binding
        );
    }
}

#[allow(clippy::too_many_lines)]
fn emit_private_globals(
    ctx: &EmitCtx<'_>,
    unit: &TranslationUnit,
    out: &mut String,
) -> Result<(), String> {
    if ctx.stage == ShaderStage::Vertex {
        out.push_str("var<private> _verve_pos: vec4<f32> = vec4<f32>(0.0, 0.0, 0.0, 1.0);\n");
        out.push_str("var<private> _verve_point_size: f32 = 1.0;\n");
        out.push_str("var<private> _verve_vertex_id: i32 = 0;\n");
        out.push_str("var<private> _verve_instance_id: i32 = 0;\n");
        for a in &ctx.refl.attribs {
            let _ = writeln!(
                out,
                "var<private> _verve_in_{}: {};",
                escape_ident(&a.name),
                a.ty.wgsl_type()
            );
        }
        for v in &ctx.refl.varyings {
            let _ = writeln!(
                out,
                "var<private> _verve_out_{}: {};",
                escape_ident(&v.name),
                v.ty.wgsl_type()
            );
        }
    } else {
        out.push_str("var<private> _verve_frag_coord: vec4<f32> = vec4<f32>(0.0);\n");
        out.push_str("var<private> _verve_front_facing: bool = true;\n");
        out.push_str("var<private> _verve_point_coord: vec2<f32> = vec2<f32>(0.5);\n");
        out.push_str("var<private> _verve_frag_depth: f32 = 0.0;\n");
        for v in &ctx.refl.varyings {
            let _ = writeln!(
                out,
                "var<private> _verve_in_{}: {};",
                escape_ident(&v.name),
                v.ty.wgsl_type()
            );
        }
        for o in &ctx.refl.frag_outputs {
            let _ = writeln!(
                out,
                "var<private> _verve_out_{}: {};",
                o.location,
                o.ty.wgsl_type()
            );
        }
    }
    // Emit module-level const and private variables (plus unmatched varyings).
    let mut temp_ctx = EmitCtx {
        stage: ctx.stage,
        refl: ctx.refl,
        consts: ctx.consts.clone(),
        globals: ctx.globals.clone(),
        scopes: Vec::new(),
        funcs: ctx.funcs.clone(),
        need_mat3_from_4: false,
        need_mat4_from_3: false,
        need_mat2_diag: false,
        need_mat3_diag: false,
        need_mat4_diag: false,
        need_mat3_from_2: false,
        need_mat2_from_3: false,
        need_mat2_from_4: false,
        temp_counter: 0,
    };
    let mut emitted = HashSet::new();
    for item in &unit.items {
        if let TopItem::GlobalVar(v) = item
            && v.quals.storage != StorageQual::Uniform
        {
            for d in &v.declarators {
                let Some(binding) = ctx.globals.get(&d.name) else {
                    continue;
                };
                match binding {
                    VarBinding::Const { wgsl, ty } if emitted.insert(wgsl.clone()) => {
                        if let Some(init) = &d.init {
                            let mut pre = Vec::new();
                            let (expr_s, ety) = temp_ctx.emit_expr(init, &mut pre)?;
                            let rhs = coerce_expr(&expr_s, &ety, ty);
                            let _ = writeln!(out, "const {wgsl}: {} = {rhs};", ty.wgsl_type());
                        } else {
                            let _ = writeln!(out, "var<private> {wgsl}: {};", ty.wgsl_type());
                        }
                    }
                    VarBinding::Private { wgsl, ty }
                        if wgsl.starts_with("_g_") && emitted.insert(wgsl.clone()) =>
                    {
                        if let Some(init) = &d.init {
                            let mut pre = Vec::new();
                            let (expr_s, ety) = temp_ctx.emit_expr(init, &mut pre)?;
                            let rhs = coerce_expr(&expr_s, &ety, ty);
                            let _ =
                                writeln!(out, "var<private> {wgsl}: {} = {rhs};", ty.wgsl_type());
                        } else {
                            let _ = writeln!(out, "var<private> {wgsl}: {};", ty.wgsl_type());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn emit_math_helpers(ctx: &EmitCtx<'_>, out: &mut String) {
    if ctx.need_mat2_diag {
        out.push_str("fn _gl_mat2_diag(s: f32) -> mat2x2<f32> { return mat2x2<f32>(vec2<f32>(s, 0.0), vec2<f32>(0.0, s)); }\n");
    }
    if ctx.need_mat3_diag {
        out.push_str("fn _gl_mat3_diag(s: f32) -> mat3x3<f32> { return mat3x3<f32>(vec3<f32>(s, 0.0, 0.0), vec3<f32>(0.0, s, 0.0), vec3<f32>(0.0, 0.0, s)); }\n");
    }
    if ctx.need_mat4_diag {
        out.push_str("fn _gl_mat4_diag(s: f32) -> mat4x4<f32> { return mat4x4<f32>(vec4<f32>(s, 0.0, 0.0, 0.0), vec4<f32>(0.0, s, 0.0, 0.0), vec4<f32>(0.0, 0.0, s, 0.0), vec4<f32>(0.0, 0.0, 0.0, s)); }\n");
    }
    if ctx.need_mat3_from_4 {
        out.push_str("fn _gl_mat3_from_4(m: mat4x4<f32>) -> mat3x3<f32> { return mat3x3<f32>(m[0].xyz, m[1].xyz, m[2].xyz); }\n");
    }
    if ctx.need_mat4_from_3 {
        out.push_str("fn _gl_mat4_from_3(m: mat3x3<f32>) -> mat4x4<f32> { return mat4x4<f32>(vec4<f32>(m[0], 0.0), vec4<f32>(m[1], 0.0), vec4<f32>(m[2], 0.0), vec4<f32>(0.0, 0.0, 0.0, 1.0)); }\n");
    }
    if ctx.need_mat3_from_2 {
        out.push_str("fn _gl_mat3_from_2(m: mat2x2<f32>) -> mat3x3<f32> { return mat3x3<f32>(vec3<f32>(m[0], 0.0), vec3<f32>(m[1], 0.0), vec3<f32>(0.0, 0.0, 1.0)); }\n");
    }
    if ctx.need_mat2_from_3 {
        out.push_str("fn _gl_mat2_from_3(m: mat3x3<f32>) -> mat2x2<f32> { return mat2x2<f32>(m[0].xy, m[1].xy); }\n");
    }
    if ctx.need_mat2_from_4 {
        out.push_str("fn _gl_mat2_from_4(m: mat4x4<f32>) -> mat2x2<f32> { return mat2x2<f32>(m[0].xy, m[1].xy); }\n");
    }
}

fn emit_function(
    ctx: &mut EmitCtx<'_>,
    func: &FunctionDecl,
    body: &[Stmt],
    out: &mut String,
) -> Result<(), String> {
    let ret_ty = resolve_type(&func.ret_ty, None, &ctx.consts);
    let sigs = ctx.funcs.get(&func.name).cloned().unwrap_or_default();
    let param_types: Vec<GlType> = func
        .params
        .iter()
        .map(|p| resolve_type(&p.ty, None, &ctx.consts))
        .collect();
    let wgsl_name = sigs
        .iter()
        .find(|s| {
            s.params.len() == param_types.len()
                && s.params.iter().zip(&param_types).all(|((_, a), b)| a == b)
        })
        .map(|s| s.wgsl_name.clone())
        .unwrap_or_else(|| escape_ident(&func.name));

    ctx.push_scope();
    let mut param_list = Vec::new();
    let mut shadow_copies = Vec::new();
    for (p, pty) in func.params.iter().zip(param_types) {
        let esc = escape_ident(&p.name);
        if let GlType::Sampler(kind) = pty {
            let tex_v = format!("_ptex_{esc}");
            let smp_v = format!("_psmp_{esc}");
            let smp_ty = if kind.is_shadow() {
                "sampler_comparison"
            } else {
                "sampler"
            };
            param_list.push(format!("{tex_v}: {}", kind.wgsl_texture_type()));
            param_list.push(format!("{smp_v}: {smp_ty}"));
            ctx.bind_local(
                p.name.clone(),
                VarBinding::Sampler {
                    tex_var: tex_v,
                    smp_var: smp_v,
                    kind,
                },
            );
        } else if matches!(p.qual, StorageQual::Out | StorageQual::InOut) {
            let pname = format!("_ptr_{esc}");
            param_list.push(format!("{pname}: ptr<function, {}>", pty.wgsl_type()));
            ctx.bind_local(
                p.name.clone(),
                VarBinding::PtrParam {
                    wgsl: pname,
                    ty: pty,
                },
            );
        } else {
            let raw_p = format!("_p_{esc}");
            param_list.push(format!("{raw_p}: {}", pty.wgsl_type()));
            shadow_copies.push(format!("    var {esc}: {} = {raw_p};\n", pty.wgsl_type()));
            ctx.bind_local(p.name.clone(), VarBinding::Local { wgsl: esc, ty: pty });
        }
    }

    let ret_suffix = if ret_ty == GlType::Void {
        String::new()
    } else {
        format!(" -> {}", ret_ty.wgsl_type())
    };
    let _ = writeln!(
        out,
        "fn {wgsl_name}({}){ret_suffix} {{",
        param_list.join(", ")
    );
    for copy in shadow_copies {
        out.push_str(&copy);
    }
    for stmt in body {
        emit_stmt(ctx, stmt, &ret_ty, 1, out)?;
    }
    out.push_str("}\n");
    ctx.pop_scope();
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn emit_stmt(
    ctx: &mut EmitCtx<'_>,
    stmt: &Stmt,
    ret_ty: &GlType,
    indent: usize,
    out: &mut String,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    match stmt {
        Stmt::Empty => {}
        Stmt::Block(stmts) => {
            let _ = writeln!(out, "{pad}{{");
            ctx.push_scope();
            for s in stmts {
                emit_stmt(ctx, s, ret_ty, indent + 1, out)?;
            }
            ctx.pop_scope();
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::Var(decl) => emit_local_var(ctx, decl, &pad, out)?,
        Stmt::Expr(expr) => emit_expr_stmt(ctx, expr, &pad, out)?,
        Stmt::If {
            cond,
            then_br,
            else_br,
        } => {
            let mut pre = Vec::new();
            let (c, _) = ctx.emit_expr(cond, &mut pre)?;
            flush_pre(&pre, &pad, out);
            let _ = writeln!(out, "{pad}if ({c}) {{");
            emit_branch(ctx, then_br, ret_ty, indent + 1, out)?;
            if let Some(el) = else_br {
                let _ = writeln!(out, "{pad}}} else {{");
                emit_branch(ctx, el, ret_ty, indent + 1, out)?;
            }
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::For {
            init,
            cond,
            step,
            body,
        } => {
            let _ = writeln!(out, "{pad}{{");
            let inner_pad = "    ".repeat(indent + 1);
            ctx.push_scope();
            if let Some(init_stmt) = init {
                emit_stmt(ctx, init_stmt, ret_ty, indent + 1, out)?;
            }
            let _ = writeln!(out, "{inner_pad}loop {{");
            let loop_pad = "    ".repeat(indent + 2);
            if let Some(cond_e) = cond {
                let mut pre = Vec::new();
                let (c, _) = ctx.emit_expr(cond_e, &mut pre)?;
                flush_pre(&pre, &loop_pad, out);
                let _ = writeln!(out, "{loop_pad}if (!({c})) {{ break; }}");
            }
            emit_branch(ctx, body, ret_ty, indent + 2, out)?;
            if let Some(step_e) = step {
                let _ = writeln!(out, "{loop_pad}continuing {{");
                emit_expr_stmt(ctx, step_e, &"    ".repeat(indent + 3), out)?;
                let _ = writeln!(out, "{loop_pad}}}");
            }
            let _ = writeln!(out, "{inner_pad}}}");
            ctx.pop_scope();
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::While { cond, body } => {
            let _ = writeln!(out, "{pad}loop {{");
            let loop_pad = "    ".repeat(indent + 1);
            let mut pre = Vec::new();
            let (c, _) = ctx.emit_expr(cond, &mut pre)?;
            flush_pre(&pre, &loop_pad, out);
            let _ = writeln!(out, "{loop_pad}if (!({c})) {{ break; }}");
            emit_branch(ctx, body, ret_ty, indent + 1, out)?;
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::DoWhile { body, cond } => {
            let _ = writeln!(out, "{pad}loop {{");
            let loop_pad = "    ".repeat(indent + 1);
            emit_branch(ctx, body, ret_ty, indent + 1, out)?;
            let mut pre = Vec::new();
            let (c, _) = ctx.emit_expr(cond, &mut pre)?;
            flush_pre(&pre, &loop_pad, out);
            let _ = writeln!(out, "{loop_pad}if (!({c})) {{ break; }}");
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::Switch { expr, cases } => {
            let mut pre = Vec::new();
            let (e, _) = ctx.emit_expr(expr, &mut pre)?;
            flush_pre(&pre, &pad, out);
            let _ = writeln!(out, "{pad}switch ({e}) {{");
            for case in cases {
                let cpad = "    ".repeat(indent + 1);
                match &case.label {
                    Some(lbl) => {
                        let mut lpre = Vec::new();
                        let (l, _) = ctx.emit_expr(lbl, &mut lpre)?;
                        let _ = writeln!(out, "{cpad}case {l}: {{");
                    }
                    None => {
                        let _ = writeln!(out, "{cpad}default: {{");
                    }
                }
                for s in &case.stmts {
                    if matches!(s, Stmt::Break) {
                        continue;
                    }
                    emit_stmt(ctx, s, ret_ty, indent + 2, out)?;
                }
                let _ = writeln!(out, "{cpad}}}");
            }
            if !cases.iter().any(|c| c.label.is_none()) {
                let _ = writeln!(out, "{}default: {{}}", "    ".repeat(indent + 1));
            }
            let _ = writeln!(out, "{pad}}}");
        }
        Stmt::Break => {
            let _ = writeln!(out, "{pad}break;");
        }
        Stmt::Continue => {
            let _ = writeln!(out, "{pad}continue;");
        }
        Stmt::Discard => {
            let _ = writeln!(out, "{pad}discard;");
        }
        Stmt::Return(val) => match val {
            Some(e) => {
                let mut pre = Vec::new();
                let (c, ety) = ctx.emit_expr(e, &mut pre)?;
                flush_pre(&pre, &pad, out);
                let coerced = coerce_expr(&c, &ety, ret_ty);
                let _ = writeln!(out, "{pad}return {coerced};");
            }
            None => {
                let _ = writeln!(out, "{pad}return;");
            }
        },
    }
    Ok(())
}

fn emit_branch(
    ctx: &mut EmitCtx<'_>,
    stmt: &Stmt,
    ret_ty: &GlType,
    indent: usize,
    out: &mut String,
) -> Result<(), String> {
    ctx.push_scope();
    match stmt {
        Stmt::Block(list) => {
            for s in list {
                emit_stmt(ctx, s, ret_ty, indent, out)?;
            }
        }
        other => emit_stmt(ctx, other, ret_ty, indent, out)?,
    }
    ctx.pop_scope();
    Ok(())
}

fn emit_local_var(
    ctx: &mut EmitCtx<'_>,
    decl: &VarDecl,
    pad: &str,
    out: &mut String,
) -> Result<(), String> {
    for d in &decl.declarators {
        let ty = resolve_type(&decl.ty, d.array_size.as_deref(), &ctx.consts);
        let wgsl = unique_local_name(ctx, &d.name);
        if let Some(init) = &d.init {
            let mut pre = Vec::new();
            let (expr_s, ety) = ctx.emit_expr(init, &mut pre)?;
            flush_pre(&pre, pad, out);
            let rhs = coerce_expr(&expr_s, &ety, &ty);
            let _ = writeln!(out, "{pad}var {wgsl}: {} = {rhs};", ty.wgsl_type());
        } else {
            let _ = writeln!(out, "{pad}var {wgsl}: {};", ty.wgsl_type());
        }
        ctx.bind_local(d.name.clone(), VarBinding::Local { wgsl, ty });
    }
    Ok(())
}

fn unique_local_name(ctx: &mut EmitCtx<'_>, gl_name: &str) -> String {
    let base = escape_ident(gl_name);
    // If an outer scope or global already uses the same WGSL name, disambiguate cleanly.
    let shadowed = ctx.scopes.iter().any(|s| {
        s.values()
            .any(|b| matches!(b, VarBinding::Local { wgsl, .. } if wgsl == &base))
    });
    if shadowed {
        ctx.temp_counter += 1;
        format!("{base}_{}", ctx.temp_counter)
    } else {
        base
    }
}

fn emit_expr_stmt(
    ctx: &mut EmitCtx<'_>,
    expr: &Expr,
    pad: &str,
    out: &mut String,
) -> Result<(), String> {
    // Handle standalone increment/decrement and assignments directly without temp noise.
    let mut pre = Vec::new();
    match expr {
        Expr::Assign(_, _, _) => {
            let _ = ctx.emit_expr(expr, &mut pre)?;
            flush_pre(&pre, pad, out);
        }
        Expr::Unary(UnaryOp::PostInc | UnaryOp::PreInc, inner) => {
            let (v, ty) = ctx.emit_expr(inner, &mut pre)?;
            flush_pre(&pre, pad, out);
            let one = match ty {
                GlType::Scalar(Scalar::Int) => "1i",
                GlType::Scalar(Scalar::Uint) => "1u",
                _ => "1.0",
            };
            let _ = writeln!(out, "{pad}{v} = {v} + {one};");
        }
        Expr::Unary(UnaryOp::PostDec | UnaryOp::PreDec, inner) => {
            let (v, ty) = ctx.emit_expr(inner, &mut pre)?;
            flush_pre(&pre, pad, out);
            let one = match ty {
                GlType::Scalar(Scalar::Int) => "1i",
                GlType::Scalar(Scalar::Uint) => "1u",
                _ => "1.0",
            };
            let _ = writeln!(out, "{pad}{v} = {v} - {one};");
        }
        Expr::Comma(list) => {
            for item in list {
                emit_expr_stmt(ctx, item, pad, out)?;
            }
        }
        other => {
            let (code, ty) = ctx.emit_expr(other, &mut pre)?;
            flush_pre(&pre, pad, out);
            if !code.is_empty() {
                if ty == GlType::Void {
                    let _ = writeln!(out, "{pad}{code};");
                } else {
                    let _ = writeln!(out, "{pad}_ = {code};");
                }
            }
        }
    }
    Ok(())
}

fn flush_pre(pre: &[String], pad: &str, out: &mut String) {
    for line in pre {
        let _ = writeln!(out, "{pad}{line}");
    }
}

fn emit_vs_entry(refl: &ProgramReflection, out: &mut String) {
    out.push_str("struct _VerveVsIn {\n");
    out.push_str("    @builtin(vertex_index) _vi: u32,\n");
    out.push_str("    @builtin(instance_index) _ii: u32,\n");
    for a in &refl.attribs {
        let esc = escape_ident(&a.name);
        match a.ty {
            GlType::Mat(cols, rows) => {
                for c in 0..cols {
                    let _ = writeln!(
                        out,
                        "    @location({}) _a_{esc}_{c}: vec{rows}<f32>,",
                        a.location + u32::from(c)
                    );
                }
            }
            _ => {
                let _ = writeln!(
                    out,
                    "    @location({}) _a_{esc}: {},",
                    a.location,
                    a.ty.wgsl_type()
                );
            }
        }
    }
    out.push_str("};\n");

    out.push_str("struct _VerveVsOut {\n");
    out.push_str("    @builtin(position) _pos: vec4<f32>,\n");
    emit_varying_struct_fields(&refl.varyings, out);
    out.push_str("};\n");

    out.push_str("@vertex fn vs_main(_in: _VerveVsIn) -> _VerveVsOut {\n");
    out.push_str("    _verve_vertex_id = i32(_in._vi);\n");
    out.push_str("    _verve_instance_id = i32(_in._ii);\n");
    for a in &refl.attribs {
        let esc = escape_ident(&a.name);
        match a.ty {
            GlType::Mat(cols, rows) => {
                let cols_s: Vec<String> = (0..cols).map(|c| format!("_in._a_{esc}_{c}")).collect();
                let _ = writeln!(
                    out,
                    "    _verve_in_{esc} = mat{cols}x{rows}<f32>({});",
                    cols_s.join(", ")
                );
            }
            _ => {
                let _ = writeln!(out, "    _verve_in_{esc} = _in._a_{esc};");
            }
        }
    }
    out.push_str("    _verve_user_main();\n");
    // OpenGL NDC Z [-1, 1] -> WebGPU [0, 1], plus Y flip controlled by `_verve_u._verve_sys.x`.
    out.push_str("    _verve_pos.z = _verve_pos.z * 0.5 + _verve_pos.w * 0.5;\n");
    out.push_str("    _verve_pos.y = _verve_pos.y * _verve_u._verve_sys.x;\n");
    out.push_str("    var _out: _VerveVsOut;\n");
    out.push_str("    _out._pos = _verve_pos;\n");
    for v in &refl.varyings {
        let esc = escape_ident(&v.name);
        match &v.ty {
            GlType::Array(_, len) => {
                for i in 0..*len {
                    let _ = writeln!(out, "    _out._v_{esc}_{i} = _verve_out_{esc}[{i}];");
                }
            }
            GlType::Mat(cols, _) => {
                for c in 0..*cols {
                    let _ = writeln!(out, "    _out._v_{esc}_{c} = _verve_out_{esc}[{c}];");
                }
            }
            _ => {
                let _ = writeln!(out, "    _out._v_{esc} = _verve_out_{esc};");
            }
        }
    }
    out.push_str("    return _out;\n}\n");
}

fn emit_fs_entry(refl: &ProgramReflection, out: &mut String) {
    out.push_str("struct _VerveFsIn {\n");
    out.push_str("    @builtin(position) _pos: vec4<f32>,\n");
    out.push_str("    @builtin(front_facing) _ff: bool,\n");
    emit_varying_struct_fields(&refl.varyings, out);
    out.push_str("};\n");

    out.push_str("struct _VerveFsOut {\n");
    for o in &refl.frag_outputs {
        let _ = writeln!(
            out,
            "    @location({}) _out_{}: {},",
            o.location,
            o.location,
            o.ty.wgsl_type()
        );
    }
    out.push_str("};\n");

    out.push_str("@fragment fn fs_main(_in: _VerveFsIn) -> _VerveFsOut {\n");
    out.push_str("    let _fy = select(_in._pos.y, _verve_u._verve_sys.y - _in._pos.y, _verve_u._verve_sys.x > 0.0);\n");
    out.push_str("    _verve_frag_coord = vec4<f32>(_in._pos.x, _fy, _in._pos.z, _in._pos.w);\n");
    out.push_str("    _verve_front_facing = _in._ff;\n");
    for v in &refl.varyings {
        let esc = escape_ident(&v.name);
        match &v.ty {
            GlType::Array(_, len) => {
                for i in 0..*len {
                    let _ = writeln!(out, "    _verve_in_{esc}[{i}] = _in._v_{esc}_{i};");
                }
            }
            GlType::Mat(cols, rows) => {
                let cols_s: Vec<String> = (0..*cols).map(|c| format!("_in._v_{esc}_{c}")).collect();
                let _ = writeln!(
                    out,
                    "    _verve_in_{esc} = mat{cols}x{rows}<f32>({});",
                    cols_s.join(", ")
                );
            }
            _ => {
                let _ = writeln!(out, "    _verve_in_{esc} = _in._v_{esc};");
            }
        }
    }
    out.push_str("    _verve_user_main();\n");
    out.push_str("    var _out: _VerveFsOut;\n");
    for o in &refl.frag_outputs {
        let _ = writeln!(
            out,
            "    _out._out_{} = _verve_out_{};",
            o.location, o.location
        );
    }
    out.push_str("    return _out;\n}\n");
}

fn emit_varying_struct_fields(varyings: &[VaryingInfo], out: &mut String) {
    for v in varyings {
        let esc = escape_ident(&v.name);
        let interp = if v.flat { " @interpolate(flat)" } else { "" };
        match &v.ty {
            GlType::Array(inner, len) => {
                for i in 0..*len {
                    let _ = writeln!(
                        out,
                        "    @location({}){interp} _v_{esc}_{i}: {},",
                        v.location + i,
                        inner.wgsl_type()
                    );
                }
            }
            GlType::Mat(cols, rows) => {
                for c in 0..*cols {
                    let _ = writeln!(
                        out,
                        "    @location({}){interp} _v_{esc}_{c}: vec{rows}<f32>,",
                        v.location + u32::from(c)
                    );
                }
            }
            _ => {
                let _ = writeln!(
                    out,
                    "    @location({}){interp} _v_{esc}: {},",
                    v.location,
                    v.ty.wgsl_type()
                );
            }
        }
    }
}
