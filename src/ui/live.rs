//! 连接、规则、日志三页（4b）的接线：读内核、记住页面状态、把结果写进 `Bridge`。
//! 判断在 `rules.rs` 等纯函数模块里。
use super::notice::{self, Shown};
use super::{Link, STATE, act_then, conns, logs, rules, sets, sync};
use crate::engine::RuleBook;
use crate::ipc::{Req, Resp};
use crate::kernel::Api;
use crate::kernel::follow::Follow;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::BufRead;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 页号，对应 `window.slint`
const HOME_PAGE: i32 = 0;
const CONNS_PAGE: i32 = 3;
const RULES_PAGE: i32 = 4;
const LOGS_PAGE: i32 = 5;

/// 后台线程与 UI 线程共用。后台只往这里写，UI 线程按定时器来看：
/// 逐条投递到事件循环的话，连接和日志一多界面就堵住了
#[derive(Default)]
struct Shared {
    /// 主内核的控制接口，没在跑为 None
    main: Mutex<Option<Api>>,
    /// 兼容模式下 sing-box 中转的控制接口
    relay: Mutex<Option<Api>>,
    /// 连接记录和它的版本号
    conns: Mutex<(conns::Book, u64)>,
    /// 内核启动以来的上传、下载，内核没在跑为 None
    totals: Mutex<Option<(u64, u64)>>,
    logs: Mutex<logs::Book>,
    /// 日志读取线程的代号：换级别时加一，旧线程读到下一行就退出
    log_readers: AtomicU64,
}

/// 暂停时定住的两张表
struct Frozen {
    active: Vec<conns::Entry>,
    closed: VecDeque<conns::Entry>,
    /// 暂停时的下一个序号
    seq: u64,
    /// 暂停的时刻，时长停在这里
    at: u64,
}

thread_local! {
    static VIEW: RefCell<View> = RefCell::default();
}

/// 只在 UI 线程上用
#[derive(Default)]
struct View {
    shared: Arc<Shared>,
    timer: slint::Timer,
    conns: Rc<VecModel<crate::ConnRow>>,
    /// 当前订阅里算直连的出站，见 `model::exits`
    direct: HashSet<String>,
    /// 画过的版本号
    conns_drawn: u64,
    /// 屏幕上的这些连接（定住顺序时照它刷新），和排出它时的下一个序号
    shown_conns: Vec<conns::Entry>,
    shown_seq: u64,
    /// 指针停在列表上
    conns_hover: bool,
    /// 键盘焦点所在的那一行的连接 id
    conns_focus: String,
    frozen: Option<Frozen>,
    /// 等确认断开的连接，第一次点击时定下
    confirm: Vec<String>,
    logs: Rc<VecModel<crate::LogRow>>,
    /// 屏幕上的这些行，复制时照它来
    shown_logs: Vec<logs::Line>,
    /// 画过的序号
    logs_drawn: u64,
    /// 暂停时定住的行和当时的下一个序号
    frozen_logs: Option<(VecDeque<logs::Line>, u64)>,
    /// 读日志流时用的是不是 debug 级
    log_debug: bool,
    rules: Rc<VecModel<crate::RuleRow>>,
    all_rules: Vec<rules::Rule>,
    /// 其中自己加的是哪几行，见 `rules::own_rows`
    own_rules: HashMap<usize, String>,
    /// 读规则时用着的订阅
    rules_sub: String,
    /// 读规则时还要问托盘哪些是自己加的
    link: Option<Link>,
    /// 每次发起读取或丢弃结果加一，过期的应答不用
    rules_gen: u64,
    /// 上次看到的 `Status.applied`
    applied: u64,
    /// 首页的内核内存：首页看得见才连着
    memory: Follow,
    used: Option<u64>,
}

/// `/memory` 的一行。0 是还没量
pub fn memory(line: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v["inuse"].as_u64().filter(|b| *b > 0)
}

/// 首页流量卡片里的（连接数, 内核内存），没有的是“—”。内核没跑时连接数给 `None`，内存也不作数
fn core_info(conns: Option<usize>, used: Option<u64>) -> (String, String) {
    let none = || "—".to_string();
    let used = used.filter(|_| conns.is_some());
    (
        conns.map_or_else(none, |n| n.to_string()),
        used.map_or_else(none, conns::size),
    )
}

fn home_seen(page: i32, minimized: Option<bool>, visible: Option<bool>) -> bool {
    page == HOME_PAGE && minimized != Some(true) && visible != Some(false)
}

/// 首页的连接数、内核内存和本次总流量。后两样用连接页本来就在读的那份，不另外问
fn show_core(w: &crate::MainWindow, v: &mut View) {
    use slint::winit_030::WinitWindowAccessor;
    let ask = |f: fn(&slint::winit_030::winit::window::Window) -> Option<bool>| {
        w.window().with_winit_window(f).flatten()
    };
    let seen = home_seen(
        w.get_page(),
        ask(|w| w.is_minimized()),
        ask(|w| w.is_visible()),
    );
    let (shared, wk) = (v.shared.clone(), w.as_weak());
    v.memory.set(
        seen,
        move || shared.main.lock().unwrap().clone()?.memory().ok(),
        move |turn, line| {
            let (turn, used) = (turn.clone(), line.as_deref().and_then(memory));
            let _ = wk.upgrade_in_event_loop(move |_| {
                if turn.valid() {
                    VIEW.with_borrow_mut(|v| v.used = used);
                }
            });
        },
    );
    if !seen {
        v.used = None;
        return;
    }
    let running = v.shared.main.lock().unwrap().is_some();
    let conns = v.shared.conns.lock().unwrap().0.active.len();
    let (conns, memory) = core_info(running.then_some(conns), v.used);
    let b = w.global::<crate::Bridge>();
    b.set_conns_now(conns.into());
    b.set_core_memory(memory.into());
    let totals = *v.shared.totals.lock().unwrap();
    let size = |b: Option<u64>| b.map_or("—".into(), |b| conns::size(b).into());
    b.set_total_up(size(totals.map(|t| t.0)));
    b.set_total_down(size(totals.map(|t| t.1)));
}

