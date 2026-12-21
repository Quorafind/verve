//! GLSL ES type representation, constant evaluation, cross-stage linking, and WebGL reflection.

use std::collections::HashMap;

use super::ast::*;

/// Scalar component type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scalar {
    Bool,
    Int,
    Uint,
    Float,
}

/// GLSL sampler texture kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplerKind {
    D2,
    Cube,
    D3,
    D2Array,
    D2Shadow,
    CubeShadow,
    I2D,
    U2D,
    I3D,
    U3D,
    I2DArray,
    U2DArray,
    ICube,
    UCube,
}

impl SamplerKind {
    pub fn wgsl_texture_type(self) -> &'static str {
        match self {
            Self::D2 => "texture_2d<f32>",
            Self::Cube => "texture_cube<f32>",
            Self::D3 => "texture_3d<f32>",
            Self::D2Array => "texture_2d_array<f32>",
            Self::D2Shadow => "texture_depth_2d",
            Self::CubeShadow => "texture_depth_cube",
            Self::I2D => "texture_2d<i32>",
            Self::U2D => "texture_2d<u32>",
            Self::I3D => "texture_3d<i32>",
            Self::U3D => "texture_3d<u32>",
            Self::I2DArray => "texture_2d_array<i32>",
            Self::U2DArray => "texture_2d_array<u32>",
            Self::ICube => "texture_cube<i32>",
            Self::UCube => "texture_cube<u32>",
        }
    }

    pub fn is_shadow(self) -> bool {
        matches!(self, Self::D2Shadow | Self::CubeShadow)
    }

    pub fn sample_result(self) -> GlType {
        match self {
            Self::D2Shadow | Self::CubeShadow => GlType::Scalar(Scalar::Float),
            Self::I2D | Self::I3D | Self::I2DArray | Self::ICube => GlType::Vec(Scalar::Int, 4),
            Self::U2D | Self::U3D | Self::U2DArray | Self::UCube => GlType::Vec(Scalar::Uint, 4),
            _ => GlType::Vec(Scalar::Float, 4),
        }
    }

    pub fn gl_enum(self) -> u32 {
        match self {
            Self::D2 => 0x8B5E,
            Self::Cube => 0x8B60,
            Self::D3 => 0x8B5F,
            Self::D2Array => 0x8DC1,
            Self::D2Shadow => 0x8B62,
            Self::CubeShadow => 0x8DC5,
            Self::I2D => 0x8DCA,
            Self::U2D => 0x8DD2,
            Self::I3D => 0x8DCB,
            Self::U3D => 0x8DD3,
            Self::I2DArray => 0x8DCF,
            Self::U2DArray => 0x8DD7,
            Self::ICube => 0x8DCC,
            Self::UCube => 0x8DD4,
        }
    }
}

/// Resolved GLSL type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GlType {
    Void,
    Scalar(Scalar),
    Vec(Scalar, u8),
    Mat(u8, u8),
    Sampler(SamplerKind),
    Struct(String),
    Array(Box<GlType>, u32),
}

impl GlType {
    /// Parses a built-in type name (not struct or array).
    pub fn from_builtin_name(name: &str) -> Option<Self> {
        Some(match name {
            "void" => Self::Void,
            "bool" => Self::Scalar(Scalar::Bool),
            "int" => Self::Scalar(Scalar::Int),
            "uint" => Self::Scalar(Scalar::Uint),
            "float" => Self::Scalar(Scalar::Float),
            "vec2" => Self::Vec(Scalar::Float, 2),
            "vec3" => Self::Vec(Scalar::Float, 3),
            "vec4" => Self::Vec(Scalar::Float, 4),
            "ivec2" => Self::Vec(Scalar::Int, 2),
            "ivec3" => Self::Vec(Scalar::Int, 3),
            "ivec4" => Self::Vec(Scalar::Int, 4),
            "uvec2" => Self::Vec(Scalar::Uint, 2),
            "uvec3" => Self::Vec(Scalar::Uint, 3),
            "uvec4" => Self::Vec(Scalar::Uint, 4),
            "bvec2" => Self::Vec(Scalar::Bool, 2),
            "bvec3" => Self::Vec(Scalar::Bool, 3),
            "bvec4" => Self::Vec(Scalar::Bool, 4),
            "mat2" | "mat2x2" => Self::Mat(2, 2),
            "mat2x3" => Self::Mat(2, 3),
            "mat2x4" => Self::Mat(2, 4),
            "mat3x2" => Self::Mat(3, 2),
            "mat3" | "mat3x3" => Self::Mat(3, 3),
            "mat3x4" => Self::Mat(3, 4),
            "mat4x2" => Self::Mat(4, 2),
            "mat4x3" => Self::Mat(4, 3),
            "mat4" | "mat4x4" => Self::Mat(4, 4),
            "sampler2D" => Self::Sampler(SamplerKind::D2),
            "samplerCube" => Self::Sampler(SamplerKind::Cube),
            "sampler3D" => Self::Sampler(SamplerKind::D3),
            "sampler2DArray" => Self::Sampler(SamplerKind::D2Array),
            "sampler2DShadow" => Self::Sampler(SamplerKind::D2Shadow),
            "samplerCubeShadow" => Self::Sampler(SamplerKind::CubeShadow),
            "isampler2D" => Self::Sampler(SamplerKind::I2D),
            "usampler2D" => Self::Sampler(SamplerKind::U2D),
            "isampler3D" => Self::Sampler(SamplerKind::I3D),
            "usampler3D" => Self::Sampler(SamplerKind::U3D),
            "isampler2DArray" => Self::Sampler(SamplerKind::I2DArray),
            "usampler2DArray" => Self::Sampler(SamplerKind::U2DArray),
            "isamplerCube" => Self::Sampler(SamplerKind::ICube),
            "usamplerCube" => Self::Sampler(SamplerKind::UCube),
            _ => return None,
        })
    }

