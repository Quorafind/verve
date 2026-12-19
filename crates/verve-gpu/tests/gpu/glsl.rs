use std::collections::HashMap;

use verve_gpu::glsl::{compile_shader, link_program, validate_wgsl};

#[test]
fn preprocessor_conditionals_and_bound_attrib_locations_translate_cleanly() {
    let vs = r#"#version 300 es
        #define USE_COLOR 1
        in vec2 aPos;
        #if USE_COLOR
        in vec4 aColor;
        out vec4 vColor;
        #endif
        void main() {
            #ifdef USE_COLOR
            vColor = aColor;
            #endif
            gl_Position = vec4(aPos, 0.0, 1.0);
        }
    "#;
    let fs = r#"#version 300 es
        precision mediump float;
        in vec4 vColor;
        out vec4 outColor;
        void main() {
            outColor = vColor;
        }
    "#;
    let vs_ast = compile_shader(vs).expect("compile vs");
    let fs_ast = compile_shader(fs).expect("compile fs");
    let bound = HashMap::from([("aPos".to_owned(), 3u32), ("aColor".to_owned(), 5u32)]);
    let prog = link_program(&vs_ast, &fs_ast, &bound).expect("link");
    assert!(
        prog.reflection
            .attribs
            .iter()
            .any(|a| a.name == "aPos" && a.location == 3)
    );
    assert!(
        prog.reflection
            .attribs
            .iter()
            .any(|a| a.name == "aColor" && a.location == 5)
    );
    assert!(prog.vertex_wgsl.contains("@location(3)"));
    assert!(prog.vertex_wgsl.contains("@location(5)"));
}

#[test]
fn malformed_glsl_and_invalid_wgsl_return_errors_without_panicking() {
    assert!(compile_shader("void main( { ???").is_err());
    assert!(compile_shader("#endif\nvoid main() {}\n").is_err());
    assert!(compile_shader("#else\nvoid main() {}\n").is_err());
    assert!(compile_shader("#error forced failure\nvoid main() {}\n").is_err());
    assert!(validate_wgsl("@vertex fn bad( -> {}", "vertex").is_err());
    assert!(
        validate_wgsl(
            "@fragment fn fs() -> @location(0) vec4<f32> { return 123; }",
            "fragment"
        )
        .is_err()
    );
}
