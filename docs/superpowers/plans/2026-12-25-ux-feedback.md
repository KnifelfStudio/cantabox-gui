# 操作反馈与易用性整改 计划

日期：2026-12-25　设计：`specs/2026-12-25-ux-feedback-design.md`　基线：`5567d34`，515 通过、3 忽略

**目标**：审核报告的 19 条全部改完，每个操作都看得到结果。
**做法**：先换掉底部提示和 `act()`（别的条目都靠它），再按页面改；引擎侧的改动各自带单测。任务共用 `bridge.slint`、`engine.rs`、`ipc.rs`、译文，所以一个一个做，不并行。
**执行**：每个任务一个子代理实现、另一个子代理审。不提交（用户没有要求），用树对象记每个任务的起止，审的是两棵树的差。

## 每个任务都要守的

- 先读 `CLAUDE.md` 和设计对应的小节。先写失败的测试、看着它失败，再实现；纯文案除外。
- 文字两份：Rust 用 `tr!`/`trf!`，`.slint` 用 `@tr` 并在 `translations/en/LC_MESSAGES/cantabox-gui.po` 末尾加一条；不再用的条目删掉。
- 界面上的判断放 Rust 纯函数里测，`.slint` 只管画。自绘控件补 `accessible-role`、名称、键盘焦点；会消失的按钮先把焦点交出去。
- 注释用中文写为什么；刻意的简化留 `// ponytail:`。不加新依赖。
- 不碰本机：不启动不带 `CANTABOX_DEV=1` 和隔离 HOME 的实例，不停任何不是自己起的进程，不发真的系统通知、`clash://` 事件，不改系统代理，不动 TUN 服务。
- 不提交、不推送、不切分支、不 `git stash`。
- 收尾跑 `cargo test`、`cargo clippy --all-targets -- -D warnings`、`cargo fmt`；动了平台代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

## 任务

### 1. 提示条、进行中、按下的样子（P1-1、P1-2、P3-17；设计 §1、§2）

文件：新建 `src/ui/notice.rs`；改 `src/ui/{mod,subs,settings,backups,live,addrule,testpage}.rs`、`ui/{bridge,window,widgets,home,subs}.slint`、译文。

1. `notice.rs`：纯状态机 `Notices { running: Vec<(u64, String)>, result: Option<Shown> }`，`Shown { kind: Ok|Info|Error, text, action: Option<Action> }`。方法 `start(text) -> u64`（清掉结果；空文字也给编号但不显示）、`finish(id, Option<Shown>)`、`show(Shown)`、`dismiss()`、`page_changed()`（清 Ok/Info，留 Error）、`expire(seq)`（只清还是同一条、且没有按钮的 Ok/Info）、`shown() -> (kind, text, 按钮文字)`。表驱动单测覆盖设计 §1 的每一行和“结果消失后回到还在进行的那件”。
2. 界面侧包一层（thread_local + `slint::Timer`，5 秒）：`notice::begin/end/ok/info/error/clear(w, …)`。`Bridge.message` 换成 `notice-kind: int`（0 无、1 进行中、2 成功、3 说明、4 失败）、`notice: string`、`notice-action: string`、`callback notice-act()`、`callback dismiss-notice()`。`Action` 是枚举，这个任务里先只留机制；没有用到的变体不加（任务 2 加“设为当前”，任务 6 加“撤销”），为避免死代码警告，按钮机制可以推迟到任务 2 一起加，由实现者定。
3. `window.slint`：`Muted { text: Bridge.message }` 换成 `NoticeBar`（放 `widgets.slint` 之外的新文件 `ui/notice.slint`）。常驻一行、高度不变（没有提示时也占位）；失败红色加图标加关闭按钮；文字 `word-wrap`。页面切换调 `page_changed`（在 `on_page_changed` 里，注意现有的那个回调在 `live.rs`）。
4. `act()` 改成 `act(w, l, req, busy: &'static str, ok: &'static str)`：点下去就 `begin(busy)`，做完 `end`；`Ok` 且 `ok` 为空时不出提示。`reload(…, Option<String>)` 的消息参数同步改成带种类的（失败不能显示成成功）。全部 `set_message` 调用点逐个换掉，分清成功和失败：`mod.rs:191,231,535`、`subs.rs:36,66,97,146,183`、`settings.rs:87,151,168,199,287,292,326,353,360,378,395,419,461,462,477,496,508`、`backups.rs:85,104,144,179`、`live.rs:465,637`、`addrule.rs:96`、`testpage.rs:228`。
5. 按钮自己的进行中：
   - 首页“更新”：`Bridge.active-sub.busy` 要跟着 `State.updating` 走（现在 `set_active_sub` 在填 `busy` 之前；`mark()` 也要顺手更新它），按钮写法同订阅行。
   - 订阅页“添加”：`Bridge.add-busy`，文字“添加中…”，进行中不能再发。
   - “设为当前”：`Bridge.activating`（订阅 id），那一行写“切换中…”，进行中再点任何一行都不发。
   - 横幅“重试”：`Bridge.retry-busy`，文字“重试中…”。
   - 连不上托盘或失败都要把这些标记清掉。
