# 审计修复计划：端口被占、退出清理、订阅越界与其余审计项

**目标**：修掉最终审计列出的全部问题，以及 Windows 上“下发订阅后 sing-box 报 7890 被占、mihomo 却启动成功”。

**做法**：先在“起内核”这一个入口查端口，两种内核用同一条规则、同一句报错；再补异常退出时的清理；最后逐条收紧配置生成。每个任务一次提交，做完都能编译、测试全过。

**涉及文件**

- 改：`src/{kernel,engine,config,harden,service,store,sysproxy,platform,windows,macos,tray,relay,subscription,mask}.rs`、`Cargo.toml`、`scripts/package-macos.sh`、`.gitignore`、`CLAUDE.md`、`docs/superpowers/specs/2026-12-21-cantabox-gui-design.md`、`docs/superpowers/phase2/report.md`
- 新增：`docs/superpowers/phase6/report-audit-fixes.md`

**约定**：分支 `fix/audit`。每个代码任务收尾跑：

```sh
cargo fmt && cargo clippy --all-targets && cargo test && CROSS_CMD=clippy scripts/check-cross.sh
```

新加的给用户看的文字用 `tr!`/`trf!` 写中英两份。

---

## Windows 上的 7890 问题：结论

**现象不矛盾：两次启动时端口都被占着，只有 sing-box 说了实话。**

- mihomo 绑不上混合端口只记一行日志，进程照常运行，控制接口照常应答；我们只等控制接口（`src/kernel.rs` 的 `spawn_with`），所以判成“启动成功”。
- sing-box 绑不上端口会直接退出，于是报错；引擎随后换回 mihomo，看起来就是“mihomo 能用、sing-box 不能用”。
- 主设计 §4 本来就写着“端口被占也算失败，换回上一份”，mihomo 这条路没做到。

在 macOS 上用真实引擎和两个真实内核复现（隔离目录、随机端口）：

| 情形 | mihomo 订阅 | sing-box 订阅 |
|---|---|---|
| 别的程序占着端口 | “成功”，`running=true`、无错误 | `bind: address already in use` |
| CantaBox 自己留下的孤儿 mihomo 占着端口（`run.json` 没记下它） | “成功” | 同上 |
| 同一托盘里来回切 15 轮，端口上挂着连接 | 正常 | 正常 |
| 托盘异常退出后接管旧 mihomo，再切 sing-box，15 轮 | 正常 | 正常 |

**还不知道的**：你那台 Windows 上占着 7890 的是谁。没有那台机器的日志，也没在 Windows 上复现。任务 1 对两种来源都有效（都会明确报错），任务 3 负责不再留下孤儿。

**请在 Windows 上取证**（出现报错时，在 PowerShell 里跑）：

```powershell
Get-NetTCPConnection -LocalPort 7890 -State Listen -ErrorAction SilentlyContinue | ForEach-Object { Get-Process -Id $_.OwningProcess | Select-Object Id, ProcessName, Path, StartTime }
Get-NetUDPEndpoint -LocalPort 7890 -ErrorAction SilentlyContinue | ForEach-Object { Get-Process -Id $_.OwningProcess | Select-Object Id, ProcessName, Path }
Select-String 7890 "$env:APPDATA\cantabox-gui\mihomo\mihomo.log"
netsh interface ipv4 show excludedportrange protocol=tcp
```

| 看到什么 | 说明 |
|---|---|
| 进程路径不在 `CantaBox GUI` 或 `cantabox-gui` 下（Clash 类软件缺省就用 7890） | 外部程序占用，任务 1 即可 |
| 是 CantaBox 的 `mihomo.exe`，启动时间早于这次托盘 | 自己的孤儿，任务 3 对症 |
| 日志里是 `Mixed(http+socks) proxy listening at` | mihomo 真的拿到了端口，说明占用是一时的；任务 1 会等 1 秒，若仍出现，停下来重新排查 |
| 7890 落在 excludedportrange 里 | 被系统保留（Hyper-V、WSL），只能换端口 |

临时办法：退出占用的程序，或在设置页把混合端口换成别的，比如 17890。

---

### 任务 1：起内核前查端口（审计 2 + Windows 问题）

文件：修改 `src/kernel.rs`（`impl Kernel` 的 `spawn`、`spawn_service`）、`src/config.rs`、`src/engine.rs:661`、`src/engine.rs:1572`；测试同文件。

