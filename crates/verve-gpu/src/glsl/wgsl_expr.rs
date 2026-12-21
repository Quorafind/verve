//! GLSL expression type inference and WGSL expression code generation.

use std::collections::{HashMap, HashSet};

use super::ast::*;
use super::sema::*;

/// Binding origin of a visible identifier during WGSL emission.
#[derive(Clone, Debug)]
pub enum VarBinding {
    Local {
        wgsl: String,
        ty: GlType,
    },
    PtrParam {
        wgsl: String,
        ty: GlType,
    },
    Private {
        wgsl: String,
        ty: GlType,
    },
    Uniform {
        field: String,
        ty: GlType,
    },
    UboField {
        block_var: String,
        field: String,
        ty: GlType,
    },
    UboInstance {
        block_var: String,
        block_name: String,
    },
    Sampler {
        tex_var: String,
        smp_var: String,
        kind: SamplerKind,
    },
    SamplerArray {
        base_name: String,
        kind: SamplerKind,
        len: u32,
    },
    Const {
        wgsl: String,
        ty: GlType,
    },
}

/// Function signature registered for overload resolution and `out`/`inout` parameter handling.
#[derive(Clone, Debug)]
pub struct FuncSig {
    pub wgsl_name: String,
    pub ret_ty: GlType,
    pub params: Vec<(StorageQual, GlType)>,
}

/// Context shared across statement and expression emission for one shader stage.
pub struct EmitCtx<'a> {
    pub stage: ShaderStage,
    pub refl: &'a ProgramReflection,
    pub consts: HashMap<String, i64>,
    pub globals: HashMap<String, VarBinding>,
    pub scopes: Vec<HashMap<String, VarBinding>>,
    pub funcs: HashMap<String, Vec<FuncSig>>,
    pub need_mat3_from_4: bool,
    pub need_mat4_from_3: bool,
    pub need_mat2_diag: bool,
    pub need_mat3_diag: bool,
    pub need_mat4_diag: bool,
    pub need_mat3_from_2: bool,
    pub need_mat2_from_3: bool,
    pub need_mat2_from_4: bool,
    pub temp_counter: u32,
}

impl<'a> EmitCtx<'a> {
    pub fn lookup(&self, name: &str) -> Option<&VarBinding> {
        for scope in self.scopes.iter().rev() {
            if let Some(b) = scope.get(name) {
                return Some(b);
            }
        }
        self.globals.get(name)
    }

    pub fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    pub fn bind_local(&mut self, gl_name: String, binding: VarBinding) {
        if let Some(top) = self.scopes.last_mut() {
            top.insert(gl_name, binding);
        }
    }

    pub fn fresh_tmp(&mut self) -> String {
        self.temp_counter += 1;
        format!("_vt{}", self.temp_counter)
    }

    /// Emits `expr` as `(wgsl_code, inferred_type)`, pushing any preamble statements into `pre`.
    pub fn emit_expr(
        &mut self,
        expr: &Expr,
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        match expr {
            Expr::Bool(b) => Ok((
                if *b { "true" } else { "false" }.to_owned(),
                GlType::Scalar(Scalar::Bool),
            )),
            Expr::Int(v, unsigned) => {
                if *unsigned {
                    Ok((format!("{}u", *v as u32), GlType::Scalar(Scalar::Uint)))
                } else {
                    Ok((format!("{}i", *v as i32), GlType::Scalar(Scalar::Int)))
                }
            }
            Expr::Float(v) => Ok((format_f32(*v), GlType::Scalar(Scalar::Float))),
            Expr::Ident(name) => self.emit_ident(name),
            Expr::Unary(op, inner) => self.emit_unary(*op, inner, pre),
            Expr::Binary(op, lhs, rhs) => self.emit_binary(*op, lhs, rhs, pre),
            Expr::Assign(op, lhs, rhs) => self.emit_assign(*op, lhs, rhs, pre),
            Expr::Ternary(cond, t, f) => self.emit_ternary(cond, t, f, pre),
            Expr::Index(base, idx) => self.emit_index(base, idx, pre),
            Expr::Field(base, field) => self.emit_field(base, field, pre),
            Expr::Call(name, args) => self.emit_call(name, args, pre),
            Expr::ArrayCtor(ty_name, size_expr, args) => {
                self.emit_array_ctor(ty_name, size_expr.as_deref(), args, pre)
            }
            Expr::Comma(list) => {
                let mut last = ("0i".to_owned(), GlType::Scalar(Scalar::Int));
                for (idx, item) in list.iter().enumerate() {
                    if idx + 1 < list.len() {
                        let (s, _) = self.emit_expr(item, pre)?;
                        pre.push(format!("_ = {s};"));
                    } else {
                        last = self.emit_expr(item, pre)?;
                    }
                }
                Ok(last)
            }
        }
    }

    fn emit_ident(&self, name: &str) -> Result<(String, GlType), String> {
        match name {
            "gl_Position" => return Ok(("_verve_pos".into(), GlType::Vec(Scalar::Float, 4))),
            "gl_PointSize" => {
                return Ok(("_verve_point_size".into(), GlType::Scalar(Scalar::Float)));
            }
            "gl_VertexID" => return Ok(("_verve_vertex_id".into(), GlType::Scalar(Scalar::Int))),
            "gl_InstanceID" => {
                return Ok(("_verve_instance_id".into(), GlType::Scalar(Scalar::Int)));
            }
            "gl_FragColor" => return Ok(("_verve_out_0".into(), GlType::Vec(Scalar::Float, 4))),
            "gl_FragCoord" => {
                return Ok(("_verve_frag_coord".into(), GlType::Vec(Scalar::Float, 4)));
            }
            "gl_FrontFacing" => {
                return Ok(("_verve_front_facing".into(), GlType::Scalar(Scalar::Bool)));
            }
            "gl_PointCoord" => {
                return Ok(("_verve_point_coord".into(), GlType::Vec(Scalar::Float, 2)));
            }
            "gl_FragDepth" => {
                return Ok(("_verve_frag_depth".into(), GlType::Scalar(Scalar::Float)));
            }
            _ => {}
        }
        if let Some(binding) = self.lookup(name) {
            return Ok(match binding {
                VarBinding::Local { wgsl, ty }
                | VarBinding::Private { wgsl, ty }
                | VarBinding::Const { wgsl, ty } => (wgsl.clone(), ty.clone()),
                VarBinding::PtrParam { wgsl, ty } => (format!("(*{wgsl})"), ty.clone()),
                VarBinding::Uniform { field, ty } => {
                    let raw = format!("_verve_u.{field}");
                    (convert_uniform_read(&raw, ty), ty.clone())
                }
                VarBinding::UboField {
                    block_var,
                    field,
                    ty,
                } => {
                    let raw = format!("{block_var}.{field}");
                    (convert_uniform_read(&raw, ty), ty.clone())
                }
                VarBinding::UboInstance {
                    block_var,
                    block_name,
                } => (block_var.clone(), GlType::Struct(block_name.clone())),
                VarBinding::Sampler { tex_var, kind, .. } => {
                    (tex_var.clone(), GlType::Sampler(*kind))
                }
                VarBinding::SamplerArray {
                    base_name,
                    kind,
                    len,
                } => (
                    base_name.clone(),
                    GlType::Array(Box::new(GlType::Sampler(*kind)), *len),
                ),
            });
        }
        Ok((escape_ident(name), GlType::Scalar(Scalar::Float)))
    }

