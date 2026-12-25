# 7f 计划：收尾

日期：2026-12-25　设计：`specs/2026-12-24-phase7-verge-parity-design.md` §6　基线：`cf72c06`，504 通过、3 忽略

## 动手前查到的

**解锁检测**（2026-12-25 各站点用 curl 试了几次，出口：哔哩哔哩按分流规则走中国大陆，其余走加拿大）

| 站点 | 实际应答 | 参考实现会判成 |
|---|---|---|
| 哔哩哔哩 | 大陆那集 `code: 0`；港澳台那集 `code: -10403`、`message` 是“抱歉您所在地区不可观看！” | 对 |
| 巴哈姆特 | 403，Cloudflare 人机校验页（网页，不是 JSON） | 检测失败（碰巧对） |
| Prime Video | 200，页面里 `"currentTerritory":"CA"` | 对 |
| Spotify `country-selector` | 200，但落在“Page not found”：这个接口已经没了 | **解锁**（错） |
| Spotify `/premium/` | 跳到 `/ca-en/premium/`，页面里 `"basePageProps":{…"country":"CA"…}` | — |
| TikTok 首页、用户页 | 200，1462 字节的人机校验页 | **解锁**（错） |
| TikTok `cdn-cgi/trace` | 200，落在 404 页，里面的 `region` 是机房（`ALISG`） | 解锁，地区是错的 |
| TikTok `/explore` | 200，`"webapp.app-context":{…"region":"CA"…}` | — |

所以 Spotify 换成 `/premium/`，TikTok 换成 `/explore`。

巴哈姆特：参考实现的客户端开着 Cookie（`cookie_store(true)`），编号既在参数里也在 Cookie 里。这个出口过不了人机校验，分不清服务器看哪个，所以两样都带：`Request` 加一个可选的 `cookie`，`Page` 带回 `set-cookie`。别的请求不填，行为不变。

**主题**：Slint 1.19.1 里 `Palette.color-scheme` 写过之后和系统的绑定就断了。它原来绑的是样式库里的 `ColorSchemeSelector.color-scheme`，后面是整个进程共用的一个属性，写 `Palette` 不影响它，还能读。这个属性三个平台都有人喂：

- macOS：winit 观察窗口的 `effectiveAppearance`，变了发 `ThemeChanged`。应用自己 `setAppearance` 过以后它就是我们定的那个，不再跟系统，所以跟随时要设回 `nil`。
- Windows：`WM_SETTINGCHANGE`。标题栏由 winit 按系统的画，本来就跟着。
- Linux：Slint 听桌面门户的 `color-scheme`，**首次读到之前不建窗口**，所以也没有第一帧的问题。读不到时是 `unknown`。winit 自己在 X11 上给 `None`、Wayland 上只给设过的，不能用它。

**`free_port`**：先绑 0 号端口再放开。原以为是号被别的测试领走，量过不是：系统按顺序发号，转一圈要一万五千多个。真正的原因是子进程：从创建到换成新程序之前，它拿着父进程当时开着的全部套接字（“不传给子进程”的标记到换程序时才生效）。运行用过的程序不到 1 毫秒，运行刚复制出来的每次占满整个启动时间（6 到 59 毫秒）。全量测试里几十个线程同时在起子进程，刚放开的端口就还在别人手里。

**地理数据更新和服务**：`Engine::install_geo` 只要装着服务（包括“需要更新”）就重装，用的和“更新服务”是同一个安装函数。所以服务过期时更新一次地理数据，服务也就更新了。

**0.1.3 保存设置**：启动时不写设置文件，只有用户改设置时才写，那时会丢掉它不认识的 11 项（`close_on_switch`、`node_sort`、`auto_test_min`、`allow_lan`、`http_port`、`socks_port`、`proxy_guard`、`proxy_bypass`、`tray_speed`、`backup_every_h`、`auto_check`），再升回来就是缺省值。

## 任务

每个任务一次提交；先看着测试失败，再实现；收尾跑 `cargo test && cargo clippy --all-targets && cargo fmt`，动了平台代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

### 1. 测试用的端口不会被抢

- 文件：`src/kernel.rs`。
- 改：测试里的 `free_port` 从系统临时端口段之外按顺序发，一个号只发一次，也不在上面开套接字（开了就又会漏给子进程）；正式的那个不变，仍由 `os_port_is_free_for_udp_too` 测。
- 验证：全量测试连跑几十遍，看还有没有“address already in use”。

### 2. 订阅名里的怪字符

- 文件：`src/subscription.rs`、`src/store.rs`。
- `parse_title` 出来时清；清完是空的当作没有标题，退到文件名、域名。
- 已经存下的、备份带来的、用户自己填的：都要经 `Store::list_subs` 读出来才用得上，在那里清一次，清空了用域名。不改磁盘上的文件。
- 测试：两处各一张表（换行、反向排版字符、零宽字符、只有怪字符、正常的不变）。

### 3. 主题跟随系统

