# P32 输入桥接与表单控件

**依赖**：P30（P31 用于文本字段测量）  **规模**：M  **修改**：`crates/verve-gpui/src/input.rs`（新）、`keymap.rs`（新）、`controls.rs`（新）、`ime.rs`（新）、`dom_element.rs`；`crates/verve-layout/src/controls.rs`（新）；`crates/verve-electron/src/renderer_guest.rs`（输入分发、`RendererView.cursor/ime_rect`）

## 目标

1. 把 GPUI 窗口里发生的鼠标、键盘、滚轮、输入法、文件拖入，翻译成 P02 的 `ToRendererInput`，渲染器再交给 verve-dom
   的输入方法（`pointer_move/pointer_down_on/pointer_up_on/wheel/key_down/key_up/insert_text/edit_field`），事件顺序与 Chromium 一致。
2. 指针样式（CSS `cursor`）、焦点环（`:focus-visible`）。
3. 原生表单控件的外观：`<input>`（text/password/search/email/url/tel/number/range/checkbox/radio/color/date/time/file）、
   `<textarea>`、`<select>`（含下拉弹层）、`<button>`、`<progress>`、`<meter>`，以及文本字段里的光标、选区和输入法预编辑。

## 背景（先读）

- verve-dom：`Pointer { x, y, button, count, modifiers }`、`Modifiers`、`Key { key, code, modifiers, repeat }`、`Key::char/named`、
  `Document::{pointer_move, pointer_leave, hover, pointer_down_on, pointer_up_on, press, wheel, key_down, key_up, type_text,
  insert_text, edit_field, draft, commit_field, choose, focus, focused, hover_sensitive, listens}`、`Draft`（`field.rs`：text、caret、anchor、marked）。
- 参考（只读）：su-editor `view.rs` 的 `pointer_of`（GPUI 按钮 → DOM 按钮号）和对 `<input>`/toggle/`<select>`/slider 的专门绘制；
  `live.rs` 的"输入框先在窗口本地显示、等宿主跟上"（乐观更新）—— 本包同样需要，见"延迟"一节。
- GPUI：`interactive.rs`（`MouseDownEvent { button, position, modifiers, click_count }`、`MouseUpEvent`、
  `MouseMoveEvent { pressed_button }`、`MouseExitEvent`、`ScrollWheelEvent { delta: ScrollDelta::Pixels|Lines, touch_phase }`、
  `KeyDownEvent { keystroke, is_held }`、`KeyUpEvent`、`ModifiersChangedEvent`、`FileDropEvent`、`MouseButton::{Left,Right,Middle,Navigate}`）；
  `platform/keystroke.rs`（`Keystroke { modifiers, key, key_char }`、`Modifiers { control, alt, shift, platform, function }`）；
  `input.rs`（`EntityInputHandler`：`text_for_range`、`selected_text_range`、`marked_text_range`、`unmark_text`、
  `replace_text_in_range`、`replace_and_mark_text_in_range`、`bounds_for_range`、`character_index_for_point`；`ElementInputHandler`）；
  `window.rs` 的 `handle_input`、`set_cursor_style`、`insert_hitbox`、`invalidate_character_coordinates`；`CursorStyle` 枚举。

## 接口契约

### 坐标

GPUI 事件的 `position` 是窗口逻辑像素（已除以 scale factor），等于 CSS 像素 × 缩放系数（`webContents.setZoomFactor`，
P13）。换算：`css = position / zoom`。无边框窗口里内容区原点就是窗口原点；有系统标题栏时 GPUI 给的已是内容区坐标。

### 鼠标

| GPUI | DOM |
|---|---|
| `MouseButton::Left/Middle/Right` | `button` 0/1/2 |
| `MouseButton::Navigate(Back/Forward)` | 3/4（同时由 P13 发 `app-command` 的 `browser-backward/forward`） |
| `click_count` | `Pointer.count`（`detail`、`dblclick`） |
| `Modifiers { control, alt, shift, platform }` | `ctrlKey, altKey, shiftKey, metaKey`（Windows 的 Win 键 = meta） |
| `MouseMoveEvent` | `PointerKind::Move`，带 `pressed_button` 时 `buttons` 位掩码 |
| `MouseExitEvent` | `pointer_leave` |

命中：Shell 用当前显示列表的 `Hitbox` 项（P30）找到目标节点，放进 `ToRendererInput::Pointer.target`，渲染器调用
`pointer_down_on(target)` 等 `_on` 方法；目标为 `None`（命中过期）时渲染器用 `LayoutEngine::hit_test` 自己算。
按下后到松开之前**捕获指针**（目标不变，`setPointerCapture` 也走这里）。
`pointer-events: none` 的节点不产生 `Hitbox`。

### 滚轮

`ScrollDelta::Pixels(p)` → `deltaMode = 0`，`deltaX/Y = -p.x / -p.y`（GPUI 与 DOM 方向相反，实现时用真实 Electron 校对符号）；
`ScrollDelta::Lines(l)` → 按 Chromium 乘 40px 转成像素（`deltaMode` 仍为 0，与 Chromium 一致）。`shift` + 竖直滚轮 → 横向。
滚动本身的处理见 P30"滚动"一节：滚轮的目标是命中元素向上最近的、能往该方向滚的 `Scroller`，滚不动再链到外层。命中与光标用 `DisplayList::resolved_hitboxes`/`hit_test`，不要自己推帧的栈。`ctrl` + 滚轮 → 发给主进程做缩放（P13 的 `zoom-changed`），不滚动。

### 键盘

`Keystroke.key` 是 GPUI 的逻辑键名（小写，如 `"enter"`、`"backspace"`、`"left"`、`"f5"`、`"a"`），`key_char` 是产生的字符。
映射表 `keymap.rs`：

| GPUI `key` | DOM `key` | DOM `code`（US 布局推断） |
|---|---|---|
| `enter`/`tab`/`backspace`/`delete`/`escape`/`space` | `Enter`/`Tab`/`Backspace`/`Delete`/`Escape`/`" "` | `Enter`/`Tab`/`Backspace`/`Delete`/`Escape`/`Space` |
| `left`/`right`/`up`/`down` | `ArrowLeft`… | `ArrowLeft`… |
| `home`/`end`/`pageup`/`pagedown`/`insert` | `Home`/`End`/`PageUp`/`PageDown`/`Insert` | 同名 |
| `f1`…`f24` | `F1`… | `F1`… |
| 单个字符 | `key_char`（考虑 shift 后的字符） | `KeyA`…`KeyZ`、`Digit0`…`Digit9`、`Minus`、`Equal`、`BracketLeft`… |
| 修饰键（`ModifiersChangedEvent` 推断按下/抬起） | `Control`/`Shift`/`Alt`/`Meta` | `ControlLeft`/`ShiftLeft`/`AltLeft`/`MetaLeft` |

GPUI 不提供物理扫描码：`code` 只能按 US 布局从 `key` 推断（非 US 布局下与 Chromium 不同，记录为已知偏差）。
若需要精确 `code`，在 fork `Quorafind/zed-c` 给 `Keystroke` 加 `scan_code: Option<u32>`（可选，后续）。
`is_held` → `repeat: true`。
**顺序**：`keydown` →（未被阻止且产生字符、且没有输入法在组字）字符走 `insert_text` 路径的 `keypress/beforeinput/input` → `keyup`。
GPUI 的动作/快捷键系统不要拦截按键：DomElement 不注册 action，所有键交给页面；只有 P15 注册的菜单加速键和
`globalShortcut` 由系统层处理；菜单加速键在页面之后动，只在页面没处理这个 key down 时（见“第一阶段契约变更”的“菜单加速键的顺序”，Electron 39.8.10 观察）。

### 输入法（IME）与文本输入

- DomElement 在有可编辑焦点（`<input>`/`<textarea>`/`contenteditable`，由显示列表 `Control` 项或快照的 `focused` 得知）时，
  在 `paint` 中调用 `window.handle_input(focus_handle, ElementInputHandler::new(bounds, entity), cx)`；实现
  `EntityInputHandler` 的实体是 `ImeBridge`（`ime.rs`），它不持有文字真相，只做转发：
  - `replace_and_mark_text_in_range` → `ToRendererInput::Composition(Update { text, selected_range })`（P24 定义 `CompositionEvent`，
    v1 至少：`Start`、`Update{text}`、`End{committed}`）；
  - `replace_text_in_range` → `ToRendererInput::Text(text)`（提交）或 `Composition(End)`；
  - `unmark_text` → `Composition(End{committed: current})`；
  - `text_for_range`/`selected_text_range`/`marked_text_range` → 读最近一次快照里焦点字段的 `Draft`（UTF-8 ↔ UTF-16 换算）；
  - `bounds_for_range` → 返回 `RendererView.ime_rect`（候选框跟随光标）；`character_index_for_point` → 由壳用渲染器上次发布的字段字形算，不问渲染器（平台同步问，页面忙时渲染器不会答）：
    `<input>` 里取离点最近的字符边界（没有文字的是 0），密码框和 `<textarea>` 是 `None`（后者的行要看点的 y）。
- 焦点字段的光标位置变化时调用 `window.invalidate_character_coordinates()`。
- `<input>` 内的组字效果（下划线）由本包画；`contenteditable` 的组字由 P24 负责 DOM 侧，绘制仍由本包按 `marked` 范围画下划线。

### 延迟（乐观回显）

键入到屏幕的延迟必须低于一帧。渲染器在另一线程，正常情况下一次 `Key` → 渲染器处理 → 发布新快照 < 1 ms，无需特别处理。
但渲染器忙（长任务）时：Shell 在本地对焦点字段的 `Draft` 副本应用同样的编辑并立即重画，直到渲染器的快照的
`applied`（P02 `RendererView.applied`）追上该输入的序号，再丢弃本地副本（su-editor `live.rs` 同款）。页面 `keydown`
里 `preventDefault` 的情况会在追上后被纠正，可接受。

### 指针样式

`Hitbox.cursor` → GPUI `CursorStyle`：`default/auto`→`Arrow`、`pointer`→`PointingHand`、`text`→`IBeam`、`crosshair`→`Crosshair`、
`grab`→`OpenHand`、`grabbing`→`ClosedHand`、`ew-resize`→`ResizeLeftRight`、`ns-resize`→`ResizeUpDown`、`col-resize`→`ResizeColumn`、
`row-resize`→`ResizeRow`、`nwse-resize`→`ResizeUpLeftDownRight`、`nesw-resize`→`ResizeUpRightDownLeft`、`not-allowed/no-drop`→`OperationNotAllowed`、
`alias`→`DragLink`、`copy`→`DragCopy`、`context-menu`→`ContextualMenu`、`vertical-text`→`IBeamCursorForVerticalLayout`；
GPUI 的 `CursorStyle` 没有"隐藏"，`cursor: none` 暂按 `Arrow`（记录；需要时在 fork 加 `Hidden`）；`url(...)` 自定义光标不支持。
在 `prepaint` 里对每个 hitbox 调 `window.set_cursor_style(style, &hitbox)`。

### 第一阶段契约变更（输入桥；数值取自 Electron 39.8.10 的实测）

下面几条改动或补充上文，以这里为准。实测在隐藏窗口、临时 profile 下用 `webContents.sendInputEvent` 注入，不碰桌面。

- **事件字段**：`pointer*` 事件的 `detail` 恒为 0；`mousedown`/`mouseup`/`click`/`auxclick` 的 `detail` 是点击数（1、2、3；`dblclick` 是 2）；
  `mousemove`/`mouseover`/`mouseout`/`wheel`/`contextmenu` 的 `detail` 为 0（p32-review 的 `mouse` 探针）。`pointermove`/`pointerover`/`pointerout` 的 `button` 是 -1，鼠标事件是 0。
  按下时 `buttons` 是位掩码（左 1、右 2、中 4、后退 8、前进 16），抬起后为 0；移动时带着仍按住的按键。
  右键抬起的顺序是 `pointerup, mouseup, auxclick, contextmenu`；中键是 `pointerup, mouseup, auxclick`。
  第一次进入元素：`pointerover, mouseover, pointermove, mousemove`；换元素时先 `pointerout, pointerover, mouseout, mouseover`。
- **不做隐式指针捕获**：Chromium 的鼠标事件没有隐式捕获，`mouseup` 落在抬起时指针下的元素，`click` 落在按下与抬起共同的祖先上
  （verve-dom 的 `release` 已是这样）。所以 Shell 不固定目标：每个 `Pointer` 都带着它此刻命中的节点。GPUI/系统层的捕获
  （按住时指针移出窗口仍收到事件，Windows 的 `SetCapture`）照旧。`setPointerCapture` 是页面里的事，不经过 Shell。
- **`verve_dom::Pointer` 追加 `buttons: u16`**（按住的键的位掩码；`Default` 为 0）。移动事件用它填 `buttons`。
- **滚轮**：页面看到的 `deltaY` 是注入值的相反数（注入 `deltaY: 120` 向上滚，页面得到 `deltaY: -120`、`wheelDelta: 120`），
  `deltaMode` 恒为 0，所以 `ScrollDelta::Pixels(p)` → `deltaX = -p.x`、`deltaY = -p.y`，`Lines` 按 `LINE`（Windows 100/3、macOS 40）换成像素。
  Shift+竖直滚轮：页面收到的仍是 `deltaY`，`shiftKey: true`，默认动作是横向滚动；GPUI 在 Windows 上已把它换成 `x`，Shell 换回 `dy` 再发。
  Ctrl+滚轮（竖直）：页面先收到 `wheel`（`ctrlKey: true`，可取消），没被阻止才发 `zoom-changed`（Ctrl+横向滚轮不发）（页面 `deltaY < 0` 即向上滚为 `'in'`，否则 `'out'`），
  不滚动，也不改变缩放系数；要不要缩放是应用自己的事。注入的一次滚轮事件让 `zoom-changed` 触发了两次，Verve 每个滚轮事件只发一次。
  物理滚轮每一格滚多少无法用注入测得，仍按 P30 的 `LINE`。
- **消息**：Shell → 主进程新增 `FromShell::Page { contents, event: PageEvent }`，`PageEvent` 追加 `CursorChanged(String)`、
  `UpdateTargetUrl(String)`、`ZoomChanged { zoom_in: bool }`；它们变成 `webContents` 的 `cursor-changed`、`update-target-url`、`zoom-changed`
  （参数都是 `(event, 值)`）。`zoom-changed` 由渲染器在 `wheel` 没被阻止时经 `FromRenderer::Lifecycle` 发出，另两个由 Shell 命中后发。
  `RendererView.cursor` 不再使用：光标由 Shell 从 `Hitbox.cursor` 取得，渲染器并不知道指针在哪里。另追加：`PointerKind::Leave`（指针离开窗口）、
  `FromRenderer::KeyUnhandled(Key)`（页面没处理的 key down，见“按键”），`FromShell::Page` 追加在枚举末尾。
