mod meter;

use crate::deeplink::clean;
use crate::engine::{Engine, Status};
use crate::hotkey::Registrar;
use crate::ipc::{After, Req, Secret};
use crate::kernel::follow::Follow;
use crate::kernel::groups::Group;
use crate::platform::sysproxy::{Syntax, proxy_env};
use crate::service::ServiceState;
use crate::store::{Store, SubMeta};
use crate::subscription::hide_urls;
use crate::ui::model::{cause, columns, effective_mode, headline};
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

/// 主菜单一行最多占几格（汉字两格）。系统菜单没有“最大宽度”，最长那一项多宽它就多宽：
/// 会变的文字不超过固定的那几项，菜单的宽度就定住了。长的放进子菜单。
// ponytail: 按字的格数估，全是宽字母（W、M）的名字会宽出几个点。真有人在意再按菜单字体量
fn menu_width() -> usize {
    let widest = if cfg!(windows) {
        tr!(
            "复制代理环境变量（PowerShell）",
            "Copy proxy environment variables (PowerShell)"
        )
    } else {
        tr!("复制代理环境变量", "Copy proxy environment variables")
    };
    widest.chars().map(columns).sum()
}

/// 子菜单里的名字最多占几格
const NAME_WIDTH: usize = 28;

/// 从头取，最多占 `width` 格
fn take(text: impl Iterator<Item = char>, mut width: usize) -> impl Iterator<Item = char> {
    text.take_while(move |c| {
        let room = width.checked_sub(columns(*c));
        width = room.unwrap_or(0);
        room.is_some()
    })
}

/// 超过 `max` 格就截掉中间，最后留 `tail` 格
fn fit(text: &str, max: usize, tail: usize) -> String {
    if take(text.chars(), max).eq(text.chars()) {
        return text.into();
    }
    let end: Vec<char> = take(text.chars().rev(), tail).collect();
    let mut out: String = take(text.chars(), max - 1 - tail).collect();
    out.push('…');
    out.extend(end.iter().rev());
    out
}

/// 子菜单里的名字。两头都留，机场的节点名常常只差在最后几个字。
/// 是从网上来的，换行和看不见的字符会把菜单弄乱
fn fit_name(name: &str) -> String {
    fit(&clean(name, usize::MAX), NAME_WIDTH, 9)
}

/// 子菜单里的一句原因：只留一行，截到 40 个汉字宽。菜单会被截屏、旁人看到，网址只留域名；
/// 完整的到窗口里看，排错要用。“仍在用原来的”不用说，菜单里看得到在跑哪份
fn brief(e: &str) -> String {
    let line = hide_urls(&headline(cause(e)));
    take(line.chars(), 80).collect()
}

/// 流量现在怎么走
fn way(s: &Status) -> String {
    let mut on = Vec::new();
    if s.running && s.tun {
        on.push("TUN");
    }
    if proxy_works(s) {
        on.push(tr!("系统代理", "System proxy"));
    }
    match (s.running, on.is_empty()) {
        (false, _) => tr!("未运行", "Not running").into(),
        (_, true) => tr!("运行中", "Running").into(),
        _ => on.join(" + "),
    }
}

/// 出了什么事（主菜单里的一行，空 = 没事）和原因（在它的子菜单里，可能没有）。
/// 只说一件，要紧的先说。`failed` 是刚才那次菜单动作为什么没成
fn trouble(s: &Status, failed: Option<&str>) -> (&'static str, String) {
    // 内核在跑但上一次应用失败（如后台重启中转失败），或系统代理设不回去：不能只显示“运行中”
    let error = s.error.as_ref().or(s.proxy_error.as_ref());
    let (title, why) = if let Some(e) = failed {
        (tr!("上次操作没成", "Last action failed"), e)
    } else if let Some(e) = error {
        (tr!("有错误", "Something is wrong"), e.as_str())
    } else if !s.running && s.active.is_none() {
        (tr!("请先添加订阅", "Add a subscription first"), "")
    } else if let Some(e) = &s.backup_error {
        // 后台定时做的事：窗口可能好几天不开
        (tr!("备份没存成", "Backup was not saved"), e.as_str())
    } else if let Some(e) = &s.webdav_error {
        (tr!("备份没传成", "Backup was not uploaded"), e.as_str())
    } else {
        ("", "")
    };
    (title, brief(why))
}

