# 7a 代理与更新：实现计划

**目标**：做完 `specs/2026-12-24-phase7-verge-parity-design.md` §1（1.1–1.7），不做别的阶段的东西。

**做法**：先把开发实例和整台机器隔开（1.1），之后才能起实例看界面。再搬设置页签，好让后面的新设置有地方放。然后从下往上：放行清单与 `Api` → 引擎 → 界面。每个任务一次提交，先看测试失败再实现。

**涉及文件**：`src/{engine,kernel,guard,service,store,backup,ipc,tray,platform}.rs`，`src/ui/{mod,model,live,settings}.rs`，新建 `src/ui/sets.rs`、`ui/sets.slint`，`ui/{bridge,window,settings,proxies,rules}.slint`，`translations/en/LC_MESSAGES/cantabox-gui.po`，`scripts/{dev-ui,measure-run-macos}.sh`，两份设计文档、`CLAUDE.md`、`docs/superpowers/phase7/`。

每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；动了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

## 动手前用真内核试出来的（2026-12-24，mihomo 1.19.35、sing-box 1.14.10）

单独起内核试的，不带 TUN、随机端口，没经过托盘。

| 问题 | 结果 |
|---|---|
| **[验]** 节点集里的节点能不能用 `healthcheck` 测 | 能，应答和 `/proxies/{名}/delay` 一样是 `{"delay":毫秒}`；远程、本地、内联三种集都行 |
| 单节点测速失败 | 两个内核一致：连不上 503，超时 504，没这个节点 404 |
| 节点集里的节点在哪 | **不在 `/proxies` 里**，只在 `/providers/proxies` 里（带 `provider-name` 和 `history`）。窗口现在看不到它们的延迟，自动测速的结果也得从那里读 |
| `/providers/proxies` 里有什么 | 除了真的集，每个写了 `proxies` 的组和一个 `default` 也各占一项，`vehicleType` 是 `Compatible`，要滤掉 |
| 更新失败 | 503，正文 `{"message":"404 File not found"}`，原因可以给用户看 |
| 从没更新成功的集 | `updatedAt` 是 `0001-01-01T00:00:00Z` |
| `/connections` 的 `chains` | 从叶子到最外层的组；组的前一项就是连接建立时它选的那个。两个内核一样，嵌套组也成立 |
| sing-box 的 `/providers/*` | 都是空的；`PUT` 回 404 |

由此定下的两处细化，写回设计文档：

- 断开条件取“`chains` 里这个组的前一项不是新选的节点”，而不是“含这个组”。效果包住了“真的变了才断”（没变时一条都不匹配），还不会误断切换之后刚建的连接，也不用先问一次原来选的是谁。
- 窗口和自动测速都读“`/proxies` 并入节点集里的节点”。

---

### 任务 1：开发实例隔离（1.1）

文件：`src/platform.rs`、`src/engine.rs`、`scripts/dev-ui.sh`、`scripts/measure-run-macos.sh`、`CLAUDE.md`

- [ ] 测试 `engine::tests::dev_instance_never_touches_the_machine`：`host(&store, true, 假的 ProxyFn)`，开关各调一次，断言假的没被调、服务状态 `NotInstalled`、安装和卸载都报错；`host(&store, false, …)` 断言调到了传进去的那个、套接字是系统的。真的 `sysproxy::set` 由参数传进来，测试写坏了也改不到本机；安装闭包的断言放最后，先被前面的断言拦住，不会弹授权框。
- [ ] 先写一个不看 `dev` 的 `host`，看测试失败在“假的没被调”。
- [ ] 实现：

```rust
// platform.rs
/// 开发实例（7a 设计 §1.1）。只要设了就算：写成 `=true` 也不能漏
pub fn dev_instance() -> bool {
    std::env::var_os("CANTABOX_DEV").is_some_and(|v| !v.is_empty())
}
// engine.rs
fn host(store: &Store, dev: bool, proxy: ProxyFn) -> (ProxyFn, ServiceCfg)
```

  `Engine::new` 用 `host(&store, platform::dev_instance(), Box::new(sysproxy::set))`。Windows 的管道没有目录，用一个没人听的管道名。
- [ ] `dev-ui.sh`、`measure-run-macos.sh` 固定 `export CANTABOX_DEV=1`；后者改成按 pid 找进程（装好的 CantaBox 与开发实例同名，按名字会点到用户那个）。
- [ ] 验证：第一次在 `sandbox-exec` 里起，禁止连 `/var/run/cantabox-gui.sock` 和执行 `networksetup`。确认服务里的内核 pid 不变、`networksetup -getwebproxy` 前后一致、在开发实例里拨系统代理和 TUN 开关也不变，沙盒没有记录到拦截。
- [ ] 提交 `feat: keep development instances off the machine's proxy and TUN service`

### 任务 2：设置页分页签（1.2）

文件：`ui/settings.slint`、`ui/window.slint`、`.po`