- **光标名**（`cursor-changed` 的 `type`）：`auto`/`default` → `pointer`（箭头叫 `pointer`）；`pointer` → `hand`；`text`、`crosshair`、`grab`、`grabbing`、
  `ew-resize`、`ns-resize`、`col-resize`、`row-resize`、`nwse-resize`、`nesw-resize`、`e-resize`、`n-resize`、`not-allowed`、`alias`、`copy`、`context-menu`、
  `vertical-text`、`none`、`move`、`wait`、`progress`、`help`、`zoom-in`、`zoom-out`、`cell` 同名；`no-drop` → `nodrop`；`all-scroll` → `move`。
  只在名字变化时发。`update-target-url`：指针进入 `a[href]` 时是解析后的地址，离开时是空串。
- **按键**：`before-input-event` 先于页面的 `keydown`，`keyUp` 也发；`key`/`code` 见 `keymap.rs` 的表（测得：`Enter/Enter`、`Tab/Tab`、`" "/Space`、
  `ArrowLeft/ArrowLeft`、`F1…F24`、`1/Digit1`、`=/Equal`、`-/Minus`、`,/Comma`、`./Period`、`//Slash`、`;/Semicolon`、`[/BracketLeft`、`]/BracketRight`、
  `\\/Backslash`、`` ` ``/`Backquote`、`'/Quote`；`shift+a` 是 `A/KeyA`，`shift+1` 是 `!/Digit1`；单独的修饰键是 `Control/ControlLeft`、`Shift/ShiftLeft`、`Alt/AltLeft`、`Meta/MetaLeft`）。
  可打印键之后依次是 `keypress, beforeinput, textInput, input`；`ctrl+a` 没有 `keypress`。
- **Windows 上的字符只来一次**：GPUI 在 Windows 上先给 `KeyDown`，随后 `WM_CHAR` 又经输入处理器的 `replace_text_in_range(None, 字符)` 送来同一个字符。  Shell 把可打印键作为 `Key` 发给页面（verve-dom 在 `keydown` 之后自己输入字符），并把这个字符记进一个队列（只有文字来了才取走，key up 不清；  GPUI 在忙时会先处理后面的按键再处理已投递的 `WM_CHAR`，所以不能只记一个），输入处理器收到队列里的字符就丢掉；焦点字段变了就清空队列。  输入法提交的文字不是刚发出的按键字符，照常作为 `Composition(Commit)`/`Text` 发。
- **Shift 取自窗口**：GPUI 在 Windows 上把 `shift+1` 变成键 `!` 时会从 `Keystroke.modifiers` 里去掉 shift，所以 `Key.modifiers` 取自窗口当前按住的修饰键。
- **死键**：死键（`prefer_character_input` 且没有 Ctrl/Alt/Meta）发 `key: "Dead"`、不记入队列；组合出的字母（`é`）作为下一个键到达并由页面输入，AltGr 的字符只经文本到达。
- **菜单加速键的顺序（改了 P15 的约定，见 P15 的备注）**：页面先听到键；页面没处理这个 key down（没取消，且默认动作只是输入字符或什么也没做）才查菜单并点击。  观察（Electron 39.8.10，可见的屏幕外窗口，总控的 `probe-keys` 探针）：Ctrl+O/F6 页面先收到 keydown、keyup，随后菜单项被点击；页面取消 keydown 则不点击；  `before-input-event` 取消 keyDown 则页面没有 keydown 也没有 keyup，不点击，也没有 keyUp 的 `before-input-event`；除此之外什么也不吞。  没处理（点击）：空 input 里的 Ctrl+Z、普通 input 里的 Ctrl+B、body 上的 Ctrl+Left 和 Backspace、input 里的普通字母加速键（字符照样输入）；  处理了（不点击）：Ctrl+A、输入过后的 Ctrl+Z、input 里的 Ctrl+Left 和 Backspace。路径：键 → `before-input-event`（有监听时）→ 页面 → `FromRenderer::KeyUnhandled` → 主进程查菜单（`input_events::key_unhandled`）。macOS 没观察，规则相同。
- **`:focus-visible`**（实测，p32-review 的 `focus`、`focus2` 探针）：点击按钮不匹配，点击文本框匹配；Tab 到的元素匹配；脚本 `focus()` 在最近一次是键盘操作后匹配，  在点了空白处之后匹配，在鼠标点了按钮之后聚焦文本框匹配、聚焦按钮不匹配；点击已有可见焦点环的按钮不改变环；从鼠标聚焦的按钮出发，Shift 单独、Shift+A、F5、Escape、  普通字母之后环出现，Control 单独、Alt 单独、Ctrl+A、Alt+A、Meta+A、Ctrl+Shift+A 之后不出现。右键/中键按下也移动焦点。verve-dom 记 `Dom.focus_visible` 与（crate 内部的）`LastInput`。
- **缩放**：Shell 里还没有页面缩放（`setZoomFactor` 只记在主进程），坐标按系数 1 换算；接入时在 `input::local` 里除以系数。

### 表单控件

控件在 `verve-layout` 里是原子盒，固有尺寸按 Chromium 默认（`input` 文本 ≈ 153×21 CSS px 含边框、checkbox 13×13、
`select` 高 19 …，以真实 Electron 量出来为准写成常量表）。显示列表出 `PaintItem::Control { node, bounds, kind }`：

```rust
pub enum ControlKind {
    TextField { draft: Draft, placeholder: Option<String>, password: bool, multiline: bool, scroll: [f32; 2], focused: bool },
    Checkbox { checked: bool, indeterminate: bool }, Radio { checked: bool },
    Button { label_inline: bool /* 内容由普通行内排版画 */ },
    Select { label: String, open: bool }, Range { min: f64, max: f64, value: f64 },
    Progress { value: Option<f64> /* None = 不确定 */ }, Meter { value: f64, low: f64, high: f64, optimum: f64 },
    Color { value: [u8; 3] }, Date { text: String }, File { label: String },
}
```

- 页面写了 `appearance: none` 或给控件设置了背景/边框时，按普通盒子画（P30），只保留文字、光标、选区（文本字段仍出 `TextField`；只有勾、三角、滑块等不画）。
- 外观：v1 用一套与 Windows 11 Chromium 默认相近的平面风格（不追求平台原生），配色随 `color-scheme` 和 `accent-color`（`color-scheme` 还没有支持，见阶段 2 的 「状态」；控件不跟系统暗色，这是 Electron 39.8.10 观察到的）。
- 文本字段：文字按 P31 规则单行/多行排版，光标闪烁（530 ms，窗口不活动时停止），选区用固定的高亮色（`::selection` 还没有支持），水平/垂直滚动保持光标可见，
  `password` 显示 `•`。
- `<select>` 下拉：Shell 用 GPUI `deferred(...).with_priority(..)` 在窗口内画弹层（选项列表来自快照），选择后发
  `ToRendererInput` 的新变体 `Choose { select: NodeId, index: usize }`（**追加到 P02 契约**；`index` 是选项在 `SelectOption` 里的序号，不是值）→ `Document::choose_option`。
  超出窗口时 v1 夹在窗口内（不开新系统窗口）。
- `type=date/time/color/file`：点击时分别交给 P14 的系统对话框（`file` 用打开对话框；`color`/`date` v1 用窗口内简单弹层）。
- `range`：拖动滑块直接 `edit_field` 写 `value` 并发 `input`，松开发 `change`。
- 焦点环：`:focus-visible` 匹配（键盘导航后）时画 2px `outline`（颜色 `accent-color` 或系统强调色），由 P22 的 UA 样式表给出，本包只保证 Tab 导航能触发 `:focus-visible`。

### 第二阶段契约变更（控件；数值取自 Electron 39.8.10 的实测）

下面几条改动上文“表单控件”一节的 `ControlKind`，以这里为准。

- **`PaintItem::Control { node, bounds, kind }`**（`display_list.rs` 里已有这个变体和空的 `ControlKind`，这里给它变体）。
  与任务书的草案相比有三处改动，理由相同：文字已经由 P31 排好了，壳不该再排一次。
  1. **文字字段的文字不在 `ControlKind` 里**。`<input>`/`<textarea>` 的内容（密码框是 `•`，空时是 placeholder，`<select>` 是选中项的标签）由
     verve-layout 当作盒子里的生成文字排版（`Plan::Generated`），出普通的 `PaintItem::Glyphs`；`Control` 只带它旁边的东西。所以没有 `draft`、`placeholder`、`label`。
  2. **几何由布局给出**：`TextField { caret, marked, .. }` 的矩形在**字段文字所在的框架里**（盒子自己的裁剪和滚动之内，不是窗口坐标；光标是零宽矩形），
     壳只管画和闪烁，不需要字体。选区不在 `TextField` 里：布局把它当作和页面选区同色的 `Box`，画在字段文字之下（`Painter::selection`），没有焦点的字段不画选区。
     候选框位置用 `caret`（`RendererView.ime_rect` 取 `DisplayList::caret_of`，经滚动帧换算）。有选区时不给光标。
  3. **`Select` 带选项**，因为弹层在壳里画：`options: Arc<[SelectOption]>`；弹层是否展开是壳的本地状态，不在显示列表里。
  ```rust
  pub enum ControlKind {
      TextField { caret: Option<Rect>, marked: Vec<Rect>, multiline: bool, focused: bool },
      Checkbox { checked: bool, indeterminate: bool }, Radio { checked: bool },
      Select { options: Arc<[SelectOption]>, multiple: bool, list: Option<f32> /* 列表框：行距；下拉框为 None */ },
      Range { min: f64, max: f64, value: f64 },
      Progress { value: Option<f64> }, Meter { value: f64, min: f64, max: f64, low: f64, high: f64, optimum: f64 },
      Color { value: Rgba }, Date { kind: DateKind, value: String }, File { multiple: bool, button: f32, inset: [f32; 4] },
  }
  pub struct SelectOption { pub value: String, pub label: String, pub selected: bool, pub disabled: bool, pub group: Option<String> }
  ```
  列表框（`multiple` 或 `size>1`）把选项当作生成文字一行一项地排在框里（行距 = 行高 + 2，框 `overflow-x: hidden; overflow-y: auto`：列表框是滚动容器，滚轮和键盘滚到活动行都靠它），`list` 就是这个行距；
  行在哪里由布局回答，不由 verve-dom 猜：`Document::set_list_row_provider` 装上的 `ListRowProvider` 对一个列表框答 `ListRows { top, pitch, height }`
  （它的第一行未滚动时的顶，视口坐标；行距；显示行的内容框高），边框、内边距和作者的 `height` 都算在里面，指针命中的行和滚到活动行用它（一页的行数是 `size` 减一，`multiple` 没有 `size` 时按 4 行，不随作者的 `height` 变：观察，Electron 39.8.10，`p32g/pick`，`size=4`、`height: 200px` 的框 PageDown 从 A 到 D 再到 G）；
  键滚动靠文档自己做（同脚本设 `scrollTop`），不经 `Reveal`；列表框的 `PaintItem::Control` 画在框自己的滚动框里，`bounds` 是**内容框**（不是边框盒），选中行的底色从它的顶按行距往下排，所以随滚动移动，边框和内边距都算；
  其 `SelectOption.selected` 标出每个被选中的选项（多选可以有几个，没有选择时一个都没有，下拉框则总是显示第一项）；
  这是 DOM 自己的状态：没有 `selected` 属性又没被选过的列表框 `value` 是 `''`、`selectedIndex` 是 -1（观察：Electron 39.8.10，`p32f/lb2`），只有下拉框回落到第一项。
  `SelectOption` 不含 `hidden` 的选项；`<optgroup disabled>` 里的选项算 `disabled`。`PaintItem::Control` 另带 `look: ControlLook { accent, color, caret, disabled }`（`accent-color`、文字色、光标色即 `caret-color`（没设则是文字色）、是否禁用；矩形都在盒子的框架里；组字的下划线用文字色，光标用 `caret`）。
  `<button>` 和 `<input type=button|submit|reset>` 不是 `Control`：它们是带 UA 边框和背景的普通盒子，内容是普通行内文字（`value` 当作生成文字）。
  `disabled`、`:hover`、`:active` 由壳按 `Hitbox` 和 `Control` 的节点画；`disabled` 在 `look` 里，不进 `ControlKind`（壳画勾、滑块时要降低对比；文字和边框的颜色取自 UA 样式表的 `:disabled`）。
  `appearance: none` 的控件只出普通的 `Box` 和 `Glyphs`，不出勾、三角、滑块的 `Control`；**文本字段照样出 `TextField`**，所以文字、光标、组字下划线和选区都在。
- **固有尺寸**（隐藏窗口，`getBoundingClientRect`，DPR 1 和 1.25；探针 `SCRATCH\p32b\size`）：border-box 尺寸，默认字体。DPR 1.25 只改变文字相关的尺寸（Chromium 按物理像素取整字体度量），
  表中不随 DPR 变的用常量，文字相关的用公式：

  | 控件 | 宽 × 高 | 备注 |
  |---|---|---|
  | 文本类 `<input>`（text/password/email/url/tel/number，search 是 border-box） | `size × 7 + 29 + 8` × 21 | 13.3333px Arial，padding 1/2，边框 2 inset；`size` 默认 20，所以 177 × 21 |
  | `<textarea>` | `round(cols × "0" 的宽) + 15 + 6` × `rows × 行高 + 6` | 13.3333px monospace，边框 1，padding 2，默认 20 × 2；en-US 下 168 × 36（Consolas，"0" 宽 7.33）；15 是滚动条宽 |
  | checkbox / radio | 13 × 13 | 外边距 3px 3px 3px 4px / 5px |
  | range | 129 × 16 | 外边距 2px |
  | color | 50 × 27 | 边框 1，padding 1/2 |
  | date / time / datetime-local | en-US：116.33 × 21.33 / 98 × 24 / 188.33 × 21.33（13.3333px）；date 在 20px 下是 167 × 29 | monospace 的字段，内容宽随字号变：按两个实测点拟合成 `15 + 7.6·字号`（date）等，**不是固定像素** |
  | file | 253 × 21（13.3333px），379 × 29（20px） | 按钮加 “No file chosen”，同样按字号拟合 `1 + 18.9·字号` |
  | button / submit | 文字宽 + 12 + 4 × 文字高 + 2 + 4 | padding 1/6，边框 2 outset；空按钮 16 × 6 |
  | `<select>` | `ceil(最宽选项文字) + 20 + 边框` × 19 | 边框 1 solid，border-box（观察：48、204；20px 下 60 × 26）；`<optgroup>` 里的选项缩进 4 个空格宽 |
  | `<select multiple>`/`size=n` | `最宽选项文字 + 19 + 边框`（不取整）× `n × (行高 + 2) + 2` | `size` 默认 4（55.83 × 70；20px 下 73.25 × 102） |
  | progress / meter | `10em × 1em` / `5em × 1em`（16px 字体下 160 × 16 / 80 × 16；13.3333px 下 133.33 × 13.33 / 66.66 × 13.33） | |

  `font: 13.3333px Arial`（`textarea` 为 monospace）、上面的 padding 和边框进 UA 样式表，作者的 CSS 照常覆盖。
