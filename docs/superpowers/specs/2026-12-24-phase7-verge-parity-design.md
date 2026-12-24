# 第七阶段设计：补齐与 Clash Verge Rev 对照出的缺口

日期：2026-12-24　状态：已确认

主设计：`2026-12-21-cantabox-gui-design.md`。标记：**[定]** 用户确认过的；**[提]** 我补的，可以改；**[验]** 待验证。

对照对象是 Clash Verge Rev 2.6.1（提交 `bebdeb4`）的源码，没有运行过它。

## 0. 范围与规矩

| 阶段 | 内容 |
|---|---|
| 7a | 开发实例隔离、设置页分页签、断开旧连接、所有订阅自动更新、节点搜索排序与单节点测速、自动测速、规则集与节点集更新 |
| 7b | 系统代理跟随网络变化与防篡改、绕过名单、KDE、局域网连接、单独的 HTTP/SOCKS 端口 |
| 7c | 覆写文件（规则、节点、策略组、DNS、hosts、TUN 参数）、连接页“加规则”、`clash://` 导入 |
| 7d | 托盘（订阅、网速、状态图标、断开全部、复制环境变量）、首页（出口 IP、内核内存、连接数） |
| 7e | 本地定时备份、WebDAV、自动检查更新、应用内升级、地理数据更新 |
| 7f | 解锁检测补五类、主题跟随系统、Windows 的 UWP 回环、收尾 |

**不做 [定]**：外部控制接口与网页面板、Tailscale、代理链、端口转发、自定义 CSS、导航排序、更多语言、轻量模式、连接页的程序名、PAC。

**推翻的旧决定 [定]**

- 6c“应用内不下载、不安装”→ 7e 做应用内升级。
- 6a“地理数据应用内不单独下载”→ 7e 做更新按钮；装了 TUN 服务时每次要输管理员密码。
- 主设计 §2“DNS 覆写、定时备份、按订阅覆写不做”→ 7c、7e 做。PAC 仍不做。

**各阶段都要守的**

- 分支 `phase7-verge-parity`，工作树 `cantabox-gui-phase7`。只在本地提交，全部做完推送一次跑三平台 CI；不合并、不打标签、不发布。**[定]**
- 开发机上用户正用 CantaBox 开着 TUN 上网。各阶段只在隔离环境里验证；凡是要动真机的（系统代理、局域网、TUN 服务、默认链接处理程序、应用内升级），写进 `docs/superpowers/phase7/machine-checklist.md`，最后由用户在场过一遍，TUN 服务只重装一次。**[定]**
- `service::PROTO` 整个第七阶段只从 5 加到 6 一次：7a 加，7b 改 `harden` 时不再加（中间没有发布过）。
- 内存目标不变：关窗后托盘加服务 ≤ 50 MB，开窗后窗口 ≤ 150 MB。7a、7d、7f 结束时各量一次。
- 界面文字中英两份；自绘控件补 `accessible-role`、名称、键盘焦点。
- 设置文件的新字段都要有缺省值，旧文件照常能读；`backup::parse` 要校验新字段。

## 1. 7a：代理与更新

### 1.1 开发实例隔离（第一个任务，做完之前不许起开发实例）

`scripts/dev-ui.sh` 只隔离 `HOME`，系统服务的套接字是全机共用的：开发托盘启动时会把服务里在跑的内核当孤儿停掉，直接断用户的网。

- 环境变量 `CANTABOX_DEV=1`：`ServiceCfg` 指向数据目录里一个不存在的套接字，安装、卸载、更新服务直接报错；系统代理的 `ProxyFn` 换成只打一行 stderr、返回成功的空操作。`dev-ui.sh` 固定带上它。
- 单测：设了变量时服务状态是“未安装”，`set_system_proxy(true)` 不调用任何系统命令。

### 1.2 设置页分页签 [提]

