//! Zero-dependency GLSL ES 1.00 / 3.00 to WGSL translator and WebGL program reflector.
//!
//! Pipeline: [`preproc::preprocess`] → [`lexer::tokenize`] → [`parser::parse`] →
//! [`sema::build_reflection`] → [`wgsl_emit::emit_stage`] → verified WGSL for `wgpu`.

pub mod ast;
pub mod lexer;
pub mod parser;
pub mod preproc;
pub mod sema;
mod wgsl_emit;
mod wgsl_expr;

use std::collections::HashMap;

pub use ast::{ShaderStage, TranslationUnit};
pub use sema::{
    AttribInfo, FragOutputInfo, GlType, ProgramReflection, SamplerBindingInfo, SamplerKind, Scalar,
    UniformBlockInfo, UniformInfo, VERVE_SYS_HEADER_BYTES, VaryingInfo,
};

/// Result of linking and translating a vertex + fragment GLSL ES shader pair.
#[derive(Clone, Debug)]
pub struct TranslatedProgram {
    pub vertex_wgsl: String,
    pub fragment_wgsl: String,
    pub reflection: ProgramReflection,
}

/// Preprocesses and parses a single GLSL ES 1.00 / 3.00 shader (`gl.compileShader`).
pub fn compile_shader(source: &str) -> Result<TranslationUnit, String> {
    let pp = preproc::preprocess(source)?;
    let tokens = lexer::tokenize(&pp.source)?;
    parser::parse(&tokens, pp.version)
}

/// Links a compiled vertex + fragment shader pair into validated WGSL modules and WebGL reflection
/// (`gl.linkProgram`).
pub fn link_program(
    vs: &TranslationUnit,
    fs: &TranslationUnit,
    bound_attribs: &HashMap<String, u32>,
) -> Result<TranslatedProgram, String> {
    let reflection = sema::build_reflection(vs, fs, bound_attribs)?;
    let vertex_wgsl = wgsl_emit::emit_stage(ShaderStage::Vertex, vs, &reflection)?;
    let fragment_wgsl = wgsl_emit::emit_stage(ShaderStage::Fragment, fs, &reflection)?;
    validate_wgsl(&vertex_wgsl, "vertex")?;
    validate_wgsl(&fragment_wgsl, "fragment")?;
    Ok(TranslatedProgram {
        vertex_wgsl,
        fragment_wgsl,
        reflection,
    })
}

