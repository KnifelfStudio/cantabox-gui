mod addrule;
mod backups;
mod conns;
mod exitip;
pub(crate) mod live;
mod logs;
// 托盘节点菜单复用 `proxy_groups`
pub(crate) mod model;
mod rules;
mod sets;
mod settings;
mod subs;
mod testpage;
// 托盘的网速复用 `parse`、`speed`
pub(crate) mod traffic;

use crate::engine::Status;
use crate::ipc::{Req, Resp, call};
use crate::kernel::{Api, TEST_TIMEOUT_MS, test_url};
use crate::service::ServiceState;
use model::{
    Delay, Tested, arrange_nodes, banner, current_node, delay_from_history, effective_mode,
    format_usage, headline, keep_group, kind_id, kind_label, node_detail, proxy_groups,
    relative_time, set_of, settle, testable, used_ratio,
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
    nodes: Rc<VecModel<crate::NodeRow>>,
    hotkeys: Rc<VecModel<crate::HotkeyRow>>,
    /// 内核的全部节点和组，见 `Api::nodes`
    proxies: Value,
    /// 代理页选中的组
    group: String,
    delays: Tested,
    testing: bool,
    /// 正在单独测速的节点
    testing_nodes: HashSet<String>,
    /// 正在更新的订阅
    updating: HashSet<SharedString>,
    /// 设置页填的测速地址，空 = 缺省
    test_url: String,
    /// 等着确认的 `clash://` 链接的编号
    import: Option<u64>,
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

/// 首页的当前节点和代理页整个按 `State` 重算一遍（测速结果回来、换组、定时刷新都走这里）
fn render(b: &crate::Bridge<'_>, s: &mut State) {
    render_proxies(b, s);
    let (group, node) = current_node(&s.proxies, &s.mode).unwrap_or((String::new(), "—".into()));
    // 直连模式没有组，也就没有延迟可说
    let (delay, level) = if group.is_empty() {
        Default::default()
    } else {
        let proxy = &s.proxies["proxies"][node.as_str()];
        node_detail(proxy, s.delay_of(&node, proxy))
    };
    b.set_current_group(group.into());
    b.set_current_node(node.into());
    b.set_current_delay(delay.into());
    b.set_current_level(level);
}

fn render_proxies(b: &crate::Bridge<'_>, s: &mut State) {
    let groups = proxy_groups(&s.proxies);
    s.group = keep_group(&s.group, &groups);
    let selected = groups.iter().find(|g| g.name == s.group);
    let proxy = |name: &str| &s.proxies["proxies"][name];
    let delay = |name: &str| match proxy(name) {
        p if testable(p) => s.delay_of(name, p),
        _ => Delay::Unknown,
    };
    let mut names: Vec<_> = selected
        .into_iter()
        .flat_map(|g| &g.all)
        .map(|name| (name.clone(), delay(name)))
        .collect();
    arrange_nodes(&mut names, &b.get_nodes_filter(), &b.get_node_sort());
    let nodes: Vec<crate::Node> = names
        .into_iter()
        .map(|(name, delay)| {
            let (detail, level) = if s.testing_nodes.contains(&name) {
                ("…".into(), 0)
            } else {
                node_detail(proxy(&name), delay)
            };
            crate::Node {
                detail: detail.into(),
                level,
                current: selected.is_some_and(|g| g.now == name),
                testable: testable(proxy(&name)),
                name: name.into(),
            }
        })
        .collect();
    let rows = nodes
        .chunks(2)
        .map(|c| crate::NodeRow {
            left: c[0].clone(),
            right: c.get(1).cloned().unwrap_or_default(),
        })
        .collect();
    b.set_group(s.group.as_str().into());
    b.set_group_manual(selected.is_some_and(|g| g.manual));
    b.set_testing(s.testing);
    let groups = groups
        .iter()
        .map(|g| crate::GroupRow {
            name: g.name.as_str().into(),
            detail: format!(
                "{} · {}",
                if g.manual {
                    tr!("手动", "Manual")
                } else {
                    tr!("自动", "Auto")
                },
                g.now
            )
            .into(),
        })
        .collect();
    sync(&s.groups, groups);
    sync(&s.nodes, rows);
}

/// 整组测速放后台线程，结果按节点名记下
fn test_group(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    let job = STATE.with_borrow_mut(|s| {
        if s.testing {
            return None;
        }
        let api = s.api.clone()?;
        let g = proxy_groups(&s.proxies)
            .into_iter()
            .find(|g| g.name == s.group)?;
        s.testing = true;
        render(&ui.global::<crate::Bridge>(), s);
        Some((api, g, s.active.clone(), test_url(&s.test_url)))
    });
    let Some((api, group, active, url)) = job else {
        return;
    };
    let w = w.clone();
    std::thread::spawn(move || {
        let result = api.group_delay(&group.name, &url, TEST_TIMEOUT_MS);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            STATE.with_borrow_mut(|s| {
                s.testing = false;
                match result {
                    // 测的过程中换了订阅就丢掉：同名节点不是同一个
                    Ok(map) if s.active == active => {
                        for name in group.all {
                            let d = map.get(&name).map_or(Delay::Timeout, |ms| Delay::Ms(*ms));
                            s.delays.insert(name, (d, Instant::now()));
                        }
                    }
                    Ok(_) => {}
                    Err(e) => b.set_message(trf!("测速失败：{e}", "Delay test failed: {e}").into()),
                }
                render(&b, s);
            });
        });
    });
}

