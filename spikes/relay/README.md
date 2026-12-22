# 兼容模式验证（第一阶段 Task 4、5）

1. `bin/mihomo`：复制自 Clash Verge 的 `verge-mihomo`（1.19.35）。
2. `bin/sing-box`：官方 Release 1.14.10 darwin-arm64，已校验 sha256；构建标签含 `with_naive_outbound`。
3. `cp env.example local.env` 并填写服务器信息（`local.env`、`bin/` 都不入库）。
4. `./run.py <case>`，case 见 `run.py` 顶部说明。不需要 root 的可直接跑；TUN 类用 `sudo ./run.py <case>`，且要先退出 Clash Verge。
