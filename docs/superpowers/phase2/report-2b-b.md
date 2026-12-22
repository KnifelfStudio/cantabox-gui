# 第二阶段 2b-B 报告（sing-box 订阅类型）

日期：2026-12-22　平台：macOS（M4）　内核：mihomo 1.19.35、sing-box 1.14.10

## 做了什么

- 添加订阅时可选 sing-box 类型：UA `sing-box <版本>`；内容必须是带 `outbounds` 的 JSON，返回 Clash 配置或链接列表时提示换类型。
- `config::build_singbox`：订阅按不可信内容处理。顶层白名单；入站换成本地 mixed（沿用订阅的入站 tag）；`experimental` 只留去掉 `path` 的 `cache_file` 与我们的 `clash_api`；`log.output`、`ntp.write_to_system`、`services` 等丢掉；`tor` 出站与 wireguard 以外的端点报错。`cache_id` 固定为订阅 id，两个订阅的缓存互不影响。
- `Kernel` 记住自己是哪种内核。sing-box 当主内核时：`sing-box check` 通过才停旧起新，内容没变不重启，起不来换回上一份；两种订阅之间切换时先停掉另一套。`run.json` 记 `singbox`，托盘重启后接管。
- 订阅里没有 `clash_mode` 规则时，托盘的模式菜单置灰（设计 §9）。

## 实测结论（影响设计）

- **sing-box 解析键名不区分大小写**：`Outbounds`、`log.Output` 都生效，同一对象里的 `Type` 能盖掉 `type`。按小写字段名做的过滤可以被绕过，所以带大写或非 ASCII 字段名的订阅整份拒绝（`headers`、`predefined` 里的键是数据，除外）。第三阶段服务端复查必须照做。
- `PATCH /configs` 切模式不区分大小写；`mode-list` 只有 `Rule` 时说明没有 `clash_mode` 规则。
- `GLOBAL` 是 `Fallback` 类型，现有的策略组读取逻辑不用改。
- 混合端口被占时，进程在控制接口应答前退出，会被当作启动失败。

## 已验证（macOS）

- `cargo test`：93 个通过（连跑 5 次），另有 1 个 `#[ignore]`；`cargo clippy --all-targets` 无警告；`cargo fmt --check` 通过。
- 真实 naive 服务器端到端（发布版，隔离 HOME，手写的本地 sing-box 订阅，本机 Clash Verge TUN 开着）：
  选 naive 节点时出口是服务器，选 direct 时不是；全局、直连、规则三种模式按 `clash_mode` 生效；内容没变的更新不重启；
  `kill -9` 托盘后接管同一个 sing-box；`kill -9` sing-box 后被拉起且节点选择保持；切到 mihomo 订阅再切回，任一时刻只有一个内核。
- 内存（footprint，发布版，托盘带着 sing-box）：托盘 14 MB，开窗 30 秒后窗口进程 38 MB，关窗 30 秒后托盘 14 MB。
  前面一次运行读到过托盘 21 MB（开窗前后相同），再跑一次没有复现，原因不明。

## 未验证

- 真实面板下发的 sing-box 订阅（只用手写文件测过）。
- 带远程规则集的订阅首次启动：只测了下载失败会回退，没测真从 GitHub 下载成功。启动期间引擎持锁，最长 30 秒，窗口调用会等待。
- 窗口下拉框的新选项、托盘模式菜单置灰没有人手看过（`Status.mode_switch` 有单测）。
- Windows、Linux、TUN。

## 已知欠账

- 托盘在内核启动过程中被杀，这个内核还没记进 `run.json`，会留下占着混合端口的进程；mihomo 路径原本就有。
- 订阅 JSON 里不允许注释（sing-box 允许）。
- 端点只放行 wireguard。