- **字段里的点击与滚动**（第二部分；观察：Electron 39.8.10，探针 `p32c/click`、`p32c-review/fld-out.json`）：
  - verve-dom 新增 `FieldPositionProvider = Box<dyn Fn(NodeId, f32, f32) -> Option<(usize, usize)>>`，经 `Document::set_field_position_provider` 装上；
    `Document::field_offset_at(field, x, y)`（视口坐标）答出字段值里离该点最近的字节，和点所在字符的字节（双击取词用）；没有提供者或字段没有盒子时为 `None`，此时按下不改字段的选区。
    verve-electron 的 `PageLayout` 用 `LayoutEngine::field_offset_at(node, x, y)` 实现它：`<input>` 只有一行，不论 y 在哪；`<textarea>` 把 y 夹到最后一行再按 x 取。
  - `LayoutEngine::reveal_caret(node)` 把焦点字段滚到光标可见，返回动了的盒子（和 `apply_scroll` 一样，调用者报给文档）。`Document::field_mark()` 答出焦点字段的节点和它的
    文字、光标、锚点的指纹；渲染器只在一条消息前后指纹变了时才调 `PageLayout::follow_caret`（鼠标移动、单独的 Shift 不会把滚走的字段拉回光标）。
  - `PageLayout::follow_focus`：`<input>` 失去焦点时 `scrollLeft` 归零，再次得到焦点时恢复；`<textarea>` 的滚动保持。
  - 双击选词后继续拖动按词延伸（`Draft::extend_by_words`），按下时页面自己的选区折成字段前的光标。
- **`ToRendererInput::Choose { select: NodeId, index: usize }`**，追加在枚举末尾（P02 汇总表那一行早已写了它，这次才有变体）。渲染器收到后调
  `Document::choose_option`（`index` 按 `SelectOption` 的顺序、不含隐藏选项；选项禁用、序号越界或本来就是选中的则什么都不发，否则 `input` + `change`）；节点已不在文档里则丢掉。
- **`type=file`**（第二部分 b；观察：Electron 39.8.10，隐藏窗口，CDP `Page.setInterceptFileChooserDialog` 加 `DOM.setFileInputFiles`，探针 `p32e/file`）：
  - 文档决定何时问：没被 `preventDefault` 的点击、焦点在上面时的 Space（`keyup`）和 Enter，都会在 `click` 之后问文件选择器；点击可以是人点的，也可以是脚本在人的瞬时激活
    （按下、松开或键入之后 5 秒内）里调的 `click()` 或派发的 `click` 事件（观察：`p32f/act`，按钮的 `onclick` 里 `input.click()` 和 `setTimeout(…, 0)` 里的都开选择器，
    `setTimeout(…, 6000)` 里的和没有激活时从页面脚本调的不开；`showPicker()` 要激活，没有时抛 `NotAllowedError`）。
    `multiple` 是多选。问法是 verve-dom 的 `Request::ChooseFiles { node, multiple, accept }`（追加在 `Request` 末尾，`accept` 是属性原文）。
  - 主进程把它变成 P14 的打开对话框（`DialogSpec::Open`，父窗口是页面所在窗口，`multiple` 对应 `multiSelections`；`accept` 按扩展名映射成过滤器，GPUI 的对话框带不了过滤器，所以真实 Shell 里被丢掉，测试模式照常记在 `dialogs()` 里）；
    答复回给页面的是 **`ToRendererInput::Files { node, paths: Vec<PathBuf> }`**（追加在枚举末尾；空表示取消）。测试模式沿用 P14 的 `queue_dialog_answer`/`hold_dialogs`，没有第二套。
    答复只属于发问时的那一份文档：对话框开着时页面导航或重载了（节点号在新文档里重新数，同一个号可能是另一个输入框），答复就丢掉，新页面什么也听不到（Chromium 同样在文档没了时丢掉选择器的结果；
    来自 Chromium 的源码，没有在隐藏窗口里观察）。
  - 渲染器收到后调 `Document::choose_files(node, paths)`：选了与现有不同的文件则换掉 `files`，依次发 `input`（冒泡、composed）和 `change`（冒泡、不 composed）；
    选了与现有相同的文件，或取消，则只发 `cancel`（冒泡、不 composed，不可取消；冒泡是这个事件自己带的，不是全局默认，`<dialog>` 的 `cancel` 不冒泡），`files` 不变
    （观察：再选同一文件只有 `cancel`；`DOM.setFileInputFiles` 传空表什么都不发。**没有观察到**真实对话框的取消：隐藏窗口里不能关掉原生对话框而不动用户的桌面，取消按 Chromium 的 `cancel` 处理，是推断）。
  - `input.files` 是 `FileList`（数组加 `item`），其中的 `File` 是 P21 的带主机路径的 `File`，`webUtils.getPathForFile` 能还原；同一份未变时 `files === files`。
    `value` 是 `C:\fakepath\<第一个文件名>`，只能赋 `''`（清空文件），别的值抛 `InvalidStateError`。非 file 的 `<input>` 上 `files` 是 `null`。
    `input.files = list` 把列表里带主机路径的 `File`（拖放的 `dataTransfer.files`）换成它的文件，不发事件；`form.reset()` 清空所有 file 输入的文件。
- **`type=file` 的里面**（观察：Electron 39.8.10，探针 `p32e/inner`，用 CDP `DOM.getDocument` 的 `pierce` 量影子树里的盒子）：盒子 253 × 21（13.3333px），按钮 `Choose File`（`multiple` 时是 `Choose Files`）
  宽 = 文字宽 + 16（87.14 和 93.8，文字左右各 8），和盒子同高；其后 4px 是文字 `No file chosen`，选了一个文件是文件名，几个是 `N files`（`2 files`），文字顶在盒子顶下 3px（行高 15）。
  布局把按钮文字和标签当作盒子里的一段生成文字排版：UA 样式表里 `input[type=file]` 没有内边距（和 Chromium 的 `padding: initial` 一样，作者的内边距加在 253 × 21 之外，
  `* { padding: 0 }` 不改变盒子），文字用 `text-indent: 8px` 和一行 `5 + 1.2 × 字号` 高的行高放（落在盒子顶下 3px），中间隔三个不换行空格，比 Chromium 的 12px 间隔窄约 1px，是近似；
  **`ControlKind::File` 增加 `button: f32` 和 `inset: [f32; 4]`**：按钮的宽（文字宽 + 16），和盒子在按钮之外留的边（边框加内边距，上右下左）：按钮从内边距内侧的左上角画起，高是剩下的高，壳在文字之下画按钮的底和边。`type=date`/`time`/`datetime-local` 在右边有 17.33（`time` 是 20）见方的图标，`type=color` 的色块是盒子里 40 × 15（左 5、上 6），壳画图标（实测：`p32e/inner-out.json`）。
- **`<select>` 弹层的打开与关闭**（第二部分；观察：Electron 39.8.10 隐藏窗口，`p32c-review/sel3-out.json`、`sel4-out.json`，每个用例一个新窗口）：
  - 何时打开由文档决定，在默认动作里：没被 `preventDefault` 的 `mousedown`（按钮 0）、没有 Alt 和 Ctrl 的 F4、Alt+Up、Alt+Down、`keypress` 之后的 Space（前 1 秒内没打字时）和 Enter。
    页面照常听到触发键的 `keydown`；被取消的 `mousedown`/`keydown` 不开，Ctrl+F4 不开。
  - 决定经 `Document::take_open_select() -> Option<NodeId>` 取出，并**追加**在 `RendererView` 末尾：`open_select: Option<NodeId>`（该视图的输入要求打开的下拉框；
    后一个视图代替前一个未读的视图时保留它）。壳在同一个视图的显示列表上打开弹层，不再自己判断何时打开。
  - 弹层的生命期在壳里：它的 select 不在了、被禁用、不再是下拉框或没有焦点，页面导航（节点号可能重复），窗口失去焦点或改变大小，都关闭；选项或位置变了则跟着更新；
    滚轮只在指针位于弹层上时转它；每次状态变化后重画窗口。
  - `verve_dom::TypeAhead` 是关着的 select 和弹层共用的预输入（1 秒内的字母成前缀，同一字母循环）；PageUp/PageDown 在关着的 select 上是 ±3 个选项（跳过禁用项）。
- **`color`、`date`、`time`、`datetime-local` 的弹层**（第二部分 b 下半；观察：Electron 39.8.10，隐藏窗口，探针 `p32g/pick`）：
  - 观察到的：点这四种输入框，页面听到 `mousedown`、（没有焦点时）`focus`、`mouseup`、`click`，弹层本身不发任何事件，隐藏窗口里也看不到它，所以**选值时发什么没有观察到**：
    按 Chromium 的做法推断，日期、时间弹层选定一个值发 `input` 再 `change`，颜色弹层在拖动中发 `input`、关闭时发 `change`；Verve 的 v1 在选定时各发一次（值变了才发）。
  - 何时开由文档决定，沿用 `RendererView.open_select`（字段名不变，含义扩成“要打开弹层的控件”）：没被 `preventDefault` 的 `click`（和 `type=file` 同一个门：人的点击，或脚本在人的激活里调的 `click()`）落在非禁用、非 `readonly`
    的这四种输入框上；Enter/Space 在焦点上的颜色框同样经 `click`（和 Chromium 一致）；日期、时间框在 Chromium 里是 Alt+Down 或 F4 开，不是 Enter/Space，Verve 也没做。脚本的 `click()` 开弹层时，文档先把该输入框设为焦点（Verve 的选择，Chromium 不动焦点；没有盒子的输入框（`display: none`、`hidden`、`visibility: hidden`）的 `click()` 什么都不开、也不动焦点，这一条按 Chromium 源码推断，没观察），因为壳只为有焦点的控件开弹层、也只收它的答案。Verve 没有日期的分段编辑，所以点在框的哪里都开（Chromium 里只有右边的图标开日历）。壳按该节点的 `ControlKind` 开：`Select` 开选项弹层，`Color`、`Date` 开选值弹层。
  - `ControlKind::Date` 增加 `value: String`（净化后的值：`2020-03-04`、`13:05`、`2020-03-04T13:05`，时间可带秒和小数秒 `HH:MM[:SS[.fff]]`，空表示没有值），弹层从它起算；布局也用它画框里的字（`mm/dd/yyyy`、`hh:mm AM`）。
  - **`ToRendererInput::Pick { node: NodeId, value: String }`**，追加在枚举末尾：弹层选定的值，写法就是 `input.value` 的写法（颜色 `#rrggbb`，日期 `YYYY-MM-DD`，时间 `HH:MM`，本地日期时间 `YYYY-MM-DDTHH:MM`）。渲染器调
    `Document::pick_value`：节点已不在、被禁用、`readonly`、不是当前的焦点元素、写法不对、或与现值相同则什么都不发（弹层只为有焦点的控件开、失焦就关，所以对没有焦点的节点的答案是过期的：页面重载后新文档里同号的输入框不会被旧弹层的答案碰到，除非新文档的脚本自己把它设成了焦点；`Choose` 对没有焦点的 select 同样不理。这是用“焦点元素”而不是“文档代数”挡过期答案，不改消息）；否则设值并依次发 `input`（冒泡、composed）、`change`。
  - 弹层的样子（v1）：颜色是色块格加一个十六进制输入行（`#` 加六位，Enter 选定）；日期是月历（上下月按钮、周日起、今天加框、方向键移动一天或一周、PageUp/PageDown 移动一个月、Enter 选定、Esc 关）；
    时间是每 30 分钟一行的列表（现值不在 30 分上时也列出）；`datetime-local` 的日期部分用月历，时间部分沿用现值（没有则 `00:00`）。生命期和 `<select>` 弹层一样（页面变了、失焦、导航、改变窗口大小都关）。
- **列表框的鼠标事件和预输入**（观察：`p32f/lb2` 的 `target`、`p32g/pick`）：列表框里的 `mousedown`、`mouseup`、`click` 的目标是被按的 `<option>`（行由 `ListRowProvider` 命中，没有行时是 `<select>`）；
  空格在 1 秒内的预输入里是搜索串的字符（`a`、空格、`c` 选中 `a c`），不在预输入里时切换活动行。
- **`type=file` 里面的 `text-indent` 和 `direction`**（观察：`p32g/pick`，CDP `DOM.getBoxModel`，盒子都是 253 × 21）：作者的 `text-indent: 30px` 把按钮推到 x = 8 + 8 + 30（加在 8px 上）；`direction: rtl` 时按钮靠右，右边留 8px（按钮右缘在盒内 245），标签在它左边（Verve 没做 rtl：按钮仍画在左边）。
- **乐观回显**：`Hub::input` 和 `Hub::on_renderer` 返回 `Isolate::send` 给的任务号（`0` 是没有页面接）。壳（`verve-gpui/src/echo.rs`）为焦点的单行文字 `<input>`
  记下发给它的编辑（可打印键、`Backspace`、`Delete`、方向键左右、`Home`、`End`、提交的文字）加任务号，按序存成一个表，不存字段副本；每个视图带 `applied`（页面已经跑到哪一号），
  壳先丢掉 `job <= applied` 的编辑，剩下的在**这个视图里**的字段 `Draft` 副本上重放，重画这个字段的字形和光标矩形（字体、字号、基线、颜色取自这个字段自己的 `Glyphs` 项，
  占位符的颜色换成字段的文字色），其余照视图画。所以页面追上时没有丢失也没有重复：追上的编辑已在视图里，不再重放。重放是视图每到一个、每多一个编辑重算一次，不是持续的状态。
  **不回显，并且让回显停到页面追上它为止**（`blocked_until`）：组字（平台的标记文字要等页面有了才画，提交会变成什么只有页面知道；忙的时候没有下划线和候选字显示）、`<textarea>`、
  有 `maxlength` 或有选区的字段、`type` 不是 text、search、url、tel、email、password 的字段、不是打字和左右、`Home`、`End` 的键（Ctrl/Alt/Meta 组合、Enter、Tab），指针的按下、松开和按住按键的移动（它们改选区），
  焦点变化，以及主进程先过目的键（`before-input-event`，任务号是 `0`：主进程稍后以壳看不到的任务转交它，它自己不回显，已经记下的编辑留着（它们在任务序里排在它前面，在没跑过它的视图上重放仍然对），并等到下一个有号的输入被页面跑过才再记新的编辑）。
  没有字形可取的字段（没有文字又没有占位符：没有字体）在页面答复第一次之前什么都不显示。字段已经滚动时回显不跟着滚。页面取消了 `keydown` 的，追上后被纠正。
  回显属于一份文档：页面换了文档（`generation` 变）或视图的 `applied` 比上一个小（新的 isolate 从 1 数起）时，回显整个丢掉。
  每次回显变了（键入、清掉）窗口重画一次，不等光标闪烁或下一个视图。
