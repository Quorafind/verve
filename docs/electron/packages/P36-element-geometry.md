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

**做了什么**

- 探针：真实 Electron 39.8.10（Windows，隐藏窗口，`--lang=en-US`，`force-device-scale-factor=1`，临时 profile）读了夹具页 `tests/electron/apps/geometry/index.html`
  的 98 个元素，结果冻结为 `expected.json`（`main.js` 在设了 `VERVE_GEOMETRY_OUT` 时写它并退出，录制方式同 forms 夹具）。另用扫描页（8 个小数位置 × 8 个小数宽度，各带不同的内边距）、
  负数偏移页与经典滚动条页单独探了取整、负数、经典滚动条，那几页不在夹具里。
- 规则按实测改了任务书（单独的 `docs(electron)` 提交），见上面「规则」。要点是：取整就是四舍五入、不按位置对齐；`transform`/`will-change: transform`/`filter`/`perspective`/
  `contain: layout|paint` 的祖先都是 `offsetParent`；`body` 与根元素自己的 `offsetTop/Left` 是 0；sticky 的推移算进 `offsetTop`、滚动不算；行内元素的位置取第一个片段、大小取外接框；
  被分发进槽的节点跳过影子树里的定位祖先；`position: fixed` 的 `offsetParent` 是 `null`，除非有会装固定盒的祖先，位置是视口坐标。
- `verve_dom` 追加按节点回答的 `set_geometry_provider`、`Geometry`、`OffsetBox { parent, rect }`（`feat(dom)`；第二轮由每次布局建表改成按节点，见下）。
- `verve-layout` 新模块 `geometry.rs`：`LayoutEngine::{client_box, offset_box}`；位置取自布局空间（`laid.origin`），`Placed` 追加 `sticky`（每盒被推的距离），
  行内元素的行片段另算一份布局空间的（读到行内元素或只含行内元素的元素时才算，`OnceLock`）。`PageLayout` 装提供者（`feat(layout)`）。
- verve-dom 新模块 `bind/geometry.rs`：`client*`、`offset*`、`offsetParent`、`scroll*` 的 getter 向提供者要节点的答案并按“半个像素向上”取整；没有盒或行内元素的 `scrollWidth/Height` 为 0（`fix(dom)`）。
  没有提供者时（只报 `rects` 的测试提供者、绘制者自己布局并 `set_layout` 的路径）退回原来的行为：`client*`/`offset*` 是画出的 border box、`clientTop/Left` 为 0、`offsetParent` 是 `body`。
- `forms.rs` 里 “border box − 4” 的权宜改回 `clientWidth`。
- 测试：`crates/verve-electron/tests/geometry.rs` 里新的 `the_geometry_fixture_reads_as_chromium_read_it`（该文件早已存在，装的是另一件事的页面几何测试，所以新测试放进去而不是另起文件）；
  `crates/verve-layout/tests/geometry.rs`（引擎的两个查询）；`crates/verve-dom/tests/layout_provider.rs` 里一个读表、取整、无盒的测试。

**没做/已知差异**

- 滚轮滚动后 sticky 盒的 `offsetTop` 过时的问题（第一轮的已知差异）随按节点提供者消失：读的时候才算。
- 夹具测试只比较不溢出的盒的 `scrollWidth/Height`（它们等于 `client*`）；溢出盒的滚动范围是引擎自己的（P30），不在本包。
- 行内元素不是盒：`position: relative` 的 `<span>` 在 Verve 里不是 `offsetParent`（Chromium 里是，夹具 `rs`/`ria`/`rsabs`）。
- Chromium 把小于 1px 的非零边框加宽为 1px（`border: 0.5px` 的 `clientLeft` 为 1，`offsetWidth` 多出 1）；Verve 的边框保持 0.5px。夹具里没有放它。
- 经典滚动条：Chromium 的 `overflow: auto` 且溢出的盒 `clientWidth` 少 15（实测 100px 宽的盒读 85），`overflow: scroll` 的盒两个方向都少（85 × 35），页面溢出时根元素与 `body` 的 `clientWidth` 少 15（585）。
  Verve 是覆盖式滚动条，不占布局，不跟（P30 的决定）。夹具的容器用 `scrollbar-width: none`。
- 没有按位置对齐像素的取整（Chromium 也没有，探针：宽 50.5、位置 14.5 的盒 `offsetWidth` 为 51）。怪异模式、`zoom`、RTL 滚动条在左边，仍不做。
- 体积：总控第三轮量得 release 增 22,528 字节（预算 30 KB）。
- 给其他包：P32 第二部分后半若还在读 “border box − 边框” 的地方，可以直接用 `clientWidth`/`clientHeight`（整数，半个像素向上取整）。

**实测记录（Electron 39.8.10，夹具 `expected.json`）**