现在一页到底，后面还要加二十来项。顶部加一排页签：通用（外观、语言、启动、热键）、网络（端口、测速、TUN 服务，7b 的系统代理与局域网）、规则（脚本，7c 的覆写）、备份（7e 扩充）、更新与关于（内核、应用、最终配置、数据目录）。只搬位置，行为不变。页签用现有连接页那套控件的样子。

### 1.3 断开旧连接 [定]

**实测**（2026-12-24，mihomo 1.19.35、sing-box 1.14.10）：切节点、切模式后已建立的连接照常走原节点，`/connections` 里的 `chains` 也不变。

- 设置 `close_on_switch`，缺省**开**。
- 切节点：断开 `chains` 里这个策略组的前一项不是新节点的连接。`chains` 从节点排到最外层的组，组的前一项就是连接建立时它选的那个（7a 实测，两个内核一样）；所以重选同一个节点什么都不断，切换后刚建的连接也不会误断。切模式：模式真的变了才断全部。
- 走现有的 `DELETE /connections/{id}`，放行清单里已有。断开失败不算切换失败。
- 托盘、窗口、热键都经引擎，所以只在 `Engine::select`、`Engine::set_mode` 里做。

### 1.4 所有订阅自动更新 [定]

现在 `Engine::tick` 只看当前订阅，而且在看护内核的同一个线程里拉取，拉取慢时看护也停。

- 到期的订阅全部更新，逐个串行。非当前订阅只存盘和检查内容形状，不应用。
- 拉取放到单独的线程，同时最多一个；看护不再等它。
- 失败按订阅各自记“10 分钟后再试”，一个坏订阅不影响别的。

### 1.5 代理页

- **搜索**：节点名包含即可，不分大小写，换组保留，关窗即清。
- **排序**：默认 / 延迟 / 名称，存进设置（`node_sort`）。延迟排序时超时与没测过的排最后。
- **单节点测速**：点节点卡片右侧的延迟文字，或键盘操作；测速中显示“…”。不改变选中的节点。
- 节点集里的节点不能用 `GET /proxies/{名}/delay`（实测 404），要走 `GET /providers/proxies/{集}/{名}/healthcheck?url=&timeout=`（7a 实测成立：成功回 `{"delay":毫秒}`，连不上 503，超时 504）。
- 节点集里的节点也不在 `GET /proxies` 的应答里，节点信息和延迟历史只在 `GET /providers/proxies` 里（7a 实测）。窗口和自动测速都读两份并起来的（`Api::nodes`）。
- **自动测速**：设置 `auto_test_min`，0 = 关（缺省），可选 5、15、30、60 分钟。由托盘定时测当前节点，结果进内核的历史，窗口照旧从那里读。

### 1.6 规则集与节点集

- 规则页列规则集，代理页列节点集：名称、条数、更新时间、“更新”，加“全部更新”。同一个组件用两次。没有就不显示入口；sing-box 的两个接口都返回空（实测），所以 sing-box 订阅看不到。
- `PUT /providers/proxies/{名}`、`PUT /providers/rules/{名}`，实测内联类型回 204；下载失败回 503，原因在正文的 `message` 里，会带上整条地址，显示前去掉。
- `/providers/proxies` 里每个写了 `proxies` 的组和 `default` 也各占一项，`vehicleType` 是 `Compatible`，要滤掉（7a 实测）。

### 1.7 放行清单与协议号

`guard::allowed` 加：`GET /proxies/{名}/delay`、`GET /providers/proxies`、`GET /providers/proxies/{集}/{名}/healthcheck`、`PUT /providers/proxies/{名}`、`PUT /providers/rules/{名}`（后两个请求体必须为空）。`PROTO` 加到 6，注释写明第 6 版包含 7b 的 `harden` 改动。主设计 §8 的清单同步改。

首页要的内核内存和连接数在 `/connections` 的应答里（两个内核都有 `memory`），不用新接口。

## 2. 7b：网络

### 2.1 系统代理

