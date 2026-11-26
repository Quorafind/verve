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
- `crates/verve-electron/src/page_layout.rs`：`PageLayout::install` 怎样把 `LayoutEngine` 的结果装进 `Layout`，以及装几何提供者。
- `crates/verve-layout/src/engine.rs`（`rects`、`scroll_extent`、`scroll_offsets`、`fragments`）、`place.rs`（滚动、`sticky`、`translate` 怎样加进位置）、`props.rs`（盒子的边框、`position`）。
- P30 的「状态」：**滚动条是覆盖式的，不占布局**（Chromium 的经典滚动条占 15px，已记为差异）。所以 Verve 里“减去滚动条”恒为减 0，这与 Verve 自己的布局一致，不要为了像 Chromium 而在这里减 15。
- CSSOM View：`clientTop`、`clientWidth`、`offsetParent`、`offsetTop`、`offsetWidth`、`scrollWidth` 各节。

## 接口契约

`verve_dom::Document` 追加一个按节点回答的提供者，与 `RangeProvider` 同一做法（布局提供者每次布局不建表；脚本读 `client*`/`offset*` 时才向引擎要这一个节点的答案，所以滚动、选区变化后永远是新的）：

```rust
/// What `client*` and the `offset*` properties read for one element, in layout coordinates.
pub struct Geometry {
    /// Its padding box (less the scrollbars, none in Verve: they overlay) relative to its border
    /// box's top left: x and y are `clientLeft` and `clientTop`. Unrounded. `None` for an element
    /// with no layout box or an inline one: `client*` and `scroll*` read 0.
    pub client: Option<Rect>,
    /// Where it is for `offsetTop`, `offsetLeft`, `offsetWidth`, `offsetHeight` and `offsetParent`.
    /// `None` for an element with no box and nothing on a line.
    pub offset: Option<OffsetBox>,
}

/// `offsetParent` and the border box relative to that parent's padding edge, in layout
/// coordinates: without transforms and without the scrolling of any box between them (a sticky
/// box's push is in it). Unrounded. Without a parent the box is relative to the document's origin
/// (the viewport when it is fixed); with the `<body>` as the parent, to the root element's border
/// box, or to the `<body>`'s when that is positioned. Of an inline element, `x` and `y` are those
/// of its first line fragment and the size is that of all its fragments' bounding box; of the
/// `<body>`, `x` and `y` are 0.
pub struct OffsetBox { pub parent: Option<NodeId>, pub rect: Rect }

pub type GeometryProvider = Box<dyn Fn(NodeId) -> Geometry>;
Document::set_geometry_provider(&self, Option<GeometryProvider>)
```

没有提供者时（绘制者自己布局并 `set_layout` 的路径）getter 退回画出的 border box：`client*`/`offset*` 是它，`clientTop/Left` 为 0，`offsetParent` 是 `body`。
`LayoutEngine::{client_box, offset_box}(node)` 回答它们，`PageLayout` 装提供者。

规则（CSSOM View，数值与例外都是 Electron 39.8.10 的实测，见「状态」；`geometry` 夹具冻结了它们）：

- **取整**：一律四舍五入（半个像素向正无穷进：`-10.5` 得 `-10`，`10.5` 得 `11`），对元素自己的 border box 的位置与大小各取各的；
  **不**按位置对齐像素（`x = 14.5`、宽 `50.5` 的盒子 `offsetWidth` 是 `51`，不是 `50`）。
- **`clientTop`/`clientLeft`**：上、左边框宽。没有布局盒（`display: none`、`contents`、不在文档里）或盒是行内的：0。
- **`clientWidth`/`clientHeight`**：padding box 减滚动条。没有布局盒或行内：0。根元素（`document.documentElement`）：视口的宽高（不含滚动条），`clientTop/Left` 是它的边框；
  `body` 与其他元素一样（标准模式）。**表格**的 `clientWidth/Height` 是它的 border box（`border: 3px` 的 80 × 30 的表读 80 × 30，`clientTop/Left` 仍是 3）。
  表行与行组有盒：它们的 `client*` 是它们的大小（行 `101 × 36`）。