6. `Pressable`：`out property <bool> pressed`（鼠标按着，或键盘空格/回车按着），最上层矩形按下时盖一层 `Theme.fg.with-alpha(0.12)`。
7. 测试：`notice.rs` 单测；仿 `ui/mod.rs` 的 `drawn()` 在内存里画真的 `MainWindow`，断言有没有提示时页面区域一样高、按下和没按下画出来不同。

### 2. 添加订阅、顺序、空状态（P1-3、P1-6、P2-11；设计 §3、§4、§6）

文件：`src/{subscription,engine,ipc,store}.rs`、`src/ui/{mod,subs,model,notice}.rs`、新建 `ui/coredown.slint`、`ui/{bridge,subs,window,proxies,conns,rules,logs}.slint`、译文。

1. `subscription::check_url(url) -> Result<(), String>`：去掉首尾空白后，空 →“填订阅地址，或选一个本地文件”；不是 `http(s)://` 且取得出主机名、也不是本地文件完整路径 →“地址要以 http:// 或 https:// 开头，或是本地文件的完整路径”。`save_new_sub`、`edit_sub`（填了地址时）开头都调。`get()` 里 `replace(url, …)` 遇空串会在每个字符之间插入，`check_url` 挡住之后到不了，但 `get` 自己也要对空串安全（根因修在那里，带测试）。
2. `Engine::add_sub` 返回 `Added::{New(String), Exists { id, name }}`：同地址（去空白）同类型已有就不拉取；拉取之后存之前在引擎锁里再查一次（两个请求可能同时在路上）。`Resp` 加 `Exists { id, name }`。`add_import` 遇到已有的返回错误“已经有这份订阅了：X，到列表里更新它就行”。
3. 窗口：点“添加”先 `check_url`，错误写 `Bridge.add-error`（框下红字，`Input.invalid`）；`Exists` 写 `add-error` 并给 `add-exists: string`（id）显示“更新它”按钮，点了更新那份并清空两个框。改动地址就清掉错误。成功清空名称（新 `Bridge.add-name`）和地址。名称框、地址框 `accepted` 触发同一个动作。
4. 加成之后：没有当前订阅的情况引擎会自动启用，提示“已添加并启用 X”；有当前订阅的提示“已添加 X；现在用的还是 Y”，带“设为当前”按钮（`notice` 的 `Action::Activate(id)`）。名字从刷新回来的列表里取。`clash://` 导入成功同样处理（`AddImport` 现在回 `Ok`，改成回 `Id`）。
5. `SubMeta.added_at: u64`（`#[serde(default)]`），新建时填；`edit_sub`、`try_update` 不动它。`list_subs` 按 `(added_at, id)` 排。窗口的 `load()` 里把当前订阅稳定地挪到最前。备份里带着这个字段，旧备份没有也能恢复。
6. `CoreDown` 组件：按 `Bridge.offline`、`Bridge.loaded && subs.length == 0`、`banner-detail`/`banner-retry` 选文字和按钮（“添加订阅”切到订阅页，“重试”同首页横幅）。代理、连接、规则、日志四页的 `if !Bridge.running` 那段换成它。还没取到过状态（`loaded` 为假）时不闪空状态。
7. 订阅页没有订阅时，列表的位置写“还没有订阅。把机场给的订阅地址粘贴到上面，或选一个本地配置文件，再点“添加””。
8. 测试：`check_url` 表；重复添加不拉取（用 `engine.rs` 测试里的 `serve`，数请求次数）；并发两次只存一份；排序表（含旧数据 0）；`ipc` 往返不泄漏完整地址；提示文字函数放 `model.rs` 带表。

### 3. 全局模式不再悄悄直连（P1-4；设计 §5）

文件：`src/engine.rs`、`src/ui/{model,mod}.rs`、`ui/{bridge,home}.slint`、译文。