- **跟随网络变化**：一直开，没有开关。macOS 的系统代理按网络服务存，换到新插的网卡或新建的服务就没了。系统代理开着时，托盘每次 `tick` 用一次 `scutil` 读主服务和生效的代理；主服务变了且生效的不是我们，就重设。
- **防篡改** `proxy_guard`，缺省关：不看主服务变没变，只要生效的不是我们就重设。三个平台都做。
- **不和别人打架**：1 分钟内重设了 3 次还被改掉，停手并在状态里说明“系统代理被别的程序反复改掉”。用户再拨一次开关后重新计数。用户机器上同时装着 Clash Verge。
- **绕过名单** `proxy_bypass`：附加在缺省名单之后，缺省的（本机、私有网段）一直保留。逐条校验字符，不许带 `;`、引号、换行、控制字符。
- **KDE**：`XDG_CURRENT_DESKTOP` 含 `KDE` 时用 `kwriteconfig6`，没有再用 `kwriteconfig5`，写 `kioslaverc` 的 `Proxy Settings`，再经 D-Bus 通知重读。关的时候同样只关还指着我们的。命令作为参数注入，单测用假的。
- **Windows**：设完调 `InternetSetOption` 通知，免得部分程序要重开才生效（现有 `ponytail:` 欠账）。

### 2.2 局域网连接

- `allow_lan`，缺省关。开：mihomo `allow-lan: true`、`bind-address: "*"`；sing-box 的本地入站听 `0.0.0.0`。控制接口永远只听 `127.0.0.1`。
- 界面写明“同一网络里的设备都能用你的代理，没有密码”，并显示 `本机局域网地址:端口`。
- `harden` 只认布尔值 `allow-lan: true`，`bind-address` 由服务自己写，不照抄。订阅里的 `allow-lan`、`bind-address` 仍一律不算；`lan-allowed-ips`、`lan-disallowed-ips`、`skip-auth-prefixes` 加进 `STRIPPED`。
- **恢复备份不改这一项**：和 TUN、系统代理一样保持本机现状，否则别人给的备份能打开局域网访问。

### 2.3 单独的端口

- `http_port`、`socks_port`，0 = 关（缺省）。mihomo 写 `port`、`socks-port`（先按 `STRIPPED` 清掉订阅的再写）；sing-box 加 `http`、`socks` 入站，tag 不能和已有的重。
- 三个端口互不相同、都 ≥ 1024；起内核前逐个查占用，占用就报错不启动（同混合端口）。
- `harden`：mihomo 的三个端口都过 `user_port`；sing-box 放行 `http`、`socks` 入站各至多一个。
- 托盘自己生成的配置必须原样通过 `harden`：扩充现有测试 `own_configs_pass_unchanged`。

## 3. 7c：订阅与规则

### 3.1 覆写文件 [定]

全局一份 `<数据目录>/override.yaml`，每个订阅一份 `subs/<id>.override.yaml`。用系统编辑器打开，保存后自动生效。只作用于 mihomo 与 CantaBox 订阅。

```yaml
prepend-rules: ["DOMAIN-SUFFIX,example.com,DIRECT"]
append-rules: []
prepend-proxies: []
append-proxies: []
prepend-proxy-groups: []
append-proxy-groups: []
dns: {}
hosts: {}
tun: {}
```

- 只认这些键，写了别的直接报错并指出是哪个键，不悄悄忽略。
- `dns`、`hosts`、`tun`：映射逐层合并，列表和标量整个换掉。
- 节点、策略组与订阅里的重名：在原位置换掉。
- `append-rules` 插在末尾的 `MATCH` 之前（订阅最后一条是 `MATCH` 时），否则永远命中不了。
- **顺序**：订阅 → 全局覆写 → 订阅覆写 → 全局脚本 → 拆中转节点 → 写客户端设置。CantaBox 的格式版本在覆写之前查。客户端设置仍最后写，端口、密钥、监听面覆写改不了；`tun` 仍过 `clean_tun` 白名单，`dns.listen` 仍去掉。
- 托盘每 2 秒看脚本的那段一并看这两份文件。出错与脚本出错同样处理：保留上一份可用配置，显示原因，改好自动重试。
- 规则指向不存在的策略组时报错，不跳过那条规则：跳过可能让流量悄悄直连。
- 文件不存在 = 没有覆写。第一次点“编辑”写入全是注释的模板（0600）。
- 删订阅时删它的覆写。备份带上覆写，格式升到 2，仍能读 1。
- 入口：设置“规则”页签编辑全局的，订阅编辑页编辑该订阅的。

