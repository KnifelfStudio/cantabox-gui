//! 连接页“加规则”的小表单（第七阶段设计 §3.2）。那一行怎么写由 `overlay` 定，写文件、应用都在托盘。
use super::{Link, STATE, ask, live, model, reload};
use crate::engine::NewRule;
use crate::ipc::Req;
use crate::overlay::{Match, rule_line};
use model::headline;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::RefCell;

/// 打开着的表单在说哪条连接
struct Form {
    /// 打开时用着的订阅
    sub: String,
    /// 还活着的连接，加好后断开
    conn: Option<String>,
}

thread_local! {
    static FORM: RefCell<Option<Form>> = const { RefCell::new(None) };
}

/// 匹配方式，按界面上的顺序
const KINDS: [Match; 3] = [Match::Domain, Match::Suffix, Match::Ip];

fn open(b: &crate::Bridge<'_>, id: &str) {
    let Some((conn, alive)) = live::shown_conn(id) else {
        return;
    };
    let Some(sub) = STATE.with_borrow(|s| s.active.clone()) else {
        return;
    };
    let targets = STATE.with_borrow(|s| model::rule_targets(&s.proxies));
    b.set_rule_target(targets[0].as_str().into());
    let targets: Vec<SharedString> = targets.into_iter().map(Into::into).collect();
    b.set_rule_targets(ModelRc::new(VecModel::from(targets)));
    b.set_rule_kind(if conn.key.domain.is_empty() { 2 } else { 0 });
    b.set_rule_domain(conn.key.domain.into());
    b.set_rule_ip(conn.key.ip.into());
    b.set_rule_error("".into());
    b.set_rule_busy(false);
    b.set_rule_conn(id.into());
    FORM.set(Some(Form {
        sub,
        conn: alive.then(|| id.to_string()),
    }));
    preview(b);
    b.set_rule_open(true);
}

/// 表单现在填的
fn filled(b: &crate::Bridge<'_>) -> Option<NewRule> {
    let kind = *KINDS.get(usize::try_from(b.get_rule_kind()).ok()?)?;
    let value = match kind {
        Match::Ip => b.get_rule_ip(),
        Match::Domain | Match::Suffix => b.get_rule_domain(),
    };
    FORM.with_borrow(|f| {
        let f = f.as_ref()?;
        Some(NewRule {
            sub: f.sub.clone(),
            kind,
            value: value.into(),
            target: b.get_rule_target().into(),
            conn: f.conn.clone(),
        })
    })
}

fn preview(b: &crate::Bridge<'_>) {
    let line = filled(b).and_then(|r| rule_line(r.kind, &r.value, &r.target).ok());
    b.set_rule_preview(line.unwrap_or_default().into());
}

fn close(b: &crate::Bridge<'_>) {
    FORM.set(None);
    b.set_rule_open(false);
}

fn submit(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let Some(new) = filled(&b).filter(|_| !b.get_rule_busy()) else {
        return;
    };
    b.set_rule_busy(true);
    b.set_rule_error("".into());
    let (wk, link) = (w.clone(), l.clone());
    let (id, line) = (b.get_rule_conn(), b.get_rule_preview());
    ask(w, l, Req::AddRule(new), move |w, resp| {
        let b = w.global::<crate::Bridge>();
        // 等应答期间用户可能已经关掉、又给别的连接打开了
        let here = b.get_rule_conn() == id && b.get_rule_open();
        if here {
            b.set_rule_busy(false);
        }
        let message = match resp {
            Ok(_) => {
                if here {
                    close(&b);
                }
                // 真机上用户加完找不到删的地方：规则页只能看
                Some(trf!(
                    "已加规则：{line}。要删就到 订阅 → 编辑 → 编辑覆写，去掉这一行",
                    "Rule added: {line}. To remove it, delete the line in Subscriptions → Edit → Edit override"
                ))
            }
            Err(e) if here => {
                b.set_rule_error(headline(&e).into());
                None
            }
            Err(e) => Some(headline(&e)),
        };
        reload(&wk, &link, message);
    });
}

pub(super) fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    macro_rules! hook {
        ($on:ident, |$b:ident $(, $a:ident)*| $body:expr) => {{
            let wk = w.as_weak();
            b.$on(move |$($a),*| {
                if let Some(w) = wk.upgrade() {
                    let $b = w.global::<crate::Bridge>();
                    $body;
                }
            });
        }};
    }
    hook!(on_open_rule, |b, id| open(&b, &id));
    hook!(on_rule_changed, |b| preview(&b));
    hook!(on_close_rule, |b| close(&b));
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_add_rule(move || submit(&wk, &l));
}
