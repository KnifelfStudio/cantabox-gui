# 第一阶段：验证与骨架 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 做出"托盘 + 窗口"双进程骨架，量出内存是否达标，并用真实内核验证兼容模式的三个未证实点和 Snell v6，产出一份决定是否继续用 Slint 的报告。

**Architecture:** 单 crate、单可执行文件，按参数分两种运行方式：无参数是托盘（常驻、单实例），`ui` 是窗口（由托盘拉起，关窗即退出）。验证部分是独立的脚本与配置模板，放在 `spikes/`，不进入应用代码。

**Tech Stack:** Rust 1.100、Slint 1.19.1（默认特性已含 `system-tray`，托盘是 `.slint` 里的 `SystemTrayIcon` 根组件）、macOS 上用 `objc2-app-kit` 设置 Dock 策略、mihomo 1.19.35（Clash Verge 自带，在 `/Applications/Clash Verge.app/Contents/MacOS/verge-mihomo`）、sing-box 1.14.10（要下载）。

**Spec:** `docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`（§2 内存目标、§3 界面方案、§6 三个待验证点、§7 进程结构、§12 第一阶段）

## Global Constraints

- 许可证 GPL-3.0；单个 crate，按模块划分，不拆 workspace（§7、§10）。
- 内存目标：关窗后（托盘进程，不含内核）≤ 50 MB；开窗后窗口进程 ≤ 150 MB。口径：macOS 活动监视器的"内存"（footprint），Windows 专用工作集，Linux PSS（§2）。
- 达不到目标就在报告里写明并回来讨论框架，不硬做（§2）。
- 托盘进程在 macOS 上不占 Dock，窗口进程正常显示（§12）。
- 窗口通过本地套接字向托盘发命令属于第二阶段；第一阶段托盘与窗口之间只有"托盘拉起窗口进程"。
- 内核密钥、订阅地址、服务器凭据不进仓库：验证用的凭据放 `spikes/relay/local.env`（已忽略）。
- 第一阶段不做服务进程（`service`），参数解析遇到它按未知参数报错。

## Review Focus

- 托盘已在运行时再次启动：第二个进程应立即退出且不留窗口（Task 1 测试）。
- 窗口进程被强杀后再点"打开窗口"：托盘要能再拉起，而不是还当它活着（Task 2 测试）。
- 托盘进程被强杀后遗留的锁文件：下次启动必须能拿到锁（用文件锁而不是"文件存在"，Task 1 测试）。
- 中文输入：拼音输入法的候选框位置与上屏文字、粘贴中文、窗口缩放后不重叠（Task 3 手动清单）。
- naive 节点 `udp: false` 时应用的 UDP 必须失败，不能走直连暴露真实 IP（Task 5，抓物理网卡包）。
- 兼容模式下 mihomo 全局模式也不得把 sing-box 发往服务器的流量抓回 TUN（Task 5）。

---

### Task 1: 骨架与托盘进程

**Files:**
- Create: `Cargo.toml`, `build.rs`, `.gitignore`, `assets/icon.png`
- Create: `src/main.rs`, `src/tray.rs`, `src/macos.rs`, `ui/tray.slint`
- Test: `src/main.rs`（`#[cfg(test)]`）、`src/tray.rs`（`#[cfg(test)]`）

**Interfaces:**
- Produces:
  - `enum Mode { Tray, Ui }`
  - `fn parse_mode(args: &[String]) -> Result<Mode, String>`：`[]` → `Tray`，`["ui"]` → `Ui`，其余（含 `service`）→ `Err`，信息里带出该参数。
  - `tray::run() -> Result<(), Box<dyn Error>>`
  - `tray::acquire_lock(dir: &Path) -> io::Result<Option<File>>`：用 `File::try_lock`（标准库），已被占用返回 `Ok(None)`；锁文件为 `dir/tray.lock`，持有 `File` 期间锁有效。
  - `macos::set_accessory()`：非 macOS 上是空函数。
  - `ui/tray.slint` 导出 `export component TrayApp inherits SystemTrayIcon`，回调 `open-window()`、`quit()`，菜单两项"打开窗口"、"退出"。
