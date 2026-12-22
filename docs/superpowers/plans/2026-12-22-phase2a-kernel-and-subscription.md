# 第二阶段 2a：mihomo 订阅与内核 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 只用 mihomo 类型订阅（普通 Clash 订阅），做出不开 TUN 就能日常使用的版本：订阅拉取与处理流程、内核启停与自检回滚、系统代理、内核看护、最简托盘菜单与订阅页。

**Architecture:** 托盘进程持有 `Engine`（订阅库、内核进程、系统代理的唯一所有者）；窗口进程经本地套接字（`interprocess`，每条请求带令牌）向托盘发命令，流量/代理组直接读 mihomo 的 Clash API。所有改动配置的操作走同一个 `Engine::apply`：生成候选配置 → `mihomo -t` 自检 → 重载或启动 → 成功才升级为 `good.yaml`，失败保留旧的。

**Tech Stack:** 在现有 Slint 之上新增：`serde` + `serde_json`（设置、订阅元数据、套接字消息）、`serde_yaml_ng`（解析并改写 Clash 配置）、`ureq`（订阅拉取与 Clash API，阻塞式够用，无需异步运行时）、`interprocess`（标准库没有 Windows 命名管道）、`getrandom`（内核密钥与套接字令牌）。

**Spec:** `docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`（§4 订阅与内核、§7 进程结构、§8 安全中与本阶段有关的几条、§9 系统功能、§12 第二阶段）。

**范围：** 本计划只做 2a。sing-box 类型、CantaBox 超集类型、兼容模式、全局脚本（第五阶段）、TUN（第三阶段）都不在内。存储格式预留 `kind` 字段（缺省 `mihomo`），2b 直接加值。

## Global Constraints

- 单个 crate，按模块划分，不拆 workspace；GPL-3.0（§7、§10）。
- 窗口不直接切换节点，必须经托盘；测速和断开连接可以直接调内核（§7）。
- 端口、控制接口地址、密钥在订阅内容之后写入，订阅改不了（§4）。控制接口只监听 `127.0.0.1`，密钥每次启动随机，不放命令行参数以外的地方；密钥只通过套接字传给窗口（§7、§8）。
- 订阅地址等同密码：文件权限 0600，日志与报错里只显示域名（§8）。
- 拉取先直连，失败再经本地代理端口重试；没有 `Profile-Update-Interval` 时每 24 小时更新；应用启动用本地保存的上一份订阅，不等网络（§4）。
- mihomo 类型的 User-Agent 为 `clash.meta/<内核版本>`，不得含 `cantabox`（§4）。
- 读取 `Subscription-Userinfo`、`Profile-Update-Interval`、`Content-Disposition`、`Profile-Title`（§4）。
- 返回内容与所选类型对不上（JSON、base64 链接列表、HTML）时直接说明并建议换类型（§4）。
- 托盘正常退出时停掉内核并恢复系统代理；托盘崩溃时内核继续跑，重启后接管（§7）。系统代理在异常退出后下次启动时恢复（§9）。
- 设置一个文件、订阅各一个文件，不用数据库（§7）。
- 注释用中文写“为什么”；刻意的简化留 `// ponytail:`；新依赖要有理由（CLAUDE.md）。
- 凭据、订阅地址、服务器 IP 不进仓库。

## Review Focus

- 订阅返回 JSON / base64 链接列表 / HTML 错误页：必须报“类型不对”，且不覆盖本地上一份可用订阅（Task 2、Task 5 测试）。
- 候选配置自检失败，或内核已在跑时重载失败：旧配置继续生效、代理不断、错误回报给调用方（Task 4、Task 5 测试）。
- 托盘被 `kill -9` 后重启：必须接管仍在跑的内核而不是再起一个（端口冲突），内核被杀后看护要把它拉起来（Task 4、Task 5 测试）。
- 内核起不来或托盘退出时系统代理必须关掉，否则整机断网；托盘崩溃留下“已设置系统代理”标记而内核已死时，下次启动要先关掉（Task 5、Task 6）。
- 订阅里带 `tun`、`external-ui`、`port`/`socks-port`、`external-controller-unix`、`allow-lan` 等字段：必须被覆盖或删除，不能让订阅改变监听面（Task 3 测试）。
- 两个订阅都有 `PROXY` 组：切换订阅后各自记住的选择互不覆盖（Task 5 测试）。

## 文件结构

