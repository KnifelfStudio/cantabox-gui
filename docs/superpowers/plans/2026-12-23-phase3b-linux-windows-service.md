# 3b 计划：Linux 与 Windows 的 TUN 服务

设计：`docs/superpowers/specs/2026-12-23-phase3b-linux-windows-service-design.md`。每一步做完跑 `cargo test`（macOS）与 `scripts/check-cross.sh`（Linux、Windows 类型检查）。

- [x] **1 交叉检查脚本**：`scripts/check-cross.sh`——假 pkg-config、空操作 C 编译器，对两个目标 `cargo check --all-targets`。先让现有代码在两个目标上过，再改东西，这样后面的报错一定是我引入的。
- [x] **2 共用改动（先于平台代码）**
  - `service::Opts.owner_uid: u32` → `owner: String`；Unix `peer_ok` 解析成数字、失败即拒（`None == None` 不能放行）；`serve` 启动时校验。
  - `service::state` 按连接错误分类 + `platform::registered()`（仅当 `socket` 就是系统套接字时问）。
  - `serve_conn` 的 `set_recv_timeout` 失败不致命（Windows 管道不支持）；`serve` 返回 `Handle`，供 SCM 停止时停内核。
  - `main.rs`：`--owner-uid | --owner-sid`，`Mode::Service { owner: String }`。
  - `STRIPPED` 加 `iptables`、`external-controller-pipe`；`kernel_command` 在 Windows 保留 `SystemRoot`。
- [x] **3 平台门面** `src/platform.rs`；`macos.rs` 改成导出同一组名字（`SERVICE_SOCKET`、`InstallArgs{owner}`、`install_service`、`uninstall_service`、`registered`；`install`/`uninstall` 由门面包一层输入校验；Unix 共用的 `run_service`、`current_owner` 也在门面里），`engine.rs`、`main.rs` 改走门面。macOS 行为不变，3a 的测试照旧。
- [x] **4 Linux** `src/linux.rs`：unit 生成、安装/卸载脚本（`tar` 复制、`systemctl`）、`pkexec` 运行与退出码翻译、前置检查。测试：unit 字段、脚本引号与步骤顺序、`sh -n`、卸载脚本整段钉死、退出码翻译。
- [x] **5 Windows** `src/windows.rs`：Base64、`ps_str`、安装/卸载 PowerShell 脚本、UAC 外壳命令、退出码翻译、SDDL；`cfg(windows)` 部分：`run_service`（SCM）、管道安全描述符、Job Object、`current_owner`（`whoami /user`）、`registered`（看服务目录在不在）。`Cargo.toml` 加三个 Windows 专有依赖。
- [x] **6 内核接线**：`Kernel::spawn_service` 起内核后调 `platform::bind_to_service(&child)`（Windows 放进 Job Object，其他平台空操作）。
- [x] **7 验证**：`cargo test`、`cargo clippy --all-targets`、`cargo fmt --check`、`check-cross.sh`（含 clippy）、Linux 安装脚本带桩真跑一遍（含重装）。
  **没做成**：下载 `pwsh` 到临时目录检查 PowerShell 语法——下载并执行二进制被权限分类器拦下，我没有换办法绕。改成测试 `scripts_parse_in_powershell_when_available`：机器上有 `pwsh`/`powershell` 就用它的解析器检查三个脚本，没有就跳过；在 Windows 上 `cargo test` 会自动检查。
- [x] **8 文档**：`phase3/report-3b.md`（含逐条未验证项）、`CLAUDE.md` 进度与参数表、主设计文档 §7、§8、§12。
