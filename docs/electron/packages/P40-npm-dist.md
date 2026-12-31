# P40 npm 包与发行布局

**依赖**：P10（启动器能按 Electron 的规则找到应用）  **规模**：M  **修改**：新建 `crates/verve-electron-npm/`（npm 包模板与脚本，非 Rust）、`crates/verve-gpui/build.rs`（或 bin 所在 crate 的 build.rs：Windows 资源与 fuse 段）、`.github/workflows/electron-release.yml`（需新增）

## 目标

让 Verve 的 `electron` 能通过三条路径进入一个现有 Electron 项目，**应用代码和打包配置尽量不改**：

| 路径 | 用户做什么 | 适用 |
|---|---|---|
| A. npm 别名 | `npm i -D electron@npm:@verve/electron` | 开发期 `npx electron .`、electron-vite、forge start |
| B. 下载镜像 | 保留官方 `electron` 包，设 `ELECTRON_MIRROR` / `ELECTRON_CUSTOM_DIR` 指向 Verve 的 GitHub Release | 不想改 package.json；forge/packager/builder 下载 zip 的流程 |
| C. 直接替换 | 把已安装应用目录里的 `<App>.exe` 换成 Verve 的 `electron.exe`（改名） | 试用、对比、兼容排查 |

发行目录（`dist/`）与官方 Electron 的布局一致，使 electron-builder、electron-forge、`@electron/packager`
把它当成一个 Electron 发行包处理。

## 背景（先读）

- 官方 npm 包 `electron@39.2.0` 的源码（`npm pack electron@39.2.0` 解开看）：`index.js`、`cli.js`、
  `install.js`、`electron.d.ts`、`checksums.json`、`package.json`。本包逐项对照它实现。
- P10 文档：启动器找应用的顺序（`resources/app.asar` → `resources/app/` → `resources/default_app.asar`、
  命令行给出的路径）。路径 C 完全依赖它。
- `ci/macos/allow-jit.entitlements`、`ci/macos/jit-probe.sh`：macOS 上 JIT 需要的签名授权与验证方法。
- 仓库 README「Installed compilation targets」：已验证过的交叉编译目标与 cargo-zigbuild 用法（只到 `cargo check`，
  链接 GPUI 需要在各平台原生 runner 上构建）。
- P01：release 配置与体积脚本；本包的 CI 产物体积由它的脚本报告。

## 接口契约

### 1. npm 包 `@verve/electron`（`crates/verve-electron-npm/electron/`，需新增）

文件与官方同名同义：

| 文件 | 行为（与官方一致之处 / 差异） |
|---|---|
| `package.json` | `"name": "@verve/electron"`，`"main": "index.js"`，`"types": "electron.d.ts"`，`"bin": { "electron": "cli.js" }`，`"scripts": { "postinstall": "node install.js" }`；`optionalDependencies` 列全部平台包（见 2），版本精确锁定；**不依赖** `@electron/get` / `extract-zip`。保留 `@types/node` 依赖（官方有）。 |
| `index.js` | 读同目录 `path.txt`，返回 `path.join(__dirname, 'dist', <path.txt 内容>)`；若设了 `ELECTRON_OVERRIDE_DIST_PATH`，返回 `path.join(ELECTRON_OVERRIDE_DIST_PATH, <path.txt 内容 或 平台默认名>)`。`path.txt` 缺失时抛官方同样的错误文本：`Electron failed to install correctly, please delete node_modules/electron and try installing again`。 |
| `cli.js` | `#!/usr/bin/env node`；`spawn(require('./'), process.argv.slice(2), { stdio: 'inherit', windowsHide: false })`；转发 `SIGINT`、`SIGTERM` 给子进程；子进程 `close` 时：`code === null` → 打印 `${electron} exited with signal ${signal}` 并 `process.exit(1)`，否则 `process.exit(code)`。与官方 cli.js 逐行对照。 |
| `install.js` | 不下载。按 `process.platform`/`process.arch`（尊重 `npm_config_platform`、`npm_config_arch`，官方也认）找已安装的平台包 `@verve/electron-<platform>-<arch>`，把它的 `dist/` **复制**到本包 `dist/`（不用 esbuild 式的 `path.txt` 指向平台包，理由见 1.1「选择」），写 `path.txt`。`ELECTRON_SKIP_BINARY_DOWNLOAD=1` 时什么也不做（官方语义）。找不到平台包时报错并给出 `npm i --include=optional` 提示。 |
| `electron.d.ts` | **原样**取官方 `electron@39.2.0` 的类型定义（MIT），文件头加一行注释说明来源与版本。不手写类型。 |
| `checksums.json` | 平台包内二进制的 SHA-256，install.js 校验。 |
| `LICENSE`、`LICENSE-MIT`、`LICENSE-APACHE` | Verve 的许可是 MIT OR Apache-2.0（用户 2026-11-27 定，根目录的两份文本）；`LICENSE` 说明这一点并保留官方 electron.d.ts 与 cli.js 的 MIT 声明。 |

`path.txt` 内容与官方一致：Windows `electron.exe`；macOS `Electron.app/Contents/MacOS/Electron`；Linux `electron`。

### 1.1 与官方 `electron@39.2.0` 的逐文件对照（2026-11-27，`npm pack electron@39.2.0` 解开实测；tarball integrity `sha512-iISf3nmZYOBb2WZXETNr46Ot7Ny5nq7aTAWxkPnpaFvdVnDTk9ixK4JgC9NNctKR+VS/pXP1Ryp86mudny3sDQ==`）

官方包只有这 9 个文件（安装后多出 `path.txt` 与 `dist/`）。`crates/verve-electron-npm/electron/` 的对应关系：

| 官方文件 | 官方行为（观测） | `@verve/electron` |
|---|---|---|
| `package.json` | `main`/`types`/`bin`/`postinstall: node install.js`；依赖 `@electron/get ^2`、`@types/node ^22.7.7`、`extract-zip ^2.0.1`；`engines.node >= 12.20.55`；无 `files`、无 `os`/`cpu` | 同样的字段，但 `engines.node` 是 `>= 16.7.0`（`install.js` 用 `fs.cpSync`，官方的 12.20.55 是下载的下限；`cpSync` 的 `mode`（写时复制）在 18.17/20.1 之前被忽略，只是少一个优化）；依赖只留 `@types/node`；加 `optionalDependencies`（六个平台包，精确版本）、`files`、`publishConfig.access`；发布时 `assemble-npm.mjs` 写入版本 |
| `index.js` | 读 `path.txt`；`ELECTRON_OVERRIDE_DIST_PATH` 优先，`path.txt` 缺失时回退到**写死的 `'electron'`**（Windows 上是错的）；否则缺失时抛 `Electron failed to install correctly, please delete node_modules/electron and try installing again` | 同；回退名改为当前平台的默认可执行文件名（契约要求），错误文本逐字相同 |
| `cli.js` | `spawn(require('./'), argv.slice(2), { stdio: 'inherit', windowsHide: false })`；`SIGINT`/`SIGTERM` 转给子进程；`close` 时 `code === null` → `console.error(electron, 'exited with signal', signal)` 且 `exit(1)`，否则 `exit(code)` | **字节相同**（`cmp` 验证） |
| `install.js` | 用 `@electron/get` 下载 zip，`extract-zip` 解到 `dist/`，`electron.d.ts` 若在 zip 里则上移，写 `path.txt`；`ELECTRON_SKIP_BINARY_DOWNLOAD` 非空即退出；认 `npm_config_platform`/`npm_config_arch`；darwin x64 在 Rosetta 下改用 arm64（官方只是换下载哪个 zip）；`isInstalled` 比 `dist/version`、`path.txt`、可执行文件是否存在 | 不下载：从已装的平台包复制 `dist/`（见下「选择」）；其余同；校验 `checksums.json`。**Rosetta 不同于官方**：这里的二进制来自 `optionalDependencies`，npm 按运行中的 Node 的 `process.arch` 过滤它们，所以 Apple Silicon 上的 x64 Node 只装了 `-darwin-x64`。`install.js` 因此只在 `@verve/electron-darwin-arm64` 能解析时才改用 arm64，否则退回 x64 包（它在 Rosetta 下能跑）；明确设了 `npm_config_arch` 时不替用户选；其余平台没有这种成对的情形，按 `process.arch` 找 |
| `electron.d.ts` | 1,064,394 字节；首行 `// Type definitions for Electron 39.2.0` | `assemble-npm.mjs` 从官方 tarball 取出（校验 integrity），前面加一行来源注释；不入库（1 MB 的生成文件） |
| `checksums.json` | 键为官方 zip 文件名（`electron-v39.2.0-win32-x64.zip` 等，含 chromedriver/ffmpeg 等），值为 SHA-256 | 键为平台包名，值为 `{ "<path.txt 内容>": sha256 }`；由 `assemble-npm.mjs` 按平台包里的可执行文件算出 |
| `abi_version` | `140`（无换行） | 同（等于 `process.versions.modules`，`verve::MODULES_VERSION`） |
| `LICENSE` | MIT，Electron contributors / GitHub Inc. | Verve 许可（MIT OR Apache-2.0，见 `LICENSE-MIT`、`LICENSE-APACHE`）+ 官方 MIT 全文 |
| `README.md` | 官方说明 | 自己写的简短说明 |
| `path.txt`（安装后） | `electron.exe` / `Electron.app/Contents/MacOS/Electron` / `electron`，无换行 | 同 |
| `dist/`（安装后） | zip 解开的内容 | 平台包 `dist/` 的副本 |

