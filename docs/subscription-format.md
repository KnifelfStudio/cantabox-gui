# CantaBox 订阅格式 v1

完整沿用 mihomo 的 YAML，只增加它没有的节点类型。策略组、规则、DNS 都不变，超集节点和普通节点一样按名字被策略组引用。添加订阅时类型选 CantaBox；新增的节点由 sing-box 在本地中转，其余仍由 mihomo 处理。

```yaml
cantabox: 1                  # 格式版本；缺省视为普通 Clash 配置

proxies:
  - name: 香港 naive
    type: naive              # 新增类型
    server: hk.example.com
    port: 443
    username: alice
    password: secret
    sni: hk.example.com      # 可选，缺省同 server
    quic: false              # 可选：不写 = TCP 走 HTTP/2、UDP 优先走 QUIC；true = 全走 QUIC（HTTP/3）；false = 全走 HTTP/2
    congestion-controller: cubic  # 可选，只对 QUIC 有效：bbr、bbr2、cubic、reno
    udp-over-tcp: true       # 可选，缺省 true，转发应用的 UDP；服务端要是 sing-box

  - name: 日本 snell
    type: snell              # mihomo 已有的类型，字段沿用它的
    server: jp.example.com
    port: 8443
    psk: shared-psk
    userkey: alice-key
    version: 4
```

- `quic` 与 `udp-over-tcp` 互不相关：前者决定怎么连服务器，后者决定能不能转发应用的 UDP。sing-box 的 naive 入站两样都支持；CantaBox 的 naive 入站带 TLS，已经在同一端口开了 QUIC，但防火墙要放行该端口的 UDP。
- naive 用 UDP over TCP 支持 UDP，所以 `udp-over-tcp` 缺省开启：naive 协议本身不转发 UDP，面板的订阅又不写这个字段，缺省关等于所有 naive 节点都没有 UDP。实测（macOS，不开 TUN，真实 sing-box 服务端）：订阅不写这个字段时 HTTP/2 与 QUIC 两种连法的 UDP 都通，写 `false` 时被拒。服务端不是 sing-box 时 UDP 仍然不通，应用要等到超时而不是立即被拒（按协议推断，没测过）；这种节点写 `udp-over-tcp: false`。
- `quic` 不写时，应用的 UDP 优先走 QUIC，不通再降级为 HTTP/2 上的 UDP over TCP；TCP 固定走 HTTP/2，不受 UDP 被封、限速的影响。sing-box 的 naive 没有原生的 UDP over QUIC（看过 1.14.10 源码，两端都只有 UoT 封装），所以“走 QUIC”是 UoT 封装跑在 QUIC 连接里：避开了 TCP，但同一个 UDP 会话内仍按顺序、丢包会重传。写 `true` 时全走 QUIC 且不会退回，UDP 被封锁的网络里会直接连不上。
- 证书一律校验，不提供跳过选项，与 CantaBox 现有做法一致。
- `cantabox` 大于客户端认识的版本时，提示升级客户端，不猜着解析。这个键在交给 mihomo 之前去掉。
- 新增类型只能写在 `proxies` 里。`proxy-providers` 由 mihomo 自己下载，客户端看不到里面的节点，v1 不支持在其中使用。新增类型也不支持 `dialer-proxy`，写了就报错，不悄悄忽略。
- 现有 Clash 客户端读不了这种格式：实测 mihomo 1.19.35 遇到一个 `type: naive` 就拒绝整份配置。所以面板必须把它作为单独的格式输出，不能混进现有 Clash 订阅。

转成 sing-box 出站时的字段对应：

| 超集字段 | sing-box 字段 |
|---|---|
| `server`、`port`、`username`、`password`、`psk`、`userkey` | 同名，`port` → `server_port` |
| naive `sni` | `tls.server_name`（`tls.enabled` 固定为 true） |
| naive `quic`、`congestion-controller` | `quic`、`quic_congestion_control`；没写 `quic` 时另加一个 QUIC 出站和 `urltest` 组，只给 UDP 用 |
| naive `udp-over-tcp` | `udp_over_tcp`（没写按 true，写 `false` 才不加） |
| snell `version` 4 或 5 | `version: 4` |
| snell `obfs-opts.mode`、`obfs-opts.host` | `obfs_mode`、`obfs_host` |
