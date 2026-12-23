# 第四阶段 4b 实现计划：连接、规则、日志

**目标**：主窗口加连接、规则、日志三页。

**做法**：窗口直接读内核 Clash API，托盘只在状态应答里多带中转的控制接口。判断全部做成纯函数带单测；后台线程只写缓冲，UI 线程按 500 毫秒重画当前页。按页纵向切，每个任务做完都能用。

**依据**：`docs/superpowers/specs/2026-12-23-phase4b-conns-rules-logs-design.md`，稿子在同名日期的 `-phase4b-mockup/`。

**涉及文件**

- 改：`Cargo.toml`、`src/kernel.rs`、`src/engine.rs`、`src/platform.rs`、`src/tray.rs`（测试里的 `Status`）、`src/ui/{mod,model}.rs`、`ui/{app,bridge,window,widgets,home}.slint`、`CLAUDE.md`
- 新增：`src/ui/{live,rules,conns,logs}.rs`、`ui/{rules,conns,logs}.slint`、`docs/superpowers/phase4/report-4b.md`

**约定**

- 分支 `phase4b`。中文注释写“为什么”；刻意的简化留 `// ponytail:`；界面文字用 `@tr()`。
- 看界面用 `scripts/dev-ui.sh`。**不要点“系统代理”和“TUN”开关。**
- 开发机上 Clash Verge 在跑，不要停它；只结束自己起的进程。

---

### 任务 1：内核接口

文件：`src/kernel.rs`

- [ ] 测试 `conn_rules_logs_requests`（用现有 `fake_api`）：`connections()` 发 `GET /connections`；`close_connection("a b")` 发 `DELETE /connections/a%20b`；`rules()` 发 `GET /rules`；`logs("debug")` 发 `GET /logs?level=debug` 且逐行读到内容；404 时返回 `Err`
- [ ] 测试 `conns_rules_logs_against_real_kernels`：两个内核各起一次（同 `group_delay_and_traffic_against_real_kernels` 的起法，加 `mixed_port`），经混合端口向本机慢应答服务发请求，断言：`connections()` 里有一条，含 `id metadata.host/destinationIP chains rule start upload download`；`close_connection` 后列表为空；`rules()["rules"]` 非空且每项有 `type payload proxy`；`logs("info")` 第一行有 `type payload`
- [ ] `cargo test kernel::` 预期编译失败（方法不存在）
- [ ] 实现：`pub fn connections/rules(&self) -> Result<Value, String>`（`get_json`），`close_connection(&self, id)`（`delete` + `escape`），`fn stream(&self, path) -> Result<impl BufRead + use<>, String>`，`traffic` 与 `logs` 都走它
- [ ] `cargo test kernel::` 通过
- [ ] 提交 `feat: connections, rules and logs in the kernel api`

### 任务 2：状态应答带中转控制接口

文件：`src/engine.rs`、`src/tray.rs`、`src/ui/model.rs`

- [ ] 扩展测试 `status_has_no_secrets`：兼容模式下 `status().relay` 是中转的 `(端口, 密钥)`，应答文本仍不含中转密码；`first_sub_activates_and_runs` 里断言 `relay` 为 `None`
- [ ] `cargo test engine::tests::status_has_no_secrets` 预期编译失败
- [ ] 实现：`Status` 加 `pub relay: Option<(u16, String)>`，取 `g.relay` 的 `api.port/secret`（主内核在跑才给）；补齐两个测试里的 `Status` 构造
- [ ] `cargo test` 通过
- [ ] 提交 `feat: status carries the relay controller`

### 任务 3：规则页（含公共控件与页面框架）

文件：`src/ui/rules.rs`、`src/ui/live.rs`、`ui/rules.slint`、`ui/widgets.slint`、`ui/home.slint`、`ui/bridge.slint`、`ui/window.slint`、`ui/app.slint`、`src/ui/mod.rs`

- [ ] 测试（`rules.rs`）：
  - `parse_cases`：mihomo `{type,payload,proxy,size}`（`Match` → 内容“其余全部”；`size: -1` 无条数；`size: 5432` → “5,432 条”）；sing-box `route(PROXY)` → `PROXY`，`sniff` 原样；缺字段、非数组 → 空
  - `filter_cases`：类型/内容/出站任一命中，不分大小写；空词全留
  - `grouped_cases`：0、999、1000、1234567