### 3.2 连接页“加规则” [定]

- 连接行上一个按钮（活动和已关闭都有），打开小表单：匹配方式（仅此域名 / 域名及子域名 / 目标 IP）、去向（各策略组、`DIRECT`、`REJECT`），显示将写入的那一行。
- 写进**当前订阅**那份覆写的 `prepend-rules` 最前面。同样的匹配条件已在里面就改它的去向。
- **不能解析后重新序列化**：会丢掉用户的注释。按文本插入一行，再解析一遍，与预期一致才落盘；做不到（比如用户写成行内列表）就报错并建议手动编辑。
- 经托盘（新 `Req::AddRule`），内容不许含逗号、换行、控制字符。应用失败换回原文件。成功后断开这条连接，让它按新规则重连。
- sing-box 订阅不显示这个按钮。

### 3.3 `clash://` 导入

- 认 `clash://install-config?url=…&name=…`。`url` 可能没转义、自己带 `&`：取 `url=` 之后的全部，再按需解码，取法参考 Verge Rev 的 `crates/clash-verge-subscription/src/deep_link.rs`。只收 `http`、`https`。
- **任何网页都能触发，所以必须确认**：打开窗口、跳到订阅页，显示域名、名称、类型（可改，缺省 mihomo）、“添加 / 取消”。确认之前不联网。只留最后一个。日志里只写域名。
- 传递：macOS 用 `NSAppleEventManager` 的 `GURL` 事件（和 `on_reopen` 同一套）；Windows、Linux 是命令行参数 `cantabox-gui clash://…`，经套接字交给在跑的托盘，没在跑就先起托盘。
- **不抢默认**：安装包只声明能处理（macOS `CFBundleURLTypes`、Linux `.desktop` 的 `MimeType` 与 `%u`）；Windows 安装程序不写。设置“通用”页签给“用 CantaBox 打开 clash:// 链接”按钮，点了才设为默认：macOS `NSWorkspace`，Windows 写 `HKCU\Software\Classes\clash`，Linux `xdg-mime`。Windows 卸载时，值还指着我们才删。

## 4. 7d：托盘与首页

- **订阅子菜单**：当前的带 ✓，点了即切换。和节点菜单一样，内容变了才换模型。
- **断开全部连接**、**复制代理环境变量**（Unix 一项；Windows 分 PowerShell、CMD 两项）。复制走 `pbcopy`、`clip.exe`，Linux 依次试 `wl-copy`、`xclip`、`xsel`，都没有就报错。
- **状态图标**：都没开 / 系统代理 / TUN，三种要在单色和色弱下也能分清，不能只靠颜色。基于 main 上的新图标做（另一个会话正在重画图标，开工前先把 main 合进来）。
- **悬停提示**：状态、当前节点。
- **网速** `tray_speed`，缺省关。开了托盘才读 `/traffic`。macOS 用 Slint 托盘的 `title` 显示在菜单栏；Windows、Linux 上 `title` 不显示，放进悬停提示。改 `title`、`icon` 不能引起菜单重建 **[验]**。
- **首页**：内核内存、连接数从 `/connections` 取，只在首页可见时取。
- **出口 IP [定]**：点“查询”才发，应用不主动联网。经混合端口问 `https://api.ip.sb/geoip`，失败再问 `https://ipwho.is/` **[提]**。显示 IP、国家城市、运营商。切了节点或模式后标“可能已变”。
- 结束时量内存：开网速后托盘多出来的不超过 5 MB。