- **文件拖入**：GPUI 的 `FileDropEvent::Entered { position, paths }` → `DragInput::Enter { data: ExternalDrag { files: paths, .. }, pointer }`；`Pending { position }`
  → `DragInput::Over`；`Submit { position }` → `DragInput::Drop`；`Exited` → `DragInput::Leave`。`pointer` 的 `x,y` 经与指针相同的 `input::local`
  换算，不带按键；目标节点由渲染器命中。`RendererView.drop_effect` 决定壳显示的拖放光标。`File` 对象的路径由 P24 的 `ExternalDrag` 给出。

### 文件拖入

`FileDropEvent::{Entered, Pending, Submit, Exited}` → `dragenter/dragover/drop/dragleave`（P24 负责 `DataTransfer` 内容，本包负责事件来源和坐标）。
`File` 对象的路径通过 `webUtils.getPathForFile`（P21）取得。

## 步骤

1. `keymap.rs` + 单测（表格每一行）。
2. `input.rs`：GPUI 事件 → `ToRendererInput`；指针捕获；Shell 侧命中。渲染器侧分发到 verve-dom。
3. 指针样式与 `RendererView.cursor`。
4. `ImeBridge`（`EntityInputHandler`）与 `ime_rect`；中文微软拼音、日文 IME 手测。
5. `verve-layout` 的控件固有尺寸与 `ControlKind` 生成；`controls.rs` 绘制。
6. `<select>` 弹层、`range` 拖动、`file` 对话框接 P14。
7. 乐观回显。

## 验收

- `cargo test -p verve-gpui --test keymap`。
- `cargo test -p verve-electron --test input`（无头，直接注入 `ToRendererInput`）：点击按钮 → `pointerdown, mousedown, pointerup, mouseup, click` 顺序；
  双击 → `dblclick` 且 `detail===2`；`shift+a` 在 input 里得到 `A` 且 `keydown.key==='A'`、`code==='KeyA'`；组字 `Start/Update('ni')/End('你')`
  后 input 值为 `你` 且触发 `compositionstart/compositionupdate/compositionend` 和一次 `input`（`isComposing` 正确）；`<select>` 选择触发 `input`+`change`。
- 夹具 `tests/electron/apps/forms/`：每种控件一个；手动验收清单（截图附 PR）：微软拼音输入"加载"无残留拼音、候选框位于光标下、
  Tab 在控件间移动并出现焦点环、checkbox 点击切换、range 拖动。
- 渲染器里跑一个 300 ms 的忙循环期间连续键入，屏幕即时回显，忙完后值一致。

## 不做

触摸与手写笔事件（`touch*`、`pressure`）、`<input type=week/month>`、平台原生外观控件、`::-webkit-*` 控件伪元素样式、
系统级下拉弹窗（新窗口）、自定义 `url()` 光标、`inputmode`/虚拟键盘、`showPicker()` 之外的日期选择细节。

## 状态

### 阶段 1：输入桥（已完成；控件、`<select>`、`range`、文件拖入、乐观回显属阶段 2，未开始）

**做了什么**

- `keymap.rs`（`verve_gpui::keymap`，公开）：GPUI 的 `Keystroke`/`Modifiers` → `verve_dom::Key`/`Modifiers`，修饰键的按下/抬起由前后两次状态推出
  （`ModifiersChangedEvent`）。表里的每一行都有测试（`cargo test -p verve-gpui --test keymap`），数值取自 Electron 39.8.10 的实测。
- `input.rs`：GPUI 的按下/抬起/移动/离开/滚轮/按键 → `ToRendererInput`。目标节点由 Shell 在 `Plan.hitboxes`（`resolved_hitboxes` 的结果）里找，
  `click_count` → `Pointer.count`，按住的键 → `Pointer.buttons`，Navigate 键 → 3/4。映射是不需要窗口的纯函数，单测直接构造 GPUI 的事件结构。
  `KeyRoute` 是按键的路径：页面有 `before-input-event` 监听时先发 `FromShell::KeyForContents`，否则直接交给页面；菜单加速键不在这里查——页面先听到键，
  页面没处理的 key down 由渲染器报 `FromRenderer::KeyUnhandled`，主进程查菜单并点击（顺序与理由见上“菜单加速键的顺序”，P15 的备注已改）。
- `wheel.rs`：页面看到的 `deltaX/deltaY` 是内容移动量的相反数；Shift+滚轮在 Windows 上被 GPUI 换成了横向，Shell 换回 `deltaY` 并让渲染器横向滚动；
  Ctrl+滚轮不滚动、不预测，渲染器在页面没阻止 `wheel` 时发 `zoom-changed`（`in`/`out`）。
- 光标：`cursor.rs` 把 `Hitbox.cursor` 变成 GPUI 的 `CursorStyle`（在 `paint` 里 `set_cursor_style`，这点沿用 P30），`auto` 在 Shell 里解析
  （链接 → 手，文本框/可编辑区 → I-beam，按快照缓存）。`cursor-changed`（Electron 的名字：箭头叫 `pointer`、手叫 `hand`、`no-drop` 叫 `nodrop`）和
  `update-target-url`（链接地址按页面的 base 解析，离开时为空串）由 Shell 在指针移动时发，只在变化时发；经新的 `FromShell::Page`。
- 输入法：`ime.rs` 的 `ImeBridge` 是 `EntityInputHandler`，只转发：`replace_and_mark_text_in_range` → `Composition(Update)`，
  组字中的 `replace_text_in_range` → `Composition(Commit)`，否则 → `Text`，清空 → `Cancel`；`text_for_range`/`selected_text_range`/`marked_text_range` 读最近一份快照里
  焦点字段的 `Draft`（UTF-8 ↔ UTF-16 用 `Draft` 自带的换算）；`bounds_for_range` 用 `ime_rect`；`ime_rect` 或焦点字段变了就 `invalidate_character_coordinates`。
  只有焦点在可输入的元素上时 `paint` 才登记输入处理器（`handle_input`）。
- 焦点：窗口焦点 → `ToRendererInput::Focus`（原来就有，渲染器现在交给 `Document::set_window_focus`）；`DomView` 持有 GPUI 的 `FocusHandle`，
  窗口打开时聚焦它，点击页面时重新聚焦；Tab/Shift+Tab 由 verve-dom 移动焦点；`:focus-visible` 有了焦点来源（verve-dom 的 `LastInput`）。
- 让位于 P43 的拾取：拾取层存在时（`DomState.picking`）桥不转发指针和滚轮。
- verve-dom：`Pointer.buttons`；`pointer*` 事件和 `contextmenu` 的 `detail` 为 0（测得），右键抬起先 `auxclick` 再 `contextmenu`（测得）；
  Navigate 键只发 `auxclick`。
- 验收：`cargo test -p verve-electron --test input`（无头）：点击顺序、`dblclick` 的 `detail === 2`、其余键的 `auxclick`/`contextmenu`、
  `shift+a` → `A`/`KeyA`、组字提交、Tab 与 `:focus-visible`、窗口焦点、Shift/Ctrl+滚轮、`cursor-changed`/`update-target-url`。

**没做 / 只做了一部分**

- **`wheel` 在 window/document/html/body 上默认被动**（Chromium 如此）：内核的 `addEventListener` 只认显式的 `passive`，没有按目标给默认值，
  所以这些节点上的 `wheel` 监听器 `preventDefault()` 仍能阻止滚动。需要内核知道事件目标是不是 window/document/html/body，没在本阶段做。
- **Navigate 键的 `app-command`**（`browser-backward/forward`）：P13 没有这个事件的来源，只发了按钮 3/4 给页面。
- **`character_index_for_point` 返回 `None`**：点到文本位置要问渲染器（`Document::text_position_at`），而平台是同步问的。
  后果：重新转换/触摸屏上的某些输入法定位不准，微软拼音的普通输入不受影响。
- **组字下划线**：`<input>` 内预编辑文字的下划线（`Draft` 的 `marked` 范围）要由文本字段的绘制来画，属阶段 2 的 `controls.rs`，现在预编辑文字显示了但没有下划线。
- **文本上的 I-beam**：`auto` 光标只在链接和文本框上解析，普通文字上仍是箭头。
- **`cursor: none`** 按箭头显示（GPUI 没有隐藏光标），自定义 `url(...)` 光标不支持；`cursor-changed` 不带图片参数。
- **页面缩放**：Shell 里还没有缩放，坐标系数恒为 1；`setZoomFactor` 接入后要在 `input::local` 里除以它（没有 `DomState.zoom` 字段）。
- **`code` 按 US 布局推断**；Windows 的 AltGr（Ctrl+Alt）的字符只经文本到达页面（`keydown` 的 `key` 是 GPUI 给的字符）；死键发 `Dead`，其 key up 的 `key` 是重音字符本身（GPUI 的 key up 不带 `prefer_character_input`）。
- `before-input-event` 的 `isComposing` 恒为 `false`（原有）。
- 已知的 Chromium 差异：`setPointerCapture` 的实测在隐藏窗口里卡死了探针（没有结论），所以页面级指针捕获没有做进桥；只做了系统层的鼠标捕获（GPUI 已有）。
- macOS/Linux 没有实测：`WM_CHAR` 去重（`Input.typed`）是按 Windows 的行为写的，其他平台的文字到达路径若不同，要看 `replace_text_in_range` 是否重复输入。

**第二轮（复查与总控的修改）**

- 改了：Shift 取自窗口（GPUI 在 Windows 上会从 `Keystroke` 里清掉 shift）；`WM_CHAR` 去重改成队列；死键发 `Dead`；悬停和滚轮用 Shell 命中的节点（`pointer_move_on`、`wheel_on`）；
  焦点环规则按观察重写（修饰键、点空白处、右/中键聚焦）；`Document` 的指针/键盘新代码放进 `person.rs`（`lib.rs` 从 1634 行降到约 1523 行），`detail`/`button` 按事件类别给，边界事件顺序同 Chromium，Alt+字母不再输入；
  菜单加速键改为页面先听到键、没处理才点击（`KeyUnhandled`，P15 文档同步），三份吞键规则合成主进程里的一份，`Control::menu_item_for_key` 删除；`before-input-event` 取消的 key down 不再有 key up；
  `FromShell::Page` 移到枚举末尾；Ctrl+横向滚轮不发 `zoom-changed`；候选框（单行输入框）放在输入框下边缘；`ImeBridge` 的组字状态记最后一次更新的文字，焦点字段变了就作废；
  光标的“文本框”判断与 Chromium 一致（只读和未知 `type` 也是 I-beam），链接的 `href` 查找不再解析地址，指针留在同一节点上时不再重算；Shift→`deltaY` 的换算只在 Windows 的行滚动上做；
  `sendInputEvent` 的 `leftButtonDown` 等修饰键填进 `buttons`；测试：组字序列、被取消的 Tab、`contextmenu` 的字段、菜单键的五个测试。
- **没改（留到阶段 2 或以后）**：
  - 拆分 `55ef5e820`：要重写历史，由总控处理。
  - `url` 依赖换成 verve-dom 的辅助函数：不省体积，没做。
  - 候选框跟着插入符水平移动、`<textarea>` 的候选框位置：要渲染器量出插入符的矩形（`caret_rect_of` 现在返回整个框），超过本轮范围。
  - `replace_text_in_range` 的范围参数（macOS 长按重音）：macOS 没验证。
  - 滚轮在 Shell 里命中两次（`input::hit` 与 `DisplayList::wheel`）：每次滚轮一次，不是每次移动。
  - `auto_cursors` 仍在每个快照版本清空（现在每个节点的开销是一次 `href` 属性查找）。
  - Ctrl+滚轮按整格累计才缩放（Chromium 从源码看是这样，没有观察到）：精确触摸板会连发。
  - 把 `Page.window` 之类死字段、`RendererView.cursor` 字段本身删掉：字段保留（避免动 P24 也在改的 `RendererView`），文档里标为不再使用。
  - GPUI `test-support`：阶段 2。

**第三轮（与 P24 阶段 2 合并）**

- 壳给了目标的指针路径也走 P24 的钩子：`pointer_move_on` 先问 `drag_moved`（拖动中只有拖动听到移动），移动后调 `drag_may_start`（鼠标选区与拖动起点）；`wheel_on`、`pointer_down_on`/`pointer_up_on` 本来就经过 `press_down`/`release`。
- `Document::person(Act)` 是人的输入的唯一入口：给瞬时激活（`activate`，P24）并记录 `LastInput`（焦点环，P32）；两者是不同的状态（输入方式与限时的许可），过滤规则也不同（单独的修饰键不算键盘使用，但算一次按下）。`press_down`、`release`、`key_down` 开头各调一次。
- `key_down_unhandled` 现在看默认动作实际做了什么（`Document::acted`）：复制/剪切真的复制了东西、粘贴、真的撤销了什么（没有可撤销的 Ctrl+Z 仍是菜单的）、可编辑区里的编辑键；Escape 取消拖动时 `key_down` 返回 `false`，算已处理。文本框里的方向键、删除、Enter、Tab 仍按静态规则。
- `pointer_init(pointer, buttons)` 只用于鼠标类事件（`detail` 是点击数）；P24 的拖动事件改用 `person::fields`：`dragstart` 是 `detail` 0、`buttons` 1，`drag`/`dragenter`/`dragover`/`drop`/`dragend` 是 `detail` 0、`buttons` 0（第二次复查的 `drag` 探针，`Input.setInterceptDrags`；CDP 的拖动带不了按键，所以真实的系统拖动的 `buttons` 没有定论）。
- `lib.rs` 1571 行（上限 1661）。

**第四轮（第二次复查）**