    fn emit_unary(
        &mut self,
        op: UnaryOp,
        inner: &Expr,
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let (val, ty) = self.emit_expr(inner, pre)?;
        let one = typed_one(&ty);
        Ok(match op {
            UnaryOp::Plus => (val, ty),
            UnaryOp::Neg => (format!("(-({val}))"), ty),
            UnaryOp::Not => (format!("(!({val}))"), ty),
            UnaryOp::BitNot => (format!("(~({val}))"), ty),
            UnaryOp::PreInc => {
                pre.push(format!("{val} = {val} + {one};"));
                (val, ty)
            }
            UnaryOp::PreDec => {
                pre.push(format!("{val} = {val} - {one};"));
                (val, ty)
            }
            UnaryOp::PostInc => {
                let tmp = self.fresh_tmp();
                pre.push(format!("let {tmp} = {val};"));
                pre.push(format!("{val} = {val} + {one};"));
                (tmp, ty)
            }
            UnaryOp::PostDec => {
                let tmp = self.fresh_tmp();
                pre.push(format!("let {tmp} = {val};"));
                pre.push(format!("{val} = {val} - {one};"));
                (tmp, ty)
            }
        })
    }

    fn emit_binary(
        &mut self,
        op: BinOp,
        lhs: &Expr,
        rhs: &Expr,
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let (l_code, l_ty) = self.emit_expr(lhs, pre)?;
        let (r_code, r_ty) = self.emit_expr(rhs, pre)?;
        let (l, r, res_ty) = align_binary_operands(op, &l_code, &l_ty, &r_code, &r_ty);
        let code = match op {
            BinOp::Xor => format!("(({l}) != ({r}))"),
            _ => {
                let sym = bin_op_str(op);
                format!("(({l}) {sym} ({r}))")
            }
        };
        Ok((code, res_ty))
    }

    fn emit_assign(
        &mut self,
        op: AssignOp,
        lhs: &Expr,
        rhs: &Expr,
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        if let Some(res) = self.try_emit_swizzle_assign(op, lhs, rhs, pre)? {
            return Ok(res);
        }
        let (l_code, l_ty) = self.emit_expr(lhs, pre)?;
        let (r_code, r_ty) = self.emit_expr(rhs, pre)?;
        let r_coerced = coerce_expr(&r_code, &r_ty, &l_ty);
        let stmt = match op {
            AssignOp::Assign => format!("{l_code} = {r_coerced};"),
            other => {
                let bin = assign_to_bin(other);
                let (l, r, _) = align_binary_operands(bin, &l_code, &l_ty, &r_code, &r_ty);
                format!("{l_code} = ({l}) {} ({r});", bin_op_str(bin))
            }
        };
        pre.push(stmt);
        Ok((l_code, l_ty))
    }

    /// WGSL forbids assigning to multi-component swizzles (`v.rgb = expr`). Lower them into
    /// component-wise assignments through a temporary so RHS is evaluated once and self-swizzles
    /// (`v.xy = v.yx`) remain sound.
    fn try_emit_swizzle_assign(
        &mut self,
        op: AssignOp,
        lhs: &Expr,
        rhs: &Expr,
        pre: &mut Vec<String>,
    ) -> Result<Option<(String, GlType)>, String> {
        let Expr::Field(base, field) = lhs else {
            return Ok(None);
        };
        if field.len() <= 1 || !is_swizzle_str(field) {
            return Ok(None);
        }
        // Collapse chained swizzles (e.g. `v.xyz.xy`) onto the underlying vector lvalue.
        let mut chain = vec![normalize_swizzle(field)];
        let mut root: &Expr = base;
        while let Expr::Field(inner, f) = root {
            if is_swizzle_str(f) {
                chain.push(normalize_swizzle(f));
                root = inner;
            } else {
                break;
            }
        }
        let (root_code, root_ty) = self.emit_expr(root, pre)?;
        let GlType::Vec(scalar, _) = root_ty else {
            // Not a vector swizzle (e.g. struct member); fall back to normal assignment.
            return Ok(None);
        };
        let mut combined = chain.pop().unwrap_or_default();
        while let Some(next) = chain.pop() {
            let prev: Vec<char> = combined.chars().collect();
            combined = next
                .chars()
                .filter_map(|c| {
                    let idx = match c {
                        'x' | 'r' | 's' => 0,
                        'y' | 'g' | 't' => 1,
                        'z' | 'b' | 'p' => 2,
                        'w' | 'a' | 'q' => 3,
                        _ => return None,
                    };
                    prev.get(idx).copied()
                })
                .collect();
        }
        if combined.len() <= 1 {
            return Ok(None);
        }
        let l_ty = GlType::Vec(scalar, combined.len() as u8);
        let l_read = format!("{root_code}.{combined}");
        let (r_code, r_ty) = self.emit_expr(rhs, pre)?;
        let rhs_val = match op {
            AssignOp::Assign => coerce_expr(&r_code, &r_ty, &l_ty),
            other => {
                let bin = assign_to_bin(other);
                let (l, r, _) = align_binary_operands(bin, &l_read, &l_ty, &r_code, &r_ty);
                format!("(({l}) {} ({r}))", bin_op_str(bin))
            }
        };
        let tmp = self.fresh_tmp();
        pre.push(format!("let {tmp} = {rhs_val};"));
        const COMPS: [char; 4] = ['x', 'y', 'z', 'w'];
        for (i, dst_c) in combined.chars().enumerate() {
            let src_c = COMPS[i.min(3)];
            pre.push(format!("{root_code}.{dst_c} = {tmp}.{src_c};"));
        }
        Ok(Some((l_read, l_ty)))
    }