| 文件 | 职责 |
|---|---|
| `src/store.rs`（新） | 数据目录、`Settings`、订阅元数据与正文的读写（原子写、0600）、`run.json` |
| `src/subscription.rs`（新） | 拉取、响应头解析、内容类型判断、域名脱敏 |
| `src/config.rs`（新） | 订阅 YAML + 设置 + 运行信息 → mihomo 配置，纯函数 |
| `src/kernel.rs`（新） | 找二进制、自检、启动/停止/接管、Clash API 客户端 |
| `src/sysproxy.rs`（新） | 三平台开关系统代理 |
| `src/engine.rs`（新） | `Engine`：处理流程、回滚、看护、订阅与选择的状态机 |
| `src/ipc.rs`（新） | 消息类型、服务端线程、客户端函数 |
| `src/tray.rs`、`src/ui.rs`、`ui/*.slint`（改） | 接线、菜单、订阅页与代理组页 |

---

### Task 1: 数据目录与存储

**Files:** Create `src/store.rs`；Modify `src/main.rs`（`mod store;`）、`src/tray.rs`（用 `store::data_dir()` 替换 `lock_dir`，删掉那条 ponytail）；`Cargo.toml` 加 `serde`（derive）、`serde_json`、`getrandom`。

**Interfaces:**
- Produces（`store.rs`）：
  - `pub fn data_dir() -> PathBuf`：macOS `~/Library/Application Support/cantabox-gui`，Windows `%APPDATA%\cantabox-gui`，其他 `$XDG_DATA_HOME` 或 `~/.local/share` 下的 `cantabox-gui`。
  - `pub fn random_hex(bytes: usize) -> String`
  - `#[derive(Serialize, Deserialize, Clone)] pub struct Settings { pub mixed_port: u16 /*默认 7890*/, pub mode: String /*"rule"|"global"|"direct"，默认 "rule"*/, pub system_proxy: bool, pub active: Option<String> }`，全部 `#[serde(default)]`。
  - `#[derive(Serialize, Deserialize, Clone)] pub struct SubMeta { pub id: String, pub name: String, pub url: String, #[serde(default)] pub kind: String /*缺省 "mihomo"*/, pub ua: Option<String>, pub updated_at: u64 /*unix 秒*/, pub interval_h: u64 /*缺省 24*/, pub used: Option<u64>, pub total: Option<u64>, pub expire: Option<u64>, #[serde(default)] pub selected: BTreeMap<String, String> /*策略组名→节点名*/ }`
  - `pub struct Store { dir: PathBuf }`，方法：`new(dir) -> io::Result<Store>`（建目录，Unix 下 0700）、`load_settings() -> Settings`（文件缺失/损坏返回默认）、`save_settings(&Settings) -> io::Result<()>`、`list_subs() -> Vec<SubMeta>`、`save_sub(&SubMeta, body: Option<&str>)`、`read_body(id) -> io::Result<String>`、`remove_sub(id)`、`mihomo_dir() -> PathBuf`（`<dir>/mihomo`，建好）、`token() -> io::Result<String>`（不存在则生成写入 `ipc.token`）。
  - `#[derive(Serialize, Deserialize)] pub struct RunInfo { pub pid: u32, pub port: u16, pub secret: String, pub proxy_applied: bool }`；`Store::load_run() -> Option<RunInfo>`、`save_run(&RunInfo)`、`clear_run()`。
- 文件布局：`settings.json`、`subs/<id>.json`（元数据）、`subs/<id>.yaml`（正文）、`run.json`、`ipc.token`、`tray.lock`、`mihomo/`；`id` 为 `random_hex(4)`。所有写入先写 `.tmp` 再 `rename`；含订阅地址或密钥的文件在 Unix 下 0600。

- [ ] **Step 1: 测试（`store.rs` 内 `mod tests`，用 `tempfile`）**
  - `settings_roundtrip_and_defaults`：空目录 `load_settings()` 等于 `mixed_port == 7890 && mode == "rule" && !system_proxy`；保存后重读相等；写入损坏 JSON 后重读得默认值。
  - `sub_roundtrip_and_list`：`save_sub` 两个后 `list_subs().len() == 2`，`read_body` 返回原文；`remove_sub` 后剩一个；元数据缺 `kind` 字段时读出 `"mihomo"`。
  - `sub_files_are_0600`（`#[cfg(unix)]`）：元数据与正文文件权限 `& 0o777 == 0o600`，数据目录 `0o700`。
  - `token_is_stable`：连续两次 `token()` 相同且长度 32。
- [ ] **Step 2: 运行确认失败** `cargo test store::` 预期编译失败/测试失败。
- [ ] **Step 3: 实现 `store.rs`**。损坏的设置/元数据文件按默认值处理而不是报错（启动不能被一个坏文件挡住）；`data_dir()` 里读不到家目录时回落到 `std::env::temp_dir()`。
- [ ] **Step 4: 改 `tray.rs`**：`acquire_lock(&store::data_dir())`；现有三个测试保持通过。
- [ ] **Step 5: 运行** `cargo test` 预期全绿。
- [ ] **Step 6: 提交** `git commit -m "feat: data dir and store"`