放在 `spawn` / `spawn_service` 里：用户态、TUN 服务、回退、兼容模式的中转都经过这两个函数。

- [ ] 写失败测试（`src/engine.rs`，`GOOD`、`SB`、`serve`、`t2` 都是测试模块里现成的）：

```rust
/// 混合端口被别的程序占着：mihomo 只记一行日志照常跑，不能当成启动成功（主设计 §4）
#[test]
fn busy_mixed_port_is_an_error_for_both_kernels() {
    let Some(t) = t2() else { return };
    let mut s = t.store.load_settings();
    s.system_proxy = true;
    t.store.save_settings(&s).unwrap();
    let (mu, _a) = serve(GOOD);
    let (su, _b) = serve(SB);
    let tcp = TcpListener::bind(("127.0.0.1", s.mixed_port)).unwrap();
    for (url, kind) in [(&mu, "mihomo"), (&su, "singbox")] {
        let e = t.eng.add_sub(kind, url, kind, None).unwrap_err();
        assert!(e.contains("占用") && e.contains("TCP"), "{kind}: {e}");
        assert!(!t.eng.status().running, "{kind}");
    }
    assert!(!t.calls.lock().unwrap().iter().any(|c| c.1), "没有内核就不能开系统代理");
    drop(tcp);
    let id = |kind: &str| t.store.list_subs().into_iter().find(|m| m.kind == kind).unwrap().id;

    // mihomo 的混合端口连 UDP 一起要，sing-box 不要
    let udp = std::net::UdpSocket::bind(("127.0.0.1", s.mixed_port)).unwrap();
    assert!(t.eng.activate(&id("mihomo")).unwrap_err().contains("UDP"));
    t.eng.activate(&id("singbox")).unwrap();
    drop(udp);
    t.eng.activate(&id("mihomo")).unwrap();
    assert!(crate::kernel::wait_port(s.mixed_port));
}
```

- [ ] 在 `set_mixed_port` 现有的占用测试（`src/engine.rs:2720` 附近）加一段：只占 UDP 的端口也要拒绝
- [ ] 跑 `cargo test engine::tests::busy_mixed_port`，预期失败：mihomo 那次 `unwrap_err` 拿到 `Ok`
- [ ] 实现 `src/config.rs`：

```rust
/// 内核配置里的本机入口端口：mihomo 的 `mixed-port`，sing-box 第一个带端口的入站
pub(crate) fn entry_port(f: Flavor, config: &str) -> Option<u16> {
    let port = match f {
        Flavor::Mihomo => serde_yaml_ng::from_str::<Value>(config).ok()?.get("mixed-port")?.as_u64()?,
        Flavor::SingBox => serde_json::from_str::<J>(config).ok()?.get("inbounds")?.as_array()?
            .iter().find_map(|i| i.get("listen_port")?.as_u64())?,
    };
    u16::try_from(port).ok()
}
```

- [ ] 实现 `src/kernel.rs`，并在 `spawn`、`spawn_service` 开头调 `wait_entry_free(f, config)?`：

```rust
/// 端口哪一样绑不上：`Some("TCP")`、`Some("UDP")`，都空着给 None。
/// mihomo 的混合端口两样都要，缺一样就整个不监听；sing-box 只要 TCP
pub(crate) fn port_taken(port: u16, udp: bool) -> Option<&'static str> {
    if std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
        return Some("TCP");
    }
    (udp && std::net::UdpSocket::bind(("127.0.0.1", port)).is_err()).then_some("UDP")
}

pub(crate) fn busy_error(port: u16, proto: &str) -> String {
    trf!(
        "端口 {port}（{proto}）用不了：被别的程序占用，或被系统保留。退出占用它的程序，或到设置页换一个混合端口",
        "Port {port} ({proto}) is unavailable: another program uses it, or the system reserves it. Quit that program, or pick another mixed port in Settings"
    )
}

/// 被占时 mihomo 只记一行日志、照常运行，看起来像启动成功，所以起之前先查。
/// 刚停掉的内核可能晚一点才放开端口，等它 1 秒
fn wait_entry_free(f: Flavor, config: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(config)
        .map_err(|e| trf!("读取配置失败：{e}", "Cannot read the config: {e}"))?;
    let Some(port) = crate::config::entry_port(f, &text) else { return Ok(()) };
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Some(proto) = port_taken(port, f == Flavor::Mihomo) {
        if Instant::now() >= deadline {
            return Err(busy_error(port, proto));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}
```