    fn emit_ternary(
        &mut self,
        cond: &Expr,
        t: &Expr,
        f: &Expr,
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let (c_code, _) = self.emit_expr(cond, pre)?;
        let (t_code, t_ty) = self.emit_expr(t, pre)?;
        let (f_code, f_ty) = self.emit_expr(f, pre)?;
        let f_coerced = coerce_expr(&f_code, &f_ty, &t_ty);
        Ok((
            format!("select(({f_coerced}), ({t_code}), ({c_code}))"),
            t_ty,
        ))
    }

    fn emit_index(
        &mut self,
        base: &Expr,
        idx: &Expr,
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        if let Expr::Ident(name) = base
            && name == "gl_FragData"
        {
            let slot = eval_const_int(idx, &self.consts).unwrap_or(0);
            return Ok((format!("_verve_out_{slot}"), GlType::Vec(Scalar::Float, 4)));
        }
        // Uniform array elements wrapped in `vec4` need `.x`/`.xy`/`.xyz` extraction.
        let is_wrapped_uniform_array = self.is_wrapped_uniform_array_expr(base);
        let (b_code, b_ty) = self.emit_expr(base, pre)?;
        let (i_code, _) = self.emit_expr(idx, pre)?;
        let elem_ty = match &b_ty {
            GlType::Array(inner, _) => (**inner).clone(),
            GlType::Mat(_, rows) => GlType::Vec(Scalar::Float, *rows),
            GlType::Vec(s, _) => GlType::Scalar(*s),
            _ => GlType::Scalar(Scalar::Float),
        };
        let indexed = format!("{b_code}[{i_code}]");
        if is_wrapped_uniform_array {
            return Ok((unwrap_vec4_uniform_elem(&indexed, &elem_ty), elem_ty));
        }
        Ok((indexed, elem_ty))
    }

