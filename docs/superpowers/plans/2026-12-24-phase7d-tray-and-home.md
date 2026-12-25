# 7d 托盘与首页：实现计划

**目标**：做完 `specs/2026-12-24-phase7-verge-parity-design.md` §4，不做别的阶段的东西。

**做法**：先设置项和“开着才读的行流”（网速和内核内存共用），再逐个加托盘的菜单项、图标、提示，然后首页两样。每个任务一次提交，先看测试失败再实现。

**涉及文件**：新增 `src/{follow,meter}.rs`、`src/ui/exitip.rs`、`assets/tray-{off,tun}.svg`（系统代理那张用应用图标） 和对应 PNG；改 `src/{tray,engine,ipc,store,guard,kernel,probe,platform,macos,sysproxy,deeplink,main}.rs`、`src/ui/{mod,live,settings,traffic}.rs`、`ui/{tray,bridge,home,settings}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、`packaging/icon.swift`、两份设计文档、`CLAUDE.md`、`docs/superpowers/phase7/`。

每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；动了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

## 动手前试出来的（2026-12-25，macOS，只听本机，试完即停）

| 问题 | 结果 |
|---|---|
| `/connections` 里的 `memory` | mihomo 恒为 0，读过 `/memory` 才更新一次；sing-box 是实时的。设计的前提不成立 |
| `GET /memory` | 两个内核都是每秒一行的流，第一行恒为 0。mihomo 给的是常驻内存（36.7 MB，和 `ps` 的 RSS 一样，`footprint` 是 19 MB），sing-box 给的是 Go 自报的在用内存（7 MB，RSS 44 MB） |
| 改 `title`、`icon`、`tooltip` 会不会重建菜单 | 看 Slint 1.19.1 源码不会：三样各有自己的跟踪器，只调对应的一个设置函数；菜单的跟踪器只看 `Menu {}` 里读到的属性。**这三样用的属性不能在 `Menu {}` 里读**。任务 3 再真的开着菜单看 |
| 菜单栏文字宽度 | 系统菜单栏字体里 `1` 比别的数字窄，空格更窄，同样字数差 20 多点。等宽字体 11 点、字数补齐后恒为 88.4 点 |
| Windows 的提示长度 | 最多 127 个 UTF-16 单元，超过的被截掉 |
| 两个查 IP 的网站（各问一次，只看字段名） | `api.ip.sb/geoip`：`ip` `country` `city` `isp` 都在顶层；`ipwho.is`：`success` `ip` `country` `city` 在顶层，运营商是 `connection.isp` |

由此定下的，写回设计文档：

- **放行清单加 `GET /memory`**。不加的话开着 TUN 时首页的内核内存是 403。它只读、只回一个数字。协议号仍是 6：这一版从来没有发布过。
- 内存流只在首页看得见时开着；连接数用连接页那份每秒一次的结果，不另发请求。那份轮询是 4b 定的（停在别的页也读，否则“已关闭”是空的），不改。
- 断开全部连中转一起断。原来以为主内核一断、中转里的会跟着断，任务 5 用真内核试出来不会：中转到服务器那一段要等对方先关，90 秒还在。
- 热重载等不到应答不算失败（任务 4 试出来的，见 `Api::reload`）：节点集、规则集第一次下载完之前 mihomo 不应答，新配置却一开始就换上了。原来 3 秒一到就当失败改回旧订阅，界面和内核对不上。
- 托盘动作的失败原因记在托盘里，显示在菜单第一行，直到下一次动作，最多一分钟。不写进引擎的 `error`：那个会让首页出“上次应用失败”的横幅，复制失败不是那回事。

---

### 任务 1：设置项 `tray_speed`

文件：`src/{store,engine,ipc,tray}.rs`、`src/ui/{mod,settings}.rs`、`ui/{bridge,settings}.slint`、译文

- [x] 测试：`store` 的旧文件用例加一条缺省关；`ipc` 的往返用例加 `Req::SetTraySpeed(true)` → `After::Changed`；`backup` 往返带得上。
- [x] 实现：`Settings.tray_speed: bool`（缺省 false）、`Engine::set_tray_speed`（走 `set_pref`）、`Status.tray_speed`；通用页签加一行开关，说明按平台不同（macOS “菜单栏图标旁边”，别的平台“鼠标停在托盘图标上时”）。
- [x] 提交 `feat: add a setting for speed in the tray`

### 任务 2：开着才读的行流

文件：新增 `src/follow.rs`；`src/{engine,kernel}.rs`

- [x] 测试 `follow::tests`（本机假服务器数连接数）：没开过一个连接都没有；开着时一行一行给；流断了先给一次“没有了”再重连；关掉后连接断开、不再给；关了又开只有一个在读；关掉之后迟到的结果 `Turn::valid` 是假。
- [x] 测试 `engine::tests::api_follows_the_kernel`：没起是 None；换端口重启后是新的；停了又是 None。
- [x] 实现：

```rust
/// 开着才读内核的一条行流，断了就重连
#[derive(Default)]
pub struct Follow { on: bool, turn: Arc<AtomicU64> }
/// 某一次打开的凭据：关掉之后，已经投递到界面线程的旧结果靠它丢掉
pub struct Turn { id: u64, now: Arc<AtomicU64> }
impl Follow {
    pub fn set<R: BufRead>(&mut self, on: bool,
        open: impl Fn() -> Option<R> + Send + 'static,
        show: impl Fn(&Turn, Option<String>) + Send + 'static);
}
```

- [x] 提交 `feat: follow a core stream only while something shows it`

### 任务 3：托盘网速

文件：新增 `src/meter.rs`；`src/{tray,macos,platform}.rs`、`ui/tray.slint`

- [x] 测试 `meter::tests::title_keeps_its_width`：0、9、1023、1024、99.9 MB、1023 MB、10 GB、最大值，字数都一样；上下行都在。`tip_speed` 给提示用的写法。
- [x] 实现：`traffic::{parse, speed}` 改成 `pub(crate)` 复用；`refresh` 里按 `Status.tray_speed` 开关 `Follow`；macOS 写 `title`，别的平台拼进提示；`macos::fix_title_font` 把自己那个状态栏按钮的字体换成等宽。
- [x] 真的看：开发实例开着网速，打开菜单放 10 秒，高亮停在一项上，菜单不闪、不关、不跳；关掉开关后 `lsof` 看不到到控制接口的常驻连接；切订阅、杀掉内核后自己接上。
- [x] 提交 `feat: show speed next to the tray icon`

### 任务 4：订阅子菜单

文件：`src/{tray,deeplink}.rs`、`ui/tray.slint`

- [x] 测试 `tray::tests::sub_items_cases`：名称去控制字符、限长、空名有代替；✓ 只在当前那个。
- [x] 测试 `tray::tests::latest_wins`：切换期间再点，中间的跳过，最后点的那个一定最后做；同一时刻只有一个在切。
- [x] 测试 `tray::tests::status_text_cases` 加：动作失败的原因显示在第一行，过了时限不再显示。
- [x] 测试 `engine::tests` 里真内核：切到自检不过的订阅，`status().active` 仍是原来的，`error` 有原因。（已有类似的就不重复写）
- [x] 实现：`clean_name` 改名 `clean(text, max)` 给别处用；刷新带序号，晚开始的先到时早的丢掉（否则 ✓ 会被旧状态盖回去）。
- [x] 提交 `feat: switch subscriptions from the tray`

### 任务 5：断开全部

文件：`src/{engine,tray}.rs`、`ui/tray.slint`

- [x] 测试 `engine::tests::close_all_*`（真内核）：mihomo 的 TCP 与 UDP；sing-box 当主内核；兼容模式下中转里的也没了；经服务里的过滤代理也断得掉（清单不许一次断全部）。内核没跑时报错。
- [x] 实现 `Engine::close_all`：`close_conns(&api, |_| true)`。
- [x] 提交 `feat: close all connections from the tray`

### 任务 6：复制代理环境变量

文件：`src/{sysproxy,platform,tray}.rs`、`ui/tray.slint`

- [x] 测试 `sysproxy::tests::proxy_env_cases`：Unix、PowerShell、CMD 三种写法的全文，三个变量都有，端口跟着变。
- [x] 测试 `platform::tests::copy_*`（Unix，用假命令，不碰真剪贴板）：没有第一个就试第二个；第一个报错退出也试第二个；命令退出后留在后台的不等它；一直不退出的也不等；标准输出、错误都接到 `/dev/null`；一个都没有就报错。
- [x] 实现：`pub enum Shell { Unix, PowerShell, Cmd }`、`pub fn proxy_env(Shell, u16) -> String`；`platform::copy_text(&str) -> Result<(), String>`。
- [x] 真的看：先整份存下剪贴板，点菜单项，读出来比对、放进 `sh` 里 `eval` 一遍，再放回。
- [x] 提交 `feat: copy proxy environment variables from the tray`

### 任务 7：状态图标与悬停提示

文件：`assets/tray-*.{svg,png}`、`packaging/icon.swift`、`src/tray.rs`、`ui/tray.slint`

- [x] 测试 `tray::tests::icon_cases`：没跑、都没开、系统代理、TUN、两个都开（TUN）、系统代理停手了（都没开）。
- [x] 测试 `tray::tests::tooltip_cases`：状态、节点；节点名里的控制字符去掉；最长时加上网速不超过 127 个 UTF-16 单元。
- [x] 测试 `tray::tests::icons_differ_without_color`：三张 PNG 缩到 16 像素取透明度和灰度，两两差得够多。
- [x] 实现：三张图；`Engine::groups` 一并给出当前节点（同一次请求）。
- [x] 真的看：临时环境变量轮流放三张图上菜单栏，深色、浅色各截一次，看完删掉临时代码。
- [x] 提交 `feat: show state in the tray icon and tooltip`

### 任务 8：首页的内核内存与连接数

文件：`src/{guard,kernel}.rs`、`src/ui/live.rs`、`ui/{bridge,home}.slint`、两份设计文档

- [x] 测试 `guard::tests::allowed_cases` 加 `GET /memory`，拒绝 `PUT /memory`、`GET /memory/x`。
- [x] 测试 `kernel::tests` 真内核：两个内核的 `/memory` 第二行起大于 0。
- [x] 测试 `live::tests::memory_text_cases`：0 和认不出的给空，别的按 MB。
- [x] 实现：500 毫秒的定时器里看“首页看得见”（页号、最小化、隐藏），据此开关 `Follow`；连接数从 `Shared.conns` 数。
- [x] 真的看：窗口进程到控制接口的常驻连接数，首页 → 别的页 → 首页 → 最小化 → 还原 → 隐藏，每一步数一次。
- [x] 提交 `feat: show core memory and connections on the home page`

### 任务 9：出口 IP

文件：`src/probe.rs`、新增 `src/ui/exitip.rs`、`ui/{bridge,home}.slint`

- [x] 测试 `probe::tests::exit_ip_cases`（表驱动，文档专用地址）：两家的正常应答；第一家失败、状态码不对、不是 JSON、IP 解析不了时问第二家；`success: false`；都不行给 None；字段缺了留空；控制字符和超长字段；IPv6。
- [x] 测试 `probe::tests` 真 HTTP（本机假代理）：超过上限的应答算失败；域名原样交给代理。
- [x] 测试 `ui::exitip::tests`：没查过不标；切节点、模式、订阅后标“可能已变”，切回去也还标；查的过程中切了，结果一出来就标；重查后清掉；同时只查一个。
- [x] 实现：窗口进程发，结果只在内存里。
- [x] 真的看：对真站点查一次，只核对格式，不留截图。
- [x] 提交 `feat: look up the exit IP on request`

### 任务 10：验收与报告

- [x] 界面：中英文、亮暗色、最小宽度、键盘。
- [x] 发布版量内存：托盘网速关、开，窗口在首页。
- [x] `machine-checklist.md`、`report-7d.md`、`CLAUDE.md`，提交 `docs: report phase 7d`。