/// “订阅”那一项，带上现在用的是哪份
fn sub_title(name: &str) -> String {
    match name {
        "" => tr!("订阅", "Subscriptions").into(),
        name => fit(
            &trf!("订阅 · {name}", "Subscription · {name}"),
            menu_width(),
            0,
        ),
    }
}

/// 有哪些新版本，空 = 没有
fn update_text(updates: &[(String, String)]) -> String {
    let all: Vec<String> = updates.iter().map(|(n, v)| format!("{n} {v}")).collect();
    all.join(tr!("、", ", "))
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
    let head = format!("CantaBox · {}", way(s));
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

/// 成了给出要紧的结果，写在通知正文里；没有就是空的
type Action = Box<dyn FnOnce(&Engine) -> Result<String, String> + Send>;

/// 菜单和热键做的事
enum Did {
    Proxy(bool),
    Tun(bool),
    Mode(String),
    Sub,
    Node,
    Update,
    CloseAll,
    CopyEnv,
    Uninstall,
}

/// 做完的系统通知：标题说做了什么，正文是要紧的结果或没成的原因
fn said(did: &Did, r: &Result<String, String>) -> (&'static str, String) {
    let (ok, failed) = match did {
        Did::Proxy(true) => (
            tr!("已开启系统代理", "System proxy turned on"),
            tr!("没能开启系统代理", "Could not turn on the system proxy"),
        ),
        Did::Proxy(false) => (
            tr!("已关闭系统代理", "System proxy turned off"),
            tr!("没能关闭系统代理", "Could not turn off the system proxy"),
        ),
        Did::Tun(true) => (
            tr!("已开启 TUN", "TUN turned on"),
            tr!("没能开启 TUN", "Could not turn on TUN"),
        ),
        Did::Tun(false) => (
            tr!("已关闭 TUN", "TUN turned off"),
            tr!("没能关闭 TUN", "Could not turn off TUN"),
        ),
        Did::Mode(mode) => (
            match mode.as_str() {
                "rule" => tr!("已切到规则模式", "Switched to rule mode"),
                "global" => tr!("已切到全局模式", "Switched to global mode"),
                _ => tr!("已切到直连模式", "Switched to direct mode"),
            },
            tr!("没能切换模式", "Could not switch the mode"),
        ),
        Did::Sub => (
            tr!("已切换订阅", "Subscription switched"),
            tr!("没能切换订阅", "Could not switch the subscription"),
        ),
        Did::Node => (
            tr!("已切换节点", "Node switched"),
            tr!("没能切换节点", "Could not switch the node"),
        ),
        Did::Update => (
            tr!("已更新订阅", "Subscription updated"),
            tr!("没能更新订阅", "Could not update the subscription"),
        ),
        Did::CloseAll => (
            tr!("已断开全部连接", "All connections closed"),
            tr!("没能断开全部连接", "Could not close all connections"),
        ),
        Did::CopyEnv => (
            tr!("已复制代理环境变量", "Proxy environment variables copied"),
            tr!(
                "没能复制代理环境变量",
                "Could not copy the proxy environment variables"
            ),
        ),
        Did::Uninstall => (
            tr!("已卸载 TUN 服务", "TUN service uninstalled"),
            tr!("没能卸载 TUN 服务", "Could not uninstall the TUN service"),
        ),
    };
    match r {
        Ok(result) => (ok, result.clone()),
        Err(e) => (failed, headline(cause(e))),
    }
}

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

/// 开关拨了、模式换了之后，现在实际怎么样
fn effect(running: bool, node: Option<&str>) -> String {
    match node {
        _ if !running => tr!(
            "内核未运行，启动后生效",
            "The core is not running; this takes effect once it starts"
        )
        .into(),
        Some(node) => trf!("现在走：{node}", "Now using: {node}"),
        None => String::new(),
    }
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
                eprintln!("cantabox-gui: 启动内核失败: {}", hide_urls(&err));
            }
            // 走到这里就算新版起来了。内核没起来不算：多半是订阅的事，换回旧版也一样
            if upgraded.upgraded {
                std::thread::spawn(move || crate::update::upgrade::settle(&data));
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
                if let Err(err) = &r {
                    eprintln!("cantabox-gui: {}", hide_urls(err));
                }
                FAILED.set(&r, Instant::now());
                refresh(&e, &w);
                if going.last() {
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
            let f = move |e: &Engine| {
                e.set_tun(on)?;
                Ok(effect(!on || e.api().is_some(), None))
            };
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
        let all = ["tray-off", "tray-proxy", "tray-tun"];
        // macOS 的两套各配一种菜单栏
        let white = MAC_ICONS.map(|name| format!("{name}-white"));
        let black = MAC_ICONS.map(|name| format!("{name}-black"));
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

    const MAC_ICONS: [&str; 3] = ["tray-mac-off", "tray-mac-proxy", "tray-mac-tun"];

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
        for state in ["off", "proxy", "tun"] {
            let mac = edges(&format!("tray-mac-{state}-white"));
            assert_eq!(edges(&format!("tray-{state}")), mac, "{state}");
        }
    }

    fn st(running: bool, error: Option<&str>, active: Option<&str>) -> crate::engine::Status {
        crate::engine::Status {
            running,
            error: error.map(Into::into),
            bad_config: false,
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
            scripts: vec![],
            applied: 0,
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
            download: None,
            geo_at: None,
            node_sort: "default".into(),
            auto_test_min: 0,
            hotkeys: Default::default(),
            hotkey_errors: Default::default(),
        }
    }

    /// 只说一件，要紧的先说
    #[test]
    fn trouble_cases() {
        let t = |s: &Status, failed: Option<&str>| {
            let (title, why) = trouble(s, failed);
            (title.to_string(), why)
        };
        let is = |title: &str, why: &str| (title.to_string(), why.to_string());
        let ran = |error| st(true, error, Some("a"));
        let stopped = |error| st(false, error, Some("a"));
        assert_eq!(t(&ran(None), None), is("", ""));
        assert_eq!(t(&stopped(None), None), is("", ""), "看图标就知道没在跑");
        assert_eq!(t(&st(false, None, None), None), is("请先添加订阅", ""));
        // 内核在跑但上一次应用失败（如中转起不来）：不能只显示“运行中”
        let e = Some("中转没起来\n第二行");
        assert_eq!(t(&ran(e), None), is("有错误", "中转没起来"));
        assert_eq!(t(&stopped(e), None), is("有错误", "中转没起来"));
        // 系统代理被别的程序改掉、已经停手：开关看着是开的，要说出来
        let mut fought = ran(None);
        fought.proxy_error = Some("已停手".into());
        assert_eq!(t(&fought, None), is("有错误", "已停手"));
        // 刚才那次菜单动作没成：比原来就有的错误先说
        assert_eq!(
            t(&ran(e), Some("找不到 xclip")),
            is("上次操作没成", "找不到 xclip")
        );
        // 定时备份在后台做，窗口可能好几天不开：托盘里要看得到没存成
        let mut s = ran(None);
        s.webdav_error = Some("空间不够".into());
        assert_eq!(t(&s, None), is("备份没传成", "空间不够"));
        s.backup_error = Some("磁盘满".into());
        assert_eq!(t(&s, None), is("备份没存成", "磁盘满"));
        s.error = Some("中转没起来".into());
        assert_eq!(t(&s, None), is("有错误", "中转没起来"));
    }

    #[test]
    fn brief_cases() {
        // 内核自检的输出头一行是时间戳，要挑出原因；“仍在用原来的”不用说，菜单里看得到在跑哪份
        let check = "配置自检失败：time=\"T\" level=info msg=\"Start\"\n\
                     time=\"T\" level=error msg=\"proxy [没有的组] not found\"";
        for prefix in [
            "",
            "没有切换，仍在用原来的订阅。原因：",
            "The update has an error; still using the old one. Reason: ",
        ] {
            assert_eq!(
                brief(&format!("{prefix}{check}")),
                "配置自检失败：proxy [没有的组] not found"
            );
        }
        // 菜单会被截屏、旁人看到，网址只留域名
        let text = brief(RULE_SET);
        assert!(
            text.contains(r#"Get "r.example": EOF"#) && !text.contains("SECRET"),
            "{text}"
        );
        // 按宽度截：英文字窄，多放得下一倍
        for (e, chars) in [("长", 40), ("x", 80), ("长x", 53)] {
            assert_eq!(brief(&e.repeat(100)).chars().count(), chars, "{e}");
        }
    }

    fn width(s: &str) -> usize {
        s.chars().map(columns).sum()
    }

    /// 系统菜单的宽度就是最长那一项：主菜单里会变的那几行都不能比固定的那几项宽
    #[test]
    fn the_menu_does_not_get_wider() {
        let lines = [
            sub_title("一个名字特别长的机场订阅"),
            sub_title(&"x".repeat(100)),
            sub_title(""),
        ];
        for line in lines {
            assert!(width(&line) <= menu_width(), "{line}");
        }
        assert_eq!(sub_title("机场"), "订阅 · 机场");
        assert_eq!(
            sub_title("一个名字特别长"),
            if cfg!(windows) {
                "订阅 · 一个名字特别长"
            } else {
                "订阅 · 一个名字…"
            }
        );
        assert_eq!(sub_title(""), "订阅");
        let ran = || st(true, None, Some("a"));
        let mut broken = [ran(), ran(), ran(), st(false, None, None)];
        broken[0].error = Some("x".into());
        broken[1].backup_error = Some("x".into());
        broken[2].webdav_error = Some("x".into());
        for s in &broken {
            for failed in [None, Some("x")] {
                let title = trouble(s, failed).0;
                assert!((1..=menu_width()).contains(&width(title)), "{title}");
            }
        }
    }

    /// 子菜单里的名字也有上限，两头都留：机场的节点名常常只差在最后几个字
    #[test]
    fn fit_cases() {
        for text in ["长".repeat(100), "x".repeat(100), "长x🇭🇰".repeat(30)] {
            for (tail, max) in [(0, 16), (9, 28)] {
                let cut = fit(&text, max, tail);
                assert!((max - 2..=max).contains(&width(&cut)), "{cut}");
                assert!(cut.contains('…'), "{cut}");
            }
        }
        // 正好放得下的一个字不动
        for text in ["长".repeat(8), "x".repeat(16), String::new()] {
            assert_eq!(fit(&text, 16, 9), text);
        }
        let node = |n: u32| fit_name(&format!("香港 IEPL 专线 · 流媒体解锁 · 倍率 1.5x 0{n}"));
        assert_eq!(node(1), "香港 IEPL 专线 · … 1.5x 01");
        assert_ne!(node(1), node(2));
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

    #[test]
    fn what_a_notification_says() {
        use Did::*;
        let mode = |m: &str| Mode(m.into());
        for (did, ok, failed) in [
            (Proxy(true), "已开启系统代理", "没能开启系统代理"),
            (Proxy(false), "已关闭系统代理", "没能关闭系统代理"),
            (Tun(true), "已开启 TUN", "没能开启 TUN"),
            (Tun(false), "已关闭 TUN", "没能关闭 TUN"),
            (mode("rule"), "已切到规则模式", "没能切换模式"),
            (mode("global"), "已切到全局模式", "没能切换模式"),
            (mode("direct"), "已切到直连模式", "没能切换模式"),
            (Sub, "已切换订阅", "没能切换订阅"),
            (Node, "已切换节点", "没能切换节点"),
            (Update, "已更新订阅", "没能更新订阅"),
            (CloseAll, "已断开全部连接", "没能断开全部连接"),
            (CopyEnv, "已复制代理环境变量", "没能复制代理环境变量"),
            (Uninstall, "已卸载 TUN 服务", "没能卸载 TUN 服务"),
        ] {
            assert_eq!(said(&did, &Ok("结果".into())), (ok, "结果".into()));
            assert_eq!(said(&did, &Ok(String::new())), (ok, String::new()));
            assert_eq!(said(&did, &Err("为什么".into())), (failed, "为什么".into()));
        }
        // 标题说了没切成，正文只要原因；内核的日志挑出要紧的那行
        let e = "没有切换，仍在用原来的订阅。原因：mihomo 配置自检失败：level=info msg=\"Start\"\n\
                 level=error msg=\"proxy [没有的组] not found\"\nfile test failed";
        assert_eq!(
            said(&Sub, &Err(e.into())).1,
            "mihomo 配置自检失败：proxy [没有的组] not found"
        );
    }

    /// sing-box 下不到远程规则集
    const RULE_SET: &str =
        "sing-box 启动失败：FATAL[0010] Get \"http://r.example/SECRET?token=SECRET\": EOF";

    #[test]
    fn effect_cases() {
        for (running, node, want) in [
            (true, Some("香港 01"), "现在走：香港 01"),
            (true, None, ""),
            // 开关存下了，但什么都没变
            (false, None, "内核未运行，启动后生效"),
        ] {
            assert_eq!(effect(running, node), want);
        }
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
        assert_eq!(u(&[("CantaBox", "0.2.0")]), "CantaBox 0.2.0");
        assert_eq!(
            u(&[("CantaBox", "0.2.0"), ("mihomo", "1.20.0")]),
            "CantaBox 0.2.0、mihomo 1.20.0"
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