**选择：复制 `dist/`，不用 esbuild 式的 `path.txt` 指向平台包。** 原因：(1) 许多工具直接找 `node_modules/electron/dist`
（electron-builder 的 `electronDist` 文档示例、electron-rebuild、VS Code 的 launch 配置、`@electron/fuses` 的 CLI 示例），
指向别处会让它们找不到版本文件和 `locales/`；(2) `path.txt` 因此与官方逐字相同；(3) 有的工具会原地改 `dist/electron.exe`（翻 fuse、
rcedit），复制保证不会改到平台包里的原件。代价是每个项目多 38 MB 磁盘（官方是 180 MB），`COPYFILE_FICLONE` 在支持写时复制的文件系统上免这份开销。

### 2. 平台包

`@verve/electron-win32-x64`、`-win32-arm64`、`-darwin-arm64`、`-darwin-x64`、`-linux-x64`、`-linux-arm64`。
每个包 `package.json` 带 `"os"`、`"cpu"` 字段（npm 据此只装匹配的），内容只有 `dist/`。

### 3. 版本策略

- npm 版本：`39.2.0-verve.N`（N 从 1 递增）。前缀 `39.2.0` 表示**对齐的 Electron API 版本**；不用 `+build`
  元数据（npm 视 `39.2.0+a` 与 `39.2.0+b` 为同一版本，无法重复发布）。
- `dist/version` 文件内容：`39.2.0`（与 `process.versions.electron` 一致，**不带** `-verve.N`），因为
  electron-builder / packager 会读它或 package.json 的版本去拼下载文件名、判断特性。
- 二进制内另有 `process.versions.verve = '<verve 版本>+<git 短哈希>'`（P10 加；本包只要求 CI 注入
  `VERVE_BUILD_COMMIT` 环境变量）。
- 文档里要求用户在 electron-builder 配置写 `electronVersion: "39.2.0"`（预发布版本号会让它误判）。

### 4. `dist/` 布局

**Windows**（`electron-v39.2.0-verve.N-win32-x64.zip` 解开即此）：

```
electron.exe            Verve 的 GUI 可执行文件，带 VERSIONINFO 与图标资源（见 6）
resources/
  default_app.asar      Verve 自带的默认应用（没有给应用路径时显示的欢迎页；P10 定义内容，可极简）
version                 "39.2.0"
LICENSE                 Verve 许可说明（MIT OR Apache-2.0）与官方 MIT 声明；另有 LICENSE-MIT、LICENSE-APACHE
LICENSES.chromium.html  空占位（builder 某些版本会复制它；内容写明"Verve 不含 Chromium"）
locales/en-US.pak       空占位（见 5 的 electronLanguages）
```

**不放** `ffmpeg.dll`、`libEGL.dll`、`icudtl.dat`、`*.pak`、`v8_context_snapshot.bin`、`snapshot_blob.bin` 等
Chromium 文件——除非 5 的核实结果证明某个工具硬性要求它，那时放 0 字节占位并在本文登记。

**macOS**：

```
Electron.app/Contents/
  Info.plist            CFBundleExecutable=Electron, CFBundleIdentifier=com.github.Electron,
                        CFBundleName=Electron, CFBundleShortVersionString=39.2.0, NSHighResolutionCapable 等
  MacOS/Electron        Verve 可执行文件
  Resources/default_app.asar, Resources/electron.icns
  Frameworks/           见 5：Helper 应用占位的取舍
version, LICENSE
```

**Linux**：`electron`、`resources/default_app.asar`、`version`、`LICENSE`、`locales/en-US.pak`（占位）。
`chrome-sandbox` 不提供（builder 的 deb 安装脚本对它是 `chmod … || true`，缺失不失败——需核实）。

### 5. 打包工具的硬性假设（必须逐条实测，结论写回本表）

用**锁定版本**实测：electron-builder 26.x、@electron/packager 18.x、electron-forge 7.x（实施时取最新稳定版并写明）。

| 工具行为 | 假设 | 应对 |
|---|---|---|
| builder `electronDist` 指向目录 | 直接复制目录，改 `electron.exe` 为 `<productName>.exe`，删 `resources/default_app.asar`，放入 `app.asar` | 无需额外处理；验证 |
| builder Windows：用 rcedit 写图标、`FileDescription`、`ProductVersion` 等 | exe 必须是带资源段的标准 PE；rcedit 对无 VERSIONINFO 的 exe 可能失败 | 6：构建时嵌入完整 VERSIONINFO + 图标组 |
| builder/packager `electronLanguages` / `--prune` 语言 | 遍历 `locales/` 删除不需要的 `.pak` | 提供 `locales/en-US.pak` 占位；验证目录缺失时是否报错 |
| builder `electronFuses` / forge `FusesPlugin`（`@electron/fuses`） | 在二进制中搜索 fuse 哨兵字符串 `dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX`，后跟版本字节和 fuse 线格式，原地翻转；找不到即报错 | 7：在二进制里放同格式的 fuse 段，并让启动器**读取并遵守**这些 fuse |
| builder macOS：改 `Info.plist`、重命名 `Electron.app`、`MacOS/Electron`，处理 `Frameworks/Electron Helper*.app` 与 `Electron Framework.framework` | 若缺少 Helper 应用/Framework，重命名步骤可能报错 | 实测；若报错，提供**最小占位 Helper 应用**（只含 Info.plist 与一个退出码 0 的极小可执行文件），并在本文记录体积成本 |
| builder/forge ASAR 完整性（`ElectronAsarIntegrity`：macOS 写 Info.plist，Windows 写 `INTEGRITY/ELECTRONASAR` 资源） | 启用 `EnableEmbeddedAsarIntegrityValidation` fuse 时运行时应校验 | P10 读取资源并与 `Archive::header_hash()` 比对，文件摘要由 `verve-asar` 校验；本包保证资源段可写入 |
| packager/forge 通过 `@electron/get` 下载 `electron-v{version}-{platform}-{arch}.zip` 并校验 `SHASUMS256.txt` | 文件名与校验文件格式必须与官方一致 | 8：Release 资产按官方命名，附 `SHASUMS256.txt` |
| forge `packagerConfig.electronZipDir` | 目录内放上述命名的 zip，跳过下载 | 文档给出示例 |
| `@electron/rebuild` 读取 Electron 版本下载 headers | 用 `39.2.0` 下载官方 headers | 无影响（v1 不支持原生模块，见 P50）；文档说明 |

**实测结果（2026-11-27，Windows 10；electron-builder 26.18.0、@electron/packager 20.3.0、electron-forge 8.0.1（`@electron-forge/cli`、`maker-zip`）、`@electron/fuses` 2.1.3、`@electron/get` 5.1.0、rcedit 5.0.2、Node 22.21.1）。** 没有 Windows 资源的基础 exe（`base-exe`，P40 之前的 release 构建）与「用 rcedit 补了版本信息和图标的同一个 exe」两种都跑过；带真实资源与 fuse 段的 exe 上的行已在检查点之后补全。