---

### Task 2: 订阅拉取与内容判断

**Files:** Create `src/subscription.rs`；`Cargo.toml` 加 `ureq`；`src/main.rs` 加 `mod subscription;`。

**Interfaces:**
- Consumes: `store::SubMeta`。
- Produces：
  - `pub struct Fetched { pub body: String, pub title: Option<String>, pub interval_h: Option<u64>, pub used: Option<u64>, pub total: Option<u64>, pub expire: Option<u64> }`
  - `pub fn fetch(url: &str, ua: &str, proxy_port: Option<u16>) -> Result<Fetched, String>`：先直连（超时 15 秒），失败且 `proxy_port` 为 `Some(p)` 时经 `http://127.0.0.1:p` 重试；错误文字只含域名（`host_of(url)`），不含完整地址。
  - `pub fn check_clash(body: &str) -> Result<(), String>`：JSON（以 `{`/`[` 开头）→ 提示“看起来是 sing-box/JSON 格式，请换订阅类型”；整段是 base64 且解码后含 `://` → 提示“是链接列表，请换订阅类型”；以 `<` 开头 → “返回了网页，检查订阅地址”；YAML 无 `proxies` 且无 `proxy-providers` → “不是 Clash 配置”；含 `type: naive` 的节点 → 提示“含 naive 节点，请改用 CantaBox 类型”。
  - `pub fn parse_userinfo(h: &str) -> (Option<u64>, Option<u64>, Option<u64>)`：`upload=1; download=2; total=10; expire=1700000000` → `used = upload+download`。
  - `pub fn parse_title(content_disposition: Option<&str>, profile_title: Option<&str>) -> Option<String>`：`Profile-Title` 优先（支持 `base64:` 前缀），其次 `filename*=UTF-8''<百分号编码>`，再次 `filename="x.yaml"` 去扩展名。
  - `pub fn host_of(url: &str) -> String`：取域名，解析失败返回 `"<invalid url>"`。
  - `pub fn default_ua(mihomo_version: &str) -> String` → `clash.meta/<version>`。
- 注意：`ureq` 默认不要开会拉大二进制的多余特性；先试默认特性，`cargo build --release` 后看体积，增量超过 3 MB 再裁。

- [ ] **Step 1: 测试**
  - `userinfo_parsing`：上面的例子得 `(Some(3), Some(10), Some(1700000000))`；缺字段得 `None`。
  - `title_priority`：三种来源各一例，`Profile-Title: base64:5qyi6L+O` → `欢迎`。
  - `host_of_hides_secrets`：`https://a.example.com/sub?token=SECRET` → `a.example.com`；`fetch` 对不可达地址的错误字符串 `!contains("SECRET")`（用 `http://127.0.0.1:1/x?token=SECRET`，端口 1 必拒绝）。
  - `check_clash_rejects_wrong_types`：JSON、base64（`vmess://x` 的 base64）、`<html>`、无 proxies 的 YAML、含 `type: naive` 的 YAML 各自失败且提示含对应关键词；最小合法 YAML `proxies: []` 通过。
  - `fetch_local_server`：测试里用 `std::net::TcpListener` 起一个返回固定响应和头的线程，断言 `Fetched` 各字段，并断言请求里 `User-Agent` 为传入值。
- [ ] **Step 2: 运行确认失败**
- [ ] **Step 3: 实现**。base64 判断：去掉空白后全在 `[A-Za-z0-9+/=_-]` 且 `base64` 解码成功才算；解码用自己的十几行实现，不为这点事加依赖（`// ponytail: 只判断“像不像链接列表”，不解码使用`）。
- [ ] **Step 4: 运行** `cargo test subscription::` 预期通过。
- [ ] **Step 5: 提交** `git commit -m "feat: subscription fetch and content check"`

---

### Task 3: 生成 mihomo 配置

**Files:** Create `src/config.rs`；`Cargo.toml` 加 `serde_yaml_ng`；`src/main.rs` 加 `mod config;`。

**Interfaces:**
- Consumes: `store::Settings`。
- Produces：`pub struct RunParams { pub controller_port: u16, pub secret: String }`；`pub fn build(sub_yaml: &str, s: &Settings, r: &RunParams) -> Result<String, String>`。
- 行为（纯函数，写入顺序即优先级，订阅改不了）：
  - 解析为映射，顶层不是映射则报错。
  - 删除：`port`、`socks-port`、`redir-port`、`tproxy-port`、`external-ui`、`external-ui-url`、`external-ui-name`、`external-controller-unix`、`external-controller-tls`、`external-controller-cors`、`secret`、`authentication`、`cantabox`（2b 才用到，现在删掉无害）。
  - 写入：`mixed-port = s.mixed_port`、`allow-lan = false`、`bind-address = "127.0.0.1"`、`external-controller = "127.0.0.1:<port>"`、`secret`、`mode = s.mode`、`tun.enable = false`（若存在 `tun` 映射；第三阶段才开放 TUN）、`log-level` 缺省 `warning`（订阅写了就沿用）。
  - 其余字段原样保留。