- [ ] 纯布局，没有新判断，不加单测（`every_tr_string_has_english` 管译文）。
- [ ] 标题右边放 `Segmented`：通用 / 网络 / 规则 / 备份 / 更新与关于，`in-out property <int> tab` 绑到 `MainWindow`，离开设置页再回来仍在原页签。
- [ ] 每组卡片套 `if root.tab == N`，控件不改。原来跨组的焦点交接：TUN 服务“更新服务”按钮消失后焦点原来给“编辑脚本”，它去了别的页签，改给同页签的“应用测速地址”。
- [ ] 换页签时：滚回顶部，收起等确认的卸载和恢复，停掉热键录入（走已有的 `Bridge.open-settings()`）。`from-config` 改成用过即清，免得换回页签时又抢焦点。
- [ ] 提交 `feat: split settings into tabs`

### 任务 3：放行清单、协议号、`Api`（1.7，1.5 与 1.6 的底层）

文件：`src/guard.rs`、`src/service.rs`、`src/kernel.rs`、主设计 §8

- [ ] 测试 `guard::tests::allowed_cases` 加放行：`GET /proxies/{名}/delay?…`、`GET /providers/proxies`、`GET /providers/proxies/{集}/{名}/healthcheck?…`、`PUT /providers/{proxies,rules}/{名}`（空体）。加拒绝：`PUT /providers/proxies/x` 带体、带查询串，`PUT /providers/proxies`，`GET /providers/proxies/x`，`GET /providers/proxies/x/healthcheck`，`PUT /providers/other/x`。
- [ ] 实现：

```rust
(
    "GET",
    ["version" | "configs" | "proxies" | "rules" | "connections" | "traffic" | "logs"]
    | ["providers", "rules" | "proxies"]
    | ["group" | "proxies", _, "delay"]
    | ["providers", "proxies", _, _, "healthcheck"],
)
| ("DELETE", ["connections", _])
| ("PUT", ["providers", "proxies" | "rules", _]) => body.is_empty().then(Vec::new),
```

- [ ] `PROTO` 改 6，注释写明第 6 版包含 7b 的 `harden` 改动、7b 不再加。
- [ ] 测试 `kernel::tests::node_delay_cases`（假接口，表驱动）：普通节点与节点集各自的路径（含 `/` 的名字要转义）、200/503/504/404 四种应答。
- [ ] 测试 `kernel::tests::provider_nodes_against_real_mihomo`：内联节点集加内联规则集，`nodes()` 里有集内节点且带集名、没有把 `Compatible` 的当集；测过之后 `nodes()` 里读得到历史；`update_provider` 成功，没有这个集时报错里带内核给的原因。
- [ ] 实现：

```rust
/// None = 超时或连不上（两个内核都回 503、504）
pub fn node_delay(&self, set: Option<&str>, name: &str, url: &str, timeout_ms: u32) -> Result<Option<u32>, String>
/// `/proxies` 并入节点集里的节点（mihomo 只在 `/providers/proxies` 里给它们）
pub fn nodes(&self) -> Result<Nodes, String>   // { proxies: Value, sets: Value }
/// `kind`："proxies" | "rules"。要等内核下载完
pub fn update_provider(&self, kind: &str, name: &str) -> Result<(), String>
```

- [ ] 主设计 §8 的清单同步改。
- [ ] 提交 `feat: allow node tests and provider updates through the control API filter`

### 任务 4：断开旧连接（1.3）

文件：`src/store.rs`、`src/engine.rs`、`src/ipc.rs`、`src/ui/{mod,settings}.rs`、`ui/{bridge,settings}.slint`、`.po`

- [ ] 测试 `engine::tests::switching_closes_old_connections`（真 mihomo）：两个手动组 `PROXY`、`OTHER`，按端口分流；经混合端口各开一条 CONNECT。依次断言：
  - 设置关着时切节点，两条都在；
  - 打开后切 `PROXY`，它那条断、`OTHER` 的还在；
  - 切换后新开的一条，再点一次同一个节点不断；
  - 切模式全断；再切成同一个模式不断。
- [ ] 测试 `store::tests::settings_roundtrip_and_defaults` 加一条：旧文件没有 `close_on_switch` 时是开的。
- [ ] 实现：`Settings.close_on_switch`（缺省 `true`），`Status` 带上，`Req::SetCloseOnSwitch(bool)`。引擎里：

```rust
/// 断开切换前建立的、`old(chains)` 为真的连接。断不开不算切换失败
fn close_conns(api: &Api, old: impl Fn(&[&str]) -> bool)
/// `chains` 从叶子到最外层的组，组的前一项就是它当时选的
fn left_behind(chains: &[&str], group: &str, now: &str) -> bool {
    chains.windows(2).any(|w| w[1] == group && w[0] != now)
}
```

  `select`、`set_mode` 改成放开引擎锁之后再断：连接多时要逐条发请求，不能挡着状态查询。`set_mode` 只在模式真的变了、内核认模式（`mode_switch`）时断。
- [ ] 设置“网络”页签加开关“切换后断开旧连接”。
- [ ] 提交 `feat: close old connections after switching nodes or modes`

### 任务 5：所有订阅自动更新（1.4）

文件：`src/engine.rs`、`src/tray.rs`

