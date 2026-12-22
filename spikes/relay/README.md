# 兼容模式验证（第一阶段 Task 4、5）

1. `bin/mihomo`：复制自 Clash Verge 的 `verge-mihomo`（1.19.35）。
2. `bin/sing-box`：官方 Release 1.14.10 darwin-arm64，已校验 sha256；构建标签含 `with_naive_outbound`。
3. `cp env.example local.env` 并填写服务器信息（`local.env`、`bin/` 都不入库）。
4. `./run.sh <case>`，case：`loop-rule loop-global udp-off udp-on dns-system dns-explicit snell`。TUN 需要 sudo。
