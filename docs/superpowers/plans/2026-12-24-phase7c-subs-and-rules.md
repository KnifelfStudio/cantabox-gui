# 7c 订阅与规则：实现计划

**目标**：做完 `specs/2026-12-24-phase7-verge-parity-design.md` §3（3.1–3.3），不做别的阶段的东西。

**做法**：从下往上。先是覆写的纯函数，再接进引擎、备份；“加规则”先做按文本插入的纯函数，再接引擎；`clash://` 先做解析，再做传递（命令行、套接字、macOS 事件、窗口），再做“设为默认”和打包声明；最后界面。每个任务一次提交，先看测试失败再实现。本机的 `clash://` 默认处理程序一律不动。

**涉及文件**：新增 `src/{overlay,deeplink}.rs`；改 `src/{config,store,engine,backup,ipc,tray,main,platform,macos,linux,windows,subscription}.rs`，`src/ui/{mod,model,conns,live,settings,subs}.rs`，`ui/{bridge,conns,settings,subs,subedit,window}.slint`，`translations/en/LC_MESSAGES/cantabox-gui.po`，`packaging/{Info.plist,linux/cantabox-gui.desktop,windows/installer.nsi}`，两份设计文档、`CLAUDE.md`、`docs/superpowers/phase7/`。`harden` 不动：覆写在它之前就并进配置了，服务收到的还是同一种东西。

每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；动了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

## 动手前试出来的（2026-12-24，macOS，mihomo 1.19.35，只听本机，试完即停）

| 问题 | 结果 |
|---|---|
| 规则指向不存在的策略组 | 自检就报错：`rules[0] [DOMAIN,x.com,Nope] error: proxy [Nope] not found`，子规则里没人用的那条也报。不用自己再查一遍 |
| 策略组名里有逗号、首尾有空格 | 写不进规则，加不加引号都报找不到（内核按逗号切开再去空格） |
| `match,DIRECT`、`' MATCH , DIRECT '` | 都算 `MATCH`。找末尾的 `MATCH` 时要不分大小写、去空格 |
| 节点或组重名 | 内核拒绝，所以重名只能换掉，不能两个都留 |
| 连接的 `host` 为空而 `sniffHost` 有值 | 规则按 `sniffHost` 匹配，加规则要用它 |
| 客户端给的是域名、`destinationIP` 也有值 | 那个 IP 是后面的规则解析出来的。**最前面的 `IP-CIDR,…,no-resolve` 匹配不到这种连接**（fake-ip、redir-host 都试了）；去掉 `no-resolve` 又会让所有域名先解析一遍 |
| 域名末尾的点 | 内核在连接信息里已经去掉，照抄就对 |

由此定下的，写回设计文档：

- **有域名的连接不给“目标 IP”**：写进去也不生效。只有域名为空（包括靠嗅探认出域名）的才给。
- 同样的匹配条件已在 `prepend-rules` 里时，**挪到最前面**再改去向，不是原地改：前面若有一条范围更大的，原地改了等于没改，用户看着“已添加”却不生效。
- `append-rules` 插在末尾**连续的** `MATCH` 之前：全局覆写自己追加了 `MATCH` 时，订阅覆写追加的还能命中。
- 完整链接只留在托盘里，窗口只拿到域名和名称，确认时按编号加：看着甲点“添加”的那一刻网页又送来乙，不会把乙加进去。
- 窗口已经开着时，托盘往它的标准输入写一行，它就到前台并重新取状态。不用每秒轮询。

---

### 任务 1：覆写的解析与合并（3.1 的纯函数）

文件：新增 `src/overlay.rs`；`src/config.rs`

- [x] 测试 `overlay::tests::parse_rejects`（表驱动）：不认识的键（指出是哪个）、顶层是列表、`prepend-rules` 是字符串或映射、规则里有映射、节点没有 `name`、`dns: 5`、重复的键、标签、展不开的 `<<`。能过的：空文件、全是注释、`{}`、值为空、九个键都写。
- [x] 测试 `overlay::tests::apply_cases`：九个键各自的效果；没有 `rules`、`proxies` 时新建；重名在原位置换掉（数字名字也认）；逐层合并、列表整个换掉、`null` 盖掉；`append-rules` 落在 `MATCH`、`match`、连续两个 `MATCH` 之前，没有 `MATCH` 时在最后。
- [x] 测试 `config::tests::overrides_then_script`：顺序是全局 → 订阅 → 脚本（脚本看得到前两份的结果）；格式版本在覆写之前查；哪一步出错说得清（全局、订阅、脚本）。
- [x] 测试 `config::tests::overrides_cannot_touch_client_settings`：覆写 `tun: {enable: true}` 在 TUN 关着时仍是关；TUN 开着时 `tun` 过白名单；`dns.listen` 没有；端口、控制接口、密钥、局域网、模式仍是设置里的；覆写加的 easytier 节点照样拒绝；CantaBox 订阅里覆写加的 naive、snell 节点拆给中转。
- [x] 实现：