| 行 | 实测 | 结论 / 采取的措施 |
|---|---|---|
| builder `electronDist` | `electronDist` 指向 `dist/` 后：复制整个目录，`electron.exe` 改名 `<productName>.exe`，`LICENSE` 改名 `LICENSE.electron.txt`，放入 `resources/app.asar`；**`resources/default_app.asar` 没有被删**（与本表的假设不同，无害：`app.asar` 优先，`OnlyLoadAppFromAsar` 下也不读它）。`win-unpacked/` 里的应用启动并退出 0（`electronVersion: "39.2.0"`）。NSIS 安装包按任务要求没有构建，也没有运行任何安装程序 | 无需处理 |
| builder 的 rcedit / 资源编辑 | 基础 exe（无 VERSIONINFO）：builder 在 `addWinAsarIntegrity` 里报 `Failed to parse version info in ...\<App>.exe`（它要求恰好一个 VERSIONINFO 且只有一种语言）；rcedit 本身对无资源的 exe **不失败**（它会新建资源，exe 增大约 7 KB）。补了版本信息的 exe：builder 通过，改写 `ProductName`/`FileDescription`/`CompanyName`/`FileVersion` 为应用的值，应用启动。**带真实资源的新 exe**（`build.rs` 嵌入，38,319,616 字节）：builder 通过并改写这些字符串；直接对它跑 rcedit（`--set-icon`、`--set-version-string`、`--set-file-version`）成功，字符串与版本改变，`CompanyName`/`OriginalFilename` 等未动的保留，fuse 段与哨兵（恰好一份）不受影响，exe 大小不变，`--version` 仍打印 `v39.2.0` | 契约 6 的资源（单语言 0409/1200 的 VERSIONINFO）是必需的，已满足；图标与版本信息可由 rcedit 改写，属性页显示改写后的值（见手工检查的结果） |
| `electronLanguages` / 语言裁剪 | `electronLanguages: ["en-US","de"]`：保留 `en-US.pak`，对 `de` 报「some electronLanguages don't match any locale」警告，不失败。**没有 `locales/` 目录时 builder 以 `ENOENT: scandir ...\locales` 失败** | `locales/en-US.pak`（0 字节）占位是必需的，已在 `dist/` 里 |
| `@electron/get` 与 `SHASUMS256.txt` | 本地 `127.0.0.1` 镜像（端口 0）上，`downloadArtifact({version: '39.2.0-verve.1', ...})` 加 `mirrorOptions: { mirror, customDir: 'electron-v{{ version }}' }` 请求 `/electron-v39.2.0-verve.1/electron-v39.2.0-verve.1-win32-x64.zip` 然后 `/electron-v39.2.0-verve.1/SHASUMS256.txt`；`SHASUMS256.txt` 的行是 `<sha256> *<文件名>`，校验通过；把哈希改错：`Generated checksum for "...zip" did not match expected checksum.`；默认的 `customDir`（`v{{ version }}`）会请求 `/v39.2.0-verve.1/...` 而得到 404 | 第 8 节的用户配置（`ELECTRON_MIRROR=https://github.com/Quorafind/verve/releases/download/`、`ELECTRON_CUSTOM_DIR=electron-v{{ version }}`）与此一致：GitHub 的 tag 就是 `electron-v39.2.0-verve.N`，不必改命名；预发布版本号没有被 `@electron/get` 拒绝 |
| forge `electronZipDir` / packager `electronZipDir` | 目录里放 `electron-v39.2.0-verve.1-<platform>-<arch>.zip`：`@electron/packager` 20.3.0（`electronVersion: '39.2.0-verve.1'`，win32、linux、darwin-arm64 三个平台）产出应用目录，已删 `default_app.asar`，改名 `<App>.exe` 并写入应用的元数据；forge 8.0.1 `make --platform win32 --arch x64`（`maker-zip`）产出 `FgApp-win32-x64-1.0.0.zip`，应用目录里的 `FgApp.exe` 启动并退出 0。forge 靠 `node_modules/electron/package.json` 取版本，用 `file:` 装的 `@verve/electron` 版本是 `39.2.0-verve.1`，被接受 | 文档给出示例（`replace-installed-app.md` 之外写在 `electron/README.md`）；`electronVersion` 写 `39.2.0` 对 builder 仍是必需的 |
| builder/packager 的 macOS 重命名、Helper 与 Framework | 没有 `Frameworks/Electron Helper*.app` 时 packager 20.3.0 在 `Electron Helper.app/Contents/Info.plist` 处 ENOENT。补上四个占位 Helper（`Electron Helper`、`(GPU)`、`(Plugin)`、`(Renderer)`，各一个 plist 加一个 `exit 0` 的 shell 脚本，合计不到 4 KB）后，packager 在 Windows 上为 `darwin-arm64` 产出 `PkApp.app`（主程序、四个 Helper 都按应用名改名，`CFBundleExecutable`/标识符已改）；不需要 `Electron Framework.framework`（没有它只会让 ≥ 41 的完整性摘要写入给出警告，39 不涉及） | 占位 Helper 已写进 `assemble-dist.mjs`；真实的 macOS 签名、`codesign`、公证、`electron-builder --mac` 在 Windows 上无法运行：留给 CI；占位 Helper 是 shell 脚本而不是 Mach-O，签名时的处理待 macOS runner 验证 |
| builder / forge 的 fuse 翻转（`electronFuses` / `FusesPlugin`） | 新 exe 上：builder 26.18.0 的 `electronFuses: { runAsNode: false, enableNodeOptionsEnvironmentVariable: false, enableEmbeddedAsarIntegrityValidation: true, onlyLoadAppFromAsar: true }` 打包成功（日志 `executing @electron/fuses`），哨兵处的线变为 `00011101`；forge 8.0.1 的 `FusesPlugin`（`RunAsNode` 关、`OnlyLoadAppFromAsar` 开、完整性开、`EnableNodeCliInspectArguments` 关；配置用 `forge.config.mjs`）`make` 成功，线为 `00101101`。**翻转后行为（运行时）**：`ELECTRON_RUN_AS_NODE=1` 在 `RunAsNode` 关的应用上被忽略，应用照常启动，而同一个 exe 在该 fuse 开时 `ELECTRON_RUN_AS_NODE=1 e.exe nm.js` 打印 `NODE-MODE 39.2.0`；`NODE_OPTIONS` 与 `NODE_EXTRA_CA_CERTS` 在 `EnableNodeOptionsEnvironmentVariable` 关时 `process.env` 里没有（应用打印 `undefined`），开时原样可见；`OnlyLoadAppFromAsar` 开且只有 `resources/app/`、或命令行给路径：`OnlyLoadAppFromAsar is on and there is no resources/app.asar to load`，退出 1，fuse 关时 `resources/app/` 照常运行；`EnableNodeCliInspectArguments` 关时 `--inspect=0` 不打警告，应用照常启动。翻转后的应用都由 builder/forge 写入完整性资源，启动通过 | 无需处理；翻转的 fuse 都被遵守 |
| ASAR 完整性（builder 写 `INTEGRITY/ELECTRONASAR`） | 新 exe 上：builder 与 forge/packager 写入的资源（`resources\app.asar` 的头哈希）被读取并通过，完整性 fuse 开的应用启动退出 0。手工写入资源（`resedit`，与 builder 同格式）的四种情形，exe 为 fuse 开的新 exe：没有资源 → `FATAL: FindResource failed.`，退出 1；资源对 → 启动；资源里哈希错 → `FATAL: Integrity check failed for asar archive (<记录> vs <实际>)`，退出 1；资源对但归档里的 `main.js` 被改动 → `FATAL: Integrity check failed for asar archive: Integrity check failed for asar archive <路径>\app.asar: main.js`，退出 1（文件摘要，`verve-asar`）。信息与 Electron 39.8.10 的三种 FATAL 对应（Electron 的退出码是 `0xFFFF7003`，Verve 是 1） | 无需处理 |
| `@electron/rebuild` | 未运行（v1 不支持原生模块，P50）；它只是用 `39.2.0` 取官方 headers | 无影响 |

### 6. Windows 资源（build.rs，需新增）

> **清单不由本包嵌入，用 GPUI 的**：GPUI 自己的 build.rs 会给 Windows 上的每个可执行文件链接一份清单，再嵌一份会以 `duplicate resource: type MANIFEST` 链接失败（rust-lld 观测）。GPUI 的 `windows-manifest` feature 由 `gpui_platform` 在 Windows 上强制打开。官方 Electron 39.8.10 的清单是：dpiAware `true/pm`、`disableWindowFiltering`、asInvoker、Common-Controls 6、supportedOS（Vista 到 Win10）、maxversiontested 10.0.18362.0，**没有** `longPathAware`。GPUI 的清单（dpiAware `true/pm`、PerMonitorV2、asInvoker、Common-Controls 6、supportedOS Win10、SegmentHeap）覆盖这些，唯一的差别是没有 `disableWindowFiltering`（只影响 `EnumWindows` 能否看到沉浸式窗口），记在这里不做。Verve 的文件访问走 Rust std，std 自己会把长路径转成 `\?` 形式，所以不需要 `longPathAware`。下文清单一项以此为准，不要求 `longPathAware`。

用 `winresource`（或 `embed-resource`，选体积更小、无运行时依赖的一个）在 build.rs 嵌入：
`VERSIONINFO`（`FileVersion`/`ProductVersion` = `39.2.0.0`，`FileDescription` = `Electron`，`ProductName` = `Electron`，
`CompanyName` = `Verve`，`OriginalFilename` = `electron.exe`，`InternalName` = `electron`，`LegalCopyright`）、
默认图标（`assets/electron.ico`，需新增，用 Verve 自己的图标）、应用清单（由 GPUI 的清单承担，见上方说明；DPI 感知 PerMonitorV2、Common Controls v6、`supportedOS` Win10）。子系统 `windows`（不弹控制台）。

**控制台与官方一致**（先前这里写成只在 `--enable-logging` 时才接，是错的）。Electron 39.2.0 的 `shell/app/electron_main_win.cc` 在每次启动开头：
`if (run_as_node || !IsEnvSet("ELECTRON_NO_ATTACH_CONSOLE")) base::RouteStdioToConsole(false);`，`RouteStdioToConsole` 不动已经重定向的标准流。
39.8.10 上观测（从一个隐藏的控制台里启动，应用在 `ready` 前后各打 `console.log`、`console.error`、`console.warn`）：

| 启动方式 | 终端里 | 文件/管道里 |
|---|---|---|
| 标准流是终端 | 四行都出现 | 无 |
| 标准流是终端，`ELECTRON_NO_ATTACH_CONSOLE=1` | 什么也没有 | 无 |
| `> out.txt 2>&1`，设或不设 `ELECTRON_NO_ATTACH_CONSOLE` | 无 | 四行都在文件里 |
| `2>&1 \| findstr`（管道） | 无 | 四行都在管道里 |

Verve：`main` 开头 `attach_parent_console()`，除非设了 `ELECTRON_NO_ATTACH_CONSOLE`。它照 Chromium `base/process/launch_win.cc` 的 `RouteStdioToConsole`：stdout 或 stderr 已经是有效的流（文件、管道，或 `cli.js` 用 `stdio: 'inherit'` 传下来的控制台句柄）就**什么也不做**，进程不挂到控制台上，所以 `npx electron .` 下终端的 Ctrl+C 只到 `cli.js`，由它转发 `SIGINT`（退出码、`exited with signal SIGINT` 与官方一致）；否则才 `AttachConsole`，把 stdout/stderr 指向以读写方式打开的 `CONOUT$`（Rust 因此认得出这是控制台，中文等非 ASCII 正常），并把原来有效的 stdin 放回（`AttachConsole` 会换掉它；管道进 Node 模式的 stdin 因此可用）；`ELECTRON_RUN_AS_NODE` 总是接；判断是个纯函数 `launcher::attaches_console`，有单测。`--headless`（Verve 自己的测试模式）总是接。主进程的控制台输出（`console.*` 的 sink）遇到写错误一律忽略，不 panic：终端关了、管道断了的应用不能因为自己的输出崩溃（`eprintln!` 在管道断了时会 panic）。

### 7. Electron fuses

在可执行文件的只读数据段放与官方完全相同的 fuse 线格式（哨兵 + 版本 `1` + 长度 + 每个 fuse 一字节
`'0'`/`'1'`/`'r'`），默认值与 Electron 39 一致。启动器（P10）在 `main` 开头读自己的这段字节，遵守：