pub(super) fn wire(w: &crate::MainWindow, l: &Link) {
    let b = w.global::<crate::Bridge>();
    VIEW.with_borrow_mut(|v| {
        v.link = Some(l.clone());
        b.set_rules(ModelRc::from(v.rules.clone()));
        b.set_conns(ModelRc::from(v.conns.clone()));
        b.set_logs(ModelRc::from(v.logs.clone()));
        poll_connections(v.shared.clone());
        read_logs(&v.shared, false);
        // 只画当前看得见的页，数据没变就不画
        let wk = w.as_weak();
        v.timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(500),
            move || {
                let Some(w) = wk.upgrade() else { return };
                let b = w.global::<crate::Bridge>();
                VIEW.with_borrow_mut(|v| show_core(&w, v));
                VIEW.with_borrow_mut(|v| match w.get_page() {
                    CONNS_PAGE if v.shared.conns.lock().unwrap().1 != v.conns_drawn => {
                        render_conns(&b, v);
                    }
                    LOGS_PAGE if v.shared.logs.lock().unwrap().seq() != v.logs_drawn => {
                        render_logs(&b, v);
                    }
                    _ => {}
                });
            },
        );
    });
    wire_conns(w);
    wire_logs(w);
    let wk = w.as_weak();
    b.on_page_changed(move |page| {
        let Some(w) = wk.upgrade() else { return };
        notice::page_changed(&w);
        let b = w.global::<crate::Bridge>();
        VIEW.with_borrow_mut(|v| {
            cancel_confirm(&b, v);
            release_rows(v);
            match page {
                CONNS_PAGE => render_conns(&b, v),
                LOGS_PAGE => render_logs(&b, v),
                _ => {}
            }
        });
        if page == RULES_PAGE {
            fetch_rules(&w);
        } else {
            drop_rules();
        }
    });
    let wk = w.as_weak();
    b.on_rules_retry(move || {
        if let Some(w) = wk.upgrade() {
            fetch_rules(&w);
        }
    });
    let wk = w.as_weak();
    b.on_rules_filtered(move || {
        if let Some(w) = wk.upgrade() {
            let b = w.global::<crate::Bridge>();
            // 行会重建，“取消”一出来就抢焦点：不能打着字被它抢走
            b.set_rules_asked(0);
            VIEW.with_borrow(|v| render_rules(&b, v));
        }
    });
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_remove_rule(move |index| remove_rule(&wk, &link, index));
    let (wk, l) = (w.as_weak(), l.clone());
    b.on_set_rule(move |index, on| set_rule(&wk, &l, index, on));
}

/// 每次取到状态快照时调用：内核换了控制接口（起来了、重启了、换了种类）就按需重读
pub fn status(w: &crate::MainWindow, main: Option<Api>, relay: Option<Api>) {
    let changed = VIEW.with_borrow(|v| {
        *v.shared.relay.lock().unwrap() = relay;
        let key = |a: &Option<Api>| a.as_ref().map(|a| (a.port, a.secret.clone()));
        let mut current = v.shared.main.lock().unwrap();
        let changed = key(&current) != key(&main);
        *current = main;
        changed
    });
    if changed {
        // 列表可能整个撤掉过，悬停和焦点的回调不会再来
        VIEW.with_borrow_mut(release_rows);
    }
    if changed && w.get_page() == RULES_PAGE {
        fetch_rules(w);
    }
}

/// 每次取到状态快照时调用：脚本、覆写存了盘是托盘自己应用的，控制接口没变，规则可能变了
pub fn applied(w: &crate::MainWindow, times: u64) {
    let seen = VIEW.with_borrow_mut(|v| std::mem::replace(&mut v.applied, times));
    if seen != times {
        reload_rules(w);
    }
}

/// 每次取到状态快照时调用，参数见 `model::exits`。选着的出口节点没了（换了订阅）改回全部；
/// 一时读不到清单（内核重启中）不动
pub fn exits(w: &crate::MainWindow, nodes: &[String], direct: HashSet<String>) {
    VIEW.with_borrow_mut(|v| v.direct = direct);
    let b = w.global::<crate::Bridge>();
    let chosen = b.get_conns_exit();
    let listed =
        matches!(chosen.as_str(), "" | "DIRECT") || nodes.iter().any(|n| n == chosen.as_str());
    if !listed && !nodes.is_empty() {
        b.set_conns_exit("".into());
        b.invoke_conns_changed();
    }
}

/// 规则或规则集改过了，正看着规则就重读。新的回来之前旧的留着，滚动位置和焦点才不会丢
pub fn reload_rules(w: &crate::MainWindow) {
    if w.get_page() == RULES_PAGE {
        read_rules(w);
    }
}

/// 删自己加的一条（操作反馈设计 §9）。`index` 是行上写的顺序，从 1 起
fn remove_rule(w: &slint::Weak<crate::MainWindow>, l: &Link, index: i32) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let req = VIEW.with_borrow(|v| {
        let line = v.own_rules.get(&usize::try_from(index - 1).ok()?)?;
        Some(Req::RemoveRule {
            sub: v.rules_sub.clone(),
            line: line.clone(),
        })
    });
    let idle = b.get_rules_removing() == 0 && b.get_rules_switching() == 0;
    let Some(req) = req.filter(|_| idle) else {
        return;
    };
    b.set_rules_removing(index);
    let wk = w.clone();
    let busy = tr!("正在删除规则…", "Deleting the rule…");
    let ok = tr!("已删除规则", "Rule deleted");
    act_then(w, l, req, busy, ok, move |b| {
        b.set_rules_removing(0);
        if let Some(w) = wk.upgrade() {
            reload_rules(&w);
        }
    });
}