- [ ] **Step 1: 测试**
  - `overrides_listeners`：输入含 `port: 1`、`socks-port: 2`、`allow-lan: true`、`external-controller: 0.0.0.0:9090`、`secret: x`、`external-ui: /tmp`、`tun: {enable: true, stack: gvisor}`、`mode: global`，设置 `mode = "rule"`、`mixed_port = 7890`；输出重新解析后：无 `port`/`socks-port`/`external-ui`；`mixed-port == 7890`；`allow-lan == false`；`external-controller == "127.0.0.1:12345"`（参数里给的）；`secret` 为参数值；`mode == "rule"`；`tun.enable == false` 且 `tun.stack` 保留。
  - `keeps_proxies_and_rules`：`proxies`、`proxy-groups`、`rules` 内容逐项相等。
  - `rejects_non_mapping`：`"- a"` 报错。
- [ ] **Step 2–4:** 失败 → 实现（`serde_yaml_ng::Mapping` 操作）→ `cargo test config::` 通过。
- [ ] **Step 5: 提交** `git commit -m "feat: build mihomo config from subscription"`

---

### Task 4: 内核模块

**Files:** Create `src/kernel.rs`；`Cargo.toml` 无新增；`src/main.rs` 加 `mod kernel;`。

**Interfaces:**
- Consumes: `store::{Store, RunInfo}`、`config::RunParams`。
- Produces：
  - `pub fn find_binary(store: &Store) -> Result<PathBuf, String>`：顺序：环境变量 `CANTABOX_MIHOMO`；可执行文件同目录的 `mihomo[.exe]`；`<data>/bin/mihomo[.exe]`。都没有时报错并列出查找位置。`// ponytail: 随包附带在第六阶段，现在只靠这三处`。
  - `pub fn version(bin: &Path) -> Result<String, String>`：解析 `mihomo -v` 首行里的 `v1.19.35` 形式。
  - `pub fn check(bin: &Path, home: &Path, config: &Path) -> Result<(), String>`：`mihomo -t -d <home> -f <config>`，失败返回其输出中最后几行（不含订阅地址）。
  - `pub fn free_port() -> u16`：绑定 `127.0.0.1:0` 取端口后释放。
  - `pub struct Api { pub port: u16, pub secret: String }`，方法（都带 `Authorization: Bearer`，超时 3 秒，`127.0.0.1` 且不走任何代理）：`alive(&self) -> bool`（`GET /version`）、`reload(&self, path: &Path) -> Result<(), String>`（`PUT /configs?force=true`，body `{"path": "<绝对路径>"}`）、`set_mode(&self, mode: &str)`（`PATCH /configs`）、`proxies(&self) -> Result<serde_json::Value, String>`、`select(&self, group: &str, name: &str)`（`PUT /proxies/<group>`，组名做百分号编码）。
  - `pub struct Kernel { pub api: Api, pid: u32, child: Option<Child> }`，方法：`spawn(bin, home, config, params: &RunParams, log: &Path) -> Result<Kernel, String>`（`-d home -f config`，stdout/stderr 追加到 `log`；轮询 `alive()` 最长 15 秒，超时则杀掉并报错，附日志末尾几行）、`adopt(info: &RunInfo) -> Option<Kernel>`（用 `info.port` 与 `info.secret` 调 `alive()`，通过才算接管；密钥匹配本身就是身份核对，不再比对路径）、`pid(&self) -> u32`、`exited(&mut self) -> bool`（有 `child` 用 `try_wait`，接管的则只看 `alive()`）、`stop(&mut self)`（有 `child` 则 `kill`+`wait`；接管的按 pid 调 `kill`/`taskkill /PID /F`）。
- Windows 上给子进程设 `CREATE_NO_WINDOW`（`std::os::windows::process::CommandExt`），不弹黑窗。

