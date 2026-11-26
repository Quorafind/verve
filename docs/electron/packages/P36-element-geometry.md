# P36 元素几何：`client*`、`offset*` 与 `offsetParent`

**依赖**：P30、P31（行内片段）、P32 第二阶段第二部分前半（已合并）  **规模**：S
**修改**：`crates/verve-dom/src/bind/element.rs`（几何 getter）、`crates/verve-dom/src/layout_provider.rs`、`state.rs`（`Layout` 的新字段与它们的存放）；
`crates/verve-layout/src/engine.rs`（新的查询，必要时 `place.rs`）；`crates/verve-electron/src/page_layout.rs`（填新字段）；
`crates/verve-electron/tests/`（新测试 `geometry`，`forms.rs` 里为这个 bug 写的权宜）；`tests/electron/apps/geometry/`（新夹具）

## 目标

CodeMirror 6、Monaco、react-window 这类虚拟列表、Popper/Floating UI 都靠这几个属性量东西（L4 的硬性需求）。现在它们都不对：

- `clientWidth`/`clientHeight` 返回元素的 border box（`bind/element.rs` 的 `painted_part`，从 99aa31e8b 起如此）；`clientTop`/`clientLeft` 恒为 0。
- `offsetTop`/`offsetLeft` 返回视口坐标（含滚动与 `transform`）；`offsetParent` 恒为 `body`。
- P32 的 `forms.rs` 因此只能用 “border box − 4” 去算 `<input>` 的可视宽度（第二部分前半的总控修正），本包修好后改回 `clientWidth`。

本包让这些属性按 CSSOM View 与 Chromium 的行为回答。数值以 **Electron 39.8.10 的实测**为准（隐藏窗口、`--lang=en-US`、临时 profile），冻结进夹具。

## 背景（先读）

- `crates/verve-dom/src/layout_provider.rs`：`Layout { rects, scroll_offsets, scroll_extents, fragments, svg_boxes }` 与布局提供者的刷新规则；
  `Document::set_layout`（自己布局的绘制者报盒子的路径，没有提供者时用）。
- `crates/verve-dom/src/bind/element.rs`：`painted`、`painted_part`、`scrolled`、`content_size` 与 `offset*`/`client*`/`scroll*` 的 getter 表。
- `crates/verve-electron/src/page_layout.rs`：`PageLayout::install` 怎样把 `LayoutEngine` 的结果装进 `Layout`。
- `crates/verve-layout/src/engine.rs`（`rects`、`scroll_extent`、`scroll_offsets`、`fragments`）、`place.rs`（滚动、`sticky`、`translate` 怎样加进位置）、`props.rs`（盒子的边框、`position`）。
- P30 的「状态」：**滚动条是覆盖式的，不占布局**（Chromium 的经典滚动条占 15px，已记为差异）。所以 Verve 里“减去滚动条”恒为减 0，这与 Verve 自己的布局一致，不要为了像 Chromium 而在这里减 15。
- CSSOM View：`clientTop`、`clientWidth`、`offsetParent`、`offsetTop`、`offsetWidth`、`scrollWidth` 各节。

## 接口契约

`verve_dom::Layout` 追加两个字段（`Default` 为空；没有提供者、由绘制者 `set_layout` 报盒子时它们为空，getter 退回现在的行为，并在文档注释里写明）：

```rust
/// The `client*` box of every element that has a layout box and is not inline: the padding box
/// less the scrollbars (none in Verve: they overlay), relative to the border box's top left. Its
/// x and y are `clientLeft` and `clientTop`; unrounded.
pub client_boxes: Vec<(NodeId, Rect)>,
/// `offsetParent` and the border box relative to that parent's padding edge, in layout
/// coordinates: without transforms and without the scrolling of any box between them. Unrounded.
pub offset_boxes: Vec<(NodeId, OffsetBox)>,

pub struct OffsetBox { pub parent: Option<NodeId>, pub rect: Rect }
```

规则（CSSOM View；括号里是要实测确认的点）：

