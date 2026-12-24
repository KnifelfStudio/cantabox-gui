# 第三方组件 / Third-party components

CantaBox GUI 以 GPL-3.0 发布（见 `LICENSE`）。安装包里另带以下组件，均未修改。
CantaBox GUI is released under GPL-3.0 (see `LICENSE`). The package also contains the unmodified components below.

| 组件 / Component | 许可证 / License | 源码 / Source |
|---|---|---|
| mihomo | GPL-3.0 | https://github.com/MetaCubeX/mihomo |
| sing-box（含 Cronet，BSD-3-Clause / includes Cronet） | GPL-3.0-or-later | https://github.com/SagerNet/sing-box |
| meta-rules-dat（`geo/`） | GPL-3.0 | https://github.com/MetaCubeX/meta-rules-dat |
| Slint | GPL-3.0 | https://github.com/slint-ui/slint |

版本与下载地址见本项目的 `packaging/kernels.lock`。
Versions and download URLs are in `packaging/kernels.lock` of this project.

在应用里更新的内核和地理数据，由应用从上面各项目的官方 GitHub 发布下载，版本会比安装包里的新。
Cores and geo data updated from within the app are downloaded from the official GitHub releases of the projects above, and are newer than the ones in the package.

Rust 依赖的清单与许可证原文见同目录的 `THIRD-PARTY-RUST.txt`。
Rust dependencies and their license texts are in `THIRD-PARTY-RUST.txt` next to this file.

This product includes GeoLite2 data created by MaxMind, available from https://www.maxmind.com.

解锁检测的判定方法移植自 Clash Verge Rev（GPL-3.0）。
The unlock checks are ported from Clash Verge Rev (GPL-3.0): https://github.com/clash-verge-rev/clash-verge-rev