- [ ] **Step 1: 测试**（需要真实内核的测试读 `CANTABOX_MIHOMO`，未设置则找 `spikes/relay/bin/mihomo`，都没有就 `eprintln!` 跳过并 `return`；不要 `#[ignore]`，在 CI 无内核时也不失败）
  - `version_parses`：对固定字符串 `"Mihomo Meta v1.19.35 darwin arm64 ..."` 的解析函数（把解析拆成纯函数 `parse_version(&str)`）得 `1.19.35`。
  - `check_rejects_bad_config`：对 `proxies: [{name: a, type: naive}]` 的配置 `check` 返回 `Err`；对 `proxies: []` 返回 `Ok`。
  - `spawn_alive_stop`：`spawn` 最小配置（Task 3 的 `build` 输出），`api.alive()` 为真；`reload` 到另一份合法配置成功；`reload` 到不存在的路径返回 `Err` 且 `alive()` 仍为真；`stop` 后 `alive()` 为假。
  - `adopt_after_owner_dropped`：`spawn` 后用 `RunInfo` 构造 `adopt` 得到 `Some`；对旧 `Kernel` 做 `std::mem::forget` 模拟托盘被杀（内核仍在）；`adopt` 的 `stop` 能杀掉它；错误密钥 `adopt` 得 `None`。
- [ ] **Step 2–4:** 失败 → 实现 → `cargo test kernel::` 通过（本机有 `spikes/relay/bin/mihomo`，应实际跑起来）。
- [ ] **Step 5: 提交** `git commit -m "feat: kernel process and clash api"`

---

### Task 5: Core 与处理流程

**Files:** Create `src/engine.rs`；`src/main.rs` 加 `mod engine;`（不叫 `core`，会和内置 crate 同名）。

**Interfaces:**
- Consumes: Task 1–4 的全部接口、`sysproxy::set(port: u16, on: bool) -> Result<(), String>`（Task 6 提供；本任务测试里用 `Engine::with_sysproxy(Box<dyn Fn(u16, bool) -> Result<(), String> + Send>)` 注入假的）。
- Produces：`pub struct Engine`（内部 `Mutex`，`Arc` 共享，所有方法 `&self`），方法：
  - `Engine::new(store: Store) -> Arc<Engine>`。
  - `start(&self) -> Result<(), String>`：读 `run.json`；能 `adopt` 就接管并只做选择恢复；否则若 `run.json.proxy_applied` 先关系统代理；然后用本地上一份订阅 `apply`（无订阅或无激活订阅时只返回 `Ok`，内核不起）。**不等网络**。
  - `apply(&self) -> Result<(), String>`：流程见下。
  - `add_sub(&self, name: &str, url: &str, ua: Option<String>) -> Result<String, String>`（拉取+`check_clash` 通过才保存，返回 id；若是第一个订阅则自动激活并 `apply`）。
  - `update_sub(&self, id: &str) -> Result<(), String>`：拉取在锁外进行；失败或 `check_clash` 不通过时不改本地文件；成功后保存，若是激活订阅则 `apply`，`apply` 失败时把订阅正文换回更新前的那一份。
  - `activate(&self, id: &str) -> Result<(), String>`（`apply` 失败时 `Settings.active` 退回原值）、`remove_sub(&self, id: &str)`（激活中的订阅不能删，报错）、`set_mode(&self, m: &str)`（存设置 + `api.set_mode`）、`set_system_proxy(&self, on: bool) -> Result<(), String>`、`select(&self, group: &str, name: &str) -> Result<(), String>`（写入当前订阅 `selected` 并 `api.select`）、`status(&self) -> Status`、`subs(&self) -> Vec<SubMeta>`、`tick(&self)`、`shutdown(&self)`。
  - `#[derive(Serialize, Deserialize, Clone)] pub struct Status { pub running: bool, pub error: Option<String>, pub controller: String, pub secret: String, pub mode: String, pub system_proxy: bool, pub active: Option<String>, pub mixed_port: u16 }`。
- `apply` 流程（对应设计 §4）：
  1. 取激活订阅正文（没有则报错）。已有内核则沿用其 `controller_port`/`secret`，否则 `free_port()` + `random_hex(16)`。
  2. `config::build` → 写 `<mihomo_dir>/candidate.yaml` → `kernel::check`。失败：返回错误，**不动**运行中的内核与 `good.yaml`。
  3. 内核在跑：`api.reload(candidate)`；失败返回错误，旧配置继续生效。内核没跑：`Kernel::spawn(.., candidate)`；失败则尝试用 `good.yaml` 起；仍失败则关系统代理并返回错误。
  4. 成功：`candidate.yaml` 改名为 `good.yaml`；写 `run.json`（`proxy_applied` 沿用）；对 `selected` 里每一项调用 `api.select`（忽略个别失败，组或节点已不存在是正常的）；按 `Settings.system_proxy` 设置系统代理。
