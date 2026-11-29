# P45 CSS 遮罩：`mask-image` 及其长写

**依赖**：P30（盒与绘制）、P35（图片与 SVG 的解码与栅格化）、P38（生成内容盒：Obsidian 的遮罩多在伪元素上）
**规模**：M  **修改**：`crates/verve-dom/src/css/`（`mask` 简写与长写、`-webkit-` 别名的计算值）、`crates/verve-layout/`（绘制项：
遮罩层）、`crates/verve-gpui/`（GPU 路径与 `--screenshot` 的软件画家都要按遮罩画）、`tests/electron/apps/masks/`（新）
**体积**：≤ 40 KiB

## 起因

P37–P39 合并后看 Obsidian 的列表：已完成的任务没有勾。勾是 `input[type=checkbox]:checked:after`——一个白色的 `::after`，用
`-webkit-mask-image: url("data:image/svg+xml,…")` 遮成勾形，盖在复选框的强调色上。画家不认遮罩，不遮就画成白方块盖住整个
复选框，于是临时改成「被图片遮罩的盒不画」（合并 d79bd183b），复选框现在显示但没有勾。兼容矩阵缺口 17。

Obsidian 的 `app.css` 有 11 条遮罩规则：已完成任务的勾；搜索框的放大镜（`.search-input-container:before`）与清除按钮
（`.search-input-clear-button:after`）；消息栏的图标（`--message-bar-icon`、`--closing-button-icon`）；PDF 查找栏；Bases 表头的
排序箭头；移动端导航栏文字的渐隐（`linear-gradient`）。图标类都是 `url(data:image/svg+xml,…)`，在 `::before`/`::after` 上，配
`mask-size`（`cover`、`65%`）、`mask-position`（`52% 52%`）、`mask-repeat: no-repeat`。

## 目标与契约（Chromium / Electron 39.8.10 的行为为准）

- 属性：`mask-image`（`none`、`url()`、`linear-gradient()`/`radial-gradient()`，可多层）、`mask-size`、`mask-position`、`mask-repeat`、
  `mask-origin`、`mask-clip`、`mask-mode`（`alpha` 与 `luminance`；`url()` 的图片默认按 alpha）、`mask-composite`，以及 `mask` 简写；
  `-webkit-mask-*` 是同一组属性的别名（Chromium 两者共用计算值），`-webkit-mask-composite` 的旧关键字按 Chromium 映射。
- 绘制：遮罩作用于整个盒及其后代（与 `opacity` 一样建立层叠上下文），图层按 `background-*` 的同样规则铺放；`url()` 的 SVG
  按其固有尺寸或 `mask-size` 栅格化（复用 P35 的 SVG）；数据 URL 与相对 URL 都要支持。
- 命中测试不受遮罩影响（Chromium：遮罩不改变命中区域）。
- 去掉 d79bd183b 的临时做法（被图片遮罩的盒不画）。

## 步骤

1. **观察 Electron 39.8.10**：写夹具应用 `tests/electron/apps/masks/`（每格一种：图片遮罩的各种 `size`/`position`/`repeat`，渐变遮罩，
   多层与 `composite`，`luminance`，遮罩在伪元素上，**原样照抄 Obsidian 的勾、放大镜、清除按钮三条规则**），截图脚本参照
   `E:\verve-test\p38\capture-offscreen.js`。**由协调者在 Electron 上运行**。
2. **实现**：计算值、绘制项、GPU 与软件两条画法；P33 的增量（改遮罩只重画）。
3. **测试**：verve-dom 的计算值测试；verve-layout 的绘制项测试；`verve-gpui` 的像素对照（形状的墨迹，`--screenshot` 不画文字）。
4. **Obsidian**：协调者截图，已完成任务有勾，搜索框有放大镜。

## 验收

- 夹具页与 Electron 的图在容差内一致；Obsidian 的勾、放大镜、清除按钮在。
- 各套件与像素测试通过；体积 ≤ 40 KiB；兼容矩阵缺口 17 与缺口 14 关闭。

## 不做

`mask-border-*`；SVG 的 `<mask>` 元素作为 CSS `url(#id)` 引用（若成本高，记下）；`clip-path` 另说。

## 状态