## 5. 7e：备份与更新

- **本地定时备份** `backup_every_h`，0 = 关（缺省）。存 `<数据目录>/backups/`，留最近 10 份，和上一份内容相同就不存。界面列出来，可恢复、可删。
- **WebDAV**：地址只收 `https`。地址、用户名、密码单独存 `webdav.json`（0600），不进 `settings.json`，也就不会进备份；窗口只能知道“设没设密码”。放在 `CantaBox/` 目录。可立即上传、列出、恢复、删除；开了定时备份可以选同时上传。跨主机的重定向不带认证头。界面提醒备份是明文。
- WebDAV 列目录用 `PROPFIND`（`ureq` 开 `allow_non_standard_methods`），从应答里取 `href`，命名空间前缀不固定；文件名要符合我们自己的命名才列。不引 XML 库 **[提]**。
- **恢复**保持本机现状的：`tun`、`system_proxy`、`allow_lan`。
- **自动检查更新** `auto_check`，缺省关 **[定]**。开了每天查一次应用和内核，只提示不下载。
- **应用内升级 [定]**：查到新版本后给“下载并安装”，先说明代理会断几秒。只从官方 Release 下，校验 `digest` 里的 sha256，没有摘要就不装。
  - macOS：挂载 dmg，核对 `CFBundleIdentifier`、版本号与 `codesign --verify`；由独立的小脚本等托盘退出、换掉 `.app`、再打开，换失败就把旧的放回去。应用在只读位置（dmg 里、被系统转移）时改为打开下载页。
  - Windows：安装程序遇到应用在跑会拒绝（`RefuseIfRunning`），所以先正常退出托盘（停内核、关系统代理），由不提权的辅助进程等它退出、用 `runas` 静默安装、装完以普通权限拉起。
  - Linux：AppImage 换掉 `$APPIMAGE` 指的文件；deb 用 `pkexec apt-get install`；其他安装方式打开下载页。
  - 升级后 TUN 服务版本不同，沿用 6c 的“更新服务”提示。
- **地理数据更新 [定]**：设置“更新与关于”加一行。从 `MetaCubeX/meta-rules-dat` 的 `latest` 发布下四个文件（实测都带 sha256 摘要），文件名对应见 `scripts/fetch.sh`。四个都校验过才逐个改名换上，然后重启内核（热重载会不会重读 **[验]**）。装了 TUN 服务的，再走一次“更新服务”把家目录复制进去，要输管理员密码，界面先说明。
- 地理数据被换掉会改变分流结果，所以订阅仍不能指定来源（主设计 §4 不变）。

## 6. 7f：收尾

- **解锁检测**补：哔哩哔哩（大陆、港澳台两行）、巴哈姆特动画疯、Prime Video、Spotify、TikTok。判定方法移植自 Verge Rev 的 `media-unlock` crate（GPL-3.0，`packaging/THIRD-PARTY.md` 已列来源）。沿用 `probe.rs` 的规矩：认不出一律“检测失败”。
- **主题跟随系统**：`theme` 加 `"system"`，系统切换时窗口跟着变，标题栏也跟。缺省仍是暗色。
- **Windows UWP 回环**：设置“网络”页签，只在 Windows 显示一个按钮，提权运行系统自带的 `CheckNetIsolation`，放行已装的 UWP 应用访问本机。没有机器验证，报告里写明。
- README 的特点与截图、主设计 §9 功能清单更新到现状；`machine-checklist.md` 去重、排好顺序（先不断网的，后断网的，重装服务只出现一次）。

## 7. 分发给各窗口的约定

每个阶段一个新窗口，依次做。窗口自己写计划（`docs/superpowers/plans/`）和报告（`docs/superpowers/phase7/report-7x.md`），更新 `CLAUDE.md` 的进度；与本设计冲突时改这份文档并说明。做完给总分发窗口发一条小结，由它验收后开下一个。
