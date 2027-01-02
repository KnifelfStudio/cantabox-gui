mod meter;
mod text;
mod window;

use crate::TraySub;
use crate::engine::Engine;
use crate::hotkey::Registrar;
use crate::ipc::{After, Req};
use crate::kernel::follow::Follow;
use crate::kernel::groups::Group;
use crate::platform::sysproxy::{Syntax, proxy_env};
use crate::portable::{self, Touch};
use crate::service::ServiceState;
use crate::store::{Secret, Store, SubMeta, acquire_lock};
use crate::subscription::hide_urls;
use crate::ui::model::{auto_note, effective_mode, icon_state};
use crate::ui::traffic;
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use slint::{ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::fs::File;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use text::{Did, effect, fit_name, said, sub_title, tip_text, trouble, update_text};
use window::WindowHandle;

/// “卸载 TUN 服务”菜单项是否可用。坏的/旧的服务也要能卸；
/// 别的用户的服务不提供卸载项，免得本用户的菜单删掉别人的服务。
fn service_installed(s: ServiceState) -> bool {
    !matches!(s, ServiceState::NotInstalled | ServiceState::OtherUser)
}

/// 失败原因在菜单里留多久。之后可能已经在窗口里改好了，再挂着就是误导
const SHOW_FAILED: Duration = Duration::from_secs(60);

/// 最近一次菜单动作的失败原因。做完发过系统通知，但用户可能关了通知、也可能没看见，菜单里再留一会。
/// 不写进引擎的 `error`：那个会让首页出横幅、给“重试”（重新应用订阅），复制失败之类用不着
#[derive(Default)]
struct Failed(Mutex<Option<(String, Instant)>>);

impl Failed {
    fn set(&self, r: &Result<String, String>, now: Instant) {
        let failed = r.as_ref().err().map(|e| (e.clone(), now));
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = failed;
    }

    fn get(&self, now: Instant) -> Option<String> {
        let failed = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (e, at) = failed.as_ref()?;
        (now.duration_since(*at) <= SHOW_FAILED).then(|| crate::i18n::localize(e))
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

/// 菜单里的订阅
fn sub_items(subs: &[SubMeta], active: Option<&str>) -> Vec<TraySub> {
    let item = |m: &SubMeta| {
        let name = fit_name(&m.name);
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

/// 通知里说的订阅名，和菜单里的一样
fn sub_name(subs: &[SubMeta], id: &str) -> String {
    let mut items = sub_items(subs, Some(id)).into_iter();
    items
        .find(|s| s.current)
        .map_or_else(String::new, |s| s.name.into())
}

/// 成了给出要紧的结果，写在通知正文里；没有就是空的。没成而原因是空的 = 用户自己取消的，不用告诉他
type Action = Box<dyn FnOnce(&Engine) -> Result<String, String> + Send>;

/// 切模式。给出切完之后实际怎么样
pub fn switch_mode(e: &Engine, mode: &str) -> Result<String, String> {
    // sing-box 订阅没写 clash_mode 规则时切了没效果。菜单项那时是灰的，热键还按得下去
    if !e.status().mode_switch {
        return Err(tr!(
            "当前订阅不支持切换模式",
            "The current subscription does not support switching modes"
        )
        .into());
    }
    e.set_mode(mode)?;
    // 直连没有节点可说
    let node = e.groups(mode).1.filter(|_| mode != "direct");
    Ok(effect(e.api().is_some(), node.as_deref()))
}

/// 开关 TUN。要装服务时先问 `confirm`（只有绿色版真的会问）
fn switch_tun(e: &Engine, on: bool, confirm: impl FnOnce() -> bool) -> Result<String, String> {
    if on && e.status().service.needs_install() && !confirm() {
        return Err(String::new());
    }
    e.set_tun(on)?;
    Ok(effect(!on || e.api().is_some(), None))
}

/// 同一个菜单项还有几次没做完。连着点的时候只说最后做完的那次。
/// 数的是没做完的，不是第几次点的：等 TUN 授权时又点一下，后点的那次马上被拒绝，要说的还是先点的那次的结果
#[derive(Default)]
struct Going(AtomicU64);

impl Going {
    fn start(&self) {
        self.0.fetch_add(1, Relaxed);
    }

    /// 做完一次；返回 true = 没有别的还在做
    fn last(&self) -> bool {
        self.0.fetch_sub(1, Relaxed) == 1
    }
}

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

/// 菜单里的组和节点。`title` 是显示的，去切的时候要用完整的 `name`
fn tray_groups(groups: &[Group]) -> Vec<crate::TrayGroup> {
    let node = |now: &str, n: &String| crate::TrayNode {
        title: fit_name(n).into(),
        name: n.as_str().into(),
        current: *n == now,
    };
    let group = |g: &Group| crate::TrayGroup {
        title: fit_name(&g.name).into(),
        name: g.name.as_str().into(),
        manual: g.manual,
        nodes: ModelRc::new(VecModel::from_iter(g.all.iter().map(|n| node(&g.now, n)))),
    };
    groups.iter().map(group).collect()
}

/// 变了才换：换一次模型菜单就重建一次，会打断正打开着的菜单
fn set_groups(t: &crate::TrayApp, groups: Vec<Group>) {
    NODES.with_borrow_mut(|last| {
        if *last != groups {
            t.set_groups(ModelRc::new(VecModel::from(tray_groups(&groups))));
            *last = groups;
        }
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

/// MCP 每次操作之后图标换成机器人这么久
const ROBOT: Duration = Duration::from_secs(3);

thread_local! {
    /// 只在 UI 线程上用
    static ROBOT_OFF: slint::Timer = slint::Timer::default();
}

/// 连着来就从最后一次算起：同一个计时器重新开始
fn show_robot(t: &crate::TrayApp) {
    t.set_robot(true);
    let w = t.as_weak();
    ROBOT_OFF.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, ROBOT, move || {
            if let Some(t) = w.upgrade() {
                t.set_robot(false);
            }
        })
    });
}

/// 热键和菜单项走同一条回调
fn press(t: &crate::TrayApp, id: u32) {
    let found = HOTKEYS.with_borrow(|r| r.as_ref().and_then(|r| r.action_of(id)));
    match found {
        Some("window") => t.invoke_open_window(),
        Some("sysproxy") => t.invoke_toggle_sysproxy(),
        Some("tun") => t.invoke_toggle_tun(),
        Some(mode) => t.invoke_set_mode(mode.into()),
        None => {}
    }
}

thread_local! {
    /// 只在 UI 线程上用
    static SPEED: RefCell<Follow> = RefCell::default();
}

/// 按设置开关网速。关着时一个 `/traffic` 连接都没有
fn follow_speed(on: bool, engine: &Arc<Engine>, tray: &crate::TrayApp) {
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
        crate::platform::macos::show_speed(&text(meter::title));
    } else {
        t.set_speed_tip(text(meter::tip).into());
    }
}

/// 后台出的事发系统通知。哪个线程来取都行，取走就没了
fn tell(e: &Engine) {
    for (title, body) in e.take_alerts() {
        crate::platform::notify(&title, &body);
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
        let sub_title = sub_title(name.unwrap_or(""));
        let (trouble, why) = trouble(&s, FAILED.get(Instant::now()).as_deref());
        let (groups, node) = e.groups(effective_mode(&s));
        let (icon, tip) = (icon_state(&s), tip_text(&s, node.as_deref()));
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(t) = w.upgrade()
                && SHOWN.with(|shown| newer(shown, n))
            {
                crate::i18n::select_ui();
                t.set_trouble(trouble.into());
                t.set_trouble_why(why.into());
                t.set_sub_title(sub_title.into());
                t.set_state(icon);
                t.set_tip(tip.into());
                t.set_running(s.running);
                t.set_sysproxy(s.system_proxy);
                t.set_mode_rule(s.mode == "rule");
                t.set_mode_global(s.mode == "global");
                t.set_mode_direct(s.mode == "direct");
                t.set_mode_switch(s.mode_switch);
                t.set_tun(s.tun);
                t.set_update_text(update_text(&s.updates).into());
                t.set_service_installed(service_installed(s.service));
                set_subs(&t, subs);
                t.set_inline_modes(s.tray_inline_modes);
                t.set_inline_groups(s.tray_inline_groups);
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
    let lock = lock_or_tell(&dir, &req, Duration::from_secs(5)).inspect_err(|e| {
        // 解压到了 Program Files 之类写不了的地方。不改存到别处：用户会以为数据跟着文件夹走
        if portable::on() && e.is::<std::io::Error>() {
            let dir = dir.display();
            portable::tell(&trf!(
                "不能写入 {dir}：{e}\n\n请把整个文件夹移到能写入的地方，例如“文档”。",
                "Cannot write to {dir}: {e}\n\nMove the whole folder somewhere writable, such as Documents."
            ));
        }
    })?;
    let Some(lock) = lock else {
        return Ok(());
    };
    let store = Store::new(dir.clone())?;
    // 要在引擎起内核之前：启动时的报错也按选的语言
    crate::i18n::set(&store.load_settings().lang);
    let Some(_only) = crate::platform::only_tray() else {
        // 提示开着时再双击，别卡在等这个锁上
        drop(lock);
        portable::tell(tr!(
            "另一个 CantaBox 正在运行。请先从它的托盘图标退出，再打开这个。",
            "Another copy of CantaBox is running. Quit it from its tray icon, then open this one."
        ));
        return Ok(());
    };
    // 随包的地理数据要在内核起来之前放好（6a 设计 §3.2）；放不进去内核会自己下载
    if let Some(from) = crate::kernel::bundled_geo_dir()
        && let Err(e) = crate::kernel::seed_geodata(&from, &store.mihomo_dir())
    {
        eprintln!("cantabox-gui: 复制地理数据失败: {e}");
    }
    let upgraded = crate::update::upgrade::startup(&dir);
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
    crate::platform::macos::on_open_url(move |link| {
        e.open_link(&link);
        let _ = w.upgrade_in_event_loop(|t| t.invoke_open_window());
    });
    // winit 在 didFinishLaunching 里把策略设回 Regular，所以要在事件循环起来之后再设。热键同样要等事件循环
    let (e, w) = (engine.clone(), weak.clone());
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        crate::platform::macos::set_accessory();
        let reopened = w.clone();
        crate::platform::macos::on_reopen(move || {
            let _ = reopened.upgrade_in_event_loop(|t| t.invoke_open_window());
        });
        GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
            if ev.state == HotKeyState::Pressed {
                let _ = w.upgrade_in_event_loop(move |t| press(&t, ev.id));
            }
        }));
        register_hotkeys(&e);
    });
    // 窗口经套接字发来的请求和 MCP 的调用，做完要托盘做的事是一样的
    let (e, w) = (engine.clone(), weak.clone());
    let after: Arc<dyn Fn(After) + Send + Sync> = Arc::new(move |then| {
        match then {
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
        }
    });
    let (a, w) = (after.clone(), weak.clone());
    engine.mcp.on_called(Box::new(move |c| {
        let _ = w.upgrade_in_event_loop(|t| show_robot(&t));
        if let Some((title, body)) = &c.notify {
            crate::platform::notify(title, body);
        }
        a(c.after);
    }));
    crate::ipc::serve(engine.clone(), &dir, store.token()?, move |then| {
        after(then)
    })?;
    // 上次开着就接着听
    engine.mcp.start(&engine);

    // 启动用本地上一份订阅，不等网络；之后每 10 秒看护内核、按间隔更新订阅。
    // 中间每 2 秒看一次覆写和全局脚本有没有改过：要在同一个线程里，免得抢在 `start` 接管旧内核之前去应用
    {
        let (e, w, data) = (engine.clone(), weak.clone(), dir.clone());
        std::thread::spawn(move || {
            if let Err(err) = e.start() {
                eprintln!("cantabox-gui: 启动内核失败: {}", hide_urls(&err));
            }
            // 开机启动项换成计划任务。开发实例不碰；绿色版往系统里写东西要先问，等下次开关时再换。
            // 刚升级上来的要等报到完：新版起不来会退回旧版，旧版认不出计划任务、关不掉它
            let migrate = || {
                if !crate::platform::dev_instance() && !portable::on() {
                    crate::platform::migrate_autostart();
                }
            };
            // 走到这里就算新版起来了。内核没起来不算：多半是订阅的事，换回旧版也一样
            if !upgraded.upgraded {
                std::thread::spawn(migrate);
            } else {
                std::thread::spawn(move || {
                    crate::update::upgrade::settle(&data);
                    migrate();
                });
                // 授权框可能一直开着，别耽误下面看护内核、也别拖住收尾进程
                let e2 = e.clone();
                std::thread::spawn(move || e2.after_upgrade());
            }
            // 要联网、可能很久的事单独一个线程，别耽误下面看护内核
            let e2 = e.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    e2.auto_test();
                    e2.update_due();
                    e2.usage_due();
                    tell(&e2);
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
                tell(&e); // 刚才启动、看护时出的事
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
            let title = tr!("没能打开窗口", "Could not open the window");
            crate::platform::notify(title, &e.to_string());
        }
    });
    // 静默启动关着：顺带开窗（5b 设计 §2）。有链接等着确认、刚升级完（点升级时窗口是开着的）就一定要开
    if link.is_some() || came_back || !store.load_settings().silent_start {
        tray.invoke_open_window();
    }
    // 动作在线程里做，做完刷新菜单、发通知。每个菜单项各取一份，各数各的：等 TUN 授权时切了模式，两样的结果都要说
    let action = || {
        let (engine, weak) = (engine.clone(), weak.clone());
        let going = Arc::new(Going::default());
        move |did: Did, f: Action| {
            let (e, w, going) = (engine.clone(), weak.clone(), going.clone());
            going.start();
            std::thread::spawn(move || {
                let r = f(&e);
                let cancelled = r.as_ref().is_err_and(String::is_empty);
                if !cancelled {
                    if let Err(err) = &r {
                        eprintln!("cantabox-gui: {}", hide_urls(err));
                    }
                    FAILED.set(&r, Instant::now());
                }
                // 取消了也要：点的时候菜单已经把对勾改了
                refresh(&e, &w);
                if going.last() && !cancelled {
                    let (title, body) = said(&did, &r);
                    crate::platform::notify(title, &body);
                }
            });
        }
    };
    let a = action();
    tray.on_toggle_sysproxy({
        let t = tray.as_weak();
        move || {
            let on = !t.upgrade().is_some_and(|t| t.get_sysproxy());
            let f = move |e: &Engine| {
                e.set_system_proxy(on)?;
                Ok(effect(!on || e.api().is_some(), None))
            };
            a(Did::Proxy(on), Box::new(f));
        }
    });
    // 开 TUN 可能要装服务、卸载也要授权：系统授权框会一直阻塞到用户回应，所以必须走 action 的线程
    let a = action();
    tray.on_toggle_tun({
        let t = tray.as_weak();
        move || {
            let on = !t.upgrade().is_some_and(|t| t.get_tun());
            let f = move |e: &Engine| switch_tun(e, on, || portable::confirm(Touch::Tun));
            a(Did::Tun(on), Box::new(f));
        }
    });
    let a = action();
    tray.on_uninstall_service(move || {
        let f = |e: &Engine| e.uninstall_service().map(|()| String::new());
        a(Did::Uninstall, Box::new(f));
    });
    let a = action();
    tray.on_copy_env(move |shell| {
        let syntax = match shell.as_str() {
            "powershell" => Syntax::PowerShell,
            "cmd" => Syntax::Cmd,
            _ => Syntax::Unix,
        };
        // 端口点的时候才取：可能刚改过
        let f = move |e: &Engine| {
            crate::platform::copy_text(&proxy_env(syntax, e.status().mixed_port))?;
            Ok(tr!("到终端里粘贴执行", "Paste it into a terminal and run it").into())
        };
        a(Did::CopyEnv, Box::new(f));
    });
    let a = action();
    tray.on_close_all(move || {
        let f = |e: &Engine| e.close_all().map(|()| String::new());
        a(Did::CloseAll, Box::new(f));
    });
    let a = action();
    let queue = Arc::new(Latest::default());
    tray.on_select_sub(move |id| {
        if !queue.push(id.into()) {
            return;
        }
        let queue = queue.clone();
        let f = move |e: &Engine| {
            let mut r = Ok(String::new());
            while let Some(id) = queue.next() {
                r = e.activate(&id).map(|()| sub_name(&e.subs(), &id));
            }
            r
        };
        a(Did::Sub, Box::new(f));
    });
    let a = action();
    tray.on_select_node(move |group, name| {
        let f = move |e: &Engine| {
            e.select(&group, &name)?;
            Ok(format!("{group} → {name}"))
        };
        a(Did::Node, Box::new(f));
    });
    tray.on_explain_auto(|group| {
        crate::platform::notify("CantaBox", &auto_note(&group, &[], ""));
    });
    let a = action();
    tray.on_set_mode(move |m| {
        let mode = m.to_string();
        a(
            Did::Mode(m.into()),
            Box::new(move |e| switch_mode(e, &mode)),
        );
    });
    let a = action();
    tray.on_update_active(move || {
        let f = |e: &Engine| {
            let id = e.status().active;
            let id = id.ok_or(tr!("没有激活的订阅", "No active subscription"))?;
            e.update_sub(&id)?;
            Ok(sub_name(&e.subs(), &id))
        };
        a(Did::Update, Box::new(f));
    });
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// 可勾的菜单项必须双向绑定：Slint 点了会直接写 `checked`，单向绑定写一次就断了，对勾从此不跟着状态走
    #[test]
    fn menu_checkmarks_are_native() {
        let menu = include_str!("../../ui/tray.slint");
        assert!(!menu.contains('✓'), "用 checkable，别把对勾拼进标题");
        assert_eq!(
            menu.matches("checkable: true").count(),
            menu.matches("checked <=>").count()
        );
    }

    /// 出错、有新版本时多出来的那几行排在后面，不能把“打开面板”挤下去
    #[test]
    fn menu_starts_with_the_panel() {
        let menu = include_str!("../../ui/tray.slint");
        let (_, menu) = menu.split_once("\n    Menu {\n").unwrap();
        let first = menu.lines().next().unwrap();
        assert!(first.contains(r#"@tr("打开面板")"#), "{first}");
        assert!(first.contains("root.open-window()"), "{first}");
    }

    /// 单色、色弱、深浅菜单栏上都要分得开：缩到 16 像素、去掉颜色、叠在底色上比。
    /// 100 是照着看定的：只有 82 的那一版看着就差不多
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
        // 只管常驻的三种状态。MCP 的机器人只亮 3 秒，不在里面
        let all = ["tray-off", "tray-proxy", "tray-tun"];
        // macOS 的两套各配一种菜单栏
        let [white, black] =
            ["white", "black"].map(|c| [0, 1, 2].map(|i| format!("{}-{c}", MAC_ICONS[i])));
        for (bar, [off, proxy, tun]) in [
            (30., all),
            (240., all),
            (30., white.each_ref().map(|s| s.as_str())),
            (240., black.each_ref().map(|s| s.as_str())),
        ] {
            for (a, b) in [(off, proxy), (proxy, tun), (off, tun)] {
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

    const MAC_ICONS: [&str; 4] = [
        "tray-mac-off",
        "tray-mac-proxy",
        "tray-mac-tun",
        // 不是一种状态：MCP 操作完亮 3 秒
        "tray-mac-robot",
    ];

    /// macOS 菜单栏上只有一种颜色：深色栏上纯白，浅色栏上纯黑（白的在那里看不见）
    #[test]
    fn mac_icons_have_one_color() {
        for name in MAC_ICONS {
            for (suffix, want) in [("white", 255), ("black", 0)] {
                let dir = env!("CARGO_MANIFEST_DIR");
                let path = format!("{dir}/assets/{name}-{suffix}.png");
                let image = slint::Image::load_from_path(path.as_ref()).expect(&path);
                let image = image.to_rgba8().unwrap();
                let mut seen = image.as_slice().iter().filter(|p| p.a > 0).peekable();
                assert!(seen.peek().is_some(), "{path} 是空的");
                assert!(seen.all(|p| [p.r, p.g, p.b] == [want; 3]), "{path}");
            }
        }
    }

    /// Windows、Linux 的是彩色的，外形要和 macOS 的一样：缩到 16 行，每行左右两头落在同一格
    #[test]
    fn color_icons_have_the_mac_shape() {
        let edges = |name: &str| -> Vec<Option<(usize, usize)>> {
            let path = format!("{}/assets/{name}.png", env!("CARGO_MANIFEST_DIR"));
            let image = slint::Image::load_from_path(path.as_ref()).expect(&path);
            let image = image.to_rgba8().unwrap();
            let (w, cell) = (image.width() as usize, image.width() as usize / 16);
            let px = image.as_slice();
            let solid = |x: usize, y: usize| {
                let all = (0..cell * cell)
                    .map(|k| px[(y * cell + k / cell) * w + x * cell + k % cell].a as usize);
                all.sum::<usize>() > 127 * cell * cell
            };
            let row = |y| {
                let mut on = (0..16).filter(|x| solid(*x, y));
                let first = on.next()?;
                Some((first, on.next_back().unwrap_or(first)))
            };
            (0..16).map(row).collect()
        };
        for state in ["off", "proxy", "tun", "robot"] {
            let mac = edges(&format!("tray-mac-{state}-white"));
            assert_eq!(edges(&format!("tray-{state}")), mac, "{state}");
        }
    }

    /// 显示的名字截短了，点了去切的还是完整的那个
    #[test]
    fn tray_groups_keep_the_full_name() {
        use slint::Model;
        let long = "香港 IEPL 专线 · 流媒体解锁 · 倍率 1.5x 01";
        let groups = [Group {
            name: "节点\n选择".into(),
            manual: true,
            now: long.into(),
            all: vec![long.into(), "日本".into()],
            icon: String::new(),
        }];
        let got = tray_groups(&groups);
        assert_eq!((&*got[0].title, &*got[0].name), ("节点选择", "节点\n选择"));
        let nodes: Vec<_> = got[0].nodes.iter().collect();
        assert_eq!(
            (&*nodes[0].title, &*nodes[0].name),
            (&*fit_name(long), long)
        );
        assert!(nodes[0].current && !nodes[1].current);
        assert_eq!((&*nodes[1].title, &*nodes[1].name), ("日本", "日本"));
    }

    /// 自动组照样列出来，但里面的节点点了不切换：切换归内核管（issue 5）。
    /// 光置灰挡不住：Slint 没关 NSMenu 的自动启用，macOS 上灰不掉；而 mihomo 接受给自动组指定节点，一点就固定住了
    #[test]
    fn tray_groups_mark_auto_groups() {
        let group = |manual| Group {
            name: "组".into(),
            manual,
            now: "甲".into(),
            all: vec!["甲".into()],
            icon: String::new(),
        };
        let got = tray_groups(&[group(true), group(false)]);
        assert_eq!((got[0].manual, got[1].manual), (true, false));
        let menu = include_str!("../../ui/tray.slint");
        assert_eq!(
            menu.matches("title: n.title;").count(),
            menu.matches("enabled: g.manual;").count(),
            "两处节点菜单项都要按组能不能手动选置灰"
        );
        assert_eq!(
            menu.matches("root.select-node(g.name, n.name)").count(),
            menu.matches("if g.manual { root.select-node(g.name, n.name); }")
                .count(),
            "自动组不许真的去切"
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
        f.set(&Ok(String::new()), t);
        assert_eq!(f.get(t), None, "下一次成了就不再说");
        // 没成之后换了语言
        let zh = tr!("菜单动作没成", "the menu action failed");
        f.set(&Err("the menu action failed".into()), t);
        assert_eq!(f.get(t).as_deref(), Some(zh));
    }

    /// 连着点几次只说最后做完的那次：前面的已经被盖过了
    #[test]
    fn only_the_last_of_quick_clicks_is_told() {
        let g = Going::default();
        g.start();
        assert!(g.last(), "只点了一次");
        g.start();
        g.start();
        assert!(!g.last(), "后面那次还没做完");
        g.start();
        assert!(!g.last());
        assert!(g.last());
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
                ("d", &*fit_name(&long)),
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

    /// 绿色版要装服务时先问，点了“取消”什么都不动；关 TUN 不问
    #[test]
    fn tun_asks_before_installing_the_service() {
        use std::sync::atomic::AtomicUsize;
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let installed = Arc::new(AtomicUsize::new(0));
        let count = installed.clone();
        let e = Engine::with(
            store.clone(),
            Err("测试里没有内核".into()),
            Err("测试里没有 sing-box".into()),
            crate::engine::ProxyCtl::fake(|_, _| Ok(())),
            crate::engine::ServiceCfg {
                install: Box::new(move || {
                    count.fetch_add(1, Relaxed);
                    Ok(())
                }),
                ..crate::engine::ServiceCfg::noop(d.path().join("no-service.sock"))
            },
        );
        let now = || (installed.load(Relaxed), store.load_settings().tun);
        assert_eq!(switch_tun(&e, true, || false), Err(String::new()));
        assert_eq!(now(), (0, false), "取消了");
        assert!(switch_tun(&e, true, || true).is_ok());
        assert_eq!(now(), (1, true));
        assert!(switch_tun(&e, false, || panic!("关也问")).is_ok());
        assert_eq!(now(), (1, false));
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
}