- 取整：`offsetLeft`/`offsetTop`/`client*`/`offsetWidth` 都是 `floor(x + 0.5)`；`-10.5` 读 `-10`，`-10.6` 读 `-11`，`-0.5` 读 `0`。小数扫描里没有一处与位置有关：
  位置 `20.25`、大小 `15.375` 的盒 `offsetWidth` 为 15（按位置对齐会得 16）。
- `body`（外边距 `5px 7px`、边框 3、内边距 `2px 4px`）：`offsetTop`/`offsetLeft` 为 0，`offsetParent` 为 `null`，`clientTop/Left` 为 3，`clientWidth` 580（视口 600）；
  根元素 `clientWidth/Height` 为视口（600 × 400，`overflow: hidden` 时无滚动条）、`offsetHeight` 为 `body` 的 border box 加上下外边距。
- 页面滚动了 40 之后，以 `body` 为 `offsetParent` 的元素的 `offsetTop` 不变（文档坐标）；`position: fixed` 的盒的 `offsetTop` 是 `top`（视口坐标，20），`offsetParent` 为 `null`；
  固定盒在 `transform` 祖先里时，`offsetParent` 是该祖先（探针 `extra`：`tr-fixed`，`offsetTop` 9 `offsetLeft` 7）。
- 带滚动的容器夹在元素与 `offsetParent` 之间（`overflow: auto`，`scrollTo(12, 30)`）：子元素的 `offsetTop/Left` 不变；定位容器自己滚了 25，其中的绝对盒仍是 `top: 40`。
- sticky：容器滚 40、盒 `top: 0`，`offsetTop` 比不贴时多 20（425 对 405）。
- 表格：`td`/`th` 的 `offsetParent` 是 `table`，位置从 table 的 padding 边（`border-spacing` 3 时第一个单元格在 3,3）；`position: relative` 的 `td` 跳过 `table`，得 `body`；
  `td` 里静态的 `div` 得 `td`；`<td>` 内容默认垂直居中（夹具里用 `vertical-align: top` 避开）。
- 行内元素跨两行：`offsetLeft/Top` 是第一个片段的（30、10），`offsetWidth/Height` 是外接框的（50、10），`clientWidth/Height`、`scrollWidth/Height` 为 0，`offsetParent` 是最近的有盒祖先里的 `offsetParent` 者。
- `display: none` 与 `display: contents` 的元素：所有读数为 0、`offsetParent` 为 `null`；`contents` 的子元素照常；`visibility: hidden` 与有盒元素一样；脱离文档的元素全 0、`null`。
- 影子树：影子树里的元素可以以宿主为 `offsetParent`；宿主静态时，影子树里的静态元素得到宿主的光明树里的最近的定位祖先；被分发进槽的节点，其槽所在影子树里的定位 `div` 被跳过，得 `body`
  （不是宿主，也不是那个 `div`）。
- `<input type=text>`（`box-sizing: border-box; width: 80px; height: 24px`）：`clientTop/Left` 2，`clientWidth` 76，`clientHeight` 20。
- 溢出而不是滚动的盒（`overflow: visible`，子元素 140 × 70）：`scrollWidth/Height` 为 140、70，`clientWidth/Height` 为 80、30；`overflow: auto` 且有内边距 2、边框 1 的盒：`scrollWidth` 144（内容 140 加两侧内边距）。


**第二轮（总控的中央运行与评审之后）**

- 夹具测试窗口：探针是无框窗口，测试窗口有框。真实 Electron 39.8.10 里有框的 600 × 400 窗口给页面 584 × 361（`useContentSize` 时 600 × 400，窗口外框 616 × 465）；
  无头 shell 却把外框尺寸当视口（616 × 439）。`fix(electron)` 让无头窗口把内容尺寸给页面（GPUI shell 本来就发 `content`，没有这个错），并加了无头测试；
  `headless.rs` 里依赖外框宽度的测试加了 `frame: false`。测试窗口改成探针的（`frame: false, useContentSize: true`）。其他有框窗口的测试（`forms`、`input`、`images`、旧的 `geometry`）
  的视口小了 16 × 39；第三轮总控跑了它们，只有 `devtools.rs` 冻结了旧的外框视口（已改）。
- 表格：夹具里的表改成 `table-layout: fixed`、显式表宽与格宽，不再依赖 verve-layout 的自动表格宽度（那是 P30/P33 的）。
- 控件的 `scrollWidth/Height`：`inp` 读 173 是 taffy 叶子的内容尺寸（控件按默认 `size` 量出来的固有宽度），不是它里面的东西。控件（`BoxProps::draws_itself`）的滚动范围现在只来自它自己的文字行（`fix(layout)`）。
  同一提交修了 S5：一块行内容的滚动范围用的是边框而不是末端内边距（`border-top: 1px` 的 40px 高的块读 41）。