- `tick`（由托盘每 10 秒在后台线程调用）：检测挂钟与单调时钟的差值 > 5 秒视为刚唤醒；内核已退出或唤醒后 `alive()` 为假则 `apply` 重启（失败只记 `error`，下一个 tick 继续试 `// ponytail: 无退避，10 秒固定间隔；要退避时在这里加计数`）；激活订阅 `updated_at + interval_h*3600 < now` 则 `update_sub`。
- `shutdown`：停内核、关系统代理、`clear_run`。

- [ ] **Step 1: 测试**（`engine.rs` 内；用 Task 2 同款本地假订阅服务器 + 真实内核，找不到内核则跳过；假的系统代理记录调用序列）
  - `first_sub_activates_and_runs`：`add_sub` 本地服务器地址 → `status().running`、`active == Some(id)`，内核 API 可达。
  - `wrong_type_does_not_overwrite`：已有订阅后，服务器改为返回 JSON，`update_sub` 返回 `Err` 且 `read_body` 仍是旧正文。
  - `bad_candidate_keeps_old_config`：把订阅正文改成自检会失败的内容（含 `type: naive` 节点）并 `apply`，返回 `Err`，`status().running` 仍为真，`good.yaml` 内容不变。
  - `same_group_selection_isolated`：两个订阅都有 `PROXY` 选择组（各含 `a`、`b` 两个 direct 型节点），订阅 1 选 `b`、订阅 2 选 `a`；`activate` 来回切换后，内核里 `PROXY` 当前值始终等于各自记录的选择。
  - `adopts_running_kernel_after_tray_killed`：`start` 后 `std::mem::forget` 掉第一个 `Engine`（模拟被杀），新建 `Engine` 并 `start`：`kernel.pid()` 相同，没有第二个进程占用端口。
  - `tick_restarts_dead_kernel`：外部 `kill -9` 内核 pid 后调用 `tick`，`alive()` 重新为真。
  - `proxy_off_when_kernel_cannot_start`：没有任何 `good.yaml` 且候选配置自检失败时，假系统代理的最后一次调用是 `off`。
  - `stale_proxy_marker_cleared_on_start`：预置 `run.json{proxy_applied: true}` 且内核不可接管、设置里 `system_proxy == false`，`start` 后假系统代理收到 `off`。
- [ ] **Step 2: 运行确认失败**
- [ ] **Step 3: 实现 `engine.rs`**。锁只在读写内存状态时持有；网络拉取与 `check`/`spawn` 这类慢操作允许持锁（`apply` 本身要串行），但 `update_sub` 的拉取阶段不持锁。
- [ ] **Step 4: 运行** `cargo test engine::` 全绿；`cargo clippy --all-targets` 无新警告。
- [ ] **Step 5: 提交** `git commit -m "feat: engine with apply pipeline, rollback and watchdog"`

---

### Task 6: 系统代理

**Files:** Create `src/sysproxy.rs`；`src/main.rs` 加 `mod sysproxy;`；`src/engine.rs` 默认注入 `sysproxy::set`。

**Interfaces:**
- Produces：`pub fn set(port: u16, on: bool) -> Result<(), String>`，代理主机固定 `127.0.0.1`，HTTP、HTTPS、SOCKS 都指向 `mixed-port`；绕过列表为本机与私网（`localhost, 127.0.0.1, 10.*, 172.16.*–172.31.*, 192.168.*, *.local`）。
  - macOS：枚举 `networksetup -listallnetworkservices`（跳过首行说明与带 `*` 的已禁用项），对每个服务设 `-setwebproxy`、`-setsecurewebproxy`、`-setsocksfirewallproxy`、`-setproxybypassdomains` 及对应 `state on/off`。
  - Windows：`reg add HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` 写 `ProxyEnable`、`ProxyServer`、`ProxyOverride`。`// ponytail: 不调用 InternetSetOption 通知，部分程序要重开才生效；要立即生效时改用 windows-sys`。
  - Linux：`gsettings set org.gnome.system.proxy mode manual|none` 加 `http/https/socks` 的 host/port。`// ponytail: 只支持 GNOME 系；KDE 等以后按桌面环境分支`。
  - 其他平台函数用 `cfg` 提供，调用处不写 `cfg`；命令失败时错误里带命令名与 stderr。
- 本机只能验证 macOS；Windows/Linux 分支未经测试，在报告里如实写。

- [ ] **Step 1: 测试**：纯函数 `macos_services(list_output: &str) -> Vec<String>`（含说明行、带 `*` 项、含空格的名字如 `Wi-Fi`、`USB 10/100 LAN`）与 `bypass_list() -> Vec<&'static str>`，各一个单测。
- [ ] **Step 2–4:** 失败 → 实现 → 通过。
- [ ] **Step 5: 手动验证（macOS）**：写一个临时测试 `#[ignore]`（`cargo test sysproxy -- --ignored`）调用 `set(7890, true)`，用 `networksetup -getwebproxy Wi-Fi` 看到 `Enabled: Yes / 127.0.0.1 / 7890`，再 `set(7890, false)` 看到 `Enabled: No`。
- [ ] **Step 6: 提交** `git commit -m "feat: system proxy"`