- [ ] `set_mixed_port` 和 `restore` 里的 `TcpListener::bind` 换成 `kernel::port_taken(port, true)`，前者报 `busy_error`；测试辅助 `wait_bindable` 也改用 `port_taken`
- [ ] 跑收尾命令，预期全过（原型上现有 345 个测试没有一个受影响）
- [ ] 提交 `fix: refuse to start a core when its local port is taken`

### 任务 2：订阅已存下但没启动时说清楚

文件：修改 `src/engine.rs` 的 `add_sub`。任务 1 之后更容易遇到：第一次添加订阅、端口被占，返回错误，但订阅已经存下，用户会再加一遍。

- [ ] 在任务 1 的测试循环里加断言：`assert!(e.contains("已保存"), "{e}")`；跑该测试，预期失败
- [ ] 实现：

```rust
if self.store.load_settings().active.is_none() {
    self.activate(&m.id).map_err(|e| {
        trf!("订阅已保存，但没能启动：{e}", "Subscription saved, but it could not start: {e}")
    })?;
}
```

- [ ] 跑收尾命令；提交 `fix: say the subscription was saved when only starting it failed`

### 任务 3：内核一起进程就记下，不再留孤儿

文件：修改 `src/kernel.rs`（`spawn_with`）、`src/store.rs`（`RunInfo`）、`src/engine.rs`（`Inner`、`start_kernel`、`persist_run`、`start`、1074 行起中转处）。

现状：等控制接口应答（mihomo 最长 15 秒，sing-box 30 秒）之后才写 `run.json`。这期间托盘没了，内核就永远占着混合端口，没人认领（代码里已有 `ponytail:` 记着）。Windows 上子进程不随父进程退出，同样会留下。

- [ ] 写失败测试 `kernel_left_mid_start_is_stopped_next_time`：真 mihomo 起在 `T` 的混合端口上；`save_run(RunInfo { pid: 0, starting: Some(k.proc_ref()), ..空 })`；新引擎 `start()` 后断言旧 pid 已死、新内核在跑且混合端口通
- [ ] 写失败测试 `starting_kernel_is_recorded_before_it_answers`（`cfg(unix)`）：假内核脚本（带 `-t` 参数时退出 0，否则 `sleep 60`）；另起线程 `apply()`；2 秒内 `load_run()` 里出现 `starting`，且 pid 活着；最后 `kill9` 收尾，断言失败后 `starting` 已清掉
- [ ] 跑 `cargo test engine::tests::kernel_left engine::tests::starting_kernel`（分两次），预期编译失败：没有 `starting` 字段
- [ ] `RunInfo` 加 `#[serde(default)] pub starting: Option<ProcRef>`，`Inner` 加同名字段；`persist_run` 第二个分支的条件加 `|| g.starting.is_some()`，两个写盘的分支都带上它
- [ ] `spawn_with` 多一个参数 `started: impl FnOnce(ProcRef)`，在建好 `k`、开始等控制接口之前调用；`spawn` 与 `spawn_service` 传 `|_| {}`，新增 `spawn_noting(…, started)`，与 `spawn` 只差这个参数
- [ ] `start_kernel` 增加 `g: &mut Inner`：

```rust
// 进程起来就先记下：等它应答要好几秒，这期间托盘没了，下次启动才找得到它
let r = Kernel::spawn_noting(f, bin, home, cfg, p, log, |r| {
    g.starting = Some(r);
    self.persist_run(g);
});
g.starting = None;
if r.is_err() {
    self.persist_run(g); // 成功的由 after_start 落盘
}
r
```

- [ ] 中转那处（1074 行）同样改用 `spawn_noting`，闭包里写 `g.relay_spare`，删掉后面重复的两行
- [ ] `start()` 里：`info.starting` 有值就每 200 毫秒试一次 `Kernel::adopt`，最多 3 秒，接上就 `stop()`
- [ ] 删掉 `apply_singbox` 里对应的 `ponytail:` 注释
- [ ] 跑收尾命令；提交 `fix: record a core as soon as its process starts so none is orphaned`

### 任务 4：注销、关机时关掉系统代理（审计 1，macOS 与 Linux）

文件：修改 `src/engine.rs` 的 `shutdown`、`src/platform.rs`、`src/tray.rs:200` 附近。