- Consumes: 无

- [ ] **Step 1: 写失败的测试**

```rust
// src/main.rs
#[test] fn parse_mode_cases() {
    assert!(matches!(parse_mode(&[]), Ok(Mode::Tray)));
    assert!(matches!(parse_mode(&["ui".into()]), Ok(Mode::Ui)));
    assert!(parse_mode(&["service".into()]).unwrap_err().contains("service"));
}
// src/tray.rs
#[test] fn lock_is_exclusive_and_released_on_drop() {
    let d = tempfile::tempdir().unwrap();
    let a = acquire_lock(d.path()).unwrap();
    assert!(a.is_some());
    assert!(acquire_lock(d.path()).unwrap().is_none());
    drop(a);
    assert!(acquire_lock(d.path()).unwrap().is_some()); // 释放后（含进程被杀）能再拿到
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test` → 编译失败（`parse_mode`、`acquire_lock` 未定义）。

- [ ] **Step 3: 建 crate 并实现**

`Cargo.toml`：`slint = "1.19.1"`（默认特性），`[build-dependencies] slint-build = "1.19.1"`，`[dev-dependencies] tempfile`，`[target.'cfg(target_os = "macos")'.dependencies] objc2-app-kit`、`objc2`（按 `cargo add` 解析出的版本，打开 `NSApplication`、`NSRunningApplication` 特性）。`build.rs` 编译 `ui/tray.slint` 和 `ui/window.slint`。`assets/icon.png`：32×32 纯色占位图，用一行 Python（`zlib` + `struct`）生成。

`tray::run`：锁目录用 `dirs`-free 方案——`std::env::temp_dir().join("cantabox-gui-<uid 或用户名>")`（第二阶段才定正式数据目录）；拿不到锁就 `eprintln!` 并返回 `Ok(())`；`macos::set_accessory()` 必须在创建任何 Slint 组件之前调用；实例化 `TrayApp`，`quit` 回调调 `slint::quit_event_loop()`，用 `slint::run_event_loop_until_quit()` 运行（托盘常驻，不依赖窗口）。`open-window` 回调先留空，Task 2 接上。

`macos::set_accessory()`：`NSApplication::sharedApplication(mtm).setActivationPolicy(NSApplicationActivationPolicy::Accessory)`。若 Slint 的 winit 后端在事件循环启动时又把策略改回 Regular（Step 5 的检查会暴露），改用 winit 的 `EventLoopBuilderExtMacOS::with_activation_policy` 通过 `slint::BackendSelector` 传入，二选一，以检查通过为准。

- [ ] **Step 4: 运行测试**

Run: `cargo test` → 两个测试通过。

- [ ] **Step 5: 手动检查 Dock 与托盘**

Run: `cargo run --release &` 然后 `lsappinfo info -only ApplicationType $(lsappinfo find name=cantabox-gui)`
Expected: 菜单栏出现图标；`ApplicationType` 为 `UIElement`（不是 `Foreground`），Dock 里没有图标。再运行一次 `cargo run --release`，第二个进程立即退出。

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml build.rs .gitignore assets src ui
git commit -m "feat: tray process skeleton with single-instance lock"
```

---

### Task 2: 窗口进程与托盘拉起

**Files:**
- Create: `src/ui.rs`, `ui/window.slint`
- Modify: `src/main.rs`（分发到 `ui::run`）、`src/tray.rs`（`open-window` 回调）
- Test: `src/tray.rs`（`#[cfg(test)]`）

