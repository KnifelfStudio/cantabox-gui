mod addrule;
mod back;
mod backups;
pub(crate) mod conns;
pub(crate) mod exitip;
mod icons;
pub(crate) mod live;
mod logs;
mod mcp;
// 托盘的菜单和图标复用 `headline`、`icon_state`
pub(crate) mod model;
mod notice;
mod pick;
mod place;
pub(crate) mod probe;
mod proxies;
mod rules;
mod scripts;
mod sets;
mod settings;
mod speed;
mod subs;
mod testpage;
// 托盘的网速复用 `parse`、`speed`
pub(crate) mod traffic;
mod tunnels;
mod updates;

use crate::engine::Status;
use crate::ipc::{Req, Resp, call};
use crate::kernel::Api;
use crate::portable::{self, Touch};
use crate::service::ServiceState;
use model::{
    Delay, Tested, banner, delay_from_history, effective_mode, headline, kind_label, relative_time,
    settle, usage, used_ratio,
};
use notice::Shown;
use proxies::{
    explain_auto, render, render_proxies, stop_node_speed, test_group, test_group_speed, test_node,
    test_node_speed,
};
use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashSet;
use std::error::Error;
use std::io::{BufRead, IsTerminal};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// 只在 UI 线程上用。模型建一次、原地更新
#[derive(Default)]
struct State {
    subs: Rc<VecModel<crate::SubRow>>,
    groups: Rc<VecModel<crate::GroupRow>>,
    icons: icons::Icons,
    nodes: Rc<VecModel<crate::Node>>,
    hotkeys: Rc<VecModel<crate::HotkeyRow>>,
    scripts: Rc<VecModel<crate::ScriptRow>>,
    links: Rc<VecModel<crate::LinkRow>>,
    nics: Rc<VecModel<SharedString>>,
    /// 内核的全部节点和组，见 `Api::nodes`
    proxies: Value,
    /// 代理页选中的组
    group: String,
    /// 首页挑的组（见 `kernel::groups::home_group`），和代理页的各记各的
    home_group: String,
    /// 首页打开节点列表时列的那个组，选中时发给它
    listed_group: String,
    delays: Tested,
    testing: bool,
    /// 正在单独测速的节点
    testing_nodes: HashSet<String>,
    /// 节点的下载测速
    speeds: proxies::Speeds,
    /// 正在更新的订阅
    updating: HashSet<SharedString>,
    /// 设置页填的测速地址，空 = 缺省
    test_url: String,
    /// 等着确认的 `clash://` 链接的编号
    import: Option<u64>,
    /// 提示条里说过的覆写错误，和那条提示的编号
    override_told: Option<(subs::Told, u64)>,
    /// 当前订阅，换了就清掉上一份的测速结果和选中组
    active: Option<String>,
    api: Option<Api>,
    mode: String,
    /// TUN 服务的状态：决定开 TUN 时提示“等授权”还是“正在切换”
    service: Option<ServiceState>,
}

impl State {
    /// 刚测过的用测的结果，否则看内核历史（见 `model::settle`）
    fn delay_of(&self, name: &str, proxy: &Value) -> Delay {
        let tested = self.delays.get(name).map(|(d, _)| *d);
        tested.unwrap_or_else(|| delay_from_history(proxy))
    }
}

/// 原地更新模型：整个换掉会让列表滚回顶部，行数变了也只在末尾增删
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    while model.row_count() > new.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, v) in new.into_iter().enumerate() {
        if i >= model.row_count() {
            model.push(v);
        } else if model.row_data(i).as_ref() != Some(&v) {
            model.set_row_data(i, v);
        }
    }
}

#[derive(Clone)]
struct Link {
    dir: PathBuf,
    token: String,
}

impl Link {
    fn call(&self, r: Req) -> Result<Resp, String> {
        call(&self.dir, &self.token, &r)
    }
}

/// 从状态里取内核控制接口
fn api_of(st: &Status) -> Option<Api> {
    let port = st.controller.rsplit_once(':')?.1.parse().ok()?;
    st.running.then(|| Api {
        port,
        secret: st.secret.clone(),
    })
}

/// 后台线程取回来的一次快照
struct Snapshot {
    status: Status,
    subs: Vec<crate::SubRow>,
    proxies: Value,
    /// 开始读 `proxies` 的时刻
    read_at: Instant,
    sets: Vec<crate::SetRow>,
    /// 局域网里的设备该填的地址，没开是空。见 `model::lan_hint`
    lan: (String, String),
    /// “局域网网卡”可选的几块和现在显示哪块，不能作为旁路由的平台是空的。见 `model::gateway_nics`
    nics: (Vec<String>, String),
    /// 定时存下来的备份
    backups: Vec<crate::backup::File>,
}

fn load(l: &Link) -> Result<Snapshot, String> {
    let Resp::Status(status) = l.call(Req::Status)? else {
        return Err(tr!("托盘返回了意外的内容", "Unexpected reply from the tray app").into());
    };
    let Resp::Subs(subs) = l.call(Req::Subs)? else {
        return Err(tr!("托盘返回了意外的内容", "Unexpected reply from the tray app").into());
    };
    let Resp::Backups(backups) = l.call(Req::Backups)? else {
        return Err(tr!("托盘返回了意外的内容", "Unexpected reply from the tray app").into());
    };
    let read_at = Instant::now();
    let nodes = api_of(&status).and_then(|api| api.nodes().ok());
    let (proxies, sets) = nodes.map_or_else(Default::default, |n| (n.proxies, n.sets));
    let now = sets::now();
    let sets = sets::parse(&sets, now);
    // 旁路由在用时（`side`：选定的网卡）局域网入口跟着变
    let router = crate::platform::router_dirs();
    let side =
        (router.is_some() && status.gateway && status.tun).then_some(status.gateway_dev.as_str());
    let singbox = subs
        .iter()
        .any(|m| m.kind == "singbox" && status.active.as_deref() == Some(&m.id));
    // 在后台线程里取：Windows 上要解析计算机名
    let devs = crate::platform::lan_devs();
    let lan = match status.allow_lan {
        true => model::lan_hint(&devs, status.mixed_port, side, singbox),
        false => Default::default(),
    };
    let nics = router.map_or_else(Default::default, |(proc_net, _)| {
        let default = crate::engine::default_lan_nic(&proc_net, &devs);
        model::gateway_nics(&devs, &status.gateway_dev, default.as_deref())
    });
    let mut subs: Vec<_> = subs
        .into_iter()
        .map(|m| (usage(m.used, m.total, m.expire, now), m))
        .map(|(usage, m)| crate::SubRow {
            ratio: used_ratio(m.used, m.total),
            updated: relative_time(m.updated_at, now).into(),
            active: status.active.as_deref() == Some(&m.id),
            usage: usage.text.into(),
            level: usage.level,
            bar: usage.bar,
            error: m.error.as_deref().map(headline).unwrap_or_default().into(),
            busy: false,
            skipped: i32::try_from(m.links.unwrap_or(0)).unwrap_or(i32::MAX),
            ua: m.ua.unwrap_or_default().into(),
            interval: m
                .interval_set
                .map(|h| h.to_string())
                .unwrap_or_default()
                .into(),
            interval_default: i32::try_from(m.interval_h).unwrap_or(i32::MAX),
            host: m.url.into(),
            kind: kind_label(&m.kind).into(),
            name: m.name.into(),
            id: m.id.into(),
        })
        .collect();
    // 当前的放最前，其余照旧
    subs.sort_by_key(|r| !r.active);
    Ok(Snapshot {
        backups,
        lan,
        nics,
        status,
        subs,
        proxies,
        read_at,
        sets,
    })
}

fn apply(w: &crate::MainWindow, v: Result<Snapshot, String>) {
    let b = w.global::<crate::Bridge>();
    let st = v.as_ref().map(|v| &v.status).map_err(String::as_str);
    let (title, detail, retry) = banner(st).unwrap_or_default();
    b.set_banner_title(title.into());
    b.set_banner_detail(detail.into());
    b.set_banner_retry(retry);
    // 连不上托盘：别的内容保持上次的样子
    b.set_offline(v.is_err());
    let rows = v.as_ref().map(|v| &v.subs[..]).unwrap_or_default();
    let (text, detail, action) = model::core_down(st.ok(), rows);
    b.set_down_text(text.into());
    b.set_down_detail(detail.into());
    b.set_down_action(action);
    let Ok(mut v) = v else {
        return;
    };
    let st = v.status;
    let (nodes, direct) = model::exits(&v.proxies);
    b.set_loaded(true);
    b.set_running(st.running);
    b.set_way(model::icon_state(&st));
    b.set_compat(st.compat.clone().unwrap_or_default().into());
    b.set_mode(effective_mode(&st).into());
    b.set_mode_switch(st.mode_switch);
    b.set_system_proxy(st.system_proxy);
    b.set_mixed_port(st.mixed_port.into());
    b.set_http_port(st.http_port.into());
    b.set_socks_port(st.socks_port.into());
    b.set_allow_lan(st.allow_lan);
    b.set_lan_address(v.lan.0.into());
    b.set_lan_copy(v.lan.1.into());
    b.set_gateway(st.gateway);
    let (line, copy, note) = model::gateway_text(&st);
    b.set_gateway_address(line.into());
    b.set_gateway_copy(copy.into());
    b.set_gateway_note(note.into());
    b.set_proxy_guard(st.proxy_guard);
    b.set_proxy_bypass(st.proxy_bypass.join(", ").into());
    b.set_proxy_error(
        st.proxy_error
            .as_deref()
            .map(headline)
            .unwrap_or_default()
            .into(),
    );
    b.set_tun(st.tun);
    scripts::show(&st.scripts);
    let error = |e: &Option<String>| e.as_deref().map(headline).unwrap_or_default();
    b.set_override_error(error(&st.override_error).into());
    backups::show(&b, &st, &v.backups);
    updates::show_updates(&b, &st);
    b.set_theme(st.theme.as_str().into());
    b.set_lang(st.lang.as_str().into());
    crate::i18n::set(&st.lang);
    crate::i18n::select_ui();
    b.set_test_url(st.test_url.as_str().into());
    b.set_silent_start(st.silent_start);
    b.set_close_on_switch(st.close_on_switch);
    b.set_tray_speed(st.tray_speed);
    b.set_tray_inline_modes(st.tray_inline_modes);
    b.set_tray_inline_groups(st.tray_inline_groups);
    b.set_node_sort(st.node_sort.as_str().into());
    // 旧托盘的应答里没有这个字段
    let udp = match st.leftover_udp.as_str() {
        "" => "reject",
        choice => choice,
    };
    b.set_leftover_udp(udp.into());
    b.set_auto_test(i32::try_from(st.auto_test_min).unwrap_or(0));
    let rows = model::hotkey_rows(&st.hotkeys, &st.hotkey_errors, std::env::consts::OS);
    STATE.with_borrow(|s| sync(&s.hotkeys, rows));
    let (nics, shown) = v.nics;
    let now = model::shown_nic(
        &b.get_gateway_nic(),
        &b.get_gateway_applied_nic(),
        &shown,
        &nics,
    );
    // 原地改：整个换掉的话下拉框会改回第一项
    STATE.with_borrow(|s| sync(&s.nics, nics.into_iter().map(Into::into).collect()));
    b.set_gateway_nic(now.into());
    b.set_gateway_applied_nic(shown.into());
    let (title, note, level, removable) = model::service_text(st.service);
    b.set_service_title(title.into());
    b.set_service_note(note.into());
    b.set_service_level(level);
    b.set_service_removable(removable);
    b.set_service_outdated(st.service == ServiceState::Outdated);
    STATE.with_borrow_mut(|s| {
        if s.active != st.active {
            s.active = st.active.clone();
            s.delays.clear();
            s.testing_nodes.clear();
            s.speeds.clear();
            sets::reset();
            s.group.clear();
            s.home_group.clear();
            // 刚做完的事在这之后才给提示（见 `reload`），清不到它
            notice::sub_changed(w);
        }
        s.api = api_of(&st);
        s.icons.port = st.mixed_port;
        s.icons.px = (20.0 * w.window().scale_factor()).round() as u32;
        s.mode = effective_mode(&st).into();
        s.service = Some(st.service);
        s.test_url = st.test_url.clone();
        exitip::status(w, &st, &s.mode, &v.proxies);
        s.proxies = v.proxies;
        settle(&mut s.delays, &s.proxies, v.read_at);
        sets::show(sets::NODES, v.sets);
        for row in &mut v.subs {
            row.busy = s.updating.contains(&row.id);
        }
        let active = v.subs.iter().find(|r| r.active);
        b.set_active_sub(active.cloned().unwrap_or_default());
        sync(&s.subs, v.subs);
        render(&b, s);
    });
    // sing-box 订阅不过覆写，加不了规则
    let kind = b.get_active_sub().kind;
    b.set_can_add_rules(!kind.is_empty() && kind != kind_label("singbox"));
    subs::show_import(w, st.import.clone());
    subs::override_error(w, &st);
    testpage::status(w, &st);
    let relay = st.relay.clone().map(|(port, secret)| Api { port, secret });
    live::status(w, api_of(&st), relay);
    live::exits(w, &nodes, direct);
    live::applied(w, st.applied);
    b.set_applied(i32::try_from(st.applied).unwrap_or(i32::MAX));
}

/// 要装服务时，绿色版先问一句
fn set_tun(w: &slint::Weak<crate::MainWindow>, l: &Link, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let service = STATE.with_borrow(|s| s.service);
    // 还没问到服务的状态时也问：宁可多问一次
    if !on || service.is_some_and(|s| !s.needs_install()) {
        return switch_tun(w, l, on);
    }
    let (w, l) = (w.clone(), l.clone());
    portable::ask(&ui, Touch::Tun, move || switch_tun(&w, &l, on));
}

/// 开关 TUN 单独处理：可能一直停在系统授权框上，期间开关要禁用，定时刷新不能把提示清掉
fn switch_tun(w: &slint::Weak<crate::MainWindow>, l: &Link, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if !b.get_tun_pending().is_empty() {
        return;
    }
    let ready = STATE.with_borrow(|s| s.service == Some(ServiceState::Ready));
    let pending = if on && !ready {
        tr!("等待管理员授权…", "Waiting for administrator approval…")
    } else {
        tr!("正在切换…", "Switching…")
    };
    b.set_tun_pending(pending.into());
    let ok = if on {
        tr!("已开启 TUN", "TUN turned on")
    } else {
        tr!("已关闭 TUN", "TUN turned off")
    };
    act_then(w, l, Req::SetTun(on), pending, ok, |b| {
        b.set_tun_pending("".into());
    });
}