| fuse | Verve 的行为 |
|---|---|
| `RunAsNode` | 开：`ELECTRON_RUN_AS_NODE=1` 时等同 `verve run`（Node 模式）；关：忽略该变量 |
| `EnableCookieEncryption` | P16 的 cookie 落盘时用 safeStorage 加密 |
| `EnableNodeOptionsEnvironmentVariable` | 关时从环境里删掉 `NODE_OPTIONS` 和 `NODE_EXTRA_CA_CERTS`（39.8.10 观测：`process.env` 里也没有了，`--require` 不执行）；Verve 本来就不读这两个变量，开时不变 |
| `EnableNodeCliInspectArguments` | 关时 `--inspect*` **静默忽略**（39.8.10 观测：不报错、不监听、开关仍在 `process.argv`），Verve 连 P43 的“不支持”警告也不打；开时按 P43 接受并警告 |
| `EnableEmbeddedAsarIntegrityValidation` | 开时：`verve-asar` 校验文件摘要，P10 比对头哈希与 exe 里的完整性记录（见下）；关时**两者都不做**（Electron 39.8.10 如此；P10 原先对打包形态总是校验文件摘要，改为受此 fuse 控制；**没有**命令行开关或环境变量能关掉它：fuse 是打包时的决定，Electron 没有这样的开关，所以 P10 原有的 `--verve-skip-asar-integrity` 删除，否则能写安装目录的人加一个参数就能让改过的 `app.asar` 在已签名的 exe 下静默运行） |
| `OnlyLoadAppFromAsar` | 开时只从 `app.asar` 加载应用，不看 `resources/app/`，也不加载 `default_app.asar` 和命令行给的路径：没有 `app.asar` 时进程以非零码退出，什么也不显示（39.8.10 观测，`electron.exe` 与带路径参数两种都是） |
| `LoadBrowserProcessSpecificV8Snapshot`、`GrantFileProtocolExtraPrivileges` | 前者无意义，读取后忽略；后者交给 P16 的 `file://` 权限 |

**线格式（`@electron/fuses` 2.1.3 的 `dist/index.js`、`config.js`、`constants.js`，并在官方 `electron.exe` 39.8.10 里核对）**：哨兵
`dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX`（32 字节）之后是版本字节（**二进制 `1`**，不是字符 `'1'`）、长度字节、然后每个 fuse 一字节
（`'0'`=48、`'1'`=49、`'r'`=114）。工具最多接受二份哨兵（通用 macOS 二进制的两个切片），所以 exe 里只能有这一份。39.8.10 的长度是
**8**（下标 0–7，依次为上表的顺序：`RunAsNode`、`EnableCookieEncryption`、`EnableNodeOptionsEnvironmentVariable`、
`EnableNodeCliInspectArguments`、`EnableEmbeddedAsarIntegrityValidation`、`OnlyLoadAppFromAsar`、`LoadBrowserProcessSpecificV8Snapshot`、
`GrantFileProtocolExtraPrivileges`），默认 `10110001`；`WasmTrapHandlers`（下标 8）在 39 里不存在，`@electron/fuses` 对它设值会报“wire 不够长”。
只有 `'1'` 算开；`'r'`、`'0'` 都算关。

**完整性记录（`EnableEmbeddedAsarIntegrityValidation` 开时，39.8.10 在 Windows 上观测）**：exe 的资源 `INTEGRITY`/`ELECTRONASAR`
（electron-builder 26 的 `addWinAsarIntegrity` 用 `resedit` 写入）是一个 JSON 数组 `[{"file":"resources\\app.asar","alg":"SHA256","value":"<头 JSON 的 SHA-256>"}]`，
`file` 是相对 exe 目录的 Windows 路径。没有这个资源：`FATAL archive_win.cc:53 FindResource failed`；有资源但没有该归档的条目：
`FATAL archive_win.cc:141 Failed to find file integrity info for resources\app.asar`；摘要不符：`FATAL asar_util.cc:143 Integrity check failed for
asar archive (<记录里的> vs <实际的>)`；三种都是进程以 `0xFFFF7003` 退出。Verve 打同样的信息，退出码保持 P10 的 1。macOS 把同样的
记录放在 `Info.plist` 的 `ElectronAsarIntegrity` 字典里；Electron 的文档说这个 fuse 只支持 macOS 和 Windows（Linux 上未实测），Verve 在 Linux 上不检查。

**校验的范围（Electron v39.2.0 的 `shell/common/asar/archive.cc`、`archive_win.cc`、`asar_util.cc`，行为与上面的 39.8.10 观测一致）**：

- **哈希算在被解析的那些字节上。** `Archive::Init` 对读进来的头字符串 `header` 先 `ValidateIntegrityOrDie`，再把同一个字符串当 JSON 解析。Verve 同样：`verve-asar` 的 `Archive::open` 对它解析的 JSON 缓冲算 SHA-256 并存下，`header_hash()` 返回这个值，不再另读一遍文件；也没有「先开一次校验、再开一次使用」的两次打开（那样检查与使用之间能被换掉文件）。
- **范围是 exe 目录之下的每一个归档**（`Archive::RelativePath()` 有值，即在 `DIR_ASSETS` 之下），不只是 `resources/app.asar`：`app.asar` 里 `require('resources/plugins.asar/x.js')` 或默认应用读 `default_app.asar` 时，这些归档同样查记录，没有记录就是 `FATAL … Failed to find file integrity info for <相对路径>`。exe 目录之外的归档（例如应用放在 `userData` 里的）头和文件都不校验。Verve 在 `verve-asar` 打开每个归档时调用 P40 给的头校验钩子，由它决定这个归档在不在范围内。
- **记录项**：`file` 非空、`alg` 是 `sha256`（不分大小写）、`value` 非空才算一条记录，别的项被 Electron 跳过（于是该归档按「没有记录」处理）。空的 `alg` 不是 SHA-256。
- **文件摘要只对头已校验的归档查**（`header_validated_`），并且在这样的归档里，每个**打包的**（非 `unpacked`）文件都必须带 `integrity`：`algorithm` 为 `"SHA256"`、有 `hash`、`blockSize > 0` 和 `blocks`；缺哪一样都是 `FATAL … Failed to read integrity for file in ASAR archive`，不是放行。Electron 在取这个文件的信息时就死（`stat` 也算），Verve 同样在 `stat`、读取、取路径时报。`unpacked` 的文件不查。
- **打不开的归档不是应用。** Electron 39.2.0 的 `lib/browser/init.ts` 在 `OnlyLoadAppFromAsar` 下对 `app.asar` 做 `if (!getOrCreateArchive(packagePath)) continue;`，最后报 `Unable to find a valid app`（CVE-2023-44402 的修复）。Verve 同：打包的应用在任一 fuse（`OnlyLoadAppFromAsar`、完整性）打开时，`resources/app.asar` 必须以归档打开成功，是目录、不是归档、读不了都拒绝，不退到磁盘上当文件夹读。校验的宿主下，exe 目录之下任何以 `.asar` 结尾的名字是目录或打不开，同样被拒（**比 Electron 严**：Electron 对这样的名字会让 `fs` 当普通文件夹，这里不行；这是有意的）。归档按真实路径缓存，换一种写法（大小写、`..`、`\\?\`、macOS 上 `MacOS/..`）拿到的是同一个已检查的归档。macOS 的 `resources` 是 `Contents/Resources`，不含 `MacOS/..`。
  - **真实路径取一次，且与打开的句柄绑定。** 归档的真实路径在打开**之前**取（就是覆盖层的键），打开之后核对打开的文件就是该路径上的文件（Windows 比卷序列号加文件索引，Unix 比 `dev`/`ino`），不是则不是归档；不再在打开之后重新解析路径（那样名字上被换成链接，就成了模块加载器读 ES 模块用的路径）。不用句柄自己的最终路径（文件可以先被挪出 exe 目录）。真实路径本身也记为一个写法，从缓存回答。
  - **「在 exe 目录之下」比较的是同类。** exe 可能经 junction、符号链接、8.3 名、`subst` 启动，所以 assets 目录同时取词法与真实两份（启动时规整一次），一个名字只要下列之一在其下就算：给定的名字；名字自己的位置（它的目录取真实路径再接文件名，不跟随名字上的链接）；归档的真实路径。
  - **被拒绝的是 `Invalid package`，不是完整性 FATAL**：目录、打不开的 `.asar` 名，以及校验宿主下 exe 目录之下不存在的 `.asar` 名（`ENOENT`，不交给磁盘），应用能捕获，进程不退出（Electron 在 `getOrCreateArchive` 无归档时也是抛出，`init.ts` 换下一个候选再报 `Unable to find a valid app`）；FATAL 只留给缺记录和哈希不符。
- Linux 上这些都不查（`#if BUILDFLAG(IS_MAC) || BUILDFLAG(IS_WIN)`）。

必须防止 LTO 把这段数据优化掉（`#[used]` + `#[unsafe(link_section)]`，并用测试在 release 二进制里搜索哨兵）。

### 8. GitHub Release 资产

每个版本发布：6 个平台 zip（官方命名 `electron-v39.2.0-verve.N-<platform>-<arch>.zip`）、`SHASUMS256.txt`
（官方格式：`<sha256> *<filename>`）、`electron.d.ts`。路径 B 的用户配置：

```sh
ELECTRON_MIRROR=https://github.com/Quorafind/verve/releases/download/
ELECTRON_CUSTOM_DIR=electron-v{{ version }}
# 并把 package.json 里 electron 的版本写成 39.2.0-verve.N
```

需实测 `@electron/get` 对预发布版本号拼出的 URL 是否与上面一致，不一致就调整 tag 命名并写回本文。

### 9. 路径 C：替换已安装应用的使用说明（写进 `docs/electron/replace-installed-app.md`，需新增）