**Interfaces:**
- Consumes: Task 1 的 `Mode`、`tray::run`。
- Produces:
  - `ui::run() -> Result<(), Box<dyn Error>>`：显示 `MainWindow`，关窗后事件循环退出、进程退出。macOS 上保持默认的 Regular 策略。
  - `tray::WindowHandle`：`WindowHandle::new(cmd: Vec<OsString>)`、`fn ensure_open(&mut self) -> io::Result<bool>`、`fn kill(&mut self)`：若上次拉起的子进程还在（`try_wait()` 为 `None`）返回 `Ok(false)` 不重复拉起；否则按 `cmd` 拉起并返回 `Ok(true)`。托盘里用 `[current_exe, "ui"]` 构造。
  - `ui/window.slint` 导出 `MainWindow`：标题 `CantaBox`，含一段中文标签、一个 `TextInput`（IME 检查用）、一个 `Path` 画的折线（120 个点，`Timer` 每秒推一个随机点，Task 3 量内存时代表"有动画的页面"）。

- [ ] **Step 1: 写失败的测试**

```rust
#[test] fn ensure_open_respawns_after_child_dies() {
    let mut h = WindowHandle::new(vec!["/bin/sleep".into(), "30".into()]); // 拉起命令可替换，托盘里是 [current_exe, "ui"]
    assert!(h.ensure_open().unwrap());    // 首次：拉起
    assert!(!h.ensure_open().unwrap());   // 还活着：不重复拉起
    h.kill();                             // 模拟窗口被强杀
    assert!(h.ensure_open().unwrap());    // 已死：重新拉起
    h.kill();
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test ensure_open` → 未定义。

- [ ] **Step 3: 实现**

`WindowHandle` 如上；`open-window` 回调里 `ensure_open()`，失败写 `eprintln!`。`main.rs` 把 `Mode::Ui` 分发到 `ui::run`。

- [ ] **Step 4: 运行测试**

Run: `cargo test` → 全部通过。

- [ ] **Step 5: 手动检查**

Run: 启动托盘，点菜单"打开窗口"→ 出现窗口，此时 Dock 有图标；关窗 → 窗口进程消失、Dock 图标消失、托盘还在；再点一次能再开；开着窗口时再点不会出现第二个窗口；`kill -9` 窗口进程后再点能重开。

- [ ] **Step 6: Commit**

```bash
git add src ui
git commit -m "feat: ui process spawned from tray, exits on close"
```

---

### Task 3: 内存实测与中文/输入法

**Files:**
- Create: `scripts/measure.sh`（macOS 与 Linux）、`scripts/measure.ps1`（Windows）
- Create: `docs/superpowers/phase1/report.md`（本任务建，Task 4 到 6 追加）

**Interfaces:**
- Consumes: Task 1、2 的可执行文件与 `ui/window.slint`。
- Produces: `scripts/measure.sh <pid>` 往标准输出打印一行 `<MB>`，口径按 §2：macOS 取 `footprint -p <pid>` 的 `Footprint`（统一换算成 MB），Linux 取 `/proc/<pid>/smaps_rollup` 的 `Pss`。`measure.ps1 -Pid <pid>` 取 `\Process(<name>)\Working Set - Private`。报告里的表格：`渲染器 × {仅托盘, 开窗 30 秒后, 关窗 30 秒后}`。

- [ ] **Step 1: 写测量脚本并确认能量出数**

对一个已知进程验证：`./scripts/measure.sh $$` 打印一个正整数 MB。Expected: 非空数字，与活动监视器大致一致。

- [ ] **Step 2: 在 macOS 上量出六个数**

对 `SLINT_BACKEND=winit-femtovg` 与 `SLINT_BACKEND=winit-software` 各跑一遍：只启动托盘量托盘进程；点"打开窗口"，等 30 秒量窗口进程；关窗等 30 秒量托盘进程。把结果与机型（M4 / 16 GB / macOS 27.3）写进 `report.md`。

Expected: 报告里能看到"关窗后托盘进程 ≤ 50 MB"、"开窗后窗口进程 ≤ 150 MB"各自是否达标，两种渲染器各一行，并写出采用哪一种（达标的里取内存小的；都不达标写"不达标"并停在这里讨论）。

- [ ] **Step 3: 中文显示与输入法手动清单**