/// Validates generated WGSL via `naga` so link errors are caught cleanly before creating pipelines.
pub fn validate_wgsl(wgsl: &str, stage_label: &str) -> Result<(), String> {
    let module = naga::front::wgsl::parse_str(wgsl).map_err(|err| {
        format!(
            "WGSL {stage_label} parse error: {}",
            err.emit_to_string(wgsl)
        )
    })?;
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    validator
        .validate(&module)
        .map_err(|err| format!("WGSL {stage_label} validation error: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(vs_src: &str, fs_src: &str) -> TranslatedProgram {
        let vs = compile_shader(vs_src).expect("compile VS");
        let fs = compile_shader(fs_src).expect("compile FS");
        link_program(&vs, &fs, &HashMap::new()).expect("link & validate WGSL")
    }

    #[test]
    fn translates_webgl1_textured_shader_with_macros_and_struct_uniforms() {
        let vs = r#"
            #define USE_UV
            #define SCALE_POS(p, s) ((p) * (s))
            attribute vec3 position;
            attribute vec2 uv;
            uniform mat4 modelViewMatrix;
            uniform mat4 projectionMatrix;
            uniform float uScale;
            varying vec2 vUv;
            void main() {
                vUv = uv;
                vec3 p = SCALE_POS(position, uScale);
                gl_Position = projectionMatrix * modelViewMatrix * vec4(p, 1.0);
            }
        "#;
        let fs = r#"
            precision highp float;
            #define PI 3.14159265
            #define saturate(a) clamp(a, 0.0, 1.0)
            struct Fog {
                vec3 color;
                float density;
            };
            uniform sampler2D uMap;
            uniform Fog uFog;
            uniform float uTime;
            uniform float uWeights[3];
            varying vec2 vUv;
            vec4 sampleColor(sampler2D tex, vec2 coord) {
                return texture2D(tex, coord);
            }
            void main() {
                vec4 c = sampleColor(uMap, vUv + vec2(mod(uTime, 1.0), 0.0));
                float w = uWeights[0] + uWeights[1] + uWeights[2];
                float f = saturate(uFog.density * w);
                gl_FragColor = vec4(mix(c.rgb, uFog.color, f), c.a);
            }
        "#;
        let prog = translate(vs, fs);
        assert_eq!(prog.reflection.attribs.len(), 2);
        assert_eq!(prog.reflection.samplers.len(), 1);
        assert!(
            prog.reflection
                .uniforms
                .iter()
                .any(|u| u.name == "uFog.color")
        );
        assert!(
            prog.reflection
                .uniforms
                .iter()
                .any(|u| u.name == "uWeights[2]")
        );
    }

    #[test]
    fn translates_webgl2_es300_ubo_mrt_overloads_and_control_flow() {
        let vs = r#"#version 300 es
            layout(location = 0) in vec3 aPos;
            layout(location = 1) in vec3 aNormal;
            layout(std140) uniform Camera {
                mat4 viewProj;
                vec3 eyePos;
            } uCam;
            out vec3 vNormal;
            flat out int vId;
            void main() {
                vNormal = mat3(uCam.viewProj) * aNormal;
                vId = gl_VertexID + gl_InstanceID;
                gl_Position = uCam.viewProj * vec4(aPos - uCam.eyePos, 1.0);
            }
        "#;
        let fs = r#"#version 300 es
            precision highp float;
            in vec3 vNormal;
            flat in int vId;
            uniform sampler2D uTex;
            uniform bool uEnabled;
            layout(location = 0) out vec4 fragColor;
            layout(location = 1) out vec4 fragNormal;

            float boost(float x) { return x * 2.0; }
            vec3 boost(vec3 x) { return x * 2.0; }
            void accumulate(inout vec3 acc, vec3 add) {
                acc += add;
            }

            void main() {
                if (!uEnabled) discard;
                vec3 n = normalize(vNormal);
                vec3 sum = vec3(0.0);
                for (int i = 0; i < 3; i++) {
                    accumulate(sum, boost(n) * float(i));
                }
                ivec2 sz = textureSize(uTex, 0);
                vec4 t = texelFetch(uTex, ivec2(vId % max(sz.x, 1), 0), 0);
                fragColor = vec4(sum * t.rgb + boost(0.1), 1.0);
                fragNormal = vec4(n * 0.5 + 0.5, 1.0);
            }
        "#;
        let prog = translate(vs, fs);
        assert_eq!(prog.reflection.uniform_blocks.len(), 1);
        assert_eq!(prog.reflection.frag_outputs.len(), 2);
        assert!(
            prog.reflection
                .varyings
                .iter()
                .any(|v| v.name == "vId" && v.flat)
        );
    }

    #[test]
    fn handles_threejs_style_smoke_fbm_shader() {
        let vs = r#"#version 300 es
            precision highp float;
            #define HIGH_PRECISION
            #if defined(HIGH_PRECISION) && (__VERSION__ >= 300)
            #define HAS_ES3 1
            #else
            #define HAS_ES3 0
            #endif
            in vec3 position;
            in vec2 uv;
            uniform mat4 modelMatrix;
            uniform mat4 modelViewMatrix;
            uniform mat4 projectionMatrix;
            out vec2 vUv;
            void main() {
                vUv = uv;
                vec4 mvPosition = modelViewMatrix * vec4(position, 1.0);
                gl_Position = projectionMatrix * mvPosition;
            }
        "#;
        let fs = r#"#version 300 es
            precision highp float;
            uniform float uTime;
            uniform vec2 uResolution;
            uniform vec3 uColor;
            in vec2 vUv;
            out vec4 pc_fragColor;
            float hash(vec2 p) {
                return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453123);
            }
            float noise(vec2 p) {
                vec2 i = floor(p);
                vec2 f = fract(p);
                vec2 u = f * f * (3.0 - 2.0 * f);
                return mix(
                    mix(hash(i + vec2(0.0, 0.0)), hash(i + vec2(1.0, 0.0)), u.x),
                    mix(hash(i + vec2(0.0, 1.0)), hash(i + vec2(1.0, 1.0)), u.x),
                    u.y
                );
            }
            float fbm(vec2 p) {
                float v = 0.0;
                float a = 0.5;
                mat2 rot = mat2(cos(0.5), sin(0.5), -sin(0.5), cos(0.5));
                for (int i = 0; i < 4; ++i) {
                    v += a * noise(p);
                    p = rot * p * 2.0 + vec2(100.0);
                    a *= 0.5;
                }
                return v;
            }
            void main() {
                vec2 st = gl_FragCoord.xy / uResolution;
                float n = fbm(st * 3.0 + vec2(uTime * 0.1, -uTime * 0.05));
                vec3 col = uColor * n;
                pc_fragColor = vec4(col, smoothstep(0.1, 0.8, n));
            }
        "#;
        let prog = translate(vs, fs);
        assert!(prog.vertex_wgsl.contains("@vertex fn vs_main"));
        assert!(prog.fragment_wgsl.contains("@fragment fn fs_main"));
    }

    #[test]
    fn lowers_multi_component_swizzle_assignments_to_valid_wgsl() {
        let vs = r#"#version 300 es
            in vec3 position;
            void main() {
                vec4 p = vec4(position, 1.0);
                p.xy = p.yx;
                p.xyz *= 0.5;
                p.xyz.yz += vec2(0.1, -0.1);
                gl_Position = p;
            }
        "#;
        let fs = r#"#version 300 es
            precision highp float;
            out vec4 pc_fragColor;
            vec3 toneMapping(vec3 color) {
                return color / (color + vec3(1.0));
            }
            void main() {
                pc_fragColor = vec4(0.8, 0.4, 0.2, 1.0);
                pc_fragColor.rgb = toneMapping(pc_fragColor.rgb);
                pc_fragColor.rg += vec2(0.05);
            }
        "#;
        let prog = translate(vs, fs);
        assert!(prog.vertex_wgsl.contains("@vertex fn vs_main"));
        assert!(prog.fragment_wgsl.contains("@fragment fn fs_main"));
    }
}