1. 备份应用目录。
2. 用 Verve 的 `electron.exe` 覆盖 `<App>.exe`（保留原名）；可选用 `rcedit` 把原 exe 的图标/版本信息拷过来。
3. 保留 `resources/app.asar` 和 `resources/app.asar.unpacked/`；Chromium 的 dll/pak 可以留着（Verve 不读），也可删。
4. 已知限制：`app.asar.unpacked` 里的 `.node` 原生模块在 v1 不可用（P50）；启用了 ASAR 完整性 fuse 的应用需要
   Verve 读取原 exe 的完整性资源（P10）；没有记录就让 fuse 保持关（没有跳过校验的开关，见第 7 节）。
5. 回滚：恢复备份。

### 10. macOS 签名

- 内置 JIT 时（P01/P42 决定是否默认开启 `jit` feature），硬化运行时必须带 `com.apple.security.cs.allow-jit`
  （仓库 `ci/macos/allow-jit.entitlements`）。electron-builder 默认的 `entitlements.mac.plist` 已含该项，文档里提醒
  自定义 entitlements 的用户保留它。
- CI 用 ad-hoc 签名跑 `ci/macos/jit-probe.sh` 同款验证：签名后的 `Electron.app` 启动并编译热函数。签名在 `assemble-dist` 之后做（那时 `Info.plist` 和占位 Helper 才齐），不签单独的二进制：先签各个 Helper，再签 `Electron.app`。
- 正式标签在独立的 macOS 作业中使用 Developer ID 签名和 Apple 公证。普通手动构建仍使用临时签名。
  重命名、替换资源或重新打包自己的应用后，分发者需要为自己的最终产物签名和公证。见[签名与验收](../../../ci/macos/README.md)。

### 11. CI 构建矩阵（`.github/workflows/electron-release.yml`，需新增）

| 目标 | runner | 说明 |
|---|---|---|
| `x86_64-pc-windows-msvc` | windows-latest | 主平台，跑全部无头测试 + 体积门禁 |
| `aarch64-pc-windows-msvc` | windows-latest 交叉（或 windows-11-arm） | 只构建 + 冒烟 |
| `aarch64-apple-darwin` / `x86_64-apple-darwin` | macos-14 / macos-14（装 Rosetta，与 `macos-jit.yml` 相同；GitHub 已于 2025 年 12 月停掉 macos-13，最后一个 Intel 镜像） | 构建、`ci/macos/jit-probe.sh`、对**整个 `Electron.app`**（先 Helper，再 bundle）做 ad-hoc 签名并 `codesign --verify --strict`；可选再 `lipo` 出 universal |
| `x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu` | ubuntu-22.04 / ubuntu-22.04-arm | glibc 基线写明（以 runner 为准）；GPUI 依赖的 X11/Wayland 开发包在 workflow 里装 |

每个 job：先检查 `build` 输入是正整数（输入只经环境变量进入 shell），`permissions: contents: read`；`cargo build --release -p verve-gpui --bin electron` → 体积 → 用 `VERVE_RELEASE_EXE` 跑 `release_exe.rs` 的 `--ignored` 测试（哨兵、资源、节：这是 fuse 线能活过 LTO 的唯一检查）→ 组装 `dist/` → 打 zip → 计算 SHA-256 →
无头冒烟（`electron tests/electron/apps/hello` 退出码 0，P00 的 hello 夹具）→ 体积报告（P01 脚本，超过硬上限即失败）。
汇总 job：生成 `SHASUMS256.txt`、组装 npm 主包和 6 个平台包、`npm publish --dry-run`（真正发布手动触发）。

### 12. 把 `.asar` 当应用运行，以及往默认应用的窗口上拖放（用户 2026-11-27 加）

目标：一个 Electron 应用不改就能在 Verve 上跑，到「把 `app.asar` 放进来就启动」的程度。

**12.1 `electron <file.asar>`**（P10 的 `launcher::target_of` 负责；Explorer 里把 `.asar` 拖到 `electron.exe` 上，传来的就是 `argv[1]`）。
Electron 39.8.10 的观测（从一个打包应用的副本起，`default_app` 的源码就在 `resources/default_app.asar` 里，读过 `main.js`）：

| 输入 | 观测 |
|---|---|
| `electron.exe app.asar`（`package.json` 的 `main` 为 `lib/start.js`） | 运行；`app.getAppPath()` = 给出的 `.asar` 路径（取绝对路径），`__dirname` = `<asar>\lib`，`app.getName()`/`getVersion()` 取自归档里的 `package.json` |
| `electron.exe app.asar\sub`（归档里的目录，有自己的 `package.json`） | 运行该目录：归档在 Electron 的 `fs` 里就是目录，路径可以伸进去 |
| 归档里没有 `package.json` 但有 `index.js` | 运行 `index.js` |
| 有 `package.json` 但没有 `main` | 运行 `index.js` |
| `package.json` 不是合法 JSON | 错误框 `Error launching app`，正文 `Unable to parse <归档>\package.json\n\n<原因>`，退出码 1（`main.js` 源码；运行时进程在对话框上等） |
| 找不到入口 / 归档不存在 | 错误框，正文 `Unable to find Electron app at <路径>\n\n<原因>`，退出码 1（不存在的归档观测到退出码 1） |

**错误框（39.8.10 观测）**：默认应用对这两种错误调 `dialog.showErrorBox('Error launching app', 消息)`（`main.js`）后 `process.exit(1)`。Windows 上是一个任务对话框：窗口标题 `Error`，大字 `Error launching app`，正文是上表的消息，一个确定键、错误图标。拖一个坏的 `.asar` 到 `electron.exe` 上（§12.1 的用法）没有控制台，框是唯一看得到的东西。Verve 同样显示一个框，退出 1：系统的 MessageBox，标题 `Error`，正文是 `Error launching app`、空行、消息（MessageBox 没有单独的大字一行，其余照搬）；消息同时写到 stderr。`--headless` 下不弹框（自动化不能被它卡住），只写 stderr。`OnlyLoadAppFromAsar` 等 fuse 拒绝启动的情形 Electron 不弹框，Verve 也不弹。

Verve：`target_of` 经 `verve-asar` 的 overlay 看路径，把归档和归档里的目录当目录处理（读 `package.json`、按 Node 规则解析 `main`），
其余与文件夹应用完全相同；`Target::App { app_path: <asar 或其中的目录>, entry: <asar 内的入口> }`，应用经 Hub 的 overlay 读文件。
一个有 `package.json` 却解析不了的目录或归档，报 `Unable to parse …`（文件夹应用原来悄悄忽略这个错误，改为与 Electron 一致）。
这样启动的归档**不校验**文件摘要（那是 `resources/app.asar` 与完整性 fuse 的事）。

**12.2 往默认应用的窗口上拖放。** Electron 39.8.10 的默认应用**没有**拖放处理（`default_app.asar` 里的 `index.html`、`preload.js`、`main.js`
都没有 `drop`/`dragover`）：拖进去什么也不会发生。所以这是 **Verve 的增补**，保持很小：

- 只在没有给应用时显示的欢迎页上（不是 `electron <url>` 打开的页面，那是别人的页面）。页面的脚本是页面内容，欢迎页因此需要 `nodeIntegration`
  （只有这一页；`OpenUrl` 页面不变）。
- 拖入 `.asar` 文件、应用文件夹或 `package.json`（取它所在的文件夹），用 `webUtils.getPathForFile` 取路径，
  **页面不起进程**：页面的领域没有 `child_process`（插件、页面都不能起程序），所以页面只把路径经 IPC（`ipcRenderer.invoke('verve:start-app', 路径)`）交给默认应用的主进程脚本，显示它回的结果（出错就是错误文本，起来了就关窗口）。主进程脚本（`launcher::welcome_main_script`，欢迎页打开时由主进程载入）校验路径（字符串、绝对路径、无 NUL；`package.json` 取它所在的文件夹），再 `child_process.spawn(process.execPath, [路径])` 起一个新的 Verve 进程，不阻塞，stdin、stdout 不接。主进程因此被授予 `child_process`（Electron 的浏览器进程本来就能起程序；页面的领域仍然没有）。只有带 `nodeIntegration` 的页面发得了这条消息，而只有欢迎页带。**它的 stderr 是 `os.tmpdir()` 下的一个临时文件，不是管道**（主进程脚本用 `wx` 建出这个空文件，名字是 `verve-start-<主进程的进程号>-<毫秒>.log`；被起的进程只在它是 `temp_dir()` 下这个名字、名字里的进程号就是自己的父进程号、文件存在且为空且是普通文件时才用，并且不新建、不截断、不跟随链接地打开；环境变量 `VERVE_STDERR_FILE` 来自别处（注册表的 `Environment`、快捷方式）的一概不理，否则以管理员身份运行的应用会往攻击者指定的文件里写）**：管道的读端随欢迎页进程一起消失，被起的应用之后每一次 `console.error`/`console.warn` 都会写在断了的管道上。新进程在约 1.5 秒内以非零码退出，就把这个文件的内容显示在页面上（比如 `Unable to find Electron app at …`）；活过这段时间则认为已启动，关掉默认应用的窗口（窗口全关即退出）。以 0 退出或被信号结束也要说一声，页面不能一直停在「Starting …」。
- 与 `electron <path>` 走同一条路，所以错误和 `app.getAppPath()` 完全一样。

## 步骤

1. 解开官方 `electron@39.2.0`，逐文件写出对照表，实现 `@verve/electron` 主包与平台包模板，`scripts/assemble-dist`（需新增，
   用 Rust 小工具或 `verve run` 脚本写，不依赖 Node 运行时之外的东西；构建机上用 Node 也可以，但要说明）。
