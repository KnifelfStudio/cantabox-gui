use crate::deeplink::clean;
use crate::engine::{Engine, Status};
use crate::follow::Follow;
use crate::hotkey::Registrar;
use crate::ipc::{After, Req, Secret};
use crate::meter;
use crate::service::ServiceState;
use crate::store::{Store, SubMeta};
use crate::sysproxy::{Syntax, proxy_env};
use crate::ui::model::{Group, effective_mode, headline};
use crate::ui::traffic;
use crate::{TrayState, TraySub};
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use slint::{ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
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

/// 错误只取一行并截断，菜单放不下长文本。
fn brief(e: &str) -> String {
    headline(e).chars().take(40).collect()
}

/// 菜单第一行。后台定时做的事没做成也接在后面：窗口可能好几天不开，原因到窗口里看
pub fn status_text(s: &Status, active_name: Option<&str>, failed: Option<&str>) -> String {
    let text = main_status(s, active_name, failed);
    if s.backup_error.is_some() {
        return trf!(
            "{text} · 定时备份没有存成",
            "{text} · the scheduled backup failed"
        );
    }
    if s.webdav_error.is_some() {
        return trf!(
            "{text} · 备份没有传到 WebDAV",
            "{text} · the backup was not uploaded to WebDAV"
        );
    }
    text
}

/// 菜单里“有新版本”那一项，空 = 没有
fn update_text(updates: &[(String, String)]) -> String {
    if updates.is_empty() {
        return String::new();
    }
    let all: Vec<String> = updates.iter().map(|(n, v)| format!("{n} {v}")).collect();
    trf!(
        "有新版本：{}",
        "Update available: {}",
        all.join(tr!("、", ", "))
    )
}

/// `failed` 是刚才那次菜单动作为什么没成
fn main_status(s: &Status, active_name: Option<&str>, failed: Option<&str>) -> String {
    let base = if s.running {
        trf!("运行中 · {}", "Running · {}", active_name.unwrap_or(""))
    } else {
        tr!("未运行", "Not running").into()
    };
    if let Some(e) = failed {
        let e = brief(e);
        return trf!(
            "{base} · 上次操作失败：{e}",
            "{base} · last action failed: {e}"
        );
    }
    match (s.running, &s.error, &s.proxy_error) {
        // 内核在跑但上一次应用失败（如后台重启中转失败），或系统代理设不回去：不能只显示“运行中”
        (true, Some(e), _) | (true, None, Some(e)) => {
            trf!("{base} · 有错误：{}", "{base} · error: {}", brief(e))
        }
        (false, Some(e), _) => trf!("未运行：{}", "Not running: {}", brief(e)),
        (false, None, _) if s.active.is_none() => tr!(
            "未运行 · 请先在窗口里添加订阅",
            "Not running · add a subscription in the window"
        )
        .into(),
        _ => base,
    }
}

/// 图标说的是流量现在怎么走，不是开关拨到哪：内核没跑、系统代理被改走时不能显示成开着
pub fn icon_state(s: &Status) -> TrayState {
    match (s.running && s.tun, proxy_works(s)) {
        (true, _) => TrayState::Tun,
        (_, true) => TrayState::Proxy,
        _ => TrayState::Off,
    }
}

fn proxy_works(s: &Status) -> bool {
    s.running && s.system_proxy && s.proxy_error.is_none()
}

/// 悬停提示：状态，下一行是当前节点。再下一行的网速由界面接上，给它留着位置：Windows 只放得下 127 个 UTF-16 单元
pub fn tip_text(s: &Status, node: Option<&str>) -> String {
    let mut on = Vec::new();
    if s.running && s.tun {
        on.push("TUN");
    }
    if proxy_works(s) {
        on.push(tr!("系统代理", "System proxy"));
    }
    let state = match (s.running, on.is_empty()) {
        (false, _) => tr!("未运行", "Not running").to_string(),
        (_, true) => tr!("运行中", "Running").to_string(),
        _ => on.join(" + "),
    };
    let head = format!("CantaBox · {state}");
    let node = clean(node.unwrap_or(""), usize::MAX);
    if node.is_empty() {
        return head;
    }
    // 两个换行
    let room = 127 - meter::TIP_MAX - 2 - head.encode_utf16().count();
    if node.encode_utf16().count() <= room {
        return format!("{head}\n{node}");
    }
    let mut left = room - 1;
    let fits = |c: &char| {
        let ok = c.len_utf16() <= left;
        left = left.saturating_sub(c.len_utf16());
        ok
    };
    let short: String = node.chars().take_while(fits).collect();
    format!("{head}\n{short}…")
}

/// “卸载 TUN 服务”菜单项是否可用。坏的/旧的服务也要能卸；
/// 别的用户的服务不提供卸载项，免得本用户的菜单删掉别人的服务。
fn service_installed(s: ServiceState) -> bool {
    !matches!(s, ServiceState::NotInstalled | ServiceState::OtherUser)
}

/// 失败原因在菜单里留多久。之后可能已经在窗口里改好了，再挂着就是误导
const SHOW_FAILED: Duration = Duration::from_secs(60);

/// 最近一次菜单动作的失败原因。从 Finder、launchd 起的托盘没有 stderr 可看，托盘也弹不出提示。
/// 不写进引擎的 `error`：那个会让首页出“上次应用失败”的横幅，复制失败之类不是那回事
#[derive(Default)]
struct Failed(Mutex<Option<(String, Instant)>>);

impl Failed {
    fn set(&self, r: &Result<(), String>, now: Instant) {
        let failed = r.as_ref().err().map(|e| (e.clone(), now));
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = failed;
    }

    fn get(&self, now: Instant) -> Option<String> {
        let failed = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (e, at) = failed.as_ref()?;
        (now.duration_since(*at) <= SHOW_FAILED).then(|| e.clone())
    }
}

/// 要切到的订阅。切一次要几秒，期间又点了别的：一次只切一个，中间的跳过，最后点的那个最后切。
/// 每次点击各起一个线程去抢引擎的锁的话，谁先谁后不一定
#[derive(Default)]
struct Latest(Mutex<(bool, Option<String>)>);

impl Latest {
    /// 返回 true = 现在没人在切，由调用者反复取 `next` 来切
    fn push(&self, id: String) -> bool {
        let mut q = self.0.lock().unwrap_or_else(|e| e.into_inner());
        q.1 = Some(id);
        !std::mem::replace(&mut q.0, true)
    }

    /// 没有了就算切完
    fn next(&self) -> Option<String> {
        let mut q = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let next = q.1.take();
        q.0 = next.is_some();
        next
    }
}

/// 菜单里订阅名最多几个字
const SUB_NAME: usize = 40;

/// 菜单里的订阅。名称是从网上来的，换行和看不见的字符会把菜单弄乱
fn sub_items(subs: &[SubMeta], active: Option<&str>) -> Vec<TraySub> {
    let item = |m: &SubMeta| {
        let name = clean(&m.name, SUB_NAME);
        TraySub {
            id: m.id.as_str().into(),
            name: if name.is_empty() {
                tr!("未命名", "Untitled").into()
            } else {
                name.into()
            },
            current: active == Some(&m.id),
        }
    };
    subs.iter().map(item).collect()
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
    /// 同上，订阅
    static SUBS: RefCell<Vec<TraySub>> = const { RefCell::new(Vec::new()) };
    /// 画上去的是第几次刷新
    static SHOWN: Cell<u64> = const { Cell::new(0) };
}

/// 发起过几次刷新
static REFRESHES: AtomicU64 = AtomicU64::new(0);
static FAILED: Failed = Failed(Mutex::new(None));

/// 第 `n` 次刷新的结果该不该画：晚开始的已经画过就不画，不然刚切完的订阅又会标回旧的
fn newer(shown: &Cell<u64>, n: u64) -> bool {
    n > shown.replace(shown.get().max(n))
}

/// 变了才换，理由同 `set_groups`
fn set_subs(t: &crate::TrayApp, subs: Vec<TraySub>) {
    SUBS.with_borrow_mut(|last| {
        if *last != subs {
            t.set_subs(ModelRc::new(VecModel::from(subs.clone())));
            *last = subs;
        }
    });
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
    let n = REFRESHES.fetch_add(1, Relaxed) + 1;
    std::thread::spawn(move || {
        let s = e.status();
        let subs = sub_items(&e.subs(), s.active.as_deref());
        let name = subs.iter().find(|m| m.current).map(|m| m.name.as_str());
        let text = status_text(&s, name, FAILED.get(Instant::now()).as_deref());
        let (groups, node) = e.groups(effective_mode(&s));
        let (icon, tip) = (icon_state(&s), tip_text(&s, node.as_deref()));
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(t) = w.upgrade()
                && SHOWN.with(|shown| newer(shown, n))
            {
                crate::i18n::select_ui();
                t.set_status_text(text.into());
                t.set_state(icon);
                t.set_tip(tip.into());
                t.set_running(s.running);
                t.set_sysproxy(s.system_proxy);
                t.set_mode(s.mode.into());
                t.set_mode_switch(s.mode_switch);
                t.set_tun(s.tun);
                t.set_update_text(update_text(&s.updates).into());
                t.set_service_installed(service_installed(s.service));
                set_subs(&t, subs);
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
        Some(link) => Req::OpenLink(Secret(link.clone())),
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
    let upgraded = crate::upgrade::startup(&dir);
    let engine = Engine::new(store.clone());
    let came_back = upgraded != Default::default();
    if let Some(why) = &upgraded.failed {
        engine.note_failed_upgrade(why.clone());
        FAILED.set(&Err(why.clone()), Instant::now());
    }
    if let Some(link) = &link {
        engine.open_link(link);
    }
    // 注销、关机、被 SIGTERM 时不经过菜单里的退出，也要关系统代理、停内核
    let e = engine.clone();
    crate::platform::on_exit(move || e.shutdown());
    let tray = crate::TrayApp::new()?;
    tray.set_windows(cfg!(windows));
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
            After::Quit => {
                let _ = w.upgrade_in_event_loop(|t| t.invoke_quit());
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
        let (e, w, data) = (engine.clone(), weak.clone(), dir.clone());
        std::thread::spawn(move || {
            if let Err(err) = e.start() {
                eprintln!("cantabox-gui: 启动内核失败: {err}");
            }
            // 走到这里就算新版起来了。内核没起来不算：多半是订阅的事，换回旧版也一样
            if upgraded.upgraded {
                std::thread::spawn(move || crate::upgrade::settle(&data));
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
            // 杂事也单独一个：传备份、查更新等网络时，不耽误订阅更新
            let e2 = e.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    e2.backup_due();
                    e2.upload_due();
                    e2.check_due();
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
    // 静默启动关着：顺带开窗（5b 设计 §2）。有链接等着确认、刚升级完（点升级时窗口是开着的）就一定要开
    if link.is_some() || came_back || !store.load_settings().silent_start {
        tray.invoke_open_window();
    }
    // 动作在线程里做，做完刷新菜单
    let action = move |f: Action| {
        let (e, w) = (engine.clone(), weak.clone());
        std::thread::spawn(move || {
            let r = f(&e);
            if let Err(err) = &r {
                eprintln!("cantabox-gui: {err}");
            }
            FAILED.set(&r, Instant::now());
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
    tray.on_copy_env(move |shell| {
        let syntax = match shell.as_str() {
            "powershell" => Syntax::PowerShell,
            "cmd" => Syntax::Cmd,
            _ => Syntax::Unix,
        };
        // 端口点的时候才取：可能刚改过
        a(Box::new(move |e| {
            crate::platform::copy_text(&proxy_env(syntax, e.status().mixed_port))
        }));
    });
    let a = action.clone();
    tray.on_close_all(move || a(Box::new(|e| e.close_all())));
    let a = action.clone();
    let queue = Arc::new(Latest::default());
    tray.on_select_sub(move |id| {
        if !queue.push(id.into()) {
            return;
        }
        let queue = queue.clone();
        a(Box::new(move |e| {
            let mut r = Ok(());
            while let Some(id) = queue.next() {
                r = e.activate(&id);
            }
            r
        }));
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
    use std::sync::atomic::AtomicBool;

    #[test]
    fn icon_and_tip_cases() {
        use crate::TrayState::*;
        for (running, tun, sys, broken, icon, head) in [
            (false, false, false, false, Off, "未运行"),
            // 开关拨着、内核没跑：流量没有经过我们，不能显示成开着
            (false, true, true, false, Off, "未运行"),
            (true, false, false, false, Off, "运行中"),
            (true, false, true, false, Proxy, "系统代理"),
            // 被别的程序改走、已经停手
            (true, false, true, true, Off, "运行中"),
            (true, true, false, false, Tun, "TUN"),
            (true, true, true, false, Tun, "TUN + 系统代理"),
            (true, true, true, true, Tun, "TUN"),
        ] {
            let mut s = st(running, None, Some("a"));
            (s.tun, s.system_proxy) = (tun, sys);
            s.proxy_error = broken.then(|| "被改了".into());
            assert_eq!(icon_state(&s), icon, "{running} {tun} {sys} {broken}");
            assert_eq!(tip_text(&s, None), format!("CantaBox · {head}"));
        }
        // 节点名来自订阅
        let mut s = st(true, None, Some("a"));
        assert_eq!(
            tip_text(&s, Some("香港 01\n\u{202e}x")),
            "CantaBox · 运行中\n香港 01x"
        );
        assert_eq!(tip_text(&s, Some("\n")), "CantaBox · 运行中", "清完是空的");
        // Windows 只放得下 127 个 UTF-16 单元，网速在最后一行，不能被节点名挤掉。旗子一个字符占 2 个单元，按字符截不行
        (s.tun, s.system_proxy) = (true, true);
        for name in ["节".repeat(300), "🇭🇰".repeat(100), "a🇭🇰".repeat(100)] {
            let tip = tip_text(&s, Some(&name));
            let len = tip.encode_utf16().count() + 1 + meter::TIP_MAX;
            assert!((120..=127).contains(&len), "{len}");
            assert!(tip.ends_with('…'), "{tip}");
        }
    }

    /// 单色、色弱、深浅菜单栏上都要分得开：缩到 16 像素、去掉颜色、叠在底色上比。
    /// 100 是照着看定的：盾不镶浅边时在深色底上只有 82，看着和系统代理那张差不多
    #[test]
    fn icons_differ_without_color() {
        let gray = |name: &str, bar: f32| -> Vec<f32> {
            let path = format!("{}/assets/{name}.png", env!("CARGO_MANIFEST_DIR"));
            let image = slint::Image::load_from_path(path.as_ref()).unwrap();
            let image = image.to_rgba8().unwrap();
            let (w, cell) = (image.width() as usize, image.width() as usize / 16);
            let px = image.as_slice();
            let one = |i: usize| {
                let all = (0..cell * cell).map(|k| {
                    let p = px[(i / 16 * cell + k / cell) * w + i % 16 * cell + k % cell];
                    let l = 0.3 * p.r as f32 + 0.59 * p.g as f32 + 0.11 * p.b as f32;
                    bar + (l - bar) * p.a as f32 / 255.
                });
                all.sum::<f32>() / (cell * cell) as f32
            };
            (0..256).map(one).collect()
        };
        for bar in [30., 240.] {
            for (a, b) in [
                ("tray-off", "icon"),
                ("icon", "tray-tun"),
                ("tray-off", "tray-tun"),
            ] {
                let (x, y) = (gray(a, bar), gray(b, bar));
                let far = x
                    .iter()
                    .zip(&y)
                    .filter(|(x, y)| (*x - *y).abs() > 40.)
                    .count();
                assert!(far >= 100, "{a} 与 {b} 在底色 {bar} 上只有 {far} 个点不同");
            }
        }
    }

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
            backup_every_h: 0,
            backup_error: None,
            webdav: None,
            webdav_error: None,
            auto_check: false,
            can_upgrade: false,
            upgrading: false,
            upgrade_error: None,
            updates: Vec::new(),
            geo_at: None,
            node_sort: "default".into(),
            auto_test_min: 0,
            hotkeys: Default::default(),
            hotkey_errors: Default::default(),
        }
    }

    #[test]
    fn status_text_cases() {
        assert_eq!(
            status_text(&st(true, None, Some("a")), Some("机场"), None),
            "运行中 · 机场"
        );
        assert_eq!(
            status_text(
                &st(false, Some("配置自检失败：x\n第二行"), Some("a")),
                Some("机场"),
                None
            ),
            "未运行：配置自检失败：x"
        );
        // 内核在跑但上一次应用失败（如中转起不来）：不能只显示“运行中”
        assert_eq!(
            status_text(
                &st(true, Some("sing-box 启动失败\n第二行"), Some("a")),
                Some("机场"),
                None
            ),
            "运行中 · 机场 · 有错误：sing-box 启动失败"
        );
        // 系统代理被别的程序改掉、已经停手：开关看着是开的，要说出来
        let mut fought = st(true, None, Some("a"));
        fought.proxy_error = Some("已停手".into());
        assert_eq!(
            status_text(&fought, Some("机场"), None),
            "运行中 · 机场 · 有错误：已停手"
        );
        // 内核自检的输出头一行是时间戳，要挑出原因
        let check = "配置自检失败：time=\"T\" level=info msg=\"Start\"\n\
                     time=\"T\" level=error msg=\"proxy [没有的组] not found\"";
        assert_eq!(
            status_text(&st(false, Some(check), Some("a")), None, None),
            "未运行：配置自检失败：proxy [没有的组] not found"
        );
        // 刚才那次菜单动作没成：比原来就有的错误先说
        assert_eq!(
            status_text(
                &st(true, Some("旧的"), Some("a")),
                Some("机场"),
                Some("找不到 xclip")
            ),
            "运行中 · 机场 · 上次操作失败：找不到 xclip"
        );
        assert_eq!(
            status_text(&st(false, None, Some("a")), None, Some("内核未运行")),
            "未运行 · 上次操作失败：内核未运行"
        );
        assert_eq!(
            status_text(&st(false, None, None), None, None),
            "未运行 · 请先在窗口里添加订阅"
        );
        assert_eq!(
            status_text(&st(false, None, Some("a")), Some("机场"), None),
            "未运行"
        );
        assert!(
            status_text(&st(false, Some(&"长".repeat(100)), None), None, None)
                .chars()
                .count()
                < 50
        );
    }

    #[test]
    fn failed_action_shows_for_a_while() {
        let (f, t) = (Failed::default(), Instant::now());
        assert_eq!(f.get(t), None);
        f.set(&Err("甲".into()), t);
        assert_eq!(f.get(t + SHOW_FAILED).as_deref(), Some("甲"));
        assert_eq!(f.get(t + SHOW_FAILED + Duration::from_secs(1)), None);
        f.set(&Err("乙".into()), t);
        f.set(&Ok(()), t);
        assert_eq!(f.get(t), None, "下一次成了就不再说");
    }

    /// 定时备份在后台做，窗口可能好几天不开：托盘里要看得到没存成。接在后面，不盖住别的
    #[test]
    fn failed_backup_shows_in_the_menu() {
        let mut s = st(true, None, Some("a"));
        s.backup_error = Some("磁盘满".into());
        assert_eq!(
            status_text(&s, Some("机场"), None),
            "运行中 · 机场 · 定时备份没有存成"
        );
        s.error = Some("中转起不来".into());
        assert_eq!(
            status_text(&s, Some("机场"), None),
            "运行中 · 机场 · 有错误：中转起不来 · 定时备份没有存成"
        );
        assert_eq!(
            status_text(&s, Some("机场"), Some("没切成")),
            "运行中 · 机场 · 上次操作失败：没切成 · 定时备份没有存成"
        );
        // 没传成：本地那份还在，两样都坏时先说更要紧的
        let mut s = st(true, None, Some("a"));
        s.webdav_error = Some("空间不够".into());
        assert_eq!(
            status_text(&s, Some("机场"), None),
            "运行中 · 机场 · 备份没有传到 WebDAV"
        );
    }

    #[test]
    fn update_text_cases() {
        let u = |list: &[(&str, &str)]| {
            let list: Vec<_> = list
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect();
            update_text(&list)
        };
        assert_eq!(u(&[]), "");
        assert_eq!(u(&[("CantaBox", "0.2.0")]), "有新版本：CantaBox 0.2.0");
        assert_eq!(
            u(&[("CantaBox", "0.2.0"), ("mihomo", "1.20.0")]),
            "有新版本：CantaBox 0.2.0、mihomo 1.20.0"
        );
    }

    /// 订阅名是从网上来的
    #[test]
    fn sub_items_cases() {
        let sub = |id: &str, name: &str| -> crate::store::SubMeta {
            serde_json::from_value(serde_json::json!({"id": id, "name": name, "url": "x"})).unwrap()
        };
        let long = "长".repeat(100);
        let subs = [
            sub("a", "机场\n甲"),
            sub("b", "机场\u{202e}乙"),
            sub("c", " \t"),
            sub("d", &long),
        ];
        let got = |active| {
            let items = sub_items(&subs, active);
            items
                .into_iter()
                .map(|s| (s.id, s.name, s.current))
                .collect::<Vec<_>>()
        };
        let want = |current: &str| {
            [
                ("a", "机场甲"),
                ("b", "机场乙"),
                ("c", "未命名"),
                ("d", &long[..40 * 3]),
            ]
            .map(|(id, name)| (id.into(), name.into(), id == current))
            .to_vec()
        };
        assert_eq!(got(Some("b")), want("b"));
        assert_eq!(got(None), want(""));
        assert_eq!(got(Some("删掉了的")), want(""));
    }

    /// 切订阅要几秒，等不及又点了别的：一次只切一个，中间的跳过，最后点的那个最后切
    #[test]
    fn latest_click_wins() {
        let q = Arc::new(Latest::default());
        assert!(q.push("a".into()));
        assert_eq!(q.next().as_deref(), Some("a"));
        // a 还没切完
        assert!(!q.push("b".into()) && !q.push("c".into()));
        assert_eq!(q.next().as_deref(), Some("c"));
        assert_eq!(q.next(), None);
        assert!(q.push("d".into()), "切完了，下一次点又要有人做");
        assert_eq!((q.next().as_deref(), q.next()), (Some("d"), None));

        // 并发着点：做的人同时只有一个，点完之后做的最后一个就是最后点的
        let done = Arc::new((AtomicBool::new(false), Mutex::new(Vec::new())));
        let mut clicks = Vec::new();
        for i in 0..200 {
            if q.push(i.to_string()) {
                let (q, done) = (q.clone(), done.clone());
                clicks.push(std::thread::spawn(move || {
                    while let Some(id) = q.next() {
                        assert!(!done.0.swap(true, Relaxed), "两个同时在切");
                        done.1.lock().unwrap().push(id);
                        std::thread::yield_now();
                        done.0.store(false, Relaxed);
                    }
                }));
            }
        }
        for c in clicks {
            c.join().unwrap();
        }
        assert_eq!(done.1.lock().unwrap().last().unwrap(), "199");
    }

    /// 两次刷新各在一个线程里取状态，早开始的可能晚到，不能把旧的盖上去
    #[test]
    fn stale_refresh_is_dropped() {
        let last = Cell::new(0);
        let got = [1, 3, 2, 3, 4].map(|n| newer(&last, n));
        assert_eq!(got, [true, true, false, false, true]);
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
        let req = Req::OpenLink(Secret(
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
