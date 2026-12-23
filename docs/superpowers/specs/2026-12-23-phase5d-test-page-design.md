# 第五阶段 5d 设计：测试页

日期：2026-12-23　状态：已确认

主设计：`2026-12-21-cantabox-gui-design.md`（§9、§12）。标记：**[定]** 用户确认过的；**[提]** 我补的，可以改；**[验]** 实测过的。

## 1. 页面 [定]

侧栏“日志”和“设置”之间加“测试”，两组：

- **网站延迟**：每行名称、域名、结果、删除；下面一行名称、网址、“添加”。“全部测试”，单行可重测。
- **解锁检测**：六项各一行。“全部检测”，单行可重测。

## 2. 请求 [定]

- 窗口进程自己发，经 `127.0.0.1:<混合端口>`，和平时的应用一样按当前模式、规则走。不经托盘。
- 内核没运行时按钮置灰。
- 只在点按钮时发，打开页面不自动测。结果不保存；切换订阅清空，换节点、模式不清（要重测自己点）。
- 证书照常校验（Verge Rev 关掉了校验，这里不关）**[提]**。UA 用桌面 Chrome 的。

## 3. 网站延迟

- 缺省四项：Apple、GitHub、Google、YouTube **[定]**。
- 计时：新建连接、发 `GET`、收到响应头为止；不跟重定向，任何状态码都算通；10 秒超时 **[提]**。里面有建连和 TLS 握手，所以比代理页的测速值大得多。
- 可加可删 **[定]**。名称不重复、最长 40 个字符；网址只收 `http`、`https`；最多 20 条；删光了不自动补回。
- 存在设置文件 `test_sites`，经托盘写入；随备份导出，恢复时按同一套规则校验。

## 4. 解锁检测

六项 **[定]**。结果四种：可用（带地区）、仅自制剧（只有 Netflix）、不可用（认得出地区时带上）、检测失败。**应答认不出来就是检测失败**，不猜成可用或不可用。

判定方法移植自 Clash Verge Rev（GPL-3.0，`crates/clash-verge-media-unlock`，提交 903451e6fc9a）。

| 项目 | 请求 | 可用 | 不可用 | 地区取自 |
|---|---|---|---|---|
| Netflix | `netflix.com/title/81280792`、`/70143836`（两部非自制剧） | 任一 200 且页面里认得出 `requestCountry`（拦截页之类的 200 不算） | 任一 403 | 页面的 `requestCountry.id` |
| Disney+ | 注册设备 → 换令牌 → GraphQL，另取首页 | `inSupportedLocation` 为真（地区是 JP 直接算可用） | 被 403；首页跳到 preview/unavailable；`inSupportedLocation` 为假 | GraphQL 的 `countryCode` |
| YouTube Premium | `youtube.com/premium?hl=en` | 页面有 Premium 的内容 | 页面说本国/本地区不可用 | 页面的 `GL` |
| ChatGPT | `api.openai.com/compliance/cookie_requirements` | 200 且有 `cookie_consent_required` | 应答含 `unsupported_country` | `chat.openai.com/cdn-cgi/trace` |
| Claude | `claude.ai/cdn-cgi/trace` | 地区不在受限名单 | 在名单里 | `loc=` |
| Gemini | `gemini.google.com` | 页面里认出地区码且不在名单 | 在名单里 | 页面里的三位地区码 |

- Netflix 两部都 404 = 仅自制剧。
- Claude 只是按出口地区推断，不代表账号或页面真能打开。
- Disney+ 要用它网页客户端公开的密钥换令牌，是六项里最容易失效的。

和 Verge Rev 不一样的地方：

- Netflix 不用 `fast.com` 接口：2026-12-23 实测出口在加拿大时它回 `US`（测速节点的位置）**[验]**。Verge Rev 拿到它的应答就判可用、不再看剧集页。
- ChatGPT：Verge Rev 只要有应答且不含 `unsupported_country` 就算可用；这里要求认得出的应答。
- Disney+：去掉“GraphQL 失败时从首页找到地区就算可用”的兜底；首页请求失败算检测失败，不算不可用。

2026-12-23 用 curl 探过六项的接口，出口在加拿大时应答都与上表一致 **[验]**。受限地区的应答没有实测，照源码。

## 5. 代码

- `src/probe.rs`：发请求、计时、六项判定（判定与发请求分开，判定是纯函数）。
- `src/ui/testpage.rs`、`ui/testpage.slint`：接线与画面。
- 改：`store`、`engine`、`ipc`、`backup`、`bridge.slint`、`window.slint`。不加依赖。

## 6. 测试

- 判定用假应答做表驱动单测；发请求、计时对本机假代理测。
- 网站列表的校验表驱动；旧设置文件缺省四项、删光后保持为空。
- macOS 上对真实网站跑一遍，量一次窗口内存。Windows、Linux 只做编译检查。

## 7. 不做

图标、拖拽排序、编辑（删了重加）、定时自动测、历史记录。
