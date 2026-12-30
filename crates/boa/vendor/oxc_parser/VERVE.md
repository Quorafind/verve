# Verve 维护的 Oxc JavaScript 解析器

基于 [Oxc 0.146.0 的解析器源码](https://github.com/oxc-project/oxc/tree/0389c4010ef8298728f3e47fff8e2a9106d10045/crates/oxc_parser)，
保留 [上游 MIT 许可](LICENSE)。源码来自 Cargo 发行包。私有包名为 `verve_oxc_parser`。
仅 `boa_core/oxc-direct` 显式选择这一包，不替换工作区里其他工具依赖的原版 Oxc。

维护差异限于以下入口。

- [fragment.rs](src/fragment.rs) 从原文片段直接解析声明、表达式、箭头和方法。
  调用者须先对相同源文本做完整语义与语法检查。外层源码目标、严格模式和
  `new.target` 上下文由该入口恢复。验证根节点起点、种类和 EOF 终点。
- [seek.rs](src/seek.rs) 只在重建懒函数时接收可信的同源边界。
  [函数](src/js/function.rs)和[箭头](src/js/arrow.rs)的头部照常解析，
  [词法游标](src/lexer/mod.rs)按字节定位。试探解析[回退](src/cursor.rs)时撤销计数。
- [lib.rs](src/lib.rs) 将片段和普通程序接到同一套诊断、模块记录及错误处理流程。
  解析器的单实例约束不变。常规程序不传跳转表。
- Cargo 清单改成私有包，不注册上游示例二进制。保留文档内嵌的两个示例源文件。

升级时保持 Oxc AST、语义分析器与解析器版本一致，重新核对跳转边界和严格模式，
运行 [Web 集成测试](../../../verve/tests/oxc_web.rs)与[离线脚本对照](../../../../scripts/js-frontend/README.md)。
