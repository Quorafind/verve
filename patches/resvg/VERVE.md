# Verve 本地补丁

来源为 crates.io 上的 `resvg 0.46.0`，沿用原许可证。
工作区仍可同时使用其他版本；这里只替换 `0.46.0`。

- 滤镜输入和输出共用设备像素坐标域，并受原有图层大小上限约束。
- `feDisplacementMap` 将位移量按 X／Y 变换换算一次，不重复乘 `scale`。

改动在 `src/filter/mod.rs` 与 `src/filter/displacement_map.rs`。
用 `cargo test -p verve-layout --test svg_displacement` 验证像素和区域限界。
