# 第四阶段 4c 实现计划：过滤代理、设置页、订阅页补全、亮色主题、英文

**目标**：补齐第四阶段的剩余五项。

**做法**：安全项先做（只动服务进程），再做两页功能，最后做横向的主题和翻译。判断全做成纯函数带单测，`.slint` 只管画。每个任务做完能编译、测试能过。

**依据**：`docs/superpowers/specs/2026-12-23-phase4c-settings-subs-design.md`，稿子在 `-phase4c-mockup/`。

**涉及文件**

- 改：`Cargo.toml`、`build.rs`、`CLAUDE.md`、主设计 §8、`src/{main,service,harden,store,engine,ipc,kernel,tray,subscription,config,macos,platform,linux,windows,sysproxy,relay}.rs`、`src/ui/{mod,model,live,conns,rules,logs}.rs`、`ui/*.slint`
- 新增：`src/{guard,mask,i18n}.rs`、`ui/{settings,configview}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、`docs/superpowers/phase4/report-4c.md`

**约定**

- 分支 `phase4c`，每个任务提交一次，不推送。中文注释写“为什么”；刻意的简化留 `// ponytail:`；界面文字用 `@tr()`。
- 每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；改了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。
- 看界面用 `scripts/dev-ui.sh`。**不要点“系统代理”和“TUN”开关，不要点卸载服务的确认。**
- 开发机上 Clash Verge 在跑，不要停它；只结束自己起的进程。
- 基线（2026-12-23）：`cargo test` 242 通过、1 忽略，clippy 无警告。

---

### 任务 1：过滤代理 `src/guard.rs`

文件：新建 `src/guard.rs`；`src/main.rs` 加 `mod guard;`

接口：

```rust
/// 放行则返回要转发的请求体（按解析结果重新序列化），否则 None
fn allowed(method: &str, target: &str, body: &[u8]) -> Option<Vec<u8>>
struct Head { method: String, target: String, auth: String, len: usize }
/// Err 是要回的状态码
fn parse_head(head: &[u8]) -> Result<Head, u16>
pub struct Guard { .. }   // Drop：停监听并等接收线程退出，端口随即可再绑
impl Guard { pub fn start(listen: u16, secret: &str, upstream: u16, upstream_secret: &str) -> io::Result<Guard> }
```

- [ ] 测试 `allowed_cases`（表驱动）：放行清单逐条（含百分号编码的组名、`/logs?level=debug`、`/group/P/delay?url=…&timeout=5000`、`PATCH {"mode":"rule"}`、`PUT /proxies/P {"name":"a"}` 且输出是重新序列化的）；拒绝：`PUT /configs`、`PUT /configs?force=true`、`PATCH /configs` 带多余键（含大小写变体 `Tun`）或非法 mode、重复键以最后一个为准、`POST /restart`、`POST /upgrade`、`GET /debug/pprof`、`GET //configs`、`GET /proxies/..`、`GET /proxies/%2e%2e`、非 GET 带查询串、GET/DELETE 带请求体、`DELETE /configs`
- [ ] 测试 `parse_head_cases`：正常；缺 `Authorization` 给空串；`Transfer-Encoding` → 400；重复 `Content-Length`/`Authorization` → 400；`Content-Length` 非数字或超 64 KiB → 400/413；请求行不是三段、非 `HTTP/1.1`、目标含空格或控制字符、折行头 → 400；非 UTF-8 → 400
- [ ] 测试 `guard_forwards_and_filters`（假上游用 `TcpListener`，记下收到的字节）：放行请求到达上游时 `Authorization` 换成上游密钥、没有客户端的额外头、带 `Connection: close`；密钥错 → 401 且上游没收到；不放行 → 403 且上游没收到；超长请求头 → 断开；两个请求粘在一起只转发第一个；客户端断开后上游连接被关；`drop` 后端口能立刻再绑
- [ ] `cargo test guard::` 预期编译失败
- [ ] 实现。要点：读头上限 16 KiB、超时 10 秒；并发上限 64（`AtomicUsize`）；不用 `unwrap`、下标、`thread::spawn`（用 `thread::Builder`，起不了就丢连接）；转发请求全部重新拼；`io::copy` 上游→客户端，另一线程读客户端到 EOF 后 `shutdown` 上游
- [ ] `cargo test guard::` 通过
- [ ] 提交 `feat: filtering proxy for the kernel control api`

### 任务 2：服务接上过滤代理

文件：`src/service.rs`、`src/harden.rs`