- 改了：
  - 输入法：焦点移走时 verve-dom 先结束进行中的组字（`compositionend`，文字保留，在 `blur` 之前，无 `input`，`imeblur` 探针）；GPUI 桥丢掉组字状态，并在下一帧不登记输入处理器，让 GPUI 在系统一侧结束组字；密码框关闭输入法。
  - 死键 + 空格得到一个重音（`{key:"space", key_char:"´"}`），死键 + 不能组合的字母时按键是那个字母、两个字符走文本；`WM_CHAR` 去重队列不再在焦点变化时清空（在途的 `WM_CHAR` 还会来）。
  - 拖动与选区用壳给的目标（`drag_moved`/`drag_released` 带目标；`begin_selecting` 的“有位置”改成参数）；第二次按下（双击）不再武装拖动；`drag`/`dragenter`/`dragover`/`drop`/`dragend` 的 `buttons` 为 0。
  - `-webkit-app-region: drag` 区域内页面收不到按下和抬起，移动变成一次 `Leave`（依据 Electron 无边框窗口文档和 GPUI 的源码，不是观察）。
  - “已处理”只来自按键的默认动作里真的跑了的命令（`keys3` 探针）：`default_acts` 删掉；表在 `tests/input.rs`（`which_keydowns_are_handled_is_frozen_from_electron_39_8_10`）；输入法接走的键算已处理；没有页面时的 key down 报为没处理，窗口的加速键仍可用（`Hub::input`，来自 Electron 的源码，隐藏窗口观察不到）。
  - contenteditable 里 Alt+字母不再输入；过期的壳目标（节点已被移出文档）改用页面自己的命中；held 加速键的测试数点击次数（每次重复一次）。
- **字段没有撤销历史**（`<input>` 里输入后 Ctrl+Z 没有东西可撤销，所以点击菜单项）；真 Electron 里输入后的 Ctrl+Z 会撤销（`type-x-then-ctrl-z-in-input`）。contenteditable 的这个情形已有测试。
- 历史备注：文档提交 `d8ca485fc`（折叠后在合并提交之下）还改了 `msg/input.rs` 里 `RendererView.cursor` 的注释；接受，不为它重做合并。
- 没做：
  - `<textarea>` 的插入符大小的候选框矩形（要 P31 的 `Draft` 排版量字符位置，超过约 80 行）；
  - 三份“能输入文字”的判断合并；
  - 滚轮后补一次合成的移动（`:hover` 在鼠标动之前滞后）；
  - `a_wheel_the_page_prevents…` 测试加强（还要等一段时间才能断言没有 `zoom-changed`）；
  - `contents_page.rs` 里关于 `sendInputEvent` 越过 `before-input-event` 的注释（P13 的，39.8.10 其实会发）；
  - `replace_text_in_range` 的范围参数。

**给 GPUI 测试平台的发现**：GPUI 的 `test-support` 特性有 `TestAppContext`/`VisualTestContext`（`simulate_event`、`simulate_keystrokes`、`simulate_input`、
`simulate_mouse_down` 等），在内存里驱动窗口，不碰桌面。把 `DomView` 放进测试窗口、注入 `MouseDownEvent` 和输入法调用，就能自动测 `ImeBridge` 和
`KeyRoute`（现在这两个只能靠手测）。代价：给 `verve-gpui` 的 dev-dependencies 加 `gpui` 的 `test-support`（拉进 `collections`/`http_client` 的测试支持，编译时间变长），
再写一个小的测试夹具；估计 200 行以内。没有加。

**测试命令**（我只跑了 `cargo check`）

    cargo test -p verve-dom --test input
    cargo test -p verve-gpui --test keymap
    cargo test -p verve-gpui --lib --features jit
    cargo test -p verve-electron --test input
    cargo test -p verve-electron --test headless --test web_contents --test menu

**手测清单**（在真窗口里，需要一个人；Windows）

1. 打开有链接和按钮的页面：点链接，页面导航；点按钮，`click` 触发；双击一个带 `dblclick` 监听的元素，监听里 `detail === 2`。
2. 在 `<input>` 里输入英文、大写（Shift+a）、数字、标点；退格、Delete、方向键、Home/End 工作；输入的每个字符只出现一次。
3. Tab / Shift+Tab 在按钮、输入框、链接间移动，焦点环出现（键盘导航后）；用鼠标点按钮不出现焦点环，点输入框出现。
4. 滚轮滚动页面和内层可滚动区域；Shift+滚轮横向滚动；Ctrl+滚轮不滚动（应用监听 `webContents.on('zoom-changed')` 时能收到）。
5. 光标：悬停链接是手，悬停输入框是 I-beam，`cursor: crosshair`/`not-allowed`/`col-resize` 的元素上形状对应；`webContents.on('cursor-changed')` 收到 `hand`/`text`/`pointer`；
   悬停链接时 `update-target-url` 收到地址，移开收到空串。
6. 菜单加速键：设了 `Ctrl+O` 之类加速键的菜单，在页面里按下，页面先收到 `keydown`/`keyup`，菜单项随后触发；页面在 `keydown` 里 `preventDefault()` 则菜单项不触发；在输入框里按 `Ctrl+A` 是全选、不触发菜单项，`Ctrl+B`（没有页面用途）触发。给 `webContents` 加 `before-input-event` 监听后，监听先收到键，`preventDefault()` 后页面和菜单都收不到（keyup 也不再到监听器和页面）。
7. 微软拼音：在 `<input>` 里输入“jiazai”，选“加载”：输入框里没有残留拼音、预编辑文字带下划线（下划线绘制属阶段 2）、候选框在输入框的下边缘（不是输入框的一半高度处；还不跟着插入符水平移动）；
   提交后只有一次 `input`，`compositionstart/update/end` 各自出现。Esc 取消组字后输入框是空的。
7a. 死键布局（美式国际、德语、法语等，Windows 设置里加一个）：输入 `´` 再输入 `e`，输入框里只有 `é`（不是 `´é`）；输入 `´` 再输入 `x`，得到 `´x`；`keydown` 的 `key` 先是 `Dead` 再是 `é`。
7b. Shift+数字和标点（`!`、`:`、`+`）：页面 `keydown` 的 `shiftKey` 为 `true`；Ctrl+Shift+`=` 触发带 `CommandOrControl+Plus` 加速键的菜单项。
7c. 在输入框里很快地连敲一串字符（或让页面忙一会儿时敲）：每个字符只出现一次。
7d. 微软拼音输入“jia”后不选词，直接用鼠标点另一个输入框、按钮或空白处：已输入的拼音留在原来的框里、不再变化，之后键盘照常（Tab、空格、字母都有效）。7e. “´”再按空格：得到一个“´”（不是“ ´”）；“´”再按“x”：得到“´x”。7f. 候选框：`<textarea>` 里它在文本框左侧的垂直中间，空的 contenteditable 行里在整个编辑区的位置（不在插入符处，已知）。7g. 密码框里微软拼音不弹候选框（输入法被关掉）。10. 无边框窗口（`-webkit-app-region: drag` 的标题栏）：拖动窗口，松开后在文字上移动鼠标，什么也不会被选中；标题栏上的 `no-drag` 按钮仍可点击。
8. 窗口失焦再回来：`document.hasFocus()` 先假后真，`window` 的 `blur`/`focus` 事件各一次。
9. 打开检查器的元素拾取：拾取期间页面收不到鼠标事件，退出后恢复。

### 阶段 2：控件、字段里的撤销、候选框（做了一半；第二部分接着做）

**做了什么**

- **契约**（见上“第二阶段契约变更”）：`ControlKind`/`SelectOption`/`DateKind`/`ControlLook`、`ToRendererInput::Choose`、回显与文件拖入的映射。
  与草案不同处：文字不进 `ControlKind`（布局把字段的值当盒子里的生成文字排版），几何由布局给出；`PaintItem::Control` 另带 `look: ControlLook { accent, color, disabled }`
  （契约文字里写的是“`disabled` 不进 `ControlKind`”，实现把它放进 `look`，因为壳画勾、滑块时要降低对比）。
- **尺寸**：Electron 39.8.10 的实测在 `SCRATCH\p32b\size-1.json`/`size-1.25.json`（探针 `p32b\size`），边距、边框、字体进 `USER_AGENT_SHEET`，尺寸（复选框、range、date 等也是）随字体和属性变的在 `verve-layout/src/controls.rs`
  （`size`、`cols`、`rows`、`<select>` 最宽的选项）。文字字段的字符宽 7px、加 29px、行高 15px 都是 13.3333px Arial 下的测得值，按字号等比。
  DPR 1.25 下文字相关的尺寸会差一点（Chromium 对物理像素取整），没有复现。
- **绘制**：`verve-gpui/src/controls.rs` 把 `Control` 降为 `Fill`/`Border`/新的 `Shape::Caret`，窗口和软件绘制器（`screenshot.rs`）用同一份：勾、箭头、滑块、进度条、仪表（颜色按 HTML 标准）、
  色块、选区（固定的高亮色，和页面选区同值；`::selection` 没有支持）、组字下划线（1px，字段文字色，`<input>` 和 `<textarea>` 都有）、光标（530 ms 闪烁，移动后先常亮；失焦时布局不给光标，所以停止）。
- **候选框**：`RendererView.ime_rect` 现在是焦点字段的光标矩形（`DisplayList::caret_of`，经滚动帧换算），`bounds_for_range` 把候选窗放在光标正下方
  （单行输入框和 `<textarea>` 一样，水平跟着光标）。
- **字段撤销**：`field_undo.rs`：每个字段一份历史（上限 1000），连续输入合成一步（在上一个字符停下的地方继续打），删除和选区替换单独成步；Ctrl+Z/Ctrl+Shift+Z/Ctrl+Y，
  发 `beforeinput`/`input`（`historyUndo`/`historyRedo`）；有可撤销的才算“已处理”（没有则仍交给菜单，与 `keys2` 的观察一致）。
- **`Choose`**：带选项的序号（两个选项可以同值）；渲染器收到后调 `Document::choose_option`（`input` 然后 `change`；禁用的、已选中的什么都不发）。
- 测试：`cargo test -p verve-electron --test forms`（复选框点击、`<select>` 选择、字段撤销、`forms` 夹具的几何）；`field_undo`、`controls`（两处）的单测。
- 夹具 `tests/electron/apps/forms/`：`expected-geometry.json` 和 `expected-chromium.png` 取自 Electron 39.8.10（隐藏窗口，临时 profile，480×270，DPR 1）。几何逐项比较：
  比较见第二轮：随文字变的控件和孪生 `<span>` 比差值，其余精确到 0.02px，y 用每行的零尺寸标记量。

**没做（留给第二部分）**

- 步骤 4 的交互：`<select>` 弹层（`deferred`，方向键/Enter/Esc，夹在窗口内；`Choose` 的发送端）、`range` 拖动、`type=file` 经 P14 的打开对话框（`VERVE_NO_SYSTEM_DIALOGS` 下的答复）、
  `color`/`date` 的窗口内弹层。复选框/单选框在 verve-dom 里已经会切换（测试覆盖）。
- 步骤 5 的 `character_index_for_point`（仍是 `None`）；
- 步骤 6 文件拖入（GPUI `FileDropEvent` → `DragInput`；映射已写进契约）；
- 步骤 7 乐观回显（`Isolate::send` 的任务号要从 `Hub::input` 返回，壳里的 `Echo`；契约已写）；
- 步骤 8：文字上的 I-beam（先观察 Chromium）、三份“能输入文字”判断合并、GPUI `test-support` 测试文件；
- 步骤 9 的像素比较（夹具和 `expected-chromium.png` 在，比较没写）；
- 文字字段的横向/纵向滚动（光标出界时不会滚进来：`<input>` 是 `overflow:hidden`，长文字的光标矩形在盒外）；
- `type=file` 的内部文字（“Choose File / No file chosen”）和日历图标：布局没有为它们生成文字（`date` 显示 `mm/dd/yyyy` 或值）；
- `<select multiple>`/`size>1` 的列表框不画选项（只画一个空盒子）；`<button>`/`submit` 用 UA 的 `2px outset` 边框，不是 Chromium 的圆角平面外观；
- “作者给了背景或边框就按普通盒子画”：只实现了 `appearance: none`；
- 组字时的回显；
- 暗色：`color-scheme` 没有支持。Electron 39.8.10 里没有 `color-scheme` 时控件在暗色系统主题下仍是白底黑字，所以 UA 样式表**没有**暗色规则（第一部分误加了，已删）。

### 阶段 2 第一部分，第二轮修正（审查的 9 条 MUST、集中测试的两项和多数 SHOULD）

**做了**

- **尺寸模型（MUST 3）**：`adjust` 不再把固有尺寸写进 `width`/`height`。在 flex/grid 容器里样式保持 `auto`，固有内容尺寸放在 `BoxProps.intrinsic`，由该盒的 `Ifc::measure`
  当作内容尺寸给 taffy，所以输入框、textarea、select、按钮（和复选框）又会拉伸，在窄的行里仍保持自己的宽度；在普通流里仍写进样式。有固有尺寸的控件即使没有文字也持有一个 `Ifc`。
  固定尺寸（复选框 13、range 129×16、color、date/time/file 随字号）从 UA 样式表移到 `adjust`；`select` 的 19px 高、列表行（行高 + 2）、`<textarea>` 的列宽（"0" 的宽）也在这里；`line-height` 进高度（`line-height: 30px` 的输入框 36 高）；`appearance: none` 的复选框是 0 × 0。
- **光标与选区的框架（MUST 5）**：`TextField` 的 `Control` 项现在从 `inline_content` 里字段自己的裁剪与滚动帧内发出（`Painter::text_field`），所以长值的光标被裁剪，滚动后的 `<textarea>` 里光标和 `ime_rect` 跟着滚动。
  选区改为布局画的 `Box`（`Painter::selection`，在文字之下），`TextField` 不再带 `selection`；没有焦点的字段不画选区；有选区时不给光标；窗口不活动时不闪烁；下一次翻转安排在 `BLINK − 已过 % BLINK`。
- **按字节的位置（MUST 6）**：生成文字的 `Stop.byte` 现在是生成串里的字节（原来是 0），`Segment` 的末尾字节也补上了；字段用 `inline/query.rs` 的 `x_at`（现为 `pub(crate)`）找光标、选区和组字的横坐标。
  密码框把值的第 n 个字符映射到第 3n 个字节（`•` 三字节）。`\n` 之后的光标在下一行（空行，或结尾换行下面的一行）。
- **基线（MUST 7）**：`BoxProps.baseline`：文本输入、按钮、select、date 取文字基线（即使 `overflow: hidden` 裁剪），空字段取文字放在控件高度正中的基线；复选框、单选框、range 取边框盒的下沿。
- **`appearance: none`（MUST 8）**：文本字段总是出 `TextField`。契约文字已恢复。
- **暗色（MUST 4）**：删去 UA 样式表里的暗色块；`color-scheme` 未支持。
- **UA 样式表**：`line-height`/`font-weight`/`font-style`/`text-transform`/`text-indent`/`word-spacing` 在控件上复位；`input[type=image]` 无 padding 和边框；按钮背景 `#f0f0f0`；禁用的输入框和 textarea 用 Chromium 的颜色。
- **撤销（MUST 9）**：(a) 脚本改过值之后（字段文字与历史末尾的文字不同）历史作废，之后键入从新值开始；(b) 输入法提交记为一步，第一次提交并入之前的键入，之后每次提交单独一步（"ab"、加、载：Ctrl+Z → "ab加" → ""）。
  另：连续的退格/Delete 合成一步；字段被释放时历史随 `forget_nodes` 清掉。