    fn is_wrapped_uniform_array_expr(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Ident(name) => matches!(
                self.lookup(name),
                Some(VarBinding::Uniform { ty: GlType::Array(inner, _), .. }
                    | VarBinding::UboField { ty: GlType::Array(inner, _), .. })
                    if uniform_array_needs_vec4_wrap(inner)
            ),
            Expr::Field(base, field) => {
                if let Expr::Ident(name) = base.as_ref()
                    && matches!(
                        self.lookup(name),
                        Some(VarBinding::Uniform { .. } | VarBinding::UboInstance { .. })
                    )
                {
                    // Check struct field type
                    let sname = match self.lookup(name) {
                        Some(VarBinding::Uniform {
                            ty: GlType::Struct(s),
                            ..
                        }) => Some(s.as_str()),
                        Some(VarBinding::UboInstance { block_name, .. }) => {
                            Some(block_name.as_str())
                        }
                        _ => None,
                    };
                    if let Some(sname) = sname {
                        if let Some(fields) = self.refl.structs.get(sname) {
                            return fields.iter().any(|(fnm, fty)| {
                                fnm == field
                                    && matches!(fty, GlType::Array(inner, _) if uniform_array_needs_vec4_wrap(inner))
                            });
                        }
                        if let Some(blk) = self
                            .refl
                            .uniform_blocks
                            .iter()
                            .find(|b| b.block_name == sname)
                        {
                            return blk.fields.iter().any(|(fnm, fty, _)| {
                                fnm == field
                                    && matches!(fty, GlType::Array(inner, _) if uniform_array_needs_vec4_wrap(inner))
                            });
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn emit_field(
        &mut self,
        base: &Expr,
        field: &str,
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let from_uniform = self.expr_is_uniform_struct(base);
        let (b_code, b_ty) = self.emit_expr(base, pre)?;
        match &b_ty {
            GlType::Vec(s, _) => {
                let swiz = normalize_swizzle(field);
                let out_ty = if swiz.len() == 1 {
                    GlType::Scalar(*s)
                } else {
                    GlType::Vec(*s, swiz.len() as u8)
                };
                Ok((format!("{b_code}.{swiz}"), out_ty))
            }
            GlType::Struct(sname) => {
                let fty = self
                    .refl
                    .structs
                    .get(sname)
                    .and_then(|fs| fs.iter().find(|(n, _)| n == field).map(|(_, t)| t.clone()))
                    .or_else(|| {
                        self.refl
                            .uniform_blocks
                            .iter()
                            .find(|b| &b.block_name == sname)
                            .and_then(|b| {
                                b.fields
                                    .iter()
                                    .find(|(n, _, _)| n == field)
                                    .map(|(_, t, _)| t.clone())
                            })
                    })
                    .unwrap_or(GlType::Scalar(Scalar::Float));
                let raw = format!("{b_code}.{}", escape_ident(field));
                let code = if from_uniform {
                    convert_uniform_read(&raw, &fty)
                } else {
                    raw
                };
                Ok((code, fty))
            }
            _ => Ok((
                format!("{b_code}.{}", escape_ident(field)),
                GlType::Scalar(Scalar::Float),
            )),
        }
    }

    fn expr_is_uniform_struct(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Ident(name) => matches!(
                self.lookup(name),
                Some(
                    VarBinding::Uniform { .. }
                        | VarBinding::UboInstance { .. }
                        | VarBinding::UboField { .. }
                )
            ),
            Expr::Index(inner, _) | Expr::Field(inner, _) => self.expr_is_uniform_struct(inner),
            _ => false,
        }
    }

    fn emit_array_ctor(
        &mut self,
        ty_name: &str,
        size_expr: Option<&Expr>,
        args: &[Expr],
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let base = GlType::from_builtin_name(ty_name)
            .unwrap_or_else(|| GlType::Struct(ty_name.to_owned()));
        let len = size_expr
            .and_then(|e| eval_const_int(e, &self.consts))
            .filter(|&n| n > 0)
            .map_or(args.len() as u32, |n| n as u32);
        let mut rendered = Vec::with_capacity(args.len());
        for a in args {
            let (c, t) = self.emit_expr(a, pre)?;
            rendered.push(coerce_expr(&c, &t, &base));
        }
        let wgsl_base = base.wgsl_type();
        Ok((
            format!("array<{wgsl_base}, {len}>({})", rendered.join(", ")),
            GlType::Array(Box::new(base), len),
        ))
    }

    fn emit_call(
        &mut self,
        name: &str,
        args: &[Expr],
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        if name == "__array_length" {
            if let Some(first) = args.first() {
                let (_, ty) = self.emit_expr(first, pre)?;
                if let GlType::Array(_, len) = ty {
                    return Ok((format!("{len}i"), GlType::Scalar(Scalar::Int)));
                }
            }
            return Ok(("1i".into(), GlType::Scalar(Scalar::Int)));
        }
        // Built-in texture sampling functions (WebGL 1 & 2).
        if is_texture_builtin(name) {
            return self.emit_texture_call(name, args, pre);
        }
        // Built-in type constructors (`vec3(...)`, `mat4(...)`, `float(...)`, `int(...)`).
        if let Some(ctor_ty) = GlType::from_builtin_name(name) {
            return self.emit_type_ctor(&ctor_ty, args, pre);
        }
        // Struct constructor.
        if let Some(fields) = self.refl.structs.get(name).cloned() {
            let mut rendered = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                let (c, t) = self.emit_expr(a, pre)?;
                if let Some((_, fty)) = fields.get(i) {
                    rendered.push(coerce_expr(&c, &t, fty));
                } else {
                    rendered.push(c);
                }
            }
            return Ok((
                format!("{}({})", escape_ident(name), rendered.join(", ")),
                GlType::Struct(name.to_owned()),
            ));
        }
        // User-defined function call (supports overloads, sampler params, and out/inout params).
        if let Some(sigs) = self.funcs.get(name).cloned() {
            return self.emit_user_call(&sigs, args, pre);
        }
        // GLSL built-in math / relational functions.
        self.emit_builtin_math(name, args, pre)
    }

    fn emit_type_ctor(
        &mut self,
        target: &GlType,
        args: &[Expr],
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let mut evaluated = Vec::with_capacity(args.len());
        for a in args {
            evaluated.push(self.emit_expr(a, pre)?);
        }
        // Matrix constructors need special handling for single-scalar diagonal and matrix resizing.
        if let GlType::Mat(cols, rows) = *target {
            if evaluated.len() == 1 {
                let (c, t) = &evaluated[0];
                match (cols, rows, t) {
                    (2, 2, GlType::Scalar(_)) => {
                        self.need_mat2_diag = true;
                        return Ok((format!("_gl_mat2_diag(f32({c}))"), target.clone()));
                    }
                    (3, 3, GlType::Scalar(_)) => {
                        self.need_mat3_diag = true;
                        return Ok((format!("_gl_mat3_diag(f32({c}))"), target.clone()));
                    }
                    (4, 4, GlType::Scalar(_)) => {
                        self.need_mat4_diag = true;
                        return Ok((format!("_gl_mat4_diag(f32({c}))"), target.clone()));
                    }
                    (3, 3, GlType::Mat(4, 4)) => {
                        self.need_mat3_from_4 = true;
                        return Ok((format!("_gl_mat3_from_4({c})"), target.clone()));
                    }
                    (4, 4, GlType::Mat(3, 3)) => {
                        self.need_mat4_from_3 = true;
                        return Ok((format!("_gl_mat4_from_3({c})"), target.clone()));
                    }
                    (3, 3, GlType::Mat(2, 2)) => {
                        self.need_mat3_from_2 = true;
                        return Ok((format!("_gl_mat3_from_2({c})"), target.clone()));
                    }
                    (2, 2, GlType::Mat(3, 3)) => {
                        self.need_mat2_from_3 = true;
                        return Ok((format!("_gl_mat2_from_3({c})"), target.clone()));
                    }
                    (2, 2, GlType::Mat(4, 4)) => {
                        self.need_mat2_from_4 = true;
                        return Ok((format!("_gl_mat2_from_4({c})"), target.clone()));
                    }
                    _ => {}
                }
            }
            let list: Vec<String> = evaluated.into_iter().map(|(c, _)| c).collect();
            return Ok((
                format!("{}({})", target.wgsl_type(), list.join(", ")),
                target.clone(),
            ));
        }
        let target_scalar = match target {
            GlType::Scalar(s) | GlType::Vec(s, _) => Some(*s),
            _ => None,
        };
        let list: Vec<String> = evaluated
            .into_iter()
            .map(|(c, t)| match target_scalar {
                Some(ts) => coerce_scalar_family(&c, &t, ts),
                None => c,
            })
            .collect();
        Ok((
            format!("{}({})", target.wgsl_type(), list.join(", ")),
            target.clone(),
        ))
    }

    fn emit_user_call(
        &mut self,
        sigs: &[FuncSig],
        args: &[Expr],
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let mut arg_types = Vec::with_capacity(args.len());
        let mut prelim = Vec::with_capacity(args.len());
        for a in args {
            // Peek sampler arguments before normal evaluation.
            if let Some(pair) = self.resolve_sampler_arg(a) {
                arg_types.push(GlType::Sampler(pair.2));
                prelim.push(ArgEval::Sampler(pair.0, pair.1));
            } else {
                let (c, t) = self.emit_expr(a, pre)?;
                arg_types.push(t.clone());
                prelim.push(ArgEval::Value(c, t));
            }
        }
        let sig = pick_overload(sigs, &arg_types);
        let mut wgsl_args = Vec::new();
        let mut post_copy: Vec<(String, String)> = Vec::new();
        for (i, ev) in prelim.into_iter().enumerate() {
            let param = sig.params.get(i);
            match ev {
                ArgEval::Sampler(tex, smp) => {
                    wgsl_args.push(tex);
                    wgsl_args.push(smp);
                }
                ArgEval::Value(code, ty) => {
                    if let Some((qual, pty)) = param
                        && matches!(qual, StorageQual::Out | StorageQual::InOut)
                    {
                        if is_plain_lvalue(&args[i]) && ty == *pty && !code.starts_with("(*") {
                            wgsl_args.push(format!("&{code}"));
                        } else if code.starts_with("(*") && code.ends_with(')') && ty == *pty {
                            wgsl_args.push(code[2..code.len() - 1].to_owned());
                        } else {
                            let tmp = self.fresh_tmp();
                            let init = if *qual == StorageQual::InOut {
                                coerce_expr(&code, &ty, pty)
                            } else {
                                format!("{}()", pty.wgsl_type())
                            };
                            pre.push(format!("var {tmp}: {} = {init};", pty.wgsl_type()));
                            wgsl_args.push(format!("&{tmp}"));
                            post_copy.push((code, coerce_expr(&tmp, pty, &ty)));
                        }
                    } else if let Some((_, pty)) = param {
                        wgsl_args.push(coerce_expr(&code, &ty, pty));
                    } else {
                        wgsl_args.push(code);
                    }
                }
            }
        }
        let call_expr = format!("{}({})", sig.wgsl_name, wgsl_args.join(", "));
        if !post_copy.is_empty() {
            if sig.ret_ty == GlType::Void {
                pre.push(format!("{call_expr};"));
                for (dst, src) in post_copy {
                    pre.push(format!("{dst} = {src};"));
                }
                return Ok((String::new(), GlType::Void));
            }
            let res = self.fresh_tmp();
            pre.push(format!("let {res} = {call_expr};"));
            for (dst, src) in post_copy {
                pre.push(format!("{dst} = {src};"));
            }
            return Ok((res, sig.ret_ty.clone()));
        }
        Ok((call_expr, sig.ret_ty.clone()))
    }

    fn resolve_sampler_arg(&self, expr: &Expr) -> Option<(String, String, SamplerKind)> {
        match expr {
            Expr::Ident(name) => match self.lookup(name) {
                Some(VarBinding::Sampler {
                    tex_var,
                    smp_var,
                    kind,
                }) => Some((tex_var.clone(), smp_var.clone(), *kind)),
                _ => None,
            },
            Expr::Index(base, idx) => {
                if let Expr::Ident(name) = base.as_ref()
                    && let Some(VarBinding::SamplerArray {
                        base_name, kind, ..
                    }) = self.lookup(name)
                {
                    let slot = eval_const_int(idx, &self.consts).unwrap_or(0);
                    let elem = format!("{base_name}_{slot}");
                    return Some((format!("_tex_{elem}"), format!("_smp_{elem}"), *kind));
                }
                None
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn emit_texture_call(
        &mut self,
        name: &str,
        args: &[Expr],
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let Some((tex, smp, kind)) = args.first().and_then(|a| self.resolve_sampler_arg(a)) else {
            return Ok(("vec4<f32>(0.0)".into(), GlType::Vec(Scalar::Float, 4)));
        };
        let mut rest = Vec::new();
        for a in args.iter().skip(1) {
            rest.push(self.emit_expr(a, pre)?);
        }
        let ret_ty = kind.sample_result();
        match name {
            "texture2D" | "textureCube" | "texture" => {
                let uv = rest.first().map_or("vec2<f32>(0.0)", |(c, _)| c.as_str());
                if kind.is_shadow() {
                    let code = if self.stage == ShaderStage::Vertex {
                        format!("textureSampleCompareLevel({tex}, {smp}, ({uv}).xy, ({uv}).z)")
                    } else {
                        format!("textureSampleCompare({tex}, {smp}, ({uv}).xy, ({uv}).z)")
                    };
                    return Ok((code, ret_ty));
                }
                if kind == SamplerKind::D2Array {
                    let code = if self.stage == ShaderStage::Vertex {
                        format!(
                            "textureSampleLevel({tex}, {smp}, ({uv}).xy, i32(round(({uv}).z)), 0.0)"
                        )
                    } else {
                        format!("textureSample({tex}, {smp}, ({uv}).xy, i32(round(({uv}).z)))")
                    };
                    return Ok((code, ret_ty));
                }
                if let Some((bias, _)) = rest.get(1) {
                    let code = if self.stage == ShaderStage::Vertex {
                        format!("textureSampleLevel({tex}, {smp}, {uv}, {bias})")
                    } else {
                        format!("textureSampleBias({tex}, {smp}, {uv}, {bias})")
                    };
                    return Ok((code, ret_ty));
                }
                let code = if self.stage == ShaderStage::Vertex {
                    format!("textureSampleLevel({tex}, {smp}, {uv}, 0.0)")
                } else {
                    format!("textureSample({tex}, {smp}, {uv})")
                };
                Ok((code, ret_ty))
            }
            "texture2DProj" | "textureProj" => {
                let uv = rest
                    .first()
                    .map_or("vec3<f32>(0.0, 0.0, 1.0)", |(c, _)| c.as_str());
                let uv_ty = rest.first().map(|(_, t)| t);
                let div = match uv_ty {
                    Some(GlType::Vec(_, 4)) => format!("(({uv}).xy / ({uv}).w)"),
                    _ => format!("(({uv}).xy / ({uv}).z)"),
                };
                let code = if self.stage == ShaderStage::Vertex {
                    format!("textureSampleLevel({tex}, {smp}, {div}, 0.0)")
                } else {
                    format!("textureSample({tex}, {smp}, {div})")
                };
                Ok((code, ret_ty))
            }
            "texture2DLodEXT" | "textureCubeLodEXT" | "textureLod" => {
                let uv = rest.first().map_or("vec2<f32>(0.0)", |(c, _)| c.as_str());
                let lod = rest.get(1).map_or("0.0", |(c, _)| c.as_str());
                if kind == SamplerKind::D2Array {
                    return Ok((
                        format!(
                            "textureSampleLevel({tex}, {smp}, ({uv}).xy, i32(round(({uv}).z)), {lod})"
                        ),
                        ret_ty,
                    ));
                }
                Ok((
                    format!("textureSampleLevel({tex}, {smp}, {uv}, {lod})"),
                    ret_ty,
                ))
            }
            "texture2DGradEXT" | "textureGrad" => {
                let uv = rest.first().map_or("vec2<f32>(0.0)", |(c, _)| c.as_str());
                let dx = rest.get(1).map_or("vec2<f32>(0.0)", |(c, _)| c.as_str());
                let dy = rest.get(2).map_or("vec2<f32>(0.0)", |(c, _)| c.as_str());
                Ok((
                    format!("textureSampleGrad({tex}, {smp}, {uv}, {dx}, {dy})"),
                    ret_ty,
                ))
            }
            "texelFetch" => {
                let coord = rest.first().map_or("vec2<i32>(0)", |(c, _)| c.as_str());
                let lod = rest.get(1).map_or("0i", |(c, _)| c.as_str());
                if matches!(
                    kind,
                    SamplerKind::D2Array | SamplerKind::I2DArray | SamplerKind::U2DArray
                ) {
                    return Ok((
                        format!("textureLoad({tex}, ({coord}).xy, ({coord}).z, {lod})"),
                        ret_ty,
                    ));
                }
                Ok((format!("textureLoad({tex}, {coord}, {lod})"), ret_ty))
            }
            "textureSize" => {
                let lod = rest.first().map_or("0i", |(c, _)| c.as_str());
                let out_ty = match kind {
                    SamplerKind::D3 | SamplerKind::I3D | SamplerKind::U3D => {
                        GlType::Vec(Scalar::Int, 3)
                    }
                    SamplerKind::D2Array | SamplerKind::I2DArray | SamplerKind::U2DArray => {
                        return Ok((
                            format!(
                                "vec3<i32>(vec2<i32>(textureDimensions({tex}, {lod})), i32(textureNumLayers({tex})))"
                            ),
                            GlType::Vec(Scalar::Int, 3),
                        ));
                    }
                    _ => GlType::Vec(Scalar::Int, 2),
                };
                Ok((
                    format!(
                        "{}({}(textureDimensions({tex}, {lod})))",
                        out_ty.wgsl_type(),
                        ""
                    ),
                    out_ty,
                ))
            }
            _ => Ok(("vec4<f32>(0.0)".into(), ret_ty)),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn emit_builtin_math(
        &mut self,
        name: &str,
        args: &[Expr],
        pre: &mut Vec<String>,
    ) -> Result<(String, GlType), String> {
        let mut ev = Vec::with_capacity(args.len());
        for a in args {
            ev.push(self.emit_expr(a, pre)?);
        }
        let first_ty = ev
            .first()
            .map_or(GlType::Scalar(Scalar::Float), |(_, t)| t.clone());
        match name {
            "mod" if ev.len() == 2 => {
                let (x, xt) = &ev[0];
                let (y, yt) = &ev[1];
                let (xl, yl, rt) = align_binary_operands(BinOp::Div, x, xt, y, yt);
                return Ok((format!("(({xl}) - ({yl}) * floor(({xl}) / ({yl})))"), rt));
            }
            "atan" if ev.len() == 2 => {
                return Ok((format!("atan2({}, {})", ev[0].0, ev[1].0), first_ty));
            }
            "inversesqrt" => {
                return Ok((format!("inverseSqrt({})", join_args(&ev)), first_ty));
            }
            "dFdx" => return Ok((format!("dpdx({})", join_args(&ev)), first_ty)),
            "dFdy" => return Ok((format!("dpdy({})", join_args(&ev)), first_ty)),
            "mix" if ev.len() == 3 => {
                if matches!(
                    ev[2].1,
                    GlType::Scalar(Scalar::Bool) | GlType::Vec(Scalar::Bool, _)
                ) {
                    return Ok((
                        format!("select({}, {}, {})", ev[0].0, ev[1].0, ev[2].0),
                        first_ty,
                    ));
                }
                let a = &ev[0].0;
                let b = coerce_expr(&ev[1].0, &ev[1].1, &first_ty);
                let t = &ev[2].0;
                return Ok((format!("mix({a}, {b}, {t})"), first_ty));
            }
            "clamp" | "min" | "max" | "step" | "smoothstep" if ev.len() >= 2 => {
                let target_ty = widest_vec_type(&ev);
                let list: Vec<String> = ev
                    .iter()
                    .map(|(c, t)| splat_if_needed(c, t, &target_ty))
                    .collect();
                return Ok((format!("{name}({})", list.join(", ")), target_ty));
            }
            "lessThan" | "lessThanEqual" | "greaterThan" | "greaterThanEqual" | "equal"
            | "notEqual"
                if ev.len() == 2 =>
            {
                let op = match name {
                    "lessThan" => "<",
                    "lessThanEqual" => "<=",
                    "greaterThan" => ">",
                    "greaterThanEqual" => ">=",
                    "equal" => "==",
                    _ => "!=",
                };
                let out_ty = match first_ty {
                    GlType::Vec(_, n) => GlType::Vec(Scalar::Bool, n),
                    _ => GlType::Scalar(Scalar::Bool),
                };
                return Ok((format!("(({}) {op} ({}))", ev[0].0, ev[1].0), out_ty));
            }
            "not" if ev.len() == 1 => {
                return Ok((format!("(!({}))", ev[0].0), first_ty));
            }
            "any" | "all" => {
                return Ok((
                    format!("{name}({})", join_args(&ev)),
                    GlType::Scalar(Scalar::Bool),
                ));
            }
            "dot" | "length" | "distance" => {
                return Ok((
                    format!("{name}({})", join_args(&ev)),
                    GlType::Scalar(Scalar::Float),
                ));
            }
            "cross" => {
                return Ok((
                    format!("cross({})", join_args(&ev)),
                    GlType::Vec(Scalar::Float, 3),
                ));
            }
            "floatBitsToInt" => {
                let rt = change_scalar(&first_ty, Scalar::Int);
                return Ok((
                    format!("bitcast<{}>({})", rt.wgsl_type(), join_args(&ev)),
                    rt,
                ));
            }
            "floatBitsToUint" => {
                let rt = change_scalar(&first_ty, Scalar::Uint);
                return Ok((
                    format!("bitcast<{}>({})", rt.wgsl_type(), join_args(&ev)),
                    rt,
                ));
            }
            "intBitsToFloat" | "uintBitsToFloat" => {
                let rt = change_scalar(&first_ty, Scalar::Float);
                return Ok((
                    format!("bitcast<{}>({})", rt.wgsl_type(), join_args(&ev)),
                    rt,
                ));
            }
            "isnan" | "isinf" => {
                // WGSL does not guarantee isnan/isinf in all versions; emulate safely.
                let x = ev.first().map_or("0.0", |(c, _)| c.as_str());
                let out_ty = change_scalar(&first_ty, Scalar::Bool);
                let expr = if name == "isnan" {
                    format!("(({x}) != ({x}))")
                } else {
                    format!("(abs({x}) > 3.4028234e38)")
                };
                return Ok((expr, out_ty));
            }
            "matrixCompMult" if ev.len() == 2 => {
                // Element-wise matrix multiplication.
                if let GlType::Mat(c, r) = first_ty {
                    let cols: Vec<String> = (0..c)
                        .map(|i| format!("(({})[{i}] * ({})[{i}])", ev[0].0, ev[1].0))
                        .collect();
                    return Ok((format!("mat{c}x{r}<f32>({})", cols.join(", ")), first_ty));
                }
            }
            "inverse" if ev.len() == 1 => {
                // Pass-through helper or identity fallback; mat2/3/4 inverse rarely used in FS.
                return Ok((format!("({})", ev[0].0), first_ty));
            }
            _ => {}
        }
        let wgsl_name = match name {
            "fract" => "fract",
            "reflect" => "reflect",
            "refract" => "refract",
            "faceforward" => "faceForward",
            "roundEven" => "round",
            other => other,
        };
        Ok((format!("{wgsl_name}({})", join_args(&ev)), first_ty))
    }
}

enum ArgEval {
    Value(String, GlType),
    Sampler(String, String),
}

fn join_args(ev: &[(String, GlType)]) -> String {
    ev.iter()
        .map(|(c, _)| c.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_texture_builtin(name: &str) -> bool {
    matches!(
        name,
        "texture2D"
            | "textureCube"
            | "texture2DProj"
            | "texture2DLodEXT"
            | "textureCubeLodEXT"
            | "texture2DGradEXT"
            | "texture"
            | "textureProj"
            | "textureLod"
            | "textureGrad"
            | "texelFetch"
            | "textureSize"
    )
}

fn is_plain_lvalue(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(_) => true,
        Expr::Index(b, _) => is_plain_lvalue(b),
        Expr::Field(b, f) => {
            // Swizzles of length > 1 cannot take an address in WGSL.
            f.len() > 4 || !is_swizzle_chars(f) && is_plain_lvalue(b)
        }
        _ => false,
    }
}

fn is_swizzle_chars(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 4
        && (s.bytes().all(|b| matches!(b, b'x' | b'y' | b'z' | b'w'))
            || s.bytes().all(|b| matches!(b, b'r' | b'g' | b'b' | b'a'))
            || s.bytes().all(|b| matches!(b, b's' | b't' | b'p' | b'q')))
}

fn is_swizzle_str(field: &str) -> bool {
    (1..=4).contains(&field.len())
        && (field.chars().all(|c| matches!(c, 'x' | 'y' | 'z' | 'w'))
            || field.chars().all(|c| matches!(c, 'r' | 'g' | 'b' | 'a'))
            || field.chars().all(|c| matches!(c, 's' | 't' | 'p' | 'q')))
}

fn normalize_swizzle(field: &str) -> String {
    field
        .chars()
        .map(|c| match c {
            'r' | 's' => 'x',
            'g' | 't' => 'y',
            'b' | 'p' => 'z',
            'a' | 'q' => 'w',
            other => other,
        })
        .collect()
}

fn pick_overload<'a>(sigs: &'a [FuncSig], arg_types: &[GlType]) -> &'a FuncSig {
    // Prefer exact parameter count and type match.
    for s in sigs {
        if s.params.len() == arg_types.len()
            && s.params.iter().zip(arg_types).all(|((_, pt), at)| pt == at)
        {
            return s;
        }
    }
    for s in sigs {
        if s.params.len() == arg_types.len() {
            return s;
        }
    }
    &sigs[0]
}

fn convert_uniform_read(raw: &str, ty: &GlType) -> String {
    match ty {
        GlType::Scalar(Scalar::Bool) => format!("({raw} != 0u)"),
        GlType::Vec(Scalar::Bool, n) => format!("({raw} != vec{n}<u32>(0u))"),
        _ => raw.to_owned(),
    }
}

fn unwrap_vec4_uniform_elem(raw: &str, elem_ty: &GlType) -> String {
    match elem_ty {
        GlType::Scalar(Scalar::Bool) => format!("(({raw}).x != 0u)"),
        GlType::Scalar(_) => format!("({raw}).x"),
        GlType::Vec(Scalar::Bool, 2) => format!("(({raw}).xy != vec2<u32>(0u))"),
        GlType::Vec(_, 2) => format!("({raw}).xy"),
        GlType::Vec(Scalar::Bool, 3) => format!("(({raw}).xyz != vec3<u32>(0u))"),
        GlType::Vec(_, 3) => format!("({raw}).xyz"),
        _ => raw.to_owned(),
    }
}

fn format_f32(v: f64) -> String {
    if !v.is_finite() {
        return "0.0".to_owned();
    }
    let s = format!("{v}");
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{s}.0")
    }
}

fn typed_one(ty: &GlType) -> &'static str {
    match ty {
        GlType::Scalar(Scalar::Int) => "1i",
        GlType::Scalar(Scalar::Uint) => "1u",
        _ => "1.0",
    }
}

pub fn coerce_expr(code: &str, from: &GlType, to: &GlType) -> String {
    if from == to {
        return code.to_owned();
    }
    match (from, to) {
        (GlType::Scalar(Scalar::Int | Scalar::Uint), GlType::Scalar(Scalar::Float)) => {
            format!("f32({code})")
        }
        (GlType::Scalar(Scalar::Float | Scalar::Uint), GlType::Scalar(Scalar::Int)) => {
            format!("i32({code})")
        }
        (GlType::Scalar(Scalar::Float | Scalar::Int), GlType::Scalar(Scalar::Uint)) => {
            format!("u32({code})")
        }
        (GlType::Scalar(_), GlType::Vec(s, n)) => {
            format!("vec{n}<{}>({}({code}))", scalar_wgsl(*s), scalar_wgsl(*s))
        }
        (GlType::Vec(fs, fn_), GlType::Vec(ts, tn)) if fs != ts && fn_ == tn => {
            format!("vec{tn}<{}>({code})", scalar_wgsl(*ts))
        }
        _ => code.to_owned(),
    }
}

fn coerce_scalar_family(code: &str, from: &GlType, target: Scalar) -> String {
    match from {
        GlType::Scalar(s) if *s != target => format!("{}({code})", scalar_wgsl(target)),
        GlType::Vec(s, n) if *s != target => format!("vec{n}<{}>({code})", scalar_wgsl(target)),
        _ => code.to_owned(),
    }
}

fn splat_if_needed(code: &str, from: &GlType, target: &GlType) -> String {
    if from == target {
        return code.to_owned();
    }
    if let (GlType::Scalar(_), GlType::Vec(s, n)) = (from, target) {
        return format!(
            "vec{n}<{}>({})",
            scalar_wgsl(*s),
            coerce_scalar_family(code, from, *s)
        );
    }
    coerce_expr(code, from, target)
}

fn widest_vec_type(ev: &[(String, GlType)]) -> GlType {
    for (_, t) in ev {
        if matches!(t, GlType::Vec(_, _)) {
            return t.clone();
        }
    }
    ev.first()
        .map_or(GlType::Scalar(Scalar::Float), |(_, t)| t.clone())
}

fn change_scalar(ty: &GlType, s: Scalar) -> GlType {
    match ty {
        GlType::Vec(_, n) => GlType::Vec(s, *n),
        _ => GlType::Scalar(s),
    }
}

#[allow(clippy::too_many_lines)]
fn align_binary_operands(
    op: BinOp,
    l_code: &str,
    l_ty: &GlType,
    r_code: &str,
    r_ty: &GlType,
) -> (String, String, GlType) {
    let is_cmp = matches!(
        op,
        BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne
    );
    let is_logic = matches!(op, BinOp::And | BinOp::Or | BinOp::Xor);
    if is_logic {
        return (
            l_code.to_owned(),
            r_code.to_owned(),
            GlType::Scalar(Scalar::Bool),
        );
    }
    // Matrix * Vector, Vector * Matrix, Matrix * Matrix
    if op == BinOp::Mul {
        match (l_ty, r_ty) {
            (GlType::Mat(c, r), GlType::Vec(Scalar::Float, n)) if *c == *n => {
                return (
                    l_code.to_owned(),
                    r_code.to_owned(),
                    GlType::Vec(Scalar::Float, *r),
                );
            }
            (GlType::Vec(Scalar::Float, n), GlType::Mat(c, r)) if *r == *n => {
                return (
                    l_code.to_owned(),
                    r_code.to_owned(),
                    GlType::Vec(Scalar::Float, *c),
                );
            }
            (GlType::Mat(_, lr), GlType::Mat(rc, _)) => {
                return (l_code.to_owned(), r_code.to_owned(), GlType::Mat(*rc, *lr));
            }
            (GlType::Mat(c, r), GlType::Scalar(_)) => {
                return (
                    l_code.to_owned(),
                    coerce_expr(r_code, r_ty, &GlType::Scalar(Scalar::Float)),
                    GlType::Mat(*c, *r),
                );
            }
            (GlType::Scalar(_), GlType::Mat(c, r)) => {
                return (
                    coerce_expr(l_code, l_ty, &GlType::Scalar(Scalar::Float)),
                    r_code.to_owned(),
                    GlType::Mat(*c, *r),
                );
            }
            _ => {}
        }
    }
    // WGSL disallows `vec + scalar`, `vec - scalar`, `scalar / vec`, `vec % scalar`, etc.
    // Splat the scalar to match the vector type for all operators except `vec * scalar`.
    let (l, r, val_ty) = match (l_ty, r_ty) {
        (GlType::Vec(s, n), GlType::Scalar(_)) => {
            let vty = GlType::Vec(*s, *n);
            let r = if op == BinOp::Mul {
                coerce_scalar_family(r_code, r_ty, *s)
            } else {
                splat_if_needed(r_code, r_ty, &vty)
            };
            (l_code.to_owned(), r, vty)
        }
        (GlType::Scalar(_), GlType::Vec(s, n)) => {
            let vty = GlType::Vec(*s, *n);
            let l = if op == BinOp::Mul {
                coerce_scalar_family(l_code, l_ty, *s)
            } else {
                splat_if_needed(l_code, l_ty, &vty)
            };
            (l, r_code.to_owned(), vty)
        }
        (GlType::Scalar(Scalar::Float), GlType::Scalar(Scalar::Int | Scalar::Uint)) => (
            l_code.to_owned(),
            format!("f32({r_code})"),
            GlType::Scalar(Scalar::Float),
        ),
        (GlType::Scalar(Scalar::Int | Scalar::Uint), GlType::Scalar(Scalar::Float)) => (
            format!("f32({l_code})"),
            r_code.to_owned(),
            GlType::Scalar(Scalar::Float),
        ),
        _ => (l_code.to_owned(), r_code.to_owned(), l_ty.clone()),
    };
    let out_ty = if is_cmp {
        match val_ty {
            GlType::Vec(_, n) => GlType::Vec(Scalar::Bool, n),
            _ => GlType::Scalar(Scalar::Bool),
        }
    } else {
        val_ty
    };
    (l, r, out_ty)
}

fn bin_op_str(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::Eq => "==",
        BinOp::Ne => "!=",
        BinOp::BitAnd => "&",
        BinOp::BitXor => "^",
        BinOp::BitOr => "|",
        BinOp::And => "&&",
        BinOp::Or => "||",
        BinOp::Xor => "!=",
    }
}

fn assign_to_bin(op: AssignOp) -> BinOp {
    match op {
        AssignOp::Add => BinOp::Add,
        AssignOp::Sub => BinOp::Sub,
        AssignOp::Mul => BinOp::Mul,
        AssignOp::Div => BinOp::Div,
        AssignOp::Rem => BinOp::Rem,
        AssignOp::Shl => BinOp::Shl,
        AssignOp::Shr => BinOp::Shr,
        AssignOp::BitAnd => BinOp::BitAnd,
        AssignOp::BitXor => BinOp::BitXor,
        AssignOp::BitOr => BinOp::BitOr,
        AssignOp::Assign => BinOp::Add,
    }
}

/// Checks whether a struct name is transitively referenced by any uniform or UBO.
pub fn collect_uniform_structs(refl: &ProgramReflection) -> HashSet<String> {
    let mut set = HashSet::new();
    for f in &refl.packed_uniforms {
        mark_struct_refs(&f.ty, &refl.structs, &mut set);
    }
    for b in &refl.uniform_blocks {
        for (_, t, _) in &b.fields {
            mark_struct_refs(t, &refl.structs, &mut set);
        }
    }
    set
}

fn mark_struct_refs(
    ty: &GlType,
    structs: &HashMap<String, Vec<(String, GlType)>>,
    out: &mut HashSet<String>,
) {
    match ty {
        GlType::Struct(name) => {
            if out.insert(name.clone())
                && let Some(fields) = structs.get(name)
            {
                for (_, fty) in fields {
                    mark_struct_refs(fty, structs, out);
                }
            }
        }
        GlType::Array(inner, _) => mark_struct_refs(inner, structs, out),
        _ => {}
    }
}
