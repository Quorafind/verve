# 辅助测试归档

这些工具用于复查特定桌面应用和第三方模块，保留原始测试与样例。以下命令从仓库根目录运行。

- `electron-bench/` 包含 Electron 启动、内存、IPC、滚动和 Obsidian 测量工具。参数及基线见 [Electron 性能说明](../../docs/electron/perf.md)。
- `pwsh -File scripts/temporary/verify-napi-packages.ps1` 或 `bash scripts/temporary/verify-napi-packages.sh` 离线核对 N-API 导出符号。指定本地模块目录和运行时后可检查第三方包。

浏览器兼容性和性能复测仍使用 [WPT](../wpt/) 和 [浏览器基准](../browser-bench/README.md)。模块测试入口见 [测试指南](../../docs/testing.md)。
