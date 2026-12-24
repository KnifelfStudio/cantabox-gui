# 二次审计修复报告

日期：2026-12-24　开发机：macOS 27.3（M4）　分支：`fix/audit`　**Windows、Linux 的测试在 CI 上跑过，没有在真机上用过。**

计划见 `docs/superpowers/plans/2026-12-24-audit2-fixes.md`。

## 做了什么

| 审计项 | 结果 |
|---|---|
| 1 EasyTier 节点能让订阅方反向连进来 | `config::block_easytier`：节点直接拒绝；provider 并入 `exclude-type: easytier`；provider 用了 `override-expr` 也拒绝 |
| 2 wireguard 端点同样的问题 | `config::reject_endpoint_inbound`：第一条路由规则按端点 tag 拒绝入向，没写 tag 的补上序号 |
| 3 订阅能换掉所有订阅共用的地理数据 | `geox-url`、`geo-auto-update`、`geo-update-interval` 加进 `STRIPPED` |
| 4 关系统代理时误关别人的 | 三个平台都先看还是不是我们设的地址和端口。端口记的是当初设上去的（`run.json` 加 `proxy_port`），换过端口也关得对；读不出来的照样关 |
| 5 最终配置页漏遮口令 | 键名归一后按片段匹配（`secret`、`token`、`private-key` 等），以后加协议也多半能遮住 |
| 6 托盘套接字空转、不限长度 | 接受连接的循环抽成 `ipc::serve_each`，与 TUN 服务共用；请求行上限 1 MiB |
| 7 没有依赖漏洞扫描 | `.github/workflows/audit.yml`：`Cargo.lock` 变了时和每周一各扫一次 |
| 清理 | `ui/home.slint` 没用的导入、`scripts/dev-ui.sh` 过时的注释 |

1–3 在托盘与服务里各做一遍，`service::PROTO` 改为 5。

## 和审计建议不同的地方

- **只靠 `exclude-type` 挡不住 provider 里的 EasyTier**：审计报告原来这么建议。读源码发现内核先按类型筛、再执行 `override`，`.type = "easy" + "tier"` 就能在筛过之后改回来，真实内核上成立。表达式没法静态判断，所以有 `override-expr` 的 provider 整个拒绝。
- **没有禁 tailscale、zerotier**：审计时建议一并禁。1.19.35 源码里两者都没有对外通告路由的选项，tailscale 没有监听的端口明确不转给本机，zerotier 用的是 wireguard 出站那套用户态网络栈（实测没有入向）。禁了只会误伤正常用法。

## 验证了什么

| 项 | 结果 |
|---|---|
| `cargo test` | 363 通过、2 忽略（动手前 358）；`clippy`、`fmt`、`CROSS_CMD=clippy scripts/check-cross.sh` 干净 |
| CI（提交 `d53600d`） | macOS（Intel）363 通过、2 忽略；Windows 295 通过；Linux 359 通过、1 忽略；没有跳过的测试。Windows 上读写注册表的测试、三个平台上用真实内核自检清洗后的配置都在内 |
| 依赖扫描（`audit.yml`） | 592 个包没有已知漏洞，8 条“无人维护”提示 |
| 新测试 | 都先看着失败再实现；例外是 Windows 的注册表测试，只在 Windows 上能跑 |
| wireguard（两个真实 sing-box，配置由正式代码生成） | 对端连受害者的回环服务：修之前 3/3 成功，修之后托盘、服务两份配置都是 0/3；经隧道出站照常通 |
| 地理数据（真实 mihomo） | 修之前 `GeoSite.dat` 被换掉，修之后没有下载、文件没变 |
| provider 里的 easytier（真实 mihomo，inline 与 http 两种） | 被筛掉，同一 provider 里别的节点照常 |

## 未验证

- **TUN 服务真机**：服务端清洗只用单测和用户态内核验过，没有以 root 跑过。
- **系统代理**：判断逻辑用假命令测，没有在真的系统设置上和 Clash Verge 来回切过；Windows 真正开关代理的那几行没运行过（只测了注册表读写），GNOME 分支只用假 `gsettings` 测过。
- **`audit.yml` 的定时触发**：GitHub 只在默认分支上跑定时任务，合并到 `main` 之后才生效；推送触发的已跑过。

## 需要知道的

- **装过 TUN 服务的用户要再重装一次服务**，会弹一次管理员授权。
- 含 `easytier` 节点或 `override-expr` 的订阅会整份报错、换不上去，界面上写明原因。
- 如果以前用过的订阅已经换掉了地理数据，这次修复不会还原它：删掉数据目录里 `mihomo/GeoSite.dat`、`geoip.metadb` 等文件再重启应用，会从安装包里重新放一份。