---

### Task 7: 本地套接字

**Files:** Create `src/ipc.rs`；`Cargo.toml` 加 `interprocess`；`src/main.rs` 加 `mod ipc;`。

**Interfaces:**
- Consumes: `engine::{Engine, Status}`、`store::{Store, SubMeta}`。
- Produces：
  - `#[derive(Serialize, Deserialize)] pub enum Req { Status, Subs, AddSub { name: String, url: String, ua: Option<String> }, UpdateSub(String), Activate(String), RemoveSub(String), SetMode(String), SetSystemProxy(bool), Select { group: String, name: String } }`
  - `#[derive(Serialize, Deserialize)] pub enum Resp { Ok, Err(String), Status(Status), Subs(Vec<SubMeta>), Id(String) }`
  - 线路格式：一行一个 JSON；请求为 `{"token": "...", "req": <Req>}`；令牌不对直接断开不回复。
  - `pub fn serve(engine: Arc<Engine>, store_dir: &Path, token: String) -> io::Result<()>`：起后台线程接受连接，每个连接一个线程；`ListenerOptions` 名字：Unix 用 `<dir>/tray.sock`（先删旧文件，`chmod 0600`），Windows 用命名空间名 `cantabox-gui-<用户名>`。
  - `pub fn call(store_dir: &Path, token: &str, req: &Req) -> Result<Resp, String>`：窗口进程使用，3 秒连接超时不适用于本地套接字，请求读超时 60 秒（`AddSub` 要等拉取）。
- 订阅 URL 只在 `AddSub` 请求里出现；`Subs` 响应里把 `url` 替换成 `host_of(url)`（窗口不需要完整地址，少一处泄漏）。

- [ ] **Step 1: 测试**
  - `roundtrip_status`：假 `Engine`（无订阅，不起内核）+ `serve` 在临时目录；`call(.., Req::Status)` 得 `Resp::Status`，`running == false`。
  - `wrong_token_gets_nothing`：令牌错误时 `call` 返回 `Err`（连接被关闭，没有数据）。
  - `subs_hide_full_url`：engine 里有一个 URL 含 `?token=SECRET` 的订阅，`Resp::Subs` 序列化后的 JSON 不含 `SECRET`。
  - `socket_is_0600`（`#[cfg(unix)]`）：套接字文件权限 `& 0o077 == 0`。
- [ ] **Step 2–4:** 失败 → 实现 → `cargo test ipc::` 通过。
- [ ] **Step 5: 提交** `git commit -m "feat: local socket between tray and window"`

---

### Task 8: 托盘接线

**Files:** Modify `src/tray.rs`、`ui/tray.slint`、`src/ui.rs`（仅 Task 9 用到的参数传递，见下）。

**行为：**
- `tray::run`：取锁后 `Store::new(data_dir())` → `Engine::new` → `ipc::serve` → 后台线程 `engine.start()`（不阻塞菜单出现）→ 另一后台线程每 10 秒 `engine.tick()`。
- `TrayApp` 属性：`in property <bool> sysproxy`、`in property <string> mode`、`in property <string> status-text`（只读显示，菜单首行，`enabled: false`）。回调：`open-window`、`quit`、`toggle-sysproxy`、`set-mode(string)`、`update-active`。
- 菜单：状态行（“运行中 · <订阅名>”/“未运行：<错误首行>”）、打开窗口、系统代理（开时标题前加 `✓ `）、模式子菜单（规则/全局/直连，当前项加 `✓ `）、更新当前订阅、退出。
- 菜单回调在 UI 线程，**不得阻塞**：每个动作 `std::thread::spawn` 里调 `Engine` 方法，完成后用 `slint::invoke_from_event_loop` 刷新属性与状态行。
- `quit`：`engine.shutdown()`（停内核、关系统代理）后再 `kill` 窗口并退出事件循环。

- [ ] **Step 1: 测试**：把“状态 → 状态行文本”拆成纯函数 `status_text(&Status, active_name: Option<&str>) -> String`，测 运行中/未运行带错误/无订阅 三种。
- [ ] **Step 2–3:** 失败 → 实现与接线。
- [ ] **Step 4: 手动验证（macOS）**：`CANTABOX_MIHOMO=$PWD/spikes/relay/bin/mihomo cargo run`，菜单出现；见 Task 10 的完整清单。
- [ ] **Step 5: 提交** `git commit -m "feat: tray wiring"`

---