在窗口里检查并在报告里逐项打勾：中文标签无缺字/方块；`TextInput` 里用系统拼音输入法输入"你好"，候选框贴着输入位置，上屏文字正确；粘贴中文正确；输入过程中不丢字；缩放窗口后布局不重叠。Linux 额外注明依赖系统已装 CJK 字体。

- [ ] **Step 4: Windows 与 Linux**

本机只有 macOS。两个脚本写好后，把 `report.md` 里 Windows 与 Linux 的格子标为"待在对应机器上运行 `scripts/measure.*`"，由用户在那两个平台上跑，或在有 GitHub 远程时另加 workflow（需要用户同意推送，不在本计划里自动做）。

- [ ] **Step 5: Commit**

```bash
git add scripts docs/superpowers/phase1
git commit -m "docs: phase 1 memory measurements on macOS"
```

---

### Task 4: 内核与验证环境

**Files:**
- Create: `spikes/relay/README.md`, `spikes/relay/env.example`
- Modify: `.gitignore`（加 `spikes/relay/local.env`、`spikes/relay/bin/`）

**Interfaces:**
- Produces: `spikes/relay/bin/mihomo`（复制自 Clash Verge 的 `verge-mihomo`，`-v` 输出 1.19.35）、`spikes/relay/bin/sing-box`（官方 GitHub Release 的 1.14.10 darwin-arm64，校验发布页给出的摘要）。`local.env` 变量：`NAIVE_HOST`、`NAIVE_PORT`、`NAIVE_USER`、`NAIVE_PASS`、`SNELL_HOST`、`SNELL_PORT`、`SNELL_PSK`、`SNELL_USERKEY`、`PHYS_IFACE`（默认 `en0`）。

- [ ] **Step 1: 取得两个内核并确认版本**

Run: `spikes/relay/bin/mihomo -v` 与 `spikes/relay/bin/sing-box version`
Expected: 分别含 `v1.19.35` 与 `1.14.10`，且 `sing-box version` 的特性里有 naive（`with_naive_outbound` 或等价字样；没有就换带该标签的发布包并在报告里记录）。

- [ ] **Step 2: 向用户要服务器**

需要用户提供一个真实 naive 服务器（`cantabox` 面板能开 naive 入站）和一个 Snell v6 服务器，填进 `local.env`。没有就在报告里把 Task 5 标为"阻塞：缺服务器"，其余任务不受影响。凭据不要贴进对话，直接写进该文件。

- [ ] **Step 3: Commit**

```bash
git add spikes/relay/README.md spikes/relay/env.example .gitignore
git commit -m "chore: relay spike environment"
```

---

### Task 5: 兼容模式三点与 Snell v6

**Files:**
- Create: `spikes/relay/singbox.json.tmpl`, `spikes/relay/mihomo.yaml.tmpl`, `spikes/relay/run.sh`, `spikes/relay/checks.sh`
- Modify: `docs/superpowers/phase1/report.md`

**Interfaces:**
- Consumes: Task 4 的内核与 `local.env`。
- Produces: `./run.sh <case>`，`<case>` 取 `loop-rule`、`loop-global`、`udp-off`、`udp-on`、`dns-system`、`dns-explicit`、`snell6`；每个 case 打印 `PASS <case>` 或 `FAIL <case>: <原因>`，退出码对应。TUN 用 `sudo` 手动启动 mihomo（§12），脚本里只在需要时调用 `sudo` 并在结束时清理。

模板要点（按 §6，不要自行发明字段）：
- `singbox.json.tmpl`：一个本地 `socks` 入站，监听 `127.0.0.1:随机端口`，`users` 里放用户名 `n3` 与随机密码；出站 `naive`（`server`、`server_port`、`username`、`password`、`tls.enabled: true`、`tls.server_name`）；路由 `auth_user: ["n3"]` → 该出站，其余 `reject`；`route.auto_detect_interface: true`；`dns.servers` 显式一个 IP 形式的服务器，`route.default_domain_resolver` 指向它。
- `mihomo.yaml.tmpl`：`tun` 开启，`dns` 用 `fake-ip`；节点是同名 `socks5`（`username: n3`，`udp` 由 case 决定）；`loop-rule` 规则最前面带 `PROCESS-NAME,sing-box,DIRECT`，`loop-global` 用 `mode: global` 且不带该规则。