```rust
// overlay.rs
pub struct Overlay { … }
pub fn parse(text: &str) -> Result<Overlay, String>
pub fn apply(root: &mut Mapping, o: Overlay)
// config.rs：代替 run_script
pub struct Custom { pub global: Option<String>, pub own: Option<String>, pub script: Option<Script> }
pub enum Broken { Sub(String), Global(String), Own(String), Script(String) }
pub fn customize(sub_yaml: &str, c: &Custom, cantabox: bool) -> Result<String, Broken>
```

- [x] 提交 `feat: merge override files into subscriptions`

### 任务 2：接进引擎

文件：`src/store.rs`、`src/engine.rs`、`src/tray.rs`

- [x] 测试 `store::tests::override_files`：模板全是注释、能解析成“没有覆写”、0600、已有的不动；删订阅时一起删；`subs/<id>.override.yaml` 不被当成订阅。
- [x] 测试 `engine::tests::overrides_apply_and_reload`（真内核）：没开脚本时改文件也自动重新应用；坏了保留可用配置、`status()` 里说明是哪一份，不反复应用；改好自动恢复；删掉文件恢复原样；两份都写时订阅的排前面；规则指向不存在的组时报错且旧配置还在跑。`singbox_ignores_overrides`。
- [x] 实现：`script_seen` 换成三份文件的内容；`poll_script` → `poll_custom`，看脚本（开着时）和两份覆写。`Status` 加 `override_error`、`sub_override_error`。
- [x] 提交 `feat: apply override files and watch them for changes`

### 任务 3：备份格式 2

文件：`src/backup.rs`

- [x] 测试：往返带上两种覆写；目标机器上同名订阅、全局的残留都清掉；格式 1 照常能读（没有覆写）；格式 3 报“请升级应用”；覆写解析不了的整份拒绝，且什么都没动。
- [x] 提交 `feat: include override files in backups`

### 任务 4：按文本加一条规则（3.2 的纯函数）

文件：`src/overlay.rs`

- [x] 测试 `overlay::tests::add_rule_keeps_the_text`（表驱动，比较整个文件）：空文件、只有注释、没有这个键、值为空、`[]`（带注释）、块列表（缩进 0、2、4，前面有注释、空行）、CRLF、末尾没有换行、带 BOM、键名带引号、行尾注释、已有同样的条件（在第一条、在后面、带引号、带 `no-resolve`）。行内列表、锚点、整个文件是 `{…}`、文件本来就坏：报错，说明要手动编辑。
- [x] 测试 `rule_line_cases`：域名、IPv4、IPv6；逗号、换行、控制字符、首尾空格、空串、fake-ip 不行。
- [x] 实现：

```rust
pub enum Match { Domain, Suffix, Ip }
/// 写进 `prepend-rules` 的那一行
pub fn rule_line(m: Match, value: &str, target: &str) -> Result<String, String>
/// 能不能当规则的去向
pub fn usable_target(name: &str) -> bool
pub fn add_rule(text: &str, line: &str) -> Result<String, String>
```

- [x] 提交 `feat: insert a rule into an override file without reformatting it`

### 任务 5：经托盘加规则

文件：`src/engine.rs`、`src/ipc.rs`

- [x] 测试（真内核）`add_rule_applies_and_closes`：文件不存在时新建（0600）；加完规则在最前面、真的走新的去向；那条连接断了、别的没断；去向不存在时文件恢复原样（本来没有就删掉）、内核照旧、不留错误；当前订阅换了、是 sing-box 订阅、自定义的 `fake-ip-range` 里的 IP 都拒绝。
- [x] 实现 `Req::AddRule { sub, kind, value, target, conn }` → `Engine::add_rule`。
- [x] 提交 `feat: add a rule for a connection from the tray process`

### 任务 6：解析 `clash://`

文件：新增 `src/deeplink.rs`；`src/subscription.rs`（`percent_decode`）