1. `Engine::aim_global(api, sub)`：取 `/proxies`；`GLOBAL` 不是 `Selector` 就返回；这份订阅的 `selected["GLOBAL"]` 还在 `GLOBAL.all` 里就返回；否则选 `proxy_groups` 里第一个非 `GLOBAL` 的手动组（要在 `GLOBAL.all` 里），不写进 `selected`。拿不到就算了，不影响切模式。
2. `set_mode("global")` 在 `api.set_mode` **之前**调；`after_start` 在恢复各组选择之后、`s.mode == "global"` 时调。
3. 首页：`mode == global` 且 `current_node` 沿 `now` 走到的叶子类型是 `Direct` → `Bridge.global-direct`，节点名下面用 `Theme.warn` 写“全局模式现在走直连；点“切换节点”换一个”。判断放 `model.rs`。首页那张卡片高度是定死的，挤不下就替换掉同一行的别的内容，不要撑高。
4. 测试：用真内核（同现有 `engine_on` 测试的写法，没有内核时按现有规矩跳过）：没选过 → 跟主组；手选过 `DIRECT` → 不动；手选的节点已经不在了 → 跟主组；重启内核后仍然跟着。`model` 的表。

### 4. 小改一批（P2-7、P2-8、P2-10、P2-15、P3-18、P3-19；设计 §8、§13）

文件：`ui/{widgets,proxies,home,settings,testpage,logs,bridge}.slint`、`src/ui/{mod,settings,model}.rs`、`src/{platform,kernel,engine}.rs`、译文。

1. 悬停提示：Slint 自带 `Tooltip`（1.19.1 里不用开实验开关；不能直接放在布局元素下；`text` 是 styled-text，用自定义内容放普通 `Text`，颜色取 `Theme`）。`IconButton` 用它显示 `label`；代理页延迟按钮显示“点一下单独测速”。
2. 自动组点节点：`NodeCard` 不可选时也响应点击，调 `Bridge.explain-auto()` → 说明类提示““X”是自动组，由内核挑节点；要自己选，点左边标着“手动”的组”。读屏仍标 `accessible-enabled: false`，鼠标指针用默认的。
3. 测试页删网站、WebDAV“移除”：行内二次确认，照 `SubItem` 的写法（焦点落在“取消”，取消后焦点回原按钮）。切页签、切页时确认状态要清掉。
4. 局域网开关：`Bridge.lan-busy`，说明里加“开关它会重启内核，现有连接会断开”，进行中说明换成“正在应用…”；重复点由 Rust 挡；成功提示“已允许局域网连接”/“已关闭局域网连接”。
5. `platform::open_dir(path)`（`open` / `explorer.exe`（系统目录里那份的位置要查对）/ `xdg-open`，同 `browser()` 的写法带表测试），数据目录那一行加“打开”。
6. 复制：把 `logs.slint` 的 `CopyButton` 提到 `widgets.slint` 做成通用的（`text` 由调用处给，或点的时候取），出口 IP 查到后、局域网地址有值时给“复制”，复制后提示“已复制 …”。局域网有几个地址时复制第一个。
7. `kernel::busy_error` 去掉“到设置页换一个端口”，只说“端口 N（TCP）用不了：被别的程序占用，或被系统保留”；起内核时的（`wait_entry_free`）后面接“。退出占用它的程序，或到“设置 → 网络”换一个端口”；`set_port` 后面接“。换一个端口，或先退出占用它的程序”。现有断言这句话的测试跟着改。

### 5. 编辑订阅的草稿（P2-9；设计 §7）

文件：`ui/{bridge,subedit,subs,window}.slint`、`src/ui/subs.rs`、译文。

1. 五个输入都双向绑到 `Bridge.edit-{name,url,kind,ua,interval}`，`open_edit` 时填，切页不再清 `Bridge.editing`。
2. 有没有改过：和打开时的 `Bridge.editing` 比（地址框非空也算）。“返回订阅”“取消”在改过时行内问“有改动没保存”：“继续编辑”（焦点落这）/“放弃改动”；没改过直接返回。
3. 保存中（`edit-busy`）切走再回来，状态要对；保存成功且人还在编辑页才关掉它（现有的 `here` 判断照旧）。
4. 订阅在别处被删掉之后回来：保存会报“订阅不存在”，不能崩。
5. 测试：把真的 `MainWindow` 建在内存里，写 `Bridge.edit-name`、切页再切回，草稿还在；没改过时返回不问，改过时问。“改过没有”若写成 Rust 函数就用表。

### 6. 规则：撤销与删除（P2-12；设计 §9）

文件：`src/{overlay,engine,ipc}.rs`、`src/ui/{addrule,live,rules,notice,model}.rs`、`ui/{bridge,rules}.slint`、译文。