/// 只测一个节点，不改选中的
fn test_node(w: &slint::Weak<crate::MainWindow>, name: String) {
    let Some(ui) = w.upgrade() else { return };
    let job = STATE.with_borrow_mut(|s| {
        let api = s.api.clone()?;
        if !s.testing_nodes.insert(name.clone()) {
            return None;
        }
        let set = set_of(&s.proxies["proxies"][name.as_str()]).map(str::to_string);
        render(&ui.global::<crate::Bridge>(), s);
        Some((api, set, s.active.clone(), test_url(&s.test_url)))
    });
    let Some((api, set, active, url)) = job else {
        return;
    };
    let w = w.clone();
    std::thread::spawn(move || {
        let result = api.node_delay(set.as_deref(), &name, &url, TEST_TIMEOUT_MS);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            STATE.with_borrow_mut(|s| {
                // 测的过程中换了订阅就丢掉：同名节点不是同一个
                if s.active != active {
                    return;
                }
                s.testing_nodes.remove(&name);
                match result {
                    Ok(ms) => {
                        let d = ms.map_or(Delay::Timeout, Delay::Ms);
                        s.delays.insert(name, (d, Instant::now()));
                    }
                    Err(e) => b.set_message(trf!("测速失败：{e}", "Delay test failed: {e}").into()),
                }
                render(&b, s);
            });
        });
    });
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
    /// 局域网里的设备该填的地址，没开是空
    lan: String,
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
    let subs = subs
        .into_iter()
        .map(|m| crate::SubRow {
            ratio: used_ratio(m.used, m.total),
            updated: relative_time(m.updated_at, now).into(),
            active: status.active.as_deref() == Some(&m.id),
            usage: format_usage(m.used, m.total, m.expire).into(),
            error: m.error.as_deref().map(headline).unwrap_or_default().into(),
            busy: false,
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
    // 在后台线程里取：Windows 上要解析计算机名
    let lan = match status.allow_lan {
        true => model::lan_text(&crate::platform::lan_addrs(), status.mixed_port),
        false => String::new(),
    };
    Ok(Snapshot {
        backups,
        lan,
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
    let Ok(mut v) = v else {
        return;
    };
    let st = v.status;
    b.set_loaded(true);
    b.set_running(st.running);
    b.set_compat(st.compat.clone().unwrap_or_default().into());
    b.set_mode(effective_mode(&st).into());
    b.set_mode_switch(st.mode_switch);
    b.set_system_proxy(st.system_proxy);
    b.set_mixed_port(st.mixed_port.into());
    b.set_http_port(st.http_port.into());
    b.set_socks_port(st.socks_port.into());
    b.set_allow_lan(st.allow_lan);
    b.set_lan_address(v.lan.into());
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
    b.set_script(st.script);
    b.set_script_error(
        st.script_error
            .as_deref()
            .map(model::headline)
            .unwrap_or_default()
            .into(),
    );
    let error = |e: &Option<String>| e.as_deref().map(headline).unwrap_or_default();
    b.set_override_error(error(&st.override_error).into());
    b.set_sub_override_error(error(&st.sub_override_error).into());
    backups::show(&b, &st, &v.backups);
    settings::show_updates(&b, &st);
    b.set_theme(st.theme.as_str().into());
    b.set_lang(st.lang.as_str().into());
    crate::i18n::set(&st.lang);
    crate::i18n::select_ui();
    b.set_test_url(st.test_url.as_str().into());
    b.set_silent_start(st.silent_start);
    b.set_close_on_switch(st.close_on_switch);
    b.set_tray_speed(st.tray_speed);
    b.set_node_sort(st.node_sort.as_str().into());
    b.set_auto_test(i32::try_from(st.auto_test_min).unwrap_or(0));
    let rows = model::hotkey_rows(&st.hotkeys, &st.hotkey_errors, std::env::consts::OS);
    STATE.with_borrow(|s| sync(&s.hotkeys, rows));
    let (title, note, level, removable) = model::service_text(st.service);
    b.set_service_title(title.into());
    b.set_service_note(note.into());
    b.set_service_level(level);
    b.set_service_removable(removable);
    b.set_service_outdated(st.service == ServiceState::Outdated);
    b.set_active_sub(
        v.subs
            .iter()
            .find(|r| r.active)
            .cloned()
            .unwrap_or_default(),
    );
    STATE.with_borrow_mut(|s| {
        if s.active != st.active {
            s.active = st.active.clone();
            s.delays.clear();
            s.testing_nodes.clear();
            sets::reset();
            s.group.clear();
        }
        s.api = api_of(&st);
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
        sync(&s.subs, v.subs);
        render(&b, s);
    });
    // sing-box 订阅不过覆写，加不了规则
    let kind = b.get_active_sub().kind;
    b.set_can_add_rules(!kind.is_empty() && kind != kind_label("singbox"));
    subs::show_import(w, st.import.clone());
    testpage::status(w, &st);
    let relay = st.relay.clone().map(|(port, secret)| Api { port, secret });
    live::status(w, api_of(&st), relay);
}

/// 开关 TUN 单独处理：可能一直停在系统授权框上，期间开关要禁用，定时刷新不能把提示清掉
fn set_tun(w: &slint::Weak<crate::MainWindow>, l: &Link, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let ready = STATE.with_borrow(|s| s.service == Some(ServiceState::Ready));
    let pending = if on && !ready {
        tr!("等待管理员授权…", "Waiting for administrator approval…")
    } else {
        tr!("正在切换…", "Switching…")
    };
    ui.global::<crate::Bridge>().set_tun_pending(pending.into());
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let msg = match l.call(Req::SetTun(on)) {
            Ok(Resp::Err(e)) | Err(e) => headline(&e),
            Ok(_) if on => tr!("已开启 TUN", "TUN turned on").into(),
            Ok(_) => tr!("已关闭 TUN", "TUN turned off").into(),
        };
        let ui = w.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                ui.global::<crate::Bridge>().set_tun_pending("".into());
            }
        });
        reload(&w, &l, Some(msg));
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
fn reload(w: &slint::Weak<crate::MainWindow>, l: &Link, message: Option<String>) {
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let v = load(&l);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            if let Some(m) = message {
                w.global::<crate::Bridge>().set_message(m.into());
            }
            apply(&w, v);
        });
    });
}