- [ ] `cargo test ui::rules` 预期编译失败
- [ ] 实现 `pub struct Rule { kind, payload, target: String, count: String }`、`parse(&Value) -> Vec<Rule>`、`matches(&Rule, needle_lower) -> bool`、`grouped(u64) -> String`
- [ ] 控件：`Segment` 从 `home.slint` 挪到 `widgets.slint` 并导出；加 `SearchBox { placeholder, label; callback edited(string) }`（放大镜图标 + `LineEdit`）
- [ ] 界面：`bridge.slint` 加 `RuleRow`、`rules`、`rules-state`（0 读取中、1 就绪、2 失败）、`rules-error`、`rules-summary`、回调 `page-changed(int)`、`rules-filter(string)`、`rules-retry()`；`rules.slint` 照稿子；`window.slint` 侧栏加 连接/规则/日志（页号 3、4、5），`changed page => { Bridge.page-changed(root.page); }`
- [ ] 接线（`live.rs`）：进入第 4 页且内核在跑时后台取规则；离开清空；停在页上内核从停到跑时补取
- [ ] `cargo test && cargo clippy --all-targets` 通过（`connections`/`logs` 未使用的警告留到任务 5）
- [ ] 提交 `feat: rules page`

### 任务 4：连接页

文件：`src/ui/conns.rs`、`src/ui/live.rs`、`ui/conns.slint`、`ui/bridge.slint`

- [ ] 测试（`conns.rs`）：
  - `parse_cases`：两个内核各一条（`chains` 反转成 `根 → 叶`；`host` 空用 `destinationIP`；IPv6 加方括号；规则 `Match` 与 `DomainSuffix youtube.com`；`connections: null` → 空）
  - `rfc3339_cases`：`Z`、`+08:00`、`-05:30`、带小数秒、1970-01-01、闰日；坏串 → `None`
  - `book_tracks_new_and_closed`：第一次速度 0；第二次按差值 ÷ 间隔；消失的进已关闭（新的在前）；上限 500；`clear_closed`
  - `filter_cases`：主机、线路、规则命中
  - `bytes_cases` / `duration_cases`：0、1023、1024、1 MB、1 GB；59 秒、60 秒、1 小时
- [ ] `cargo test ui::conns` 预期编译失败
- [ ] 实现 `Conn { id, host, chain, rule, network: String, up, down, start: Option<u64> }`、`Book { update(Vec<Conn>, at: Instant), active, closed }`、`row(...)`
- [ ] 界面：`ConnRow { id, host, chain, rest, up, down, total }`；页签、暂停提示、筛选、暂停、批量断开与行内确认、清空、单条 ×；行 `accessible-role: list-item`，× 的名称带主机
- [ ] 接线：每秒线程读主内核写 `Book`；500 毫秒定时器重画；暂停时冻结当前两份列表；确认断开逐条 `close_connection`（后台线程）
- [ ] `cargo test && cargo clippy --all-targets`
- [ ] 提交 `feat: connections page`

### 任务 5：日志页

文件：`Cargo.toml`、`src/platform.rs`、`src/ui/logs.rs`、`src/ui/live.rs`、`ui/logs.slint`、`ui/bridge.slint`

- [ ] 测试（`logs.rs`）：
  - `level_cases`：`trace debug info warn warning error fatal panic 其他`
  - `redact_cases`：带路径与查询、带用户名密码、无路径、引号与括号紧跟、一行两个网址、非网址原样
  - `truncate_cases`：短串原样；超长按字节截在字符边界（中文）
  - `book_caps_and_filters`：上限 1000；级别“及以上”；文字命中正文或来源；`since(seq)` 计数；`clear`
  - `copy_is_chronological`
- [ ] 测试（`platform.rs`）`now_hms_shape`：长度 8，时 < 24、分秒 < 60
- [ ] `cargo test ui::logs platform::` 预期编译失败
- [ ] 实现 `Line { seq, time, level: u8, source, text }`、`Book`、`redact`、`platform::now_hms()`（`Cargo.toml`：unix 加 `libc = "0.2"`，`windows-sys` 加 `Win32_System_SystemInformation`）
- [ ] 界面：`LogRow { time, level, source, text }`；级别分段、暂停提示、筛选、暂停、复制（隐藏 `TextInput`，回调 `log-text() -> string`）、清空
- [ ] 接线：主内核与中转各一个读流线程；切到/切出“调试”时换新线程（代号不对的旧线程下一行退出）
- [ ] `cargo test && cargo clippy --all-targets`（应无 `dead_code`）、`scripts/check-cross.sh`
- [ ] 提交 `feat: logs page`

### 任务 6：实机验收与报告

- [ ] `scripts/dev-ui.sh` 起一套；脚本经 17890 向本机慢应答服务持续发请求
- [ ] 三页及各状态截图，对照稿子；最小尺寸 760×520 看一遍
- [ ] 只用键盘走一遍三页；按无障碍接口导出名称核对
- [ ] 复制按钮：点完用 `pbpaste` 核对（先保存剪贴板文字，验完放回）
- [ ] 发布版量 footprint 与 CPU：空闲、几百条连接、日志刷屏；`scripts/measure-run-macos.sh` 量关窗后（`dev` 环境下，避免碰正在跑的 Clash Verge）
- [ ] 写 `report-4b.md`，更新 `CLAUDE.md` 的进度与模块说明
- [ ] 提交 `docs: phase 4b report`