- M1：表行、行组、只包着块的行内元素、空行内元素现在有 `offset*`（行与行组是格的外接框、`client*` 是自己的大小，`offsetParent` 是 `table`；空行内元素是零大小的点，有 `offsetParent`）。
- M2：固定盒的 `offsetParent`：视口里的为 `null`；有变换祖先时是它（实测 `transform` > `relative` > `fixed` 读 `transform` 的，没有评审以为的“停在定位祖先”）；
  祖先在看不见的影子树里时继续向上（实测 `slotted-fixed` 读 `body`）；根元素不算，向上找 `body`。
- S1：探针：`body` 定位了则相对它的 border box（abs `top: 10px` 在边框 2 的 `body` 里读 12），没定位则相对根元素的 border box（根元素外边距 3 时读少 3；放在初始包含块里的 abs 仍读自文档原点）；
  根元素自己的 `offsetTop/Left` 是它的外边距。已修，夹具里 `positioned-body.html`、`html-margin.html`。
- S2：探针：表的 `clientWidth/Height` 是 border box（`border: 3px` 的 80 × 30 表读 80 × 30，`clientTop/Left` 3）。已修。
- S4（同时 S3）：两张按布局建的表换成按节点的 `set_geometry_provider`（见「接口契约」），每次布局不再建任何东西。
- S5：见上，S6：夹具补了负数小数偏移（`neg*`）、`tr-fixed` 一族（`trf*`、`slotted-fixed`）、相对定位的行内（`rs`）、`card`/`empty-span`、`tbody`/`tr`、有边框的表（`btbl`）。`expected*.json` 都由 Electron 39.8.10 重新录制。
- 夹具测试里 `GAPS` 列出的元素（`card`、`empty-span`、`ibox4`、`rs`、`ria`、`rsabs`）不比较，原因在测试里：只包着块的行内元素的宽度读容器宽（Chromium 572，Verve 读块的 30）、
  空行内元素的位置（Chromium 在它流到的地方，Verve 在所在盒的内容原点）、定位的行内元素不是盒（上面）。这些是给 P30/P31 的缺口，不是几何查询的错。
- 没做：N5 之外的 NIT 见总控的报告；`LayoutEngine` 手写 `Layout` 的两处测试（`verve-gpui/tests/text_fixture.rs`、`verve-layout/tests/inline.rs`）没有装几何提供者，它们读的是退回的画出的盒（它们不读 `client*`/`offset*`）。

**第三轮**

- `devtools.rs` 冻结的是外框视口：有框的 800 × 600 窗口的页面是 784 宽，期望值与注释改了（`html 0,0,784,32`、`body 8,8,768,16`）；其他测试里的 800/600 都是窗口外框，不受影响。
- 表格单元格：`width`/`height` 是它的最小尺寸，单元格长到所在列与行（`td2` 50px 在 56px 的列里读 56，`th1` 在 36px 的行里读 36），原先格子不撑满网格区域（`fix(layout)`）。
- 根元素与 `body` 的滚动范围：相对定位的子元素的偏移被 taffy 算进内容尺寸并加上末端内边距，而 Chromium 在偏移没有超出 padding box 时不加（`body` 582 对 580，定位的 `body` 39 对 38）。
  探针：普通 `div` 里 `left: 20px` 的相对子元素使 `scrollWidth` 120 对 100，所以只在没超出时去掉末端内边距（`fix(layout)`）。

- 第四轮：单元格长到所在列的宽只在表有确定宽度或 `table-layout: fixed` 时做；自动宽度的表 verve-layout 给满可用宽度（Chromium 收缩到内容），那时格子保持自己的宽度，否则每个有宽度的格子都会撑成整页宽。
  行高的拉伸一直做（行与最高的格一样高）。缺口：自动宽度表的收缩适应（需要 max-content 度量），给 P30/P33。

**第五轮（第二次评审之后）**

- 滚动范围（`layout::scroll_extent`）：探针（Electron 39.8.10）：`height:100px; padding-bottom:8px` 里 103 高的相对定位子元素读 `scrollHeight` 108（不溢出）；`left:10px` 的相对子元素读 114（偏移之后不再加末端内边距）；
  不滚动的盒里 120 宽的子元素读 124（不加末端内边距，只有滚动容器才加）。规则：范围是里面东西的远边；滚动容器在远边超出 padding box 时再加末端内边距；相对偏移按每个子元素自己的偏移算。
  这取代了第三轮对相对子元素的整体截断（它会吞掉真正的溢出）。
- 几何提供者：行内元素的行片段只在读到行内元素或表行时才建；表行与行组只取它们的格（不含格里的绝对定位内容），行内元素按平坦树（影子树）找内容。