**步骤 1（夹具）**：`tests/electron/apps/masks/`——560×800，54 格（5 列 × 11 行，格 108×68，第 i 格左 `4 + 111·((i−1)%5)`、上 `4 + 72·⌊(i−1)/5⌋`），
1–17 图片遮罩的 size/position/repeat，18–20 origin/clip，21–22 只有 viewBox 的 SVG 与相对 URL，23–26 渐变，27–33 多层与 composite（含 `-webkit-` 关键字），
34–37 `mask-mode`，38–40 简写，41–44 别名，45–47 伪元素，48–50 后代、阴影、命中，51–54 Obsidian 的勾（选中/未选中）、放大镜、清除按钮（三条规则从 `app.css` 逐字复制）。
`expected-chromium.png` 与 `masks.json`（Electron 39.8.10）已入库/在草稿目录。Electron 的观察：`-webkit-mask-*` 与 `mask-*` 共用计算值（一个写，另一个读到）；`mask-composite` 的旧关键字
（`xor`、`destination-out`）在两个名字下原样显示；`mask-mode` 初值 `match-source`，对渐变与图片都按 alpha；`mask-origin`/`mask-clip` 初值 `border-box`；`mask-size` 初值 `auto`；
遮罩不改变命中（c50 两点都命中盒子）；`mask-clip` 之外（含 `box-shadow`）全部被遮掉。

**步骤 2–3（实现）**：
- verve-dom：`mask` 简写展开成八个长属性（含逐层的 composite/mode）；`-webkit-mask*` 在 `set_declared` 与 `getComputedStyle` 里归一成 `mask*`；初值；`mask-image` 与伪元素的
  `background-image`/`mask-image` 的 `url()` 会被请求（`sync_images`）；`url("…\"…")` 的转义按 CSS 字符串读。
- verve-layout：`mask.rs`——`MaskStyle` 读样式，`MaskItem`（边框盒、所在滚动容器、每层的 `Fill`、composite、luminance）；每层按背景层同一套规则铺放（`background::read_prefixed`，
  `mask-origin` 初值 `border-box`）；带遮罩的盒是层叠上下文，它与后代放在 `PushMask`/`PopMask` 之间；`DisplayList::placed_masked` 给每个条目所在的遮罩（含滚动位移）。
  去掉了「被图片遮罩的盒不画」（`masked()`、`opacity_of`）。改遮罩走 `replace`（只重画不重排；`calm` 对带遮罩的盒为假）。
- verve-gpui：计划里 `Shape::MaskBegin/MaskEnd`（各层的形状已在窗口坐标）；软件画家把组画成一张图，每层画成覆盖率（alpha 或亮度）按 composite 合并后乘进去（`masked.rs`）；
  窗口里同一张图经 GPUI 画出（`Pictures::masked` 按内容缓存、没画的下一帧放掉），组内的文字在其上不经遮罩画出（软件画家没有字体）；设备像素比按缩放画。

**没做 / 偏差**：渐变层的 `mask-size`/`mask-position`（整块盒填满，同渐变背景）；只有 viewBox 的 SVG 取 `<img>` 的 150×150 而不是「适配区域」；窗口里遮罩组内的文字不被遮；
`mask-clip: padding-box/content-box` 对渐变层不生效；`mask-border-*`、`<mask>` 元素、`mask-type` 不做；`mask-composite` 的其余旧关键字（`source-atop` 等）当 `add`；`mask-position-x/-y` 长属性未读。

**测试**（未跑，由协调者运行）：见下面「要跑的测试」。

**要跑的测试**（一次一条）：

```
cargo test --locked -p verve-dom css::shorthand
cargo test --locked -p verve-dom --test css the_webkit_mask_names
cargo test --locked -p verve-layout --test behavior a_masked_box
cargo test --locked -p verve-gpui --features jit --lib plan::tests
cargo test --locked -p verve-gpui --features jit --lib screenshot::tests::a_mask
cargo test --locked -p verve-gpui --features jit --test masks
cargo test --locked -p verve-gpui --features jit --test masks -- --ignored
```