/// 停用、启用一条。`rules-switching` 在新的列表回来之后才清：开关先是拨过去的样子，不能闪回来
fn set_rule(w: &slint::Weak<crate::MainWindow>, l: &Link, index: i32, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let req = VIEW.with_borrow(|v| {
        let at = usize::try_from(index - 1).ok()?;
        let rule = v.all_rules.get(at).filter(|r| !r.line.is_empty())?;
        Some(Req::SetRule {
            sub: v.rules_sub.clone(),
            line: rule.line.clone(),
            on,
            at,
        })
    });
    let idle = b.get_rules_removing() == 0 && b.get_rules_switching() == 0;
    let Some(req) = req.filter(|_| idle) else {
        return;
    };
    b.set_rules_switching(index);
    let wk = w.clone();
    let busy = tr!("正在应用规则…", "Applying the rules…");
    act_then(w, l, req, busy, "", move |b| {
        match wk.upgrade().filter(|w| w.get_page() == RULES_PAGE) {
            Some(w) => read_rules(&w),
            None => b.set_rules_switching(0),
        }
    });
}

/// 几万条规则不常看，离开页面就还掉
fn drop_rules() {
    VIEW.with_borrow_mut(|v| {
        v.rules_gen += 1;
        v.all_rules = Vec::new();
        v.own_rules = HashMap::new();
        v.rules.set_vec(Vec::new());
    });
}

fn fetch_rules(w: &crate::MainWindow) {
    drop_rules();
    w.global::<crate::Bridge>().set_rules_state(0);
    read_rules(w);
}

fn read_rules(w: &crate::MainWindow) {
    let sub = STATE.with_borrow(|s| s.active.clone()).unwrap_or_default();
    let (api, link, id) = VIEW.with_borrow_mut(|v| {
        v.rules_gen += 1;
        let api = v.shared.main.lock().unwrap().clone();
        (api, v.link.clone(), v.rules_gen)
    });
    // 内核没在跑时页面只写“内核未运行”，跑起来后 `status` 会再来
    let (Some(api), Some(link)) = (api, link) else {
        w.global::<crate::Bridge>().set_rules_switching(0);
        return;
    };
    let w = w.as_weak();
    std::thread::spawn(move || {
        // 条数只是附注，取不到不影响列表
        let providers = api.rule_providers().unwrap_or_default();
        let result = api.rules().map(|v| {
            let home = crate::store::data_dir().join("mihomo");
            let geoip = |code: &str| crate::update::geo::geoip_size(&home, code);
            let list = rules::parse(&v, &providers, geoip);
            // 问不到就都不给删、不给关，规则照样看
            let book = match link.call(Req::Rules) {
                Ok(Resp::Rules(book)) => book,
                _ => RuleBook::default(),
            };
            let list = rules::merge(list, book.lines, book.off);
            let own = rules::own_rows(&list, book.own);
            (list, own)
        });
        let rule_sets = sets::parse(&providers["providers"], sets::now());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            VIEW.with_borrow_mut(|v| {
                if v.rules_gen != id {
                    return;
                }
                sets::show(sets::RULES, rule_sets);
                b.set_rules_switching(0);
                match result {
                    Ok((list, own)) => {
                        v.all_rules = list;
                        v.own_rules = own;
                        v.rules_sub = sub;
                        b.set_rules_asked(0);
                        render_rules(&b, v);
                        b.set_rules_state(1);
                    }
                    Err(e) => {
                        b.set_rules_error(
                            trf!("读取规则失败：{e}", "Cannot read rules: {e}").into(),
                        );
                        b.set_rules_state(2);
                    }
                }
            });
        });
    });
}