- [ ] **Step 1: 写 `checks.sh` 里的判定函数并先让它们对"空环境"失败**

函数：`exit_ip`（`curl --max-time 10 https://api.ipify.org`，对比 `NAIVE_HOST` 解析出的出口，应等于服务器 IP 而非本机公网 IP）、`tun_conn_to_server`（读 mihomo `/connections`，不应有目标为服务器地址、来源为 sing-box 的连接）、`udp_leak`（`sudo tcpdump -i $PHYS_IFACE -c1 -w - udp and host 8.8.8.8` 在 5 秒内抓到包就是泄漏）。
Run: `./checks.sh selftest` → 在没起任何内核时 `exit_ip` 报 FAIL（证明判定不是恒真）。

- [ ] **Step 2: 实现 `run.sh` 的各 case**

- `loop-rule`、`loop-global`：起 sing-box → 起 mihomo（TUN，`sudo`）→ `exit_ip` 应是服务器 IP，且 `tun_conn_to_server` 通过；结束后清理。
- `udp-off`：节点 `udp: false`，全局模式下 `dig @8.8.8.8 example.com +udp +time=3 +tries=1` 必须失败，且 `udp_leak` 不得抓到包。**这里抓到包就是真实 IP 泄漏，直接 FAIL 并写进报告。**
- `udp-on`：节点 `udp: true` 且 naive 出站 `udp_over_tcp: true`，同样的 `dig` 应成功，`udp_leak` 抓不到物理网卡上的 8.8.8.8 包。
- `dns-system`、`dns-explicit`：服务器填域名；前者 sing-box 不配显式 DNS，预期（若 §6 第 3 点属实）连不上；后者配置显式 DNS，应连上。两者都要记录，哪怕前者"意外成功"也写进报告（说明该点不必设防，但仍保留显式 DNS）。
- `snell6`：mihomo 直接配 `type: snell`、`version: 6`、`userkey`，不经 sing-box，`mihomo -t` 通过后实际 `exit_ip` 应是 Snell 服务器 IP。

- [ ] **Step 3: 逐个运行并记录**

Run: `./run.sh <case>`（七个）。把每个 case 的结果与原始关键输出写进 `report.md`，并写明结论对 §6 的影响：回环是否需要调整手段；UDP 是否安全；DNS 是否需要显式；Snell v6 是否可留在 mihomo（连不上就把 §6 表中该行改为交给 sing-box）。

- [ ] **Step 4: Commit**

```bash
git add spikes docs/superpowers/phase1
git commit -m "docs: phase 1 relay verification results"
```

---

### Task 6: 收尾报告与决定

**Files:**
- Modify: `docs/superpowers/phase1/report.md`、`docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`

- [ ] **Step 1: 汇总**

`report.md` 顶部写结论一栏：Slint 是否继续（依据 Task 3 数字与 §2 阈值）、渲染器选哪个、哪些 **[验]** 已证实/推翻、哪些因缺服务器或缺平台仍待办。

- [ ] **Step 2: 回写设计文档**

把已证实的 **[验]** 改成事实，被推翻的按结果改 §6 表与三点说明；阈值达标则把 §2 里"初始目标"改成定死的数字。只改被实测影响的句子。

- [ ] **Step 3: 确认第一阶段验收**

对照 §12 第一阶段逐项：托盘加窗口双进程（Task 1、2）、三平台实测内存（macOS 完成，另两平台待跑则注明）、中文显示与输入法（Task 3）、真实服务器验证与 Snell v6（Task 5）、macOS Dock（Task 1、2）。未完成的项如实列出。

- [ ] **Step 4: Commit**

```bash
git add docs
git commit -m "docs: phase 1 conclusions and spec update"
```
