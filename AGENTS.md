# Verve 浏览器性能复测

每轮浏览器性能复测都包含未登录的 [GitHub 公开首页](https://github.com/)。
它同时覆盖大量 CSS 规则、DOM 操作和加载后的动画。保留本轮功能对应的专项用例。

从仓库根目录运行 `python -B scripts/browser-bench/github_home.py`。
按[复测说明](scripts/browser-bench/README.md)保留基线和对照结果。
首次访问与同一进程的重复访问分开报告，同时使用同一份离线样本复核引擎。
网络不可用时先跑离线部分，明确记录缺少的联网结果。
不要用联网单轮波动判断引擎退化。定位到引擎的问题应在相应底层模块修复并复测。

# 浏览器窗口测试

日常优先用 Rune 直接截取整窗。运行 `cargo browser-window --demo --cpu --snap target/window.png`
可等待网页首帧并保存截图。需要交互时优先使用 Rune 脚本和控件键，
通过 `scripts/test.ps1 browser window` 或 `bash scripts/test.sh browser window` 执行。
涉及 GPUI 专有控件和平台行为时，保留对应的 GPUI 或原生窗口测试。