2. build.rs：Windows 资源、清单、fuse 段；测试在 release 产物中找到哨兵与 VERSIONINFO（Windows 上读 PE 资源）。
3. 组装三平台 `dist/`；`default_app.asar` 由 P10 提供内容，本包负责打包（asar 写入器：可复用 P11 的格式代码）。
4. 第 5 节逐条实测，结论写回本文表格；按结论补占位文件或 Helper 应用。
5. 写 `replace-installed-app.md`；CI workflow；Release 资产命名与路径 B 实测。

## 验收

- 在一个 electron-quick-start 副本里：`npm i -D electron@npm:@verve/electron@<本地 tgz>` 后 `npx electron .` 打开窗口；
  `require('electron')` 在 Node 里返回 Verve 的可执行文件路径；Ctrl+C 结束 `npx electron .` 时子进程也结束且退出码正确。
- 同一项目用 electron-builder（`electronDist` 指向 Verve 的 `dist/`、`electronVersion: "39.2.0"`）产出 Windows NSIS 安装包与
  `win-unpacked/`，安装后应用启动；exe 的属性页显示应用自己的图标和版本（rcedit 生效）。配置了 `electronFuses` 时打包成功且
  运行时行为符合翻转后的 fuse。
- electron-forge（`packagerConfig.electronZipDir` 或路径 B 镜像）`make` 成功，产物可启动。
- 路径 C：把一个用 electron-builder 打包的示例应用（P41 L1 的应用）的 exe 换成 Verve 的，应用启动。
- CI 矩阵全绿；Windows x64 的 `electron.exe` 体积在 P01 的上限内。

## 不做

原生模块（P50）；自动更新服务端（`autoUpdater` 见 README 第 7 节）；Developer ID 签名与公证的证书管理；
Snap/Flatpak/MSIX 专门适配（只保证 builder 的通用流程能走通，失败项登记到 P41）。

## 状态

### 检查点 1（步骤 1、2 完成；步骤 3–5 待做）

**已做**

- 步骤 1：`crates/verve-electron-npm/` 里有 `@verve/electron`（`electron/`）、平台包模板（`platform/package.json`）、`scripts/assemble-npm.mjs`（组装主包与平台包、算 `checksums.json`、取官方 `electron.d.ts`）、`scripts/assemble-dist.mjs` 与 `scripts/asar-pack.mjs`（`dist/` 布局与 `default_app.asar`；asar 写入器是 Node 脚本，构建机只需 Node，`verve-asar` 目前只有读取端）。逐文件对照与「复制 dist/」的选择见 1.1。
  在 electron-quick-start 副本里用本地 tgz 安装：`require('electron')` 给出 `node_modules/electron/dist/electron.exe`；`npx --no-install electron .` 启动应用（退出码 0；应用 `app.exit(7)` 时 npx 也以 7 退出）；向 `cli.js` 发 `SIGINT`/`SIGTERM` 后子进程结束，`cli.js` 打印 `<exe> exited with signal SIGINT` 并以 1 退出（与官方规则相同，`cli.js` 与官方字节相同）。
- 步骤 2：`crates/verve-gpui/build.rs` 用 `embed-resource` 3.0.12 把 `resources/windows/electron.rc`（图标、VERSIONINFO）链接进 `electron` 二进制。选它不选 `winresource`：GPUI 的依赖图里已经有它，`Cargo.lock` 只多一条依赖边，不增加任何 crate；两者都只是构建依赖，运行时零依赖。
  fuse 段在 `crates/verve-electron/src/fuses.rs`：`#[used]` + `link_section`（PE `.fuses`、Mach-O `__DATA,__fuses`、ELF `.fuses`），`Fuses::embedded()` 用 `read_volatile` 读。`launcher::boot`（经 `boot_with`）遵守 `OnlyLoadAppFromAsar` 与 `EnableEmbeddedAsarIntegrityValidation`（`integrity.rs`：读 `INTEGRITY/ELECTRONASAR` 资源或 `Info.plist`，比对 `Archive::header_hash()`；复审后改成按 `verve-asar` 的头校验钩子逐个归档检查，见检查点 4）；`Env::from_process_under` 与 `forget_ignored_env` 处理 `RunAsNode`、`EnableNodeOptionsEnvironmentVariable`；`unsupported_switch_warnings` 处理 `EnableNodeCliInspectArguments`。
  `crates/verve-gpui/tests/release_exe.rs`（读 `VERVE_RELEASE_EXE`，默认忽略）在 release 的 `electron.exe` 里找哨兵（恰好一份，版本 1，长度 8，`10110001`）、VERSIONINFO 的各字符串、清单、`.fuses`/`.rsrc` 节与 GUI 子系统。

**观测（Electron 39.8.10，Windows；`@electron/fuses` 2.1.3；Node 22.21.1，npm 10.9.4）**：fuse 线格式、各 fuse 关掉后的行为、完整性记录的资源名与三种 FATAL 信息，都已写进第 7 节。

**偏离与备注**

- 图标 `crates/verve-gpui/resources/windows/electron.ico` 使用 Verve 正式方圆标识，包含 16 至 256 像素的十种尺寸。运行 `node scripts/build-verve-icons.mjs` 可从 `assets/verve-icons/verve-shape-squircle.svg` 同步生成 Windows ICO、macOS ICNS 和 PNG。
- `electron` 现在是 Windows **GUI 子系统**程序（契约第 6 节要求，避免从资源管理器启动时弹控制台）。最初只有 `--version`、`--help`、错误信息、`--headless` 与 `ELECTRON_RUN_AS_NODE` 才接父终端，主进程的 `console.log` 到不了终端（与官方不同，复审指出）；检查点 4 改成官方的做法（`main` 开头接，除非 `ELECTRON_NO_ATTACH_CONSOLE`）。（检查点 5 在 Node 模式下实测：`echo x | electron -e …` 的管道 stdin 可读；终端 stdin 仍未接。）
- P10 原来对打包形态总是校验 `app.asar` 的文件摘要；现在只在 `EnableEmbeddedAsarIntegrityValidation` 开时校验（Electron 如此），默认构建不开。
- `EnableCookieEncryption`、`GrantFileProtocolExtraPrivileges`：值可由 `Fuses::embedded().is_enabled(..)` 读到，但没有接线——P16 的 cookie 罐现在明文落盘（`hub/cookies.rs`），`file:` 权限没有对应的开关。已记录，留给 P16 的后续。
- Verve 不读 `NODE_OPTIONS`，所以该 fuse 开时没有可遵守的行为；关时只是像 Electron 一样把两个变量从环境里删掉。
- 完整性失败的退出码：Electron 是 `0xFFFF7003`，Verve 保持 P10 的 1。

**手工检查清单**：在资源管理器里看 `electron.exe` 的属性页（图标、详细信息页的版本字段）；从资源管理器双击 `electron.exe` 不应弹控制台；真实 Ctrl+C（本机自动化环境里的控制台事件被屏蔽，只测了向 `cli.js` 发信号这一路）。

**还没做**：步骤 3（三平台 `dist/` 组装与 release 二进制上的验证）、步骤 4（第 5 节各行实测）、步骤 5（`replace-installed-app.md`、workflow、路径 B）。


### 检查点 2（等新 release exe 期间做的部分）

- 步骤 3：`assemble-dist.mjs` 对 win32、darwin（带四个占位 Helper 与由 `.ico` 生成的 `electron.icns`）、linux 三种布局都用基础 exe 做过；macOS、Linux 用的是 Windows 上的替身二进制，没有在对应系统上运行。真实 Windows `dist/` 在新 exe 上组装过（见「最终」）。
- 步骤 4：第 5 节「实测结果」表已写；新 exe 上的行见「最终」。
- 步骤 5：`docs/electron/replace-installed-app.md`（路径 C 在 packager 产出的 win32 应用上验证过）、`.github/workflows/electron-release.yml`（YAML 能解析，没有运行；`npm publish --dry-run` 只在 CI 里）、路径 B 对本地 `127.0.0.1` 镜像的实测（URL 与 `SHASUMS256.txt` 格式见第 5 节表中 `@electron/get` 一行）。
- 手工清单补充：用 electron-builder 装好安装包后启动应用（没有运行安装程序）；macOS 上 `electron-builder --mac`、签名与公证；P41 L1 示例应用上的路径 C。

- 许可：用户定为 MIT OR Apache-2.0（plan 分支 86c537347 加了根目录的 `LICENSE-MIT`、`LICENSE-APACHE`）。两个 npm 包的 `license` 字段、随包的两份文本、`dist/` 里的 `LICENSE`/`LICENSE-MIT`/`LICENSE-APACHE` 已按此更新；官方 electron.d.ts 与 cli.js 的 MIT 声明保留在 `LICENSE`。GPUI 的清单与官方 Electron 的等价（见第 6 节），不再有待决事项。

### 检查点 3（`.asar` 参数与拖放）

- `electron <file.asar>` 与 `electron <file.asar>\sub` 把归档当文件夹运行（`launcher::target_of` 经 `verve-asar` 的 overlay 看路径；观测与错误见第 12.1 节）。`package.json` 解析不了的文件夹或归档现在报 `Unable to parse …`（文件夹原先悄悄忽略）。名为 `.asar` 却不是归档的文件仍按脚本处理（Electron 的 `fs` 如此）。单元测试在 `launcher.rs`，无头测试 `hello_packed_in_an_asar_runs_as_the_folder_does` 用 `tests/electron/packed/hello.asar`（`asar-pack.mjs` 打的）。以这种方式起的归档不校验文件摘要。
- 默认应用的拖放：Electron 39.8.10 的默认应用没有（第 12.2 节），所以是 Verve 的增补：欢迎页（仅它，带 `nodeIntegration`）的脚本在收到 `.asar`/文件夹/`package.json` 时（检查点 7 起）经 IPC 请主进程 `spawn(process.execPath, [路径])`，1.5 秒内失败就把 stderr 显示在页面上，否则关闭窗口。**先前写的「无头壳不能合成带路径的系统拖放」不对**：`HeadlessShell::drag_enter`/`drop_at` 能拖真实路径，检查点 4 补了自动化测试（`crates/verve-gpui/tests/welcome_drop.rs`）；只剩「活过 1.5 秒的真应用把窗口关掉」这一路要人工看。