    pub fn is_sampler(&self) -> bool {
        match self {
            Self::Sampler(_) => true,
            Self::Array(inner, _) => inner.is_sampler(),
            _ => false,
        }
    }

    pub fn is_integer(&self) -> bool {
        matches!(
            self,
            Self::Scalar(Scalar::Int | Scalar::Uint) | Self::Vec(Scalar::Int | Scalar::Uint, _)
        )
    }

    /// Number of vertex attribute locations consumed by this type.
    pub fn location_slots(&self) -> u32 {
        match self {
            Self::Mat(cols, _) => u32::from(*cols),
            _ => 1,
        }
    }

    /// Standard WebGL enum constant for this type (used by `getActiveAttrib` / `getActiveUniform`).
    pub fn gl_enum(&self) -> u32 {
        match self {
            Self::Scalar(Scalar::Float) => 0x1406,
            Self::Scalar(Scalar::Int) => 0x1404,
            Self::Scalar(Scalar::Uint) => 0x1405,
            Self::Scalar(Scalar::Bool) => 0x8B56,
            Self::Vec(Scalar::Float, 2) => 0x8B50,
            Self::Vec(Scalar::Float, 3) => 0x8B51,
            Self::Vec(Scalar::Float, 4) => 0x8B52,
            Self::Vec(Scalar::Int, 2) => 0x8B53,
            Self::Vec(Scalar::Int, 3) => 0x8B54,
            Self::Vec(Scalar::Int, 4) => 0x8B55,
            Self::Vec(Scalar::Uint, 2) => 0x8DC6,
            Self::Vec(Scalar::Uint, 3) => 0x8DC7,
            Self::Vec(Scalar::Uint, 4) => 0x8DC8,
            Self::Vec(Scalar::Bool, 2) => 0x8B57,
            Self::Vec(Scalar::Bool, 3) => 0x8B58,
            Self::Vec(Scalar::Bool, 4) => 0x8B59,
            Self::Mat(2, 2) => 0x8B5A,
            Self::Mat(3, 3) => 0x8B5B,
            Self::Mat(4, 4) => 0x8B5C,
            Self::Mat(2, 3) => 0x8B65,
            Self::Mat(2, 4) => 0x8B66,
            Self::Mat(3, 2) => 0x8B67,
            Self::Mat(3, 4) => 0x8B68,
            Self::Mat(4, 2) => 0x8B69,
            Self::Mat(4, 3) => 0x8B6A,
            Self::Sampler(k) => k.gl_enum(),
            Self::Array(inner, _) => inner.gl_enum(),
            _ => 0x1406,
        }
    }

    /// WGSL type name for ordinary (function/private) variables.
    pub fn wgsl_type(&self) -> String {
        match self {
            Self::Void => String::new(),
            Self::Scalar(s) => scalar_wgsl(*s).to_owned(),
            Self::Vec(s, n) => format!("vec{n}<{}>", scalar_wgsl(*s)),
            Self::Mat(c, r) => format!("mat{c}x{r}<f32>"),
            Self::Sampler(k) => k.wgsl_texture_type().to_owned(),
            Self::Struct(name) => escape_ident(name),
            Self::Array(inner, len) => format!("array<{}, {len}>", inner.wgsl_type()),
        }
    }

