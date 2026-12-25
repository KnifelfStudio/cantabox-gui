//! 连接、规则、日志三页（4b）的接线：读内核、记住页面状态、把结果写进 `Bridge`。
//! 判断在 `rules.rs` 等纯函数模块里。
use super::{conns, logs, rules, sets, sync};
use crate::follow::Follow;
use crate::kernel::Api;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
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
    /// 每次发起读取或丢弃结果加一，过期的应答不用
    rules_gen: u64,
    /// 首页的内核内存：首页看得见才连着
    memory: Follow,
    used: Option<u64>,
}

/// `/memory` 的一行。0 是还没量
pub fn memory(line: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v["inuse"].as_u64().filter(|b| *b > 0)
}

fn core_info(used: Option<u64>, conns: usize) -> String {
    let conns = trf!("连接 {conns}", "Connections {conns}");
    match used.map(conns::size) {
        Some(used) => trf!("内核内存 {used} · {conns}", "Core memory {used} · {conns}"),
        None => conns,
    }
}

fn home_seen(page: i32, minimized: Option<bool>, visible: Option<bool>) -> bool {
    page == HOME_PAGE && minimized != Some(true) && visible != Some(false)
}

/// 首页标题旁的内核内存与连接数。连接数用连接页本来就在记的那份，不另外问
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
    let info = running.then(|| core_info(v.used, conns));
    w.global::<crate::Bridge>()
        .set_core_info(info.unwrap_or_default().into());
}

pub fn wire(w: &crate::MainWindow) {
    let b = w.global::<crate::Bridge>();
    VIEW.with_borrow(|v| {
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
            VIEW.with_borrow(|v| render_rules(&w.global::<crate::Bridge>(), v));
        }
    });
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

/// 规则集更新过了，正看着规则就重读
pub fn reload_rules(w: &crate::MainWindow) {
    if w.get_page() == RULES_PAGE {
        fetch_rules(w);
    }
}

/// 几万条规则不常看，离开页面就还掉
fn drop_rules() {
    VIEW.with_borrow_mut(|v| {
        v.rules_gen += 1;
        v.all_rules = Vec::new();
        v.rules.set_vec(Vec::new());
    });
}

fn fetch_rules(w: &crate::MainWindow) {
    drop_rules();
    let (api, id) = VIEW.with_borrow(|v| (v.shared.main.lock().unwrap().clone(), v.rules_gen));
    w.global::<crate::Bridge>().set_rules_state(0);
    // 内核没在跑时页面只写“内核未运行”，跑起来后 `status` 会再来
    let Some(api) = api else { return };
    let w = w.as_weak();
    std::thread::spawn(move || {
        // 条数只是附注，取不到不影响列表
        let providers = api.rule_providers().unwrap_or_default();
        let result = api.rules().map(|v| rules::parse(&v, &providers));
        let rule_sets = sets::parse(&providers["providers"], sets::now());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            VIEW.with_borrow_mut(|v| {
                if v.rules_gen != id {
                    return;
                }
                sets::show(sets::RULES, rule_sets);
                match result {
                    Ok(list) => {
                        v.all_rules = list;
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
    v.rules.set_vec(rows);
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
            let list = match api {
                // 取失败不改列表
                Some(api) => api.connections().ok().map(|v| conns::parse(&v)),
                // 内核停了，连接自然都断了
                None => Some(Vec::new()),
            };
            if let Some(list) = list {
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
    let w = w.as_weak();
    std::thread::spawn(move || {
        let failed: Vec<String> = ids
            .iter()
            .filter_map(|id| api.close_connection(id).err())
            .collect();
        if let Some(e) = failed.first() {
            let message = trf!(
                "有 {} 条没断开：{e}",
                "Connections not closed: {}. {e}",
                failed.len()
            );
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = w.upgrade() {
                    w.global::<crate::Bridge>().set_message(message.into());
                }
            });
        }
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
    let (active, closed, now) = match &v.frozen {
        Some(f) => (&f.active, &f.closed, f.at),
        None => (&book.active, &book.closed, now_secs()),
    };
    // 指针停在活动列表上、或键盘焦点在某一行时定住顺序：新连接插进来行会下移，
    // 指着的 × 就换成了别的连接。“加规则”的表单开着时也定住：那条连接断了行还在，关掉表单焦点才有处可回
    let hold = v.frozen.is_none()
        && !closed_tab
        && (v.conns_hover || !v.conns_focus.is_empty() || b.get_rule_open())
        && !v.shown_conns.is_empty();
    if hold {
        conns::refresh(&mut v.shown_conns, active, closed, now);
    } else {
        let shown = |e: &&conns::Entry| needle.is_empty() || e.conn.matches(&needle);
        v.shown_conns = if closed_tab {
            closed.iter().filter(shown).cloned().collect()
        } else {
            active.iter().filter(shown).cloned().collect()
        };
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
                b.set_message(trf!("已复制 {} 行", "Lines copied: {}", shown.len()).into());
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
        assert_eq!(core_info(Some(38797312), 12), "内核内存 37 MB · 连接 12");
        assert_eq!(core_info(None, 0), "连接 0");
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
