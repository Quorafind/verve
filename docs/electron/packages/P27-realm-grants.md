# P27 新 realm 的能力必须明说：verve-dom 的 worker 授权、编号世界的模块规则、`executeJavaScript` 的解析基准

**依赖**：P26（worker 隔离）、P21（世界与 preload）、P20（页面加载与模块）
**规模**：S–M  **修改**：`crates/verve-dom/src/options.rs` 与构造 `Options` 的地方、`src/embed.rs`/`src/lib.rs`/`src/esm.rs`（内核：世界级的模块规则，
接口改动先进 P03 文档）、`crates/verve-electron/src/preload.rs`、`renderer_guest.rs`、`page_script.rs`（`executeJavaScript`）、测试

## 起因

P26 的「状态」留下三处缺口（`P26-worker-confinement.md` 状态第 39、42–44 行）。它们是同一类问题——**能力随 realm 走，而 realm 是新的**——的剩余部分：

1. **verve-dom 靠内核的默认值。** `Runtime::set_workers_node` 默认 `true`（`src/lib.rs` 的 `workers_node`），渲染器每次都显式声明
   （`renderer_guest.rs` 的 `set_workers_node(preload::workers_have_node(prefs))`），但 `verve-dom` 单独构造的页面（测试、
   `verve-dom` 当浏览器用、以后任何新的嵌入者）不声明，于是它们的 worker 有 Node。内核默认值服务 `verve run`（Node 语义），不翻；
   要改的是：**嵌入者不能不说**。
2. **编号世界的 `import('node:fs')`。** `executeJavaScriptInIsolatedWorld` 等的编号世界没有 Node 全局（与 Electron 同），但 Web 模块
   解析规则是 realm 级的：在有 Node 的页面里，编号世界的 `import('node:fs')` 仍然成功；Electron 39.8.10 失败。
3. **`executeJavaScript` 的解析基准。** 它跑的脚本没有自己的地址，里面相对的 `import()` 在 Verve 里按进程工作目录解析，
   Electron 39.8.10 按文档的 URL 解析（P26 第三轮观察）。没有 Node 的远程页面仍拿不到本地文件（本地模块的闸门照常），所以这不是逃逸，
   但同一个应用在两者上加载的是不同的文件。

## 目标与契约

- **verve-dom 的 worker 授权是必填的。** `verve_dom::Options` 得到一个说明页面的 worker 有没有 Node 的字段，**没有默认的"开"**：
  - `Options::default()` 给"没有 Node"；需要 Node 的调用者（只有渲染器与明确要它的测试）显式写出来。
  - `Document`/页面构造时总是调用 `Runtime::set_workers_node`，不再依赖内核的默认值。
  - 字段的名字与形状由实现者定，写进 P03/P20 的契约；若 `Grant` 已经有合适的类型，用它。
- **世界的模块规则随世界。** 编号世界与 preload 以外的世界里，`import()`/静态 `import` 只按 Web 规则解析：`node:*` 内置模块与
  `file:` 模块按世界自己的授权，不按页面主世界的。主世界与 preload 世界不变。需要内核在 `create_world`（`src/world.rs`）上带一份
  模块规则；接口先进 P03 文档（`docs(electron)` 单独提交）。
- **`executeJavaScript` 的脚本以文档的 URL 为基准**解析相对的 `import()`（经典脚本的"active script"没有自己的地址时用文档的地址，
  HTML 的规则）；`executeJavaScriptInIsolatedWorld` 同。