- **第二部分的接口**：`Choose` 带选项序号；`SelectOption` 不含隐藏选项，`<optgroup disabled>` 里的选项禁用；`Document::choose_option`（原来的 `choose` 按值，留给 React 测试）。
- **夹具（MUST 1、2）**：用 `appendSwitch('lang', 'en-US')` 重录 `expected-geometry.json` 和 PNG（隐藏窗口，Electron 39.8.10）；测试用孪生 `<span>`（按钮、submit、select、列表框、textarea）比较“控件 − 孪生”，其余按字号定的尺寸精确比较（1/64 容差），y 在 2px 内。
  观察到：submit 57.5 × 21，textarea 168 × 36，date 116.33 × 21.33，time 98 × 24，file 253 × 21（zh-CN 下 submit 是“提交”）。
- **中心的两项**：选区跨两行的单测改成 `tests/controls.rs` 里的布局测试（第二行 13.33 宽是对的：两个字符，旧期望 7 是错的）；两处 clippy（`is_multiple_of`，`Caret` 分支拆成 `caret`）。

**没做 / 偏差**（原因）

- **文本字段的宽度按字体算**（SHOULD）：仍是 13.3333px Arial 的常量按字号等比。Chromium 的 `20·round(avg) + round(max) − round(avg)` 要字体的平均与最大字符宽，`TextMeasurer` 没有；Arial 16px 的 Verve 值 211 对 203，等宽字体 177 对 163。需要给 `TextMeasurer` 加这两个度量，另做。
- **文字在高输入框、select、按钮里垂直居中**（SHOULD）：没做（行仍在顶部）。
- **按钮背景/边框的计算值**：背景改成 `rgb(240,240,240)`，边框颜色仍是 `#767676`（Chromium 的计算值是黑色，但它是主题绘制的；Verve 按 CSS 画边框，黑色的 outset 边框会明显变丑）。color 输入的边框同。
- **`webContents.undo()`、Undo 菜单角色、`execCommand('undo')` 触及焦点字段**：没做（它们走 `editing.rs` 的 `travel`，只服务 contenteditable）。
- **撤销历史存差量**（SHOULD）：没做，每步仍是整份 `Draft`（上限 1000）。
- **与 Chromium 有意的差别**：Chromium 的历史是每个文档一份（在字段 B 或 body 上 Ctrl+Z 会撤销 A 并把焦点移回 A）；这里每个字段一份，Ctrl+Z 只作用于有焦点的字段。
- **`<fieldset disabled>`、`indeterminate` 的绘制、下划线用 `caret-color`**：没做。`look.color` 仍先取 `caret-color`。
- **文本字段宽度、监测的 20px 下的 select 高**：select 单行高在 20px 下 Verve 给 27，Chromium 26（行高 + 4 的公式差 1）。
- **提交的历史**：把 `ControlLook.color` 并入 3010fb3d8 的修正单（fixup）已做，但“把 Choose 和撤销的测试移进各自的提交”没做（它们在 309fddcae 里一并加入）；`forms.rs` 复制自 `input.rs` 的 `Page`/`launch`/`send`/`key`/`eval` 没有移到 `tests/support`。

**第四轮补充**（审查 2 的 MUST A–D 和中心的两项）

- date/time/datetime-local 的尺寸是**内容盒**：边框盒 116.33 × 21.33 减去 padding 1 和边框 4 → 内容 `10 + 7.6·字号` × `2 + 1.15·字号`（time `6.975·字号` × `1.5·字号`，datetime-local `13.75·字号`）。
- 基线：color 在边框盒下沿上 6px，`<select multiple>`/`size>1` 在最后一行（下沿上 3px），file 取文字基线（`BaselineRule::FromBottom` 和 `Text`）。
- 光标跨换行：取最后一个在光标之前结束的文字片段，再按其间的 `\n` 个数往下数行（空行、结尾换行下面的一行）。
- 字段文字取字段自己的字体、颜色、字距、大小写、`line-height`、`white-space`（生成文字只读交给它的样式）；单行字段总是 `pre`，`<textarea>` 的 `normal` 当 `pre-wrap`、`nowrap` 当 `pre`。
- flex/grid 里的字段 `min-width/min-height: auto` = 固有尺寸，所以窄行里不收缩；`<input>` 的 `overflow` 为 `clip !important`；`<textarea>` 列数取 ceil。
- 夹具 y 用每行的零尺寸标记（它的上沿是基线）比较控件到标记的距离。
- 撤销：Ctrl+Backspace 单独成步。**没做**：脚本把值改回同样文字时清空历史（要节点上的值版本号，现在只比文字）；`choose_option` 之外的 `Choose` 路径无变化。

**手测清单（第二部分做完后一起）**：复选框切换；`<select>` 鼠标和键盘；`range` 拖动；Tab 在控件间移动并出现焦点环；文件输入打开系统对话框；
微软拼音在 `<input>` 和 `<textarea>` 里带下划线、候选框在光标下；字段里 Ctrl+Z；页面忙时输入。
目前已可手测：光标闪烁、选区、组字下划线与候选框位置、Ctrl+Z/Ctrl+Y、复选框/单选框/滑块/进度条/仪表/色块的外观。

### 阶段 2 第二部分（做了一半：字段里的点击与滚动、`<select>` 弹层与列表框、range、文件拖入；其余未做；第二轮修正已做）

**做了**

- **字段里的点击**（观察：Electron 39.8.10，隐藏窗口；探针 `p32c/click`，`p32c-review/fld-out.json`、`fld3-out.json`，拖动用 CDP `Input.dispatchMouseEvent`，因为 `sendInputEvent` 的移动不会扩选）：
  布局的 `LayoutEngine::field_offset_at` 把窗口点换成字段值里的字节（最近的边界，和点所在字符的字节），经 `Document::set_field_position_provider` 给 verve-dom（`field_click.rs`）。
  - 单击放光标：`<input>` 只有一行，不论 y 在哪（上、下 padding 里也是）；`<textarea>` 把 y 夹到最后一行再按 x（`ta` 底部点在 "four" 上，x 在行尾之后是 13）；行尾之后到行尾；
    点在开头的空行上是那一行（不是文本末尾）；只有末尾换行留下的空行之下才是文本末尾。Shift+单击从旧锚点延伸。按下时页面自己的选区折成字段前的光标（类型 Caret）。
  - 双击取词（`Draft::word_span`、`select_word_around`，旧的 `select_word_at` 已删）：字母数字和 `_`，`'` 在两个字母之间、`.`/`,` 在两个数字之间也算词内（`foo_bar `、`don't `、`3.14 ` 各是一个词，
    `a.b`、`e.g.` 在点处分开），加后面的空格和制表符；孤立的标点连后面的空格；空格段、换行单独。**与 Chromium 的差别**：Chromium 的 CJK 按词典分词（你好 / 世界 / 中文 / 输入），这里整段字母是一个词。
  - 双击后继续拖动按词延伸（`extend_by_words`；观察：`hello world foo bar baz` 里双击 `world` 得 6–12，拖到 `hello` 是 0–11 反向，拖到 `foo` 是 6–15，词后的空格不算）。
    三击在 `<input>` 全选、在 `<textarea>` 选一行连换行。拖到字段外：夹到最近边界（`<input>` 里拖到下方在同一列；`<textarea>` 下方取最后一行的 x），和观察一致。
- **光标滚动**：`<input>` 打字超过右缘后 `scrollLeft = 光标 x + 左右 padding − clientWidth`；`<textarea>` 光标行的下沿超出时 `scrollTop = padding 顶 + 光标行下沿 − clientHeight`，上沿超出时回到 `padding 顶 + 光标行上沿`（2）。
  `LayoutEngine::reveal_caret` 做这件事，但**只在一条消息前后焦点字段的文字、光标或锚点变了时**才调 `PageLayout::follow_caret`（`Document::field_mark`；观察：滚到 100 的 textarea 在鼠标移动、单独的 Shift、Ctrl+C 之后
  仍是 100，只有方向键和打字才拉回光标），所以滚轮或脚本滚走的字段不会被下一次鼠标移动拉回，也不再每次移动都克隆值并排版。
  `PageLayout::follow_focus`：`<input>` 失去焦点时 `scrollLeft` 归零，再聚焦时恢复（观察 140→0→140）；`<textarea>` 保持 `scrollTop`（52）。
- **`<select>` 弹层**（`verve-gpui/src/popup.rs`）：由文档决定何时开（`Document::take_open_select`，追加在 `RendererView.open_select`）：没被取消的 `mousedown`（按钮 0）、没有 Alt 和 Ctrl 的 F4、Alt+Up、Alt+Down、
  `keypress` 之后的 Space（1 秒内没打字时）和 Enter；页面照常听到触发键的 `keydown`；被取消的不开（观察：`sel3-out.json`、`sel4-out.json`，每个用例一个新窗口，以"下一个 Down 有没有到页面"判断弹层开没开）。
  壳在同一个视图的显示列表上打开；每次状态变化（悬停、按键、点选、滚轮）后 `window.refresh()`；它的 select 不在了、被禁用、没有焦点，页面导航、窗口失焦、窗口改变大小时关闭；选项或位置变了就跟着更新；滚轮只在指针位于弹层上时转它；
  弹层先于窗口的拖动区接按下。弹层本身：`Popup` 是纯数据，`deferred(..).with_priority(100)` 画，向下展开，不够时向上或变矮并滚动，水平夹在窗口内；悬停、点选、点外面关闭、Up/Down/Home/End/PageUp/PageDown、
  共用的预输入、Enter/Space/Tab 选定。**观察到页面听到的、但没在可见窗口里确认**：在弹层里用键移动不发事件，Esc（移动之后）、Enter、Alt+Down 选定高亮项并发 `input`、`change`；Enter 之后 Chromium 还发一个 `click`，这里没发。
- **关着的 select 的按键**（`select_keys.rs`）：Up/Down/Left/Right/Home/End、字母立即改选项，发 `input` 然后 `change`，跳过禁用项；PageUp/PageDown 是 ±3 个选项（按全部选项算，落在禁用项上则往前走）；
  预输入（`verve_dom::TypeAhead`，和弹层共用）：1 秒内的字母成前缀（`b a n d` 到 Bandana），同一字母循环（`b b` 到下一个 B）。字符在 `keypress` 没被取消之后才到这里（原来走不到）。
- **列表框**（契约：`ControlKind::Select` 的 `list: Option<f32>`，在自己的 docs 提交里）：选项作为生成文字一行一项排在框里，`overflow: clip`（`select[multiple], select[size]`），每个选中的行罩半透明的蓝，没有选择时一行都不罩；不画箭头。
  **没做**：列表框的交互（点选、Ctrl/Shift 多选，要追加的 `ToRendererInput` 变体）和框内滚动。
- **range**（观察：`p32c/rng`、`fld2-out.json`）：`range_drag.rs`。`Dom::value` 对 range 返回清洗后的值（此前 `draft` 先于 range 判断，一直是 ""）；人或脚本设的值存在 `draft`（脏值），`value` 属性仍是默认值（`reset()` 会回到它），
  拖动不再写属性。默认值取中点并吸附到 step；按下立即设值并发 `input`，拖动每次变化发 `input`，松开时值变了才发 `change`；方向键 ±step、PageUp/PageDown ±(范围/10)（至少一个 step）、Home/End；
  `step="any"` 时方向键是范围的 1/100（0 到 1 的 0.5 之后是 0.51；0 到 50 的 10 之后是 10.5、11）。值按 JavaScript 的数字写法（`boa_engine::JsString::from(f64)`），小数位数取 step 和 min 的位数，不再 `×1e9`。
- **文件拖入**（`verve-gpui/src/drop.rs`）：同前；另外 GPUI 把文件拖动同时变成左键按下的 `MouseMove` 和 `Submit` 时的 `MouseUp`，所以 `input::mouse_move`/`mouse_up` 在 `cx.has_active_drag()` 时跳过，
  页面只听到 `dragenter`/`dragover`/`drop`，没有多出来的 `mousemove` 和第二个 `dragover`。（`drop.rs` 的单测看不到这一层；靠下面的手测。）
- 小处：`key_default` 的复制/剪切/粘贴键移到 `clipboard_key`；`list_row` 和 `line_height` 的文档各回各处；`kind_of` 的 range 用 `range_limits`；`forms.rs` 的 `press` 不再和 `click` 重复。
- 测试：`forms.rs`（点击放光标、输入框下方和开头空行的点击、鼠标移动不把滚走的字段拉回、双击/Shift/三击/拖动、打字滚动、关着的 select 的按键、range）；`verve-dom/tests/select.rs`（PageUp/PageDown、预输入、何时开弹层）；
  `field.rs` 的单测（词规则的观察用例、CJK、按词拖动）、`range_drag.rs`、`popup.rs`、`drop.rs` 的单测。

**没做（留给下一位）**

- `<textarea wrap=off>`（`white-space: pre`）的水平方向光标追随：`reveal_caret` 只管竖向；
- 弹层压在窗口拖动区上时，系统层面的拖动区仍按整个区域算（按下会被系统当作标题栏）：壳里已先让弹层接按下，但要真的可点，得在弹层打开时把它的矩形从 `set_drag_area` 里减掉；
- 步骤 3 之外的：`type=file` 经 P14 打开对话框（`VERVE_NO_SYSTEM_DIALOGS` 的答复）和内部文字（"Choose File / No file chosen"）、`color`/`date` 的弹层和日历部分；
- 乐观回显（步骤 6）：`Hub::input` 返回任务号、壳里的 `Echo`、忙时组字的处理，都没开始；
- 步骤 7 的零碎：`webContents.undo()`/Undo 角色/`execCommand('undo')` 触及字段、脚本把值设回同样文字时清空历史、`<fieldset disabled>`、`indeterminate` 的绘制、
  `caret-color` 给组字下划线、文本字段宽度按字体平均/最大字符宽算、颜色和复选框的作者 padding、20px 下 select 高 27 对 26、输入框/select/按钮里文字的垂直居中；
- 步骤 8：文字上的 I-beam、三份"能输入文字"判断合并、GPUI `test-support` 测试文件（`ImeBridge`、`KeyRoute`、弹层和 range 的鼠标路径、回显）；
- 步骤 9：夹具的像素比较；
- `character_index_for_point`（输入法）仍是 `None`：现在有 `field_offset_at`，接上即可（`ime.rs` 里要经渲染器问一次）。

