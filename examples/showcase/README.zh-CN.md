# Verve 常见使用场景自测包指南

[English](README.md)

本套件提供开箱即用的双产品自测场景，方便快速体验 **Verve Electron**（单文件 Electron 39 替代运行时）与 **Verve CLI**（轻量级 Node.js / Deno 替代运行时）。

所有场景均**零外部 npm 依赖**，下载后几秒内即可跑通。

---

## 一、Electron 替代常见场景（`electron-asar/`）

直接使用 Verve 的 `electron` 可执行文件运行任意 `.asar`，或直接将 `.asar` 拖放到 `electron.exe`（或其欢迎窗口）上即可启动：

```sh
./electron electron-asar/01-quick-start.asar
./electron electron-asar/02-spa-dashboard.asar
./electron electron-asar/03-list2000-scroll.asar
./electron electron-asar/04-cjk-markdown-files.asar
```

| 场景包 | 验证内容 |
|---|---|
| `01-quick-start.asar` | `BrowserWindow`、`contextIsolation` + `preload` + `contextBridge`、版本信息展示，以及 500 次 `ipcRenderer.invoke` 延迟实时测速 |
| `02-spa-dashboard.asar` | 现代 SPA 工作台：CSS 自定义属性深浅主题切换、实时搜索过滤、批量新增 100 条 DOM 增量更新与耗时统计 |
| `03-list2000-scroll.asar` | 2,000 行大列表布局与 60 fps 平滑滚轮滚动，带实时 FPS 与 `scrollHeight` 监测 |
| `04-cjk-markdown-files.asar` | 中/日/韩/Emoji 混排、内联 SVG 图标、Markdown 实时预览、原生文件保存/打开对话框及后台非阻塞 `fs.promises` 读写 |
| `replace-installed-app/` | 零风险 PowerShell 助手脚本：在独立沙盒**副本**中替换任意已安装 Electron 应用（如 Obsidian）的可执行文件，绝不触碰原安装目录与个人数据 |

### 一键自动回归与耗时对比

```sh
node electron-asar/run-all.mjs ./path/to/electron.exe
```

将参数换成本机官方 Electron 的 `electron.exe`，即可同口径对比两端启动耗时。

---

## 二、Node.js 替代常见场景（`node-scenarios/`）

使用 `verve` 一键运行全套场景，或单独运行任意场景：

```sh
# 一键运行全部 Node.js 替代自测场景
verve run -A node-scenarios/run-all.mjs ./path/to/verve

# 或逐个运行：
verve run --allow-net node-scenarios/01-http-api-server/server.mjs
verve run --allow-read=node-scenarios/02-typescript-esm-cjs node-scenarios/02-typescript-esm-cjs/main.ts
verve run --allow-read --allow-write node-scenarios/03-stream-crypto-zlib/pipeline.mjs
verve run node-scenarios/04-sandbox-permissions/sandbox-demo.mjs
verve run --allow-read=node-scenarios/04-sandbox-permissions node-scenarios/04-sandbox-permissions/sandbox-demo.mjs --expect-granted

# 一键与本机 Node.js 对比冷启动、原生计算与内存占用
verve run -A node-scenarios/05-bench-vs-node/compare.mjs --verve ./path/to/verve --node node
```

| 场景 | 验证内容 |
|---|---|
| `01-http-api-server` | 原生 `node:http` REST API 服务（`/health`、`/echo`、流式 `/stream`）+ 内置 `fetch` 客户端自测（加 `--serve` 可常驻监听） |
| `02-typescript-esm-cjs` | 零配置原生执行 `.ts`（基于 `oxc` 类型擦除 + `enum`/参数属性转译）+ ESM `.mts` 与 CJS `.cts` 互操作 |
| `03-stream-crypto-zlib` | `node:stream/promises` 管道（`fs` + `zlib` gzip/brotli 压缩解压）+ `node:crypto` SHA-256 与 AES-256-GCM 认证加解密 |
| `04-sandbox-permissions` | 默认零信任权限沙盒（无授权抛 `ERR_ACCESS_DENIED`）与 `--allow-read` 精确授权演示 |
| `05-bench-vs-node` | 一键同口径对比 `verve` 与本机 `node` 的冷启动时间、JSON/正则/Map、原生 Crypto+Gzip 与 RSS 内存 |

---

## 从源码重新打包自测包

在仓库根目录执行：

```sh
node examples/showcase/build-packs.mjs --out dist-showcase
# 或直接用 Verve 自身打包：
verve run -A examples/showcase/build-packs.mjs --out dist-showcase
```
