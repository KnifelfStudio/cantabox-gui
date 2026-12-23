# 第五阶段 5d 实现计划：测试页

**目标**：新增“测试”页：网站延迟（缺省四项，可加可删）与六项解锁检测。

**做法**：网站列表放设置文件，经托盘增删。请求和判定在 `src/probe.rs`，由窗口进程直接经本地混合端口发；判定只认 `fetch` 闭包给的应答，测试不联网。

**依据**：`docs/superpowers/specs/2026-12-23-phase5d-test-page-design.md`。

**涉及文件**

- 新增：`src/probe.rs`、`src/ui/testpage.rs`、`ui/testpage.slint`、`docs/superpowers/phase5/report-5d.md`
- 改：`src/{main,store,engine,ipc,backup,tray}.rs`、`src/ui/mod.rs`、`ui/{bridge,window}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、主设计文档、`CLAUDE.md`

**约定**

- 分支 `phase5d`，每个任务提交一次，不推送。不加依赖。
- 每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`。
- 看界面别点“系统代理”“TUN”开关。开发机上别的代理软件不要停。

---

### 任务 1：网站列表与备份校验

```rust
// store.rs
pub struct Site { pub name: String, pub url: String }
pub const MAX_SITES: usize = 20;
/// 名称不空、≤40 字、不重复；网址 http(s)、≤2048；总数 ≤20
pub fn check_sites(sites: &[Site]) -> Result<(), String>;
// Settings 加 pub test_sites: Vec<Site>，缺省四项
```

- [ ] 失败测试：`store.rs` 的 `test_sites_default_and_stay_empty`（旧设置文件得缺省四项；存了空表读回仍空）、`site_rules`（表：空名、41 字、重名、`ftp://`、空网址、带空格、21 条；正好 20 条通过）；`backup.rs::parse_rejects_bad_files` 加一行坏网站
- [ ] `cargo test site` 预期编译失败 → 实现（`backup::parse` 的设置校验里加 `check_sites`）→ 通过
- [ ] 提交 `feat: keep the test page's site list in the settings`

### 任务 2：经托盘增删

```rust
// engine.rs
pub fn add_test_site(&self, name: &str, url: &str) -> Result<(), String>;   // 读、校验、写在同一把锁里
pub fn remove_test_site(&self, name: &str) -> Result<(), String>;
// Status 加 test_sites；ipc.rs 加 Req::AddTestSite { name, url }、Req::RemoveTestSite(String)
```

- [ ] 失败测试：`engine.rs` 的 `test_sites_are_edited_and_validated`（增、去掉首尾空格、非法的拒掉且列表不变、删、`status()` 带出来）
- [ ] 实现；`tray.rs` 测试里的 `Status` 字面量补字段 → 通过
- [ ] 提交 `feat: add and remove test sites from the tray process`

### 任务 3：量延迟

```rust
// probe.rs
pub enum Latency { Ms(u32), Timeout, Failed }
pub fn latency(port: u16, url: &str, timeout: Duration) -> Latency;
```

ureq：`proxy(http://127.0.0.1:port)`、`max_redirects(0)`、`http_status_as_error(false)`、`timeout_global`、Chrome UA；每次新建 `Agent`（不复用连接）。

- [ ] 失败测试（本机假代理：应答 `CONNECT` 后回一段固定应答）：`latency_goes_through_the_proxy`（表：200、403、302 不跟随都算通，且代理收到的是域名；应答迟于时限 = 超时；端口没人听 = 失败）
- [ ] 实现 → 通过；提交 `feat: measure site latency through the mixed port`

### 任务 4：解锁判定

```rust
pub enum Service { Netflix, DisneyPlus, YouTube, ChatGpt, Claude, Gemini }   // Service::ALL、name()
pub enum State { Yes, OriginalsOnly, No, Failed }
pub struct Verdict { pub state: State, pub region: Option<String> }
pub struct Request<'a> { pub url: &'a str, pub auth: Option<&'static str>, pub body: Option<Body> }
pub enum Body { Json(String), Form(Vec<(&'static str, String)>) }
pub struct Page { pub status: u16, pub url: String, pub body: String }
pub fn check(s: Service, fetch: &dyn Fn(&Request) -> Option<Page>) -> Verdict;
```

规则照设计 §4 的表。

- [ ] 失败测试：`verdicts`（表：每项至少 可用、不可用、认不出=失败、请求失败=失败；Netflix 仅自制剧；Disney 的 JP、即将上线、首页跳 unavailable、令牌被 403）。假应答按网址给
- [ ] 实现 → 通过；提交 `feat: unlock checks ported from Clash Verge Rev`

### 任务 5：真的发请求

```rust
pub fn fetcher(port: u16) -> impl Fn(&Request) -> Option<Page>;   // 每个请求 15 秒，跟随重定向
```

- [ ] 失败测试：`fetcher_sends_through_the_proxy`（假代理：跟随 302 后 `Page.url` 是新地址；JSON、表单的请求体和 `authorization`、`content-type` 头到了；4xx 照样给 `Page`）
- [ ] 实现 → 通过；提交 `feat: send the unlock checks through the mixed port`

### 任务 6：测试页

- `ui/bridge.slint`：`SiteRow { name, host, result, level, busy }`、`UnlockRow { name, result, level, busy }`；`sites`、`unlocks`、`sites-busy`、`unlocks-busy`、`site-name`、`site-url`；`add-site(string, string)`、`remove-site(string)`、`test-site(string)`（空 = 全部）、`check-unlock(int)`（-1 = 全部）
- `ui/testpage.slint`：两张卡片放进 `ScrollView`，焦点到屏外控件时滚过去（照 `settings.slint`）；内核没运行或连不上托盘时按钮置灰
- `ui/window.slint`：“测试”排在第 6 页，设置挪到 7
- `src/ui/testpage.rs`：结果按网站名记；换订阅清空并作废在途结果；`ui/mod.rs::apply` 调 `testpage::status`

- [ ] 失败测试：`testpage.rs` 的 `result_texts`（延迟与判定的文字和颜色等级）、`switching_subscription_drops_results`（在途结果按代号丢弃）
- [ ] 实现界面与接线，补英文译文 → `every_tr_string_has_english` 通过
- [ ] 提交 `feat: test page with site latency and unlock checks`

### 任务 7：实跑、量内存、写报告

- [ ] `scripts/dev-ui.sh` 起开发实例，切直连模式，对真实网站跑两组；中文、英文各看一遍
- [ ] `scripts/measure.sh <窗口 pid>`：开窗、跑完两组之后各量一次
- [ ] `CROSS_CMD=clippy scripts/check-cross.sh`
- [ ] 写 `report-5d.md`，更新 `CLAUDE.md` 进度与模块分工、主设计 §12
- [ ] 提交 `docs: phase 5d report`
