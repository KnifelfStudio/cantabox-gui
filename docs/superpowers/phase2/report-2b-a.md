# 第二阶段 2b-A 报告（CantaBox 订阅类型与兼容模式）

日期：2026-12-22　平台：macOS（M4）　内核：mihomo 1.19.35、sing-box 1.14.10

## 做了什么

- 添加订阅时可选 mihomo / CantaBox 类型（窗口里是下拉框）；CantaBox 用 UA `cantabox-gui/<版本>`，检查 `cantabox` 格式版本（大于 1 报“请升级客户端”，不覆盖本地订阅）。地址栏填绝对路径即导入本地文件（界面只显示“本地文件”）。
- `src/relay.rs`：中转表是一个函数 `convert`（naive → sing-box；snell 带 `userkey` 且版本 4/5 → sing-box，出站写 `version: 4`；其余含 snell v6 留给 mihomo）。命中节点在 mihomo 配置里换成同名 socks5、`udp: true`；sing-box 只开本地 socks，每节点一个用户名（`auth_user`），末尾 reject；显式 DNS；`auto_detect_interface`；开 `clash_api` 用来判存活与接管。
- `kernel.rs` 加 `Flavor`，两个内核共用进程管理；`Engine::try_apply` 先起新 sing-box → 重载（或启动）mihomo → 停旧 sing-box；成功后 `good.yaml` 与 `singbox/good.json` 成对升级，内核起不来时成对回退。
- 托盘被杀后重启：两个内核都活着才接管，只剩 mihomo 时停掉它整体重来；sing-box 单独挂了，看护走重载路径（mihomo 不重启），60 秒内不重复尝试。

## 已验证（macOS）

- `cargo test`：81 个通过，另有 1 个 `#[ignore]`；`cargo clippy --all-targets` 无警告；`cargo fmt --check` 通过。需要内核的测试找不到二进制就跳过。
- 单测覆盖：中转表每一行、naive/snell 字段对应、`udp: true`、`dialer-proxy` 报错、DNS 选择、版本检查；引擎里 sing-box 缺失/自检失败时旧配置继续、中转端口上正确用户名通过而未知用户名与错误密码被拒、更新时换 sing-box 而 mihomo 不重启、切到普通订阅后 sing-box 停掉、托盘被杀后双接管、中转已死时不接管、看护只重起中转、`shutdown` 停两个、`good.json` 0600、`Status` 不含中转密码、窗口拿不到本地路径。
- 真实服务器端到端（发布版，隔离 HOME，本地文件订阅，`local.env` 里的 naive 与 snell 服务器）：
  - 状态汇总为 `naive ×1`（snell 服务器是 v6，带 `userkey` 留在 mihomo，符合表）；
  - 选 naive 节点（经 sing-box 中转）与选 snell 节点（经 mihomo），经 `127.0.0.1` 的混合端口取到的出口 IP 都等于对应服务器 IP；
  - `kill -9` 托盘后重启：mihomo 与 sing-box 的 pid 都不变；`kill -9` sing-box 后约 10 秒内被拉起（pid 变了），mihomo pid 不变，两个节点再次连通。
- 内存（`scripts/measure.sh`，footprint，发布版，托盘带着两个内核运行）：托盘 14 MB，开窗 30 秒后窗口进程 36 MB，关窗 30 秒后托盘 13 MB。2a 为 14 / 43 / 14。

- 最终审查（整分支）发现两处并已修复、各有先红后绿的测试：内核没在跑时“换回上一份能用的配置”从未成功（用新生成的控制端口/密钥去起写死了旧值的 `good.yaml`，2a 的同一处逻辑也有此问题）；接管来的内核死后 `stop()` 仍按 pid 发信号，pid 被复用时可能误杀别的进程。

## 未验证

- **UDP 不泄漏**：单测只证明 mihomo 侧 `udp: true`、sing-box 侧默认不开 UoT；物理网卡抓包没有在这个阶段重做（需要 root，第一阶段 `udp-off*` 已在 TUN 下验证过同一结构）。非 TUN 下 UDP 本来就不经混合端口，等第三阶段 TUN 时再验。
- **snell v5 带 `userkey` 经 sing-box**：当前 `local.env` 的 snell 服务器是 v6，所以这一行只有配置生成的单测，没有真连（第一阶段对 v5 服务器验证过同样的出站）。
- 订阅返回 `cantabox: 2` 的情形只有引擎单测，没有经窗口点过。
- Windows、Linux 未测；窗口里添加 CantaBox 订阅没有人手点过（走的是同一套套接字请求，由单测覆盖；截图确认了类型下拉框与中文显示）。

## 与计划的偏差

- DNS 服务器从 `dns.proxy-server-nameserver` / `dns.default-nameserver` 读（Clash 里这两项在 `dns` 段下）。
- `subscription::check_version` 留在 `subscription.rs`（公开），`config::build_cantabox` 复用，没有搬到 `relay.rs`。
- sing-box 自检不拒绝 `server_port: 0`，“sing-box 自检失败”的测试用 `quic: true` 加非法 `congestion-controller`。
- 给 `tray::tests::lock_is_exclusive_and_released_on_drop` 加了重试：并行测试 fork 子进程时会短暂继承 flock 的文件描述符，导致偶发失败（随新增的进程类测试变频繁）。

## 新增欠账（`grep -rn "ponytail:" src`）

- 本地文件只能手填路径，没有文件选择对话框。
- sing-box 与 mihomo 没起来时都是 60 秒重试一次，没有指数退避（设计 §6 写“按退避重启”）。
- `Relay.count` 目前只有测试读。
- 非 TUN 下不加 `PROCESS-NAME,sing-box,DIRECT` 兜底规则，第三阶段开 TUN 时再加。

## 审查遗留的小问题（已处理）

- 内核在跑但上一次应用失败（如后台重启中转失败）时，窗口与托盘菜单都会显示错误，不再只显示“运行中”。
- sing-box 的 `check`/`run` 加了 `--disable-color`，错误文案与 `singbox.log` 里不再有 ANSI 颜色码。
- 补了“无认证（`05 01 00` → `05 FF`）被拒”的中转鉴权测试。
- `free_port` 的端口竞态没有根治，留了 `// ponytail:` 注释，写明后果（一次 apply 报错、60 秒后重试）与升级路径（让内核自己选端口并回读，或失败时换端口重试一次）。
- 换 sing-box 的过程中托盘被杀：`run.json` 增加 `relay_spare`，记录换到一半的那个；重启时看到它就停掉它、不接管、整体重来，不再留下没人管的 sing-box。
- 订阅内容没变时（含每 24 小时的自动更新）沿用现有的 sing-box：按它现有的端口与密码生成配置，与 `good.json` 比较，相同就只重载 mihomo，长连接不断。

这几处改动之后没有重跑真实服务器的端到端，由带真实内核的单测覆盖。
