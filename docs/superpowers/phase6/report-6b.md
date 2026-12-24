# 第六阶段 6b 报告（GitHub Actions，Windows 与 Linux 安装包）

日期：2026-12-24　开发机：macOS 27.3（M4）　**Linux、Windows 只在 GitHub 的虚拟机上跑过：没有人看过界面，TUN 授权和系统代理没试过。**

设计见 `docs/superpowers/specs/2026-12-24-phase6b-ci-packages-design.md`，计划见 `docs/superpowers/plans/2026-12-24-phase6b-ci-packages.md`。

## 做了什么

- **仓库**：公开在 `KnifelfStudio/cantabox-gui`。推送前改写了全部历史（163 个提交不变）：测试服务器 IP 换成 `203.0.113.1`，提交邮箱换成 GitHub 匿名邮箱。
- **`ci.yml`**：每次推送在 Linux、Windows、macOS 上跑 `fmt`、`clippy -D warnings`、用钉死版本真实内核跑全部测试。
- **`release.yml`**：推 `v*` 标签出六套安装包并建草稿发布，手动触发只出包。
- **打包**：`scripts/package-{linux,windows}.sh`、`packaging/linux/`、`packaging/windows/installer.nsi`；装、起、卸的冒烟脚本 `scripts/smoke-linux.sh`、`smoke-windows.ps1`。三个打包脚本共用 `fetch.sh`（按 `kernels.lock` 的摘要下载）与 `licenses.sh`。
- **打 dmg 加重试**：托管 runner 上 `hdiutil create` 偶尔报 `Resource busy`（actions/runner-images#7522）。修复在 `v0.1.0` 标签之后，标签里的脚本没有。
- **上 Windows、Linux 才暴露的问题**：
  - 产品缺陷：Windows 命名管道名是全机共用的，第二个用户（或另一个数据目录）会“拒绝访问”。现在带上数据目录的散列。
  - Windows 上不弹控制台窗口；随包地理数据放在程序旁的 `geo/`；窗口图标。
  - AppImage：开机启动项写 `$APPIMAGE` 而不是挂载点里的路径；装 TUN 服务前把程序复制出挂载点（root 读不了）。
  - 若干只在那两个平台失败的测试（依赖 `/bin/sleep`、`kill`、Unix 路径），和一个本地偶发失败（`guard` 测试重新绑定端口时与并发起的子进程抢）。

## 合并后补修（2026-12-24）

`main` 上一次 Windows 测试卡满 6 小时。两个原因：

- **卡住**：CI 为了查“跳过”给 `cargo test` 接了 `| tee`。Windows 子进程继承父进程的输出句柄，失败的测试留下的 mihomo 让管道一直不关。改成写文件，并给任务加超时。用临时分支做过最小复现：旧写法 3 分钟超时，新写法立刻报错。
- **测试偶发失败**：mihomo 的混合端口要同时占 TCP、UDP，`free_port()` 只查 TCP（本机约 1/450 的 TCP 空闲端口 UDP 被占）；另外 mihomo 的控制接口先通、代理端口后开。两处都修了，原来失败的两个测试在本机跑 800 次无失败。

## 验证了什么

| 项 | 结果 |
|---|---|
| CI 测试（提交 `4748c46`） | Linux 331 通过；Windows 275 通过；macOS（Intel）335 通过、1 忽略 |
| 有没有测试因为缺内核或工具悄悄跳过 | CI 打出全部测试输出，出现“跳过”就失败；三个平台都通过。缺内核时很多测试直接返回、算通过，所以要这道检查 |
| Windows x64、arm64 安装包（冒烟） | 静默安装；界面子系统无控制台；包内内核用包内地理数据自检通过；托盘与窗口进程存活；运行中拒绝覆盖安装；卸载移除 TUN 服务与目录 |
| Linux x64、arm64 安装包（冒烟） | 装 deb；包内内核自检通过；`xvfb` 下应用起来（没有托盘宿主，注册失败但应用继续）；升级保留服务、卸载移除服务；AppImage 可用 |
| macOS arm64 打包（本机） | `codesign --verify` 通过；内核版本、四个地理数据、许可证文件齐全；把 `kernels.lock` 摘要改错，脚本退出码 1 |
| 历史改写后检查 | 本地所有分支里测试服务器 IP、个人邮箱各 0 处 |
| `v0.1.0` 发布流程（提交 `e187bdf`） | 草稿发布建出：八个安装包加 `SHA256SUMS`，下载后校验全部通过；匿名访问 `releases/latest` 为 404（草稿不公开）。第一次运行 macOS arm64 在生成 dmg 时失败，重跑后成功 |
| 草稿里的 macOS arm64 dmg（Intel 机器交叉打的） | 在 M4 上挂载：三个程序都是 arm64，签名校验通过，能运行，四个地理数据齐全。没装、没打开界面 |
| `hdiutil` 重试 | 用假 `hdiutil` 实跑：忙两次后成功且 dmg 校验有效；一直忙则 5 次后退出码 1 |

## 未验证

- **Linux、Windows 真机**：界面外观、托盘图标与菜单、系统代理、TUN 授权（pkexec、UAC）与 TUN 本身。3b 报告的真机清单仍然有效。
- **AppImage 里装 TUN 服务**：复制出挂载点只有单测。
- **Windows 卸载时移除开机启动项**：脚本里有，冒烟没有先打开开机启动再卸。
- macOS 包装进“应用程序”、下载后首次打开（6a 欠账）。macOS 窗口图标没看过。

## 已知限制

- 产品里还有两处同源的小缺口，没改：改混合端口时只查 TCP 是否被占，UDP 被别的程序占着的端口会通过检查，但 mihomo 不监听；引擎只等内核的控制接口，mihomo 代理端口晚开几毫秒到一百多毫秒，这时系统代理已经指过去了。
- 安装包都没有签名，Windows SmartScreen 与 macOS 会拦一次。
- macOS 两个包现在在 Intel runner 上打（arm64 交叉编译），CI 的 macOS 测试也只在 Intel 上跑：GitHub 的 arm64 macOS runner 在 12-24 凌晨连续领不到任务。Intel 镜像 2027-08 下线，到时换回。
- 仓库还没有 README。
- 改写历史前的备份在仓库外 `/Volumes/AppleDisk/Project/cantabox-gui-before-rewrite.bundle`，**里面有旧 IP 和个人邮箱，别分享**；确认不需要后可删。