    /// WGSL type name for host-shareable `uniform` address space fields.
    ///
    /// - `bool` / `bvecN` become `u32` / `vecN<u32>`.
    /// - Arrays of elements whose stride is not a multiple of 16 bytes are wrapped in `vec4<T>`.
    pub fn wgsl_uniform_type(&self) -> String {
        match self {
            Self::Scalar(Scalar::Bool) => "u32".to_owned(),
            Self::Vec(Scalar::Bool, n) => format!("vec{n}<u32>"),
            Self::Array(inner, len) => {
                if uniform_array_needs_vec4_wrap(inner) {
                    format!("array<{}, {len}>", vec4_wrapper_type(inner))
                } else {
                    format!("array<{}, {len}>", inner.wgsl_uniform_type())
                }
            }
            Self::Struct(name) => format!("_u_{}", escape_ident(name)),
            other => other.wgsl_type(),
        }
    }
}

pub fn scalar_wgsl(s: Scalar) -> &'static str {
    match s {
        Scalar::Bool => "bool",
        Scalar::Int => "i32",
        Scalar::Uint => "u32",
        Scalar::Float => "f32",
    }
}

/// Whether an array element type inside a WGSL `uniform` struct must be padded to a 16-byte `vec4`.
pub fn uniform_array_needs_vec4_wrap(elem: &GlType) -> bool {
    matches!(elem, GlType::Scalar(_) | GlType::Vec(_, 2 | 3))
}

fn vec4_wrapper_type(elem: &GlType) -> &'static str {
    match elem {
        GlType::Scalar(Scalar::Int) | GlType::Vec(Scalar::Int, _) => "vec4<i32>",
        GlType::Scalar(Scalar::Uint | Scalar::Bool)
        | GlType::Vec(Scalar::Uint | Scalar::Bool, _) => "vec4<u32>",
        _ => "vec4<f32>",
    }
}

/// Byte layout (alignment, size) of a `GlType` inside a WGSL uniform struct.
pub fn wgsl_uniform_layout(
    ty: &GlType,
    structs: &HashMap<String, Vec<(String, GlType)>>,
) -> (u32, u32) {
    match ty {
        GlType::Scalar(_) => (4, 4),
        GlType::Vec(_, 2) => (8, 8),
        GlType::Vec(_, 3) => (16, 12),
        GlType::Vec(_, 4) => (16, 16),
        GlType::Mat(c, 2) => (8, u32::from(*c) * 8),
        GlType::Mat(c, 3 | 4) => (16, u32::from(*c) * 16),
        GlType::Array(inner, len) => {
            if uniform_array_needs_vec4_wrap(inner) {
                (16, 16 * len)
            } else {
                let (align, size) = wgsl_uniform_layout(inner, structs);
                let align = align.max(16);
                let stride = round_up(size, align);
                (align, stride * len)
            }
        }
        GlType::Struct(name) => {
            let mut offset = 0u32;
            let mut max_align = 16u32;
            if let Some(fields) = structs.get(name) {
                for (_, fty) in fields {
                    let (a, s) = wgsl_uniform_layout(fty, structs);
                    max_align = max_align.max(a);
                    offset = round_up(offset, a) + s;
                }
            }
            (max_align, round_up(offset, max_align))
        }
        _ => (4, 4),
    }
}

pub fn round_up(val: u32, align: u32) -> u32 {
    if align <= 1 {
        return val;
    }
    val.div_ceil(align) * align
}

/// Active vertex attribute reflected from the vertex shader.
#[derive(Clone, Debug)]
pub struct AttribInfo {
    pub name: String,
    pub ty: GlType,
    pub gl_type: u32,
    pub size: i32,
    pub location: u32,
}

/// Active uniform entry reflected for `getUniformLocation` / `getActiveUniform` / `uniform*`.
#[derive(Clone, Debug)]
pub struct UniformInfo {
    pub name: String,
    pub ty: GlType,
    pub gl_type: u32,
    /// Array element count (1 for non-arrays).
    pub array_len: u32,
    /// Byte offset inside the default uniform buffer (`@group(0) @binding(0)`), or 0 for samplers.
    pub byte_offset: u32,
    /// Stride in bytes between consecutive array elements inside the default uniform buffer.
    pub elem_stride: u32,
    /// If this uniform is a sampler, its index into [`ProgramReflection::samplers`].
    pub sampler_index: Option<u32>,
}

/// One packed field inside the generated `_VerveUniforms` struct.
#[derive(Clone, Debug)]
pub struct PackedUniformField {
    pub name: String,
    pub ty: GlType,
    pub offset: u32,
}

/// One sampler uniform bound as a `(texture, sampler)` pair in `@group(0)`.
#[derive(Clone, Debug)]
pub struct SamplerBindingInfo {
    pub name: String,
    pub kind: SamplerKind,
    pub tex_binding: u32,
    pub smp_binding: u32,
}

