# 第二阶段 2b-B 计划：sing-box 订阅类型

依据：设计文档 §4、§7、§8、§9。2b-A 之后，`Kernel` 已能跑两种内核，这里让 sing-box 也能当主内核。

## 实测（sing-box 1.14.10，macOS）

- Clash API 有 `/configs`（`mode`、`mode-list`）、`/proxies`、`PUT /proxies/{组}`；`PATCH /configs` 切模式不区分大小写。
- `mode-list` 只有 `Rule` 一项时，说明配置里没有 `clash_mode` 规则。
- `GLOBAL` 是 `Fallback` 类型，`all` 列出全部策略组（默认出站在最前）。
- 混合端口被占时，进程在控制接口应答前退出。

## 做法

1. **内容判断**（`subscription.rs`）：`check_singbox`——JSON 对象且有 `outbounds`；Clash YAML、链接列表、网页各给能照做的提示。UA 为 `sing-box <版本>`。
2. **生成配置**（`config::build_singbox`，纯函数）：顶层**白名单**，订阅是不可信内容（§8）。
   - `inbounds` 换成一个 `127.0.0.1:混合端口` 的 mixed；沿用订阅里 mixed/http/socks/tun 入站的 tag，让按 `inbound` 匹配的规则继续生效。
   - `experimental` 只留 `cache_file`（去掉 `path`）和我们的 `clash_api`。
   - 丢掉 `services`、`network_namespaces`、`certificate_providers`、`log.output`、`ntp.write_to_system`。
   - `tor` 出站、`wireguard` 以外的端点直接报错（能执行程序或开远程访问）；wireguard 去掉 `system`、`listen_port`。
3. **引擎**：`Kernel` 记住自己是哪种内核；`sing-box check` 通过后才停旧内核、起新的（没有热重载）；内容没变不重启；起不来换回上一份（mihomo 那一对或 `singbox/main-good.json`，两者只存一种）。`run.json` 记 `singbox`，供接管。
4. **界面**：类型下拉框加 `sing-box`；`Status.mode_switch` 为假时托盘的模式菜单置灰（§9）。

## 验证

单测（生成配置、内容判断、真实内核下的引擎切换/回退/接管/看护/模式），`cargo clippy --all-targets`、`cargo fmt --check`；用 `local.env` 的真实服务器走发布版端到端。
