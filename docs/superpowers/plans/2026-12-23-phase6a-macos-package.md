# 第六阶段 6a 实现计划：macOS 安装包

**目标**：一条命令出可安装的 `CantaBox.app` 与 dmg，内核和地理数据随包，装完离线可用。

**做法**：先改应用代码（内核版本取舍、地理数据播种、临时路径、reopen），再画图标、写打包脚本，最后实装验收。

**依据**：`docs/superpowers/specs/2026-12-23-phase6a-macos-package-design.md`。

**涉及文件**

- 新增：`scripts/package-macos.sh`、`packaging/{kernels.lock,Info.plist,THIRD-PARTY.md,icon.swift}`、`LICENSE`、`assets/app-icon.png`、`docs/superpowers/phase6/report-6a.md`
- 改：`src/{kernel,tray,platform,macos}.rs`、`Cargo.toml`、`assets/icon.png`、`.gitignore`、`translations/en/LC_MESSAGES/cantabox-gui.po`（若新增界面文字）、主设计文档、`CLAUDE.md`

**约定**

- 分支 `phase6a`，每个任务提交一次，不推送。
- 每个代码任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；改了平台相关代码跑 `scripts/check-cross.sh`。
- 看界面别点“系统代理”“TUN”开关。开发机上别的代理软件不要停。

---

### 任务 1：内核取版本高的

文件：`src/kernel.rs`

- [ ] 失败测试 `newest_kernel_wins`（unix，用打印版本号的脚本当假内核，表驱动）：数据目录旧 → 随包的；数据目录新 → 数据目录的；一样 → 数据目录的；1.14.9 对 1.14.11 按数值比；数据目录的跑不起来 → 随包的；两个都跑不起来 → 数据目录的；只有一个 → 它
- [ ] `cargo test newest_kernel` 预期编译失败
- [ ] `fn pick_newest(f: Flavor, found: &[PathBuf]) -> Option<PathBuf>`，`find_binary` 里环境变量之后走它；删掉两条过时的 `ponytail:` 注释
- [ ] 通过；提交 `feat: prefer the newer of the downloaded and bundled kernels`

### 任务 2：地理数据播种

文件：`src/kernel.rs`、`src/tray.rs`

- [ ] 失败测试 `geodata_is_seeded_but_never_downgraded`：缺 → 复制；目标更旧 → 换掉；目标更新 → 保留；源目录不存在 → 什么都不做；不留临时文件
- [ ] `pub fn seed_geodata(from: &Path, home: &Path) -> io::Result<()>`（临时文件 + `rename`）与 `pub fn bundled_geo_dir() -> Option<PathBuf>`（`<exe 目录>/../Resources/geo`）；`tray::run` 拿到单实例锁之后、`Engine::new` 之前调用，失败只 `eprintln!`
- [ ] 通过；提交 `feat: seed mihomo's geo data from the app bundle`

### 任务 3：临时路径下拒开机启动

文件：`src/platform.rs`

- [ ] 失败测试 `translocated_paths`（表：`/private/var/folders/x/AppTranslocation/UUID/d/CantaBox.app/Contents/MacOS/cantabox-gui` 是；`/Applications/CantaBox.app/…`、`/Volumes/AppleDisk/…/target/release/cantabox-gui`、空串不是）
- [ ] `fn translocated(exe: &str) -> bool`；`set_autostart(true)` 时命中就返回 `tr!("请先把 CantaBox 拖到“应用程序”再打开开机启动", "Move CantaBox to Applications before turning on start at login")`
- [ ] 通过；提交 `fix: refuse start at login from a translocated app`

### 任务 4：再次打开应用时开窗

文件：`src/macos.rs`、`src/tray.rs`、`Cargo.toml`

- [ ] 加 `objc2-foundation = { version = "0.3", default-features = false, features = ["std", "NSAppleEventManager", "NSAppleEventDescriptor", "NSString"] }`（已在依赖树里）
- [ ] `pub fn on_reopen(f: impl Fn() + 'static)`：`define_class!` 一个带 `handle:reply:` 的对象，登记到 `NSAppleEventManager`（类 `aevt`、事件 `rapp`），对象与回调存 `thread_local`；非 macOS 空实现
- [ ] `tray::run` 在事件循环起来后（现有的 `Timer::single_shot`）登记，回调 `invoke_open_window`
- [ ] 系统胶水，没有单测；任务 7 用 `open` 实测。提交 `feat: open the window when the running app is opened again`

### 任务 5：图标

文件：`packaging/icon.swift`、`assets/app-icon.png`、`assets/icon.png`

- [ ] Swift + CoreGraphics 画 1024×1024（按 macOS 图标网格留边，圆角方形、蓝色底、白色图形），另出 64×64 给托盘
- [ ] 运行脚本，打开两张图看效果
- [ ] 提交 `feat: add an app icon`

### 任务 6：打包脚本

文件：`scripts/package-macos.sh`、`packaging/{kernels.lock,Info.plist,THIRD-PARTY.md}`、`LICENSE`、`.gitignore`

- [ ] `kernels.lock`：`名字 版本 架构 sha256` 四行（mihomo 1.19.35、sing-box 1.14.11，arm64 与 amd64-compatible / amd64），摘要取 GitHub 应答里的 `digest`
- [ ] 脚本：下载到 `target/packaging-cache/` 并校验 → `cargo build --release --target …`（`MACOSX_DEPLOYMENT_TARGET=12.0`）→ 组装 `.app` → `iconutil` 出 icns → `codesign -s -`（先内核后整包）→ `hdiutil create` 出带“应用程序”链接的 dmg
- [ ] 跑 `scripts/package-macos.sh arm64` 与 `x64`（x64 先 `rustup target add x86_64-apple-darwin`），预期各出一个 dmg，`codesign --verify --deep --strict` 通过
- [ ] 负例：改错 `kernels.lock` 里一个摘要，脚本应报错退出
- [ ] 提交 `feat: package the macOS app and dmg`

### 任务 7：实装验收与文档

- [ ] 从 dmg 装到临时目录，隔离 `HOME` 起：地理数据已播种；离线规则订阅能起内核；`open` 再次打开能开窗；窗口显示正常、托盘不占 Dock
- [ ] x64 产物在 Rosetta 下起一下
- [ ] 写 `docs/superpowers/phase6/report-6a.md`，更新主设计 §10、§12 与 `CLAUDE.md`
- [ ] 提交 `docs: phase 6a report`