/// Reflected WebGL2 uniform interface block (`@group(1) @binding(slot)`).
#[derive(Clone, Debug)]
pub struct UniformBlockInfo {
    pub block_name: String,
    pub instance_name: Option<String>,
    pub binding: u32,
    pub fields: Vec<(String, GlType, u32)>,
    pub byte_size: u32,
}

/// Matched inter-stage varying variable.
#[derive(Clone, Debug)]
pub struct VaryingInfo {
    pub name: String,
    pub ty: GlType,
    pub location: u32,
    pub flat: bool,
}

/// Fragment shader output target (`gl_FragColor`, `gl_FragData`, or `out vec4`).
#[derive(Clone, Debug)]
pub struct FragOutputInfo {
    pub name: String,
    pub ty: GlType,
    pub location: u32,
}

/// Full linked reflection metadata produced when translating a VS + FS pair.
#[derive(Clone, Debug)]
pub struct ProgramReflection {
    pub attribs: Vec<AttribInfo>,
    pub uniforms: Vec<UniformInfo>,
    pub packed_uniforms: Vec<PackedUniformField>,
    /// Total byte size of `@group(0) @binding(0)` (includes the 16-byte `_verve_sys` header).
    pub default_uniform_size: u32,
    pub samplers: Vec<SamplerBindingInfo>,
    pub uniform_blocks: Vec<UniformBlockInfo>,
    pub varyings: Vec<VaryingInfo>,
    pub frag_outputs: Vec<FragOutputInfo>,
    pub structs: HashMap<String, Vec<(String, GlType)>>,
    pub uses_frag_color: bool,
    pub uses_frag_data: bool,
    pub uses_point_size: bool,
}

/// Byte size of the built-in `_VerveSys` header at the start of `@group(0) @binding(0)`:
/// `flip_y: f32, viewport_h: f32, depth_near: f32, depth_far: f32` (16 bytes).
pub const VERVE_SYS_HEADER_BYTES: u32 = 16;

/// Evaluates an integer constant expression using known `const` integer bindings.
pub fn eval_const_int(expr: &Expr, consts: &HashMap<String, i64>) -> Option<i64> {
    match expr {
        Expr::Int(v, _) => Some(*v),
        Expr::Float(v) => Some(*v as i64),
        Expr::Bool(b) => Some(i64::from(*b)),
        Expr::Ident(name) => consts.get(name).copied(),
        Expr::Unary(UnaryOp::Plus, e) => eval_const_int(e, consts),
        Expr::Unary(UnaryOp::Neg, e) => eval_const_int(e, consts).map(|v| -v),
        Expr::Binary(op, a, b) => {
            let l = eval_const_int(a, consts)?;
            let r = eval_const_int(b, consts)?;
            Some(match op {
                BinOp::Add => l + r,
                BinOp::Sub => l - r,
                BinOp::Mul => l * r,
                BinOp::Div if r != 0 => l / r,
                BinOp::Rem if r != 0 => l % r,
                BinOp::Shl => l << r,
                BinOp::Shr => l >> r,
                _ => return None,
            })
        }
        _ => None,
    }
}

/// Resolves a parsed [`TypeSpec`] + optional declarator array suffix into a [`GlType`].
pub fn resolve_type(
    spec: &TypeSpec,
    decl_arr: Option<&Expr>,
    consts: &HashMap<String, i64>,
) -> GlType {
    let base =
        GlType::from_builtin_name(&spec.name).unwrap_or_else(|| GlType::Struct(spec.name.clone()));
    let arr_expr = decl_arr.or(spec.array_size.as_deref());
    if let Some(expr) = arr_expr {
        let len = eval_const_int(expr, consts).unwrap_or(1).max(1) as u32;
        GlType::Array(Box::new(base), len)
    } else {
        base
    }
}

/// Builds the cross-stage [`ProgramReflection`] for a linked vertex + fragment shader pair.
pub fn build_reflection(
    vs: &TranslationUnit,
    fs: &TranslationUnit,
    bound_attribs: &HashMap<String, u32>,
) -> Result<ProgramReflection, String> {
    let mut consts = HashMap::new();
    let mut structs: HashMap<String, Vec<(String, GlType)>> = HashMap::new();
    collect_consts_and_structs(vs, &mut consts, &mut structs);
    collect_consts_and_structs(fs, &mut consts, &mut structs);

    let attribs = collect_attribs(vs, &consts, bound_attribs);
    let varyings = collect_varyings(vs, fs, &consts);
    let (frag_outputs, uses_frag_color, uses_frag_data) = collect_frag_outputs(fs, &consts);
    let uses_point_size = unit_mentions_ident(vs, "gl_PointSize");

    let (packed_uniforms, uniforms, samplers, default_uniform_size) =
        collect_uniforms(vs, fs, &consts, &structs);
    let uniform_blocks = collect_uniform_blocks(vs, fs, &consts, &structs);

    Ok(ProgramReflection {
        attribs,
        uniforms,
        packed_uniforms,
        default_uniform_size,
        samplers,
        uniform_blocks,
        varyings,
        frag_outputs,
        structs,
        uses_frag_color,
        uses_frag_data,
        uses_point_size,
    })
}