- **`clientTop`/`clientLeft`**：上、左边框宽。没有布局盒（`display: none`、`contents`、不在文档里）或盒是行内的：0。
- **`clientWidth`/`clientHeight`**：padding box 减滚动条。没有布局盒或行内：0。根元素（`document.documentElement`）：视口的宽高（不含滚动条）。
  （取整：Chromium 返回整数，按什么规则取整——四舍五入还是按位置对齐像素——用小数宽度和小数位置的盒子实测。）
- **`offsetParent`**：元素没有布局盒、是根元素或 `body`、或 `position: fixed` 时为 `null`。否则是最近的祖先中满足其一者：`position` 不是 `static`；是 `body`；
  元素自己是 `static` 且祖先是 `td`/`th`/`table`。（`transform`、`will-change`、`contain`、`filter` 的祖先是不是 `offsetParent`，Chromium 与规范的差别，实测；
  影子树里的元素不把 `offsetParent` 泄露到它不在的树里，按规范的 “retargeting” 处理。）
- **`offsetTop`/`offsetLeft`**：`offsetParent` 为 `null` 时，相对初始包含块（文档原点：视口坐标加页面滚动）；否则是元素 border box 的上、左边，减去 `offsetParent` 的 padding 边
  （其 border box 加 `clientTop`/`clientLeft`）。**不含** `transform`，**不随**两者之间（含 `offsetParent` 自己）的滚动变化。`offsetParent` 是 `body` 时，同样相对初始包含块（实测 `body` 有边框、外边距时）。
- **`offsetWidth`/`offsetHeight`**：border box 的宽高，不含 `transform`；行内元素取它各行片段的外接框（实测）。
- **`scrollWidth`/`scrollHeight`**：不溢出的元素等于 `clientWidth`/`clientHeight`（实测，修正现在若有的偏差即可，不重写滚动范围）。

这些都在布局引擎里算（它知道盒子的树、`position`、边框、滚动和平移），`LayoutEngine` 追加 `client_box(node)`/`offset_box(node)`（或同义的迭代器），
`PageLayout` 照现有字段的方式装进 `Layout`。verve-dom 的 getter 只读、取整、包装，不自己推定位祖先。

## 步骤

1. 探针（Electron 39.8.10）：一页里放下面每种情形各一个，读出 `client*`、`offset*`、`offsetParent`（用 id 表示）、`scrollWidth/Height`、`getBoundingClientRect`：
   边框与内边距不同的块；小数宽度与小数位置；`overflow: auto` 且被滚动过的容器里的子元素；`position: relative/absolute/fixed/sticky` 的祖先；
   `transform: translate/scale` 的元素与祖先；`table` 里静态与定位的单元格内容；跨两行的行内元素；`display: none`/`contents`；`body` 带边框和外边距；根元素；
   影子树里的元素。结果冻结成 `tests/electron/apps/geometry/expected.json`（照 forms 夹具的录制方式）。
2. 契约的 docs 提交（若需要改上面的字段）。
3. 布局引擎的两个查询与 `PageLayout` 的接线；verve-dom 的 getter。
4. `forms.rs` 里 “border box − 4” 的权宜改回 `clientWidth`。
5. 测试：`cargo test -p verve-electron --test geometry`（无头，比较夹具，容差 0：这些属性都是整数）；verve-layout 的单测覆盖引擎的两个查询。

## 验收

- `cargo test -p verve-electron --test geometry`、`--test forms`；`cargo test -p verve-layout`；`cargo test -p verve-dom`。
- 体积增量 ≤ 30 KB。

## 不做

经典滚动条的 15px（P30 的决定：覆盖式）；`getClientRects`/`getBoundingClientRect`（已对）；SVG 元素的 `offset*`（它们不是 `HTMLElement`）；
怪异模式（quirks mode）下 `body` 的 `client*`；`zoom` 属性；书写模式与 RTL 下滚动条在左边的情形。

## 状态

（实现者完成后填写）
