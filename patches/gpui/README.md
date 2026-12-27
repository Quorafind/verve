# GPUI 圆角 quad 实验补丁（审计中，未合入正式构建）

这个补丁针对 Verve 当前锁定的 `gpui 0.3.0`（Quorafind fork，`156ab9d44f90f732703f4a99cee0c07a3ac12875`）：

- 实验机制：有背景的 quad 直接提交为一个 SDF primitive，只有“纯边框、没有背景”的 quad 继续走内部矩形加四条 strip（并已移除提前返回后的 `if has_background` 死代码分支）；
- 不改变无背景无边框的 quad 的剔除行为。

## 固定可见工作量基准与真实路径像素验证（2026-12-27）

设备与条件：Windows x86_64、D3D11 离屏 `2048×2048`（`clipped=0, visible_ratio=1.0000`）、NVIDIA GeForce RTX 5060（非 WARP）、ABBA 对称轮次、32 帧/轮全部有效 GPU 时间戳。

1. **真实绘制路径全像素验证**（`HeadlessAppContext` + `Window::paint_quad` → `D3D11HeadlessRenderer`，未打补丁 `156ab9d` vs 补丁版）：
   - 覆盖 6 类场景（`small_rounded_alpha`、`large_rounded_alpha`、`bordered_rounded_bg` 含不透明与半透明边框、`opaque_rounded_bg`、`clipped_rounded_bg_and_border`、`overlapping_order_mix`）× 2 种缩放（`scale=1.0` 512×512、`scale=1.5` 384×384），共 12 组全帧比对均为 `differing=0 max_diff=0`。
2. **零裁剪固定可见工作量结果**（替代早期 640×640 裁剪失真的尺寸扫描）：
   - 固定 64 个完整可见 quad（`side` 从 `16` 扫到 `240`）：
     - `16–96 px`：单 primitive 更快（`13.76–21.79 µs` vs 拆条 `19.97–24.03 µs`，约 `1.10×–1.46×`）；
     - **`≥128 px` 发生反转**：`128×128` 时单 primitive `29.07 µs` 已略慢于拆条 `28.03 µs`；`192×192` 为 `48.72 vs 39.42 µs`；`240×240` 为 `69.60 vs 51.14 µs`（无条件单 primitive 反而慢 **36%**，因为大面积内部像素被迫全程执行圆角 SDF）。
   - 固定总可见面积 `262,144 px²`：
     - `16×16 × 1024`：`45.31 µs` vs `313.78 µs`（`6.92×`）；
     - `32×32 × 256`：`20.56 µs` vs `52.22 µs`（`2.54×`）；
     - `64×64 × 64`：`16.22 µs` vs `22.11 µs`（`1.36×`）；
     - `128×128 × 16`：`15.94 µs` vs `16.30 µs`（`1.02×`）；
     - `256×256 × 4`：`15.66 µs` vs `15.47 µs`（`0.99×`）。

**当前结论：** 本补丁**不合入 0.2.0 正式构建**。大面积圆角 quad 上无条件单 primitive 存在 GPU 负收益；若未来在包含大量小圆角 quad 的 UI 场景中采用，应增加尺寸/面积阈值（小面积走单 primitive、大面积保留拆条），再重新验收。

## 隔离验证方式

在独立的 GPUI fork 工作副本根目录执行：

```powershell
git apply C:\path\to\verve\patches\gpui\0001-draw-background-quads-as-one-primitive.patch
cargo test --offline -p gpui --lib test_background_rounded_quad_is_one_primitive
cargo test --offline -p gpui --lib test_large_or_bordered_background_quad_is_one_primitive
cargo test --offline -p gpui --lib test_border_only_rounded_quad_keeps_split_path
```

当前根 `Cargo.toml` 仍指向固定 git revision `156ab9d`，此补丁不会被正式构建加载。