fn act(w: &slint::Weak<crate::MainWindow>, l: &Link, req: Req, ok: &'static str) {
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let msg = match l.call(req) {
            Ok(Resp::Err(e)) | Err(e) => headline(&e),
            Ok(_) => ok.to_string(),
        };
        reload(&w, &l, Some(msg));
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
            reload(&w, &l, None);
        }
    });
}

/// 窗口进程：关窗后事件循环退出，进程随之退出。
pub fn run() -> Result<(), Box<dyn Error>> {
    // 软件渲染比 femtovg 省约 70 MB（见 docs/superpowers/phase1/report.md）；SLINT_BACKEND 可覆盖
    if std::env::var_os("SLINT_BACKEND").is_none() {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select()?;
    }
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
    crate::i18n::select_ui();
    let bridge = w.global::<crate::Bridge>();
    answer_system_light(&w);
    bridge.set_theme(settings.theme.into());
    bridge.set_lang(settings.lang.into());
    bridge.set_node_sort(settings.node_sort.into());
    bridge.set_data_dir(link.dir.display().to_string().into());
    bridge.set_app_version(env!("CARGO_PKG_VERSION").into());
    bridge.set_mono_font(crate::platform::MONO_FONT.into());
    bridge.set_speed_in_title(crate::platform::SPEED_IN_TITLE);
    bridge.set_store_shown(crate::platform::STORE_APPS);
    STATE.with_borrow(|s| {
        bridge.set_subs(ModelRc::from(s.subs.clone()));
        bridge.set_groups(ModelRc::from(s.groups.clone()));
        bridge.set_nodes(ModelRc::from(s.nodes.clone()));
        bridge.set_hotkeys(ModelRc::from(s.hotkeys.clone()));
    });
    let wk = w.as_weak();
    macro_rules! hook {
        ($on:ident, |$($a:ident),*| $req:expr, $ok:expr) => {{
            let (wk, l) = (wk.clone(), link.clone());
            w.global::<crate::Bridge>()
                .$on(move |$($a),*| act(&wk, &l, $req, $ok));
        }};
    }
    hook!(
        on_add_sub,
        |n, u, k| Req::AddSub {
            name: n.to_string(),
            url: u.to_string(),
            kind: kind_id(&k).into(),
            ua: None
        },
        tr!("已添加订阅", "Subscription added")
    );
    hook!(
        on_activate_sub,
        |id| Req::Activate(id.to_string()),
        tr!("已切换订阅", "Subscription switched")
    );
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
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_set_system_proxy(move |on| {
            let ok = if on {
                tr!("已开启系统代理", "System proxy turned on")
            } else {
                tr!("已关闭系统代理", "System proxy turned off")
            };
            act(&wk, &l, Req::SetSystemProxy(on), ok);
        });
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_set_tun(move |on| set_tun(&wk, &l, on));
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_retry(move || {
            // 重新应用当前订阅
            if let Some(id) = STATE.with_borrow(|s| s.active.clone()) {
                act(&wk, &l, Req::Activate(id), tr!("已重试", "Retried"));
            }
        });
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
            act(&wk, &l, req, tr!("已切换节点", "Node switched"));
        });
    }
    {
        let wk = wk.clone();
        bridge.on_test_group(move || test_group(&wk));
    }
    {
        let wk = wk.clone();
        bridge.on_test_node(move |name| test_node(&wk, name.into()));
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
            act(&wk, &l, Req::SetNodeSort(sort.into()), "");
        });
    }
    live::wire(&w);
    addrule::wire(&w, &link);
    sets::wire(&w, &link);
    settings::wire(&w, &link);
    backups::wire(&w, &link);
    subs::wire(&w, &link);
    testpage::wire(&w, &link);
    exitip::wire(&w);
    reload(&wk, &link, None);
    watch_traffic(wk.clone(), link.clone());
    let timer = slint::Timer::default();
    {
        let (wk, l) = (wk.clone(), link.clone());
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(5),
            move || reload(&wk, &l, None),
        );
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        come_forward_when_told(wk, l);
    }
    // 窗口和托盘是同一个应用的两个进程，系统把链接交给哪个不一定
    {
        let l = link.clone();
        crate::macos::on_open_url(move |url| {
            let l = l.clone();
            // 托盘收到后会让我们到前台
            std::thread::spawn(move || {
                let _ = l.call(Req::OpenLink(crate::ipc::Secret(url)));
            });
        });
    }
    bridge.on_theme_applied(|theme| crate::macos::set_chrome(&theme));
    // 启动时的那次要等事件循环起来（winit 之后才认外观设置）
    {
        let wk = wk.clone();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(w) = wk.upgrade() {
                crate::macos::set_chrome(&w.global::<crate::Bridge>().get_theme());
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
    use slint::private_unstable_api::re_exports;
    use std::cell::Cell;

    /// 把真的界面画到内存里（订阅页：自绘的、自带的控件都有），给出最后一步的样子。每一步是（选的外观，系统报告的外观）。
    /// 第一步设好就画，不转事件循环，也不等：就是打开窗口的第一帧。后面的是运行中切换，等自带控件的颜色过渡完
    fn drawn(steps: &[(&'static str, re_exports::ColorScheme)]) -> Vec<u8> {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        struct Screen(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>);
        impl slint::platform::Platform for Screen {
            fn create_window_adapter(
                &self,
            ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
            fn duration_since_start(&self) -> Duration {
                self.1.get()
            }
        }
        let steps = steps.to_vec();
        // Slint 的平台按线程各有一份，各用各的线程就互不影响
        std::thread::spawn(move || {
            let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            let clock = Rc::new(Cell::new(Duration::ZERO));
            slint::platform::set_platform(Box::new(Screen(screen, clock.clone()))).unwrap();
            let w = crate::MainWindow::new().unwrap();
            w.window().set_size(slint::PhysicalSize::new(760, 520));
            w.set_page(2);
            answer_system_light(&w);
            w.show().unwrap();
            let shot = || w.window().take_snapshot().unwrap().as_bytes().to_vec();
            let mut last = Vec::new();
            for (i, (theme, system)) in steps.into_iter().enumerate() {
                re_exports::WindowInner::from_pub(w.window())
                    .context()
                    .set_color_scheme(system);
                w.global::<crate::Bridge>().set_theme(theme.into());
                last = shot();
                if i > 0 {
                    clock.set(clock.get() + Duration::from_secs(1));
                    slint::platform::update_timers_and_animations();
                    last = shot();
                }
            }
            last
        })
        .join()
        .unwrap()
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
