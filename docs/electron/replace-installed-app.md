# 路径 C：把已安装应用的 exe 换成 Verve 的

适用：试用、对比、兼容排查。应用不改，也不重新打包。写给要换 exe 的人；其他两条路径（npm 别名、下载镜像）见
[`packages/P40-npm-dist.md`](packages/P40-npm-dist.md) 的目标一节。

## 步骤（Windows）

1. **备份**整个应用目录（`<App>.exe`、`resources/`、各种 dll 和 pak）。
2. 把 Verve 发行目录里的 `electron.exe` **覆盖**应用的 `<App>.exe`（保留原来的文件名）。
3. 保留 `resources/app.asar` 和 `resources/app.asar.unpacked/`。Chromium 的 `*.dll`、`*.pak`、`icudtl.dat`、
   `snapshot_blob.bin` 等可以留着（Verve 不读），也可以删。
4. 要原来的图标和版本信息：Verve 的 exe 自带 `Electron` 的占位资源，用 `rcedit` 写回应用自己的。npm 上的 `rcedit` 5.0.2
   **没有**可执行命令（它的 `package.json` 没有 `bin`），装好以后用它带的 exe（`npm i rcedit` 装在一个临时文件夹里，不必全局安装）：

   ```sh
   node_modules\rcedit\bin\rcedit-x64.exe "<App>.exe" --set-icon app.ico --set-version-string ProductName "<App>" --set-version-string FileDescription "<App>" --set-file-version 1.2.3 --set-product-version 1.2.3
   ```

   也可以在 Node 里调它的接口：`await require('rcedit')('<App>.exe', { icon: 'app.ico', 'version-string': { ProductName: '<App>' }, 'file-version': '1.2.3' })`。

   （`rcedit` 对 Verve 的 exe 能用，试过；改过资源之后不要再用旧 exe 的哈希去核对。）
5. 双击启动，或在终端里 `<App>.exe`。

macOS：把 `Contents/MacOS/<App>` 换成 Verve 的可执行文件（Mach-O，需要用与应用相同的方式重新签名，JIT 要
`com.apple.security.cs.allow-jit`，见 `ci/macos/allow-jit.entitlements`）。Linux：换 `<app>` 可执行文件。这两个平台没有在
本机验证，留给 CI 的冒烟。

## 已知限制

- `.node` 原生模块（`v0.2.0` / `electron v39.2.0-verve.2` 起已默认启用 `verve-napi`）：
  - **支持**：基于 **Node-API（N-API v1–v10）** 的预编译 `.node` 模块（如 `napi-rs`、`node-addon-api`、纯 C Node-API 模块，以及依赖常见 `uv_async`/`uv_queue_work`/`uv_mutex`/`uv_thread` 等最小 libuv 垫片的模块）可直接加载，无需针对 Verve 重编译；`app.asar.unpacked/` 中的模块直接从磁盘加载并解析同目录依赖库，打进 `app.asar` 内的单文件模块会自动释放到独占临时目录加载并在退出时清理。
  - **不支持**：直接链接 V8 / NAN C++ ABI 符号的旧模块（如 `better-sqlite3`、旧版 `node-pty`、`robotjs`）或重度依赖完整 libuv 的模块会在 `require()`/`process.dlopen()` 时抛出 `ERR_DLOPEN_FAILED`（重新编译也无法工作），需替换为 N-API 同类包、WASM/纯 JS 或独立子进程方案。
  - **崩溃隔离差异**：Verve 为单进程多线程 Isolate 架构，第三方 `.node` 内部发生段错误/内存越界会直接导致整个应用进程退出。
- 应用若用 electron-builder / `@electron/packager` 启用了 `EnableEmbeddedAsarIntegrityValidation`，完整性记录在**原 exe**
  的 `INTEGRITY/ELECTRONASAR` 资源里。换成 Verve 的 exe 之后这个资源没了：Verve 的 fuse 默认是关的，所以应用照常启动；
  如果你用 `@electron/fuses` 把 Verve 的这个 fuse 打开，Verve 会找不到记录并以 `FATAL: FindResource failed.` 退出。要么保持 fuse 关，
  要么让打包工具写资源（重新打包），要么把资源从原 exe 复制过来（`resedit`）。没有跳过校验的开关：fuse 是打包时的决定，
  命令行不能撤销它。
- 原应用 exe 里翻转过的其他 fuse **不会**跟着过来：fuse 在 exe 里，换了 exe 就是 Verve 的默认值。需要的话用
  `npx @electron/fuses write --app <App>.exe <名>=on|off` 对换好的 exe 再设一遍。
- 没有 Chromium：`webPreferences` 里依赖 Chromium 特有行为的部分按 `P41` 的兼容矩阵处理。

## 回滚

恢复第 1 步的备份。

## 验证过的

2026-11-27：用 `@electron/packager` 20.3.0 产出的 win32 应用目录，把 `<App>.exe` 换成（没有 Windows 资源的）Verve exe，
应用启动并正常退出。P41 L1 的 electron-builder 示例应用没有在这里试（没有安装程序，也不运行安装程序）；放进 P40 的手工检查清单。

2026-12（v39.2.0-verve.1–v39.2.0-verve.3）：Verve `electron.exe` 已内置 Windows 图标/版本资源、JIT v2 与 N-API v10 符号导出，并在 Windows 10 x64 上通过 Obsidian 1.9.14 原地替换验收（启动 561 ms、空闲内存 249.6 MiB）。
