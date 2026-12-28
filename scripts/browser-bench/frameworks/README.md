# 前端框架与同步布局复测

这组离线用例补充 [GitHub 首页复测](../README.md)。它分别测量 React 初次渲染、React 接管已有 DOM、Vue、手写 JavaScript 和 TypeScript 编译产物的挂载、点击、列表更新、样式变更和同步几何读取。

## 复现

从仓库根目录运行。准备两份使用相同编译选项的 Release 产物，各自的 `release` 目录包含 `verve-browser` 和 `verve-console`。下面使用 PowerShell，按本机目录调整参数。

```powershell
node scripts/browser-bench/frameworks/prepare.cjs ./node_modules/vue/dist/vue.global.prod.js ./node_modules/typescript/lib/typescript.js
python -B scripts/browser-bench/frameworks/compare.py test-01 --before target/before/release --after target/after/release --rounds 6 --settle-ms 1800
```

- 生成器从仓库的 `verve-dom` 测试资源读取 React 18.3.1、ReactDOM 18.3.1 和 Scheduler 0.23.2 生产版。另传入本地 Vue 3.5.13 生产版和 TypeScript 5.9.3 编译器，生成器会先校验文件摘要。没有自动下载或安装步骤。
- TypeScript 使用 `transpileModule` 生成 ES2020。生成器检查原生 JS 和转译结果经同一生成器规范化后相同。计时覆盖浏览器执行的 JavaScript，编译和类型检查均不计入。
- 页面、编译产物和哈希清单放在 `target/browser-bench/frameworks/pages/`。页面内嵌脚本，测量时仅通过本机回环地址提供页面，响应使用 `no-store`。
- 每次换用新标签。结果保存在 `target/browser-bench/frameworks/runs/<标签>/`。可加 `--case react`、`--case hydrate`、`--case vue`、`--case js` 或 `--case ts` 单独复核一项。若慢机未完成 24 帧，可统一提高两版的观察时长。

要保留旧的四页样本，可用第三个位置参数生成到独立目录，在对比时通过 `--pages` 选择同一目录。旧清单仍可用于原有四项。

```powershell
$pages = "target/browser-bench/frameworks/hydrate-01"
node scripts/browser-bench/frameworks/prepare.cjs ./node_modules/vue/dist/vue.global.prod.js ./node_modules/typescript/lib/typescript.js $pages
python -B scripts/browser-bench/frameworks/compare.py hydrate-01 --pages $pages --case hydrate --before target/before/release --after target/after/release --rounds 6 --settle-ms 1800
```

## 阅读结果

每次访问挂载 192 行。每个动画帧分发一次冒泡点击，替换 12 个行对象，更新类名、内联宽度和文本，提交后读取两处宽度与列表高度。24 帧后检查所有行的节点身份、属性、内容和宽度。驱动还验证点击目标、次数和确定性校验和。

`react` 使用 `createRoot` 同步首次渲染。`hydrate` 由生成器根据相同的行数据预先写入静态 HTML，再由 React 的 `hydrateRoot` 接管。两者都使用 `memo` 和 `flushSync` 执行后续更新。Vue 使用 `createApp`、`shallowRef` 和 `nextTick`。JS 和 TS 直接更新已经确定的变动行。仅在同一案例内比较引擎版本，框架间的协调工作量不同。

`hydrate` 的 `mount_ms` 从调用挂载驱动开始，到首次提交触发 `useLayoutEffect` 并恢复等待的任务为止，包含 React 调度等待和接管耗时。静态 HTML 的生成、解析及接管前后的身份核对都在此区间之外。驱动抽查列表和首、中、末行的行元素、按钮、文本容器及文本节点是否沿用原对象。任何 `onRecoverableError` 回调或身份变化都会使本次测量失败。其他四个场景的挂载阶段保持原有同步调用。

按轮交替 AB、BA，每个进程访问页面两次。分别查看 `summary.json` 中以 `-1` 结尾的首访和 `-2` 结尾的同进程复访。比较两版中位数时也查看每组相减后的中位数和耗时降低的组数。负的配对差值表示新版本耗时减少。

`page_active_ms` 累加挂载、初始布局、事件分发、数据更新、提交和同步布局读取。它排除帧间等待、包初始化和末尾校验。引擎统计和页面计时区间重叠，两者不可相加。