### Task 9: 窗口：订阅页与代理组页

**Files:** Modify `ui/window.slint`、`src/ui.rs`；删除第一阶段的假曲线（`curve`、`curve_path`、对应测试）和测试用输入框。

**行为：**
- 两个标签：**订阅**（列表：名称、域名、用量/到期、激活标记；按钮：添加（名称+地址两个输入框）、更新、设为当前、删除）、**代理**（每个 `Selector` 型策略组一行：组名 + 下拉框，当前值取自内核）。
- 窗口启动读 `store::data_dir()` 下的令牌，经 `ipc::call` 取 `Status`（含内核端口与密钥）；订阅操作都发给托盘；代理组列表用 `kernel::Api` 直接读 `GET /proxies`；**切换节点必须发 `Req::Select`**，不直接调内核。
- 所有套接字调用放后台线程，结果用 `invoke_from_event_loop` 回写；错误显示在页面底部一行。托盘不可达时显示“托盘未运行”。
- 窗口进程要对拉取失败等错误显示完整中文原因（来自 `Resp::Err`）。
- 保持软件渲染器与关窗即退出；改完要重量内存（Task 10）。

- [ ] **Step 1: 测试**：纯函数 `proxy_groups(v: &serde_json::Value) -> Vec<GroupRow>`（`GroupRow { name, now, all: Vec<String> }`），只保留 `type == "Selector"` 且排除内核内置的 `GLOBAL`；用一份内联 JSON 测；`format_usage(used, total, expire) -> String`（`1.5 GB / 100 GB · 到期 2027-01-01`，字段缺失时省略对应部分）测三例。
- [ ] **Step 2–3:** 失败 → 实现。
- [ ] **Step 4: 提交** `git commit -m "feat: subscription and proxy pages"`

---

### Task 10: 端到端验证、内存复测、文档

**Files:** Modify `docs/superpowers/phase1/report.md` 不动；新建 `docs/superpowers/phase2/report.md`；Modify `CLAUDE.md`（当前进度、新模块、命令里的 `CANTABOX_MIHOMO`、`ponytail:` 已有新增）与设计文档 §12 状态。

- [ ] **Step 1: 全量检查** `cargo test && cargo clippy --all-targets && cargo fmt --check`；`cargo build --release`（记录二进制大小与第一阶段对比）。
- [ ] **Step 2: macOS 手动清单**（用本机的真实订阅；订阅地址只在窗口里输入，不写入仓库、不贴进报告）：
  1. 无参数启动 → 托盘出现；窗口添加订阅 → 自动激活，状态行显示运行中。
  2. `curl -x http://127.0.0.1:7890 https://www.gstatic.com/generate_204 -I` 返回 204；开系统代理后 `networksetup -getwebproxy Wi-Fi` 为开。
  3. 代理页切换节点；切到另一订阅再切回，选择保持。
  4. `kill -9` 托盘 → 内核仍在；重新启动托盘 → 日志/进程列表显示只有一个 mihomo，状态“运行中”。
  5. `kill -9` 内核 → 10 秒内被拉起。
  6. 合盖睡眠一次后唤醒，代理可用。
  7. 菜单退出 → mihomo 进程消失，`networksetup -getwebproxy` 为关。
  8. 订阅页对一个返回 HTML 的地址（本地 `python3 -m http.server`）显示“返回了网页”，原订阅不变。
- [ ] **Step 3: 内存**：`scripts/measure-run-macos.sh` 复测托盘（现在含 `Engine`、线程、`ureq`）与窗口两个点，写入 `docs/superpowers/phase2/report.md`；若托盘关窗后超过 50 MB 或窗口超过 150 MB，如实写明并回来讨论，不硬压。
- [ ] **Step 4: 文档**：报告里写清已验证项、未验证项（Windows/Linux 的系统代理与套接字未测）、发现的设计与实现偏差；`CLAUDE.md` 更新进度与模块说明。
- [ ] **Step 5: 提交** `git commit -m "docs: phase 2a report and progress"`

## 自检记录

- 覆盖：§4 的拉取顺序/UA/响应头/类型判断/自检/回滚/启动不等网络/默认 24 小时；§7 的套接字、令牌、接管、选择经托盘；§9 的系统代理与托盘切换模式。**未覆盖且有意推迟：** 托盘切换节点（Slint 菜单是静态的，节点列表放在窗口里，2a 先如此）、sing-box/CantaBox 类型与兼容模式（2b）、`Profile-Update-Interval` 之外的手动更新入口以外的订阅调度（够用）。
- 类型一致：`RunParams`（Task 3）被 Task 4/5 使用；`Status`（Task 5）被 Task 7/8 使用；`Engine::with_sysproxy` 只在 Task 5 测试用。
