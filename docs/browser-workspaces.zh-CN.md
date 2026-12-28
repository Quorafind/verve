# Verve 浏览器使用指南

下文采用 Windows 快捷键。macOS 上多数操作可用 Cmd，切换标签时请使用 Ctrl+Tab。
英文名称与界面一致。
原来使用 Arc 的用户可先看[操作对照和差异](browser-arc-alignment.zh-CN.md)。

## 首次启动与独立试用

在 Windows 解压后双击 `verve-browser.exe`，使用默认资料目录。需要从第一次启动就用
自己的目录时，在程序所在目录打开 PowerShell，运行下方命令。请把示例路径改为你自己的目录，
以后用同一个启动参数访问这份资料。只想试用可以选第二条。

```powershell
.\verve-browser.exe --data-dir "D:\VerveData"
.\verve-browser.exe --in-memory
```

两种启动方式任选其一。内存模式不保存工作区、历史、手动快照或磁盘网页缓存。
普通模式下可在[存储设置](#保存位置历史和快照)里分别指定各类数据的位置。

## 设置与实验标签

按 **Ctrl+,** 或从侧栏左下角选择 **Library → Settings**，打开独立的 **Settings** 标签。
再次使用同一入口会回到当前空间、当前 Profile 上次打开的设置分区。
也可以按 **Ctrl+T** 输入下表地址。用 **Ctrl+L** 或 **Alt+D** 输入时，
则在当前标签内访问，可以用 **Alt+←/→** 后退和前进。

| 内置地址 | 常用操作 |
| --- | --- |
| `verve://settings` | 选择 DuckDuckGo、Google 或 Bing，调整自动归档、两种 Peek 手势和网页动效 |
| `verve://settings/protection` | 调整网站防护。从网页的盾牌进入时，可单独暂停或恢复该主机的防护 |
| `verve://settings/extensions` | 导入、管理当前 Profile 的本地拦截规则包 |
| `verve://settings/storage` | 设置保存位置、历史和站点数据 |
| `verve://flag` | 在独立的 **Experiments** 标签中试用新功能，也可输入 `verve://flags` 或在命令栏搜索 `>flags` |

标签支持分屏。点击设置内容后，用 **←/→** 切换分区，**↑/↓** 或
**Tab / Shift+Tab** 选择控件，**Enter** 或空格执行。**Ctrl+W** 或 **Ctrl+F4**
关闭未固定的设置标签，来源标签仍在当前空间时可直接返回。长按关闭键只关闭一个标签。
内部页不会写入网页访问历史。

实验默认关闭，切换后在当前工作区即时生效。**Reset all** 只关闭实验，
保留搜索引擎、归档时间等常规设置。内存模式退出后会丢弃更改。
也可在命令栏输入 `>recent tab switcher` 等实验名。首次按 **Enter** 会定位开关，
再次按 **Enter** 才切换状态。

- **Compact Favorites** 将收藏从默认每行三个改为每行四个，悬停可看全名。
- **Recent tab switcher** 按住 **Ctrl**，用 **Tab / Shift+Tab** 按最近使用顺序
  预选标签，松开 **Ctrl** 确认，**Esc** 取消。关闭时仍按侧栏顺序切换。
- **Reveal sidebar on hover** 收起侧栏后，把指针停在窗口左边缘即可临时展开。
  移开自动收起，网页宽度保持不变。

## 打开 GitHub 时更快看到正文

按 **Ctrl+T**，输入 `>motion`，选择 **Reduce motion on websites**。
保存正在编辑的内容后按 **Ctrl+R** 刷新。切换时不会自动重载现有标签。
设置对整个工作区的所有 Profile 生效，不改变 Windows 的设置。
要恢复原有动效，在同一位置选择 **Allow motion on websites** 并刷新。

这个选项会向网页声明 `prefers-reduced-motion: reduce`。
GitHub 公开首页会减少入场动画，其他网站的响应取决于各自实现。
查看[缩放与加载实测](browser-performance.zh-CN.md)了解网页收到尺寸、排版和加载各花了多久。
需要自己复测时，可按[命令与字段说明](browser-performance.md)对比两轮访问。

## 组织网页和账号

侧栏左下角的 **Library** 可查看历史、快照和归档，也可管理空间、Profile 和设置。
右下角的 **+** 可新建空间、文件夹、分屏或标签。

- **Ctrl+S** 收起或展开侧边栏。**Ctrl+T** 打开命令栏，**Ctrl+L** 编辑当前地址。
  输入 `@mail` 查本 Profile 的标签和收藏，`#work` 找空间，`>split` 找指令。
  用方向键或 Tab 选中，Enter 确认，Esc 退出。
- **Ctrl+Shift+C** 复制当前标签的网址。网址里内嵌的登录信息会被去掉。
- **Favorites** 用 **Ctrl+Shift+D** 添加。入口跨空间共享，各 Profile 单独打开。
  双击回到收藏地址。在已打开的收藏上点击右键可以改名。还没有收藏时，
  地址栏下方的三个入口分别用于查看历史、查看快照和添加收藏。
  将收藏拖进文件夹会移除它在所有空间中的共享收藏入口。
- **Pinned** 用 **Ctrl+D** 固定在当前空间。把标签拖到空间名上可固定在根层，
  拖到文件夹上可归入该目录。双击固定标签的标题改名，离开固定地址后点击左侧返回图标可以回到该地址。
  在右键菜单选择 **Replace pinned URL** 更新入口，选择 **Reset tab name** 恢复网页标题。
- **Today** 位于 **New Tab** 下方。把标签拖到 **New Tab** 行上可取消固定。
  默认在离开标签 24 小时后归档。点 **New Tab** 右侧的归档图标可改成 12 小时、7 天、30 天或 Never。
  可见、正在播放媒体或检测到编辑的标签会保留。**Ctrl+Shift+T** 找回已归档的地址。

### 文件夹

选择 **+ → New Folder** 或点击空间名旁的文件夹图标。也可右键标签，
选择 **Move to folder → New folder**，新建文件夹并把该标签固定到里面。
单击文件夹即可折叠或展开。折叠后仍能看到当前标签或分屏所在的路径，
打开 Peek 时也能找到来源页。

右键文件夹可以改名、选择 **Pin current tab here** 固定当前标签，
或用 **New subfolder** 新建子文件夹。含最外层在内，最多嵌套四层。
**Move folder to…** 可在当前空间内连同子目录一起移动。
选择 **Move to root** 可将子文件夹移回最外层。

### 空间、账号与主题

选择 **+ → New Space** 新建空间，默认使用独立的 Profile。
点击底部空间图标、在触控板上横滑或按 **Ctrl+Shift+←/→** 切换空间。
点空间名可查看全部空间，选择 **Rename space** 可改名。

要同时登录同一网站的两个账号，请使用不同的 Profile。
从 **Library → Profiles** 选择已有 Profile，可以让多个空间共享登录状态、
网站存储、历史、Boosts 和防护规则。切换 Profile 后，切回原账号即可找回原有标签。

点空间名旁的调色板即可预览六种配色，用 **Intensity** 调节毛玻璃背景的强度，
用 **Grain** 调节颗粒感。**Reset** 可预览默认主题。点 **Done** 或按 **Enter**
保存到当前空间，按 **Esc** 放弃本次预览。

## 分屏、预览和小窗

每个空间记住一组横向分屏，可并排显示 2 到 4 页。把侧栏标签直接拖到右侧网页，
停在网页的左半边或右半边，看到目标区域高亮后松手。已有分屏时，把标签拖到
指定分栏的左半边或右半边，新页面就会紧挨着该栏出现在高亮的一侧。
指针越过分栏中线时，高亮立即切换到另一侧。松手前布局不变。
分栏有足够宽度时，只有目标栏被一分为二。目标太窄时，其余分栏会让出部分宽度。

也可选择 **+ → Split View** 添加已打开的标签，或用 **+ → New Split Pane**
（**Ctrl+Shift+=**）新增分栏。在侧栏内，把标签拖到另一标签中部的左、右边缘
也能分屏。普通标签行的上下边缘仍用于排序。

分屏后，每个网页顶部默认不再显示单独的标题条。同组网页在侧栏占一行，
按网页从左到右的顺序等分，不显示常驻编号。
点其中一段即可聚焦对应网页，把它拖到另一段的左半边或右半边可调整分栏顺序。
宽度不足时，标题会省略中间部分，再窄时只显示图标，悬停可看标题。
收藏仍可从顶部快捷打开。
切到组外标签后，点击组内任意一段即可回到分屏。
从组外标签新建分屏会替换原有布局，原标签仍保持打开。

拖分隔线时，浏览器沿着新边界裁剪现有画面，松开时重新排版。
双击分隔线均分，拖动中按 **Esc** 取消。右键点击侧栏分屏行中对应网页的那一段，
选择 **Remove from split** 将该页移出分屏，或选择 **Exit split view**
解散整组。两种操作都会保留已打开的标签。

拖动窗口边缘时，可见的网页会持续收到尺寸变化。页面繁忙时，
连续等待处理的尺寸会合并到最新值。新布局返回前，旧画面会保留原来的底色，
此时无法点击旧画面或导出坐标。看到新布局后即可正常操作。

**Shift+点击**普通网页链接，或在固定页打开跨来源链接，可用 Peek 预览。
按 **Esc** 关闭，**Ctrl+O** 或 **Ctrl+Shift+Enter** 转为 Today 标签。
点 **Open in split** 可保留预览进度，放到来源网页的右侧。
**Ctrl+Shift+N** 打开 Little Verve，点 **Open in Verve** 在主窗口重新打开。
外部应用可调用 `verve-browser --external "https://example.org/"`。
浏览器不会自动修改系统默认应用。

## 保存位置、历史和快照

**Ctrl+,** 打开设置，进入 **Storage**。也可在命令栏查找 **Storage locations**。
用 **Choose…** 选择目录，**Copy** 复制路径，**Reset** 恢复默认位置。

| 设置项 | 作用 |
| --- | --- |
| Workspace | 工作区索引、空间和标签等设置 |
| All profiles | 各 Profile 的默认根目录 |
| This profile | 当前 Profile 的单独目录 |
| Browsing history | 按 Profile 保存的访问记录 |
| Snapshots | 快照索引、图片、坐标与元数据 |
| Web cache | 网页缓存 |

**目录变更重启后生效，原文件留在原处。** 更换 Workspace 后，先重启进入所选
工作区，再调整其余目录。Windows 默认数据根目录为 `%LOCALAPPDATA%\Verve\Browser`。
默认会话中的站点数据只保存在内存。若要跨重启保留持久 Cookie 和 localStorage，
在 Windows 为对应 Profile 开启 **Keep site data**，然后重启。
该设置使用当前 Windows 账号保护这些站点数据。工作区文件、历史、脚本和快照
不在加密范围内，请放在只有你能访问的位置。

- **Ctrl+H** 查当前 Profile 的 HTTP(S) 访问，重复访问、刷新和同页地址变更会分开记录。
  关闭 **Record browsing history** 会暂停所有 Profile 的记录，保留已有历史和手动快照。
- **Ctrl+Shift+S** 保存当前可见视口，**Ctrl+Shift+H** 离线查看。
  每份快照含 `page.png`、同一帧的 `elements.json` 和 `visit.json`，不保存运行中的脚本状态。

## 网页外观、插件与本地 AI

**Ctrl+Shift+B** 打开 Boosts，修改颜色、字体、字号和 CSS。
选 **Eraser** 后点选网页元素，再选 **Save Boost**。自定义 JavaScript
需要显式确认 **Trust & run**。脚本可读取网页内容，只运行你信任的代码。

在设置的 **Protection** 分别管理防广告和防追踪，可按站点暂停。
使用 **Extensions → Import…** 导入[本地声明式规则包](browser-protection.md)，
支持 JSON、hosts 与部分整域规则，暂不支持 Chrome 扩展。

从命令栏选择 **Copy page elements** 可一次性复制当前网页的绘制元素及坐标。
需要反复读取和点击时，按[本地控制示例](browser-automation.md)启用控制通道。
优先使用 `window_click` 原值，单位是窗口逻辑像素，无需另乘 DPI。
滚动、切换网页或分屏后重新读取。不可见的 DOM 节点、浏览器工具栏与画布内部图形
没有独立的绘制元素记录。控制文件包含授权凭据，请留在本机私有目录。