- **`offsetParent`**：元素没有布局盒、是根元素或 `body` 时为 `null`；`position: fixed` 且在视口里（没有会成为固定定位包含块的祖先）时为 `null`；有这样的祖先（`transform` 等，见下）时就是那个祖先，**不论它与固定盒之间有没有定位的祖先**
  （探针：`transform` > `relative` > `fixed` 读 `transform` 的那个），该祖先在固定盒看不见的影子树里时按下面的规则继续向上，是根元素时向上找 `body`。
  否则是最近的祖先中满足其一者：`position` 不是 `static`；**`transform`、`will-change: transform`、`filter`、`perspective`、`contain: layout/paint` 的祖先**
  （实测：Chromium 把它们都当 `offsetParent`，规范不会；Verve 的 `BoxProps::contains_fixed` 是这一集合的子集：缺 `container-type`、`content-visibility`、`will-change: translate|rotate|scale`，那是 P30 的）；是 `body`；元素自己是 `static` 且祖先是 `td`/`th`/`table`（按标签名，不按 `display`）。
  影子树里的元素：祖先若在一棵该元素看不见的影子树里（元素是被分发进槽的光明树节点，祖先在槽所在的影子树里），**跳过它继续往上**（不是换成宿主）；
  影子树里的元素可以得到宿主与宿主的光明树祖先。
- **`offsetTop`/`offsetLeft`**：元素 border box 的上、左边，减去 `offsetParent` 的 padding 边（其 border box 加 `clientTop`/`clientLeft`）。
  `offsetParent` 为 `null` 时相对初始包含块（文档原点）；是 `body` 时：`body` 定位了则相对 `body` 的 border box（不减它的边框），没定位则相对根元素的 border box（根元素有外边距时少那么多），
  但放在初始包含块里的（绝对定位又没有定位祖先）仍相对文档原点。都**不随页面滚动变化**；`position: fixed` 且 `offsetParent` 为 `null` 时是视口坐标
  （页面滚动后仍是 `top`/`left`）。`body` 自己恒为 0（有外边距、边框、定位时也是 0）；根元素自己是它的 border box 的位置（外边距）。
  **不含** `transform`，**不随**两者之间（含 `offsetParent` 自己）的滚动变化；**含** `position: relative` 的偏移，也**含** `position: sticky` 贴住后被推出的距离
  （实测：滚动 40、`top: 0` 的 sticky 盒，`offsetTop` 比它自然的位置多 20）。
  行内元素：上、左取它**第一个**行片段的上、左（不是各片段外接框的）。表行与行组是它们的格的外接框，`offsetParent` 是 `table`；只包着块的行内元素有块的范围，没有内容的行内元素是零大小的点，
  两者的 `offsetParent` 照常找（不是 `null`）。
- **`offsetWidth`/`offsetHeight`**：border box 的宽高，不含 `transform`；行内元素取它各行片段的外接框的宽高。
- **`scrollWidth`/`scrollHeight`**：不溢出的元素等于 `clientWidth`/`clientHeight`（行内元素为 0）；溢出的元素这里不改，继续用引擎的滚动范围。
- **滚动条**：覆盖式，不占布局（P30 的决定）。实测 Chromium 的经典滚动条占 15px（`overflow: auto` 且溢出的盒 `clientWidth` 少 15，`overflow: scroll` 的两个方向都少，
  页面溢出时根元素与 `body` 少 15），已记为差异，夹具里的容器用 `scrollbar-width: none` 避开它。

这些都在布局引擎里算（它知道盒子的树、`position`、边框、滚动和平移），`LayoutEngine` 追加 `client_box(node)`/`offset_box(node)`（或同义的迭代器），
`PageLayout` 装上面的提供者。位置从布局空间里取（`laid.origin`，未滚动、未平移），所以滚动与 `transform` 自然不在里面。verve-dom 的 getter 只读、取整、包装，不自己推定位祖先。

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