fn collect_consts_and_structs(
    unit: &TranslationUnit,
    consts: &mut HashMap<String, i64>,
    structs: &mut HashMap<String, Vec<(String, GlType)>>,
) {
    for item in &unit.items {
        match item {
            TopItem::GlobalVar(v) if v.quals.storage == StorageQual::Const => {
                for d in &v.declarators {
                    if let Some(init) = &d.init
                        && let Some(val) = eval_const_int(init, consts)
                    {
                        consts.insert(d.name.clone(), val);
                    }
                }
            }
            TopItem::StructDef(def) => {
                let fields = def
                    .fields
                    .iter()
                    .map(|f| (f.name.clone(), resolve_type(&f.ty, None, consts)))
                    .collect();
                structs.insert(def.name.clone(), fields);
            }
            _ => {}
        }
    }
}

fn collect_attribs(
    vs: &TranslationUnit,
    consts: &HashMap<String, i64>,
    bound: &HashMap<String, u32>,
) -> Vec<AttribInfo> {
    let mut raw = Vec::new();
    for item in &vs.items {
        if let TopItem::GlobalVar(v) = item
            && matches!(v.quals.storage, StorageQual::Attribute | StorageQual::In)
        {
            for d in &v.declarators {
                let ty = resolve_type(&v.ty, d.array_size.as_deref(), consts);
                let explicit = v
                    .quals
                    .layout
                    .location
                    .or_else(|| bound.get(&d.name).copied());
                raw.push((d.name.clone(), ty, explicit));
            }
        }
    }
    let mut used = std::collections::HashSet::new();
    for (_, ty, explicit) in &raw {
        if let Some(loc) = explicit {
            for s in 0..ty.location_slots() {
                used.insert(loc + s);
            }
        }
    }
    let mut next_loc = 0u32;
    let mut out = Vec::new();
    for (name, ty, explicit) in raw {
        let slots = ty.location_slots();
        let location = match explicit {
            Some(loc) => loc,
            None => {
                while (0..slots).any(|s| used.contains(&(next_loc + s))) {
                    next_loc += 1;
                }
                let chosen = next_loc;
                for s in 0..slots {
                    used.insert(chosen + s);
                }
                next_loc += slots;
                chosen
            }
        };
        out.push(AttribInfo {
            name,
            gl_type: ty.gl_enum(),
            size: 1,
            ty,
            location,
        });
    }
    out
}

fn collect_varyings(
    vs: &TranslationUnit,
    fs: &TranslationUnit,
    consts: &HashMap<String, i64>,
) -> Vec<VaryingInfo> {
    let mut vs_outs: Vec<(String, GlType, bool)> = Vec::new();
    for item in &vs.items {
        if let TopItem::GlobalVar(v) = item
            && matches!(v.quals.storage, StorageQual::Varying | StorageQual::Out)
        {
            for d in &v.declarators {
                let ty = resolve_type(&v.ty, d.array_size.as_deref(), consts);
                let flat = v.quals.interp == InterpQual::Flat || ty.is_integer();
                vs_outs.push((d.name.clone(), ty, flat));
            }
        }
    }
    let mut fs_ins: HashMap<String, (GlType, bool)> = HashMap::new();
    for item in &fs.items {
        if let TopItem::GlobalVar(v) = item
            && matches!(v.quals.storage, StorageQual::Varying | StorageQual::In)
        {
            for d in &v.declarators {
                let ty = resolve_type(&v.ty, d.array_size.as_deref(), consts);
                let flat = v.quals.interp == InterpQual::Flat || ty.is_integer();
                fs_ins.insert(d.name.clone(), (ty, flat));
            }
        }
    }
    let mut loc = 0u32;
    let mut varyings = Vec::new();
    for (name, ty, flat) in vs_outs {
        if let Some((_, fs_flat)) = fs_ins.get(&name) {
            let slots = match &ty {
                GlType::Array(_, n) => *n,
                _ => ty.location_slots(),
            };
            varyings.push(VaryingInfo {
                name,
                ty,
                location: loc,
                flat: flat || *fs_flat,
            });
            loc += slots;
        }
    }
    varyings
}