**手测清单（第二部分，加在第一部分的后面；弹层在隐藏窗口里不显示，下面带 * 的只能在可见窗口里看）**：在字段里点击放光标，点在 `<input>` 上下 padding 里和 `<textarea>` 最后一行之下；双击选词、三击、Shift+点击；
双击后按住向左右拖（按词扩选）；从字段里按住拖出去再回来；在 `<input>` 里打字超过右缘会滚，点到别处再点回来滚动位置恢复；滚轮滚走一个 `<textarea>` 后移动鼠标不会跳回；
\*`<select>` 的弹层：按下左键打开、Alt+Down、F4、Space、Enter 各打开一次；鼠标悬停时高亮跟着动；Up/Down 键移动高亮；Esc 关闭（移动之后 Esc 是否改选项，Chromium 的可见窗口里要确认）；
点弹层外面关闭；弹层打开时缩放窗口或切到别的窗口会关；弹层压在 `-webkit-app-region: drag` 的区域上时能不能点（上面"没做"）；关着的 select 上按字母、多字母前缀、PageUp/PageDown、Up/Down；
列表框（`size=4`）里选中项罩着蓝，没选时不罩；range 拖动、方向键、`step=any` 的方向键；\*从资源管理器把文件拖进窗口再放下、拖进再拖出（页面只听到 drag 事件，没有 `mousemove`/`mouseup`）；
`type=file` 的对话框和页面忙时打字（这两项的实现未做）。

### 阶段 2 第二部分 b（上半：文件框、乐观回显、列表框交互、输入法与弹层的零碎；颜色/日期弹层、第一部分的零碎、阶段 1 的零碎、像素比较未做）

观察都取自 Electron 39.8.10（隐藏窗口，每个用例一个新窗口，临时 profile，`--lang=en-US`）。探针：`p32e/{file,inner,lb}`（上一位）、`p32f/{act,lb2}`（修正轮：`click()` 与用户激活，Ctrl+Shift，无活动行的按键，拖动；
输出 `act-out.json`、`lb2-out.json`、`lb3-out.json`、`lb4-out.json`）。**写“观察”的只是这些探针里真的看到的；其余写“推断”并给出来源。**

**测试：这一轮和上一轮都没有运行任何测试**（只跑了 `cargo check`，由协调者集中运行测试）。要跑的是 `verve-dom`、`verve-layout`、`verve-gpui` 的单元测试和集成测试，以及 `cargo test -p verve-electron --test forms`、
`--test file_input`（verve-dom）；新增或改过的测试见下。

**做了**

- **`type=file`**（契约见上“`type=file`”两条）：verve-dom 的 `file_input.rs`（`Request::ChooseFiles(FileRequest)`、`Document::choose_files`/`cancel_files`、`input.files` 是 `FileList`、`value` 是 `C:\fakepath\名字`、只能赋 `''`；
  `input.files = 列表` 换成列表里带主机路径的文件、不发事件；`form.reset()` 清空；节点被扫掉时文件和 `FileList` 一起释放）；
  主进程 `api::dialog::page_files` 把它交给 P14 的打开对话框（父窗口是页面所在窗口，`accept` 映射成一个扩展名过滤器，`multiple` 对应多选）；答复经 `ToRendererInput::Files { node, paths }` 回到页面，
  **答复只给发问时的那份文档**（`Hub::page_generation` 变了就丢）。测试模式没有第二套：无头 Shell 用 `queue_dialog_answer`/`hold_dialogs`（P14 的），真实 Shell 在 `VERVE_NO_SYSTEM_DIALOGS` 下一律按 `DialogSpec::default_answer()`（取消）答。
  观察：点击、焦点上的 Space（`keyup`）和 Enter 在 `click` 之后问；**脚本的 `click()` 和派发的 `click` 事件在人的瞬时激活里（按钮的 `onclick`、`setTimeout(…, 0)`）同样问，没有激活时（页面脚本直接调、6 秒前的激活）不问**
  （`p32f/act`；`showPicker()` 同理，没有激活抛 `NotAllowedError`）。**Verve 的缺口**：派发的 `dispatchEvent(new MouseEvent('click'))` 不跑激活行为（只有 `click()` 和人的输入走 `events::click`），`showPicker()` 是空操作，`executeJavaScript(code, true)` 的用户手势没有传给页面（Electron 里它开选择器）；激活按人的按下、松开、键入算，和 Chromium 略有出入（Chromium 不算松开）；选了不同的文件是 `input`（冒泡、composed）、`change`（冒泡、不 composed）；选了同一批文件只有 `cancel`（冒泡、不 composed），`files` 不变。
  **没有观察到真实对话框的取消**（隐藏窗口里关掉原生对话框要动用户的桌面，不做），按 Chromium 的 `cancel` 处理，是推断；`DOM.setFileInputFiles` 传空表什么都不发。`accept` 在 Windows 对话框里的样子没法观察，
  GPUI 的对话框也带不了过滤器，所以真实 Shell 里过滤器被丢掉，只在 `DialogSpec` 里（过滤器名 “Custom Files” 是 Verve 的）。
  里面的字：`Choose File`/`Choose Files` 加 `No file chosen`/文件名/`N files`，作为盒子里的一段生成文字；UA 样式表里 `input[type=file]` **没有内边距**（修正轮前是 `3px 0 0 8px`，作者的内边距会替换它；现在盒子是 253 × 21 的内容，
  作者的 `padding` 加在外面），文字用 `text-indent: 8px` 和 `5 + 1.2 × 字号` 的行高放在 (8, 3)，`ControlKind::File { multiple, button, inset }` 的 `button` 是按钮宽（文字宽加 16），`inset` 是边框加内边距，
  壳在文字之下从内边距内侧画按钮的底和边。日期框右边的图标（日历 17.33 见方，`time` 的是 20，右边和上边各留 2px）也画了（`date_icon`）；颜色框的色块 40 × 15 原来就画。
  **已知缺口**：脚本自己造的 `File`（`new DataTransfer()` 的 `files`）赋给 `input.files` 时没有路径可存，输入框保持原样；`File` 对象在第一次读 `files` 时就读进整个文件内容（上限每个 256 MB、总共 512 MB，超过的 `size` 是 0），不是惰性的；`webkitdirectory` 被忽略；对话框开着时再点会再开一个（Chromium 每个框架一个）；
  `type` 改成别的再改回来，文件还在；`cloneNode` 不复制文件。
- **乐观回显**（`verve-gpui/src/echo.rs`，契约见上“乐观回显”）：`Hub::input` 和 `Hub::on_renderer` 返回任务号（`0` 表示没有页面接）；壳按任务号记下发给焦点单行 `<input>` 的编辑，每个视图带 `applied`，
  重画时把 `applied` 之后的编辑在**这个视图**的字段副本（`Draft`）上重放，所以追上时不丢也不重复；字体、字号、基线、颜色取自字段自己的 `Glyphs` 项（占位符的 `Glyphs` 的颜色换成字段的文字色），光标矩形跟着移。
  **键入或清掉回显时窗口立刻重画**（`input::key` 返回 `true` 则 `window.refresh()`，输入法路径同样），不等光标闪烁或下一个视图。**回显属于一份文档**：文档的 `generation` 变了，或视图的 `applied` 变小（新 isolate 从 1 数），回显整个丢掉。
  **不回显**：组字（平台的标记文字要等页面追上才画；忙的时候组字没有下划线、没有候选字显示）、`<textarea>`、有 `maxlength` 或有选区的字段、不是打字和左右、Home、End 的键（Ctrl 组合、Enter、Tab）、点击和焦点变化。
  这些输入，加上指针的松开和按住按键的移动，**会让回显停止记新的编辑，直到页面追上它**（已经记下的留着，不闪）；被主进程截走的键（`before-input-event`，任务号是 0）本身不回显，已记下的编辑留着，并等到**下一个有号的输入**被页面跑过才继续（主进程稍后以壳看不到的任务转交它）。
  **没有字形可取的字段（没有文字又没有占位符）在页面答复第一次之前什么都不显示**（不只是第一个字符：重画要从字段自己的 `Glyphs` 项取字体，而视图在页面答复前没有这一项；让布局给空字段发一个零字形的 `Glyphs` 项可以补上，没做）。
  字段已经滚动时回显不跟着滚（文字照画，光标可能在框外）。页面取消了 `keydown` 的，追上后被纠正。
  测试：`echo.rs` 的单测（编辑重放、被阻塞的几种、`redraw` 画出的字形和光标位置），`forms.rs` 的任务号测试（`an_input_answers_the_number_of_its_job_…`，现在在让它通过的提交里）。**没有在慢页面上手测过**（见手测清单）。
- **列表框**（`verve-dom/src/list_box.rs`，走现有的指针路径，没有新的消息变体；契约见上“列表框”）。观察（`p32e/lb`，`p32f/lb2`）：
  - 点：按下立刻选中那一行；Ctrl+点切换（只能选一个的列表框永远选一个）；Shift+点从锚点（最后一次按下的行；没按过则是已选的选项）到它，**替换**原选区；
    **Ctrl+Shift+点和 Shift+点一样**（`cs_union`、`cs_selected`、`cs_back`：不是并上，点在已选的行上也不切换）。`input` 和 `change` 在 `mouseup` 之后、`click` 之前发一次，只在选区和按下时不同才发。
  - 拖：按住移动，选区实时变（`lb4`，两次运行都是 A、AB、ABC、AB；上一位的第二次运行是一直 A，是鼠标移动没有送到）；指针在框外（框下面）选区不变（`drag_out`，三次都是 B），没有自动滚动（没有继续观察）。
  - 键：Up、Down、Home、End、PageUp、PageDown（一页是显示的行数减一），Shift 从锚点延伸，Ctrl 只移动活动行，Space（带不带 Ctrl）切换活动行，字母预输入。**没有活动行时**（刚聚焦，没选过）：
    Down 选第一行（再 Down 是第二行，Shift+Home/Shift+End 得 AB 和 BCDEFGH），**Up 选最后一行**（再 Up 是倒数第二），PageDown 选第三行（4 行的框），PageUp 和 Home 选第一行，End 选最后一行，Space 什么都不做，
    Ctrl+Down 再 Ctrl+Space 选第一行（`lb2-out.json`）。键让选区变了就发 `input`、`change`，并滚到活动行刚好可见（观察：4 行的框第 5 行是 `scrollTop` 17）。Verve 做法：文档经 `request_scroll` 自己设偏移并发 `scroll`（修正轮 2 前只发了一个渲染器丢掉的请求，键从不滚）。禁用的行不选、被跳过。
  - **行在哪里由布局回答**（`Document::list_rows`，`ListRows { top, pitch, height }`）：边框、内边距和作者的 `height` 都算；**一页是 `size` 减一（推断：Chromium 的 `ListBoxSize() - 1`，没有观察过带作者 `height` 的框；只观察了默认 4 行的框，页是 3）**。选中行的底色画在框自己的滚动框里、从内容框起排（修正轮 2 前画在边框盒上，滚动时不动）。
  - **没有选择的列表框（没有 `selected` 属性）`value` 是 `''`，`selectedIndex` 是 -1**（观察），只有下拉框回落到第一项（`Dom::selected_option`）；点第 0 行因此照常选中并发事件（修正轮前它不发）。
  - 修了一个会让渲染器 panic 的重入借用：键处理里 `view` 的可变借用一直拿到页面的 `input`/`change` 处理函数跑完，处理函数读几何时布局要借 `view`（`RefCell already mutably borrowed`）；
    选项变少之后留下的活动行和锚点会被丢掉，不会越界。
  - 列表框的 UA `overflow` 是 `overflow-x: hidden; overflow-y: auto`（滚动框：滚轮和滚到活动行都靠它，Shift+滚轮不会横着滚）。
  - 观察：列表框的鼠标事件的目标是 `<option>`（`lb2` 的 `target` 用例：`mousedown`、`mouseup`、`click` 都是 `OPTION`）；Verve 的目标仍是 `<select>`（没做：要布局让每一行能被命中），所以委托到 `e.target.closest('option')` 的页面代码在 Verve 里不工作。
    **没做**：拖到框外的自动滚动、Ctrl 拖动、列表框滚动条的绘制。
- **输入法 `character_index_for_point`**：不问渲染器（平台同步问，页面忙时渲染器可能很久不答），由壳用渲染器上次发布的字段字形算（`ime.rs` 的 `index_at`/`boundary_near`）：`<input>` 里最近的字符边界，没有文字的字段是 0（占位符不算），
  密码框和 `<textarea>` 是 `None`。
- **“能输入文字”的判断合并**成 `cursor::Field`（`Field::of`、`takes_text`、`accepts_ime`、`echoable`、`password`），`ime::editable_focus`/`accepts_ime`、`echo::echoable`、`index_at` 都问它。
- **弹层压在拖动区上**：弹层打开时它的矩形从系统的拖动区里减掉（`app_region::drag_area_without`），GPUI 自己的拖动层同样；窗口记着现在的区域（显示列表的或嵌入者经 `Control::set_app_regions` 给的），弹层开关时用它重算。
- **`<textarea wrap=off>`**：UA 加了 `textarea[wrap=off] { white-space: pre }`，`reveal_caret` 对不换行的字段也水平跟着光标（`wrap` 属性值区分大小写，Chromium 不区分，没改）。

**没做（留给下一位）**

- 步骤 4：弹层里 Enter 之后 Chromium 发的 `click`（需要给 `Choose` 加一个字段或加变体，也没有在可见窗口里确认过）；
- 步骤 5：`color` 和 `date`/`time`/`datetime-local` 的窗口内弹层（颜色格子加十六进制框、月历和时间列表）和它们发 `input`+`change` 的观察。图标已画（见上）；
- 步骤 6：第一部分的零碎一个都没动（输入框、select、按钮里文字的垂直居中；`webContents.undo()`/Undo 角色/`execCommand('undo')` 触及字段；脚本把值设回同样文字时清历史；`<fieldset disabled>`；画 `indeterminate`；组字下划线的 `caret-color`；select 20px 下高 27 对 26）；
- 步骤 7：文字上的 I-beam（先观察）、GPUI `test-support` 测试文件（回显的纯函数部分有单测，`ImeBridge`、`KeyRoute`、弹层、range 的鼠标路径没有）；
- 步骤 8：夹具的像素比较；
- 步骤 9 里没有的：颜色/日期弹层的测试；
- 修正轮留下的：空字段（无占位符）的回显（要布局发零字形的 `Glyphs`）、`accept_filters` 自己的 MIME 表（和 `clipboard::mime_of` 重复，`application/pdf` 之类给不出过滤器，也没有 “All Files”）、
  `FileList` 是换了原型的数组（`Array.isArray` 为真）、列表框事件的目标是 `<option>`、`type` 改回 file 后文件还在、`cloneNode` 不复制文件、大文件读成空、`PLACEHOLDER`/`BULLET` 在布局和回显里各有一份
  （类型不同：字符串和 `Rgba`/`char`）、`textarea[wrap=off]` 的大小写、Space 在列表框预输入里的处理（Chromium 在 1 秒内把它当搜索串的字符）、`Dom::files` 仍在 `Dom` 里（布局从快照读它，所以不能搬到 `State`）。