原型已验证：macOS 的正常退出请求（注销、关机走的就是它）和 SIGTERM 都会触发，0.5 秒内代理关掉、内核停掉、`run.json` 清掉。

- [ ] 写失败测试 `failed_proxy_off_is_kept_for_next_start`（`src/engine.rs`，用现有的可失败代理闭包写法）：关代理返回 `Err` 时，`shutdown()` 后 `load_run()` 仍是 `proxy_applied: true`；新引擎 `start()` 会再关一次
- [ ] 写失败测试 `exit_hook_runs_on_sigterm`（`src/platform.rs`，`cfg(unix)`）：测试程序用 `current_exe()` 拉起自己的 `#[ignore]` 测试 `exit_hook_child`（环境变量给文件路径；它调 `on_exit` 写文件、打印就绪、然后睡），父测试发 SIGTERM，断言 5 秒内退出且文件写了一次
- [ ] 跑这两个测试，预期失败：前者 `run.json` 已被清掉，后者没有 `on_exit`
- [ ] `shutdown` 改成先关代理再停内核，末尾用 `persist_run` 代替 `clear_run`（没东西可记时它自己会清）：

```rust
let mut g = self.g();
// 先关代理：注销、关机时系统只给几秒，停内核可能要等
if g.proxy_applied {
    let _ = self.set_proxy(&mut g, false);
}
Self::stop_kernels(&mut g);
g.params = None;
self.persist_run(&g); // 代理没关成就留着记录，下次启动再关
```

- [ ] `src/platform.rs`：

```rust
/// 托盘进程结束前调用 `f`：从菜单退出、注销、关机、被 SIGTERM 都算。`f` 要能重复调用。
/// 要在起别的线程之前调（信号屏蔽字由子线程继承；标准库起子进程时会清掉它，内核不受影响）
#[cfg(unix)]
pub fn on_exit(f: impl Fn() + Send + Sync + 'static) {
    static F: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();
    extern "C" fn run() {
        if let Some(f) = F.get() {
            f();
        }
    }
    if F.set(Box::new(f)).is_err() {
        return;
    }
    // SAFETY: `run` 是普通函数；信号集先清零再初始化。
    // macOS 注销时 AppKit 直接调 `exit()`，`run_event_loop` 不会返回，只有 atexit 接得住
    unsafe {
        libc::atexit(run);
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        std::thread::spawn(move || {
            let mut got = 0;
            libc::sigwait(&set, &mut got);
            std::process::exit(0);
        });
    }
}
```

- [ ] `src/tray.rs`：`Engine::new` 之后立刻 `let e = engine.clone(); crate::platform::on_exit(move || e.shutdown());`
- [ ] 跑收尾命令
- [ ] 真进程验证：`PATH` 最前面放一个只记参数的假 `networksetup`，隔离 `HOME`、设置里 `system_proxy: true`，起托盘；分别用 `NSRunningApplication.terminate()` 与 `kill -TERM` 结束，断言记录里有 `… off`、内核已停。先确认 TUN 服务里没有内核在跑
- [ ] `docs/superpowers/phase2/report.md:37` 那条欠账改成已修，并注明“不会断网”在关机后不成立
- [ ] 提交 `fix: turn the system proxy off on logout, shutdown and SIGTERM`

### 任务 5：Windows 注销、关机时关掉系统代理（审计 1）

文件：修改 `Cargo.toml`（`windows-sys` 加 `Win32_System_LibraryLoader`、`Win32_UI_WindowsAndMessaging`、`Win32_Graphics_Gdi`）、`src/windows.rs`、`src/platform.rs`、`src/sysproxy.rs:79`。

