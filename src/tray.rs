use crate::engine::{Engine, Status};
use crate::follow::Follow;
use crate::hotkey::Registrar;
use crate::ipc::{After, Link, Req};
use crate::meter;
use crate::service::ServiceState;
use crate::store::Store;
use crate::ui::model::Group;
use crate::ui::traffic;
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use slint::{ModelRc, VecModel};
use std::cell::RefCell;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 单实例：持有返回的 File 期间锁有效；进程被杀后系统自动释放。
pub fn acquire_lock(dir: &Path) -> io::Result<Option<File>> {
    std::fs::create_dir_all(dir)?;
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join("tray.lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// 错误只取首行并截断，菜单放不下长文本。
fn brief(e: &str) -> String {
    e.lines().next().unwrap_or("").chars().take(40).collect()
}

/// 菜单第一行的状态文字。
pub fn status_text(s: &Status, active_name: Option<&str>) -> String {
    if s.running {
        let base = trf!("运行中 · {}", "Running · {}", active_name.unwrap_or(""));
        // 内核在跑但上一次应用失败（如后台重启中转失败），或系统代理设不回去：不能只显示“运行中”
        return match s.error.as_ref().or(s.proxy_error.as_ref()) {
            Some(e) => trf!("{base} · 有错误：{}", "{base} · error: {}", brief(e)),
            None => base,
        };
    }
    match (&s.error, &s.active) {
        (Some(e), _) => trf!("未运行：{}", "Not running: {}", brief(e)),
        (None, None) => tr!(
            "未运行 · 请先在窗口里添加订阅",
            "Not running · add a subscription in the window"
        )
        .into(),
        (None, Some(_)) => tr!("未运行", "Not running").into(),
    }
}

/// “卸载 TUN 服务”菜单项是否可用。坏的/旧的服务也要能卸；
/// 别的用户的服务不提供卸载项，免得本用户的菜单删掉别人的服务。
fn service_installed(s: ServiceState) -> bool {
    !matches!(s, ServiceState::NotInstalled | ServiceState::OtherUser)
}

/// 记录托盘拉起的窗口进程，已在运行就不重复拉起。
pub struct WindowHandle {
    cmd: Vec<OsString>,
    child: Option<Child>,
}

impl WindowHandle {
    pub fn new(cmd: Vec<OsString>) -> Self {
        Self { cmd, child: None }
    }

    /// 拉起了新进程返回 true；原进程还活着就往它的标准输入写一行、返回 false，窗口读到会到前台并刷新。
    /// 走标准输入：窗口没有自己的套接字，而这条管道只有托盘写得进去
    pub fn ensure_open(&mut self) -> io::Result<bool> {
        if let Some(c) = &mut self.child
            && c.try_wait()?.is_none()
        {
            if let Some(pipe) = &mut c.stdin {
                // 写不进去就是它正在关，不算错
                let _ = pipe.write_all(b"show\n");
            }
            return Ok(false);
        }
        let mut cmd = Command::new(&self.cmd[0]);
        cmd.args(&self.cmd[1..]).stdin(Stdio::piped());
        self.child = Some(cmd.spawn()?);
        Ok(true)
    }

    pub fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

type Action = Box<dyn FnOnce(&Engine) -> Result<(), String> + Send>;

thread_local! {
    /// 菜单里现在这份节点，只在 UI 线程上用
    static NODES: RefCell<Vec<Group>> = const { RefCell::new(Vec::new()) };
}

/// 变了才换：换一次模型菜单就重建一次，会打断正打开着的菜单
fn set_groups(t: &crate::TrayApp, groups: Vec<Group>) {
    NODES.with_borrow_mut(|last| {
        if *last == groups {
            return;
        }
        let model: Vec<crate::TrayGroup> = groups
            .iter()
            .map(|g| {
                let nodes: Vec<crate::TrayNode> = g
                    .all
                    .iter()
                    .map(|n| crate::TrayNode {
                        name: n.as_str().into(),
                        current: *n == g.now,
                    })
                    .collect();
                crate::TrayGroup {
                    name: g.name.as_str().into(),
                    nodes: ModelRc::new(VecModel::from(nodes)),
                }
            })
            .collect();
        t.set_groups(ModelRc::new(VecModel::from(model)));
        *last = groups;
    });
}

thread_local! {
    /// 只在 UI 线程上用
    static HOTKEYS: RefCell<Option<Registrar>> = const { RefCell::new(None) };
}

/// 按设置重新注册热键（UI 线程上调）
fn register_hotkeys(engine: &Engine) {
    let cfg = engine.hotkeys();
    HOTKEYS.with_borrow_mut(|r| {
        let errors = r.get_or_insert_with(Registrar::new).apply(&cfg);
        engine.set_hotkey_errors(errors);
    });
}

/// 热键和菜单项走同一条回调
fn press(t: &crate::TrayApp, id: u32) {
    let found = HOTKEYS.with_borrow(|r| r.as_ref().and_then(|r| r.action_of(id)));
    match found {
        Some("window") => t.invoke_open_window(),
        Some("sysproxy") => t.invoke_toggle_sysproxy(),
        Some("tun") => t.invoke_toggle_tun(),
        // sing-box 订阅没写 clash_mode 规则时切模式没效果，和菜单项一样不做
        Some(mode) if t.get_mode_switch() => t.invoke_set_mode(mode.into()),
        _ => {}
    }
}

thread_local! {
    /// 只在 UI 线程上用
    static SPEED: RefCell<Follow> = RefCell::default();
}

/// 按设置开关网速。关着时一个 `/traffic` 连接都没有
fn follow_speed(on: bool, engine: &Arc<Engine>, tray: &crate::TrayApp) {
    if on {
        crate::macos::mono_title();
    }
    let (e, w) = (engine.clone(), tray.as_weak());
    SPEED.with_borrow_mut(|f| {
        f.set(
            on,
            move || e.api()?.traffic().ok(),
            move |turn, line| {
                let speed = line.as_deref().map(traffic::parse);
                let turn = turn.clone();
                let _ = w.upgrade_in_event_loop(move |t| {
                    if turn.valid() {
                        show_speed(&t, speed.flatten());
                    }
                });
            },
        )
    });
    if !on {
        show_speed(tray, None);
    }
}

fn show_speed(t: &crate::TrayApp, speed: Option<(u64, u64)>) {
    let text = |f: fn(u64, u64) -> String| speed.map_or(String::new(), |(up, down)| f(up, down));
    if crate::platform::SPEED_IN_TITLE {
        t.set_speed_title(text(meter::title).into());
    } else {
        t.set_speed_tip(text(meter::tip).into());
    }
}

/// 在后台线程里取状态，再回到 UI 线程刷新菜单。菜单回调在 UI 线程，不能阻塞。
fn refresh(engine: &Arc<Engine>, tray: &slint::Weak<crate::TrayApp>) {
    let (e, w) = (engine.clone(), tray.clone());
    std::thread::spawn(move || {
        let s = e.status();
        let name = s
            .active
            .as_deref()
            .and_then(|id| e.subs().into_iter().find(|m| m.id == id))
            .map(|m| m.name);
        let text = status_text(&s, name.as_deref());
        let groups = e.groups();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(t) = w.upgrade() {
                crate::i18n::select_ui();
                t.set_status_text(text.into());
                t.set_sysproxy(s.system_proxy);
                t.set_mode(s.mode.into());
                t.set_mode_switch(s.mode_switch);
                t.set_tun(s.tun);
                t.set_service_installed(service_installed(s.service));
                set_groups(&t, groups);
                follow_speed(s.tray_speed, &e, &t);
            }
        });
    });
}

/// 抢到锁 = 自己就是托盘；没抢到就把 `req` 交给在跑的那个。
/// 它可能刚启动、还没听套接字，也可能正在退出：等一等再试，两种情况都不能把链接弄丢
fn lock_or_tell(dir: &Path, req: &Req, patience: Duration) -> Result<Option<File>, Box<dyn Error>> {
    let deadline = Instant::now() + patience;
    loop {
        if let Some(lock) = acquire_lock(dir)? {
            return Ok(Some(lock));
        }
        let token = Store::new(dir.into())?.token()?;
        match crate::ipc::call(dir, &token, req) {
            Ok(_) => return Ok(None),
            Err(e) if Instant::now() >= deadline => return Err(e.into()),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// `link`：浏览器要打开的 `clash://` 链接
pub fn run(link: Option<String>) -> Result<(), Box<dyn Error>> {
    let dir = crate::store::data_dir();
    // 用户又启动了一次：让在跑的那个托盘开窗（主设计 §10）
    let req = match &link {
        Some(link) => Req::OpenLink(Link(link.clone())),
        None => Req::ShowWindow,
    };
    let Some(_lock) = lock_or_tell(&dir, &req, Duration::from_secs(5))? else {
        return Ok(());
    };
    let store = Store::new(dir.clone())?;
    // 要在引擎起内核之前：启动时的报错也按选的语言
    crate::i18n::set(&store.load_settings().lang);
    // 随包的地理数据要在内核起来之前放好（6a 设计 §3.2）；放不进去内核会自己下载
    if let Some(from) = crate::kernel::bundled_geo_dir()
        && let Err(e) = crate::kernel::seed_geodata(&from, &store.mihomo_dir())
    {
        eprintln!("cantabox-gui: 复制地理数据失败: {e}");
    }
    let engine = Engine::new(store.clone());
    if let Some(link) = &link {
        engine.open_link(link);
    }
    // 注销、关机、被 SIGTERM 时不经过菜单里的退出，也要关系统代理、停内核
    let e = engine.clone();
    crate::platform::on_exit(move || e.shutdown());
    let tray = crate::TrayApp::new()?;
    crate::i18n::select_ui();
    let weak = tray.as_weak();
    // macOS 上链接不是命令行参数，是系统发来的事件
    let (e, w) = (engine.clone(), weak.clone());
    crate::macos::on_open_url(move |link| {
        e.open_link(&link);
        let _ = w.upgrade_in_event_loop(|t| t.invoke_open_window());
    });
    // winit 在 didFinishLaunching 里把策略设回 Regular，所以要在事件循环起来之后再设。热键同样要等事件循环
    let (e, w) = (engine.clone(), weak.clone());
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        crate::macos::set_accessory();
        let reopened = w.clone();
        crate::macos::on_reopen(move || {
            let _ = reopened.upgrade_in_event_loop(|t| t.invoke_open_window());
        });
        GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
            if ev.state == HotKeyState::Pressed {
                let _ = w.upgrade_in_event_loop(move |t| press(&t, ev.id));
            }
        }));
        register_hotkeys(&e);
    });
    let (e, w) = (engine.clone(), weak.clone());
    crate::ipc::serve(
        engine.clone(),
        &dir,
        store.token()?,
        move |then| match then {
            After::Nothing => {}
            After::Changed => refresh(&e, &w),
            After::ShowWindow => {
                let _ = w.upgrade_in_event_loop(|t| t.invoke_open_window());
            }
            After::Hotkeys => {
                let (engine, (done, wait)) = (e.clone(), std::sync::mpsc::channel());
                let posted = slint::invoke_from_event_loop(move || {
                    register_hotkeys(&engine);
                    let _ = done.send(());
                });
                // 应答发出之前注册完，窗口接着读到的状态里才带错误
                if posted.is_ok() {
                    let _ = wait.recv_timeout(std::time::Duration::from_secs(2));
                }
                refresh(&e, &w);
            }
        },
    )?;

    // 启动用本地上一份订阅，不等网络；之后每 10 秒看护内核、按间隔更新订阅。
    // 中间每 2 秒看一次覆写和全局脚本有没有改过：要在同一个线程里，免得抢在 `start` 接管旧内核之前去应用
    {
        let (e, w) = (engine.clone(), weak.clone());
        std::thread::spawn(move || {
            if let Err(err) = e.start() {
                eprintln!("cantabox-gui: 启动内核失败: {err}");
            }
            // 要联网、可能很久的事单独一个线程，别耽误下面看护内核
            let e2 = e.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    e2.auto_test();
                    e2.update_due();
                }
            });
            // 换没换网络、系统代理有没有被改。读系统代理要等外部命令（Linux 上还要等 D-Bus），也不能耽误看护内核
            let e2 = e.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    e2.watch_lan();
                    e2.watch_proxy();
                }
            });
            loop {
                refresh(&e, &w);
                for _ in 0..5 {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    if e.poll_custom() {
                        refresh(&e, &w);
                    }
                }
                e.tick();
            }
        });
    }

    let win = Rc::new(RefCell::new(WindowHandle::new(vec![
        std::env::current_exe()?.into_os_string(),
        "ui".into(),
    ])));
    let (w, e) = (win.clone(), engine.clone());
    tray.on_quit(move || {
        w.borrow_mut().kill(); // 托盘退出时一并关掉窗口
        e.shutdown(); // 停内核、关系统代理
        let _ = slint::quit_event_loop();
    });
    let w = win.clone();
    tray.on_open_window(move || {
        if let Err(e) = w.borrow_mut().ensure_open() {
            eprintln!("cantabox-gui: 打开窗口失败: {e}");
        }
    });
    // 静默启动关着：顺带开窗（5b 设计 §2）。有链接等着确认就一定要开
    if link.is_some() || !store.load_settings().silent_start {
        tray.invoke_open_window();
    }
    // 动作在线程里做，做完刷新菜单
    let action = move |f: Action| {
        let (e, w) = (engine.clone(), weak.clone());
        std::thread::spawn(move || {
            // ponytail: 开关 TUN/卸载服务的失败已由引擎记进状态头；其余动作（update_sub、set_system_proxy、set_mode）
            // 的失败仍只有 stderr，从 Finder/launchd 启动时看不到。要补就把最近一次动作的错误显示在状态头或发系统通知
            if let Err(err) = f(&e) {
                eprintln!("cantabox-gui: {err}");
            }
            refresh(&e, &w);
        });
    };
    let a = action.clone();
    tray.on_toggle_sysproxy({
        let t = tray.as_weak();
        move || {
            let on = !t.upgrade().is_some_and(|t| t.get_sysproxy());
            a(Box::new(move |e| e.set_system_proxy(on)));
        }
    });
    // 开 TUN 可能要装服务、卸载也要授权：系统授权框会一直阻塞到用户回应，所以必须走 action 的线程
    let a = action.clone();
    tray.on_toggle_tun({
        let t = tray.as_weak();
        move || {
            let on = !t.upgrade().is_some_and(|t| t.get_tun());
            a(Box::new(move |e| e.set_tun(on)));
        }
    });
    let a = action.clone();
    tray.on_uninstall_service(move || {
        a(Box::new(|e| e.uninstall_service()));
    });
    let a = action.clone();
    tray.on_select_node(move |group, name| {
        let (group, name) = (group.to_string(), name.to_string());
        a(Box::new(move |e| e.select(&group, &name)));
    });
    let a = action.clone();
    tray.on_set_mode(move |m| {
        let m = m.to_string();
        a(Box::new(move |e| e.set_mode(&m)));
    });
    tray.on_update_active(move || {
        action(Box::new(|e| match e.status().active {
            Some(id) => e.update_sub(&id),
            None => Err(tr!("没有激活的订阅", "No active subscription").into()),
        }));
    });
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(running: bool, error: Option<&str>, active: Option<&str>) -> crate::engine::Status {
        crate::engine::Status {
            running,
            error: error.map(Into::into),
            controller: String::new(),
            secret: String::new(),
            mode: "rule".into(),
            system_proxy: false,
            active: active.map(Into::into),
            mixed_port: 7890,
            http_port: 0,
            socks_port: 0,
            allow_lan: false,
            proxy_guard: false,
            proxy_bypass: Vec::new(),
            proxy_error: None,
            compat: None,
            relay: None,
            mode_switch: true,
            tun: false,
            service: crate::service::ServiceState::NotInstalled,
            script: false,
            script_error: None,
            override_error: None,
            sub_override_error: None,
            import: None,
            theme: "dark".into(),
            lang: "zh".into(),
            test_url: String::new(),
            test_sites: Vec::new(),
            silent_start: false,
            close_on_switch: true,
            tray_speed: false,
            node_sort: "default".into(),
            auto_test_min: 0,
            hotkeys: Default::default(),
            hotkey_errors: Default::default(),
        }
    }

    #[test]
    fn status_text_cases() {
        assert_eq!(
            status_text(&st(true, None, Some("a")), Some("机场")),
            "运行中 · 机场"
        );
        assert_eq!(
            status_text(
                &st(false, Some("配置自检失败：x\n第二行"), Some("a")),
                Some("机场")
            ),
            "未运行：配置自检失败：x"
        );
        // 内核在跑但上一次应用失败（如中转起不来）：不能只显示“运行中”
        assert_eq!(
            status_text(
                &st(true, Some("sing-box 启动失败\n第二行"), Some("a")),
                Some("机场")
            ),
            "运行中 · 机场 · 有错误：sing-box 启动失败"
        );
        // 系统代理被别的程序改掉、已经停手：开关看着是开的，要说出来
        let mut fought = st(true, None, Some("a"));
        fought.proxy_error = Some("已停手".into());
        assert_eq!(
            status_text(&fought, Some("机场")),
            "运行中 · 机场 · 有错误：已停手"
        );
        assert_eq!(
            status_text(&st(false, None, None), None),
            "未运行 · 请先在窗口里添加订阅"
        );
        assert_eq!(
            status_text(&st(false, None, Some("a")), Some("机场")),
            "未运行"
        );
        assert!(
            status_text(&st(false, Some(&"长".repeat(100)), None), None)
                .chars()
                .count()
                < 50
        );
    }

    #[test]
    fn service_installed_cases() {
        use crate::service::ServiceState::*;
        for (s, want) in [
            (NotInstalled, false),
            (Ready, true),
            // 坏的或旧的服务也得能从菜单卸掉，否则只能手动清理
            (Outdated, true),
            (Unavailable, true),
            // 别的用户的服务：不能提供会删掉它的菜单项
            (OtherUser, false),
        ] {
            assert_eq!(service_installed(s), want, "{s:?}");
        }
    }

    /// 一个挂着不退的子进程当窗口
    fn sleeper() -> WindowHandle {
        let cmd: &[&str] = if cfg!(windows) {
            &["ping", "-n", "30", "127.0.0.1"]
        } else {
            &["/bin/sleep", "30"]
        };
        WindowHandle::new(cmd.iter().map(Into::into).collect())
    }

    #[test]
    fn ensure_open_respawns_after_child_dies() {
        let mut h = sleeper();
        assert!(h.ensure_open().unwrap());
        assert!(!h.ensure_open().unwrap());
        h.kill();
        assert!(h.ensure_open().unwrap());
        h.kill();
    }

    #[test]
    fn ensure_open_respawns_after_child_killed_externally() {
        let mut h = sleeper();
        assert!(h.ensure_open().unwrap());
        crate::kernel::kill9(h.child.as_ref().unwrap().id()); // 句柄仍持有已死的子进程
        assert!(h.ensure_open().unwrap());
        h.kill();
    }

    /// 窗口已经开着时再开一次：给它捎个信让它到前台，不起第二个
    #[cfg(unix)]
    #[test]
    fn open_window_pokes_the_running_one() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("got");
        let script = format!("exec cat >> '{}'", out.display());
        let mut h = WindowHandle::new(["/bin/sh", "-c", &script].map(Into::into).into());
        assert!(h.ensure_open().unwrap());
        assert!(!h.ensure_open().unwrap());
        assert!(!h.ensure_open().unwrap());
        let got = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::read_to_string(&out).is_ok_and(|s| s == "show\nshow\n")
        });
        // 先收掉再断言：留着的话它会占住测试的输出
        h.kill();
        assert!(got, "{:?}", std::fs::read_to_string(&out));
    }

    /// 浏览器带着链接把我们起起来时，另一个托盘可能刚拿到锁、还没听套接字，也可能正在退出：链接都不能丢
    #[test]
    fn link_reaches_a_tray_that_is_still_starting() {
        let d = tempfile::tempdir().unwrap();
        let req = Req::OpenLink(Link(
            "clash://install-config?url=https://a.example/s".into(),
        ));
        let lock = acquire_lock(d.path()).unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let engine = Engine::with(
            store.clone(),
            Err(String::new()),
            Err(String::new()),
            crate::engine::ProxyCtl::fake(|_, _| Ok(())),
            crate::engine::ServiceCfg::noop(d.path().join("no-service.sock")),
        );
        let (e, dir) = (engine.clone(), d.path().to_path_buf());
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            crate::ipc::serve(e, &dir, store.token().unwrap(), |_| {}).unwrap();
        });
        let tell = |patience| lock_or_tell(d.path(), &req, patience);
        assert!(tell(Duration::from_secs(5)).unwrap().is_none());
        assert_eq!(engine.status().import.unwrap().host, "a.example");
        late.join().unwrap();

        // 没人应答，等到它退出就自己当托盘
        let other = tempfile::tempdir().unwrap();
        let held = acquire_lock(other.path()).unwrap();
        assert!(lock_or_tell(other.path(), &req, Duration::from_millis(200)).is_err());
        let quit = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            drop(held);
        });
        let got = lock_or_tell(other.path(), &req, Duration::from_secs(5)).unwrap();
        assert!(got.is_some());
        quit.join().unwrap();
        drop(lock);
    }

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let d = tempfile::tempdir().unwrap();
        let a = acquire_lock(d.path()).unwrap();
        assert!(a.is_some());
        assert!(acquire_lock(d.path()).unwrap().is_none());
        drop(a);
        // 并行的测试在 fork 子进程时会短暂继承这个文件描述符（exec 前锁仍被持有），所以给一点重试时间
        let reacquired = (0..50).any(|_| {
            let ok = acquire_lock(d.path()).unwrap().is_some();
            if !ok {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            ok
        });
        assert!(reacquired);
    }
}
