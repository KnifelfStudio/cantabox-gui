//! 连接、规则、日志三页（4b）的接线：读内核、记住页面状态、把结果写进 `Bridge`。
//! 判断在 `rules.rs` 等纯函数模块里。
use super::rules;
use crate::kernel::Api;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

/// 页号，对应 `window.slint`
const RULES_PAGE: i32 = 4;

thread_local! {
    static VIEW: RefCell<View> = RefCell::default();
}

/// 只在 UI 线程上用
#[derive(Default)]
struct View {
    main: Option<Api>,
    rules: Rc<VecModel<crate::RuleRow>>,
    all_rules: Vec<rules::Rule>,
    /// 每次发起读取或丢弃结果加一，过期的应答不用
    rules_gen: u64,
}

pub fn wire(w: &crate::MainWindow) {
    let b = w.global::<crate::Bridge>();
    VIEW.with_borrow(|v| b.set_rules(ModelRc::from(v.rules.clone())));
    let wk = w.as_weak();
    b.on_page_changed(move |page| {
        let Some(w) = wk.upgrade() else { return };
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
    let changed = VIEW.with_borrow_mut(|v| {
        let key = |a: &Option<Api>| a.as_ref().map(|a| (a.port, a.secret.clone()));
        let changed = key(&v.main) != key(&main);
        v.main = main;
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
    let (api, id) = VIEW.with_borrow(|v| (v.main.clone(), v.rules_gen));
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