- [ ] 写失败测试 `session_end_runs_the_hook`（`src/windows.rs`，`cfg(all(test, windows))`）：`on_session_end` 置一个标志；`FindWindowW("CantaBoxSessionEnd")` 最多等 5 秒；`SendMessageW(hwnd, WM_ENDSESSION, 0, 0)` 后标志仍为假，`(…, 1, 0)` 后为真
- [ ] 写失败测试 `registry_values_roundtrip`（同上）：往 `HKCU\Software\CantaBoxTest` 写字符串与 DWORD 再读回，最后删掉整个键
- [ ] 实现 `on_session_end(f)`：单独线程里 `RegisterClassW` + `CreateWindowExW`（普通顶层窗口、不显示；只收消息的窗口收不到这条广播）+ `GetMessageW` 循环；窗口过程对 `WM_QUERYENDSESSION` 返回 1，对 `WM_ENDSESSION` 且 `wParam != 0` 调 `f` 后返回 0，其余交 `DefWindowProcW`。代码已通过 `scripts/check-cross.sh windows`
- [ ] `src/platform.rs` 的 Windows 版 `on_exit` 直接转给 `on_session_end`（从菜单退出已由 `on_quit` 调 `shutdown`）
- [ ] `src/windows.rs` 从 `set_autostart` 里提出 `reg_set(key, name, RegValue::{Sz(&str), Dword(u32)})`；`sysproxy::set` 的 Windows 分支改用它。理由：会话结束时系统可能不让再起 `reg.exe`（推断，没实测）
- [ ] 跑收尾命令（本机只能编译检查；测试要在 Windows CI 上跑）
- [ ] 提交 `fix(windows): turn the system proxy off when the session ends`

### 任务 6：系统代理逐个设完再报错（审计 4，macOS）

文件：修改 `src/sysproxy.rs:18-76`。

与审计建议的一处不同：开启时**不回滚**，有一个网络服务设成就算开了，失败的写进 stderr。否则一个设不了代理的服务（例如某些 VPN）会让用户永远开不了系统代理。

- [ ] 写失败测试 `every_service_is_tried`（表驱动，用闭包当假 `networksetup`，服务为 `Wi-Fi`、`USB LAN`、`Bridge`）：

| 失败的服务 | 开 | 关 |
|---|---|---|
| 无 | Ok | Ok |
| `USB LAN` | Ok，`Bridge` 仍被设置 | Err 含 `USB LAN`，`Bridge` 仍被关 |
| 全部 | Err 含原因 | Err |
| 列服务就失败 | Err | Err |

- [ ] 写失败测试 `error_text_comes_from_stdout_when_stderr_is_empty`（`cfg(unix)`）：`run("sh", &["-c", "echo why; exit 4"])` 的错误含 `why`（实测 `networksetup` 把错误写在标准输出、退出码非 0）
- [ ] 跑 `cargo test sysproxy::`，预期失败
- [ ] `run` 改为返回 `Result<String, String>`（标准输出），失败时取 stderr，空则取 stdout；抽出 `set_with(run: &dyn Fn(&[&str]) -> Result<String, String>, port, on)`，macOS 的 `set` 传真的命令
- [ ] 跑收尾命令；提交 `fix(macos): try every network service and report why the system proxy failed`

### 任务 7：订阅不能指定 provider 存哪（审计 3，安全）

文件：修改 `src/config.rs`（`apply_settings`）、`src/harden.rs:83`、`src/service.rs:26`。

实测：`path` 指向 `./good.yaml` 会盖掉回退配置；指向 `./candidate.yaml` 能在自检与重载之间换掉配置，服务第 2 次重载就生效了本该删掉的 `0.0.0.0` 监听。去掉 `path` 后，mihomo 自己存到 `proxies/<哈希>`、`rules/<哈希>`（两种都实测过）。

- [ ] 写失败测试 `http_providers_lose_their_path`（`src/config.rs`，表驱动）：`path`、`Path`、`PATH` 都去掉；`type: file` 保留；`proxy-providers` 与 `rule-providers` 都覆盖；形状不对（`null`、字符串、列表）不崩溃
- [ ] 写失败测试 `provider_cannot_overwrite_good_config`（`src/engine.rs`，真内核）：订阅带 `path: ./good.yaml, interval: 1`，本地假源每次给不同内容；3 秒后 `good.yaml` 里没有假源的标记
- [ ] `src/harden.rs`：加一条直接交给 `harden` 的同样配置，断言输出里没有 `path`；现有“越界 `path` 整份拒绝”的用例都是 `type: file` 或没写 `type`，不用改，仍要通过
- [ ] 跑这三个测试，预期失败
- [ ] 实现，并在 `apply_settings` 与 `harden` 的 `path` 检查之前各调一次：