fn render_rules(b: &crate::Bridge<'_>, v: &View) {
    let needle = b.get_rules_filter().to_lowercase();
    let rows: Vec<crate::RuleRow> = v
        .all_rules
        .iter()
        .enumerate()
        .filter(|(_, r)| needle.is_empty() || r.matches(&needle))
        .map(|(i, r)| crate::RuleRow {
            index: i as i32 + 1,
            kind: r.kind.as_str().into(),
            payload: r.payload.as_str().into(),
            count: r.count.as_str().into(),
            target: r.target.as_str().into(),
            own: v.own_rules.contains_key(&i),
            switchable: !r.line.is_empty(),
            off: r.off,
        })
        .collect();
    let total = rules::grouped(v.all_rules.len() as u64);
    b.set_rules_summary(if needle.is_empty() {
        trf!("共 {total} 条", "Rules: {total}").into()
    } else {
        trf!(
            "匹配 {} / 共 {total} 条",
            "{} of {total} rules",
            rules::grouped(rows.len() as u64)
        )
        .into()
    });
    // 没变的行不重建：刚拨过的开关还要留着焦点
    sync(&v.rules, rows);
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 开窗期间一直读，停在别的页也读，否则“已关闭”是空的。窗口进程退出时线程一起没了
fn poll_connections(shared: Arc<Shared>) {
    std::thread::spawn(move || {
        loop {
            let api = shared.main.lock().unwrap().clone();
            let read = match api {
                // 取失败不改
                Some(api) => api.connections().ok(),
                // 内核停了，连接自然都断了，总量也归零
                None => Some(Default::default()),
            };
            if let Some(v) = read {
                *shared.totals.lock().unwrap() = conns::totals(&v);
                let relay = shared.relay.lock().unwrap().is_some();
                let list = conns::parse(&v, relay);
                let mut c = shared.conns.lock().unwrap();
                c.0.update(list, Instant::now(), now_secs());
                c.1 += 1;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

fn wire_conns(w: &crate::MainWindow) {
    let b = w.global::<crate::Bridge>();
    // 回调里都是“改状态，再重画”
    macro_rules! on {
        ($setter:ident, |$b:ident, $v:ident| $body:block) => {
            let wk = w.as_weak();
            b.$setter(move || {
                let Some(w) = wk.upgrade() else { return };
                let $b = w.global::<crate::Bridge>();
                VIEW.with_borrow_mut(|$v| {
                    $body
                    render_conns(&$b, $v);
                });
            });
        };
    }
    on!(on_conns_changed, |b, v| {
        cancel_confirm(&b, v);
        v.shown_conns.clear();
        // 换页签或改筛选会销毁行，带焦点的那个收不到“失去”
        v.conns_focus.clear();
    });
    on!(on_conns_pause, |b, v| {
        cancel_confirm(&b, v);
        v.shown_conns.clear();
        v.frozen = match v.frozen {
            Some(_) => None,
            None => {
                let c = v.shared.conns.lock().unwrap();
                Some(Frozen {
                    active: c.0.active.clone(),
                    closed: c.0.closed.clone(),
                    seq: c.0.seq(),
                    at: now_secs(),
                })
            }
        };
    });
    on!(on_conns_clear, |b, v| {
        v.shared.conns.lock().unwrap().0.clear_closed();
        if let Some(f) = &mut v.frozen {
            f.closed.clear();
        }
    });
    on!(on_conns_disconnect, |b, v| {
        v.confirm = (0..v.conns.row_count())
            .filter_map(|i| v.conns.row_data(i))
            .filter(|r| b.get_conns_closed_tab() || !r.closed)
            .map(|r| r.id.into())
            .collect();
        b.set_conns_confirm(v.confirm.len() as i32);
    });
    on!(on_conns_cancel, |b, v| {
        cancel_confirm(&b, v);
    });

    let wk = w.as_weak();
    b.on_conns_hover(move |hover| {
        let Some(w) = wk.upgrade() else { return };
        VIEW.with_borrow_mut(|v| {
            v.conns_hover = hover;
            // 移开就放开，马上换回实时的
            if !hover {
                render_conns(&w.global::<crate::Bridge>(), v);
            }
        });
    });
    // Tab 从一行挪到下一行时“得到”和“失去”两个回调谁先到不一定，按 id 记就与顺序无关。
    // 这里不重画：中间那一瞬间重排的话，焦点下面就换了连接
    // ponytail: 带焦点的行被滚出视野销毁时收不到“失去”，列表会一直定着（页头有提示），换页签、改筛选、换页即恢复
    b.on_conns_focus(|id, focused| {
        VIEW.with_borrow_mut(|v| {
            if focused {
                v.conns_focus = id.into();
            } else if v.conns_focus == id.as_str() {
                v.conns_focus.clear();
            }
        });
    });
    let wk = w.as_weak();
    b.on_conns_confirm_disconnect(move || {
        let Some(w) = wk.upgrade() else { return };
        let b = w.global::<crate::Bridge>();
        let ids = VIEW.with_borrow_mut(|v| {
            let ids = std::mem::take(&mut v.confirm);
            b.set_conns_confirm(0);
            ids
        });
        disconnect(&w, ids);
    });
    let wk = w.as_weak();
    b.on_conns_close(move |id| {
        if let Some(w) = wk.upgrade() {
            disconnect(&w, vec![id.into()]);
        }
    });
}

/// 下一次重画按实时顺序来
fn release_rows(v: &mut View) {
    v.conns_hover = false;
    v.conns_focus.clear();
    v.shown_conns.clear();
}

fn cancel_confirm(b: &crate::Bridge<'_>, v: &mut View) {
    v.confirm.clear();
    b.set_conns_confirm(0);
}

fn disconnect(w: &crate::MainWindow, ids: Vec<String>) {
    let api = VIEW.with_borrow_mut(|v| {
        if let Some(f) = &mut v.frozen {
            conns::close_rows(&mut f.active, &ids, now_secs());
        }
        render_conns(&w.global::<crate::Bridge>(), v);
        v.shared.main.lock().unwrap().clone()
    });
    let Some(api) = api else { return };
    let job = notice::begin(w, "");
    let w = w.as_weak();
    std::thread::spawn(move || {
        let failed: Vec<String> = ids
            .iter()
            .filter_map(|id| api.close_connection(id).err())
            .collect();
        let result = failed.first().map(|e| {
            Shown::error(trf!(
                "有 {} 条没断开：{e}",
                "Connections not closed: {}. {e}",
                failed.len()
            ))
        });
        let _ = w.upgrade_in_event_loop(move |w| notice::end(&w, job, result));
    });
}

/// 列表里的一条，和它是不是还活着
pub(super) fn shown_conn(id: &str) -> Option<(conns::Conn, bool)> {
    VIEW.with_borrow(|v| {
        let e = v.shown_conns.iter().find(|e| e.conn.id == id)?;
        Some((e.conn.clone(), e.ended.is_none()))
    })
}

fn render_conns(b: &crate::Bridge<'_>, v: &mut View) {
    let c = v.shared.conns.lock().unwrap();
    let book = &c.0;
    v.conns_drawn = c.1;
    let closed_tab = b.get_conns_closed_tab();
    let needle = b.get_conns_filter().to_lowercase();
    let exit = b.get_conns_exit();
    let filter = conns::Filter {
        needle: &needle,
        udp: match b.get_conns_net().as_str() {
            "tcp" => Some(false),
            "udp" => Some(true),
            _ => None,
        },
        exit: match exit.as_str() {
            "" => conns::Exit::Any,
            "DIRECT" => conns::Exit::Direct(&v.direct),
            node => conns::Exit::Node(node),
        },
    };
    let (active, closed, now) = match &v.frozen {
        Some(f) => (&f.active, &f.closed, f.at),
        None => (&book.active, &book.closed, now_secs()),
    };
    // 指针停在活动列表上、或键盘焦点在某一行时定住顺序：新连接插进来行会下移，
    // 指着的 × 就换成了别的连接。“加规则”的表单开着时也定住：那条连接断了行还在，关掉表单焦点才有处可回。
    // 暂停着也定住：按速度排时，自己断开的那行速度归零，重排的话下面的行就上移了
    let hold = !closed_tab
        && (v.frozen.is_some() || v.conns_hover || !v.conns_focus.is_empty() || b.get_rule_open())
        && !v.shown_conns.is_empty();
    if hold {
        conns::refresh(&mut v.shown_conns, active, closed, now);
    } else {
        let shown = |e: &&conns::Entry| filter.shows(&e.conn);
        v.shown_conns = if closed_tab {
            closed.iter().filter(shown).cloned().collect()
        } else {
            active.iter().filter(shown).cloned().collect()
        };
        // 稳定排序：一样快的（多半都是 0，已关闭的全是）还是原来的新到旧
        match b.get_conns_sort().as_str() {
            "down" => v.shown_conns.sort_by_key(|e| Reverse(e.down_speed)),
            "up" => v.shown_conns.sort_by_key(|e| Reverse(e.up_speed)),
            _ => {}
        }
        v.shown_seq = book.seq();
    }
    b.set_conns_paused(v.frozen.is_some());
    // 暂停时自己断开的还留在表里，不算活动
    b.set_conns_active_count(active.iter().filter(|e| e.ended.is_none()).count() as i32);
    b.set_conns_closed_count(closed.len() as i32);
    // 暂停或定住期间当前页签里多出来、还没显示的
    let since = match &v.frozen {
        Some(f) => Some(f.seq),
        None => hold.then_some(v.shown_seq),
    };
    let added = since.map_or(0, |seq| {
        let new = |e: &&conns::Entry| e.seq >= seq;
        if closed_tab {
            book.closed.iter().filter(new).count()
        } else {
            book.active.iter().filter(new).count()
        }
    });
    b.set_conns_added(added as i32);
    let rows = v
        .shown_conns
        .iter()
        .map(|e| {
            let t = e.text(now);
            crate::ConnRow {
                id: e.conn.id.as_str().into(),
                host: e.conn.host.as_str().into(),
                chain: e.conn.chain.as_str().into(),
                rest: e.conn.detail.as_str().into(),
                summary: t.top.into(),
                down: t.down.into(),
                up: t.up.into(),
                sub: t.bottom.into(),
                closed: e.ended.is_some(),
                can_rule: e.conn.key != conns::Key::default(),
            }
        })
        .collect::<Vec<_>>();
    b.set_conns_open_count(rows.iter().filter(|r| !r.closed).count() as i32);
    sync(&v.conns, rows);
}

/// 主内核和中转各一条日志流。读取线程只往缓冲里写
fn read_logs(shared: &Arc<Shared>, debug: bool) {
    let id = shared.log_readers.fetch_add(1, Ordering::Relaxed) + 1;
    let level = if debug { "debug" } else { "info" };
    for relay in [false, true] {
        let shared = shared.clone();
        std::thread::spawn(move || {
            let current = || shared.log_readers.load(Ordering::Relaxed) == id;
            while current() {
                let api = if relay { &shared.relay } else { &shared.main };
                let api = api.lock().unwrap().clone();
                // 内核停掉时读到结束；重启后端口和密钥会变，等状态刷新带来新的
                if let Some(api) = api
                    && let Ok(stream) = api.logs(level)
                {
                    for line in stream.lines().map_while(Result::ok) {
                        if !current() {
                            return;
                        }
                        let Some((level, text)) = logs::parse(&line) else {
                            continue;
                        };
                        // 每行现看有没有中转：mihomo 热重载时这条流不断
                        let source = match (relay, shared.relay.lock().unwrap().is_some()) {
                            (true, _) => "sing-box",
                            (false, true) => "mihomo",
                            (false, false) => "",
                        };
                        shared.logs.lock().unwrap().push(
                            crate::platform::now_hms(),
                            level,
                            source,
                            &text,
                        );
                    }
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
}

fn wire_logs(w: &crate::MainWindow) {
    let b = w.global::<crate::Bridge>();
    macro_rules! on {
        ($setter:ident, |$b:ident, $v:ident| $body:block) => {
            let wk = w.as_weak();
            b.$setter(move || {
                let Some(w) = wk.upgrade() else { return };
                let $b = w.global::<crate::Bridge>();
                VIEW.with_borrow_mut(|$v| {
                    $body
                    render_logs(&$b, $v);
                });
            });
        };
    }
    on!(on_logs_changed, |b, v| {
        // 调试级要换一条更细的流，其他级别只是筛选
        let debug = b.get_logs_level() == i32::from(logs::DEBUG);
        if debug != v.log_debug {
            v.log_debug = debug;
            read_logs(&v.shared, debug);
        }
    });
    on!(on_logs_pause, |b, v| {
        v.frozen_logs = match v.frozen_logs {
            Some(_) => None,
            None => {
                let book = v.shared.logs.lock().unwrap();
                Some((book.lines.clone(), book.seq()))
            }
        };
    });
    on!(on_logs_clear, |b, v| {
        v.shared.logs.lock().unwrap().clear();
        if let Some((lines, _)) = &mut v.frozen_logs {
            lines.clear();
        }
    });
    let wk = w.as_weak();
    b.on_logs_copy(move || {
        let Some(w) = wk.upgrade() else {
            return Default::default();
        };
        let b = w.global::<crate::Bridge>();
        VIEW.with_borrow(|v| {
            let shown: Vec<&logs::Line> = v.shown_logs.iter().collect();
            if !shown.is_empty() {
                let text = trf!("已复制 {} 行", "Lines copied: {}", shown.len());
                notice::show(&w, Shown::ok(text));
            }
            logs::copy_text(&shown, b.get_logs_sources()).into()
        })
    });
}

fn render_logs(b: &crate::Bridge<'_>, v: &mut View) {
    let book = v.shared.logs.lock().unwrap();
    v.logs_drawn = book.seq();
    let min = b.get_logs_level().clamp(0, i32::from(logs::ERROR)) as u8;
    let needle = b.get_logs_filter().to_lowercase();
    let (lines, since) = match &v.frozen_logs {
        Some((lines, seq)) => (lines, Some(*seq)),
        None => (&book.lines, None),
    };
    b.set_logs_paused(since.is_some());
    b.set_logs_added(since.map_or(0, |seq| {
        let new = |l: &&logs::Line| l.seq >= seq && l.level >= min;
        book.lines.iter().filter(new).count() as i32
    }));
    b.set_logs_any(!lines.is_empty());
    b.set_logs_sources(v.shared.relay.lock().unwrap().is_some());
    v.shown_logs = lines
        .iter()
        .rev()
        .filter(|l| l.matches(min, &needle))
        .cloned()
        .collect();
    let rows = v
        .shown_logs
        .iter()
        .map(|l| crate::LogRow {
            time: l.time.as_str().into(),
            level: l.level.into(),
            level_name: logs::level_name(l.level).into(),
            source: l.source.into(),
            text: l.text.as_str().into(),
        })
        .collect();
    sync(&v.logs, rows);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::on_screen;
    use slint::platform::Key;
    use std::collections::HashSet;

    #[test]
    fn core_info_cases() {
        for (line, want) in [
            (r#"{"inuse":38797312,"oslimit":0}"#, Some(38797312)),
            // 两个内核的第一行都是 0：还没量，不是真的不占内存
            (r#"{"inuse":0,"oslimit":0}"#, None),
            (r#"{"inuse":-1}"#, None),
            (r#"{"up":1}"#, None),
            ("not json", None),
            ("", None),
        ] {
            assert_eq!(memory(line), want, "{line}");
        }
        let shown = |conns, used| {
            let (conns, memory) = core_info(conns, used);
            format!("{conns}/{memory}")
        };
        assert_eq!(shown(Some(12), Some(38797312)), "12/37 MB");
        assert_eq!(shown(Some(0), None), "0/—");
        // 内核没跑：刚读到的内存也不作数
        assert_eq!(shown(None, Some(38797312)), "—/—");
    }

    /// 假的内核：`/rules` 给 `rules`，别的都是空的
    fn kernel(rules: Arc<Mutex<Vec<[&'static str; 3]>>>) -> Api {
        use std::io::{Read, Write};
        let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = web.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in web.incoming().flatten() {
                let mut head = [0; 4096];
                let _ = c.read(&mut head);
                let list = rules.lock().unwrap();
                let list: Vec<_> = match head.starts_with(b"GET /rules ") {
                    true => list.iter().copied().collect(),
                    false => vec![],
                };
                let row = |[kind, payload, proxy]: [&str; 3]| serde_json::json!({"type": kind, "payload": payload, "proxy": proxy});
                let list: Vec<_> = list.into_iter().map(row).collect();
                let body = serde_json::json!({
                    "rules": list,
                    "uploadTotal": 3 << 20,
                    "downloadTotal": 5u64 << 30,
                });
                let body = body.to_string();
                let head = "HTTP/1.1 200 OK\r\nConnection: close";
                let _ = write!(c, "{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            }
        });
        Api {
            port,
            secret: String::new(),
        }
    }

    /// 规则页：自己加的才能删，问过才删，删的就是点的那一条，筛选过也一样
    #[test]
    fn only_own_rules_can_be_removed() {
        on_screen(|s| {
            let rules = Arc::new(Mutex::new(vec![
                ["Domain", "a.example", "PROXY"],
                ["IPCIDR", "203.0.113.7/32", "PROXY"],
                ["DomainSuffix", "b.example", "DIRECT"],
                ["Domain", "a.example", "PROXY"],
                ["Match", "", "PROXY"],
            ]));
            let own = [
                "DOMAIN,a.example,PROXY",
                "IP-CIDR,203.0.113.7/32,PROXY,no-resolve",
                "DOMAIN-SUFFIX,b.example,DIRECT",
            ];
            let own = Arc::new(Mutex::new(Vec::from(own.map(String::from))));
            let sent = Arc::new(Mutex::new(Vec::<String>::new()));
            let dir = tempfile::tempdir().unwrap();
            let (kernel_rules, log) = (rules.clone(), sent.clone());
            crate::ipc::fake(dir.path(), move |req| match req {
                Req::Rules => Resp::Rules(RuleBook {
                    own: own.lock().unwrap().clone(),
                    ..Default::default()
                }),
                Req::RemoveRule { sub, line } => {
                    log.lock().unwrap().push(format!("{sub} {line}"));
                    let mut own = own.lock().unwrap();
                    let Some(at) = own.iter().position(|l| *l == line) else {
                        return Resp::Err("没有".into());
                    };
                    own.remove(at);
                    kernel_rules.lock().unwrap().remove(at);
                    Resp::Ok
                }
                _ => Resp::Err("假的".into()),
            });
            let link = Link {
                dir: dir.path().into(),
                token: String::new(),
            };
            let sent = || std::mem::take(&mut *sent.lock().unwrap());
            let b = s.w.global::<crate::Bridge>();
            notice::wire(&s.w, &link);
            wire(&s.w, &link);
            STATE.with_borrow_mut(|s| s.active = Some("甲".into()));
            status(&s.w, Some(kernel(rules)), None);
            b.set_running(true);
            b.set_can_add_rules(true);
            s.open(RULES_PAGE);
            let rows = || {
                let rows = b.get_rules();
                rows.iter().map(|r| (r.index, r.own)).collect::<Vec<_>>()
            };
            s.until(|| b.get_rules_state() == 1);
            // 订阅自己那条一样的在后面，不是我们的
            let own = [(1, true), (2, true), (3, true), (4, false), (5, false)];
            assert_eq!(rows(), own);

            // 列表后面是“节点不支持的 UDP”那三段，再往前是第 3 行的“删除”、第 2 行的
            s.settle();
            s.back_and_enter(4);
            assert_eq!(b.get_rules_asked(), 3);
            s.enter();
            assert_eq!(b.get_rules_asked(), 0, "焦点先落在“取消”上");
            s.back_and_enter(1);
            assert_eq!(b.get_rules_asked(), 2, "取消之后焦点回到“删除”");
            assert_eq!(sent(), [""; 0]);
            s.back_and_enter(1);
            assert_eq!((b.get_rules_asked(), b.get_rules_removing()), (0, 2));
            assert_eq!(&*b.get_notice(), "正在删除规则…");
            b.invoke_remove_rule(1);
            s.until(|| b.get_rules_removing() == 0 && b.get_rules().row_count() == 4);
            assert_eq!(
                sent(),
                ["甲 IP-CIDR,203.0.113.7/32,PROXY,no-resolve"],
                "只发一次"
            );
            assert_eq!((b.get_notice_kind(), &*b.get_notice()), (2, "已删除规则"));

            // 筛到只剩一行
            b.set_rules_filter("suffix".into());
            b.invoke_rules_filtered();
            assert_eq!(rows(), [(2, true)]);
            s.settle();
            // 刚才那行没了，焦点在列表上：往后一个就是第一个“删除”
            s.press(Key::Tab);
            s.enter();
            assert_eq!(b.get_rules_asked(), 2);
            // 问着的时候改筛选词：不问了
            b.invoke_rules_filtered();
            assert_eq!(b.get_rules_asked(), 0);
            s.settle();
            s.back_and_enter(4);
            s.back_and_enter(1);
            s.until(|| b.get_rules_removing() == 0 && b.get_rules().row_count() == 0);
            assert_eq!(sent(), ["甲 DOMAIN-SUFFIX,b.example,DIRECT"]);
            s.settle();

            // 换页就不问了
            b.set_rules_filter("".into());
            b.invoke_rules_filtered();
            s.settle();
            s.back_and_enter(4);
            assert_eq!(b.get_rules_asked(), 1);
            s.open(CONNS_PAGE);
            s.open(RULES_PAGE);
            s.until(|| b.get_rules_state() == 1);
            assert_eq!(b.get_rules_asked(), 0);
            // 订阅换了，旧列表还在：带上的是列出来时的那份，由托盘拒绝
            STATE.with_borrow_mut(|s| s.active = Some("乙".into()));
            b.invoke_remove_rule(1);
            s.until(|| b.get_rules_removing() == 0);
            assert_eq!(sent(), ["甲 DOMAIN,a.example,PROXY"]);
        });
    }

    /// 规则页的开关：拨了马上是新的样子，焦点留在原处；没成就拨回来，说明原因
    #[test]
    fn a_rule_can_be_switched_off_and_on() {
        on_screen(|s| {
            let rows = vec![
                ["Domain", "a.example", "PROXY"],
                ["DomainSuffix", "b.example", "DIRECT"],
                ["Match", "", "PROXY"],
            ];
            let line = "DOMAIN-SUFFIX,b.example,DIRECT";
            let rules = Arc::new(Mutex::new(rows));
            let book = Arc::new(Mutex::new(RuleBook {
                own: vec!["DOMAIN,a.example,PROXY".into()],
                off: vec![],
                lines: ["DOMAIN,a.example,PROXY", line, "MATCH,PROXY"]
                    .map(String::from)
                    .into(),
            }));
            let sent = Arc::new(Mutex::new(Vec::<String>::new()));
            let dir = tempfile::tempdir().unwrap();
            let (kernel_rules, log, tray) = (rules.clone(), sent.clone(), book.clone());
            let kernel_side = rules.clone();
            crate::ipc::fake(dir.path(), move |req| {
                let mut book = tray.lock().unwrap();
                match req {
                    Req::Rules => Resp::Rules(RuleBook {
                        own: book.own.clone(),
                        off: book.off.clone(),
                        lines: book.lines.clone(),
                    }),
                    Req::SetRule { sub, line, on, at } => {
                        log.lock().unwrap().push(format!("{sub} {line} {on} {at}"));
                        let mut rules = kernel_rules.lock().unwrap();
                        if line.contains("a.example") {
                            return Resp::Err("没有这个组".into());
                        }
                        if on {
                            book.off.clear();
                            book.lines.insert(at, line);
                            rules.insert(at, ["DomainSuffix", "b.example", "DIRECT"]);
                        } else {
                            book.lines.remove(at);
                            rules.remove(at);
                            book.off.push(crate::store::RuleOff { line, at });
                        }
                        Resp::Ok
                    }
                    _ => Resp::Err("假的".into()),
                }
            });
            let link = Link {
                dir: dir.path().into(),
                token: String::new(),
            };
            let sent = || std::mem::take(&mut *sent.lock().unwrap());
            let b = s.w.global::<crate::Bridge>();
            notice::wire(&s.w, &link);
            wire(&s.w, &link);
            STATE.with_borrow_mut(|s| s.active = Some("甲".into()));
            status(&s.w, Some(kernel(rules)), None);
            b.set_running(true);
            b.set_can_add_rules(true);
            s.open(RULES_PAGE);
            let shown = || {
                let rows = b.get_rules();
                let row = |r: crate::RuleRow| (r.payload.into(), r.switchable, r.off);
                rows.iter().map(row).collect::<Vec<(String, bool, bool)>>()
            };
            let row = |payload: &str, switchable, off| (payload.to_string(), switchable, off);
            let wait = || s.until(|| b.get_rules_switching() == 0 && b.get_notice_kind() != 1);
            s.until(|| b.get_rules_state() == 1);
            let all_on = [
                row("a.example", true, false),
                row("b.example", true, false),
                row("其余全部", false, false),
            ];
            assert_eq!(shown(), all_on);

            // 兜底的没有开关：往回数过下面那三段，头一个是第 2 行的
            s.settle();
            s.back_and_enter(4);
            assert_eq!(b.get_rules_switching(), 2);
            // 还没做完，再按不再发
            s.enter();
            wait();
            assert_eq!(sent(), [format!("甲 {line} false 1")]);
            assert_eq!(shown()[1], row("b.example", true, true), "留在原来的位置");
            s.settle();
            s.enter();
            wait();
            assert_eq!(sent(), [format!("甲 {line} true 1")], "焦点还在这个开关上");
            assert_eq!(shown(), all_on);

            // 没成：还是开着，说原因
            s.settle();
            s.back_and_enter(1);
            assert_eq!(b.get_rules_switching(), 1);
            wait();
            assert_eq!((b.get_notice_kind(), &*b.get_notice()), (4, "没有这个组"));
            assert_eq!(shown(), all_on);
            assert_eq!(sent(), ["甲 DOMAIN,a.example,PROXY false 0"]);

            // 托盘自己应用过（脚本存了盘）：重读，期间旧的留着
            let shorter = kernel_side.lock().unwrap().remove(0);
            applied(&s.w, 1);
            assert_eq!((b.get_rules_state(), shown().len()), (1, 3));
            s.until(|| shown().len() == 2);
            kernel_side.lock().unwrap().insert(0, shorter);
            applied(&s.w, 1);
            assert_eq!(shown().len(), 2, "没应用过不重读");
            applied(&s.w, 2);
            s.until(|| shown() == all_on);

            // 筛过之后拨的还是看着的那条
            b.set_rules_filter("suffix".into());
            b.invoke_rules_filtered();
            assert_eq!(shown().len(), 1);
            b.invoke_set_rule(2, false);
            wait();
            assert_eq!(sent(), [format!("甲 {line} false 1")]);
            assert_eq!(shown(), [row("b.example", true, true)], "停用的也筛得到");
            // 兜底的没有开关，硬来也不发
            b.invoke_set_rule(3, false);
            assert_eq!((b.get_rules_switching(), sent()), (0, vec![]));
        });
    }

    /// 连接页按下行、按上行排：从高到低，一样快的还是新到旧；指针停着、暂停时行不挪
    #[test]
    fn connections_can_be_ordered_by_speed() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            // 不用 `wire`：它的读取线程会拿空快照盖掉下面喂进去的
            let shared = VIEW.with_borrow(|v| {
                b.set_conns(ModelRc::from(v.conns.clone()));
                v.shared.clone()
            });
            wire_conns(&s.w);
            let start = Instant::now();
            // （名字，累计上传，累计下载），越靠后的连接越新
            let feed = |secs, list: [(u64, u64); 5]| {
                let list = ["a", "b", "c", "d", "e"]
                    .into_iter()
                    .zip(list)
                    .zip(1..)
                    .map(|((id, (up, down)), at)| conns::Conn {
                        id: id.into(),
                        host: id.into(),
                        chain: String::new(),
                        detail: String::new(),
                        udp: false,
                        exit: String::new(),
                        up,
                        down,
                        start: Some(at),
                        key: conns::Key::default(),
                    })
                    .collect();
                let mut c = shared.conns.lock().unwrap();
                c.0.update(list, start + Duration::from_secs(secs), 100);
            };
            let draw = || VIEW.with_borrow_mut(|v| render_conns(&b, v));
            let shown = || {
                let rows = b.get_conns();
                rows.iter().map(|r| r.id.to_string()).collect::<String>()
            };
            let sort = |by: &str| {
                b.set_conns_sort(by.into());
                b.invoke_conns_changed();
            };

            feed(0, [(0, 0); 5]);
            feed(1, [(900, 300), (200, 400), (0, 0), (0, 0), (0, 300)]);
            draw();
            assert_eq!(shown(), "edcba");
            sort("up");
            assert_eq!(shown(), "abedc");
            sort("down");
            assert_eq!(shown(), "beadc");

            // 指针停着：c 最快了也不挪，移开才重排
            b.invoke_conns_hover(true);
            feed(2, [(900, 300), (200, 400), (0, 9000), (0, 0), (0, 300)]);
            draw();
            assert_eq!(shown(), "beadc");
            b.invoke_conns_hover(false);
            assert_eq!(shown(), "cedba");

            // 暂停着断开一条：它的速度归零了，也得留在原位
            feed(3, [(1800, 600), (400, 800), (0, 9000), (0, 0), (0, 600)]);
            b.invoke_conns_pause();
            assert_eq!(shown(), "beadc");
            b.invoke_conns_close("b".into());
            assert_eq!(shown(), "beadc");
            assert!(b.get_conns().row_data(0).unwrap().closed);

            sort("new");
            assert_eq!(shown(), "edcba");
        });
    }

    /// 选着的出口节点没了（换了订阅）改回全部；一时读不到清单时不动。协议、出口两样筛选照着列
    #[test]
    fn a_missing_exit_goes_back_to_all() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let shared = VIEW.with_borrow(|v| {
                b.set_conns(ModelRc::from(v.conns.clone()));
                v.shared.clone()
            });
            wire_conns(&s.w);
            let conn = |id: &str, udp, exit: &str, at| conns::Conn {
                id: id.into(),
                host: id.into(),
                chain: String::new(),
                detail: String::new(),
                udp,
                exit: exit.into(),
                up: 0,
                down: 0,
                start: Some(at),
                key: conns::Key::default(),
            };
            shared.conns.lock().unwrap().0.update(
                vec![
                    conn("a", false, "香港", 1),
                    conn("b", true, "direct", 2),
                    conn("c", true, "日本", 3),
                ],
                Instant::now(),
                100,
            );
            let shown = || {
                let rows = b.get_conns();
                rows.iter().map(|r| r.id.to_string()).collect::<String>()
            };
            let nodes = ["香港", "日本"].map(String::from);
            let direct = || HashSet::from(["DIRECT", "direct"].map(String::from));
            // （选着的出口，读到的清单，之后选着的，之后列出的）
            for (chosen, list, want, rows) in [
                ("香港", &nodes[..], "香港", "a"),
                ("美国", &nodes[..], "", "cba"),
                // sing-box 的直连叫 `direct`
                ("DIRECT", &nodes[..], "DIRECT", "b"),
                ("", &nodes[..], "", "cba"),
                // 内核重启中读不到：选择留着
                ("美国", &[], "美国", ""),
            ] {
                b.set_conns_exit(chosen.into());
                b.invoke_conns_changed();
                exits(&s.w, list, direct());
                assert_eq!((&*b.get_conns_exit(), &*shown()), (want, rows), "{chosen}");
            }
            b.set_conns_exit("".into());
            for (net, rows) in [("udp", "cb"), ("tcp", "a"), ("", "cba")] {
                b.set_conns_net(net.into());
                b.invoke_conns_changed();
                assert_eq!(shown(), rows, "{net}");
            }
        });
    }

    /// 首页的本次总流量：读到了才写数，内核没跑是“—”，不是 0
    #[test]
    fn home_shows_what_passed_since_the_core_started() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let shown = || {
                s.pass(Duration::from_millis(500));
                (b.get_total_up().to_string(), b.get_total_down().to_string())
            };
            let none = || ("—".into(), "—".into());
            wire(&s.w, &crate::ui::tests::nobody());
            assert_eq!(shown(), none());
            status(&s.w, Some(kernel(Default::default())), None);
            s.until(|| shown() == ("3.0 MB".into(), "5.0 GB".into()));
            status(&s.w, None, None);
            s.until(|| shown() == none());
        });
    }

    /// 只有正看着首页才去取
    #[test]
    fn home_seen_cases() {
        for (page, minimized, visible, want) in [
            (0, Some(false), Some(true), true),
            // Wayland 上问不出来，当作看得见
            (0, None, None, true),
            (0, Some(true), Some(true), false),
            (0, Some(false), Some(false), false),
            (1, Some(false), Some(true), false),
        ] {
            let seen = home_seen(page, minimized, visible);
            assert_eq!(seen, want, "{page} {minimized:?} {visible:?}");
        }
    }
}