- 文件：`src/store.rs`（`THEMES`）、`src/engine.rs`、`src/backup.rs`、`ui/theme.slint`、`ui/window.slint`、`ui/settings.slint`、`ui/bridge.slint`、`src/ui/mod.rs`、`src/macos.rs`、译文。
- `Theme.light` 改成：选了亮色，或者选了跟随而系统是亮的；`unknown` 当暗色。`Palette` 用绑定跟着 `Theme.light`，不再等一拍。
- `theme-applied` 传选的是哪个；`macos::set_chrome` 跟随时设 `nil`。
- 测试：`theme × 系统外观` 的表，对着真的 `MainWindow` 画出来的底色和自带控件的颜色；备份、引擎放行 `system`，仍拒绝别的。
- 界面验证：在自己的进程里用临时代码改 `NSApp` 的外观（走的是同一条通知），不动系统的。看完还原。

### 4. 解锁检测补六行

- 文件：`src/probe.rs`、`src/ui/testpage.rs`、译文。
- 顺序：Netflix、Disney+、Prime Video、YouTube Premium、Spotify、TikTok、哔哩哔哩（大陆）、哔哩哔哩（港澳台）、巴哈姆特动画疯、ChatGPT、Claude、Gemini。
- 判定：

| 项目 | 可用 | 不可用 | 其余 |
|---|---|---|---|
| 哔哩哔哩 | `code` 为 0 且有 `result` | `code` 为 -10403 且 `message` 说的是地区（会员限制也用这个码） | 失败 |
| 巴哈姆特 | 令牌应答是 JSON 且有 `animeSn` | JSON 里的 `error` 说的是地区 | 失败 |
| Prime Video | 200、认得出两位的 `currentTerritory`、没有 `isServiceRestricted` | 有 `isServiceRestricted`（值是 `false` 的不算） | 失败 |
| Spotify | 200、`basePageProps` 里有两位的 `country` | 落在 `why-not-available`，或页面说本国不可用 | 失败 |
| TikTok | 200、`webapp.app-context` 里有两位的 `region`，不在没有服务的名单里 | 落在 `/notfound`；地区在名单里 | 失败 |

- 地区码：`check` 出口统一把关，两位字母（Gemini 三位）才留，别的不显示。
- 测试：表驱动，每项都有人机校验页、空页、5xx、改了版的页、JSON 缺字段、地区码不像；`cookie` 只在巴哈姆特那一步带。
- 并发：现在每项一个线程，互不等待；12 项同时最多 12 条连接，够用。每个请求限 15 秒，最慢的（Disney+，四步）最多一分钟，期间别的行照常出结果、能单独重测。不改。

### 5. Windows UWP 回环

- 文件：`src/windows.rs`、`src/platform.rs`、`ui/settings.slint`、`ui/bridge.slint`、`src/ui/settings.rs`、译文、`scripts/smoke-windows.ps1`。
- **按谁的应用**：提权的可能是另一个管理员。所以把托盘用户的 SID 传进去，从 `HKEY_USERS\<SID>_Classes\…\AppContainer\Mappings` 读这个用户的应用容器，按容器的 SID 放行，不按名字（按名字要在当前用户下查）。只收 `Moniker` 像应用商店包名的（`…_` 加 13 位发布者编号），不碰浏览器自己的沙箱。
- **怎么算成**：不看 `CheckNetIsolation` 每次的退出码，最后用 `-s` 列一遍对。一个都没有、有几个没成、取消授权，各有各的说法。
- **给“撤销”**：不给的话，用户只能自己开管理员命令行，而且那条命令要么一个个删，要么把所有程序的都清掉。脚本只差一个参数。
- 测试：照现有的（括号、ASCII、顺序、SID 不以明文出现、退出码）；冒烟脚本里真的建一个应用容器、放行、查、撤销、再查。

### 6. 真机清单

- 文件：`docs/superpowers/phase7/machine-checklist.md`。
- 按做的顺序重排，写给没读过报告的人看。每条留原来的编号（`7b-3` 这样），合并的写全，最后核对 49 条一条不少，再加上报告里漏的和 7f 的。
- 退回试验第一个做，用改小版本号的包；那时第七阶段的设置都还是缺省值，0.1.3 就算写了设置文件也丢不了东西。

### 7. 文档与截图

- README（特点、内存、截图）、主设计 §9、§12、第七阶段设计里剩下的 **[验]**/**[提]**、`CLAUDE.md`。
- 截图用 `dev-ui.sh` 的假订阅，按窗口号截，逐张看过。

### 8. 验收与报告

- 真站点：开发实例里每项跑几次。界面：中英文、亮暗、跟随、最小宽度、键盘。
- 内存：发布版、隔离的 HOME：托盘（网速关、开）、窗口（首页、测试页）、关窗后托盘。
- `docs/superpowers/phase7/report-7f.md`。

## 不做

- 解锁检测的“全部检测”限流、图标、历史记录。
- Windows 上选定暗色、亮色时的标题栏（4c 起就跟系统，没有机器看）。
- 本机不装 `pwsh`，PowerShell 语法由 CI 上的单测查。