/// 内核重启后端口和密钥会变：读断了就重新问托盘要
fn watch_traffic(w: slint::Weak<crate::MainWindow>, l: Link) {
    std::thread::spawn(move || {
        let mut samples = traffic::Samples::default();
        loop {
            if let Ok(Resp::Status(st)) = l.call(Req::Status)
                && let Some(api) = api_of(&st)
                && let Ok(stream) = api.traffic()
            {
                for line in stream.lines().map_while(Result::ok) {
                    let Some((up, down)) = traffic::parse(&line) else {
                        continue;
                    };
                    samples.push(up, down);
                    if show_traffic(&w, &samples, up, down).is_err() {
                        return;
                    }
                }
            }
            samples.clear();
            if show_traffic(&w, &samples, 0, 0).is_err() {
                return; // 事件循环没了
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// 字符串在后台算好，UI 线程只写属性
fn show_traffic(
    w: &slint::Weak<crate::MainWindow>,
    samples: &traffic::Samples,
    up: u64,
    down: u64,
) -> Result<(), slint::EventLoopError> {
    let top = samples.ceiling();
    let (down_line, down_area, up_line) = samples.paths(top);
    let (down_value, down_unit) = traffic::speed(down);
    let (up_value, up_unit) = traffic::speed(up);
    let (axis_top, axis_mid) = (traffic::axis_label(top), traffic::axis_label(top / 2));
    let w = w.clone();
    slint::invoke_from_event_loop(move || {
        let Some(w) = w.upgrade() else { return };
        let b = w.global::<crate::Bridge>();
        b.set_down_value(down_value.into());
        b.set_down_unit(down_unit.into());
        b.set_up_value(up_value.into());
        b.set_up_unit(up_unit.into());
        b.set_axis_top(axis_top.into());
        b.set_axis_mid(axis_mid.into());
        b.set_down_line(down_line.into());
        b.set_down_area(down_area.into());
        b.set_up_line(up_line.into());
    })
}

/// 套接字调用都放后台线程，结果回到 UI 线程再写属性（Slint 的模型不是 Send）。
/// `then` 在新状态写上之后跑：一件事的结果和它改出来的样子同时出现
fn reload(
    w: &slint::Weak<crate::MainWindow>,
    l: &Link,
    then: impl FnOnce(&crate::MainWindow) + Send + 'static,
) {
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let v = load(&l);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let downloading = v.as_ref().is_ok_and(|v| v.status.download.is_some());
            apply(&ui, v);
            if downloading {
                updates::follow_download(&w, &l, Duration::ZERO);
            }
            then(&ui);
        });
    });
}

/// `busy` 是进行中的提示，很快的操作给空串；`ok` 是成功的提示，空 = 成了不用说（开关自己动了就是反馈）
fn act(
    w: &slint::Weak<crate::MainWindow>,
    l: &Link,
    req: Req,
    busy: &'static str,
    ok: &'static str,
) {
    act_then(w, l, req, busy, ok, |_| ());
}

/// 同 `act`；`then` 用来清掉“进行中”的标记，成没成、连不连得上托盘都会跑
fn act_then(
    w: &slint::Weak<crate::MainWindow>,
    l: &Link,
    req: Req,
    busy: &'static str,
    ok: &'static str,
    then: impl FnOnce(&crate::Bridge<'_>) + Send + 'static,
) {
    let Some(ui) = w.upgrade() else { return };
    let id = notice::begin(&ui, busy);
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let result = match l.call(req) {
            Ok(Resp::Err(e)) | Err(e) => Some(Shown::error(headline(&e))),
            Ok(_) if ok.is_empty() => None,
            Ok(_) => Some(Shown::ok(ok)),
        };
        reload(&w, &l, move |w| {
            then(&w.global::<crate::Bridge>());
            notice::end(w, id, result);
        });
    });
}

/// 后台问托盘要一样东西，回 UI 线程处理
fn ask(
    w: &slint::Weak<crate::MainWindow>,
    l: &Link,
    req: Req,
    done: impl FnOnce(&crate::MainWindow, Result<Resp, String>) + Send + 'static,
) {
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let resp = match l.call(req) {
            Ok(Resp::Err(e)) => Err(e),
            r => r,
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = w.upgrade() {
                done(&w, resp);
            }
        });
    });
}

/// 首页的两个下拉。组只换首页看的那个；节点切到首页显示的组上
fn wire_home(w: &crate::MainWindow, l: &Link) {
    let b = w.global::<crate::Bridge>();
    let wk = w.as_weak();
    b.on_pick_home_group(move |name| {
        let Some(w) = wk.upgrade() else { return };
        STATE.with_borrow_mut(|s| {
            s.home_group = name.to_string();
            render(&w.global::<crate::Bridge>(), s);
        });
    });
    let (wk, l) = (w.as_weak(), l.clone());
    b.on_select_home_node(move |name| {
        // 不在这时重算：列表开着时换了模式，算出来的是另一个组
        let req = Req::Select {
            group: STATE.with_borrow(|s| s.listed_group.clone()),
            name: name.to_string(),
        };
        act(&wk, &l, req, "", tr!("已切换节点", "Node switched"));
    });
}

/// 窗口已经开着时又要开窗：托盘往标准输入写一行（见 `tray::WindowHandle`），我们到前台并马上刷新
fn come_forward_when_told(w: slint::Weak<crate::MainWindow>, l: Link) {
    use slint::winit_030::WinitWindowAccessor;
    // 从终端直接 `cargo run -- ui` 时不读：在后台读终端会被系统停住
    if std::io::stdin().is_terminal() {
        return;
    }
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            if line.is_err() {
                return;
            }
            let _ = w.upgrade_in_event_loop(|w| {
                w.window().with_winit_window(|w| {
                    // 最小化着的时候 `focus_window` 什么都不做
                    w.set_minimized(false);
                    w.focus_window();
                });
            });
            reload(&w, &l, |_| ());
        }
    });
}

/// 汉字的备用字体先用 `platform::HAN_FONTS`，系统挑的排后面。建好窗口之后、画第一帧之前调
fn prefer_han_fonts() {
    use slint::fontique_012::{fontique, shared_collection};
    let mut fonts = shared_collection();
    let key = fontique::FallbackKey::new(fontique::Script::from_bytes(*b"Hani"), None);
    let ours = crate::platform::HAN_FONTS.iter();
    let mut families: Vec<_> = ours.filter_map(|name| fonts.family_id(name)).collect();
    if families.is_empty() {
        return;
    }
    families.extend(fonts.fallback_families(key));
    fonts.set_fallbacks(key, families.into_iter());
}

/// 窗口进程：关窗后事件循环退出，进程随之退出。
pub fn run() -> Result<(), Box<dyn Error>> {
    // 软件渲染比 femtovg 省约 70 MB（phase1 报告实测）；SLINT_BACKEND 可覆盖（没指定的由 `select` 去读它）
    let mut backend = slint::BackendSelector::new();
    if std::env::var_os("SLINT_BACKEND").is_none() {
        backend = backend
            .backend_name("winit".into())
            .renderer_name("software".into());
    }
    crate::platform::macos::regular_app(backend).select()?;
    let dir = crate::store::data_dir();
    let store = crate::store::Store::new(dir.clone())?;
    // 主题和语言直接读设置文件：等托盘应答的话会先闪一下暗色中文
    let settings = store.load_settings();
    crate::i18n::set(&settings.lang);
    let link = Link {
        token: store.token()?,
        dir,
    };
    let w = crate::MainWindow::new()?;
    prefer_han_fonts();
    crate::i18n::select_ui();
    STATE.with_borrow_mut(|s| s.icons.dir = Some(link.dir.join("icons")));
    let bridge = w.global::<crate::Bridge>();
    answer_system_light(&w);
    bridge.set_theme(settings.theme.into());
    bridge.set_lang(settings.lang.into());
    bridge.set_node_sort(settings.node_sort.into());
    bridge.set_data_dir(link.dir.display().to_string().into());
    bridge.set_app_version(env!("CARGO_PKG_VERSION").into());
    bridge.set_mono_font(crate::platform::MONO_FONT.into());
    bridge.set_speed_in_title(crate::platform::SPEED_IN_TITLE);
    bridge.set_router(crate::platform::router_dirs().is_some());
    bridge.set_app_menu(crate::platform::APP_MENU);
    bridge.set_calm(crate::platform::reduce_motion());
    bridge.set_portable(portable::on());
    bridge.set_store_shown(crate::platform::STORE_APPS);
    STATE.with_borrow(|s| {
        bridge.set_subs(ModelRc::from(s.subs.clone()));
        bridge.set_groups(ModelRc::from(s.groups.clone()));
        bridge.set_nodes(ModelRc::from(s.nodes.clone()));
        bridge.set_hotkeys(ModelRc::from(s.hotkeys.clone()));
        bridge.set_gateway_nics(ModelRc::from(s.nics.clone()));
    });
    let wk = w.as_weak();
    macro_rules! hook {
        ($on:ident, |$($a:ident),*| $req:expr, $ok:expr) => {{
            let (wk, l) = (wk.clone(), link.clone());
            w.global::<crate::Bridge>()
                .$on(move |$($a),*| act(&wk, &l, $req, "", $ok));
        }};
    }
    hook!(
        on_remove_sub,
        |id| Req::RemoveSub(id.to_string()),
        tr!("已删除", "Deleted")
    );
    hook!(
        on_set_mode,
        |m| Req::SetMode(m.to_string()),
        tr!("已切换模式", "Mode switched")
    );
    hook!(
        on_set_leftover_udp,
        |c| Req::SetLeftoverUdp(c.to_string()),
        tr!("已应用", "Applied")
    );
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_set_system_proxy(move |on| {
            let ok = if on {
                tr!("已开启系统代理", "System proxy turned on")
            } else {
                tr!("已关闭系统代理", "System proxy turned off")
            };
            // macOS 上每个网络服务都要起几次外部命令，不是一下就好
            let busy = tr!("正在设置系统代理…", "Setting the system proxy…");
            act(&wk, &l, Req::SetSystemProxy(on), busy, ok);
        });
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_set_tun(move |on| set_tun(&wk, &l, on));
    }
    {
        let wk = wk.clone();
        bridge.on_pick_group(move |name| {
            let Some(w) = wk.upgrade() else { return };
            STATE.with_borrow_mut(|s| {
                s.group = name.to_string();
                render_proxies(&w.global::<crate::Bridge>(), s);
            });
        });
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_select_node(move |name| {
            let req = Req::Select {
                group: STATE.with_borrow(|s| s.group.clone()),
                name: name.to_string(),
            };
            act(&wk, &l, req, "", tr!("已切换节点", "Node switched"));
        });
    }
    wire_home(&w, &link);
    {
        let wk = wk.clone();
        bridge.on_test_group(move || test_group(&wk));
    }
    {
        let wk = wk.clone();
        bridge.on_test_node(move |name| test_node(&wk, name.into()));
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_test_group_speed(move || test_group_speed(&wk, &l));
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_test_node_speed(move |name| test_node_speed(&wk, &l, name.into()));
    }
    {
        let wk = wk.clone();
        bridge.on_stop_node_speed(move || stop_node_speed(&wk));
    }
    {
        let wk = wk.clone();
        bridge.on_explain_auto(move || explain_auto(&wk));
    }
    {
        let wk = wk.clone();
        bridge.on_nodes_filtered(move || {
            let Some(w) = wk.upgrade() else { return };
            STATE.with_borrow_mut(|s| render_proxies(&w.global::<crate::Bridge>(), s));
        });
    }
    {
        // 先在界面上生效，再让托盘记下
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_set_node_sort(move |sort| {
            if let Some(w) = wk.upgrade() {
                let b = w.global::<crate::Bridge>();
                b.set_node_sort(sort.clone());
                STATE.with_borrow_mut(|s| render_proxies(&b, s));
            }
            act(&wk, &l, Req::SetNodeSort(sort.into()), "", "");
        });
    }
    notice::wire(&w, &link);
    live::wire(&w, &link);
    addrule::wire(&w, &link);
    sets::wire(&w, &link);
    settings::wire(&w, &link);
    scripts::wire(&w, &link);
    backups::wire(&w, &link);
    subs::wire(&w, &link);
    testpage::wire(&w, &link);
    tunnels::wire(&w, &link);
    mcp::wire(&w, &link);
    exitip::wire(&w);
    pick::wire(&w);
    reload(&wk, &link, |_| ());
    updates::check_app(&wk, &link);
    watch_traffic(wk.clone(), link.clone());
    let timer = slint::Timer::default();
    {
        let (wk, l) = (wk.clone(), link.clone());
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(5),
            move || {
                reload(&wk, &l, |_| ());
                // 托盘退出时直接杀掉窗口，等不到关窗那一次
                if let Some(w) = wk.upgrade() {
                    place::keep(&w, &l.dir);
                }
            },
        );
    }
    place::restore(&w, &link.dir);
    place::check_when_shown(&w);
    {
        let (wk, l) = (wk.clone(), link.clone());
        w.window().on_close_requested(move || {
            if let Some(w) = wk.upgrade() {
                place::keep(&w, &l.dir);
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_close_window(move || {
            if let Some(w) = wk.upgrade() {
                place::keep(&w, &l.dir);
                // 最后一个窗口没了，事件循环跟着结束
                let _ = w.hide();
            }
        });
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        come_forward_when_told(wk, l);
    }
    // 窗口和托盘是同一个应用的两个进程，系统把链接交给哪个不一定
    {
        let l = link.clone();
        crate::platform::macos::on_open_url(move |url| {
            let l = l.clone();
            // 托盘收到后会让我们到前台
            std::thread::spawn(move || {
                let _ = l.call(Req::OpenLink(crate::store::Secret(url)));
            });
        });
    }
    bridge.on_theme_applied(|theme| crate::platform::macos::set_chrome(&theme));
    // 启动时的那次要等事件循环起来（winit 之后才认外观设置）
    {
        let wk = wk.clone();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(w) = wk.upgrade() {
                crate::platform::macos::set_chrome(&w.global::<crate::Bridge>().get_theme());
            }
        });
    }
    w.run()?;
    Ok(())
}

