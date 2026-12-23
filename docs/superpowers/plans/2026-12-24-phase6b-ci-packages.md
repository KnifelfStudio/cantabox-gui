# 第六阶段 6b 实现计划：GitHub Actions 与 Windows、Linux 安装包

**目标**：推代码就在三个平台跑测试；推版本标签就出全部安装包的草稿发布。

**做法**：先改应用代码里打包后会坏的地方，再写打包脚本和工作流，在 Actions 上跑到全绿。

**依据**：`docs/superpowers/specs/2026-12-24-phase6b-ci-packages-design.md`。历史改写与建仓库已做完。

**涉及文件**

- 新增：`.github/workflows/{ci,release}.yml`、`scripts/{fetch.sh,licenses.sh,package-linux.sh,package-windows.sh,smoke-linux.sh,smoke-windows.sh}`、`packaging/linux/{cantabox-gui.desktop,prerm}`、`packaging/windows/installer.nsi`、`assets/app-icon.ico`、`docs/superpowers/phase6/report-6b.md`
- 改：`src/{main,kernel,platform,linux}.rs`、`ui/window.slint`、`packaging/{kernels.lock,THIRD-PARTY.md}`、`scripts/package-macos.sh`、主设计文档、`CLAUDE.md`

**约定**：分支 `phase6b`，每个任务一次提交。代码任务收尾跑 `cargo test && cargo clippy --all-targets && cargo fmt && CROSS_CMD=clippy scripts/check-cross.sh`。

### 任务 1：随包地理数据的位置（`src/kernel.rs`）

- [ ] 失败测试 `geo_dir_beside_exe`：临时目录里表驱动——旁边有 `geo/` → 它；只有 `../Resources/geo` → 它；两个都有 → 旁边的；都没有 → None
- [ ] `fn geo_dir_for(exe: &Path) -> Option<PathBuf>`，`bundled_geo_dir` 调它
- [ ] 提交 `feat: find the bundled geo data next to the executable`

### 任务 2：AppImage 的开机启动（`src/platform.rs`）

- [ ] 失败测试 `appimage_launch_path`：`(exe, APPDIR, APPIMAGE)` 表——exe 在 APPDIR 里且 APPIMAGE 非空 → APPIMAGE；exe 在别处（继承来的变量）→ exe；缺任一个、空串、APPDIR 是相对路径 → exe
- [ ] `fn launch_path(exe, appdir, appimage) -> PathBuf`，`own_exe` 用它；删掉那条 `ponytail:`
- [ ] 提交 `fix: point start at login at the AppImage file`

### 任务 3：AppImage 装 TUN 服务（`src/linux.rs`）

- [ ] 失败测试 `stage_copies_programs_out_of_the_mount`：复制三个程序与 `libcronet*`，不带别的文件，返回的路径都在临时目录里、目录权限 0700、家目录与 owner 不变
- [ ] `fn stage(a: &InstallArgs, dir: &Path) -> io::Result<InstallArgs>`（`dir` 用 `create` 新建，已存在就失败）；`install` 在 exe 位于 `$APPDIR` 时走它，装完删目录
- [ ] 提交 `fix: copy programs out of the AppImage before installing the service`

### 任务 4：Windows 控制台与窗口图标

- [ ] `src/main.rs`：`#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]`
- [ ] `ui/window.slint`：`MainWindow` 加 `icon: @image-url("../assets/icon.png")`
- [ ] 没有单测（编译属性与一行界面）；由任务 8 的冒烟检查 PE 子系统
- [ ] 提交 `fix: no console window on Windows, give the window an icon`

### 任务 5：内核清单、下载与许可证脚本

- [ ] `packaging/kernels.lock` 改成 `名字 系统-架构 sha256 地址`，补 linux、windows 各两架构（摘要取自 GitHub Release）
- [ ] `scripts/fetch.sh`：`kernels <系统-架构> <目录>`、`geo <目录>`，带摘要校验；`scripts/package-macos.sh` 改用它
- [ ] `scripts/licenses.sh <目标三元组> <输出文件>`：按 `cargo metadata` 收集依赖的名字、版本、许可证声明与 LICENSE/COPYING/NOTICE 文件
- [ ] 本机 `scripts/package-macos.sh arm64` 通过，`codesign --verify` 通过；改错一个摘要脚本要失败
- [ ] 提交 `build: share kernel fetching and collect dependency licenses`

### 任务 6：`ci.yml`

- [ ] 三平台矩阵：fmt、clippy `-D warnings`、`cargo test`（内核用 `fetch.sh` 取）
- [ ] 推 `phase6b`，`gh run watch`；Linux、Windows 上的失败逐个按根因修（每个修复带测试或指向已失败的测试）
- [ ] 三个平台全绿

### 任务 7：Linux 包

- [ ] `scripts/package-linux.sh [x64|arm64]`：deb（`dpkg-deb --root-owner-group`）与 AppImage（钉版本的 appimagetool 与 runtime）
- [ ] `packaging/linux/prerm`：只在 `remove` 时停用并删服务
- [ ] `scripts/smoke-linux.sh`：装 deb、内核用包内地理数据自检、xvfb 下起托盘、卸载；AppImage 解开做内核检查
- [ ] 提交 `build: package deb and AppImage`

### 任务 8：Windows 包

- [ ] `packaging/windows/installer.nsi`、`scripts/package-windows.sh [x64|arm64]`、`assets/app-icon.ico`
- [ ] `scripts/smoke-windows.sh`：`/S` 安装、PE 子系统 = GUI、内核自检、起托盘、`/S` 卸载
- [ ] 提交 `build: package the Windows installer`

### 任务 9：`release.yml`

- [ ] 六个组合出包 + 冒烟 + 上传；标签触发时核对版本并建草稿发布
- [ ] 手动触发跑到全绿（`workflow_dispatch` 要等文件进了 `main` 才能点，所以先临时加 `push: branches: [phase6b]`，合并前删掉）
- [ ] 提交 `ci: build all packages on version tags`

### 任务 10：收尾

- [ ] 合并到 `main` 并推送，确认 `main` 上 CI 绿
- [ ] `docs/superpowers/phase6/report-6b.md`、`CLAUDE.md` 进度与命令、主设计 §12
