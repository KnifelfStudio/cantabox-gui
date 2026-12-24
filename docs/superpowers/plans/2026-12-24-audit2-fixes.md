# 二次审计修复计划

**目标**：修掉二次审计列出的 7 条问题和两处小清理。

**做法**：先收紧订阅清洗（任务 1–3，都改服务端清洗，合并成一次 `service::PROTO` 加一），再修系统代理、遮盖、套接字，最后补 CI 扫描和文档。每条先写失败的测试再改。

**涉及文件**：`src/{config,harden,service,sysproxy,windows,engine,store,mask,ipc}.rs`、`.github/workflows/audit.yml`（新建）、`scripts/dev-ui.sh`、`ui/home.slint`、设计文档三份、`CLAUDE.md`、`docs/superpowers/phase6/report-audit2-fixes.md`（新建）。

收尾命令：`cargo fmt && cargo clippy --all-targets && cargo test && CROSS_CMD=clippy scripts/check-cross.sh`

### 任务 1：EasyTier 节点（`config.rs`、`harden.rs`）

动手前读了 mihomo 1.19.35 源码，审计报告里的修法要改：内核先按 `exclude-type` 筛、再执行 `override`，`override-expr: ['.type = "easytier"']` 能在筛过之后把类型改回来（真实内核实测成立）。

- [x] 失败测试 `easytier_nodes_are_blocked`（托盘与服务两条路）：`proxies` 里的 `easytier` 报错；provider 一律带上 `exclude-type: easytier`，并入订阅自己写的、不分键名大小写；provider 里有 `override-expr` 报错
- [x] 实现 `config::block_easytier`，`apply_settings` 与 `harden::mihomo` 都调；`apply_settings` 改为返回 `Result`
- [x] tailscale、zerotier 不禁：源码里没有对外通告路由的选项，没有监听的端口也不转给本机

### 任务 2：WireGuard 端点入向（`config.rs`、`harden.rs`）

- [x] 失败测试 `singbox_endpoint_inbound_is_rejected`：`route.rules` 第一条按端点 tag 拒绝，开 TUN 时排在 DNS 劫持前面；没有 tag 的补上序号（sing-box 缺省就用它）；没有端点时不动 `route`
- [x] 实现 `config::reject_endpoint_inbound`；`tray_configs` 加一份带端点的，保证服务不改动、真实内核自检通过

### 任务 3：地理数据（`config.rs`）

- [x] `mihomo_forces_listeners` 的 `EXTRA` 加 `geox-url`、`geo-auto-update`、`geo-update-interval`，看着失败，再加进 `STRIPPED`
- [x] `service::PROTO` 改为 5

### 任务 4：系统代理只关自己的（`sysproxy.rs`、`windows.rs`、`engine.rs`、`store.rs`）

- [x] 失败测试 `turning_off_leaves_foreign_proxies_alone`（macOS、GNOME 用假命令，表驱动）：地址端口不是自己的不动；读不出来的照样关
- [x] 失败测试 `proxy_is_turned_off_at_the_port_it_was_set_to`：端口改了以后，关的是当初设上去的端口；托盘重启后也是（`run.json` 加 `proxy_port`，旧文件没有就用设置里的）

### 任务 5：遮盖（`mask.rs`）

- [x] `mask_cases` 加上漏掉的键；键名归一（小写、`_` 当 `-`）后按片段匹配 `password`、`secret`、`token`、`private-key` 等

### 任务 6：托盘套接字（`ipc.rs`）

- [x] 失败测试 `oversized_request_is_dropped`：超长且没有换行的请求被断开
- [x] 接受连接失败时歇 100 毫秒；起不了线程时丢掉连接而不是 panic（照 `service.rs`）

### 任务 7：CI 依赖扫描、清理、文档

- [x] `.github/workflows/audit.yml`：`Cargo.lock` 变了时跑，每周定时跑
- [x] 删 `ui/home.slint` 没用的导入；改 `scripts/dev-ui.sh` 过时注释
- [x] 设计文档 §4、3a 设计 §5、6a 设计 §3.2 同步；写报告；更新 `CLAUDE.md`