```rust
/// `type: http` 的 provider 不许自己定存哪：内核会把下载内容写到那里，指向我们的 `candidate.yaml`、
/// `good.yaml` 就能换掉已清洗、已自检的配置。去掉后内核自己按网址哈希存。
/// 键名不区分大小写，同 `harden` 里的 `path` 检查
pub(crate) fn drop_provider_paths(m: &mut Mapping) {
    for k in ["proxy-providers", "rule-providers"] {
        let Some(all) = m.get_mut(k).and_then(Value::as_mapping_mut) else { continue };
        for p in all.values_mut().filter_map(Value::as_mapping_mut) {
            let is = |k: &Value, want: &str| k.as_str().is_some_and(|s| s.eq_ignore_ascii_case(want));
            if p.iter().any(|(k, v)| is(k, "type") && v.as_str() == Some("http")) {
                p.retain(|k, _| !is(k, "path"));
            }
        }
    }
}
```

- [ ] `service::PROTO` 改为 4，注释加一行 `4：provider 不许自己定存储路径，起内核前查端口`。**影响：装过 TUN 服务的用户下次开 TUN 要重装服务，会弹一次管理员授权**
- [ ] 跑收尾命令；提交 `fix(security): do not let a subscription choose where providers are stored`

### 任务 8：收紧生成的配置（审计 5、6、8、9）

文件：修改 `src/config.rs:166`、`:343`、`:357` 附近、`:425-442`；测试同文件。

- [ ] 改写和新增失败测试：
  - `dns_listen_is_always_dropped`：TUN 开、关两种设置下 `dns.listen` 都没有，`dns` 其余键不变
  - `keeps_user_log_level_and_no_tun_key_added` 改名 `log_level_is_always_warning`：订阅写 `debug` 也输出 `warning`；sing-box 的 `log.level` 一律 `warn`
  - `singbox_tun_adds_tun_inbound_and_route_flags`：补的规则是 `{"port": 53, "action": "hijack-dns"}`
  - `tun_with_relay_prepends_process_rule`：期望值用 `Flavor::SingBox.exe()` 拼
- [ ] 跑 `cargo test config::`，预期这四个失败
- [ ] 实现：
  - `apply_settings` 里删 `dns.listen`（`harden` 那处保留，服务不信调用方）
  - `log-level` 改成无条件 `set("log-level", "warning")`；sing-box 的 `level` 写死 `warn`。实测两个内核的 `/logs` 都不受文件级别影响，日志页照样收到 info 和 debug
  - 劫持规则换成按端口匹配。实测 `protocol: dns` 放在 `sniff` 之前永远不命中，按端口能命中；删掉那条 `ponytail:`
  - 进程名用 `Flavor::SingBox.exe()`；删掉那条 `ponytail:`
- [ ] 跑收尾命令；提交 `fix: drop dns.listen, cap core log level, hijack DNS by port, match sing-box.exe`

### 任务 9：设置文件损坏不清空（审计 7）

文件：修改 `src/store.rs:215`、`:239-251`、`src/engine.rs` 的 `start`。

- [ ] 写失败测试 `broken_settings_are_kept_aside`（`src/store.rs`）：写入半个 `settings.json`；`load_settings` 给缺省值；`save_settings` 之后 `settings.bad.json` 的内容等于那半个文件；文件不存在、内容正常时都不产生 `settings.bad.json`
- [ ] 写失败测试 `broken_settings_show_an_error`（`src/engine.rs`）：同样的损坏文件，`start()` 后 `status().error` 含 `settings.bad.json`
- [ ] 跑这两个测试，预期失败
- [ ] 实现：

```rust
/// 文件不存在是正常的（None）；读不了或解析不了要让调用方知道
fn read_settings(&self) -> io::Result<Option<Settings>> {
    match std::fs::read(self.dir.join("settings.json")) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
pub fn load_settings(&self) -> Settings {
    self.read_settings().ok().flatten().unwrap_or_default()
}
pub fn settings_broken(&self) -> bool {
    self.read_settings().is_err()
}
```

  `save_settings` 开头：`settings_broken()` 时先把原文件改名为 `settings.bad.json`。`write_private` 改名前 `sync_all()`。`Engine::start` 开头：损坏时记下错误“设置文件损坏，已按缺省设置启动；改动设置时原文件会另存为 settings.bad.json”（中英两份）
- [ ] 跑收尾命令；提交 `fix: never overwrite a settings file we could not read`

### 任务 10：测试失败不留孤儿内核（审计 10）

文件：修改 `src/kernel.rs:1258` 的 `real()`（只在测试模块里）。

- [ ] 加守卫，`real()` 返回它，两处调用（1329、1414 行）不用改：