fn collect_frag_outputs(
    fs: &TranslationUnit,
    consts: &HashMap<String, i64>,
) -> (Vec<FragOutputInfo>, bool, bool) {
    let mut out = Vec::new();
    let mut next_loc = 0u32;
    for item in &fs.items {
        if let TopItem::GlobalVar(v) = item
            && v.quals.storage == StorageQual::Out
        {
            for d in &v.declarators {
                let ty = resolve_type(&v.ty, d.array_size.as_deref(), consts);
                let location = v.quals.layout.location.unwrap_or(next_loc);
                next_loc = location + 1;
                out.push(FragOutputInfo {
                    name: d.name.clone(),
                    ty,
                    location,
                });
            }
        }
    }
    let uses_frag_color = unit_mentions_ident(fs, "gl_FragColor");
    let uses_frag_data = unit_mentions_ident(fs, "gl_FragData");
    if out.is_empty() {
        out.push(FragOutputInfo {
            name: "_verve_frag_color".into(),
            ty: GlType::Vec(Scalar::Float, 4),
            location: 0,
        });
    }
    (out, uses_frag_color, uses_frag_data)
}

#[allow(clippy::too_many_lines)]
fn collect_uniforms(
    vs: &TranslationUnit,
    fs: &TranslationUnit,
    consts: &HashMap<String, i64>,
    structs: &HashMap<String, Vec<(String, GlType)>>,
) -> (
    Vec<PackedUniformField>,
    Vec<UniformInfo>,
    Vec<SamplerBindingInfo>,
    u32,
) {
    let mut seen: HashMap<String, GlType> = HashMap::new();
    let mut order: Vec<(String, GlType)> = Vec::new();
    for unit in [vs, fs] {
        for item in &unit.items {
            if let TopItem::GlobalVar(v) = item
                && v.quals.storage == StorageQual::Uniform
            {
                for d in &v.declarators {
                    let ty = resolve_type(&v.ty, d.array_size.as_deref(), consts);
                    if !seen.contains_key(&d.name) {
                        seen.insert(d.name.clone(), ty.clone());
                        order.push((d.name.clone(), ty));
                    }
                }
            }
        }
    }

    let mut packed = Vec::new();
    let mut uniforms = Vec::new();
    let mut samplers = Vec::new();
    let mut offset = VERVE_SYS_HEADER_BYTES;
    let mut next_binding = 1u32;

    for (name, ty) in order {
        if ty.is_sampler() {
            match &ty {
                GlType::Sampler(kind) => {
                    let idx = samplers.len() as u32;
                    samplers.push(SamplerBindingInfo {
                        name: name.clone(),
                        kind: *kind,
                        tex_binding: next_binding,
                        smp_binding: next_binding + 1,
                    });
                    next_binding += 2;
                    uniforms.push(UniformInfo {
                        name,
                        gl_type: ty.gl_enum(),
                        ty,
                        array_len: 1,
                        byte_offset: 0,
                        elem_stride: 0,
                        sampler_index: Some(idx),
                    });
                }
                GlType::Array(inner, len) => {
                    if let GlType::Sampler(kind) = inner.as_ref() {
                        let base_idx = samplers.len() as u32;
                        for i in 0..*len {
                            let elem_name = format!("{name}[{i}]");
                            let idx = samplers.len() as u32;
                            samplers.push(SamplerBindingInfo {
                                name: elem_name.clone(),
                                kind: *kind,
                                tex_binding: next_binding,
                                smp_binding: next_binding + 1,
                            });
                            next_binding += 2;
                            uniforms.push(UniformInfo {
                                name: elem_name,
                                gl_type: inner.gl_enum(),
                                ty: (**inner).clone(),
                                array_len: 1,
                                byte_offset: 0,
                                elem_stride: 0,
                                sampler_index: Some(idx),
                            });
                        }
                        uniforms.push(UniformInfo {
                            name,
                            gl_type: inner.gl_enum(),
                            ty: (**inner).clone(),
                            array_len: *len,
                            byte_offset: 0,
                            elem_stride: 0,
                            sampler_index: Some(base_idx),
                        });
                    }
                }
                _ => {}
            }
            continue;
        }
        let (align, size) = wgsl_uniform_layout(&ty, structs);
        offset = round_up(offset, align);
        packed.push(PackedUniformField {
            name: name.clone(),
            ty: ty.clone(),
            offset,
        });
        flatten_uniform(&name, &ty, offset, structs, &mut uniforms);
        offset += size;
    }

    let total_size = round_up(offset, 16).max(VERVE_SYS_HEADER_BYTES);
    (packed, uniforms, samplers, total_size)
}