### 最终（新 release exe 上的实测与手工项）

- **新 exe**（`build.rs` 嵌入资源、fuse 段，38,319,616 字节，比基础 exe 多 19,968 字节，在 120 KB 之内）：第 5 节的 rcedit、fuse 翻转、完整性三行已补全（见表）。真实的 Windows `dist/` 用 `assemble-dist.mjs` 对它组装过：`electron.exe`、`resources/default_app.asar`、`version`、`LICENSE*`、`LICENSES.chromium.html`、`locales/en-US.pak`；builder（`electronDist`）、`@electron/packager`、forge 都吃它并产出能启动的应用。
- **手工项里已无人值守检查的**：
  - 属性页：`FileDescription`/`ProductName` = `Electron`，`CompanyName` = `Verve`，`OriginalFilename` = `electron.exe`，版本 `39.2.0`，`LegalCopyright` = `Copyright (C) Verve contributors`；用 `ExtractAssociatedIcon` 取出的 32×32 图标是蓝紫底的白色 V，欢迎页窗口的标题栏也显示它。
  - 启动不弹控制台：用 `Start-Process`（带临时 profile 的环境）起 `electron.exe`，进程没有子进程、没有 conhost，可见窗口只有一个（欢迎页，标题 `Electron`，截图里有「拖入 `.asar`」的提示）。没有用 `explorer.exe` 启动，因为那样用的是用户真实的 `%APPDATA%`。
  - Ctrl+C：在隐藏的新控制台里起 `node cli.js .`，用 `AttachConsole` + `GenerateConsoleCtrlEvent(CTRL_C_EVENT)` 真发 Ctrl+C：`cli.js` 转发 `SIGINT`，Verve 子进程结束，`cli.js` 打印 `<exe> exited with signal SIGINT`，三个进程都不在了（辅助脚本 `ctrlc2.ps1`，没有用 `CTRL_BREAK_EVENT`，因为 `cli.js` 只处理 `SIGINT`/`SIGTERM`。那是控制台还没按官方的方式接上时的结果；检查点 5 在新的接法上重做了一遍：同样的输出，三个进程都不在了。）
- **仍留给人工**：NSIS 安装包的构建与安装后启动（没有运行任何安装程序）；macOS 上 `electron-builder --mac`、签名、公证、占位 Helper 在签名下的表现；P41 L1 示例应用上的路径 C；往欢迎页拖一个真能启动的应用（`.asar`、文件夹、`package.json` 各一次），看欢迎窗口在约 1.5 秒后关闭、应用的窗口留着（坏路径的两种已有自动化测试）；Explorer 里属性页的目测与双击。
- **未做**：逐提交检查（`git rebase --exec`）因耗时留给总控；其余检查：`cargo clippy --workspace --all-targets -- -D warnings` 干净，两组 `cargo check` 干净。
- 备注：`EnableCookieEncryption`、`GrantFileProtocolExtraPrivileges` 没有接线（见检查点 1）；`longPathAware` 不需要（见第 6 节）；许可 MIT OR Apache-2.0。

### 检查点 4（复审后的修复）

复审的 5 条必改和大部分建议改都做了；契约先改（第 1.1、6、7、12 节，P10、P11 的文档，`replace-installed-app.md`），代码在后。历史也整理过：提交标题不再声称嵌清单，清单的决定提前到嵌资源的提交之前，许可那一提交把脚本改动和文本分开。

**必改**

1. **`--verve-skip-asar-integrity` 删除。** 该 fuse 关着时本来就什么也不校验，开着时这个开关只能把它从命令行关掉，Electron 没有这样的开关。P10 保留开关的列表、P10 与 P11 对 `AsarOptions` 的说明、第 7、9 节和替换指南都改了。测试：`launcher::tests::a_tampered_archive_is_refused_with_or_without_the_old_skip_switch`。
2. **完整性覆盖 Electron 覆盖的范围。** 先读了 Electron v39.2.0 的 `archive.cc`、`archive_win.cc`、`asar_util.cc`（第 7 节「校验的范围」逐条写了）：头哈希是对被解析的那段字节算的；每个在 exe 目录之下的归档都查记录，没有记录是 FATAL；记录项要 `file`、`sha256`、`value` 齐全，不齐的被跳过；头校验过的归档里每个打包文件都必须有完整的 `integrity`（`algorithm` 为 `"SHA256"`，`hash`，`blockSize > 0`，`blocks`），否则 FATAL（先前放行）。实现在 `verve-asar`（P11，独立提交）：`Archive::open` 在被解析的 JSON 缓冲上算哈希并保存，`header_hash()` 返回它，不再读第二遍；`AsarOptions::header_check` 在解析之前被问一次；`AsarOverlay::open` 让启动器在 Hub 建起之前用同一次打开检查 `app.asar`。`verve-electron` 的 `integrity::header_check` 判断归档是否在 exe 目录之下（原路径或真实路径，大小写、`..` 不分），在则查记录并让该归档成为受校验的。测试：`verve-asar` 里的 `an_archive_replaced_after_it_was_opened_is_not_read_as_the_new_one`、`an_overlay_asks_the_header_check_about_every_archive_it_opens`、`a_packed_file_of_a_validated_archive_without_a_complete_digest_is_a_failure`；`verve-electron` 里 `integrity::tests::every_archive_below_the_executables_folder_is_checked_and_one_outside_is_not` 等。
3. **被拖放启动的应用不会因自己的输出崩溃。** 起因两个，都修了：主进程 console 的 sink 与 `verve-electron` 里其余运行期 `eprintln!`/`println!` 改成忽略写错误的 `log::stderr!`/`log::stdout!`；欢迎页给被起的进程一个临时文件作 stderr（`VERVE_STDERR_FILE`，进程自己 `log::redirect_stderr`，之后从环境里删掉），不是随欢迎页消失的管道。Verve 的 `child_process` 只能继承 0 到 2 号描述符，传不了打开的文件，所以由被起的进程自己打开文件（`kernel` 不动，P41 在改进程绑定）。测试：`log::tests::a_line_to_a_pipe_nobody_reads_is_dropped_not_a_panic`、`standard_error_can_be_pointed_at_a_file`（Windows），和 `verve-gpui/tests/welcome_drop.rs`。
4. **`install.js` 在 Rosetta 下**只有 `@verve/electron-darwin-arm64` 能解析才用 arm64，否则退回 x64 包。别的平台没有这样成对的情形（Windows 上 arm64 的 x64 Node 的 `process.arch` 就是 `x64`）。**没有在 macOS 上运行**，只做了语法检查与在 Windows 上走通安装。
5. **控制台的接法与官方一致。** 先在 Electron 39.8.10 上探了（第 6 节的表：终端、终端加 `ELECTRON_NO_ATTACH_CONSOLE`、文件、管道），再照做：`main` 开头 `attach_parent_console()`，除非设了 `ELECTRON_NO_ATTACH_CONSOLE`（`launcher::attaches_console`，有单测）。**这一步发现复审里「只填空着的句柄」的说法不对**：`AttachConsole` 本身会把标准句柄换成控制台的，调试构建在 `> out.txt 2>&1` 和管道下把输出写到了终端而文件是空的。`attach_parent_console` 现在在附着之前读句柄、之后把已打开的放回去。四种形态在调试构建上与 Electron 一致。

**建议改**

- 欢迎页拖放的自动化测试（`verve-gpui/tests/welcome_drop.rs`）：真欢迎页、真 `electron` 二进制、拖一个不是应用的文件夹和一个解析不了的 `package.json`，断言页面上写的是启动器的话；同时证明 `data:` 页上 `require` 可用。**没有运行**（不允许 `cargo test`），只编译过。
- 拖一个坏的 `.asar` 到 `electron.exe` 上：显示 Electron 的错误框（第 12.1 节）。探了 39.8.10：`dialog.showErrorBox('Error launching app', 消息)`，Windows 上是任务对话框，标题 `Error`。Verve 用系统 MessageBox，标题 `Error`，正文是 `Error launching app`、空行、消息；`--headless`、`VERVE_NO_SYSTEM_DIALOGS` 或由欢迎页启动时不弹。在调试构建上看过框（UIA 读到标题与文字）。
- 没有摘要的文件按 Electron 处理（见必改 2）。
- CI：`macos-13` 换成 `macos-14` 加 Rosetta（与 `macos-jit.yml` 一样）；加了 JIT 探针、`release_exe.rs`（每个目标，`VERVE_RELEASE_EXE`）、对整个 `Electron.app` 签名（先 Helper）；`permissions: contents: read`；`inputs.build` 只经环境变量进 shell 并检查是正整数；去掉没人读的 `VERVE_BUILD_COMMIT`。YAML 能解析；**一项也没有运行**，包括占位 Helper（shell 脚本，不是 Mach-O）能否被 `codesign` 接受。
- `forget_ignored_env` 是 `unsafe fn`（`main` 持有 `unsafe` 块）。
- `engines.node` 是 `>= 16.7.0`；替换指南的 rcedit 一步写成 `node_modules\rcedit\bin\rcedit-x64.exe`；`electron.rc` 的注释改成真话，并加了测试（`release_exe.rs` 里的 `the_resource_script_names_the_electron_version_the_runtime_reports`）核对它的版本号；`fuses.rs` 的注释改了。
- 小项：默认应用 `package.json` 去掉 `main`；`assemble-dist.mjs` 不再清空不是 `dist/` 的目录；`isInstalled` 不再因为工具改了 `dist/electron.exe`（翻 fuse、rcedit）而重新复制；欢迎页的脚本对「以 0 退出」和「被信号结束」也说一声；`LICENSE` 说清 `cli.js` 是官方原文。

