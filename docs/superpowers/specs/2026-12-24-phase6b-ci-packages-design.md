# 第六阶段 6b 设计：GitHub Actions，Windows 与 Linux 安装包

日期：2026-12-24　状态：已确认

主设计：`2026-12-21-cantabox-gui-design.md`（§8、§10、§11、§12）。标记：**[定]** 用户确认过的；**[提]** 我补的，可以改；**[验]** 实测过的。

## 1. 仓库 [定]

公开仓库 `KnifelfStudio/cantabox-gui`。推送前改写了全部历史：测试服务器 IP 换成文档示例地址 `203.0.113.1`，提交邮箱换成 GitHub 匿名邮箱。只推 `main` 和本阶段分支。

## 2. 两个工作流

- `ci.yml`（推送、PR）：Linux、Windows、macOS 上跑 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`，内核用 `packaging/kernels.lock` 里钉的版本（主设计 §11）。
- `release.yml`（推 `v*` 标签，或手动触发）：六个原生组合出包；标签触发时建**草稿** release，发布由人点。标签必须等于 `Cargo.toml` 的版本。

## 3. 产物 [提]

| 平台 | 产物 | 装到哪 |
|---|---|---|
| macOS arm64、x64 | dmg（6a 的脚本） | `/Applications` |
| Windows x64、arm64 | `setup.exe`（NSIS） | `%ProgramFiles%\CantaBox GUI` |
| Linux x64、arm64 | `.deb`、`.AppImage` | `/usr/lib/cantabox-gui`（deb） |

包里都有：程序、两个内核（Linux、Windows 的 sing-box 连同 `libcronet`）、`geo/` 下四个地理数据、`LICENSE`、`THIRD-PARTY.md`、Rust 依赖的许可证全文。

- Windows 目录不能是 `%ProgramFiles%\CantaBox`：那是 TUN 服务目录，卸载服务会整个删掉。
- Windows 安装程序要管理员权限。应用在运行时拒绝安装、卸载，提示先从托盘退出（强杀托盘会留下内核和系统代理）。
- 卸载应用时移除 TUN 服务（主设计 §8）：Windows 卸载程序、deb 的 `prerm`（只在 `remove` 时，升级不动）。AppImage 没有卸载钩子，要先在设置页卸载。
- 卸载不删用户数据。

## 4. 代码改动

1. **Windows 不带控制台窗口**：release 构建用 `windows_subsystem = "windows"`。
2. **随包地理数据的位置**：先找可执行文件旁的 `geo/`（Linux、Windows），再找 `../Resources/geo`（macOS）。
3. **窗口图标**：`MainWindow` 设 `icon`（Windows 任务栏缺省没有图标）。
4. **AppImage 的开机启动**：当前程序在 `$APPDIR` 里时，启动项写 `$APPIMAGE`。要核对 `APPDIR`，因为这两个变量会被子进程继承。
5. **AppImage 装 TUN 服务**：root 读不了用户的 FUSE 挂载点。授权前先把三个程序与 `libcronet*` 复制到只有自己能进的临时目录，装完删掉。信任前提与现在相同（来源本来就在用户可写路径上）。

## 5. 测试

- 单测（表驱动）：地理数据目录查找、开机启动路径取舍、临时复制。
- CI：三平台用真实内核跑全部测试。
- 出包后在原生机器上冒烟：装上（deb 用 `apt`，exe 用 `/S`），用包里的内核和地理数据对含 `GEOIP`/`GEOSITE`/`IP-ASN`、`geox-url` 指向死端口的配置做 `mihomo -t`；起托盘几秒确认没退出；卸载后确认文件没了。AppImage 解开后做同样的内核检查。

## 6. 不做

签名与公证、应用内更新（6c）、给 exe 嵌图标资源、发行版仓库与 winget。TUN 授权、系统代理、界面外观在 Actions 里验证不了，3b 的真机清单仍然有效。
