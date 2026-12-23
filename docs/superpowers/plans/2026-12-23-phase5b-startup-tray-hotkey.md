# 第五阶段 5b 实现计划：开机启动、静默启动、托盘切节点、热键

**目标**：登录后自动启动、可选启动时不开窗、托盘里能切节点、六个动作能绑全局热键。

**做法**：开机启动是三个平台各写一个当前用户级的启动项，生成函数是纯函数；窗口进程直接调，不经托盘。托盘节点和热键都在托盘进程，复用现有的 `proxy_groups`、`Engine::select` 和托盘回调。

**依据**：`docs/superpowers/specs/2026-12-23-phase5b-startup-tray-hotkey-design.md`。

**涉及文件**

- 新增：`src/hotkey.rs`、`docs/superpowers/phase5/report-5b.md`
- 改：`Cargo.toml`、`src/{main,platform,macos,linux,windows,store,engine,ipc,tray}.rs`、`src/ui/{mod,model,settings}.rs`、`ui/{tray,bridge,settings}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、`scripts/{dev-ui,measure-run-macos}.sh`、主设计文档、`CLAUDE.md`

**约定**

- 分支 `phase5b`，每个任务提交一次，不推送。中文注释写“为什么”；刻意的简化留 `// ponytail:`。
- 每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；改了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。
- 看界面用 `scripts/dev-ui.sh`。**不要点“系统代理”和“TUN”开关。** 开发机上别的代理软件不要停。

---

### 任务 1：开机启动（平台层）

```rust
// macos.rs / linux.rs / windows.rs，所有平台都编译并带单测
pub fn launch_agent(exe: &str) -> String;     // plist：ProgramArguments、RunAtLoad、AbandonProcessGroup、ProcessType=Interactive
pub fn desktop_entry(exe: &str) -> String;    // Exec 按桌面项规范加引号与转义
pub fn run_value(exe: &str) -> String;        // "C:\…\cantabox-gui.exe"
// platform.rs
pub fn autostart_enabled() -> bool;
pub fn set_autostart(on: bool) -> Result<(), String>;
fn set_entry(path: &Path, content: Option<&str>) -> std::io::Result<()>;  // None = 删
fn entry_matches(path: &Path, content: &str) -> bool;
```