**手测清单（第二部分 b，加在前面的后面；带 * 的只能在可见窗口里看）**：\*`type=file` 点一下、Space、Enter 各开一次系统打开对话框（`multiple` 的能多选），选完后框里显示文件名或 `N files`、页面听到 `input` 再 `change`，**取消后只听到 `cancel`、什么都不变**（这是推断，要看一眼）；
隐藏的 `<input type=file>` 加一个 `onclick="input.click()"` 的按钮能开对话框；列表框（`size=4`）里点一行、Ctrl+点、Shift+点、Ctrl+Shift+点、按住拖、Up/Down/Shift+Down/Home/End/PageUp/PageDown、Ctrl+Up 再 Ctrl+Space，
滚轮滚动、键盘走出可见行时自动滚；一个带 `padding` 和自己 `height` 的列表框里点的行是不是眼睛看到的那一行；
页面忙时（脚本里跑一个 300 ms 的 `while`）在输入框里打字：字立刻出现（不等光标闪），页面空闲后文字不多不少；忙时输入法组字不会显示（已知）；忙的时候页面换了地址，新页面里没有旧页面的字；
\*`<select>` 弹层压在 `-webkit-app-region: drag` 的区域上时能点中选项；输入法候选窗在点击处附近（`character_index_for_point` 现在有值，Windows 上长按/点选候选文字时用到）；
`<textarea wrap=off>` 里打一长行，光标一直在可见范围内；`* { padding: 0 }` 的页面里文件框还是 253 × 21。

### 阶段 2 第二部分 c（下半：颜色/日期/时间弹层、第一部分和阶段 1 的零碎、GPUI test-support、夹具的像素比较；阶段 2 到此结束）

观察都取自 Electron 39.8.10（隐藏窗口，每个用例一个新窗口，临时 profile，`--lang=en-US`）。探针：`E:\verve-test\p32g\{pick,cur}`（输出 `pick-out.json`、`cur-out.json`；
`p32g` 在用户的 C: 盘快满时放在 E:）。第二轮（评审之后，变基到 P36 之上）的探针：`E:\verve-test\p32h\{act,ind,btn}`。**这两轮都没有运行任何测试**（只跑了 `cargo check`，由协调者集中运行）；
第一次集中运行的失败已按原因改了：测试里 JSON 与裸文本比较的三处、列表框 `click` 目标变成 `<option>` 的三处期望、`select` 在 20px 的 `LINE` 浮点误差（27 而不是 26）、空输入的 `Glyphs` 基线、时间列表测试里不在窗口里的一行。

**做了**

- **颜色、日期、时间、`datetime-local` 的弹层**（契约见上“`color`、`date`、`time`、`datetime-local` 的弹层”）：verve-dom 的 `picker.rs`（`has_picker`、`is_value`、`Document::pick_value`；点击在和 `type=file` 同一个门里
  要求弹层，沿用 `take_open_select`，Enter/Space 在颜色框上经 `click`）、`ToRendererInput::Pick`、`ControlKind::Date` 的 `value`；壳的 `verve-gpui/src/picker.rs`（色块格加十六进制行、月历、30 分一行的时间列表；
  生命期、拖动区的洞、键、滚轮都和 `<select>` 弹层一起走 `popup.rs` 里的同一批入口）。日期/时间框里的字现在写出值（`03/04/2020`、`01:05 PM`、`03/04/2020, 09:05 AM`）。
  **观察到的**只有点击发什么（`mousedown`、`focus`、`mouseup`、`click`，弹层本身不发事件）；**选值时发什么没有观察到**（隐藏窗口里没有弹层可操作，CDP 的键也没能打进日期框的分段）：
  按 Chromium 的做法推断，v1 选定时发一次 `input` 再 `change`。**要在可见窗口里看**：见下面的探针清单。
- **列表框的鼠标事件目标是 `<option>`**（`Document::option_under`；`event_target` 在 `pointer_target` 和壳走的 `pointer_down_on`、`pointer_up_on`、`pointer_move_on` 里都用它，壳发来的 `Some(select)` 也一样；观察 `p32f/lb2` `target`；测试 `…when_the_shell_names_the_select`）；**一页是 `size` 减一，不随作者的 `height`**（观察：`size=4`、`height: 200px` 的框 PageDown 是 A、D、G，代码早已如此，这次把
  “推断”改成观察）；**空格在 1 秒内的预输入里是搜索串的字符**（`a`、空格、`c` 选中 `a c`），否则切换活动行；
  `executeJavaScript(code, true)` 和 `WebFrameMain.executeJavaScript` 的 `userGesture` 传给页面，脚本同步运行期间有瞬时激活（`Document::with_activation`）；这个激活留满 Blink 的 5 秒（第二轮探针 `p32h/act`：`setTimeout` 0、100ms 和 `await` 之后的 `click()` 在 `executeJavaScript(…, true)` 里都开文件选择器，同样的代码用 `false` 不开；`executeJavaScriptInIsolatedWorld` 的第三个参数同样是这个标志；`1` 当真，不抛），所以不再还原；
  空的单行输入（没有文字也没有占位符）现在有一个没有字形的 `Glyphs` 项（`controls::empty_glyphs`：字体、字号、颜色、基线），回显因此第一次按键就显示；
  `PLACEHOLDER`/`BULLET` 只在 verve-layout 里有一份（壳导入）；`textarea[wrap=off i]`；file 输入的作者 `text-indent` 加在按钮和文字的起点上（观察：30px 把按钮推到离盒左 38 处，不是 8）。
- **文字垂直居中**（观察：`p32g/pick`，60px 高的 input 文字在内容框里下移 22.5，select 21.5；`p32h/btn`：60px 高的 `<input type=submit>`、`<input type=button>` 和 `<button>` 的大写字母占 60 里的第 25–34 行，正中。**日期框没有探过**，按 input 推断）：`BoxProps.centre`（`controls::centred_line`：单行 input、下拉 select、推按钮、日期框），`layout::read` 把多出的一半
  加到 `laid.padding` 的顶上，所以绘制、光标、选区、命中都跟着；基线也带上这一半（`layout::lowering`，行里的盒子对齐文字基线：Chromium 的图里下拉框在 73、旁边的输入框在 72，基线不算这一半时是 74）；真正的 `<button>`（里面是普通盒子的）**没做**，textarea 和列表框本来就从顶上排。
- **`webContents.undo()`、Undo 角色、`document.execCommand('undo'/'redo')` 到焦点字段**（`field_undo::undo_in`，`exec_command` 在有可编辑焦点字段时走它）；**脚本设 `value` 清掉该字段的历史**，设成同样的文字也清；
  **`<fieldset disabled>`**（`Dom::is_disabled`：自己的 `disabled` 或在 disabled 的 fieldset 里、不在它的第一个 `legend` 里；焦点、点击、键、range、列表框、弹层、`:disabled`、绘制的 `look.disabled` 都问它）；
  **`indeterminate`** 是节点的状态（`Node.indeterminate`）并画成强调色加一横；复选框的点击在 `click` 事件之前清掉它，被 `preventDefault` 的点击还回去，单选框不动（观察：`p32h/ind`）；**组字下划线用文字色，光标用 `caret-color`**（`ControlLook.caret`，契约在“Give ControlLook a caret colour apart from the text colour”那个 `docs(electron)` 提交）；
  **下拉 select 在 20px 下是 26 高**（行取“半数向下取整”：22，不是 23；列表框的行仍是 23）。
- **文字上的 I-beam**（观察：`p32g/cur`，`cursor-changed`：普通文字的字上是 `text`，行尾之后、`user-select: none`、按钮上是箭头）：每段 `Glyphs` 在 `Plan.texts` 里加一个框（一行高、到最后一个字形之后；text-shadow 的那一份不算），**事件目标**：`input::hit` 在文字框没被盖住且其元素收指针时，目标是**文字所在的元素**（Chromium 的规则：落在文字上就是落在它的父元素上；行内的 `<a>`、`<label>`、`<span>` 没有盒子，不这样就永远收不到鼠标事件、`a:hover` 不匹配、`update-target-url` 为空），否则是最上面的盒子；永远不是 Text 节点。文字框还用来选光标，
  而且只在它之后没有别的 hitbox 盖住时才算。光标取文字所在元素的样式：`cursor` 不是 `auto` 就照它（`button { cursor: pointer }` 在按钮的字上是手，`body { cursor: default }` 下是箭头），`auto` 时在可选的文字上是 I-beam
  （`cursor::selectable`：不在 button/select/option/summary/input 里，且元素自己计算出的 `user-select`（没有则 `-webkit-user-select`）不是 `none`，所以里层的 `user-select: text` 胜过外层的 `none`，和排版的规则一致）；每个文字节点的结果按快照缓存；光标变了（同一元素内从字上移到行尾之后）也重新报 `cursor-changed`；`pointer-events: none` 的元素的字不算，点击穿过去；链接文字仍是手。
  这条路径在 `src/hit_tests.rs` 里不开窗口测了（用无头度量器排版的页面和壳自己的 hitbox）；**真实窗口里的光标和事件目标没有看过**。
- **GPUI test-support**：`verve-gpui` 的 dev-dependency（`gpui` 加 `test-support`），一个小文件 `src/support_tests.rs`：`ImeBridge` 的单元测试（用测试平台的窗口，直接调桥的 `EntityInputHandler` 方法，调用顺序是**对输入法行为的推断**；桥作为窗口的输入处理器的注册、平台经它调用都**没测**）：组字状态（更新、提交、清除取消、`unmark`、键已打过的字不再打一遍）。
  `cargo tree --locked -e normal -p verve-gpui --features jit` 里 gpui 的特性仍是 `default,font-kit,wayland,windows-manifest,x11`，没有 `test-support`，`atomic`、`bit-set 0.8` 等只在 dev 边上；
  `Cargo.lock` 因此多了 14 个只给测试用的包（`atomic`、`bit-set 0.8` 等，已随该提交）。**没做**：`KeyRoute` 的顺序（要一个带页面的 `Hub`）、弹层/range/回显的窗口路径（模型在窗口之外的单测里有）。
- **夹具的像素比较**（`verve-gpui/tests/forms.rs`，`#[ignore = "opens real windows"]`，同 P35 的图片夹具）：软件画笔**不画任何文字**，控件的样子也是近似（UA 表的 2px 边框，Chromium 画 1px）。所以阈值是第一次集中运行量出来的值加余量（每个控件一行，注释里有量到的值）：
  整幅图差超过 48（每通道）的像素 8.0% 量得，上限 10%；每个控件在 ±1px 的最佳对齐下的差异份额（量到 2–46%）加 10 个点再进到 5 的倍数，墨量窗口取量到的 75%–130%。含文字的（select、file、textarea、列表框）墨量只有 22–37%，
  文本框和数字框 134–210%，原因都是画笔和 UA 表，不是排版的缺口。这个测试发现了一个真缺口：居中的控件的基线没带上居中的那一半（下拉框低了 1px），已修。`PARTS` 里 submit、file、列表框的框按“向外取整”改了。图和档案写在 `CARGO_TARGET_TMPDIR` 下，不在 C: 的临时目录。另有一个不开窗口的测试检查期望图是 480 × 270 且每个控件的框里都有墨。

**没做（留给下一位；阶段 2 的收尾）**

- **弹层要在可见窗口里看**：日期/颜色/时间弹层的外观和位置、选值时 Chromium 到底发什么（颜色在拖动时发 `input`、关闭时发 `change`？）、日期框的分段编辑（Verve 点哪里都开弹层，Chromium 只有右边的图标开）；
  弹层里 Enter 之后 Chromium 的 `click`；这一轮的 I-beam（按文字的行盒算，不是 Chromium 的行盒）和垂直居中在真实窗口里是否一致。
- `direction: rtl` 的 file 输入（按钮应在右边）；真正的 `<button>` 里的内容垂直居中（要把内容当一个盒子居中，不是生成文字）；选项卡/`<option>` 的悬停；`showPicker()` 仍是空操作；派发的 `click` 事件不跑激活行为。
- `KeyRoute` 的顺序测试、弹层/range/回显经窗口的路径（`src/support_tests.rs` 只有输入法）；`accept_filters` 的 MIME 表、`FileList` 是数组、`type` 改回 file 后文件还在、`cloneNode` 不复制文件、大文件读成空；
  `Dom::files` 仍在 `Dom` 里；列表框的拖到框外自动滚动、Ctrl 拖动、滚动条绘制；`:indeterminate` 选择器仍不匹配（`Pseudo::Never`）。
- 日历和时间列表忽略 `min`、`max`、`step`；`type=color` 的 `readonly` 在 HTML 里不管它、Chromium 照开，这里 `has_picker` 拒绝；Windows 上 Electron 的颜色选择器很可能是系统的颜色对话框而不是弹层（没看过）；渲染器侧的 `webFrame.executeJavaScript` 的 `userGesture` 没接；
  脚本把 `value` 设成同样的文字会清掉撤销历史（Chromium 的 `SetValue` 对没变的值不动编辑器，是读源码的推断，没探过）；P36 的缺口：下拉框的 `<option>` 读到的是 select 内容原点（居中后更偏），Chromium 里它没有盒子。
- 给别的包：P36（几何：`laid.padding` 现在可能比 UA 的多出居中的那一半，`clientHeight` 一类若从它推要小心；`Laid.padding` 只给内容原点用）；P41（CSS 级联：`centre` 在 `BoxProps` 里按 `controls::centred_line` 读，不读样式里的 `align-content`）。

**手测清单（第二部分 c，加在前面的后面；带 * 的只能在可见窗口里看）**：\*点颜色框开色块格，点一格选定（页面听到 `input`、`change`），在十六进制行打六位再 Enter；\*点日期框开月历，上/下月按钮、点一天、方向键和 PageUp/PageDown、Esc、点外面关闭；
\*时间框的列表和滚轮；\*`datetime-local` 选日期后时间部分不变；\*弹层打开时缩放窗口或切到别的窗口会关；高输入框、下拉框、按钮里的文字居中；`<fieldset disabled>` 里的输入框打不进字、点不了；
选中的文字上是 I-beam、行尾之后和按钮上是箭头、手形的链接文字上仍是手；`checkbox.indeterminate = true` 画一横，点一下变回普通；`webContents.undo()` 或编辑菜单的撤销能撤销输入框里刚打的字；
\*`window.open` 之外：`executeJavaScript('input.click()', true)` 打开文件对话框。

**要在可见窗口里跑的探针（给协调者）**：`E:\verve-test\p32g\pick\main.js` 稍改即可：把 `show: false` 改成 `true`，手点日期框、颜色框、时间框的弹层，记下 `log` 里选定时的事件序列（`input`/`change`/`click`）；
再在 `cur` 里把窗口显示出来，鼠标放在文字上看光标。