fn flatten_uniform(
    prefix: &str,
    ty: &GlType,
    base_offset: u32,
    structs: &HashMap<String, Vec<(String, GlType)>>,
    out: &mut Vec<UniformInfo>,
) {
    match ty {
        GlType::Struct(sname) => {
            let mut off = base_offset;
            if let Some(fields) = structs.get(sname) {
                for (fname, fty) in fields {
                    let (align, size) = wgsl_uniform_layout(fty, structs);
                    off = round_up(off, align);
                    flatten_uniform(&format!("{prefix}.{fname}"), fty, off, structs, out);
                    off += size;
                }
            }
        }
        GlType::Array(inner, len) => {
            let stride = if uniform_array_needs_vec4_wrap(inner) {
                16
            } else {
                let (align, size) = wgsl_uniform_layout(inner, structs);
                round_up(size, align.max(16))
            };
            if !matches!(inner.as_ref(), GlType::Struct(_)) {
                out.push(UniformInfo {
                    name: prefix.to_owned(),
                    gl_type: inner.gl_enum(),
                    ty: (**inner).clone(),
                    array_len: *len,
                    byte_offset: base_offset,
                    elem_stride: stride,
                    sampler_index: None,
                });
            }
            for i in 0..*len {
                let elem_off = base_offset + i * stride;
                flatten_uniform(&format!("{prefix}[{i}]"), inner, elem_off, structs, out);
            }
        }
        _ => {
            out.push(UniformInfo {
                name: prefix.to_owned(),
                gl_type: ty.gl_enum(),
                ty: ty.clone(),
                array_len: 1,
                byte_offset: base_offset,
                elem_stride: 0,
                sampler_index: None,
            });
        }
    }
}

fn collect_uniform_blocks(
    vs: &TranslationUnit,
    fs: &TranslationUnit,
    consts: &HashMap<String, i64>,
    structs: &HashMap<String, Vec<(String, GlType)>>,
) -> Vec<UniformBlockInfo> {
    let mut blocks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for unit in [vs, fs] {
        for item in &unit.items {
            if let TopItem::InterfaceBlock(blk) = item
                && blk.quals.storage == StorageQual::Uniform
                && seen.insert(blk.block_name.clone())
            {
                let binding = blocks.len() as u32;
                let mut offset = 0u32;
                let mut fields = Vec::new();
                for f in &blk.fields {
                    let fty = resolve_type(&f.ty, None, consts);
                    let (align, size) = wgsl_uniform_layout(&fty, structs);
                    offset = round_up(offset, align);
                    fields.push((f.name.clone(), fty, offset));
                    offset += size;
                }
                blocks.push(UniformBlockInfo {
                    block_name: blk.block_name.clone(),
                    instance_name: blk.instance_name.clone(),
                    binding,
                    fields,
                    byte_size: round_up(offset, 16).max(16),
                });
            }
        }
    }
    blocks
}

fn unit_mentions_ident(unit: &TranslationUnit, target: &str) -> bool {
    unit.items.iter().any(|item| match item {
        TopItem::Function(f) => f
            .body
            .as_ref()
            .is_some_and(|stmts| stmts.iter().any(|s| stmt_mentions(s, target))),
        _ => false,
    })
}

fn stmt_mentions(stmt: &Stmt, target: &str) -> bool {
    match stmt {
        Stmt::Empty | Stmt::Break | Stmt::Continue | Stmt::Discard => false,
        Stmt::Block(list) => list.iter().any(|s| stmt_mentions(s, target)),
        Stmt::Var(v) => v
            .declarators
            .iter()
            .any(|d| d.init.as_ref().is_some_and(|e| expr_mentions(e, target))),
        Stmt::Expr(e) => expr_mentions(e, target),
        Stmt::If {
            cond,
            then_br,
            else_br,
        } => {
            expr_mentions(cond, target)
                || stmt_mentions(then_br, target)
                || else_br.as_deref().is_some_and(|s| stmt_mentions(s, target))
        }
        Stmt::For {
            init,
            cond,
            step,
            body,
        } => {
            init.as_deref().is_some_and(|s| stmt_mentions(s, target))
                || cond.as_ref().is_some_and(|e| expr_mentions(e, target))
                || step.as_ref().is_some_and(|e| expr_mentions(e, target))
                || stmt_mentions(body, target)
        }
        Stmt::While { cond, body } | Stmt::DoWhile { body, cond } => {
            expr_mentions(cond, target) || stmt_mentions(body, target)
        }
        Stmt::Switch { expr, cases } => {
            expr_mentions(expr, target)
                || cases
                    .iter()
                    .any(|c| c.stmts.iter().any(|s| stmt_mentions(s, target)))
        }
        Stmt::Return(e) => e.as_ref().is_some_and(|e| expr_mentions(e, target)),
    }
}