- [ ] 测试 `engine::tests::every_due_sub_is_updated`：三个订阅都过期，当前的和一个非当前的能拉到新内容，另一个拉回来的类型不对。`update_due()` 一次之后：两个好的正文都换了，内核没有因为非当前的那个重载（`good.yaml` 不变），坏的记了原因；把坏的服务修好，10 分钟内再调不会去拉它，别的过期了照拉。
- [ ] 测试 `engine::tests::tick_does_not_fetch`：当前订阅过期、订阅服务连上不回话，`tick()` 立刻返回。
- [ ] 实现：`Inner.retry_update_at: HashMap<String, Instant>`；`tick` 去掉更新部分；新增 `pub fn update_due(&self)`，逐个重读元数据再判断是否到期（中途可能被手动更新或删掉）。托盘在 `start()` 之后另起一个线程，每 10 秒调一次：只有它调，同时自然最多一个。
- [ ] 提交 `feat: auto-update every subscription, off the watchdog thread`

### 任务 6：代理页的搜索、排序、单节点测速（1.5 前半）

文件：`src/ui/{model,mod}.rs`、`src/{store,engine,ipc,backup}.rs`、`ui/{bridge,proxies}.slint`、`.po`

- [ ] 测试 `model::tests::arrange_nodes_cases`（表驱动）：空筛选、大小写、筛掉全部；默认顺序不动；延迟排序超时和没测过的在最后且保持原顺序；名称排序不分大小写。
- [ ] 测试 `model::tests::testable_cases`：普通节点能测；组、直连、拒绝、查不到的不能。
- [ ] 测试 `backup::tests::parse_rejects_bad_files` 加 `node_sort` 乱写一条；引擎的 `prefs_validate_and_persist` 加 `set_node_sort`。
- [ ] 实现：

```rust
pub const NODE_SORTS: [&str; 3] = ["default", "delay", "name"];   // store.rs
pub fn arrange_nodes(nodes: &mut Vec<(String, Delay)>, filter: &str, sort: &str)
pub fn testable(proxy: &Value) -> bool
```

  `Req::SetNodeSort(String)`，先在界面上生效再让托盘记下（同主题）。`load()` 改用 `api.nodes()`。
- [ ] 界面：标题行放排序 `Segmented`，下一行 `SearchBox`（`Bridge.nodes-filter`，全局属性，换组换页都留着，窗口进程没了就清）。延迟文字换成能单独聚焦的按钮，读屏名“测速 {节点}”；自动组的卡片不能选，但延迟照样能测。测速中显示“…”、不禁用（禁用会丢键盘焦点），重复点击由 Rust 挡掉。筛空了给一句话。
- [ ] 提交 `feat: search, sort and test single nodes`

### 任务 7：自动测速（1.5 后半）

文件：`src/{store,engine,ipc,backup,tray}.rs`、`src/ui/{mod,settings}.rs`、`ui/{bridge,settings}.slint`、`.po`

- [ ] 测试 `engine::tests::auto_test_tests_the_current_node`（真 mihomo，测速地址是本机假服务）：关着不测；打开后测的是当前节点（放在节点集里），`nodes()` 里读得到结果；间隔没到不再测；直连模式不测。
- [ ] 测试：`prefs_validate_and_persist` 加 `set_auto_test`（只收 0、5、15、30、60），备份校验加一条。
- [ ] 实现：`Settings.auto_test_min: u32`，`Engine::auto_test()`，`Inner.tested_at`；`TEST_URL`、超时从 `ui/mod.rs` 挪到 `kernel.rs` 共用。放进任务 5 的那个后台线程。
- [ ] 设置“网络”页签加一行“自动测速（分钟）”：关 / 5 / 15 / 30 / 60。
- [ ] 提交 `feat: test the current node on a timer`

### 任务 8：规则集与节点集（1.6）

文件：新建 `src/ui/sets.rs`、`ui/sets.slint`；`src/ui/{mod,live}.rs`、`ui/{bridge,window,proxies,rules}.slint`、`.po`

- [ ] 测试 `sets::tests::parse_cases`：滤掉 `Compatible`；条数、更新时间；从没更新过；sing-box 的两种空应答。
- [ ] 测试 `sets::tests::rfc3339_cases`：带小数秒和时区、`Z`、`0001-01-01`、乱写的。不为一个时间格式引日期库。
- [ ] 实现：`SetsPage`（标题、“全部更新”、“返回”、列表）在 `window.slint` 里用两次，做法同“最终配置”子页；代理页、规则页标题行放入口“节点集 N”“规则集 N”，没有就不显示。更新在后台线程逐个调 `Api::update_provider`，失败原因显示在那一行；做完刷新（规则页顺带重读条数）。
- [ ] 提交 `feat: list and update rule and node providers`

### 任务 9：真看一遍、量内存、写报告

- [ ] `dev-ui.sh` 的假订阅加一个本地节点集和规则集。开发实例里中英、亮暗各看一遍，键盘走一遍，新控件都点一遍。
- [ ] 量内存：托盘、开窗、关窗，和第一阶段口径一致。
- [ ] `docs/superpowers/phase7/report-7a.md`、`machine-checklist.md`、`CLAUDE.md` 进度、两份设计文档，提交 `docs: report phase 7a`。
