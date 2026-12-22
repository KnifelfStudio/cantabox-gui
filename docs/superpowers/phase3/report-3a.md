# 第三阶段 3a 报告（TUN 服务，macOS）

日期：2026-12-22　平台：macOS（M4）　内核：mihomo 1.19.35、sing-box 1.14.10

本文件随任务推进补全。现在只有“实测结论”一节。

## 实测结论（影响设计）

### 中转进程以普通用户运行（任务 1b）

设计 §4.4 的前提：TUN 开着时 mihomo 以 root 运行，sing-box 中转仍以安装者身份运行（`auto_detect_interface` 绑物理网卡，不依赖 root）。
用 `sudo RELAY_AS_USER=1 spikes/relay/run.py <用例>` 实测（脚本只把 sing-box 降为 `SUDO_UID`，mihomo 仍是 root，脚本打印 `relay runs as uid 501`），先退出 Clash Verge：

| 用例 | 结果 |
|---|---|
| `loop-rule` | PASS：TUN 下出口 = 服务器 IP，发往服务器的连接 0 条 |
| `loop-global` | PASS：同上 |
| `udp-off-rule` | PASS：`dig` 无应答，物理网卡上没有发往 223.5.5.5 的 UDP |
| `udp-on` | PASS：`dig` 有应答，物理网卡上没有发往 223.5.5.5 的 UDP |

结论：中转不需要 root，也不需要进服务；协议不用加“角色”。

两点限制，别把它们读成更强的证据：

- 开发盘 `/Volumes/AppleDisk` 以 `noowners` 挂载，文件属主被忽略。这组结果只证明“降权后的 sing-box 能起来并转发”，**不证明** chown 逻辑（套接字、家目录属主）在真实属主下成立，那部分要在任务 11 的真机验证里看（数据目录在系统盘上）。
- `loop-*` 用例里“基线 IP”这次取到的是空串，所以 `出口 != 基线` 那半个判据空转；通过靠的是 `出口 == 服务器 IP` 且没有回环连接，前者说明流量确实经中转出去了。