/// 界面问“系统是不是亮色”时从 Slint 自己那份读：三个平台都由它跟着系统更新（Linux 走桌面门户，winit 问不到），
/// 问不出来是 `Unknown`，当暗色。要在选“跟随系统”之前接上：没接上时问过的那次不会再重算
// ponytail: 公开接口里没有，用的是生成代码用的那套，升 Slint 小版本时可能编译不过（Cargo.toml 里锁着 ~1.19.1）
fn answer_system_light(w: &crate::MainWindow) {
    use slint::private_unstable_api::re_exports::{ColorScheme, WindowInner};
    let slint = WindowInner::from_pub(w.window()).context().clone();
    w.global::<crate::Bridge>()
        .on_system_light(move || slint.color_scheme(None) == ColorScheme::Light);
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{EventLoopProxy, Key, Platform, WindowAdapter, WindowEvent};
    use slint::private_unstable_api::re_exports;
    use std::cell::Cell;
    use std::sync::Mutex;

    type Job = Box<dyn FnOnce() + Send>;
    /// 后台线程投给界面线程的活
    static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());

    struct Queue;
    impl EventLoopProxy for Queue {
        fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
            Ok(())
        }
        fn invoke_from_event_loop(&self, job: Job) -> Result<(), slint::EventLoopError> {
            JOBS.lock().unwrap().push(job);
            Ok(())
        }
    }

    struct Memory {
        window: Rc<MinimalSoftwareWindow>,
        clock: Rc<Cell<Duration>>,
        clipboard: Rc<RefCell<String>>,
        queue: Cell<Option<Queue>>,
    }
    impl Platform for Memory {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.window.clone())
        }
        fn duration_since_start(&self) -> Duration {
            self.clock.get()
        }
        fn set_clipboard_text(&self, text: &str, _: slint::platform::Clipboard) {
            self.clipboard.replace(text.into());
        }
        fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
            self.queue.take().map(|q| Box::new(q) as _)
        }
    }

    /// 真的界面，画在内存里，大小是窗口的最小尺寸
    pub(super) struct Screen {
        pub w: crate::MainWindow,
        clock: Rc<Cell<Duration>>,
        /// 假的剪贴板
        pub clipboard: Rc<RefCell<String>>,
    }

    impl Screen {
        /// 四个字节一个像素，一行接一行
        pub fn shot(&self) -> Vec<u8> {
            self.w.window().take_snapshot().unwrap().as_bytes().to_vec()
        }

        /// 这几行里画到最右边的那一列。底色取第一行最右那个点
        pub fn right_edge(&self, rows: std::ops::Range<usize>) -> Option<usize> {
            let (shot, width) = (self.shot(), self.w.window().size().width as usize);
            let px = |x: usize, y: usize| &shot[(y * width + x) * 4..][..4];
            let right = |y| (0..width).rfind(|&x| px(x, y) != px(width - 1, 0));
            rows.filter_map(right).max()
        }

        /// 换一种宽得多的字体，代替 Linux 上的缺省字体：Verdana（macOS、Windows 自带）和 DejaVu Sans（Linux）差不多宽。
        /// 只改这个线程的这一个窗口，要在画第一帧之前调
        pub fn wide_font(&self) {
            use slint::fontique_012::{fontique::GenericFamily, shared_collection};
            let mut fonts = shared_collection();
            let mut names = ["Verdana", "DejaVu Sans"].into_iter();
            let id = names.find_map(|name| fonts.family_id(name));
            let id = id.expect("没有宽字体");
            for generic in [GenericFamily::SystemUi, GenericFamily::SansSerif] {
                fonts.set_generic_families(generic, [id].into_iter());
            }
        }

        /// 时钟是假的，不真的等
        pub fn pass(&self, time: Duration) {
            self.clock.set(self.clock.get() + time);
            slint::platform::update_timers_and_animations();
        }

        /// 跑后台投过来的活，直到 `done`
        pub fn until(&self, done: impl Fn() -> bool) {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(20), "等不到");
                let jobs = std::mem::take(&mut *JOBS.lock().unwrap());
                if jobs.is_empty() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                jobs.into_iter().for_each(|job| job());
            }
        }

        /// 等后台投过来下一个活，跑掉它。结果是“什么都没变”、等不到变化时用。
        /// 偶尔会等到前一个测试晚到的活：那次就只是没查到，不会错怪
        pub fn one_job(&self) {
            let waiting = || !JOBS.lock().unwrap().is_empty();
            let start = Instant::now();
            while !waiting() {
                assert!(start.elapsed() < Duration::from_secs(20), "等不到");
                std::thread::sleep(Duration::from_millis(5));
            }
            self.until(|| !waiting());
        }

        fn send(&self, event: WindowEvent) {
            self.w.window().dispatch_event(event);
        }

        pub fn point(&self, x: f32, y: f32) {
            let position = slint::LogicalPosition::new(x, y);
            self.send(WindowEvent::PointerMoved { position });
        }

        pub fn click(&self, x: f32, y: f32) {
            let position = slint::LogicalPosition::new(x, y);
            let button = slint::platform::PointerEventButton::Left;
            self.point(x, y);
            self.send(WindowEvent::PointerPressed { position, button });
            self.send(WindowEvent::PointerReleased { position, button });
        }

        /// 滚轮滚一格。隔够久再滚下一格：紧跟着的几格 Flickable 会直接截走，轮不到里面的控件
        pub fn wheel(&self, x: f32, y: f32, delta_y: f32) {
            let position = slint::LogicalPosition::new(x, y);
            self.send(WindowEvent::PointerScrolled {
                position,
                delta_x: 0.,
                delta_y,
            });
            self.settle();
        }

        /// 打开一页，画过之后按钮才在那里、才能聚焦
        pub fn open(&self, page: i32) {
            self.w.set_page(page);
            self.pass(Duration::ZERO);
            self.shot();
            self.settle();
        }

        /// 等过渡完、`changed` 都跑过
        pub fn settle(&self) {
            self.pass(Duration::from_secs(1));
            self.shot();
        }

        /// 往回走 `n` 个，再按回车。还没有焦点时头一个是最后那个
        pub fn back_and_enter(&self, n: usize) {
            (0..n).for_each(|_| self.press(Key::Backtab));
            self.enter();
        }

        pub fn enter(&self) {
            self.press(Key::Return);
            self.settle();
        }

        /// `change` 前后，画面上从第几行到第几行不一样
        pub fn changed_rows(&self, change: impl FnOnce()) -> Option<(usize, usize)> {
            let before = self.shot();
            change();
            self.settle();
            let after = self.shot();
            let row = 760 * 4;
            let moved = |y: &usize| before[y * row..][..row] != after[y * row..][..row];
            Some(((0..520).find(moved)?, (0..520).rfind(moved)?))
        }

        /// 有焦点的按钮占的地方：(左, 右), (上, 下)。窗口不在前台时焦点框收起来，差的就是它
        pub fn focused_box(&self) -> ((f32, f32), (f32, f32)) {
            // 窗口回到前台时按钮重新得到焦点，页面会再把它滚进视野，有的字体下要挪几像素：先挪完
            self.send(WindowEvent::WindowActiveChanged(false));
            self.shot();
            self.send(WindowEvent::WindowActiveChanged(true));
            self.settle();
            let ringed = self.shot();
            self.send(WindowEvent::WindowActiveChanged(false));
            let bare = self.shot();
            self.send(WindowEvent::WindowActiveChanged(true));
            assert!(self.shot() == ringed, "焦点没回来");
            let pixels = ringed.chunks(4).zip(bare.chunks(4)).enumerate();
            let ring = pixels.filter(|(_, (a, b))| a != b).map(|(i, _)| i);
            let (xs, ys): (Vec<_>, Vec<_>) = ring.map(|i| (i % 760, i / 760)).unzip();
            let span = |v: Vec<usize>| {
                let (min, max) = (v.iter().min(), v.iter().max());
                (*min.expect("没有焦点") as f32, *max.unwrap() as f32)
            };
            (span(xs), span(ys))
        }

        /// 在有焦点的按钮上连点两下，左边、中间各来一次；两下之间界面来得及重画。
        /// 完了问题是关着的，焦点还在这个按钮上。做没做成由调用处看
        pub fn double_click(&self) {
            for part in [0., 0.5] {
                self.point(1., 1.);
                let ((left, right), (top, bottom)) = self.focused_box();
                let (x, y) = (left + 1. + (right - left) * part, (top + bottom) / 2.);
                self.click(x, y);
                self.shot();
                // 够滚动条变完（150 毫秒），不然下面分不清第二下有没有改动画面
                self.pass(Duration::from_millis(200));
                self.point(x, y);
                let asked = self.shot();
                self.click(x, y);
                self.settle();
                // 有的字体下问题多折一行，“取消”挪开了，第二下点在空处：问题还开着，焦点在“取消”上
                if self.shot() == asked {
                    self.enter();
                }
            }
            self.point(1., 1.);
        }

        /// 按一下再松开：一个字符，或 `Key`
        pub fn press(&self, key: impl Into<SharedString> + Clone) {
            self.key(key.clone(), true);
            self.key(key, false);
        }

        fn key(&self, key: impl Into<SharedString>, down: bool) {
            let text = key.into();
            self.send(if down {
                WindowEvent::KeyPressed { text }
            } else {
                WindowEvent::KeyReleased { text }
            });
        }
    }

    /// Slint 的平台按线程各有一份，所以每次用新的线程。但往界面线程投活的通道全进程只有一条，
    /// 只能设一次，投过来也分不清是给谁的：一次只跑一个
    pub(super) fn on_screen<T: Send + 'static>(
        test: impl FnOnce(&Screen) -> T + Send + 'static,
    ) -> T {
        static TURN: Mutex<Option<Queue>> = Mutex::new(Some(Queue));
        let run = move || {
            let mut turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
            JOBS.lock().unwrap().clear();
            let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            let clock = Rc::new(Cell::new(Duration::ZERO));
            let clipboard = Rc::new(RefCell::default());
            slint::platform::set_platform(Box::new(Memory {
                window,
                clock: clock.clone(),
                clipboard: clipboard.clone(),
                queue: Cell::new(turn.take()),
            }))
            .unwrap();
            let w = crate::MainWindow::new().unwrap();
            super::prefer_han_fonts();
            // 建窗口时 Slint 按系统语言选过一次：不管在什么系统上跑都从中文开始
            slint::select_bundled_translation("").unwrap();
            w.window().set_size(slint::PhysicalSize::new(760, 520));
            w.show().unwrap();
            test(&Screen {
                w,
                clock,
                clipboard,
            })
        };
        std::thread::spawn(run)
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))
    }

    /// 订阅页的样子（自绘的、自带的控件都有），给出最后一步。每一步是（选的外观，系统报告的外观）。
    /// 第一步设好就画，不转事件循环，也不等：就是打开窗口的第一帧。后面的是运行中切换，等自带控件的颜色过渡完
    fn drawn(steps: &[(&'static str, re_exports::ColorScheme)]) -> Vec<u8> {
        let steps = steps.to_vec();
        on_screen(move |s| {
            s.w.set_page(2);
            answer_system_light(&s.w);
            let mut last = Vec::new();
            for (i, (theme, system)) in steps.into_iter().enumerate() {
                re_exports::WindowInner::from_pub(s.w.window())
                    .context()
                    .set_color_scheme(system);
                s.w.global::<crate::Bridge>().set_theme(theme.into());
                last = s.shot();
                if i > 0 {
                    s.pass(Duration::from_secs(1));
                    last = s.shot();
                }
            }
            last
        })
    }

    /// 自绘的颜色和自带控件的颜色一起跟着选的走：选定了就不受系统影响，选跟随就和系统一样，
    /// 问不出系统外观时按暗色
    #[test]
    fn theme_follows_the_choice_then_the_system() {
        use re_exports::ColorScheme::{Dark, Light, Unknown};
        let dark = drawn(&[("dark", Dark)]);
        let light = drawn(&[("light", Light)]);
        assert!(dark != light);
        for (steps, want, what) in [
            (&[("dark", Light)][..], &dark, "暗"),
            (&[("dark", Unknown)], &dark, "暗"),
            (&[("light", Dark)], &light, "亮"),
            (&[("light", Unknown)], &light, "亮"),
            (&[("system", Dark)], &dark, "暗"),
            (&[("system", Light)], &light, "亮"),
            (&[("system", Unknown)], &dark, "暗"),
            // 开着窗口时系统切换
            (&[("system", Dark), ("system", Light)], &light, "亮"),
            (&[("system", Light), ("system", Dark)], &dark, "暗"),
            (&[("dark", Dark), ("dark", Light)], &dark, "暗"),
            (&[("light", Light), ("light", Dark)], &light, "亮"),
            // 开着窗口时改选择
            (&[("dark", Light), ("system", Light)], &light, "亮"),
            (&[("light", Dark), ("system", Dark)], &dark, "暗"),
            (&[("system", Light), ("dark", Light)], &dark, "暗"),
        ] {
            assert!(drawn(steps) == *want, "{steps:?}：应该是{what}的");
        }
    }

    /// 画面的一块：(左, 右), (上, 下)
    type Area = ((usize, usize), (usize, usize));
    const SIDE: Area = ((0, 176), (0, 520));
    const PAGE: Area = ((177, 760), (0, 480));
    const NOTICE: Area = ((177, 760), (480, 520));

    /// `change` 之后有没有过渡：半途的画面和停下来的不一样。停下来必须真的停了
    fn eases(s: &Screen, ((left, right), (top, bottom)): Area, change: impl FnOnce()) -> bool {
        let crop = || {
            let shot = s.shot();
            let row = |y: usize| shot[(y * 760 + left) * 4..(y * 760 + right) * 4].to_vec();
            (top..bottom).map(row).collect::<Vec<_>>()
        };
        s.settle();
        let before = crop();
        change();
        s.pass(Duration::from_millis(40));
        let halfway = crop();
        s.settle();
        let after = crop();
        assert!(after != before, "没有变化");
        s.pass(Duration::from_millis(330));
        assert!(crop() == after, "停不下来");
        halfway != after
    }

    /// 能滚动的两页：滚动条在页面右边的留白里，卡片和别的页一样宽，和页头的按钮右边对齐
    #[test]
    fn cards_line_up_with_the_header() {
        on_screen(|s| {
            for (page, what) in [(0, "首页"), (6, "测试"), (7, "设置")] {
                s.open(page);
                let shot = s.shot();
                let pixel = |x: usize, y: usize| &shot[(y * 760 + x) * 4..][..4];
                // 右边 20 是留白，滚动条在里面靠右
                let edge = |y| (177..745).rfind(|x| pixel(*x, y) != pixel(190, 200));
                for y in [115, 130, 145] {
                    assert_eq!(edge(y), Some(739), "{what}，第 {y} 行");
                }
            }
        });
    }

    /// 设置页左边八个页签，点哪个是哪个；最终配置点开才要内容，换页签、换页都清掉
    #[test]
    fn settings_tabs_stand_on_the_left() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let opened = Rc::new(Cell::new(0));
            let count = opened.clone();
            b.on_open_config(move || count.set(count.get() + 1));
            let closed = Rc::new(Cell::new(0));
            let count = closed.clone();
            b.on_close_config(move || count.set(count.get() + 1));
            s.open(7);
            // 左栏从 68 起，内边距 6，每项高 36、间隔 2
            let pick = |i: usize| {
                s.click(265., 92. + 38. * i as f32);
                s.settle();
                s.w.get_settings_tab()
            };
            let tabs: Vec<_> = (0..8).map(pick).collect();
            assert_eq!(tabs, [0, 1, 2, 3, 5, 6, 4, 7]);
            assert_eq!(opened.get(), 1, "只有“最终配置”要内容");
            pick(5);
            closed.set(0);
            pick(6);
            assert!(closed.get() > 0, "换页签没清");
            pick(5);
            closed.set(0);
            s.open(0);
            assert!(closed.get() > 0, "换页没清");
            opened.set(0);
            s.open(7);
            assert_eq!(opened.get(), 1, "回来要重新要一次");
        });
    }

    /// 下拉框有焦点时在它上面滚轮，滚的是页面，设置一点不动（自带的下拉框一格换一项，定时备份滚几格就关了）
    #[test]
    fn scrolling_past_a_dropdown_changes_nothing() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let got = Rc::new(RefCell::new(Vec::new()));
            let log = got.clone();
            b.on_set_auto_test(move |m| log.borrow_mut().push(m));
            let log = got.clone();
            b.on_set_backup_every(move |h| log.borrow_mut().push(h));
            b.set_auto_test(15);
            b.set_backup_every(24);
            s.open(7);
            // （页签，从最后往回几个是下拉框）：隔多久存一份、自动测速
            for (tab, back) in [(3, 5), (1, 2)] {
                s.w.set_settings_tab(tab);
                s.settle();
                (0..back).for_each(|_| s.press(Key::Backtab));
                s.settle();
                let ((left, right), (top, bottom)) = s.focused_box();
                let (x, y) = ((left + right) / 2., (top + bottom) / 2.);
                s.point(x, y);
                s.settle();
                // 往上两格、往下两格。一格 6：挪两格鼠标还在框上
                for delta in [6., -6.] {
                    let before = s.shot();
                    s.wheel(x, y, delta);
                    s.wheel(x, y, delta);
                    assert_eq!(got.take(), [0; 0], "页签 {tab}");
                    assert!(s.shot() != before, "页签 {tab}：页面没滚");
                }
            }
        });
    }

    /// 下拉框跟着存着的值走：托盘那边的值变了（没存成、恢复了备份）要换回来，换回来不算用户又选了一次。
    /// 打开之后回车、空格才算选，Esc、点外面关掉不改
    #[test]
    fn a_dropdown_follows_the_saved_value() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let got = Rc::new(RefCell::new(Vec::new()));
            let log = got.clone();
            b.on_set_auto_test(move |m| log.borrow_mut().push(m));
            let log = got.clone();
            b.on_set_backup_every(move |h| log.borrow_mut().push(h));
            s.w.set_settings_tab(1);
            b.set_auto_test(15);
            s.open(7);
            // 从最后往回：切换后断开旧连接、自动测速
            (0..2).for_each(|_| s.press(Key::Backtab));
            s.enter();
            s.press(Key::DownArrow);
            s.settle();
            assert_eq!(got.take(), [0; 0], "挪高亮就算选了");
            s.enter();
            assert_eq!(got.take(), [30], "自动测速");
            // 关掉之后焦点回到框上，接着能打开；高亮从存着的那一项起
            s.press(" ");
            s.press(Key::UpArrow);
            s.press(" ");
            s.settle();
            assert_eq!(got.take(), [5], "空格、向上");

            s.w.set_settings_tab(3);
            s.settle();
            s.changed_rows(|| b.set_backup_every(24)).expect("没跟着变");
            // 从最后往回：保存、密码、用户名、地址，然后是下拉框
            (0..5).for_each(|_| s.press(Key::Backtab));
            s.settle();
            let daily = s.shot();
            // 关着时向下键只打开
            s.press(Key::DownArrow);
            s.settle();
            assert!(s.shot() != daily, "没打开");
            assert_eq!(got.take(), [0; 0]);
            s.press(Key::DownArrow);
            s.enter();
            assert_eq!(got.take(), [72]);
            assert!(s.shot() == daily, "没关上，或焦点没回来");
            // 托盘还没应答：存着的值没变，再报一次也不算又选了一次
            b.set_backup_every(24);
            s.settle();
            assert_eq!(got.take(), [0; 0]);
            // 真的界面是先记成选的那档，没存成再改回来
            b.set_backup_every(72);
            s.settle();
            b.set_backup_every(24);
            s.settle();
            assert!(s.shot() == daily, "没换回来");
            assert_eq!(got.take(), [0; 0]);
            // Esc：挪了高亮也不算选
            s.enter();
            s.press(Key::DownArrow);
            s.press(Key::Escape);
            s.settle();
            assert!(s.shot() == daily, "Esc 没关上，或焦点没回来");
            // 关着时按回车打开的是它自己，说明焦点在；选的就是现在这一项，只关掉
            s.enter();
            assert!(s.shot() != daily);
            s.enter();
            assert!(s.shot() == daily, "选当前项没关上");
            // 点外面
            s.enter();
            s.press(Key::DownArrow);
            s.click(1., 1.);
            s.settle();
            assert!(s.shot() == daily, "点外面没关上，或焦点没回来");
            assert_eq!(got.take(), [0; 0]);
            // 不在选项里的值（手改的设置文件）：不能顺手写回别的
            b.set_backup_every(5);
            s.settle();
            assert!(s.shot() != daily);
            // 打开时哪一项都没高亮，回车什么也不选
            s.enter();
            s.enter();
            assert_eq!(got.take(), [0; 0]);
            // 换语言时选项文字跟着变：也不是用户选的
            slint::select_bundled_translation("en").unwrap();
            s.settle();
            assert_eq!(got.take(), [0; 0], "换语言把“关”写回去了");
        });
    }

    /// 全是节点的 `/proxies`，先后照给的
    fn global_nodes(names: &[String]) -> Value {
        let node = |n: &String| (n.clone(), serde_json::json!({"type": "Vmess"}));
        let mut all: serde_json::Map<_, _> = names.iter().map(node).collect();
        let global = serde_json::json!({"type": "Selector", "all": names});
        all.insert("GLOBAL".into(), global);
        serde_json::json!({ "proxies": all })
    }

    /// 连接页的出口菜单：带搜索，键盘和鼠标都能选，节点多也打得开
    #[test]
    fn a_pick_list_searches_and_picks() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            pick::wire(&s.w);
            let names = ["香港 01", "香港 02", "日本 01"].map(String::from);
            STATE.with_borrow_mut(|s| s.proxies = global_nodes(&names));
            b.set_loaded(true);
            b.set_running(true);
            s.open(3);
            let items = || {
                let rows = b.get_pick_items();
                rows.iter().map(|i| i.text.to_string()).collect::<Vec<_>>()
            };
            let full = ["全部出口", "直连", "香港 01", "香港 02", "日本 01"];
            // 没有连接行：从最后往回头一个就是出口框
            s.press(Key::Backtab);
            s.settle();
            let ((left, right), (top, bottom)) = s.focused_box();
            let all = s.shot();
            s.enter();
            assert_eq!(items(), full);
            // 开着时后台换了节点，表不跟着换
            STATE.with_borrow_mut(|s| s.proxies = Value::Null);
            s.press("香");
            s.press("港");
            s.settle();
            assert_eq!(items(), ["香港 01", "香港 02"]);
            STATE.with_borrow_mut(|s| s.proxies = global_nodes(&names));
            s.press(Key::DownArrow);
            s.enter();
            assert_eq!(b.get_conns_exit(), "香港 02");
            let chosen = s.shot();
            assert!(chosen != all, "框里没写选的节点");
            // 焦点回来了：回车又打开，表是完整的
            s.enter();
            assert_eq!(items(), full);
            assert!(s.shot() != chosen, "没打开");
            // Esc 关掉，挪过高亮也不算选
            s.press(Key::UpArrow);
            s.press(Key::Escape);
            s.settle();
            assert_eq!(b.get_conns_exit(), "香港 02");
            assert!(s.shot() == chosen, "没关上，或焦点没回来");
            // 打开时高亮在现在选的那项上：向上一格是“香港 01”
            s.enter();
            s.press(Key::UpArrow);
            s.enter();
            assert_eq!(b.get_conns_exit(), "香港 01");
            // 鼠标：点框打开，点一行选中
            let x = (left + right) / 2.;
            let chosen = s.shot();
            s.click(x, (top + bottom) / 2.);
            s.settle();
            assert!(s.shot() != chosen, "没打开");
            // 框下 4，边距 6，搜索框 32，间隔 6，每行 30：第四行是“香港 02”
            s.click(x, bottom + 5. + 44. + 105.);
            s.settle();
            assert_eq!(b.get_conns_exit(), "香港 02");
            // 600 个节点
            let many: Vec<String> = (0..600).map(|i| format!("节点 {i:03}")).collect();
            STATE.with_borrow_mut(|s| s.proxies = global_nodes(&many));
            s.enter();
            assert_eq!(items().len(), 602);
            (0..10).for_each(|_| s.press(Key::DownArrow));
            s.enter();
            assert_eq!(b.get_conns_exit(), "节点 008");
        });
    }

    /// “自动测速”框滚到页面可见区域的最下面。给出它的横向中点、上下边，和报上来的选择
    fn low_dropdown(s: &Screen) -> (f32, (f32, f32), Rc<RefCell<Vec<i32>>>) {
        let b = s.w.global::<crate::Bridge>();
        let got = Rc::new(RefCell::new(Vec::new()));
        let log = got.clone();
        b.on_set_auto_test(move |m| log.borrow_mut().push(m));
        s.w.set_settings_tab(1);
        s.open(7);
        // 从最后往回：切换后断开旧连接、自动测速
        (0..2).for_each(|_| s.press(Key::Backtab));
        s.settle();
        // 页面到 480 为止，下面是提示条的位置
        let ((left, right), (top, bottom)) = s.focused_box();
        let x = (left + right) / 2.;
        s.wheel(x, (top + bottom) / 2., 470. - bottom);
        let (_, (top, bottom)) = s.focused_box();
        assert!(bottom > 460., "框不在最下面：{bottom}");
        (x, (top, bottom), got)
    }

    /// 框在窗口底下：列表开在框的上方，最后一项点得到
    #[test]
    fn a_dropdown_near_the_bottom_opens_above() {
        on_screen(|s| {
            let (x, (top, bottom), got) = low_dropdown(s);
            s.click(x, (top + bottom) / 2.);
            s.settle();
            // 最后一项的中间：列表离框 4，内边距 4，一项高 30
            s.click(x, top - 4. - 4. - 15.);
            s.settle();
            assert_eq!(got.take(), [60]);
            // 鼠标选完，焦点也回到框上
            s.press(Key::DownArrow);
            s.press(Key::DownArrow);
            s.enter();
            assert_eq!(got.take(), [5]);
        });
    }

    /// 列表不能盖住框：框上快速点两下，第二下会选中一项并存下
    #[test]
    fn double_clicking_a_low_dropdown_saves_nothing() {
        on_screen(|s| {
            let (x, (top, bottom), got) = low_dropdown(s);
            s.click(x, (top + bottom) / 2.);
            s.shot();
            s.click(x, (top + bottom) / 2.);
            s.settle();
            assert_eq!(got.take(), [0; 0]);
        });
    }

    /// “关于”页：版本后面带上两个内核，源代码和数据目录打得开
    #[test]
    fn the_about_tab_opens_the_source_and_the_data_dir() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let got = Rc::new(RefCell::new(Vec::new()));
            let log = got.clone();
            b.on_open_source(move || log.borrow_mut().push("source"));
            let log = got.clone();
            b.on_open_data_dir(move || log.borrow_mut().push("data"));
            b.set_app_version("0.4.0".into());
            s.w.set_settings_tab(7);
            s.open(7);
            let row = |title: &str| crate::KernelRow {
                title: title.into(),
                ..Default::default()
            };
            let rows = vec![row("mihomo 1.19.35"), row("sing-box 1.13.2")];
            s.changed_rows(|| b.set_kernels(ModelRc::new(VecModel::from(rows))))
                .expect("没写内核版本");
            // 最后是数据目录的“打开”，前一个是源代码的
            s.back_and_enter(1);
            s.press(Key::Backtab);
            s.enter();
            assert_eq!(got.take(), ["data", "source"]);
        });
    }

    /// 窗口拉宽了，设置页的名称和它的开关不能隔着整个屏幕
    #[test]
    fn settings_stay_readable_in_a_wide_window() {
        on_screen(|s| {
            const WIDTH: usize = 1700;
            s.w.window()
                .set_size(slint::PhysicalSize::new(WIDTH as u32, 520));
            s.open(7);
            let shot = s.shot();
            let pixel = |x: usize, y: usize| &shot[(y * WIDTH + x) * 4..][..4];
            let edge = |y| (177..1600).rfind(|x| pixel(*x, y) != pixel(190, 200));
            // 左栏从 197 起 136 宽、间隔 12，右边卡片最宽 760
            assert_eq!([edge(145), edge(160)], [Some(1104); 2]);
        });
    }

    /// 状态变化都有短过渡，播完就停；系统里选了减弱动态效果时一步到位
    #[test]
    fn changes_ease_unless_the_system_asks_for_less_motion() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            b.set_mode_switch(true);
            let ratio = |ratio| {
                let sub = b.get_active_sub();
                b.set_active_sub(crate::SubRow { ratio, ..sub });
            };
            let notice = |kind, text: &str| {
                b.set_notice_kind(kind);
                b.set_notice(text.into());
            };
            let first = s.shot();
            s.settle();
            assert!(s.shot() == first, "刚打开窗口时不动");
            for calm in [false, true] {
                b.set_calm(calm);
                s.open(0);
                b.set_system_proxy(false);
                b.set_mode("rule".into());
                ratio(0.2);
                notice(0, "");
                s.point(1., 1.);
                let check = |what: &str, area, change: &dyn Fn()| {
                    assert_eq!(eases(s, area, change), !calm, "{what}，减弱：{calm}");
                };
                check("开关", PAGE, &|| b.set_system_proxy(true));
                check("分段控件", PAGE, &|| b.set_mode("global".into()));
                check("流量条", PAGE, &|| ratio(0.8));
                // 订阅卡片的“更新”
                check("按钮悬停", PAGE, &|| s.point(433., 90.));
                check("导航悬停", SIDE, &|| {
                    let (x, y) = nav(3);
                    s.point(x, y);
                });
                s.point(1., 1.);
                check("提示条", NOTICE, &|| notice(2, "好了"));
                check("导航滑块", SIDE, &|| s.w.set_page(2));
            }
        });
    }

    /// 换页是在一帧里全换好的。以前盖一层底色再淡掉：旧页没了、新页还没出来，整块先空一下，看着就是闪
    #[test]
    fn a_page_is_whole_in_its_first_frame() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            let page = || {
                let shot = s.shot();
                let ((left, right), (top, bottom)) = PAGE;
                let row = |y: usize| shot[(y * 760 + left) * 4..(y * 760 + right) * 4].to_vec();
                (top..bottom).flat_map(row).collect::<Vec<_>>()
            };
            s.open(0);
            for to in [1, 2, 3, 5, 6, 7, 0] {
                s.w.set_page(to);
                s.pass(Duration::ZERO);
                let first = page();
                s.settle();
                assert!(page() == first, "第 {to} 页");
            }
        });
    }

    /// 规则每次进来都重读，多半眨眼就好：读得久了才说“正在读取”，不然每次都闪一下这句话
    #[test]
    fn rules_mention_loading_only_when_it_takes_a_while() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_running(true);
            b.set_rules_state(0);
            s.open(0);
            s.w.set_page(4);
            s.pass(Duration::ZERO);
            let said = || {
                let shot = s.shot();
                let middle = |i: usize| {
                    (180 * 760..420 * 760).contains(&i) && (220..720).contains(&(i % 760))
                };
                let mut middle = shot.chunks(4).enumerate().filter(|(i, _)| middle(*i));
                let first = middle.next().unwrap().1;
                middle.any(|(_, p)| p != first)
            };
            assert!(!said(), "刚进来");
            s.pass(Duration::from_millis(100));
            assert!(!said(), "读得快");
            s.settle();
            assert!(said(), "读了很久还没好");
        });
    }

    /// 换主题是同一帧里全变，有过渡的控件不能慢半拍
    #[test]
    fn a_theme_switch_has_no_in_between() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            b.set_mode_switch(true);
            b.set_mode("rule".into());
            b.set_system_proxy(true);
            s.open(0);
            // 停在按钮上（查询出口 IP）：悬停的底色也要一起换
            s.point(709., 160.);
            for theme in ["light", "dark"] {
                let all = ((0, 760), (0, 520));
                assert!(!eases(s, all, || b.set_theme(theme.into())), "{theme}");
            }
        });
    }

    /// 列表原地换数据，同一行会变成别的东西：只有这一行自己变了才滑，换了人不滑
    #[test]
    fn a_row_that_became_another_does_not_slide() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_running(true);
            b.set_rules_state(1);
            b.set_can_add_rules(true);
            let rule = |index: i32, off| crate::RuleRow {
                index,
                payload: format!("{index}.example").into(),
                switchable: true,
                off,
                ..Default::default()
            };
            let rules = Rc::new(VecModel::from(vec![rule(1, false), rule(2, true)]));
            b.set_rules(ModelRc::from(rules.clone()));
            let wk = s.w.as_weak();
            b.on_set_rule(move |index, _| {
                let w = wk.upgrade().unwrap();
                w.global::<crate::Bridge>().set_rules_switching(index);
            });
            s.open(4);
            assert!(eases(s, PAGE, || s.click(705., 161.)), "拨了第一行的开关");
            // 拨成了：新的列表回来，样子不变
            b.set_rules_switching(0);
            rules.set_row_data(0, rule(1, true));
            s.settle();
            // 筛选之后第一行是另一条，开着
            let filtered = || sync(&rules, vec![rule(3, false)]);
            assert!(!eases(s, PAGE, filtered), "筛选");

            let sub = |id: &str, ratio, busy| crate::SubRow {
                id: id.into(),
                name: "机场".into(),
                ratio,
                busy,
                ..Default::default()
            };
            let subs = Rc::new(VecModel::from(vec![
                sub("a", 0.2, false),
                sub("b", 0.8, false),
            ]));
            b.set_subs(ModelRc::from(subs.clone()));
            s.open(2);
            subs.set_row_data(0, sub("a", 0.2, true));
            s.settle();
            let updated = || subs.set_row_data(0, sub("a", 0.5, false));
            assert!(eases(s, PAGE, updated), "更新了第一份");
            let removed = || sync(&subs, vec![sub("b", 0.8, false)]);
            assert!(!eases(s, PAGE, removed), "删掉了第一份");
        });
    }

    /// 进行中的提示一直在动，减弱动态效果时不动；有了结果就停
    #[test]
    fn waiting_dots_run_until_the_result() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let frames = || {
                let shots = (0..8).map(|_| {
                    s.pass(Duration::from_millis(250));
                    s.shot()
                });
                let mut shots: Vec<_> = shots.collect();
                shots.dedup();
                shots.len()
            };
            b.set_notice("正在测速…".into());
            for (kind, calm, moving) in [(1, false, true), (2, false, false), (1, true, false)] {
                b.set_calm(calm);
                b.set_notice_kind(kind);
                s.settle();
                assert_eq!(frames() > 2, moving, "种类 {kind}，减弱：{calm}");
            }
        });
    }

    /// 侧栏第几项的中间。上面是内边距 12、图标和名称 70（窗口不到 620 高时）、间隔 4
    pub(super) fn nav(page: usize) -> (f32, f32) {
        (88., 104. + 40. * page as f32)
    }

    /// 提示条右边的关闭按钮
    const CLOSE: (f32, f32) = (726., 500.);

    /// 代理页：选中一个自动组，里面一行两个节点，都能测速
    pub(super) fn auto_group(b: &crate::Bridge<'_>) {
        b.set_running(true);
        STATE.with_borrow_mut(|s| {
            s.mode = "rule".into();
            s.group = "自动选择".into();
            s.proxies = serde_json::json!({"proxies": {
                "GLOBAL": {"type": "Selector", "now": "PROXY", "all": ["PROXY", "自动选择"]},
                "PROXY": {"type": "Selector", "now": "自动选择", "all": ["自动选择", "香港"]},
                "自动选择": {"type": "URLTest", "now": "香港", "all": ["香港", "日本"]},
                "香港": {"type": "Vless", "history": [{"delay": 88}]},
                "日本": {"type": "Vless", "history": [{"delay": 99}]},
            }});
            b.set_groups(ModelRc::from(s.groups.clone()));
            b.set_nodes(ModelRc::from(s.nodes.clone()));
            render(b, s);
        });
    }

    /// 记下来的切节点请求：（组, 节点）
    type Selected = std::sync::Arc<Mutex<Vec<(String, String)>>>;

    /// 首页接上假托盘，打开节点列表。目录里是假托盘的套接字，要留到测试结束
    fn open_home_nodes(s: &Screen) -> (tempfile::TempDir, Selected) {
        let b = s.w.global::<crate::Bridge>();
        let sent = Selected::default();
        let log = sent.clone();
        let dir = tempfile::tempdir().unwrap();
        crate::ipc::fake(dir.path(), move |req| match req {
            Req::Select { group, name } => {
                log.lock().unwrap().push((group, name));
                Resp::Ok
            }
            _ => Resp::Err("假的".into()),
        });
        let link = Link {
            dir: dir.path().into(),
            token: String::new(),
        };
        pick::wire(&s.w);
        wire_home(&s.w, &link);
        full_home(&b);
        auto_group(&b);
        s.open(0);
        // 从最后往回：直连、全局、规则、TUN、系统代理、查询、节点框
        s.back_and_enter(7);
        (dir, sent)
    }

    /// 首页的两个下拉：选组只换首页看的组，选节点发给托盘，组是首页的那个
    #[test]
    fn home_switches_group_and_node() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let (_dir, sent) = open_home_nodes(s);
            s.press(Key::DownArrow);
            s.enter();
            s.until(|| sent.lock().unwrap().len() == 1);
            assert_eq!(sent.lock().unwrap()[0], ("PROXY".into(), "香港".into()));

            STATE.with_borrow_mut(|s| {
                let group =
                    serde_json::json!({"type": "Selector", "now": "日本", "all": ["日本", "香港"]});
                s.proxies["proxies"]["备用"] = group;
                s.proxies["proxies"]["GLOBAL"]["all"] = serde_json::json!(["PROXY", "备用"]);
                render(&b, s);
            });
            s.settle();
            // 焦点还在节点框上，左边是组框
            s.press(Key::Backtab);
            s.enter();
            s.press(Key::DownArrow);
            s.enter();
            assert_eq!(b.get_current_group(), "备用");
            assert_eq!(b.get_current_node(), "日本");
            assert_eq!(sent.lock().unwrap().len(), 1, "选组不是选节点");
            s.press(Key::Tab);
            s.enter();
            s.press(Key::DownArrow);
            s.enter();
            s.until(|| sent.lock().unwrap().len() == 2);
            assert_eq!(sent.lock().unwrap()[1], ("备用".into(), "香港".into()));
        });
    }

    /// 节点列表开着时换了模式：选中的节点仍切到列出它的那个组
    #[test]
    fn a_node_pick_goes_to_the_group_it_was_listed_for() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let (_dir, sent) = open_home_nodes(s);
            STATE.with_borrow_mut(|s| {
                s.mode = "global".into();
                render(&b, s);
            });
            s.settle();
            assert_eq!(b.get_current_group(), "GLOBAL");
            s.press(Key::DownArrow);
            s.enter();
            s.until(|| !sent.lock().unwrap().is_empty());
            assert_eq!(sent.lock().unwrap()[0], ("PROXY".into(), "香港".into()));
        });
    }

    /// 鼠标停半秒出说明，移开就没；出不出都不动别的内容，也不挡点击。最边上的按钮也看得见整句
    #[test]
    fn a_tooltip_waits_and_stays_inside() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            notice::wire(&s.w, &nobody());
            auto_group(&b);
            for (what, page, (x, y)) in [
                ("延迟", 1, (711., 134.)),
                ("首页的关闭提示", 0, CLOSE),
                ("代理页的关闭提示", 1, CLOSE),
            ] {
                notice::show(&s.w, Shown::error("坏了"));
                s.point(300., 300.);
                s.open(page);
                s.point(x, y);
                s.pass(Duration::from_millis(400));
                let hovered = s.shot();
                s.pass(Duration::from_millis(200));
                let told = s.shot();
                let pixel = |x: usize, y: usize| &told[(y * 760 + x) * 4..][..4];
                let old = |x: usize, y: usize| &hovered[(y * 760 + x) * 4..][..4];
                let all = (0..520).flat_map(|y| (0..760).map(move |x| (x, y)));
                let changed: Vec<_> = all.filter(|(x, y)| pixel(*x, *y) != old(*x, *y)).collect();
                assert!(!changed.is_empty(), "{what}：没出来");
                let range = |v: Vec<usize>| (*v.iter().min().unwrap(), *v.iter().max().unwrap());
                let (left, right) = range(changed.iter().map(|c| c.0).collect());
                let (top, bottom) = range(changed.iter().map(|c| c.1).collect());
                let (mid, half) = ((top + bottom) / 2, (left + right) / 2);
                // 四边的框都在，就是没被切掉
                let edge = pixel(left, mid);
                assert!(edge != pixel(left + 3, mid), "{what}：没有框");
                for (x, y) in [(right, mid), (half, top), (half, bottom)] {
                    assert_eq!(pixel(x, y), edge, "{what}：{x},{y} 被切了");
                }
                s.point(300., 300.);
                s.point(x, y);
                assert!(s.shot() == hovered, "{what}：移开没收起来");
            }
            // 说明还开着就点关闭：按钮没了，说明也得走
            notice::clear(&s.w);
            s.point(300., 300.);
            s.settle();
            let clean = s.shot();
            notice::show(&s.w, Shown::error("坏了"));
            s.shot();
            s.point(CLOSE.0, CLOSE.1);
            s.settle();
            s.click(CLOSE.0, CLOSE.1);
            assert_eq!(b.get_notice_kind(), 0, "点不到");
            s.settle();
            assert!(s.shot() == clean, "说明留下来了");
        });
    }

    /// 简体字要真的画出来：备用字体挑成日文的，有的字就是空的，不报错
    #[test]
    fn simplified_characters_are_drawn() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            s.open(1);
            let show = |text: &str| {
                b.set_down_text(text.into());
                s.settle();
                s.shot()
            };
            let blank = show(" ");
            let missing = |c: &char| show(&c.to_string()) == blank;
            let missing: String = "页订阅连规则测试设查询换节统网络编辑备认导"
                .chars()
                .filter(missing)
                .collect();
            assert_eq!(missing, "", "画不出来的字");
        });
    }

    /// 查到了才有“复制”；重查时它会消失，焦点不能跟着丢
    #[test]
    fn the_exit_ip_can_be_copied() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            notice::wire(&s.w, &nobody());
            full_home(&b);
            let looked = Rc::new(Cell::new(0));
            let count = looked.clone();
            b.on_look_up_exit(move || count.set(count.get() + 1));
            s.open(0);
            // 从最后往回：三个模式、TUN、系统代理、“查询”、“复制”
            b.set_exit_ip("203.0.113.7".into());
            s.settle();
            s.back_and_enter(7);
            assert_eq!(*s.clipboard.borrow(), "203.0.113.7");
            // 是用户真实的地址，提示里不再写一遍
            assert_eq!(
                (b.get_notice_kind(), &*b.get_notice()),
                (2, "已复制出口 IP")
            );
            // 焦点还在“复制”上，用鼠标点“查询”
            let (top, bottom) = s.changed_rows(|| b.set_exit_busy(true)).unwrap();
            b.set_exit_busy(false);
            s.settle();
            s.click(709., (top + bottom) as f32 / 2.);
            assert_eq!(looked.get(), 1);
            b.set_exit_ip("".into());
            s.settle();
            s.enter();
            assert_eq!(looked.get(), 2, "焦点丢了");
        });
    }

    /// 解锁检测一行两个：没有网站时十二项全在一屏里，点哪个查哪个
    #[test]
    fn every_unlock_check_fits_on_one_screen() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            testpage::wire(&s.w, &nobody());
            b.set_running(true);
            let asked = Rc::new(RefCell::new(Vec::new()));
            let log = asked.clone();
            b.on_check_unlock(move |i| log.borrow_mut().push(i));
            s.open(6);
            for row in 0..6 {
                s.click(426., 242. + 47. * row as f32);
                s.click(696., 242. + 47. * row as f32);
            }
            assert_eq!(asked.take(), Vec::from_iter(0..12));
        });
    }

    /// 日志页的“复制”：`logs-copy` 给了什么就放进剪贴板，没给就不动它。给什么、怎么提示在 `live.rs`
    #[test]
    fn copying_logs_fills_the_clipboard() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_running(true);
            s.open(5);
            s.clipboard.replace("原来的".into());
            // 从最后往回：四个级别、筛选框、清空、复制
            s.back_and_enter(7);
            assert_eq!(*s.clipboard.borrow(), "原来的");
            b.on_logs_copy(|| "一行\n两行".into());
            s.enter();
            assert_eq!(*s.clipboard.borrow(), "一行\n两行");
        });
    }

    /// 还没读到状态时不说不确定的话：订阅、模式两张卡片只有标题
    #[test]
    fn home_claims_nothing_before_the_status_arrives() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let got = Rc::new(RefCell::new(Vec::new()));
            let log = got.clone();
            b.on_set_mode(move |m| log.borrow_mut().push(m.to_string()));
            s.open(0);
            let bare = s.shot();
            // 两张卡片标题下面（左, 上），取 240×70
            for (left, top) in [(208, 112), (486, 252)] {
                let row = |y: usize| &bare[(y * 760 + left) * 4..][..240 * 4];
                let blank = row(top)[..4].repeat(240);
                assert!((top..top + 70).all(|y| row(y) == blank), "{left},{top}");
            }
            b.set_mode("global".into());
            s.settle();
            assert!(s.shot() == bare, "模式变了画面也变了");
            // 分段控件本来在的地方
            for x in [531., 607., 683.] {
                s.click(x, 268.);
            }
            assert!(got.borrow().is_empty(), "{:?}", got.borrow());
        });
    }

    /// 首页放满东西：一份订阅，内核在跑
    fn full_home(b: &crate::Bridge<'_>) {
        let sub = crate::SubRow {
            id: "a".into(),
            name: "机场".into(),
            active: true,
            ..Default::default()
        };
        b.set_loaded(true);
        b.set_running(true);
        b.set_way(crate::TrayState::Proxy);
        b.set_active_sub(sub.clone());
        b.set_subs(ModelRc::new(VecModel::from(vec![sub])));
    }

    /// 提示条出现、换种类、消失，上面的内容一个像素都不动
    #[test]
    fn a_notice_does_not_move_the_page() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            for page in 0..8 {
                s.open(page);
                let empty = s.shot();
                for (kind, button) in [(1, ""), (2, ""), (3, ""), (4, ""), (2, "设为当前")] {
                    b.set_notice_kind(kind);
                    b.set_notice_action(button.into());
                    b.set_notice("端口 7890（TCP）用不了：被别的程序占用".into());
                    s.settle();
                    let shot = s.shot();
                    assert!(shot != empty, "页 {page} 种类 {kind}：没显示出来");
                    // 页面下面依次是间隔 10、提示条一行 20、留白 10；带按钮的也一样高
                    let above = 760 * 4 * (520 - 40);
                    assert!(
                        shot[..above] == empty[..above],
                        "页 {page} 种类 {kind}：上面的内容动了"
                    );
                }
                b.set_notice_kind(0);
                b.set_notice("".into());
                b.set_notice_action("".into());
                assert!(s.shot() == empty, "页 {page}：消失后没有回到原样");
            }
        });
    }

    /// 页面里有多少 `Theme.warn` 的像素。它是黄的：绿比蓝多得多，横幅的红、链接的蓝都不是；侧栏的图标里有，不看它
    fn yellow(shot: &[u8]) -> usize {
        let pixels = shot.chunks(4).enumerate();
        let main = pixels.filter(|(i, _)| i % 760 > 180);
        main.filter(|(_, p)| p[1] > p[2].saturating_add(50)).count()
    }

    /// 内核在跑，系统代理和 TUN 却都没接上：首页要说。不知道现在怎样的时候不乱说
    #[test]
    fn home_says_when_nothing_is_proxied() {
        use crate::TrayState::{Off, Proxy, Tun};
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            for (way, running, offline, said) in [
                (Off, true, false, true),
                (Proxy, true, false, false),
                (Tun, true, false, false),
                // 内核没跑是横幅的事；连不上托盘时看到的是旧状态
                (Off, false, false, false),
                (Off, true, true, false),
            ] {
                b.set_way(way);
                b.set_running(running);
                b.set_offline(offline);
                s.settle();
                let what = format!("{way:?}，在跑 {running}，连不上 {offline}");
                assert_eq!(yellow(&s.shot()) > 0, said, "{what}");
            }
        });
    }

    /// 侧栏底部说流量现在靠什么接管、走什么模式；没接管时用警告色，内核没跑、连不上托盘时不说
    #[test]
    fn the_side_bar_says_who_carries_the_traffic() {
        use crate::TrayState::{Off, Tun};
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            b.set_mode("rule".into());
            // 侧栏最下面那几行
            let bottom = || {
                s.settle();
                let shot = s.shot();
                let rows = (400..520).flat_map(|y| shot[y * 760 * 4..][..176 * 4].to_vec());
                rows.collect::<Vec<u8>>()
            };
            // `Theme.warn` 的像素。状态点的绿也是绿比蓝多得多，再要求红比绿多才是黄的
            let warned = |part: &[u8]| {
                let mut pixels = part.chunks(4);
                pixels.any(|p| p[0] > p[1] && p[1] > p[2].saturating_add(50))
            };
            let proxy = bottom();
            assert!(!warned(&proxy), "系统代理");
            b.set_way(Tun);
            let tun = bottom();
            assert!(tun != proxy && !warned(&tun), "TUN");
            b.set_way(Off);
            let off = bottom();
            assert!(off != proxy && warned(&off), "没接管");
            b.set_mode("global".into());
            assert!(bottom() != off, "模式没跟着换");
            b.set_offline(true);
            assert!(!warned(&bottom()), "连不上托盘");
            b.set_offline(false);
            b.set_running(false);
            assert!(!warned(&bottom()), "内核没跑");
        });
    }

    /// 最矮的窗口里底下几行都在：导航点得到最后一项，版本号那一行也还在原处、点得开
    #[test]
    fn the_side_bar_fits_the_smallest_window() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            b.set_compat("naive 1".into());
            b.set_app_newer("9.9.9".into());
            for lang in ["", "en"] {
                slint::select_bundled_translation(lang).unwrap();
                s.open(0);
                let (x, y) = nav(7);
                s.click(x, y);
                assert_eq!(s.w.get_page(), 7, "{lang}：点不到设置");
                s.settle();
                s.click(60., 496.);
                s.settle();
                assert!(b.get_update_open(), "{lang}：版本号那一行点不开");
                b.set_update_open(false);
                s.settle();
            }
        });
    }

    /// 节点名有多宽的地方就写多长：放得下的不截断
    #[test]
    fn a_long_node_name_uses_the_room() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            s.w.window().set_size(slint::PhysicalSize::new(1100, 620));
            let shown = |name: &str| {
                b.set_current_node(name.into());
                s.settle();
                s.shot()
            };
            let name = "香港 IEPL 专线 03 · 流媒体解锁";
            assert!(shown(name) != shown(&format!("{name} · 1.5x")));
        });
    }

    /// 全局模式却走直连：用警告色在“模式”那张卡片里说，放得下；卡片外面一个像素都不动，有横幅时也一样
    #[test]
    fn global_direct_is_said_inside_the_mode_card() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            b.set_mode("global".into());
            b.set_current_group("GLOBAL".into());
            b.set_current_node("DIRECT".into());
            b.set_current_delay("直连".into());
            for banner in ["", "上次应用失败"] {
                b.set_banner_title(banner.into());
                b.set_banner_detail(banner.into());
                b.set_banner_retry(!banner.is_empty());
                b.set_global_direct(false);
                s.pass(Duration::from_secs(1));
                let quiet = s.shot();
                b.set_global_direct(true);
                let said = s.shot();
                assert_eq!(yellow(&quiet), 0, "横幅“{banner}”");
                assert!(yellow(&said) > 0, "横幅“{banner}”：没说");
                let changed = quiet.chunks(4).zip(said.chunks(4)).enumerate();
                let changed = changed.filter(|(_, (a, b))| a != b).map(|(i, _)| i);
                let (xs, ys): (Vec<_>, Vec<_>) = changed.map(|i| (i % 760, i / 760)).unzip();
                let span = |v: &[usize]| (*v.iter().min().unwrap(), *v.iter().max().unwrap());
                let ((left, right), (top, bottom)) = (span(&xs), span(&ys));
                // “模式”卡片占页面右半边（475 到 739）。上下两条边框在靠右、没有字、还没拐进圆角的那一列上找
                let pixel = |y: usize| &said[(y * 760 + 726) * 4..][..4];
                let edge = |y: &usize| pixel(*y) != pixel(top);
                let (above, below) = ((0..top).rfind(edge), (bottom..520).find(edge));
                assert_eq!(
                    below.unwrap() - above.unwrap(),
                    139,
                    "横幅“{banner}”：字不在“模式”卡片里"
                );
                assert!(left > 475 && right < 739, "横幅“{banner}”：{left}..{right}");
                assert!(
                    bottom - top < 24,
                    "横幅“{banner}”：不止一行，{top}..{bottom}"
                );
            }
        });
    }

    /// 横幅里的原因最多两行，再长、窗口多高，四张卡片都完整；矮窗口带横幅时不画流量卡片
    #[test]
    fn a_long_reason_keeps_the_home_page_whole() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            b.set_global_direct(true);
            b.set_banner_retry(true);
            for height in [520, 580, 619, 620, 640] {
                s.w.window().set_size(slint::PhysicalSize::new(760, height));
                let height = height as usize;
                let show = |detail: &str| {
                    let title = if detail.is_empty() { "" } else { "出错了" };
                    b.set_banner_title(title.into());
                    b.set_banner_detail(detail.into());
                    b.set_mode("rule".into());
                    s.settle();
                    s.shot()
                };
                // 页面里的一行，不算侧栏
                let row =
                    |shot: &[u8], y: usize| shot[(y * 760 + 177) * 4..(y * 760 + 760) * 4].to_vec();
                // 切模式时变的是右下那张卡片里的分段控件：(从第几行, 到第几行)
                let switched = |before: &[u8]| {
                    b.set_mode("global".into());
                    s.settle();
                    let after = s.shot();
                    let moved = |y: &usize| row(before, *y) != row(&after, *y);
                    let top = (0..height).find(moved).expect("分段控件不在");
                    (top, (0..height).rfind(moved).unwrap())
                };
                let pixel =
                    |shot: &[u8], x: usize, y: usize| shot[(y * 760 + x) * 4..][..4].to_vec();
                let plain = show("");
                let (top, bottom) = switched(&plain);
                // 卡片下边框：分段控件往下，第一个和卡片底色不一样的像素（726 在直边上，右边分段控件之外）
                let card = pixel(&plain, 726, top);
                let edge = (bottom..height).find(|y| pixel(&plain, 726, *y) != card);
                let edge = edge.unwrap();
                for times in [1, 2, 9] {
                    let reason = "proxy group[2]: 自动选择: '香港 01' not found ".repeat(times);
                    let what = format!("窗口高 {height}，原因重复 {times} 遍");
                    let shot = show(&reason);
                    let (moved_top, moved_bottom) = switched(&shot);
                    assert_eq!(
                        moved_bottom - moved_top,
                        bottom - top,
                        "{what}：分段控件被切了"
                    );
                    let lower = edge + moved_top - top;
                    assert!(lower < height - 40, "{what}：卡片伸出去了");
                    assert_eq!(
                        pixel(&shot, 726, lower),
                        pixel(&plain, 726, edge),
                        "{what}：看不到卡片下边框"
                    );
                    let bg = pixel(&shot, 190, lower);
                    let blank =
                        (lower + 1..height - 40).all(|y| row(&shot, y).chunks(4).all(|p| p == bg));
                    assert_eq!(blank, height < 620, "{what}：流量卡片");
                }
            }
        });
    }

    /// 首页在最小的窗口里让不出好几行：放不下的切掉，不能叠在失败原因上
    #[test]
    fn a_long_failure_is_readable_over_a_full_home() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            b.set_banner_title("上次应用失败".into());
            b.set_banner_detail("原因".into());
            b.set_banner_retry(true);
            let row = 760 * 4;
            // 订阅页只有一行，下半截是空的：拿它当“只有提示”的样子
            s.open(2);
            let empty = s.shot();
            b.set_notice_kind(4);
            b.set_notice(
                "sing-box failed to start: port 7890 in use. "
                    .repeat(12)
                    .into(),
            );
            s.settle();
            let alone = s.shot();
            let top = (0..520).find(|y| alone[y * row..][..row] != empty[y * row..][..row]);
            let top = top.unwrap();
            assert!(top < 520 - 20 - 5 * 12, "至少要有五行：从 {top} 开始");
            s.open(0);
            assert!(s.shot()[top * row..] == alone[top * row..]);
        });
    }

    /// 绿色版开 TUN 要装服务时先问：取消了请求不发出去，开关也不停在“等待授权”上。不用装就不问
    #[test]
    fn tun_asks_before_installing_the_service() {
        use crate::portable::ANSWER;
        use std::sync::atomic::Ordering::SeqCst;
        on_screen(|s| {
            let tray = subs::tests::Tray::new();
            let b = s.w.global::<crate::Bridge>();
            for (service, on, answer, want) in [
                (Some(ServiceState::NotInstalled), true, Some(false), 0),
                (None, true, Some(false), 0),
                (Some(ServiceState::Outdated), true, Some(true), 1),
                (Some(ServiceState::Ready), true, Some(false), 1),
                (Some(ServiceState::NotInstalled), false, Some(false), 1),
                // 安装版不问
                (Some(ServiceState::NotInstalled), true, None, 1),
            ] {
                let case = format!("{service:?} {on} {answer:?}");
                ANSWER.set(answer);
                STATE.with_borrow_mut(|s| s.service = service);
                tray.sent.store(0, SeqCst);
                set_tun(&s.w.as_weak(), &tray.link(), on);
                assert_eq!(b.get_tun_pending().is_empty(), want == 0, "{case}");
                s.until(|| b.get_tun_pending().is_empty());
                assert_eq!(tray.sent.load(SeqCst), want, "{case}");
            }
        });
    }

    /// 没有托盘的数据目录：请求都发不出去
    pub(super) fn nobody() -> Link {
        Link {
            dir: tempfile::tempdir().unwrap().path().to_path_buf(),
            token: String::new(),
        }
    }

    /// 上一次没成的提示还挂着，这时点一下别的：要清掉
    pub(super) fn clears_the_last_failure(s: &Screen, what: &str, click: impl Fn()) {
        notice::show(&s.w, Shown::error("上一次的"));
        click();
        let b = s.w.global::<crate::Bridge>();
        assert_eq!(b.get_notice_kind(), 0, "{what}");
    }

    /// 结果写在自己那一块的操作也算“开始新的操作”
    #[test]
    fn sets_and_exit_ip_clear_the_last_failure() {
        on_screen(|s| {
            // 没有托盘，端口都是 0：请求发不出去，碰不到本机在跑的内核
            sets::wire(&s.w, &nobody());
            exitip::wire(&s.w);
            STATE.with_borrow_mut(|s| {
                s.api = Some(Api {
                    port: 0,
                    secret: String::new(),
                });
            });
            for kind in [sets::NODES, sets::RULES] {
                let set = |name: &str| crate::SetRow {
                    name: name.into(),
                    ..Default::default()
                };
                sets::show(kind, vec![set("甲"), set("乙")]);
            }
            let b = s.w.global::<crate::Bridge>();
            clears_the_last_failure(s, "更新一个节点集", || {
                b.invoke_update_set(sets::NODES.into(), "甲".into());
            });
            clears_the_last_failure(s, "更新全部规则集", || {
                b.invoke_update_sets(sets::RULES.into());
            });
            clears_the_last_failure(s, "查出口 IP", || b.invoke_look_up_exit());
        });
    }

    /// 成功过 5 秒或切页就走，失败等人关；接线（定时器、切页、关闭按钮）都是真的
    #[test]
    fn a_failure_stays_until_dismissed() {
        on_screen(|s| {
            notice::wire(&s.w, &nobody());
            live::wire(&s.w, &nobody());
            let b = s.w.global::<crate::Bridge>();
            let say = |result| notice::show(&s.w, result);
            let secs = |n| s.pass(Duration::from_secs(n));

            say(Shown::ok("一"));
            secs(3);
            // 后一条从头算，不跟着前一条走
            say(Shown::info("二"));
            secs(3);
            assert_eq!((b.get_notice_kind(), &*b.get_notice()), (3, "二"));
            secs(3);
            assert_eq!((b.get_notice_kind(), &*b.get_notice()), (0, ""));

            say(Shown::ok("好了"));
            s.w.set_page(1);
            secs(0);
            assert_eq!(b.get_notice_kind(), 0, "成功：切页");

            let failed = || {
                say(Shown::error("坏了"));
                s.w.set_page(3 - s.w.get_page());
                secs(60);
                assert_eq!((b.get_notice_kind(), &*b.get_notice()), (4, "坏了"));
                s.shot(); // 关闭按钮画过才在那里
            };
            failed();
            s.click(CLOSE.0, CLOSE.1);
            assert_eq!(b.get_notice_kind(), 0, "点关闭");

            failed();
            // 它是最后一个能聚焦的
            s.key(Key::Backtab, true);
            s.key(Key::Return, true);
            assert_eq!(b.get_notice_kind(), 0, "键盘关闭");
        });
    }

    /// 提示右边的按钮和关闭都点得到，键盘也行；点按钮不等于关闭
    #[test]
    fn a_notice_button_can_be_reached() {
        on_screen(|s| {
            notice::wire(&s.w, &nobody());
            let b = s.w.global::<crate::Bridge>();
            let clicks = Rc::new(Cell::new(0));
            let count = clicks.clone();
            b.on_notice_act(move || count.set(count.get() + 1));
            let done = || {
                let action = notice::Action::Activate("a".into());
                notice::show(&s.w, Shown::ok("加了").with(action));
                s.shot(); // 按钮画过才在那里
            };
            done();
            s.pass(Duration::from_secs(60));
            assert_eq!(b.get_notice(), "加了", "不按时间消失");
            // 最后两个能聚焦的：按钮、关闭
            s.press(Key::Backtab);
            s.press(Key::Backtab);
            s.press(Key::Return);
            assert_eq!((clicks.get(), b.get_notice_kind()), (1, 2));
            done();
            // 按过的按钮把焦点留在提示条上：从那里往后还是这两个
            s.press(Key::Tab);
            s.press(Key::Tab);
            s.press(Key::Return);
            assert_eq!((clicks.get(), b.get_notice_kind()), (1, 0));
        });
    }

    /// 内核没跑：四页都说原因，按钮去能解决它的地方；第一份状态回来之前什么都不说
    #[test]
    fn pages_say_why_the_core_is_down() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let retries = Rc::new(Cell::new(0));
            let count = retries.clone();
            b.on_retry(move || count.set(count.get() + 1));
            for page in [1, 3, 4, 5] {
                let open = |text: &str, detail: &str, action| {
                    b.set_down_text(text.into());
                    b.set_down_detail(detail.into());
                    b.set_down_action(action);
                    s.open(page);
                    s.shot()
                };
                let unknown = open("", "", 0);
                let said = open("内核未运行", "", 0);
                assert!(said != unknown, "页 {page}：没说");
                assert!(
                    open("内核未运行", "端口被占用", 0) != said,
                    "页 {page}：没说原因"
                );
                // 它是最后一个能聚焦的
                for action in [1, 2] {
                    open("还没有订阅", "", action);
                    s.back_and_enter(1);
                    assert_eq!(s.w.get_page(), 2, "页 {page} 按钮 {action}");
                }
                retries.set(0);
                open("内核未运行", "", 3);
                s.back_and_enter(1);
                assert_eq!((retries.get(), s.w.get_page()), (1, page));
            }
        });
    }

    /// 订阅页没有订阅：说明能加什么。还不知道有没有的时候空着，免得一闪而过
    #[test]
    fn an_empty_list_says_what_to_add() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            s.open(2);
            let blank = |loaded| {
                b.set_loaded(loaded);
                s.pass(Duration::from_secs(1));
                let shot = s.shot();
                // 侧栏右边、添加那一行下面，到提示条为止
                let pixel = |x: usize, y: usize| &shot[(y * 760 + x) * 4..][..4];
                let mut below = (130..480).flat_map(|y| (200..740).map(move |x| (x, y)));
                below.all(|(x, y)| pixel(x, y) == pixel(200, 470))
            };
            assert!(blank(false), "还不知道就说没有");
            assert!(!blank(true), "没说");
        });
    }

    /// 切完订阅列表会重排：焦点不能留在原来那一行，那里已经是另一份，再按一次回车就切走了
    #[test]
    fn a_second_enter_does_not_switch_to_another_subscription() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let row = |id: &str, active| crate::SubRow {
                id: id.into(),
                name: id.into(),
                active,
                ..Default::default()
            };
            let rows = Rc::new(VecModel::from(vec![
                row("a", true),
                row("b", false),
                row("c", false),
            ]));
            b.set_subs(ModelRc::from(rows.clone()));
            let asked = Rc::new(RefCell::new(Vec::<String>::new()));
            let log = asked.clone();
            b.on_activate_sub(move |id| log.borrow_mut().push(id.into()));
            let log = asked.clone();
            b.on_update_sub(move |id| log.borrow_mut().push(format!("更新 {id}")));
            s.open(2);
            // 最后一行从后往前：删除、脚本、覆写、编辑、更新、设为当前
            for _ in 0..6 {
                s.press(Key::Backtab);
            }
            let enter = || {
                s.pass(Duration::from_secs(1));
                s.shot();
                s.press(Key::Return);
                asked.take()
            };
            assert_eq!(enter(), ["c"]);
            // 没切成，列表不动：焦点还在，再按就是再试
            assert_eq!(enter(), ["c"]);
            sync(
                &rows,
                vec![row("c", true), row("a", false), row("b", false)],
            );
            assert!(enter().is_empty(), "切到别的去了");
            s.press(Key::Tab);
            assert_eq!(enter(), ["更新 c"], "Tab 从第一行接着走");
        });
    }

    /// 行内确认：在原来的按钮上连点两下，点在它的哪里都不能把事情做成。中英文按钮的宽窄不一样，都试
    #[test]
    fn a_double_click_confirms_nothing() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let done = Rc::new(RefCell::new(Vec::<&str>::new()));
            macro_rules! log {
                ($on:ident($($a:tt)?), $what:literal) => {{
                    let done = done.clone();
                    b.$on(move |$($a)?| done.borrow_mut().push($what));
                }};
            }
            log!(on_remove_sub(_), "删订阅");
            log!(on_remove_site(_), "删网站");
            log!(on_remove_rule(_), "删规则");
            log!(on_remove_script(_), "删脚本");
            for on in ["开关规则", "开关脚本"] {
                let done = done.clone();
                match on {
                    "开关规则" => b.on_set_rule(move |_, _| done.borrow_mut().push(on)),
                    _ => b.on_set_script(move |_, _| done.borrow_mut().push(on)),
                }
            }
            log!(on_uninstall_service(), "卸载服务");
            log!(on_restore_backup(_), "恢复备份");
            log!(on_remove_backup(_), "删备份");
            log!(on_remove_webdav(), "移除 WebDAV");
            log!(on_upgrade(), "升级");
            log!(on_reset_mcp_token(), "重置令牌");
            let (wk, log) = (s.w.as_weak(), done.clone());
            let ask = move |n| wk.unwrap().global::<crate::Bridge>().set_conns_confirm(n);
            let (cancel, confirm) = (ask.clone(), ask.clone());
            b.on_conns_disconnect(move || ask(3));
            b.on_conns_cancel(move || cancel(0));
            b.on_conns_confirm_disconnect(move || {
                confirm(0);
                log.borrow_mut().push("断开连接");
            });

            let sub = |id: &str, active| crate::SubRow {
                id: id.into(),
                name: id.into(),
                active,
                ..Default::default()
            };
            let subs = vec![sub("a", true), sub("b", false)];
            b.set_subs(ModelRc::new(VecModel::from(subs)));
            b.set_sites(ModelRc::new(VecModel::from(vec![crate::SiteRow {
                name: "a".into(),
                ..Default::default()
            }])));
            b.set_backups(ModelRc::new(VecModel::from(vec![crate::BackupRow {
                name: "a.json".into(),
                when: "2 小时前".into(),
                ..Default::default()
            }])));
            b.set_rules_state(1);
            b.set_can_add_rules(true);
            b.set_rules(ModelRc::new(VecModel::from(vec![crate::RuleRow {
                index: 1,
                own: true,
                switchable: true,
                target: "PROXY".into(),
                ..Default::default()
            }])));
            b.set_scripts(ModelRc::new(VecModel::from(vec![crate::ScriptRow {
                id: "a".into(),
                name: "a".into(),
                on: true,
                ..Default::default()
            }])));
            b.set_webdav_set(true);
            b.set_service_removable(true);
            b.set_app_newer("9.9.9".into());
            b.set_can_upgrade(true);
            b.set_conns_open_count(123);
            b.set_conns_filter("a".into());

            let fresh = |page| {
                s.open(0);
                // 这两处的确认状态不在页面里，换页不会没
                b.set_conns_confirm(0);
                b.set_rules_asked(0);
                s.open(page);
            };
            for lang in ["", "en"] {
                slint::select_bundled_translation(lang).unwrap();
                // 页、设置页的页签、从最后往回数第几个是要点的那个
                for (what, page, tab, back) in [
                    ("删订阅", 2, 0, 1),
                    ("断开连接", 3, 0, 11),
                    ("删规则", 4, 0, 5),
                    ("删脚本", 7, 2, 2),
                    ("删网站", 6, 0, 4),
                    ("卸载服务", 7, 1, 1),
                    ("移除 WebDAV", 7, 3, 4),
                    ("删备份", 7, 3, 9),
                    ("恢复备份", 7, 3, 10),
                    ("重置令牌", 7, 5, 3),
                ] {
                    b.set_running(page == 3 || page == 4);
                    s.w.set_settings_tab(tab);
                    fresh(page);
                    (0..back).for_each(|_| s.press(Key::Backtab));
                    s.settle();
                    s.double_click();
                    assert_eq!(done.take(), [""; 0], "{what} {lang}");
                    // Esc 等于“取消”，焦点回到刚才的按钮：下面再按回车又问一次
                    s.enter();
                    s.press(Key::Escape);
                    s.settle();
                    assert_eq!(done.take(), [""; 0], "Esc {what} {lang}");
                    // 慢慢点就做得成：焦点在“取消”上，前一个是“确认”
                    s.enter();
                    s.back_and_enter(1);
                    assert_eq!(done.take(), [what], "{lang}");
                    // 在“取消”上连点两下：第二下不能点到后面露出来的开关
                    for part in [0.1, 0.5, 0.9] {
                        fresh(page);
                        s.back_and_enter(back);
                        let ((left, right), (top, bottom)) = s.focused_box();
                        let (x, y) = (left + (right - left) * part, (top + bottom) / 2.);
                        s.click(x, y);
                        s.shot();
                        s.pass(Duration::from_millis(200));
                        s.click(x, y);
                        s.settle();
                        assert_eq!(done.take(), [""; 0], "取消 {what} {lang} {part}");
                    }
                }
            }
        });
    }

    /// 规则页下面选节点不支持的 UDP 怎么办：点哪段发哪个值，点当前的不发。直连用警告色提醒。
    /// sing-box 订阅用不上，没有这张卡片
    #[test]
    fn rules_choose_what_to_do_with_udp() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let sent = Rc::new(RefCell::new(Vec::<String>::new()));
            let log = sent.clone();
            b.on_set_leftover_udp(move |c| log.borrow_mut().push(c.into()));
            b.set_running(true);
            b.set_can_add_rules(true);
            b.set_rules_state(1);
            // 侧栏的图标里本来就有黄色，只看页面
            let warned = || {
                s.settle();
                let shot = s.shot();
                let mut page = shot.chunks(4).enumerate().filter(|(i, _)| i % 760 >= 177);
                page.any(|(_, p)| p[0] > 170 && p[1] > 120 && p[2] < 110)
            };
            // 焦点顺序里最后三个是这三段
            let choose = |back| {
                s.open(0);
                s.open(4);
                s.back_and_enter(back);
                sent.take()
            };
            for (current, want) in [
                ("reject", ["", "proxy", "direct"]),
                ("proxy", ["reject", "", "direct"]),
                ("direct", ["reject", "proxy", ""]),
            ] {
                b.set_leftover_udp(current.into());
                for (back, want) in [3, 2, 1].into_iter().zip(want) {
                    assert_eq!(choose(back).join(" "), want, "{current} 倒数第 {back}");
                }
                assert_eq!(warned(), current == "direct", "{current}");
            }
            b.set_can_add_rules(false);
            for back in 1..=3 {
                assert_eq!(choose(back), [""; 0], "sing-box 倒数第 {back}");
            }
            assert!(!warned(), "sing-box");
        });
    }

    /// 旧托盘的应答里没有 `leftover_udp`（读出来是空串），按“拦截”显示
    #[test]
    fn leftover_udp_comes_from_the_tray() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            for (got, want) in [("direct", "direct"), ("", "reject")] {
                let mut status = model::tests::status(false, None, None);
                status.leftover_udp = got.into();
                let v = Snapshot {
                    status,
                    subs: Vec::new(),
                    proxies: Value::Null,
                    read_at: Instant::now(),
                    sets: Vec::new(),
                    lan: Default::default(),
                    nics: Default::default(),
                    backups: Vec::new(),
                };
                apply(&s.w, Ok(v));
                assert_eq!(b.get_leftover_udp(), want, "{got:?}");
            }
        });
    }

    /// ⌘1 到 ⌘8 换页，⌘F 到当前页的筛选框、把旧的选中，⌘W 关窗。录热键时都让开
    #[test]
    fn shortcuts_work_from_anywhere() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_running(true);
            let closed = Rc::new(Cell::new(0));
            let count = closed.clone();
            b.on_close_window(move || count.set(count.get() + 1));
            // 测试里和 macOS 上的 ⌘ 都叫 Control
            let command = |key: char| {
                s.key(Key::Control, true);
                s.press(key);
                s.key(Key::Control, false);
                s.settle();
            };
            for page in (0..8).rev() {
                command(char::from(b'1' + page));
                assert_eq!(s.w.get_page(), i32::from(page));
            }
            let filters = || {
                [
                    b.get_nodes_filter(),
                    b.get_conns_filter(),
                    b.get_rules_filter(),
                    b.get_logs_filter(),
                ]
            };
            for (i, page) in ['2', '4', '5', '6'].into_iter().enumerate() {
                command(page);
                for typed in ["x", "y"] {
                    command('f');
                    s.press(typed);
                    assert_eq!(filters()[i], typed, "第 {page} 页");
                }
            }
            command('w');
            assert_eq!(closed.get(), 1);

            // 后退：Windows、Linux 是 Alt+←，macOS 是 ⌘[。用编辑订阅页当二级页
            // 先换页再打开：没改过的编辑页换页时会被关掉
            let edit = || {
                s.open(2);
                b.set_editing(crate::SubRow {
                    id: "a".into(),
                    ..Default::default()
                });
                s.settle();
                assert_eq!(b.get_editing().id, "a");
            };
            let go_back = |modifier: Key, key: SharedString| {
                s.key(modifier, true);
                s.press(key);
                s.key(modifier, false);
                s.settle();
            };
            let keys: [(bool, Key, SharedString); 2] = [
                (false, Key::Alt, Key::LeftArrow.into()),
                (true, Key::Control, "[".into()),
            ];
            for (mac, modifier, key) in keys.clone() {
                b.set_app_menu(mac);
                edit();
                go_back(modifier, key);
                assert_eq!(b.get_editing().id, "", "macOS: {mac}");
            }

            edit();
            let page = s.w.get_page();
            b.set_recording("tun".into());
            for (mac, modifier, key) in keys {
                b.set_app_menu(mac);
                s.settle();
                go_back(modifier, key);
            }
            command('1');
            command('w');
            assert_eq!((s.w.get_page(), closed.get()), (page, 1), "录热键时抢了键");
            assert_eq!(b.get_editing().id, "a", "录热键时抢了后退");
        });
    }

    /// 设置页的子页（流量隧道、MCP 日志）开着时点应用菜单的“关于”“设置…”：页码本来就是 7，
    /// 得自己收起子页
    #[test]
    fn app_menu_leaves_a_settings_sub_page() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_app_menu(true);
            // 指针挪到空处，不留悬停的底色
            let shot = || {
                s.point(1., 300.);
                s.settle();
                s.shot()
            };
            let fresh = |tab| {
                s.w.set_settings_tab(tab);
                s.open(0);
                s.open(7);
                shot()
            };
            for (what, tab, key, n) in [
                ("流量隧道", 1, Key::Tab, 21),
                ("MCP 日志", 5, Key::Backtab, 1),
            ] {
                // “窗口”菜单里的第二、三项
                for (item, y, want) in [("关于", 94., 7), ("设置…", 126., tab)] {
                    let plain = fresh(want);
                    let entry = fresh(tab);
                    (0..n).for_each(|_| s.press(key));
                    s.enter();
                    assert!(shot() != entry, "{what}：没打开");
                    s.click(72., 19.);
                    s.settle();
                    s.click(130., y);
                    s.settle();
                    assert_eq!(s.w.get_settings_tab(), want, "{what} → {item}");
                    assert!(shot() == plain, "{what} → {item}：子页还开着");
                }
            }
        });
    }

    /// 后退只关开着的二级页（节点集、规则集、流量隧道、MCP 日志、编辑订阅），焦点回到入口
    #[test]
    fn going_back_closes_only_the_second_level() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_running(true);
            let sets = ModelRc::new(VecModel::from(vec![crate::SetRow {
                name: "甲".into(),
                ..Default::default()
            }]));
            b.set_node_sets(sets.clone());
            b.set_rule_sets(sets);
            let wk = s.w.as_weak();
            b.on_edit_sub(move |row| {
                let w = wk.unwrap();
                let b = w.global::<crate::Bridge>();
                b.set_edit_name(row.name.clone());
                b.set_editing(row);
            });
            b.set_subs(ModelRc::new(VecModel::from(vec![crate::SubRow {
                id: "a".into(),
                name: "a".into(),
                active: true,
                ..Default::default()
            }])));
            let back = || {
                s.w.invoke_go_back();
                s.settle();
            };

            // 没开二级页：哪一页都不动
            for page in 0..8 {
                s.open(page);
                let moved = s.changed_rows(|| s.w.invoke_go_back());
                assert_eq!((moved, s.w.get_page()), (None, page), "第 {page} 页");
            }

            // 把焦点放到入口上：换一页再回来就没有焦点了，再按键走过去
            let enter_from = |page, tab, key: Key, n| {
                s.w.set_settings_tab(tab);
                s.open(0);
                s.open(page);
                (0..n).for_each(|_| s.press(key));
                s.settle();
            };
            for (what, page, tab, key, n) in [
                ("节点集", 1, 0, Key::Tab, 9),
                ("规则集", 4, 0, Key::Tab, 9),
                ("流量隧道", 7, 1, Key::Tab, 21),
                ("MCP 日志", 7, 5, Key::Backtab, 1),
                ("编辑订阅", 2, 0, Key::Backtab, 3),
            ] {
                enter_from(page, tab, key, n);
                let entry = s.shot();
                s.enter();
                let inside = s.shot();
                assert!(inside != entry, "{what}：没打开");
                // 更新弹窗开着：不动它下面的页。弹窗一开一关会挪焦点，先空开一次作对照
                let popup = |during: &dyn Fn()| {
                    b.set_update_open(true);
                    s.settle();
                    during();
                    b.set_update_open(false);
                    s.settle();
                    s.shot()
                };
                let untouched = popup(&|| ());
                assert!(popup(&back) == untouched, "{what}：弹窗开着也退了");
                back();
                assert!(s.shot() != untouched, "{what}：没退");
                assert_eq!(s.w.get_page(), page, "{what}");
                s.enter();
                assert!(s.shot() == inside, "{what}：焦点没回到入口");
                back();
            }

            // 有改动没保存：先问，问着的时候是继续编辑，同 Esc
            enter_from(2, 0, Key::Backtab, 3);
            s.enter();
            b.set_edit_name("新的".into());
            s.settle();
            let draft = || (b.get_editing().id, b.get_edit_name());
            let kept = (SharedString::from("a"), SharedString::from("新的"));
            back();
            assert_eq!(draft(), kept);
            let asked = s.shot();
            back();
            assert!(s.shot() != asked, "问题没收起");
            assert_eq!(draft(), kept);
            // 切走之后草稿还在，别的页上后退碰不到它
            s.open(0);
            back();
            assert_eq!(draft(), kept);
            // 再问一次：焦点在“继续编辑”上，前一个是“放弃改动”
            s.open(2);
            back();
            s.back_and_enter(1);
            assert_eq!(b.get_editing().id, "", "没问");
        });
    }

    /// 连接页“排序、协议、出口”那一行在宽字体下比页面宽时，整页跟着变宽，右边的东西被挤出窗口
    #[test]
    fn wide_fonts_do_not_widen_the_connections_page() {
        on_screen(|s| {
            s.wide_font();
            let b = s.w.global::<crate::Bridge>();
            b.set_running(true);
            b.set_conns_open_count(3);
            b.set_conns_closed_count(2);
            // 760 是窗口最小宽度；600 当作比哪种字体都宽的字体
            for width in [760, 600] {
                s.w.window().set_size(slint::PhysicalSize::new(width, 520));
                for lang in ["", "en"] {
                    slint::select_bundled_translation(lang).unwrap();
                    for closed in [false, true] {
                        b.set_conns_closed_tab(closed);
                        s.open(3);
                        // 标题行里最右的按钮：页面四周留 20
                        assert_eq!(
                            s.right_edge(20..56),
                            Some(width as usize - 21),
                            "“{lang}” 宽 {width}，已关闭页签 {closed}"
                        );
                    }
                }
            }
        });
    }

    /// 备份的文件名是个断不开的长词，英文的按钮又宽：整个页签比页面宽，冒出横向滚动条
    #[test]
    fn backup_names_do_not_widen_the_settings_page() {
        on_screen(|s| {
            s.wide_font();
            // 拉高到不用竖着滚：竖滚动条画在右边的留白里
            s.w.window().set_size(slint::PhysicalSize::new(760, 1000));
            let b = s.w.global::<crate::Bridge>();
            b.set_backups(ModelRc::new(VecModel::from(vec![crate::BackupRow {
                name: "a".into(),
                when: "23 h ago".into(),
                detail: "cantabox-20270101T123456Z.json · 20 KB".into(),
            }])));
            s.w.set_settings_tab(3);
            for lang in ["", "en"] {
                slint::select_bundled_translation(lang).unwrap();
                s.open(7);
                assert_eq!(s.right_edge(20..980), Some(739), "“{lang}”");
            }
        });
    }

    /// 连接页的“加规则”：表单挤在列表上面，在哪一行的图标上连点两下都不能点到表单里的“添加”
    #[test]
    fn a_double_click_adds_no_rule() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let (wk, open) = (s.w.as_weak(), Rc::new(Cell::new(0)));
            let count = open.clone();
            b.on_open_rule(move |_| {
                count.set(count.get() + 1);
                wk.unwrap().global::<crate::Bridge>().set_rule_open(true);
            });
            let added = Rc::new(Cell::new(false));
            let flag = added.clone();
            b.on_add_rule(move || flag.set(true));
            b.set_rule_domain("example.com".into());
            b.set_rule_ip("203.0.113.7".into());
            b.set_rule_preview("DOMAIN,example.com,PROXY".into());
            b.set_can_add_rules(true);
            b.set_running(true);
            let row = |i: i32| crate::ConnRow {
                id: format!("{i}").into(),
                can_rule: true,
                ..Default::default()
            };
            b.set_conns(ModelRc::new(VecModel::from_iter((0..6).map(row))));
            for lang in ["", "en"] {
                slint::select_bundled_translation(lang).unwrap();
                s.open(3);
                let closed = open.get();
                let mut hit = Vec::new();
                for y in (110..480).step_by(20) {
                    for x in (635..710).step_by(5) {
                        let before = open.get();
                        s.click(x as f32, y as f32);
                        if open.get() > before {
                            hit.push(x);
                            s.shot();
                            s.click(x as f32, y as f32);
                            assert!(!added.get(), "“{lang}” {x},{y}：加上了");
                            b.set_rule_open(false);
                            s.shot();
                        }
                    }
                }
                assert!(open.get() > closed + 6, "没点到图标");
                // 图标两边都点出去过，才算哪里都试了
                let (first, last) = (hit.iter().min(), hit.iter().max());
                assert!(
                    first > Some(&635) && last < Some(&705),
                    "{first:?}..{last:?}"
                );
            }
        });
    }

    /// 在开始更新的按钮上连点两下，下载马上就开始了，也不能点到冒出来的“取消”
    #[test]
    fn a_double_click_cancels_no_download() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.on_cancel_download(|| panic!("取消了"));
            let started = Rc::new(Cell::new(0));
            let begin = |what: &'static str| {
                let (wk, started) = (s.w.as_weak(), started.clone());
                move || {
                    let w = wk.unwrap();
                    let b = w.global::<crate::Bridge>();
                    started.set(started.get() + 1);
                    b.set_download_what(what.into());
                    b.set_download_text("下载中 0%（0.0 / 29.1 MB）".into());
                }
            };
            b.on_update_geo(begin("geo"));
            let kernels = Rc::new(VecModel::<crate::KernelRow>::default());
            b.set_kernels(ModelRc::from(kernels.clone()));
            let row = |action: &str| crate::KernelRow {
                id: "mihomo".into(),
                title: "mihomo 1.19.0".into(),
                action: action.into(),
                path: "/p/mihomo".into(),
                ..Default::default()
            };
            let (begun, rows, busy) = (begin("mihomo"), kernels.clone(), row("更新中…"));
            b.on_update_kernel(move |_| {
                begun();
                rows.set_row_data(0, busy.clone());
            });
            b.set_can_upgrade(true);
            for lang in ["", "en"] {
                slint::select_bundled_translation(lang).unwrap();
                // 从最后往回数第几个是要点的那个
                for (what, back) in [("geo", 2), ("mihomo", 3)] {
                    for part in [0., 0.5, 1.] {
                        b.set_download_what("".into());
                        b.set_app_status("".into());
                        b.set_app_newer("9.9.9".into());
                        kernels.set_vec([row("更新到 1.19.35")]);
                        s.open(0);
                        s.w.set_settings_tab(4);
                        s.open(7);
                        (0..back).for_each(|_| s.press(Key::Backtab));
                        s.settle();
                        let ((left, right), (top, bottom)) = s.focused_box();
                        let (x, y) = (left + 1. + (right - left - 2.) * part, (top + bottom) / 2.);
                        started.set(0);
                        s.click(x, y);
                        assert_eq!(started.get(), 1, "{what} {lang}：没点到");
                        assert_eq!(b.get_download_what(), what);
                        s.shot();
                        s.pass(Duration::from_millis(120));
                        s.click(x, y);
                    }
                }
            }
        });
    }

    /// 更新弹窗：侧栏提醒和设置页的“查看更新”点开它，Esc 和缺省按钮关掉；
    /// 入口上连点两下什么都不做成，“下载并安装”连点两下只开始一次、点不到“取消”
    #[test]
    fn the_update_dialog_installs_only_from_its_button() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.on_cancel_download(|| panic!("取消了"));
            b.on_open_download(|| panic!("开了下载页"));
            let started = Rc::new(Cell::new(0));
            let (wk, count) = (s.w.as_weak(), started.clone());
            b.on_upgrade(move || {
                count.set(count.get() + 1);
                let w = wk.unwrap();
                let b = w.global::<crate::Bridge>();
                b.set_download_what("CantaBox".into());
                b.set_download_text("下载中 0%（0.0 / 29.1 MB）".into());
            });
            b.set_app_newer("9.9.9".into());
            b.set_can_upgrade(true);
            b.set_upgrade_note("下载 9.9.9 后自动重启，其间几秒流量直连".into());
            // 侧栏最下面那一行
            let remind = || {
                s.click(60., 496.);
                s.settle();
            };
            for lang in ["", "en"] {
                slint::select_bundled_translation(lang).unwrap();
                b.set_download_what("".into());
                started.set(0);
                s.open(0);
                remind();
                assert!(b.get_update_open() && b.get_update_seen(), "{lang}：没点开");
                s.press(Key::Escape);
                s.settle();
                assert!(!b.get_update_open(), "{lang}：Esc 没关");
                // 打开时焦点在“以后再说”上
                remind();
                s.enter();
                assert!(!b.get_update_open() && started.get() == 0, "{lang}");
                // 后一个是“下载并安装”
                remind();
                s.press(Key::Tab);
                s.settle();
                let ((left, right), (top, bottom)) = s.focused_box();
                let (x, y) = ((left + right) / 2., (top + bottom) / 2.);
                s.click(x, y);
                s.shot();
                s.pass(Duration::from_millis(120));
                s.click(x, y);
                s.settle();
                assert!(started.get() >= 1, "{lang}：没点到");
                b.set_update_open(false);
                s.settle();
            }
        });
        // 设置页另开一个窗口：上面关掉弹窗后焦点留在侧栏上
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.on_upgrade(|| panic!("连点两下就装了"));
            b.on_open_download(|| panic!("开了下载页"));
            b.set_app_newer("9.9.9".into());
            b.set_can_upgrade(true);
            for lang in ["", "en"] {
                slint::select_bundled_translation(lang).unwrap();
                s.open(0);
                s.w.set_settings_tab(4);
                s.open(7);
                // “更新”页最后一个是“查看更新”
                s.press(Key::Backtab);
                s.settle();
                let ((left, right), (top, bottom)) = s.focused_box();
                for part in [0.05, 0.5, 0.95] {
                    let (x, y) = (left + (right - left) * part, (top + bottom) / 2.);
                    s.click(x, y);
                    s.shot();
                    s.pass(Duration::from_millis(120));
                    s.click(x, y);
                    s.settle();
                    assert!(b.get_update_open(), "{lang} {part}：没打开，或第二下关掉了");
                    b.set_update_open(false);
                    s.settle();
                }
            }
        });
    }

    /// 按着的时候看得出来，松开就恢复；鼠标、键盘一样
    #[test]
    fn a_held_control_looks_pressed() {
        on_screen(|s| {
            // 侧栏的“首页”：点了还在首页，前后只差按没按着
            let (x, y) = nav(0);
            let position = slint::LogicalPosition::new(x, y);
            let button = slint::platform::PointerEventButton::Left;
            s.send(WindowEvent::PointerMoved { position });
            let hovered = s.shot();
            s.send(WindowEvent::PointerPressed { position, button });
            assert!(s.shot() != hovered, "鼠标按下");
            s.send(WindowEvent::PointerReleased { position, button });
            assert!(s.shot() == hovered, "鼠标松开");

            s.send(WindowEvent::PointerExited);
            let tab = |s: &Screen| s.press(Key::Tab);
            tab(s);
            let focused = s.shot();
            for key in [Key::Space, Key::Return] {
                s.key(key, true);
                assert!(s.shot() != focused, "键盘按下");
                s.key(key, false);
                assert!(s.shot() == focused, "键盘松开");
            }
            // 按着的时候焦点走了，松开的消息就到不了它：回来时不能还是按着的样子
            s.key(Key::Space, true);
            tab(s);
            s.key(Key::Space, false);
            s.key(Key::Backtab, true);
            assert!(s.shot() == focused, "焦点走了又回来");
        });
    }

    /// 按钮在焦点还留着的时候禁用了（“更新中…”），再按回车不能又点一次
    #[test]
    fn a_disabled_button_ignores_keys() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            full_home(&b);
            let clicks = Rc::new(Cell::new(0));
            let count = clicks.clone();
            b.on_update_sub(move |_| count.set(count.get() + 1));
            s.shot();
            // 侧栏八个，首页第一个是订阅的“更新”
            (0..9).for_each(|_| s.press(Key::Tab));
            s.key(Key::Return, true);
            assert_eq!(clicks.get(), 1);
            let mut sub = b.get_active_sub();
            sub.busy = true;
            b.set_active_sub(sub);
            s.key(Key::Return, true);
            assert_eq!(clicks.get(), 1);
        });
    }

    #[test]
    fn sync_keeps_model_in_step() {
        use slint::Model;
        let m = VecModel::from(vec![1, 2, 3]);
        for new in [vec![1, 5, 3], vec![9], vec![], vec![4, 4]] {
            sync(&m, new.clone());
            assert_eq!(m.iter().collect::<Vec<_>>(), new);
        }
    }
}