- `Server.kernel` 改为 `Mutex<Option<Running>>`，`Running { kernel: Kernel, port: u16, _guard: Guard }`
- `start`：先校验对外端口与密钥（`harden::check_control(port, secret)`，从 `harden` 抽出）；私有端口 `kernel::free_port()`、私有密钥 `random_hex(16)`，用它们 `prepare` 和起内核；旧内核与旧代理停掉后再绑对外端口，绑不上就停掉新内核并报“控制端口 N 无法监听”
- `reload` 用在跑内核的私有端口和密钥；`Status` 报对外端口
- `PROTO` 改 2

- [ ] 测试 `control_api_is_filtered`（真 mihomo，经 `testing::start()`）：对外端口 `PUT /configs` 带 `payload` 失败且内核配置没变；`run.yaml` 里的端口和密钥都与对外的不同；对私有端口用对外密钥得 401；经对外端口 `alive/proxies/select/set_mode/traffic/logs/connections/rules` 都能用
- [ ] 改 `start_status_stop_roundtrip` 里对 `external-controller` 的断言（应不等于对外端口）
- [ ] `cargo test service::` 预期新测试失败
- [ ] 实现
- [ ] `cargo test && cargo clippy --all-targets && CROSS_CMD=clippy scripts/check-cross.sh` 通过
- [ ] 提交 `feat: the tun service filters the control api`

### 任务 3：界面偏好与混合端口（托盘侧）

文件：`src/store.rs`、`src/engine.rs`、`src/ipc.rs`、`src/tray.rs`、`src/ui/model.rs`（测试里的 `Status`）

- `Settings` 加 `theme`（缺省 `dark`）、`lang`（缺省 `zh`）、`test_url`（缺省空）；`Status` 加同名三项
- `Engine::set_theme(&str)`、`set_lang(&str)`、`set_test_url(&str)`：非法值报错；都在引擎锁内读改写
- `Engine::set_mixed_port(u16)`：<1024 报错；与现值相同直接返回；`TcpListener::bind(("127.0.0.1", port))` 失败报“N 被别的程序占用，换一个端口”；存 → `apply_locked`；失败用 `revert_setting` 换回并 `after_start`；`proxy_applied` 时 `set_proxy(g, true)` 指到当前端口
- `Req::{SetTheme,SetLang,SetTestUrl,SetMixedPort}`

- [ ] 测试 `prefs_validate_and_persist`（不需要内核）：三项合法值落盘并出现在 `status()`；`"blue"`、`"fr"`、`"ftp://x"`、`"gstatic.com"` 报错且不改；空测速地址允许
- [ ] 测试 `mixed_port_change`（需要 mihomo）：改到空闲端口后内核在听新端口；开着系统代理时回调收到 `(新端口, true)`；改到被占端口报“占用”、设置不变、内核仍在听旧端口；80 报错
- [ ] 测试 `old_settings_file_gets_defaults`：并进 `store` 现有的 `settings_roundtrip_and_defaults`
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] 提交 `feat: theme, language, test url and mixed port settings`

### 任务 4：遮盖后的最终配置与内核信息

文件：新建 `src/mask.rs`；`src/engine.rs`、`src/ipc.rs`、`src/main.rs`

```rust
pub fn mihomo(yaml: &str) -> Result<String, String>
pub fn singbox(json: &str) -> Result<String, String>
```

- 键名（小写比较）命中就把整个值换成 `••••••`：`password secret uuid psk userkey private-key private_key pre-shared-key pre_shared_key auth auth-str auth_str authentication authorization proxy-authorization token username obfs-password obfs_password short-id short_id`；`url` 是字符串时换成 `subscription::host_of`
- `Engine::config() -> Result<ConfigView { kernel: String, main: String, relay: Option<String> }, String>`：内核没跑报“内核未运行”；读当前可用配置（`good.yaml` 或 `main-good.json`，有中转再读 `good.json`）
- `Engine::about() -> Vec<KernelInfo { name, version, path }>`：找不到时 `version` 空、`path` 放原因；版本复用 `ua()` 里的缓存
- `Req::{Config, About}`、`Resp::{Config, About}`

- [ ] 测试 `mask_cases`（表驱动）：两种格式里嵌套在数组与映射中的每个键都被遮盖、大小写变体也算；`url` 只留域名（含带 `user:pass@` 和查询串）；其他值原样；坏输入返回 `Err` 不 panic
- [ ] 测试 `config_view_hides_secrets`（需要两个内核，用现有 `SUPERSET`）：返回文本里不含订阅里的密码、中转密码、控制密钥；`relay` 是 `Some`；内核没跑时 `Err`
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] 提交 `feat: masked final config and kernel info`

