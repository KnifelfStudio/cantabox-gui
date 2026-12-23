# 第五阶段 5c 实现计划：内核更新、备份恢复

**目标**：设置页里手动更新两个内核（下载、校验、替换、起不来换回），手动导出与整个覆盖式恢复备份。

**做法**：`update.rs`、`backup.rs` 只管文件和网络，不碰内核进程；停起内核、换回、重装服务都在 `engine.rs`，复用 `restore_good`。窗口经 IPC 让托盘做。

**依据**：`docs/superpowers/specs/2026-12-23-phase5c-update-backup-design.md`。

**涉及文件**

- 新增：`src/update.rs`、`src/backup.rs`、`docs/superpowers/phase5/report-5c.md`
- 改：`Cargo.toml`、`src/{main,kernel,engine,store,ipc,tray}.rs`、`src/ui/{mod,settings}.rs`、`ui/{bridge,settings}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、主设计文档、`CLAUDE.md`

**约定**

- 分支 `phase5c`，每个任务提交一次，不推送。中文注释写“为什么”；刻意的简化留 `// ponytail:`。
- 每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；改了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。
- 看界面别点“系统代理”“TUN”开关。开发机上别的代理软件不要停。

---

### 任务 1：发布信息（纯函数）

```rust
// update.rs
pub struct Source { pub api: String, pub web: String }        // Source::github()
pub struct Release { pub version: String, pub url: String, pub sha256: String }
pub fn asset_name(f: Flavor, os: &str, arch: &str, version: &str) -> Option<String>;
pub fn parse_release(json: &str, f: Flavor, os: &str, arch: &str, src: &Source) -> Result<Release, String>;
```

- [ ] 失败测试：`asset_names_per_platform`（设计 §1.2 的表逐格，加一个不支持的架构）、`release_is_validated`（正常；没有这个平台的文件；没有 digest；digest 不是 64 位十六进制；地址不在 `<web>/<仓库>/releases/download/`；版本号含路径字符）
- [ ] `cargo test update::` 预期编译失败 → 实现 → 通过
- [ ] 提交 `feat: pick the kernel release for this platform`

### 任务 2：下载、解包、就位与撤回

```rust
pub fn latest(src: &Source, f: Flavor, proxy: Option<u16>) -> Result<Release, String>;
/// 下到 staging 目录、校验、解包；返回可执行文件与附带库的文件名
pub fn fetch(rel: &Release, f: Flavor, staging: &Path, proxy: Option<u16>) -> Result<Vec<String>, String>;
pub struct Swap { /* bin、staging、各文件是否有旧版 */ }
pub fn swap(staging: &Path, bin: &Path, files: &[String]) -> Result<Swap, String>;
impl Swap { pub fn undo(self); }
```

- [ ] 失败测试（本地假 HTTP 服务，`#[cfg(unix)]`）：`fetch_unpacks_only_known_files`（tar.gz 里多塞一个文件，staging 只留可执行文件和 libcronet、可执行位在）、`fetch_rejects`（摘要不对、压缩包坏、包里没有可执行文件、404）、`swap_and_undo`（有旧文件：`.old` 在、撤回后内容还原；没有旧文件：撤回后不存在）
- [ ] 实现 → 通过；提交 `feat: download, verify and swap kernel files`

### 任务 3：引擎里的检查与更新

- `Engine` 的内核路径改为可换（`Mutex<[Result<PathBuf,String>;2]>`），版本缓存跟着清；`kernel::find_binary` 顺序改为 环境变量 → 数据目录/bin → 程序同目录；`ServiceCfg::system` 的安装闭包在调用时才找内核
- `pub fn check_updates(&self) -> Vec<UpdateCheck>`、`pub fn update_kernel(&self, name: &str) -> Result<(), String>`
- 测试注入：`releases: OnceLock<Releases>`，`Releases { source: Source, pinned: [bool; 2] }`

- [ ] 失败测试（`engine.rs`，假下载源 + 套着真 mihomo 的脚本内核）：`update_installs_and_restarts`、`update_rolls_back_when_new_kernel_fails`（自检不过：什么都没动；起不来：换回旧的且内核在跑）、`update_is_undone_when_service_install_is_cancelled`、`pinned_kernel_is_not_updated`；`kernel.rs`：数据目录优先于程序同目录
- [ ] 实现 → 通过；提交 `feat: update the kernels from the tray process`

### 任务 4：更新的 IPC 与设置页

- `Req::{CheckUpdates, UpdateKernel(String)}`、`Resp::Updates(Vec<UpdateCheck>)`
- `KernelRow` 加 `id`、`action`（按钮文字，空 = 没有）、`note`、`busy`

- [ ] 失败测试：`ipc.rs` 的 `requests_report_what_changed` 加两项；`model.rs`：`update_row_text`（有新版、已是最新、查失败、没装）
- [ ] 实现界面与接线 → `every_tr_string_has_english` 通过；提交 `feat: kernel update buttons on the settings page`

### 任务 5：备份格式

```rust
// backup.rs
pub fn export(store: &Store) -> Result<Vec<u8>, String>;
pub fn parse(bytes: &[u8]) -> Result<Backup, String>;       // 全部校验在这里
pub fn write(store: &Store, b: &Backup) -> Result<(), String>;  // 保留本机 tun、system_proxy
```

- [ ] 失败测试：`backup_roundtrip`（往返一致、多出来的订阅被删、脚本有无、本机开关不变）、`parse_rejects`（表：坏 JSON、版本号、id 含 `../`、id 重复、类型、端口、模式、测速地址、热键、超大）
- [ ] 实现 → 通过；提交 `feat: backup file format`

### 任务 6：恢复流程、IPC 与设置页

- `Engine::backup(path)`、`Engine::restore(path)`（先存 `before-restore.json`，再覆盖、应用、重指系统代理）
- `Req::{Backup(PathBuf), Restore(PathBuf)}`；`Restore` 之后托盘重注册热键、刷新菜单
- `store::write_private` 的临时文件名改为在原名后追加 `.tmp`（导出到用户目录时 `with_extension` 会覆盖别人的 `.tmp`）

- [ ] 失败测试（`engine.rs`，真内核）：`restore_replaces_and_applies`、`restore_of_bad_file_changes_nothing`
- [ ] 实现 → 通过；提交 `feat: back up and restore from the settings page`

### 任务 7：实跑与文档

- [ ] 隔离 HOME（不设内核环境变量，1.14.10 拷进 `bin/`）真实检查并更新到 1.14.11；导出再恢复一次
- [ ] 写 `phase5/report-5c.md`，更新主设计 §12、`CLAUDE.md` 进度与模块表
- [ ] 提交 `docs: phase 5c report`
