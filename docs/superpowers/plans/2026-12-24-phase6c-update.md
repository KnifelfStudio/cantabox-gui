# 第六阶段 6c 实现计划：应用检查更新，更换 TUN 服务里的旧副本

**目标**：用户点“检查更新”时一并查应用有没有新版本（只提示并给下载页）；应用升级后设置页能把 TUN 服务里的旧程序换掉。

**做法**：服务部分只改状态判断、加一个引擎操作和一个按钮；检查更新复用 `update.rs` 的请求与假下载源，打开浏览器放进 `platform`。

**依据**：`docs/superpowers/specs/2026-12-24-phase6c-update-design.md`。

**涉及文件**

- 改：`src/{service,kernel,engine,ipc,update,platform,windows}.rs`、`src/ui/{mod,model,settings}.rs`、`ui/{bridge,settings}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、两份设计文档、`CLAUDE.md`
- 新增：`docs/superpowers/phase6/report-6c.md`

**约定**：分支 `phase6c`，每个任务一次提交。代码任务收尾跑 `cargo test && cargo clippy --all-targets && cargo fmt && CROSS_CMD=clippy scripts/check-cross.sh`。

**设计里要更正的一处**：§2 写“`start_kernel` 本来就不查状态”，实际 `Kernel::spawn_in_service` 查，版本不同算 `Outdated` 后旧服务会起不了内核。任务 1 改成只要求协议号一致，并改设计文档。

### 任务 1：版本不同算 `Outdated`，协议相同的旧服务照常起内核（`src/service.rs`、`src/kernel.rs`）

- [ ] 失败测试：`state_cases` 加“协议对、版本不同 → `Outdated`”；新测试 `old_version_service_still_starts_kernels`：假服务（`service::testing::fake(socket, version)`，按行应答并记下收到的请求）回旧版本号，`Kernel::spawn_in_service` 成功且假服务收到 `Start`
- [ ] 跑 `cargo test service:: kernel::`，预期两个失败（`Ready`、报“版本过旧”）
- [ ] `service::probe(socket) -> (ServiceState, bool /* 协议号一致 */)`，`state` 取它的第一项；`state_of` 版本不等 → `Outdated`；`spawn_in_service` 放行 `(Outdated, true)`
- [ ] 提交 `feat: report a TUN service from another app version as outdated`

### 任务 2：过期服务里的孤儿内核照样停（`src/engine.rs`）

- [ ] 失败测试 `orphan_kernel_in_outdated_service_is_stopped`：`bare` 引擎指向回旧版本号的假服务，`start()` 后假服务收到 `Stop`
- [ ] `start()` 里的条件改成 `Ready | Outdated`
- [ ] 提交 `fix: stop orphan kernels in an outdated TUN service`

### 任务 3：引擎与 IPC 的“更新服务”（`src/engine.rs`、`src/ipc.rs`）

- [ ] 失败测试（表驱动，假服务回旧版本号，不用真内核）`update_service_installs_only_when_there_is_one`：有服务 → 装一次、返回安装结果；别人的、没装 → 报错且不装
- [ ] 失败测试 `update_service_restarts_the_tun_kernel`（`t_svc`，真内核）：TUN 开着 → 内核换 pid、仍在服务里；关着 → pid 不变、TUN 仍关；安装失败 → pid 不变、TUN 仍开
- [ ] `Engine::update_service`：`toggle_guard` → 拒绝 `NotInstalled`/`OtherUser` → 引擎锁外 `install` → TUN 开着就 `stop_kernels` 后 `apply_locked`
- [ ] `ipc::Req::UpdateService`
- [ ] 提交 `feat: reinstall the TUN service on request and restart its kernel`

### 任务 4：设置页“更新服务”按钮（`ui/`、`src/ui/`）

- [ ] `Bridge.service-outdated`、`service-update-busy`、`update-service()`；服务那一行在过期时给按钮（更新中只换文字、不禁用，免得丢键盘焦点；按钮消失时焦点交给“编辑脚本”）
- [ ] `service_text(Outdated)` 的说明改掉；po 加译文
- [ ] 跑 `cargo test`（`every_tr_string_has_english`、`service_text_cases`）
- [ ] 提交 `feat: offer to update an outdated TUN service in settings`

### 任务 5：查应用的最新发布（`src/update.rs`、`src/kernel.rs`）

- [ ] 失败测试 `app_release_is_compared_by_numbers`（表：更新、相同、更旧、`0.10` 比 `0.9`、坏标签、后缀、`..`、空、坏 JSON）与 `app_check_asks_the_app_repo`（假源：有发布 → `Newer`；404 → `NoRelease`；500 或连不上 → `Err`）
- [ ] `AppCheck { Newer(String), Latest, NoRelease }`、`latest_app(src, current, proxy)`、`app_page(version)`；`kernel::version_key` 改 `pub(crate)`
- [ ] 提交 `feat: check the app's latest GitHub release`

### 任务 6：用默认浏览器打开网址（`src/platform.rs`、`src/windows.rs`）

- [ ] 失败测试 `browser_opens_without_a_shell`：表 `macos`/`windows`/`linux` → 程序与参数；Windows 是 `System32\rundll32.exe url.dll,FileProtocolHandler`
- [ ] `open_url`，和 `edit_file` 共用起进程与收尸；`windows::system32` 改 `pub(crate)`
- [ ] 提交 `feat: open a web page in the default browser`

### 任务 7：检查更新带上应用（`src/engine.rs`、`src/ipc.rs`、`src/ui/`、`ui/`）

- [ ] 失败测试 `app_update_is_checked_from_the_release_source`（引擎指向假源）与 `app_row_cases`（`model`：没查过、有新版本、最新、还没发布、失败）
- [ ] `Engine::check_app_update`；`Resp::Updates(内核, 应用)`
- [ ] `CantaBox x.y.z` 那一行显示结果与“打开下载页”；行标题“内核更新”改“软件更新”；po
- [ ] 跑 `cargo test`，再用 `scripts/dev-ui.sh` 看设置页（点一次“检查更新”）
- [ ] 提交 `feat: tell the user about a new CantaBox version`

### 任务 8：收尾

- [ ] 写 `docs/superpowers/phase6/report-6c.md`；更新 `CLAUDE.md` 进度段、主设计 §12 与 §7、6c 设计 §2
- [ ] 推 `phase6c`，`gh run watch`，三个平台全绿后合并进 `main` 并推送
