# 同机比较 Chrome 与 Verve

先写下希望解释的差距。比较用户看见文字的等待、浏览器完成 load 的时刻、脚本的执行工作量，是三种独立实验。每种都保留首访和同进程复访。

## 公平输入

- 仅使用未登录公开页面，Chrome 以全新临时普通配置启动并保留沙箱。两个引擎各自第一次导航后，在同一进程和配置中创建新页并再次导航，保留 HTTP 缓存。勿用硬刷新、历史后退、默认用户配置或清除用户缓存。
- 同一机器、代理、网络、视口、设备缩放、颜色、网页字体与正常动效。记录引擎版本、headless 与否、GPU 后端和可见性。不要把 Chrome 自带 headless 实现、其他版本 Chromium 和用户桌面会话混用。若环境只允许另一种对照，明确标注。
- 两引擎轮换先后，逐个运行，避开大编译。导航起点归零，load 后保留同样观察窗口。在截图、滚动与交互前先保存指标。标明是否包含进程启动、绘制、合成或实际显示。
- 每次核对响应状态、页面标题、h1、脚本和 CSS 集合、媒体错误、执行异常、控制台报错、画面、画布尺寸与数量。即使文字一致也要查网格、卡片、折行和视口裁切差异。

## 三组采集分别进行

1. **常规计时**　Chrome 在首次导航前启用 CDP Network 和 Performance，保留缓存默认行为。用 Navigation Timing 读取 responseStart、responseEnd、domContentLoadedEventEnd、loadEventEnd。Paint Timing 读 FCP。用 buffered PerformanceObserver 取观察截止前最后的 LCP，记元素、尺寸和是否属于标题。记录脚本、布局与样式累计值的时间原点和单位。不要用每帧几何读取改变计时。
2. **网络和帧**　另开进程用 CDP Tracing 跟踪 devtools.timeline、blink.user_timing、loading、v8.execute 和帧。按导航 ID、frame ID、进程、线程与主文档事件校准时间。以同一渲染器的主线程为主，分开处理后台编译、GPU 和合成。CDP 的秒、轨迹微秒和网页毫秒先转换。对 requestWillBeSent、responseReceived、loadingFinished 或 loadingFailed 按请求配对，保留缓存来源和重定向。不要存原始请求头或 Cookie。
3. **调用栈**　另跑一组 Profiler，重建父链。保留 startTime、timeDeltas 和 samples。先查渲染器 CPU 样本里有多少落在关心阶段，再查 React DOM、站点入口和动画库。分母写清楚，例如「到标题半显为止，包含 React DOM 的样本中，有多少落在 load 之前」。不同采样器的样本绝对数不可相除。

若需要相近的标题判定，在诊断组用 rAF 后的任务观察 h1 真实文本节点。检查文字尺寸、与视口相交的 Range、父链有效透明度，分别标记首次可见、半显及近乎不透明。记录探针自己耗时并用多帧截图复核。读取仍可能强制刷新，且无法保证无遮挡或已物理显示。

## 先比到件，再比工作重叠

- 以文档响应头为起点，对齐两边共同的阻塞样式和早发现脚本。检查实际文件名、编码、长度、最终来源及集合差异。跨域 Resource Timing 可有受限字段，零值不能自动认作命中缓存。CDP `encodedDataLength` 可能包含头部，要单列正文长度的证据。
- 列首个请求、最后请求、最后到件和到件至 load 的时间。最后一个请求可能是动画后才触发，切勿把整页最后资源当阻塞资源。早发现集合用固定相对窗口、同一交集与每轮缺项清单。到件至 load 还会包含其他 I/O、事件和等待。
- 对齐首个 FireAnimationFrame、load 前回调覆盖、长任务、样式和布局。Verve 的 `frames_fired` 与 Chrome 的 rAF 事件计数定义不同。若资源到齐接近而一边早已执行帧回调，优先查调度与阶段重叠。只看最终 load 无法证明瓶颈位于下载。
- Verve 的首段文字、大字半显都是显示列表标记。Chrome 的 [FCP](https://web.dev/articles/fcp) 可来自图像等内容，[LCP](https://web.dev/articles/lcp) 取决于最大候选。load 也有宿主转发差异。跨引擎不要把两组时间直接相除再宣称同一体验快了若干倍。

## 同一份本地工作

共享同一份带哈希的 HTML 和外部依赖，无公网。为 React 初次创建、接管、Vue、原生 JS、TypeScript 产物分别验证节点身份、更新次数、最终宽度和内容。将脚本执行段、同步布局段、跨帧总耗时及导航指标分列。单独验证 Map 与属性枚举校验和。两边若独立跑，比较组中位数，不能虚构成对关系。

[Chrome 渲染架构](https://developer.chrome.com/docs/chromium/renderingng-architecture) 描述可独立合成的路径。[V8 分层编译](https://v8.dev/blog/maglev) 与 [属性表示](https://v8.dev/blog/fast-properties) 可帮助提出假设。只有当前跟踪与受控实验能证明某个站点实际使用了哪条路径。同步读写问题可参照 [布局与强制同步](https://web.dev/articles/avoid-large-complex-layouts-and-layout-thrashing)。