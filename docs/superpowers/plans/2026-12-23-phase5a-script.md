# 第五阶段 5a 实现计划：全局脚本

**目标**：mihomo 与 CantaBox 订阅经用户的 `main(config, profileName)` 改写后再交给内核。

**做法**：脚本运行器是纯函数（`src/script.rs`）。引擎在 `config::build*` 之前先跑脚本、把结果序列化回 YAML，`build`/`build_cantabox` 一行不改。托盘每 2 秒比较脚本内容，变了就重新应用。

**依据**：`docs/superpowers/specs/2026-12-23-phase5a-script-design.md`。

**涉及文件**

- 新增：`src/script.rs`、`docs/superpowers/phase5/report-5a.md`
- 改：`Cargo.toml`（`rquickjs`）、`src/{main,config,store,engine,ipc,tray,platform}.rs`、`src/ui/{mod,model,settings}.rs`、`ui/{bridge,settings}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、`CLAUDE.md`

**约定**

- 分支 `phase5a`，每个任务提交一次，不推送。中文注释写“为什么”；刻意的简化留 `// ponytail:`。
- 每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；改了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。
- 看界面用 `scripts/dev-ui.sh`。**不要点“系统代理”和“TUN”开关。**
- 开发机上 Clash Verge 在跑，不要停它；只结束自己起的进程。
- 基线：发布版二进制 12 472 496 字节；`cargo test` 266 通过、1 忽略（4c 报告）。
- 用户的 `Script.js` 与其中的域名不进仓库。

---

### 任务 1：脚本运行器 `src/script.rs`

接口：

```rust
pub struct Script { pub source: String, pub profile: String }
/// 执行上限 5 秒、64 MiB
pub fn run(s: &Script, config: &serde_yaml_ng::Value) -> Result<serde_yaml_ng::Value, String>
fn run_limited(s, config, time: Duration, memory: usize) -> Result<Value, String>  // 测试用小上限
```

- [ ] 加依赖 `rquickjs = "0.15"`，`main.rs` 加 `mod script;`
- [ ] 写失败测试（表驱动）：`rewrites_and_keeps_order`（改数组和映射，原有键顺序不变；`const main = () => …`；给未声明变量赋值不报错；`console.log` 不报错；订阅名带引号和反斜杠原样拿到）；`bad_scripts_are_errors`（语法错、没有 `main`、抛异常且带行号、返回 `undefined`/数组/数字、`async main`、死循环、超内存、无限递归）
- [ ] `cargo test script::` 预期编译失败
- [ ] 实现：`Runtime` + `set_memory_limit`、`set_max_stack_size`、`set_interrupt_handler`（到点返回 true）；`EvalOptions { strict: false, filename: "script.js" }`；先求值 `console` 垫片（独立一次求值，不挤占脚本行号），再求值脚本，再取 `main`；配置 `serde_json::to_string` → `json_parse` → 调用 → `json_stringify` → `serde_json::from_str::<serde_yaml_ng::Value>`；返回值先查 `is_promise`，再查是对象且不是数组；错误信息带 `script.js:行号`
- [ ] `cargo test script::` 通过
- [ ] 提交 `feat: run a verge-style global script`

### 任务 2：接进配置流程

文件：`src/config.rs`

```rust
/// 全局脚本作用于解析后的订阅（5a 设计 §1），返回值再交给 build / build_cantabox
pub fn run_script(sub_yaml: &str, script: &crate::script::Script, cantabox: bool) -> Result<String, String>
```

- [ ] 测试 `script_cannot_override_client_settings`（脚本写 `mixed-port`、`secret`、`external-controller`、`allow-lan`，`build` 后都是客户端的值）、`script_nodes_reach_the_relay`（脚本加一个 naive 节点，`build_cantabox` 的中转里有它）、`newer_format_is_refused_before_the_script`
- [ ] 跑测试预期失败 → 实现（`parse` → CantaBox 时 `check_version` → `script::run` → `serde_yaml_ng::to_string`）→ 通过
- [ ] 提交 `feat: apply the script to parsed subscriptions`

### 任务 3：引擎、设置与托盘

文件：`src/store.rs`、`src/engine.rs`、`src/ipc.rs`、`src/tray.rs`、`src/ui/model.rs`（测试里的 `Status`）

- `Settings.script: bool`（缺省 false）；`Store::script_path()`、`Store::ensure_script() -> io::Result<PathBuf>`（不存在才写模板，0600）
- `Status.script: bool`、`Status.script_error: Option<String>`；`Inner.script_error`、`Inner.script_seen: Option<String>`
- `try_apply`：sing-box 分支之后，`s.script` 时读文件、记 `script_seen`、`config::run_script`、记 `script_error`
- `Engine::set_script(on)`：开时先 `ensure_script`，存设置，当前订阅是 mihomo/CantaBox 就 `apply_locked`；失败开关保持
- `Engine::poll_script() -> bool`：开关开、订阅适用、内容与 `script_seen` 不同才应用（先记下内容，免得应用在别处失败时每 2 秒重来）
- `Req::SetScript(bool)`；`tray.rs` 另起线程每 2 秒 `poll_script`，为真时刷新菜单

- [ ] 测试 `ensure_script_writes_template_once`（并进 `store` 测试；模板经 `script::run` 原样返回配置；已有内容不覆盖；权限 0600）
- [ ] 测试 `script_rewrites_and_reloads_on_change`（真 mihomo）：开开关 → 节点出现在内核里且名字带订阅名；写坏脚本 → `poll_script` 为真、`script_error` 有值、开关仍开、内核仍是旧配置；内容没变 → `poll_script` 为假；改好 → 生效且 `script_error` 清掉；关开关 → 配置回到原样
- [ ] 测试 `singbox_ignores_the_script`（需要两个内核）：脚本是坏的，sing-box 订阅照常应用
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] 提交 `feat: global script switch, reload on save`

### 任务 4：设置页

文件：`src/platform.rs`、`src/ui/{mod,settings}.rs`、`ui/{bridge,settings}.slint`、`.po`

- `platform::editor(os: &str) -> (&'static str, &'static [&'static str])` 与 `platform::edit_file(path) -> Result<(), String>`
- Bridge：`in property <bool> script; in property <string> script-error; callback set-script(bool); callback edit-script();`
- 设置页在“网络”之后加组“全局脚本”：`SettingRow`，说明、`Switch`、“编辑脚本”按钮、红字

- [ ] 测试 `editor_never_executes_the_script`（表驱动三个系统：Windows 是 `notepad.exe`，macOS `open -t`，Linux `xdg-open`）
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] 接线与 `.slint`、补英文译文；`cargo test`（含 `every_tr_string_has_english`）通过
- [ ] `scripts/dev-ui.sh` 看设置页：中英、亮暗
- [ ] 提交 `feat: global script card on the settings page`

### 任务 5：验收与报告

- [ ] 隔离数据目录里放用户的 `Script.js` 副本，打开开关，核对内核拿到的配置与代理页；改坏、改好各一次；做完删掉副本
- [ ] `cargo build --release` 记二进制大小；`scripts/measure-run-macos.sh` 量内存
- [ ] `cargo test`、`cargo clippy --all-targets`、`CROSS_CMD=clippy scripts/check-cross.sh`
- [ ] 写 `docs/superpowers/phase5/report-5a.md`，更新 `CLAUDE.md` 进度与模块分工
- [ ] 提交 `docs: phase 5a report`