fn expr_mentions(expr: &Expr, target: &str) -> bool {
    match expr {
        Expr::Ident(s) => s == target,
        Expr::Bool(_) | Expr::Int(_, _) | Expr::Float(_) => false,
        Expr::Unary(_, e) | Expr::Field(e, _) => expr_mentions(e, target),
        Expr::Binary(_, a, b) | Expr::Assign(_, a, b) | Expr::Index(a, b) => {
            expr_mentions(a, target) || expr_mentions(b, target)
        }
        Expr::Ternary(a, b, c) => {
            expr_mentions(a, target) || expr_mentions(b, target) || expr_mentions(c, target)
        }
        Expr::Call(_, args) | Expr::ArrayCtor(_, _, args) | Expr::Comma(args) => {
            args.iter().any(|e| expr_mentions(e, target))
        }
    }
}

/// Escapes identifiers that collide with WGSL keywords or reserved words.
#[allow(clippy::too_many_lines)]
pub fn escape_ident(name: &str) -> String {
    const RESERVED: &[&str] = &[
        "alias",
        "as",
        "async",
        "await",
        "bf16",
        "bitcast",
        "break",
        "case",
        "const",
        "const_assert",
        "continue",
        "continuing",
        "default",
        "diagnostic",
        "discard",
        "else",
        "enable",
        "f16",
        "f32",
        "f64",
        "false",
        "fn",
        "for",
        "from",
        "i16",
        "i32",
        "i64",
        "i8",
        "if",
        "impl",
        "in",
        "let",
        "loop",
        "match",
        "mod",
        "module",
        "move",
        "mut",
        "of",
        "out",
        "override",
        "private",
        "ptr",
        "pub",
        "ref",
        "return",
        "self",
        "static",
        "storage",
        "struct",
        "super",
        "switch",
        "target",
        "trait",
        "true",
        "type",
        "typeof",
        "u16",
        "u32",
        "u64",
        "u8",
        "uniform",
        "unsafe",
        "using",
        "var",
        "vec2",
        "vec3",
        "vec4",
        "virtual",
        "where",
        "while",
        "workgroup",
        "yield",
        "final",
        "abstract",
        "active",
        "alignas",
        "alignof",
        "atomic",
        "auto",
        "cast",
        "catch",
        "class",
        "co_await",
        "co_return",
        "co_yield",
        "coherent",
        "column_major",
        "common",
        "compile",
        "compile_fragment",
        "concept",
        "const_cast",
        "consteval",
        "constexpr",
        "constinit",
        "crate",
        "debugger",
        "decltype",
        "delete",
        "demote",
        "demote_to_helper",
        "do",
        "dynamic_cast",
        "enum",
        "explicit",
        "export",
        "extends",
        "extern",
        "external",
        "fallthrough",
        "filter",
        "fixed",
        "flat",
        "fragment",
        "friend",
        "fvec2",
        "fvec3",
        "fvec4",
        "goto",
        "groupshared",
        "highp",
        "hvec2",
        "hvec3",
        "hvec4",
        "inline",
        "inout",
        "instanceof",
        "interface",
        "layout",
        "line",
        "lineadj",
        "linear",
        "lowp",
        "macro",
        "mediump",
        "meta",
        "namespace",
        "new",
        "nil",
        "noexcept",
        "noinline",
        "nointerpolation",
        "noperspective",
        "null",
        "nullptr",
        "operator",
        "package",
        "packoffset",
        "partition",
        "pass",
        "patch",
        "pixelfragment",
        "precise",
        "precision",
        "premerge",
        "priv",
        "protected",
        "public",
        "readonly",
        "register",
        "reinterpret_cast",
        "require",
        "resource",
        "restrict",
        "row_major",
        "sample",
        "self",
        "set",
        "shared",
        "signed",
        "sizeof",
        "smooth",
        "snorm",
        "static_assert",
        "static_cast",
        "std",
        "subroutine",
        "template",
        "this",
        "thread_local",
        "throw",
        "triangle",
        "triangleadj",
        "try",
        "typedef",
        "typeid",
        "typename",
        "union",
        "unless",
        "unorm",
        "unsigned",
        "vec",
        "vertex",
        "vertexfragment",
        "void",
        "volatile",
        "with",
        "writeonly",
    ];
    if RESERVED.contains(&name) || name.starts_with("__") || name.starts_with("_verve_") {
        format!("_gl_{name}")
    } else {
        name.to_owned()
    }
}
