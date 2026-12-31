// 原始画布与读回路径均使用左上角原点。纹理格式负责 BGRA 通道顺序，逐像素读取避免滤波。
@group(0) @binding(0) var src: texture_2d<f32>;

@vertex fn fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(f32((i << 1u) & 2u) * 2.0 - 1.0, f32(i & 2u) * 2.0 - 1.0, 0.0, 1.0);
}

@fragment fn opaque(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    return vec4f(textureLoad(src, vec2i(pos.xy), 0).rgb, 1.0);
}

@fragment fn straight(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    // 先量化后反预乘，与 CPU 导出的半浮点和 8 位像素取整规则一致。
    let c = floor(clamp(textureLoad(src, vec2i(pos.xy), 0), vec4f(0.0), vec4f(1.0)) * 255.0 + 0.5);
    if c.a == 0.0 { return vec4f(0.0); }
    return vec4f(floor(c.rgb * 255.0 / c.a + 0.5), c.a) / 255.0;
}
