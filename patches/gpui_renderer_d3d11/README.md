# gpui_renderer_d3d11

The Direct3D 11 renderer for [GPUI](https://gpui.rs) draws scenes for the
[Windows backend](https://crates.io/crates/gpui_platform_windows). It manages
graphics devices, textures and the atlas used to draw sprites.

Windows applications get this renderer through
[gpui_platform](https://crates.io/crates/gpui_platform). No separate renderer
dependency is needed.

[API reference](https://docs.rs/gpui_renderer_d3d11)

## Verve 本地补丁

来自 [Quorafind/gpui 的锁定版本](https://github.com/Quorafind/gpui/tree/156ab9d44f90f732703f4a99cee0c07a3ac12875/crates/gpui_renderer_d3d11)，
依照随附的 Apache-2.0 许可证使用。升级时应与根目录的 GPUI 提交同时更新。

Verve 将 Cargo 工作区依赖展开为独立清单，在 `gpui_renderer_d3d11.rs`
导出 `video.rs`。仅 Windows Direct3D 11 渲染器受影响。

- `directx_atlas.rs` 在 `Window::paint_image` 调用期间按真实图片 ID 匹配共享纹理。
  图集条目持有帧租约，图片淘汰或设备重建时释放。导入失败交回调用方绘制 CPU 帧。
- `directx_renderer.rs` 在原彩色精灵批次中绑定导入的 SRV，并在每次绘制后提交完成栅栏。
  NV12 的 R8 和 R8G8 视图共用同一资源，分别绑定 t0 和 t4。BGRA 只使用 t0。
  解码器在帧交接前提交就绪栅栏，只有租约全部归还并完成最后一次读取才可复用该槽。
- `shaders.hlsl` 通过纹理编号最高位区分独立视频纹理，次高两位分别标记 NV12 和 BT.601。
  在正常图像采样时将有限范围 NV12 转为 RGB，未指定 BT.601 时使用 BT.709。
  它们无需图集留边，借用 tile 的 padding 字段传递 CSS 透明度以覆盖 MF 不确定的 alpha。
  交叉编译应重新生成匹配本补丁的着色器文件。

设置 `VERVE_VIDEO_TRACE` 可查看实际绘制帧序号、完成值和回退原因。