1. `overlay::remove_rule(text, line)`：按文本删掉 `prepend-rules` 里内容等于 `line` 的那一项，重新解析后和预想的完全一样才算数，否则报“这份覆写的写法没法自动改，请手动编辑”。删空之后文件仍要解析得了。CRLF、行尾注释、带引号的写法、多份相同的只删一份，都进表。
2. `overlay::own_rules(text) -> Vec<String>`。
3. `Engine`：把 `add_rule` 里“写文件 → 应用 → 失败放回去、还原错误状态”抽成一个函数，加规则、删规则、撤销共用。`Inner.undo: Option<(订阅 id, 加之前的 Option<String>, 加之后的 String)>`；`undo_rule()`：当前订阅还是它、文件内容还等于“加之后的”才恢复，否则报“覆写后来又改过，不能撤销；到规则页删”。`remove_rule(sub, line)`、`own_rules()`。
4. `Req::{UndoRule, RemoveRule { sub, line }, OwnRules}`、`Resp::Lines(Vec<String>)`，`after()` 分类补上（`OwnRules` 是 `Nothing`）。
5. 加规则成功：提示条“已加规则：…”，带“撤销”（`Action::UndoRule`）；去掉原来那句“要删就到……”。
6. 规则页：取规则时一并取 `OwnRules`，按“类型去掉 `-` 转小写（`IP-CIDR6` 当 `IPCIDR`）、内容不分大小写、出站一样”和内核给的行对上（实测 mihomo 给 `DomainSuffix`、`IPCIDR`，内容转成小写；`no-resolve` 不在 `/rules` 里）。对上的行右边有“删除”，行内确认；对不上的就不给。成功后重读规则并提示。每条自己的规则最多对上一行（从上往下第一个）。
7. 测试：`overlay` 表；引擎用真内核走“加 → 撤销 → 文件一字不差”“加替换了旧去向的 → 撤销 → 旧的回来”“加完手改 → 撤销报错、文件不动”“删 → 应用失败 → 文件放回去”；对行的函数用表。

### 7. 错误说人话、跟着换语言（P2-13、P2-14；设计 §10）

文件：`src/i18n.rs`、`src/{engine,tray}.rs`、`src/ui/{mod,model,settings,subs}.rs`、`ui/home.slint`、译文。

1. `tr!`、`trf!` 每个调用处用一个 `static Once` 把 `(中文, 英文)` 模板登记进 `i18n` 的进程内表。
2. `i18n::translate(s, to_en) -> String`（纯粹按传入的方向，测试不改全局语言）：在表里找来源语言的模板，按字面段依次匹配取出参数，字面最长的那条胜出；参数按名字或顺序放进目标语言的模板，参数自己再翻一遍（限层数）。字面文字太短（除标点空白外不到 2 个字符）的模板不参与，找不到就原样返回。`{{`、`}}`、`{x:?}` 这类格式要认。`localize(s)` = 按当前语言调它。
3. `Engine::status()` 里的 `error`、`proxy_error`、`script_error`、`override_error`、`sub_override_error`、`backup_error`、`webdav_error`、`upgrade_error`、`hotkey_errors`，`Engine::subs()` 里的 `error`，托盘的 `FAILED`，返回前过一遍 `localize`。留 `// ponytail:`：托盘重启前记下的、这次运行里没走到过的模板翻不了，原样显示。
4. 窗口换语言时清掉提示条和“检查更新”里留着的错误（重查才有新语言的）。
5. 说人话：切换订阅失败而内核还在跑 →“没有切换，仍在用原来的订阅。原因：…”；更新当前订阅因自检没过而失败 →“更新的内容有错，仍在用原来的。原因：…”（拉取失败的不加这句，本来就说得清）。首页横幅标题在内核还在跑时改成“新的配置有错，仍在用原来的”，详情最多两行。先看 `banner()`、`status_text()` 的现有测试，别把“中转起不来”这类不是配置错的也说成配置错：分不清时用“上次应用失败，仍在用原来的”。
6. 测试：`translate` 表（无参数、命名参数、换了顺序的参数、嵌套、内核英文原文不动、短模板不误配、两个方向）；引擎里记下错误后状态里的文字随 `translate` 的方向变；`banner` 表。

### 8. 下载进度与取消（P2-16；设计 §11）

文件：`src/{update,upgrade,geo,engine,ipc}.rs`、`src/ui/{settings,model,mod}.rs`、`ui/{bridge,settings}.slint`、译文。