**第二轮**（中央第一次跑 `7ef53cfc6`：所有图片遮罩都不画；`electron.exe` 比预算大 72,704 字节）：
- 原因：`verve-electron/src/page_images.rs` 的 `names_in` 只从 `PaintItem::Image` 与 `Box` 的背景里数出「画面用到的图」，遮罩层的 `Fill::Picture`
  在 `PushMask` 里，没被数到，所以那张图从不解码、不进图片表，遮罩层画不出，第一轮的规则「图没到的遮罩什么都不显示」把盒藏了。
  请求（`sync_images`）、`data:`/相对 URL 的读取、SVG 路径、布局里的键都是对的，与背景一致。
- 修：`names_in` 也数遮罩层里的图（按遮罩盒与视口的距离，同背景）；`draws_pictures` 与布局 `repaint::pictured` 把带图的 `PushMask` 算作有图。
- 测试：verve-dom `a_mask_image_is_asked_for_on_an_element_and_on_generated_boxes`（元素、`::before`、`::after`、`-webkit-mask`）；
  verve-layout `a_mask_image_layer_has_the_picture_that_arrived`；verve-electron `the_picture_of_a_mask_is_named_and_decoded_with_the_box_it_masks`；
  verve-gpui `a_mask_made_of_a_picture_shows_the_box_where_the_picture_is`。
- 体积：`Pictures::masked` 原来用 `format!("{mask:?}{shapes:?}")` 做缓存键，让整套 `Debug`（`Command`、`Shape`、`Paint`、`Fill`、`MaskPlan`…）和浮点格式化
  留在发行版里；改成对（列表修订号、缩放、图片表、遮罩框、组内各形状的位置）直接哈希（`Shape::place`）。预计省下的是这些 `Debug` 实现；没量过，由协调者量。
  其余第一轮的新增（简写展开、遮罩读样式、合成函数）按行数估计只占几 KiB，没动。

**第二轮要跑的测试**（一次一条）：

```
cargo test --locked -p verve-dom --test canvas a_mask_image_is_asked_for
cargo test --locked -p verve-layout --test images a_mask_image_layer
cargo test --locked -p verve-electron --lib page_images::tests::the_picture_of_a_mask
cargo test --locked -p verve-gpui --features jit --lib screenshot::tests::a_mask
cargo test --locked -p verve-gpui --features jit --test masks -- --ignored
```

**第三轮**（`591b27643` 之后：格 22、53、54 无墨；体积 +65,536）：
- 格 53/54（Obsidian 的放大镜与清除钮）：遮罩是只有 `viewBox`、没有 `width`/`height` 的 SVG（`%27` 引号）。图片表给它 `<img>` 的 150×150 自然尺寸，
  `mask-size: auto` 就铺 150×150 的一块，16×16 的盒只露出图的左上角，那里没有笔画，所以没有墨。Chromium 把这种图（有比例、无尺寸）的 `auto` 当作适配定位区。
  修：`verve_dom::canvas::is_ratio_only_svg`；`BgPicture` 记下 `ratio_only`，`fill` 里先把自然尺寸按 `contain` 缩进定位区再算图块（背景图同理）。
  格 21（同一问题）也因此不再列入 `LATER`。`data:` 的百分号解码、单引号属性的 `svg_size`、`::before`/`::after` 取得遮罩层都没有问题。
- 格 22（相对的 `mask.svg`）：`Document::sync_images` 在 `update()` 里发出 `Request::Image`，而渲染进程每轮的 `drain` 先于下一次 `pump_loads` 调
  `take_requests()`，把请求当作「给宿主的请求」取走（宿主不答图片），装载器从没收到。`data:` 地址在 `sync_images` 里当场读，所以没碰到。
  修：页面在装载（`load.active`）时，`take_requests` 把 `Image`/`LoadFont` 留给下一次 `pump_loads`；`pending_loads` 与 `is_loading` 把它们算进去，
  这样 `next_due` 会在 5 ms 后叫醒页面。
- 体积：`masked.rs` 的 `Move::shape`（把每种形状逐字段复制一遍）改成克隆后就地搬动，各形状共用 `Move::place`。没有符号（发行版无调试信息），
  这一项只估计省 1–3 KiB；其余要靠 `cargo bloat` 的实测来找。

**第三轮要跑的测试**（一次一条）：

```
cargo test --locked -p verve-dom --test load a_picture_a_style_names
cargo test --locked -p verve-layout --test images a_drawing_with_only_a_viewbox
cargo test --locked -p verve-gpui --features jit --test masks -- --ignored
```