- [ ] 失败测试：`launch_agent_escapes_and_abandons_group`（路径含 `&<>`；用 `plutil -lint` 在 macOS 上验语法）、`desktop_entry_quotes_exec`（空格、`"`、`$`、`\`、`%`）、`run_value_is_quoted`、`autostart_entry_roundtrip`（tempdir：没有 → 关；写 → 开；内容是别的程序 → 关；删两次不报错）
- [ ] `cargo test autostart launch_agent desktop_entry run_value` 预期编译失败 → 实现 → 通过
- [ ] 提交 `feat: start at login`

### 任务 2：静默启动与“再次启动即开窗”

- `Settings.silent_start: bool`、`Status.silent_start`、`Engine::set_silent_start(on)`、`Req::{SetSilentStart(bool), ShowWindow}`
- `ipc::serve(engine, dir, token, on_after: impl Fn(After))`，`enum After { Nothing, Changed, ShowWindow }`：读请求是 `Nothing`，改动类是 `Changed`（托盘马上刷新菜单，替换现在只管 `SetLang` 的 `on_lang`）
- `tray::run`：拿不到锁 → 发 `ShowWindow` 后退出；`!silent_start` → 启动时 `invoke_open_window`

- [ ] 失败测试（`ipc.rs`）：`requests_report_what_changed`（`Status` → `Nothing`、`SetSilentStart` → `Changed` 且设置落盘、`ShowWindow` → `After::ShowWindow`）；（`store.rs`）旧设置文件读出 `silent_start == false`
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] `scripts/dev-ui.sh` 写 `"silent_start":true`（旧文件缺这个键就补上）；`measure-run-macos.sh` 量托盘前杀掉自动开的窗口
- [ ] 提交 `feat: silent start, second launch opens the window`

### 任务 3：托盘节点菜单

- `Engine::groups() -> Vec<model::Group>`：只要手动组；内核没跑返回空；请求在引擎锁外发
- `tray.slint`：`TrayGroup { name, nodes: [TrayNode] }`、`TrayNode { name, current }`、`callback select-node(string, string)`、“节点”子菜单里嵌套 `for`
- `tray.rs`：`refresh` 带上组；UI 线程记住上一份 `Vec<Group>`，变了才 `set_groups`

- [ ] 失败测试：`engine.rs` 并进一个真内核用例——没起内核 `groups()` 为空；起来后只有手动组、`now` 正确；`select` 后 `now` 跟着变。`tray.rs`：`node_menu_marks_current`（`Vec<Group>` → 菜单数据）
- [ ] 跑测试预期失败 → 实现 → 通过（同时坐实 Slint 嵌套 `for` 子菜单能编译）
- [ ] 提交 `feat: pick nodes from the tray menu`

### 任务 4：组合键（纯函数）`src/hotkey.rs`

```rust
pub const ACTIONS: [&str; 6] = ["window", "sysproxy", "tun", "rule", "global", "direct"];
pub fn parse(s: &str) -> Result<HotKey, String>;              // 必须带 control/alt/meta
pub enum Recorded { Ignore, Leave, Cancel, Clear, Set(String), Invalid(String) }
pub fn record(ctrl: bool, alt: bool, shift: bool, meta: bool, code: &str) -> Recorded;
pub fn label(s: &str, os: &str) -> String;                    // ⌃⌥P / Ctrl+Alt+P
pub fn plan(cfg: &BTreeMap<String, String>) -> (Vec<(String, HotKey)>, BTreeMap<String, String>);
```

- [ ] 加依赖 `global-hotkey = "0.11"`，`main.rs` 加 `mod hotkey;`
- [ ] 失败测试（表驱动）：`record_cases`（修饰键忽略；Esc 取消；Backspace/Delete 清除；Tab 放行；单字母和 Shift+字母无效；`Ctrl+Alt+P`、`Cmd+Shift+F5` 通过且 `parse` 得回来）、`label_cases`、`plan_reports_bad_and_duplicate_entries`（手改坏的设置文件）
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] 提交 `feat: parse and record hotkey combos`

### 任务 5：引擎与托盘注册热键

- `Settings.hotkeys: BTreeMap<String, String>`；`Status.hotkeys`、`Status.hotkey_errors`
- `Engine::set_hotkey(action, Option<&str>)`（未知动作、组合不合法、和别的动作重复 → Err）、`Engine::set_hotkey_errors(map)`（单独的锁，UI 线程不能等引擎大锁）
- `Req::SetHotkey { action, keys }`、`After::Hotkeys`
- `hotkey::Registrar`（托盘 UI 线程的 thread_local，事件循环起来后建）：`apply(cfg) -> 错误表`、`action_of(id)`
- `tray.rs`：按下事件 → `invoke_from_event_loop` → 调现成的托盘回调；`mode_switch` 为假时忽略模式热键。`After::Hotkeys` 时等 UI 线程注册完再回应答，窗口随后读到的状态里就带错误

- [ ] 失败测试（`engine.rs`）：`set_hotkey_cases`（存、清、重复、未知动作、不带修饰键）
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] 提交 `feat: global hotkeys in the tray process`

### 任务 6：设置页

- `slint` 加 feature `unstable-winit-030`
- Bridge：`autostart`、`silent-start`、`set-autostart`、`set-silent-start`；`struct HotkeyRow { action, title, keys, error }`、`hotkeys`、`recording`、`hotkey-hint`、`record-hotkey(string)`、`clear-hotkey(string)`
- 设置页“通用”加两行开关，“网络”前加“热键”组（每行：录入按钮、清除按钮、红字）
- `ui/settings.rs`：开机启动直接调 `platform`；`on_winit_window_event` 在 `recording` 非空时接管键盘（用 `physical_key`），鼠标按下和失焦取消

- [ ] 加 `.slint` 文字后跑 `cargo test every_tr_string_has_english` 预期失败 → 补 `.po` → 通过
- [ ] `cargo test`、`clippy`、`check-cross` 通过
- [ ] 提交 `feat: startup switches and hotkey recorder on the settings page`

### 任务 7：验收与文档

- [ ] macOS 实跑（隔离 HOME）：静默启动开/关、再次启动开窗、托盘节点切换与代理页一致、开机启动开关写出的 plist 过 `plutil -lint`、录热键并触发；`scripts/measure-run-macos.sh` 量内存，记二进制大小
- [ ] 写 `docs/superpowers/phase5/report-5b.md`，更新主设计 §12、`CLAUDE.md` 当前进度
- [ ] 提交 `docs: phase 5b report`