**没有做**

- `bash scripts/linux-check.sh`：不允许在这里跑。`integrity.rs`、`fuses.rs`、`electron.rs` 里 `cfg` 的 Linux/macOS 分支以及新加的 `log::redirect_stderr`（Unix 用 `libc::dup2`，`libc` 是 `verve-electron` 在 Unix 上新增的依赖边，包本身已在 `Cargo.lock` 里）没有编译过。
- 欢迎页的 `will-navigate` 防护：没有页面会导航，且欢迎页只能被默认应用打开；留作 Electron 安全清单的后续。
- `tests/electron/packed/hello.asar` 与 `apps/hello` 的一致性检查：没做（需要在 Rust 里读 asar 并比对两个目录，与本包无关的收益）。
- 体积门禁仍用 `wc -c`：`scripts/size-report.sh` 只构建根包，不量 `electron`。
- 提交历史里 `test(gpui)` 单独成提交的 19007bda1（原）没有并回它的三个功能提交：复审说「改写或并入」，改写会与后面的提交冲突，保留。
- P11 的 `unpacked_path`（头里写成 `C:` 前缀的条目会替换基路径）不在 P40 范围，没动。

**观测（Electron 39.8.10，Windows）**：控制台的四种形态（第 6 节）；错误框是任务对话框，标题 `Error`，大字 `Error launching app`；`package.json` 解析错误的原因是 V8 的（`Expected double-quoted property name in JSON at position 18 …`），Verve 的是 serde_json 的（`EOF while parsing a value …`），消息里「原因」一段不同，前面的 `Unable to parse <路径>` 相同。

### 检查点 5（第二次复审后）

- **N1（安全）**：不能以归档打开的 `app.asar` 不再被当文件夹从磁盘读。打包应用的 `app.asar` 在 `OnlyLoadAppFromAsar` 或完整性 fuse 下必须成功以归档打开（`AsarOverlay::open` 失败则 `Unable to find a valid app`，完整性拒绝则 `FATAL: …`）；有头校验时，exe 目录之下以 `.asar` 结尾的名字是目录或打不开，也以无哈希问一次宿主并被拒；归档按真实路径缓存，别的写法拿到同一个已检查的 `Archive`；macOS 的 `resources` 是 `Contents/Resources`。契约先改（第 7 节，P11）。测试：`verve-asar` 的 `a_folder_named_like_an_archive_…`、`an_archive_that_cannot_be_opened_…`（Windows，共享模式 0）、`another_spelling_of_an_opened_archive_…`；`verve-electron` 的 `packaged::an_app_asar_that_is_a_folder_is_not_read_from_the_disk`、`an_app_asar_nobody_can_open_…`（Windows）、`integrity::tests::a_name_below_the_folder_that_is_no_archive_is_refused`。
- **N2**：bad53bd93 现在能编译整个工作区；之后每个提交都 `cargo check` 过 `verve-asar`、`verve-electron`、`verve-gpui`（逐提交跑过）。
- **N3**：只给 Windows/macOS 测试用的辅助都按同样的 `cfg` 门控；launcher 的测试挪到 `launcher/tests.rs`（文件超过 1500 行）。**Linux 的 clippy 没有跑**（`linux-check.sh` 不允许在这里跑）。
- **S1**：页面用 `wx` 建出空文件；子进程只在文件在临时目录、名字是 `verve-start-<父进程号>-<数字>.log`、已存在且为空且是普通文件时用它，打开时不新建、不截断、不跟随链接（`O_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT` 加属性检查）。父进程号在 Windows 上由 Toolhelp 快照取，Unix 上 `getppid`。实测：页面命名的文件被用，别的进程号或非空文件不被用。
- **S2/S4**：控制台接法完全照 `RouteStdioToConsole`：stdout 或 stderr 已有效就什么也不做；否则 `AttachConsole`，`CONOUT$` 以读写打开，并把有效的 stdin 放回。实测（调试构建）：终端、终端加 `ELECTRON_NO_ATTACH_CONSOLE`、文件、管道四种与前相同；`console.log('你好é')` 在控制台里字符正确（官方 39.8.10 在同样的控制台里是乱码，因为它把 UTF-8 字节当 ANSI 写）；`ELECTRON_RUN_AS_NODE=1` 下 `echo x | electron script.js` 读到管道 stdin；`npx electron .`（`ELECTRON_OVERRIDE_DIST_PATH`）下真发 Ctrl+C，`cli.js` 打印 `exited with signal SIGINT`，三个进程都结束。
- **S3**：macOS 的集成测试夹具按 bundle 布局（`X.app/Contents/MacOS/electron`，`Contents/Resources/app.asar`）；macOS 上没有跑。
- **S5**：其余运行期 `eprint!`/`eprintln!`（`shell.beep`、headless 的两处、`verve-gpui` 的七处）改成不 panic 的写法；`log::tests::no_runtime_line_of_this_crate_uses_a_print_macro_that_panics` 扫源码，退回去就失败。
- **S6**：两个改写 stderr 句柄的测试用同一把锁；管道那个在 libtest 的捕获下看不出 `eprintln!`，由上面的源码测试补。
- **S7**：P11 的契约改了（公开面、头校验钩子、没有摘要的文件、打不开的名字）。
- 没做：复审的 NIT 里 `names()` 对 `\\.\C:`、UNC 前缀的规整，`lookup` 与 Electron 在重复记录上的先后，`Integrity.blocks` 的元素类型，`start_logging` 在 `ELECTRON_NO_ATTACH_CONSOLE` 下仍接（它是显式要日志），`macOS`/`Linux` 上的错误框（`os/other.rs` 仍是空操作，第 12.1 节写的是 Windows）。

### 检查点 6（第三次复审后）

- **M1**：归档的真实路径在打开之前取一次（`Archive::open_real`，覆盖层用它的槽位键），打开后核对打开的文件就是该路径上的文件（Windows 的 `GetFileInformationByHandle`：卷序列号加文件索引；Unix 的 `dev`/`ino`），不一致就不是归档；真实路径本身记入 `spellings`，ES 模块加载器走它时从缓存回答。测试：`an_archive_whose_real_path_is_another_file_than_the_one_opened_is_refused`、`the_real_path_of_an_opened_archive_is_answered_from_the_cache`（Windows，junction）。
- **M2**：`header_check_with` 启动时把 assets 目录再取一份真实路径，名字本身、名字自己的位置（真实目录加文件名）、真实路径三者任一在其下就算在 exe 目录之下。测试：`an_executable_started_through_a_junction_is_still_the_folder_of_its_archives`（Windows，junction）。
- **S1**：校验的宿主下，exe 目录之下不存在的 `.asar` 名答 `NotFound`，不交给磁盘（`a_missing_archive_name_is_not_found_and_not_left_to_the_disk_where_the_host_validates`）。
- **S2**：目录、打不开的名字现在是 `Invalid package`（应用能捕获），不是会结束进程的完整性 FATAL；启动时仍是 `Unable to find a valid app`。
- **S3**：`VERVE_STDERR_FILE` 的文件还必须只有一个链接（`nNumberOfLinks`/`st_nlink`，在打开的句柄上查，所以查的就是写的那个文件）；测试在 `log::tests::only_an_existing_empty_plain_file_takes_standard_error`。页面对 `EEXIST` 说出错误，不停在「Starting …」。**接受的残余**：以管理员身份（UAC）启动的进程的环境来自 `HKCU\Environment`，父进程号也是已知的，所以 pid 与临时目录的检查拦不住它；剩下的影响是把应用的 stderr 追加到一个已存在、为空、只有一个链接的普通文件上，打开时不新建、不截断、不跟随最后一级链接。目录里被 junction 换掉的竞态（检查与打开之间）也接受。
- 没有运行任何测试（只编译）；Linux/macOS 的分支没有编译过。

### 检查点 7（中心运行之后）

- **挂起**：`AsarOverlay::slot` 在 `if let` 的头里取了 `slots()` 的锁，体里又取一次，自己等自己（`another_spelling_of_an_opened_archive_…` 因此挂了 45 分钟）。锁只取一次。凡是占着文件（共享模式 0）或建 junction 的测试都放在看门狗（`bounded`，20 秒）下，超时就失败，不再卡住整个运行。
- **占着文件的测试**：`an_app_asar_nobody_can_open_…` 先取记录、再占文件。
- **夹具**：`pack_asar` 像 `@electron/asar` 一样给每个文件写完整的 `integrity`（SHA256、hash、blockSize、blocks）；受校验的归档里没有它的打包文件在 Electron 里同样失败。
- **拖放根本没通**：页面的领域没有 `child_process`，每次拖放都是 `ENOSYS`。现在页面只经 IPC（`verve:start-app`）把路径交给主进程脚本（`launcher::welcome_main_script`），由它校验、建 stderr 文件、起进程并把结果回给页面；主进程被授予 `child_process`（先前 `Permissions::all()` 不含它，Electron 应用的主进程因此也起不了程序）。在调试构建上用一个无头应用载入同一份主进程脚本、从页面 `invoke` 过：回的是启动器自己的 `Unable to find Electron app at <文件夹>`。`welcome_drop.rs` 现在在主进程里设 `process.execPath`。**这个测试本身仍没有运行**（不允许 `cargo test`）。