- [x] 测试 `subscription::tests::percent_decode_cases`：末尾的 `%41`、`%` 后面跟中文、不完整的 `%4`。先看它失败（末尾漏解、中文处崩溃）。
- [x] 测试 `deeplink::tests::parse_cases`：转义过的、没转义且自带 `&` 的、`name` 在前在后、两次转义、没有 `name`、`name` 的值里有 `url=`；拒绝：别的动作、没有 `url`、`file://`、`javascript:`、本地路径、没有主机、空格和控制字符、超长。名称去掉控制字符和改变书写方向的字符、限长。`https://a.example@b.example/` 显示 `b.example`。报错里没有链接内容。
- [x] 提交 `feat: parse clash:// import links`

### 任务 7：把链接送到窗口

文件：`src/{main,tray,ipc,engine,macos}.rs`

- [x] 测试 `parse_mode_cases`：`clash://…` 是带链接的托盘模式；`clash:`、`http://…`、`clash://… x` 仍报错。
- [x] 测试 `ipc::tests::import_waits_for_confirmation`：送来后 `status()` 里只有编号、域名、名称，没有完整地址；确认前假订阅服务器没收到请求；只留最后一个；编号对不上不加；取消就没了；加成功后清掉，失败留着；坏链接只留原因。`Req` 的调试输出不带链接。
- [x] 测试 `tray::tests::open_window_pokes_the_running_one`：再开一次时窗口进程的标准输入收到一行，不起第二个；它死了则重起。
- [x] 实现：托盘 `run(link)`；没拿到锁时把链接发给在跑的那个，刚启动还没听套接字时重试几秒；有链接时不管静默启动都开窗。macOS 的 `GURL` 处理器两个进程都装（同一个应用的两个进程，系统送给哪个不一定），窗口收到转给托盘。处理器装的时机要赶在冷启动的那个事件之前：在事件循环开始前装，起来后再装一次，用发给自己进程的事件试。
- [x] 提交 `feat: hand clash:// links to the window for confirmation`

### 任务 8：设为默认与打包声明

文件：`src/{platform,macos,linux,windows}.rs`、`packaging/`

- [x] 测试：`linux::tests::link_entry_cases`（AppImage 才写自己的 `.desktop`，带 `%u` 与 `MimeType`；路径转义同开机启动项）；`windows::tests::link_command`；安装包里的声明核对（`include_str!`）：`Info.plist` 有 `clash`、`.desktop` 有 `%u` 与 `x-scheme-handler/clash;`、NSIS 安装段没有 `Classes\clash`、卸载段先比对再删。`platform::tests::dev_instance_never_claims_links`。
- [x] 实现 `platform::links_ours() -> bool`、`platform::claim_links() -> Result<(), String>`；开发实例里只打一行日志。
- [x] 提交 `feat: offer to open clash:// links with CantaBox`

### 任务 9：界面

文件：`ui/`、`src/ui/`、`.po`

- [x] 测试 `conns::tests::parse_cases` 加域名与 IP（嗅探、fake-ip、有域名时不给 IP）；`model::tests::rule_targets_cases`（不含 GLOBAL、写不进规则的不列、`DIRECT`、`REJECT` 在最后）。
- [x] 设置“规则”页签加“全局覆写”，订阅编辑页加“这份订阅的覆写”（sing-box 订阅不显示）；连接行加按钮，列表上方出小表单；订阅页上方出导入确认；“通用”页签加 `clash://` 一行。备份的说明文字带上覆写。
- [x] 提交 `feat: overrides, add-rule form and link import in the window`

### 任务 10：验证与收尾

- [x] 用真内核把“改不了”“不生效”的各种情况试全：监听面、TUN、DNS 监听、控制接口。
- [x] 开发实例里看、点一遍：中英文、亮暗色、最小宽度、键盘焦点。`GURL` 事件发给开发实例的两个进程（改用注入的办法，见报告“一次意外”）。前后各记一次系统代理、系统 DNS、`clash://` 的默认处理程序、正在用的内核 pid，确认没变。
- [x] 核对生成的 `Info.plist`。没有在本机打包：带 `clash` 声明的包一落盘、一挂载，系统就可能自动登记它；打包脚本这一阶段没改。
- [x] `machine-checklist.md` 加真机项目；报告 `phase7/report-7c.md`；`CLAUDE.md` 进度与模块说明；设计文档 §3、主设计 §4、§8、§9、5c 设计 §2。
- [x] 提交 `docs: report phase 7c`