### 任务 5：设置页、配置页、键盘滚动

文件：新建 `ui/settings.slint`、`ui/configview.slint`；改 `ui/{window,bridge,widgets,rules,logs}.slint`、`src/ui/{mod,model}.rs`、`src/platform.rs`

- `widgets.slint`：`AppButton`、`Segment` 加 `out property <bool> focused`；加 `ListKeys`（`FocusScope` + 焦点框）：上下（一行）、翻页、Home/End、左右，改 `viewport-x/y`，不越界
- `window.slint`：第七个导航项“设置”（页号 6）
- `settings.slint` 照稿子：通用 / 网络 / TUN 服务 / 内核与关于；端口与测速地址框回车即应用，错误就地红字加红框；卸载行内确认；进行中禁用并改文字；`ScrollView` 里控件得到焦点时滚进视野（`absolute-position` 算相对位置，改 `viewport-y`）。先实测 Slint 是否自带，自带就不写
- `configview.slint`：返回、内核切换（有中转才显示）、行号 + 等宽文字的 `ListView`、读取中 / 内核未运行 / 失败带重试
- `rules.slint`、`logs.slint` 的列表套 `ListKeys`
- `model.rs` 纯函数：`service_text(ServiceState) -> (标题, 说明, 颜色等级, 能否卸载)`、`parse_port(&str) -> Result<u16, String>`、`config_lines(&str) -> (Vec<String>, 最长行的列数)`（中日韩字算两列）
- 窗口启动读 `Store::load_settings()` 定初值，之后跟 `Status`
- 测速用 `Status.test_url`，空则用缺省地址

- [ ] 测试 `service_text_cases`（五种状态，`OtherUser`、`NotInstalled` 不能卸）、`parse_port_cases`（空、非数字、0、1023、1024、65535、65536、前后空白）、`config_lines_cases`
- [ ] 跑 `cargo test ui::model` 预期失败 → 实现纯函数 → 通过
- [ ] 写界面与接线
- [ ] `cargo test && cargo clippy --all-targets`
- [ ] `scripts/dev-ui.sh` 看：设置页默认与 760×520、纯键盘从头走到尾、端口三种错误、改端口成功、配置页（长行、键盘滚动、兼容模式切换）、规则页与日志页键盘滚动
- [ ] 提交 `feat: settings page and config viewer`

### 任务 6：订阅失败原因、更新间隔、编辑（托盘侧）

文件：`src/store.rs`、`src/engine.rs`、`src/ipc.rs`

- `SubMeta` 加 `interval_set: Option<u64>`、`error: Option<String>`（`#[serde(default)]`）
- `update_sub` 拆成内层 + 记错误：失败写 `error`，成功清空
- 到期判断抽成纯函数 `due(&SubMeta, now) -> bool`：`interval_set.unwrap_or(interval_h)`，0 = 不自动，乘法用 `saturating_mul`
- `Engine::edit_sub(id, SubEdit { name, url: Option<String>, kind, ua: Option<String>, interval: Option<u64> })`：地址/类型/UA 没变只改元数据；变了先拉取并 `check_body`，当前订阅再 `apply_locked`，失败把旧元数据和正文写回
- `Req::EditSub`

- [ ] 测试 `due_cases`（表驱动：未到、刚过、0、覆盖值优先、超大值不溢出）
- [ ] 测试 `update_failure_is_recorded_and_cleared`、`edit_name_only_does_not_fetch`（订阅服务指向不通的端口也能改名）、`edit_url_failure_changes_nothing`、`edit_url_success_replaces_body_and_applies`
- [ ] 跑测试预期失败 → 实现 → 通过
- [ ] 提交 `feat: edit subscriptions and record update failures`

### 任务 7：订阅页界面

文件：`ui/{subs,bridge,widgets}.slint`、`src/ui/{mod,model}.rs`

- 行内：失败原因一行红字（`headline`，最多两行）、“编辑”按钮；用量条可缩、文字不截断
- 页头“全部更新”：窗口逐个调 `UpdateSub`，做完提示“已更新 N 个，M 个失败”
- 编辑视图照稿子：顶部完整失败原因；地址框占位“现为：域名”；间隔框留空/0/数字；保存中禁用；成功后回列表
- 进行中状态：正在更新的行与“全部更新”禁用并显示“更新中…”
- `model.rs` 纯函数：`parse_interval(&str) -> Result<Option<u64>, String>`、`update_summary(ok, failed) -> String`