```rust
/// 断言失败也停掉内核：留下的会一直占着端口，Windows CI 上还会卡住输出管道
struct Guarded(Kernel);
impl Drop for Guarded { fn drop(&mut self) { self.0.stop(); } }
impl std::ops::Deref for Guarded { type Target = Kernel; fn deref(&self) -> &Kernel { &self.0 } }
impl std::ops::DerefMut for Guarded { fn deref_mut(&mut self) -> &mut Kernel { &mut self.0 } }
```

- [ ] 验证：在 `group_delay_and_traffic_against_real_kernels` 里临时加 `panic!()`，跑完确认没有带 `c.conf` 的内核进程留下，再去掉
- [ ] 提交 `test: stop real cores even when an assertion fails`

### 任务 11：清理

后两项审计报告里没写，是审计时顺带看到的，各一行。

- [ ] 删 `src/relay.rs:33` 的 `Relay.count` 与它的测试断言
- [ ] `src/platform.rs`：Unix 的 `current_owner` 改用 `libc::getuid()`，`run_service` 用 `libc::geteuid()`；`src/kernel.rs` 的 `terminate` 在 Unix 上用 `libc::kill(pid, SIGTERM)`。删掉“不引入 libc”的注释，更新 `Cargo.toml` 里 libc 的说明
- [ ] 改过时文字：`src/subscription.rs:31`（选文件对话框已有）、`src/macos.rs:293`（TUN 不止支持 macOS）
- [ ] `.gitignore` 加 `.idea/`
- [ ] `src/mask.rs` 的 `SECRET_KEYS` 加 `key`（mihomo 的 sudoku 节点用它存口令），现有遮盖测试加一例
- [ ] `scripts/package-macos.sh` 的 `cargo build` 加 `--locked`，与另外两个平台一致
- [ ] 跑收尾命令；提交 `chore: drop dead code and stale notes found by the audit`

### 任务 12：文档与总验证

- [ ] 跑收尾命令，另加 `cargo build --release`；记下测试数
- [ ] 重跑审计时的复现，确认现象都没了：端口被占、provider 覆盖、`dns.listen`、DNS 劫持、截断设置、退出时关代理
- [ ] 主设计：§4 写明起内核前查端口、provider 的 `path` 去掉；§8 写明日志级别与 `dns.listen` 归客户端；§9 写明注销、关机时关系统代理
- [ ] `CLAUDE.md`：进度一句，`kernel`、`platform` 的分工各补一句
- [ ] 写 `docs/superpowers/phase6/report-audit-fixes.md`：每条审计项的结果、没验证的、Windows 取证结论
- [ ] 提交 `docs: report the audit fixes`
- [ ] **需要你同意**：推送 `fix/audit` 到 GitHub（公开仓库），让三平台 CI 跑测试。任务 5 的测试只有这样才能真的运行
- [ ] **需要你在 Windows 上确认**：
  1. 先开一个占 7890 的程序，再起 CantaBox：mihomo 和 sing-box 订阅都显示“端口 7890（TCP）用不了”，不再显示运行中
  2. 退出那个程序，60 秒内自动恢复，或点一下订阅
  3. 开着系统代理直接注销再登录，不开 CantaBox：系统设置里代理是关的
  4. 在任务管理器里结束 CantaBox 再打开：两种订阅来回切都正常

---

## 不做的

- **端口被占时自动换端口**：浏览器插件、终端环境变量常写死 7890，悄悄换掉更难查。
- **报错里写出占用的程序名**：三个平台要三套实现，先用上面的命令查。
- **依赖漏洞扫描**：本机没装 `cargo audit`，装不装由你定。
- **发版**：版本号、标签由你决定。修复要等发新版才会到已安装的用户。
- **已知并接受的欠账**：Windows 管道抢注、没有 kill switch、Linux 只支持 GNOME，等等，仍按各阶段报告。

## 需求对照

| 需求 | 任务 |
|---|---|
| Windows 上 sing-box 报 7890 被占、mihomo 却成功 | 1、2、3 |
| 审计 1 注销、关机不关代理 | 4、5 |
| 审计 2 端口被占仍显示运行中 | 1 |
| 审计 3 订阅覆盖配置文件 | 7 |
| 审计 4 系统代理部分失败、报错为空 | 6 |
| 审计 5 `dns.listen`；6 DNS 劫持；8 日志增长；9 `sing-box.exe` | 8 |
| 审计 7 设置被清空 | 9 |
| 审计 10 测试孤儿 | 10 |
| 可删代码、过时注释、`.idea/` | 11 |