- 每一条的具体行为（错误的类型与信息、`import()` 被拒时是 `TypeError` 还是别的）**先在 Electron 39.8.10 上观察**，冻结在测试里。
  参考：P26 的探针在 `E:\verve-test\p26\`（仓库之外）。

## 步骤

1. **列出依赖默认值的地方**：`grep` 所有构造 `verve_dom::Options`、`Document::new`、`Page::new` 的地方（verve-dom 的测试、
   verve-layout、verve-gpui、verve-electron），以及内核里依赖 `workers_node = true` 的 worker 测试。记进「状态」：哪些需要 Node。
2. **观察 Electron 39.8.10**：
   - 编号世界（`executeJavaScriptInIsolatedWorld(999, …)`，`contextIsolation` 开与关，`nodeIntegration` 开与关）里的
     `import('node:fs')`、`import('./rel.mjs')`、`import('file:///…')`；
   - 主世界的 `executeJavaScript('import("./rel.mjs")')` 在 `file:` 页面与 `http://127.0.0.1` 页面上解析到哪里。
   探针写在 `E:\verve-test\p27\`，**由协调者运行**（实现者不运行 Electron）；实现者写探针与期望的表格。
3. **实现**：先 `docs(electron)` 改 P03/P20/P21 的契约，再内核，再 verve-dom，再渲染器；每步单独提交，每个提交都能编译。
4. **测试**：每条缺口一个无头测试，按第 2 步的答案；加对照：主世界与 preload 世界不受影响，有 Node 且 `nodeIntegrationInWorker`
   的页面的 worker 仍有 Node。

## 验收

- `verve-dom` 单独构造的页面的 worker 没有 Node，除非构造者写明。
- 编号世界里 `import('node:fs')` 与 Electron 39.8.10 一样失败；主世界、preload 世界不变。
- `executeJavaScript` 里相对的 `import()` 按文档的 URL 解析，与 Electron 一致。
- 现有的 worker、world、preload 测试与 Obsidian（P41）的里程碑不退步。

## 不做

iframe 的 realm（没有 iframe 的独立 realm 之前不适用）；`window.open` 子窗口的能力（P13 已按 `webPreferences` 处理）；把内核的
`set_workers_node` 默认值翻成"关"（`verve run` 的 Node 语义需要它）。

## 状态

### 第 1 步：依赖默认值的地方

**缺口 1（verve-dom 不说 worker 授权）。** `verve_dom::install(runtime, Options)` 不碰 `workers_node`，内核默认 `true`（`src/lib.rs` 的 `workers_node: Cell::new(true)`）。
`Options::default()` 的调用点：verve-dom 自己的 `bin/verve-dom.rs`、`world.rs`（`create_world`，只给编号世界装类，不起 worker）、`animation.rs` 与全部 `crates/verve-dom/tests/*`（约 50 个文件）、
verve-layout 的测试与 `svg.rs`、verve-gpui 的 `bench.rs`/`hit_tests.rs`/`inspector/*`/测试、verve-electron 的 `hub/renderers.rs`、`page_layout.rs`、`headless/*`、`launcher/*` 的测试与 `tests/jit.rs`。
这些里**没有一处**在 `verve-dom` 的页面上 `new Worker`（`grep "new Worker"` 只命中 `crates/verve-dom/src/load.rs` 的实现、`verve-electron/tests/page_worker.rs`、`worker_confinement.rs`，后两者经渲染器起页面）。
- 唯一显式声明的嵌入者：`verve-electron/src/renderer_guest.rs`（`set_workers_node(preload::workers_have_node(prefs))`）。它起的页面全经 `Runtime`+`install`，所以渲染器不受改动影响。
- 需要 Node 的：只有渲染器按 `workers_have_node(prefs)` 写出的，以及 `tests/worker_confinement.rs`（内核，直接 `Runtime`，不经 verve-dom，不受影响）。verve-dom 单独构造的页面里没有需要 worker 有 Node 的调用者。
- 结论：`Options` 加字段并让 `install` 总是写 `set_workers_node`，`Default` 为"没有 Node"；渲染器显式写 `workers_have_node(prefs)`；其余调用点吃 `Default`，行为不变（它们不起 worker）。

**缺口 2（编号世界的模块规则）。** `esm.web_only` 是 `Runtime` 级（`src/esm.rs`，`Runtime::set_web_modules`），`make_world`（`src/world.rs`）不带它；渲染器 `runtime_for` 只在
`!page_has_node(prefs)` 时置位；`preload::world_numbered` 建编号世界后只摘 `NODE_GLOBALS`。依赖这个行为的：`worker_confinement.rs::a_numbered_world_has_no_node`
（其注释注明 Electron 的 `import('node:fs')` 在那里失败，Verve 靠页面的 web-only 开关）与 `preload.rs` 的世界测试。有 Node 页面的编号世界今天仍能 `import('node:fs')`。

**缺口 3（`executeJavaScript` 的解析基准）。** `page_script.rs` 跑的脚本没有地址，`import()` 的相对说明符落到内核按进程工作目录解析的路径；依赖者：`executeJavaScript`、
`executeJavaScriptInIsolatedWorld`、`webFrame.executeJavaScript*` 的所有调用；`crates/verve-electron/tests` 里没有现成的测试用相对 `import()`（`grep` 无命中），所以没有测试靠今天的工作目录基准。

### 第 2 步：Electron 39.8.10 的答案（探针 `E:\verve-test\p27\app`，结果 `electron.json`，与 Verve 基线的对照 `diff-summary.txt`）

范围比三条缺口宽。Electron 的答案（`file:` 与 `http` 页面一致）：

- **世界 999 是 Electron 的隔离世界。** `contextIsolation` 开时它就是 preload 跑的世界：有 Node 的话（`nodeIntegration` 或 preload）有 `process`/`Buffer`（`nodeIntegration` 时还有 `require`），
  里面**每个** `import()` 都是 `TypeError: A dynamic import callback was not specified.`。`contextIsolation` 关时 999 与 1000 一样是普通编号世界。
- **普通编号世界（1000，以及 `contextIsolation` 关或无 Node 时的 999）**：没有 Node 全局；`node:fs` 是 `TypeError: Failed to fetch dynamically imported module: node:fs`，裸 `fs`/`lodash` 是
  `TypeError: Failed to resolve module specifier 'fs'`；`file:`、`http:`、`data:` 模块能加载。
- **主世界**（含 `nodeIntegration: true, contextIsolation: false`）：`import('node:fs')` 同样失败（`require` 能用）。Verve 保留成功：页面本来就有 `require('fs')`，让它失败没有收益（已知差异）。
- **相对的 `import()`**（`executeJavaScript`、世界 0/999/1000、页面的内联 `<script>`）一律按 `document.baseURI`（含 `<base href>`）解析。
- **preload 自己的 `import('node:fs')`/`import('fs')` 成功**（三种 preload 组合都是）。

Verve 基线的错：编号世界 999 在 `ni=true,ci=false` 时就是主世界（有 Node 全局，`import('node:fs')` 成功——**安全问题**）；1000 在有 Node 的页面里 `import('node:fs')` 成功；相对 `import()` 按进程工作目录；
内联脚本不认 `<base>`，`http` 页面里内联 `import('./rel.mjs')` 失败；preload 不能 `import` Node 内置模块；错误是 `Error: Cannot find module`/本地化的 OS 错误而非 Chromium 的 `TypeError`。

决定与顺序：A 安全（编号世界永远 Web 规则；999 只在隔离世界存在时才是它）→ B 解析基准（`document.baseURI`）→ C `Options` 的 worker 授权 → E Web 规则下的失败一律 Chromium 的 `TypeError`，不带系统文本 → D 隔离世界/preload 的 `import()`（能做多少见下）。

### 已知差异（不做）

- 主世界有 Node 时 `import('node:fs')` 成功（Electron 失败），见上。
- 宿主地址（`http:` 等）上的 `import()` 只认已预取的模块（P03 §4c-3 的契约：`set_module_source` 是同步的）。非字面量的 `import(variable)` 不能预取，在 `http:` 页面里加载不到绝对的 `http:` 模块
  （Electron 能）。要异步的模块加载需要内核的任务执行器能挂起，另立一包。

### 实现（第 3、4 步）

- 内核（P03 §4c-3 已登记）：`verve::ModuleRules { Page, Web, Node }` 与 `Runtime::set_world_modules`/`verve::set_world_modules(context, ..)`，规则按引用者所在的世界取；`Runtime::set_import_base` 给没有地址的脚本
  与文档地址上的内联脚本一个解析基准；Web 规则下加载失败一律 `TypeError: Failed to fetch dynamically imported module: <url>`，不带系统错误文本。
  测试：`tests/world_modules.rs`。
- verve-dom：`Options::workers_node`（默认 `false`），`install` 总是调用 `set_workers_node`；`install` 给内核一个基准钩子，答 `document.baseURI`（含 `<base href>`）。
  测试：`crates/verve-dom/tests/realm_grants.rs`。
- 渲染器：`Options::workers_node = workers_have_node(prefs)`；编号世界一律 `ModuleRules::Web`；999 只在页面有 preload 世界（隔离且有 preload）时是它，否则是普通编号世界（原先是页面自己的世界，带 Node 全局——
  **安全问题**）；有 Node 的 preload 世界是 `ModuleRules::Node`（preload 自己的 `import('node:fs')` 成功，从外面在这个世界里跑的脚本的 `import()` 是 `TypeError: A dynamic import callback was not specified.`）。
  测试：`crates/verve-electron/tests/realm_modules.rs`；`worker_confinement.rs::a_numbered_world_has_no_node` 现在也断言 `import('node:fs')` 失败（原来只断言全局，注明是已知缺口）。

### 仍与 Electron 不同

- 主世界有 Node 时 `import('node:fs')` 成功（见上，不改）；主世界有 Node 时找不到的相对模块仍是 Node 的 `Error: Cannot find module`。
- `http:` 页面里的相对 `import()` 与绝对的 `http:` 模块：只认页面已预取的图（契约），内联 `<script>`/`executeJavaScript` 的 `import()` 现在按 `document.baseURI` 解析到正确的地址，然后因没有预取而是
  `TypeError: Failed to fetch dynamically imported module: <url>`（Electron 成功）。要补需要内核的异步模块加载（执行器现在不挂起任务），另立一包。
- `contextIsolation` 开且有 `nodeIntegration`、没有 preload 时，Electron 的 999 是有 Node 的隔离世界；Verve 的 999 是没有 Node 的普通编号世界（少于 Electron，不是逃逸）。
- 有 preload、`contextIsolation` 关时，preload 跑在页面的世界里，它的 `import('node:fs')` 仍按页面的规则（页面没有 Node 时失败，Electron 成功）：世界级的规则分不开同一个世界里的 preload 与页面。
  另：这时 preload 里 `process`/`Buffer`/`global` 的有无与 Electron 也不同（Verve 没有，Electron 有）。

### 第二轮（安全评审）

评审在 c4fa8c816 找到两条从页面到 Node 的升级（`contextIsolation` 开、`sandbox: false`、有 preload）：页面可以取到 preload 世界已加载的模块实例（模块图按地址共享），页面的 `on*` 处理函数在 preload 的帧下被调用时按
preload 的 `Node` 规则 `import()`（boa 沿栈找引用者）。Electron 39.8.10 两者都拒绝。修订，按顺序：

1. **撤回 preload 世界的 `Node` 授权**（`fix(verve-electron)`）。preload 世界回到页面 realm 给它的规则（没有 Node 的页面里是 Web 规则）。**D 第 4 项（preload 自己的 `import('node:fs')` 成功）退回已知差异**；
   preload 世界里从外面跑的脚本的 `import()` 也不再是 `A dynamic import callback was not specified.`，而是 Web 规则的答案。内核的 `ModuleRules::Node` 保留（内核测试用），渲染器不再用。
2. **模块图按世界**（`fix(kernel)`）。攻击：preload `import('./lib/store.mjs')`，页面 `import` 同一地址拿到 preload realm 的实例，`exported.constructor('return process')()` 得到 preload 的 `process`。测试：
   `tests/world_modules.rs::a_web_world_does_not_get_the_node_worlds_instance_of_a_module`（两种先后）、`every_world_has_its_own_instance_of_a_module`。
3. **按运行 `import()` 的 realm 判**（`fix(kernel)`）。攻击：页面的 `onclick="import('node:child_process')…"` 经 `contextBridge` 回调或 `click()` 在 preload 的帧下被调用。测试：
   `tests/world_modules.rs::a_function_of_a_web_world_imports_as_the_web_beneath_a_node_worlds_frames`、`realm_modules.rs::a_handler_called_beneath_the_preload_and_what_it_inserts_are_the_pages`。
   同批：`start`/`require`/`import.meta.resolve` 按世界规则；Node 钩子不看 Web 的 import；Web 规则下未知扩展名与缺失的 `blob:` 是 Chromium 的 `TypeError`，没有本机路径。
4. **文档的脚本与处理函数在主世界**（`fix(verve-dom)`）：别的世界的代码插入的 `<script>`、`on*` 属性、`type=module` 脚本都在主世界编译运行；基准钩子在 verve-dom 的状态被借用时不再退回进程工作目录（解析不出任何东西）。
   测试：`crates/verve-dom/tests/realm_grants.rs::what_an_isolated_world_inserts_runs_in_the_main_world`。（第二轮这里写过“处理函数没有另给脚本记录，结果相同”，不对：见第三轮。）

另：`nodeIntegration` 页面在宿主地址（`app://`）上，没有路径的脚本的 `import('fs')` 现在按文档的基准落到"Failed to resolve module specifier"（评审 SHOULD 4，Electron 一致）；Obsidian 是这种页面，P41 的里程碑要核对。
`{ nodeIntegration: true, sandbox: true, contextIsolation: false }` 与 `nodeIntegrationInWorker` 的组合不在 `electron.json`，是由其他组合推出的。

### 第三轮（第二次安全评审）

1. **页面的 import map 只属于主世界**（`fix(kernel)`）。攻击：页面把 `./lib.mjs` 映射到 `data:` 模块，preload 懒加载同一地址，该模块在 preload 的 realm 里跑，用它的 `process.getBuiltinModule('child_process')`。
   Electron：preload 的 `import()` 走 Node 的加载器，不读页面的 import map。现在 `web_resolve` 只在主世界应用 map（verve-dom 并入的重定向同在 map 里）。
   测试：`tests/world_modules.rs::the_documents_import_map_applies_to_the_main_world_only`、`realm_modules.rs::the_pages_import_map_does_not_redirect_the_preloads_import`。
2. **`process.getBuiltinModule`**：它只是 `process` 对象上的方法（`src/process.rs`），没有别的入口。没有 Node 的 realm（没有 Node 的页面的主世界、每个编号世界、没有 Node 的 worker）的全局上没有 `process`
   （渲染器摘掉 `NODE_GLOBALS`，内核对 worker 同），所以拿不到它；有 `process` 的 realm（preload 的世界、有 Node 的页面）里它是 Node 的 API，保留。preload 若把 `process` 经 `contextBridge` 交出去，那是应用自己的决定。
3. **世界 999 从外面**（`fix(verve-dom, verve-electron)`）：`ModuleRules::Sealed`（Web 规则，加上对没有自己文件、别的 realm 或文档自己地址的脚本的拒绝）给有 Node 全局的 preload 世界；
   `executeJavaScriptInIsolatedWorld(999, …)` 里的 `import()` 回到 `TypeError: A dynamic import callback was not specified.`（第一轮有，第二轮丢了）。preload 自己的 `import()` 仍是 Web 规则（已知差异）。
   测试：`tests/world_modules.rs::a_sealed_world_refuses_a_script_with_no_file`、`realm_modules.rs::a_preloads_own_import_is_the_webs_and_a_script_run_in_its_world_is_refused`。
4. **处理函数有自己的脚本记录**：处理函数用文档地址的脚本 `new Function('event', body)` 编译，它的 `[[ScriptOrModule]]` 是这个脚本，不是调用或插入它的脚本；
   这避开了跨世界的情形（处理函数拿别的世界的脚本当引用者）；并让同世界里被 `lib/app.js` 调用的处理函数也按文档的基准解析。boa 在 `load_dyn_import` 里对同一引用者、同一说明符两个不同模块的 `debug_assert` 仍可被页面改 `<base>` 或地址触发，所以第四轮在 boa 里去掉了它（`boa/SU.md`）。
   测试：`crates/verve-dom/tests/realm_grants.rs::a_handler_imports_against_the_document_base`；`realm_modules.rs` 的处理函数页里 `y` 在 preload 同一模块 `store.mjs` 之后由 `api.call` 调用（调试构建下会触发旧的断言）。
5. **没有工作目录的回退**：不能当基准的文档（`about:blank`、`data:`、`blob:`）里相对的 `import()` 以 `about:blank` 为基准，所以 Chromium 的 `TypeError: Failed to resolve module specifier './x.mjs'`，错误里没有进程的路径。
   测试：`crates/verve-dom/tests/realm_grants.rs::a_document_that_is_no_base_resolves_no_relative_import`、`realm_modules.rs::a_data_page_resolves_no_relative_import_against_the_working_directory`。
6. **`electron-attack.json` 的每个字段**由 `realm_modules.rs::a_handler_called_beneath_the_preload_and_what_it_inserts_are_the_pages` 断言：`title`、`inserted`、`store`=`undefined,true,undefined`、`preload`=`object`、`world1000`=`undefined,true`。

### 第四轮

- **文档自己的脚本在地址变化后仍按基准**：`import_base` 对文档**有过的**每个地址（`state.history`，每次加载重置）都回答，不只当前的。`pushState`/`replaceState`/片段导航之后，
  处理函数（以及内联脚本，这个行为早于 P27）的相对 `import()` 仍按 `<base>` 与文档当前的地址解析（Chromium：处理函数的 `[[ScriptOrModule]]` 为空）。
  测试：`crates/verve-dom/tests/realm_grants.rs::a_handler_imports_against_the_document_base_after_the_address_changes`（地址变化前后各点一次，再 `pushState` 后一次）；
  `a_handler_imports_against_the_document_base` 现在从另一个文件夹里的模块调用处理函数（第二轮的沿栈找法会解析到那个文件夹）；`realm_modules.rs` 里 preload 现在字面地 `import('./store.mjs')`，
  与页面处理函数 `y` 的说明符相同（第二轮的引用者会撞上 boa 的断言）。
- **boa 的 `debug_assert`**：`FinishLoadingImportedModule` 对引用者的 `[[LoadedModules]]` 保留第一次的模块，不再断言之后同一对（引用者、说明符）的结果相同（`boa/core/engine/src/vm/opcode/call/mod.rs` 三处，理由写在 `boa/SU.md`）：
  页面改 `<base>` 或地址，处理函数就该得到另一个模块。发布构建原本就是这样。
- **已知，不修**：
  - `vm` 上下文的 realm 不是世界，`current_world` 把它当主世界：preload 用 `vm.runInContext(…, { importModuleDynamically: USE_MAIN_CONTEXT_DEFAULT_LOADER })` 时，页面的 import map 会作用于它，
    模块以世界 0 的键缓存（早于 P27；需要应用的 preload 这样用 `vm`）。要修：`vm` realm 记下创建它的世界，或 map 只在 `context.realm()` 是主世界的 realm 时应用。
  - 还没有与 Electron 比对的答案：`y`（处理函数导入同目录模块）的 `ok:function`；`data:` 页面里的 `Failed to resolve module specifier './x.mjs'`（Chromium 对非层级基址可能带原因）；
    页面的 import map 是否作用于编号世界（Verve：不作用）；**沙箱** preload 的世界 999（Verve：`Page`，Web 规则，不是 `Sealed`）。

