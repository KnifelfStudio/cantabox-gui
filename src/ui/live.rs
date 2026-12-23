//! 连接、规则、日志三页（4b）的接线：读内核、记住页面状态、把结果写进 `Bridge`。
//! 判断在 `rules.rs` 等纯函数模块里。
use super::{conns, rules, sync};
use crate::kernel::Api;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 页号，对应 `window.slint`
const CONNS_PAGE: i32 = 3;
const RULES_PAGE: i32 = 4;

/// 后台线程与 UI 线程共用。后台只往这里写，UI 线程按定时器来看：
/// 逐条投递到事件循环的话，连接和日志一多界面就堵住了
#[derive(Default)]
struct Shared {
    /// 主内核的控制接口，没在跑为 None
    main: Mutex<Option<Api>>,
    /// 连接记录和它的版本号
    conns: Mutex<(conns::Book, u64)>,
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
    frozen: Option<Frozen>,
    /// 等确认断开的连接，第一次点击时定下
    confirm: Vec<String>,
    rules: Rc<VecModel<crate::RuleRow>>,
    all_rules: Vec<rules::Rule>,
    /// 每次发起读取或丢弃结果加一，过期的应答不用
    rules_gen: u64,
}

pub fn wire(w: &crate::MainWindow) {
    let b = w.global::<crate::Bridge>();
    VIEW.with_borrow(|v| {
        b.set_rules(ModelRc::from(v.rules.clone()));
        b.set_conns(ModelRc::from(v.conns.clone()));
        poll_connections(v.shared.clone());
        // 只画当前看得见的页，数据没变就不画
        let wk = w.as_weak();
        v.timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(500),
            move || {
                let Some(w) = wk.upgrade() else { return };
                if w.get_page() == CONNS_PAGE {
                    VIEW.with_borrow_mut(|v| {
                        if v.shared.conns.lock().unwrap().1 != v.conns_drawn {
                            render_conns(&w.global::<crate::Bridge>(), v);
                        }
                    });
                }
            },
        );
    });
    wire_conns(w);
    let wk = w.as_weak();
    b.on_page_changed(move |page| {
        let Some(w) = wk.upgrade() else { return };
        let b = w.global::<crate::Bridge>();
        VIEW.with_borrow_mut(|v| {
            cancel_confirm(&b, v);
            if page == CONNS_PAGE {
                render_conns(&b, v);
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
pub fn status(w: &crate::MainWindow, main: Option<Api>) {
    let changed = VIEW.with_borrow(|v| {
        let key = |a: &Option<Api>| a.as_ref().map(|a| (a.port, a.secret.clone()));
        let mut current = v.shared.main.lock().unwrap();
        let changed = key(&current) != key(&main);
        *current = main;
        changed
    });
    if changed && w.get_page() == RULES_PAGE {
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
        let result = api.rules().map(|v| {
            // 条数只是附注，取不到不影响列表
            rules::parse(&v, &api.rule_providers().unwrap_or_default())
        });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            VIEW.with_borrow_mut(|v| {
                if v.rules_gen != id {
                    return;
                }
                match result {
                    Ok(list) => {
                        v.all_rules = list;
                        render_rules(&b, v);
                        b.set_rules_state(1);
                    }
                    Err(e) => {
                        b.set_rules_error(format!("读取规则失败：{e}").into());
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
        format!("共 {total} 条").into()
    } else {
        format!("匹配 {} / 共 {total} 条", rules::grouped(rows.len() as u64)).into()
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
    });
    on!(on_conns_pause, |b, v| {
        cancel_confirm(&b, v);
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
            .map(|r| r.id.into())
            .collect();
        b.set_conns_confirm(v.confirm.len() as i32);
    });
    on!(on_conns_cancel, |b, v| {
        cancel_confirm(&b, v);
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

fn cancel_confirm(b: &crate::Bridge<'_>, v: &mut View) {
    v.confirm.clear();
    b.set_conns_confirm(0);
}

fn disconnect(w: &crate::MainWindow, ids: Vec<String>) {
    let api = VIEW.with_borrow_mut(|v| {
        // 暂停时表是定住的：自己断开的要从里面拿掉，不然像是没断成
        if let Some(f) = &mut v.frozen {
            f.active.retain(|e| !ids.contains(&e.conn.id));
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
            let message = format!("有 {} 条没断开：{e}", failed.len());
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = w.upgrade() {
                    w.global::<crate::Bridge>().set_message(message.into());
                }
            });
        }
    });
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
    b.set_conns_paused(v.frozen.is_some());
    b.set_conns_active_count(active.len() as i32);
    b.set_conns_closed_count(closed.len() as i32);
    let added = v.frozen.as_ref().map_or(0, |f| {
        let new = |e: &&conns::Entry| e.seq >= f.seq;
        if closed_tab {
            book.closed.iter().filter(new).count()
        } else {
            book.active.iter().filter(new).count()
        }
    });
    b.set_conns_added(added as i32);
    let row = |e: &conns::Entry| {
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
        }
    };
    let shown = |e: &&conns::Entry| needle.is_empty() || e.conn.matches(&needle);
    let rows = if closed_tab {
        closed.iter().filter(shown).map(row).collect()
    } else {
        active.iter().filter(shown).map(row).collect()
    };
    sync(&v.conns, rows);
}