1. `update::Watch { done: AtomicU64, total: AtomicU64, cancel: AtomicBool }`；`download(rel, to, proxy, &Watch)`：连接和读应答体放到一个工作线程，经有界通道把块交回来，本线程写文件、算摘要、每 200 毫秒看一次取消。取消时马上返回，丢掉通道，工作线程在下一次发送时自己结束（最迟到请求的总时限，留 `// ponytail:`）。文件句柄在本线程：Windows 上开着的文件删不掉。总大小取 `Content-Length`，没有就不显示百分比。
2. `Engine` 存一份 `Mutex<Option<Transfer>>`（正在下什么 + `Arc<Watch>`）；`update_kernel`、`fetch_and_swap`、`update_geo` 下载期间放进去，下载完（开始自检、替换之前）拿掉。`cancel_download()` 置位。取消后三个入口都返回 `Err(已取消)`，`upgrade_error` 不记。
3. `Status.download: Option<Download { what, done, total }>`；`Req::CancelDownload`。
4. 窗口：有下载时每 500 毫秒只问一次 `Req::Progress`（轻请求，不走整份 `load()`），没有就停；关窗再开也能接着显示（从 `Status.download` 知道）。内核行、CantaBox 行、地理数据行的文字“下载中 42%（12.3 / 29.1 MB）”，右边“取消”；下载完变回“更新中…”/“正在安装…”。取消后提示“已取消下载”（说明类），那一行不出红字。会消失的“取消”按钮要把焦点交给“检查更新”。
5. 测试：假下载源（`update.rs` 测试里的 `serve`，加一个慢慢吐、一个连上不应答的）：进度单调到总数；中途取消 1 秒内返回且临时文件被清、原来的内核没动；连接阶段取消同样；没有 `Content-Length`；取消后马上再下一次能成。文字函数用表。

### 9. 托盘操作的系统通知（P1-5；设计 §12）

文件：`src/{platform,macos,linux,windows,tray}.rs`。

1. `platform::notify(title, body)`：后台线程里起命令、不等结果、失败只写 stderr；`dev_instance()` 时只写 stderr。命令由纯函数生成（所有平台都编译、带表测试）：macOS `/usr/bin/osascript -e 'display notification … with title …'`（用现成的 `applescript_quote`）；Linux `notify-send -a CantaBox -i cantabox-gui -- 标题 正文`；Windows `powershell.exe -NoProfile -NonInteractive -EncodedCommand …`，用 WinRT 的 Toast 模板、文字经 XML 转义，隐藏窗口。正文先过 `clean`、截到 200 字。
2. `tray::run` 的 `action` 带上成功时说什么：开关系统代理、TUN、模式、订阅、节点、更新订阅、断开全部、复制环境变量、卸载服务都有。失败说原因（`headline`）。菜单第一行的 60 秒保留；`Failed` 上“托盘也弹不出提示”的注释改掉。打开窗口失败也通知。
3. 说什么的函数（动作、结果 → 标题和正文）是纯函数带表。切订阅连点时只通知最后一次。
4. 测试：引号、反斜杠、换行、`"; do shell script`、`</text>`、`$()` 这类内容不能跑出字符串；`dev` 时不起进程（把“要不要发”做成可测的参数）。跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

### 10. 整体验证与文档（总控做）

- 全套测试、clippy、fmt、三平台检查、release 构建；整个差再派一个子代理审一遍。
- 离屏窗口 + 真托盘 + 真内核重走审核时的流程：添加（空、重复、失败、成功）、更新、切换失败、切页清提示、空状态、自动组、草稿、删除确认、排序、撤销规则、换语言、按下的样子、760×520、亮色、英文。
- 报告 `docs/superpowers/phase7/report-ux-feedback.md`、`CLAUDE.md` 进度与模块说明、前几份设计里被改掉的说法。

## 需求对照

| 报告 | 任务 | 报告 | 任务 | 报告 | 任务 |
|---|---|---|---|---|---|
| 1 提示条 | 1 | 8 悬停提示 | 4 | 15 局域网说明 | 4 |
| 2 进行中 | 1 | 9 草稿 | 5 | 16 下载进度 | 8 |
| 3 添加订阅 | 2 | 10 删除确认 | 4 | 17 按下样式 | 1 |
| 4 全局直连 | 3 | 11 排序 | 2 | 18 打开、复制 | 4 |
| 5 托盘通知 | 9 | 12 撤销规则 | 6 | 19 端口提示 | 4 |
| 6 空状态 | 2 | 13 人话 | 7 | | |
| 7 自动组 | 4 | 14 换语言 | 7 | | |
