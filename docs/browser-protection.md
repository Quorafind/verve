# Verve 网站防护与本地规则包

在 **Settings → Protection** 里可分别打开 **Block ads** 和 **Block trackers**。两项默认开启，针对内置名单中的第三方广告和统计请求。页面布局出现异常时，用 **Pause** 暂停当前主机的所有拦截，刷新网页后再试。点 **Resume** 恢复。暂停 `www.example.org` 不会影响 `shop.example.org`。

**Settings → Extensions → Import…** 可以导入[示例规则包](browser-protection-example.json)。导入时会保存一份独立副本，启用后对新请求生效。停用保留规则，**Remove** 仅从当前 Profile 移除副本。需要更新时，先移除旧版，再导入新版。

设置按 Profile 保存。使用同一 Profile 的多个空间共享规则和本次会话的拦截计数。计数器不存请求网址，每次拦截至多计一次，优先归入广告、追踪，再归入插件。预连接提示单独判断，不增加计数。切换 Profile 保存路径后，在新位置的 Profile 目录中读写 `protection.json`。内存窗口里的改动仅在本次会话有效。

## JSON 规则

使用 UTF-8 文件，写明版本 `1`、名称和至少一条规则。比如下面的规则只拦截从其他网站发往 `metrics.example.org` 及其子域、路径以 `/collect/` 开头的脚本和 XHR 请求。

```json
{
  "version": 1,
  "name": "Metrics",
  "rules": [
    {
      "domain": "metrics.example.org",
      "path_prefix": "/collect/",
      "types": ["script", "xhr"],
      "third_party": true
    }
  ]
}
```

- `domain` 必填。使用带点的 DNS 主机名或 IPv4 地址。国际化域名用 ASCII Punycode。省略协议和端口。
- `path_prefix` 可省略。使用以 `/` 开头、最长 256 个可打印 ASCII 字节的 URL 路径前缀，区分大小写。匹配时不含查询参数与锚点。空格、非 ASCII 字符使用 URL 百分号编码。
- `types` 可省略或留空数组，表示匹配所有子资源。支持 `subFrame`、`stylesheet`、`script`、`image`、`font`、`object`、`xhr`、`ping`、`cspReport`、`media`、`webSocket` 和 `other`。实际分类由引擎发起请求时给出。
- `third_party` 默认为 `false`，同时匹配本站和第三方。设为 `true` 时，依据顶层页面的可注册域判断第三方，使用 Verve 自带的公共后缀规则。没有 HTTP(S) 顶层站点时，外部网络请求视作第三方。
- `allow` 默认为 `false`。设为 `true` 时放行同一规则包的匹配项。排列顺序无关，一个包不能放行内置规则或其他包拦下的请求。

始终允许顶层文档导航。规则对接入浏览器过滤器的 HTTP(S) 与 WebSocket 请求生效，无法去除网页正文中直接嵌入的广告，也不会隐藏空白占位；页面元素可另用 Boosts 隐藏。

## 文本列表

支持纯域名、hosts 的本地阻断条目，以及 Adblock Plus 的整域阻断和放行语法。每行一条，空行和以 `!` 或 `#` 开头的注释会被忽略。文本包以文件名作为名称，匹配本站和第三方请求。

```text
! Sample list
analytics.example.org
0.0.0.0 ads.example.org
127.0.0.1 beacon.example.org
||widgets.example.org^
@@||static.widgets.example.org^
```

仅支持上述语法子集。整份列表含有无法识别的域名、通配符、额外选项、元素隐藏规则、脚本或未知 JSON 字段时，导入会失败并指明问题。规则包不能运行代码、读取页面、注入脚本或联网更新。Verve 目前不加载 Chrome 扩展。

## 容量与性能验证

单个文件最多 4 MiB、65,536 条规则。每个 Profile 最多 30 个包、合计 120,000 条规则、4,096 个暂停主机。名称为 1–80 个字符，不允许控制字符，英文名忽略大小写判重。配置文件最多 24 MiB。

导入及更新时先完整校验，再构建域名哈希表和压缩路径前缀树，整份索引原子切换。网页发请求时按目标域名的标签边界查询，使用位掩码合并各规则包的结果。关闭所有拦截后直接返回。查询过程不读文件、不执行正则表达式，也不逐条扫描规则包。

可在仓库根目录运行以下微基准。它输出各组重复测量的单次查询耗时中位数与第 90 百分位，以及 50,000 条域名规则和 10,000 条同域路径规则的解析及编译时间。测试使用已经解析好的地址，结果仅反映过滤器自身成本。

```powershell
cargo test -p verve-browser --release --lib protection::tests::profile_filter_hot_path -- --ignored --nocapture
```