- [ ] 测试 `parse_interval_cases`（空、0、24、前后空白、负数、小数、非数字、超大）、`update_summary_cases`
- [ ] 跑测试预期失败 → 实现 → 通过 → 写界面与接线
- [ ] `scripts/dev-ui.sh` 看：失败行、编辑保存与失败、全部更新、760×520、纯键盘
- [ ] 提交 `feat: subscription editing and update all`

### 任务 8：选择本地文件

文件：`Cargo.toml`、`ui/{subs,bridge,widgets}.slint`、`src/ui/mod.rs`

- `cargo add rfd`，Linux 只用 xdg-portal（不引 gtk）；`slint::spawn_local` + `AsyncFileDialog`
- 地址框旁图标按钮（读屏名称“选择本地文件”），添加行与编辑视图各一个

- [ ] 加依赖与接线
- [ ] `cargo build --release && cargo clippy --all-targets && CROSS_CMD=clippy scripts/check-cross.sh`
- [ ] 手工：打开对话框、选文件、取消；记开过对话框后的 footprint
- [ ] 提交 `feat: pick a local subscription file`

### 任务 9：亮色主题

文件：`ui/{theme,window,app}.slint`、`src/macos.rs`、`src/ui/mod.rs`

- `Theme` 加 `in-out property <bool> light`，每个颜色两套（值见设计 §5）
- `Palette.color-scheme` 跟着切；`macos::set_dark_chrome` 改为 `set_chrome(light: bool)`，更新那条 `ponytail:`

- [ ] 改代码
- [ ] `cargo test && cargo clippy --all-targets && CROSS_CMD=clippy scripts/check-cross.sh`
- [ ] `scripts/dev-ui.sh`：亮色下逐页看，切换即时生效，输入框边框看得清
- [ ] 提交 `feat: light theme`

### 任务 10：Rust 侧英文

文件：新建 `src/i18n.rs`；全部含用户可见中文的 `src/**.rs`

```rust
pub fn set(lang: &str)          // 进程内全局
pub fn en() -> bool
macro_rules! tr  { ($zh:literal, $en:literal) => { .. } }                 // &'static str
macro_rules! trf { ($zh:literal, $en:literal $(, $a:expr)*) => { .. } }   // String
```

- `Req::Start`/`Reload` 加 `#[serde(default)] en: bool`，服务按请求设语言
- 托盘启动与 `SetLang` 时 `i18n::set`；窗口启动与切换时 `i18n::set`
- 内核原样输出、只到 stderr 的信息不翻
- 测试不改全局语言（并行的测试断言中文）

- [ ] 测试 `tr_defaults_to_chinese`：`tr!`、`trf!`（含内联捕获）缺省给中文
- [ ] 跑测试预期编译失败 → 实现宏 → 通过
- [ ] 逐文件包上；收尾用脚本扫一遍非测试代码里没进 `tr!`/`trf!` 的中文字面量
- [ ] `cargo test && cargo clippy --all-targets && CROSS_CMD=clippy scripts/check-cross.sh`
- [ ] 提交 `feat: english for messages from rust`

### 任务 11：界面英文

文件：`build.rs`、`translations/en/LC_MESSAGES/cantabox-gui.po`、`ui/*.slint`、`src/ui/mod.rs`、`src/tray.rs`、`src/i18n.rs`

- `build.rs`：`with_bundled_translations("translations")` + `with_default_translation_context(DefaultTranslationContext::None)`
- `.slint` 里没包 `@tr` 的中文补上（含 `tray.slint`）
- 切换：`slint::select_bundled_translation(if en { "en" } else { "" })`，窗口和托盘都调

- [ ] 测试 `every_tr_string_has_english`（`i18n.rs`）：扫 `ui/*.slint` 里的 `@tr("…")`，每条在 `.po` 里有非空 `msgstr`
- [ ] 跑测试预期失败 → 写 `.po` 与接线 → 通过
- [ ] `scripts/dev-ui.sh`：英文下逐页看有没有漏翻、截断；切回中文正常
- [ ] 提交 `feat: english ui`

### 任务 12：验收与文档

- [ ] `cargo test && cargo clippy --all-targets && CROSS_CMD=clippy scripts/check-cross.sh`
- [ ] `scripts/measure-run-macos.sh`，记录三个内存点
- [ ] 两个主题 × 两种语言逐页截图对照稿子
- [ ] 写 `docs/superpowers/phase4/report-4c.md`；改主设计 §8、§12；更新 `CLAUDE.md`（进度与新模块）
- [ ] 提交 `docs: phase 4c report`
