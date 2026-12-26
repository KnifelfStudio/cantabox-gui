//! 连接页“加规则”的小表单（第七阶段设计 §3.2）。那一行怎么写由 `overlay` 定，写文件、应用都在托盘。
use super::notice::{self, Action, Shown};
use super::{Link, STATE, act_then, ask, live, model, reload};
use crate::config::overlay::{Match, rule_line};
use crate::engine::NewRule;
use crate::ipc::Req;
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
    let job = notice::begin(&ui, tr!("正在加规则…", "Adding the rule…"));
    ask(w, l, Req::AddRule(new), move |w, resp| {
        let b = w.global::<crate::Bridge>();
        // 等应答期间用户可能已经关掉、又给别的连接打开了
        let here = b.get_rule_conn() == id && b.get_rule_open();
        if here {
            b.set_rule_busy(false);
        }
        let result = match resp {
            Ok(_) => {
                if here {
                    close(&b);
                }
                let text = trf!("已加规则：{line}", "Rule added: {line}");
                Some(Shown::ok(text).with(Action::UndoRule(line.into())))
            }
            Err(e) if here => {
                b.set_rule_error(headline(&e).into());
                None
            }
            Err(e) => Some(Shown::error(headline(&e))),
        };
        reload(&wk, &link, move |w| {
            notice::end(w, job, result);
            live::reload_rules(w);
        });
    });
}

/// 提示条上的“撤销”
pub(super) fn undo(w: &slint::Weak<crate::MainWindow>, l: &Link, line: String) {
    let wk = w.clone();
    let busy = tr!("正在撤销…", "Undoing…");
    act_then(
        w,
        l,
        Req::UndoRule(line),
        busy,
        tr!("已撤销", "Undone"),
        move |_| {
            if let Some(w) = wk.upgrade() {
                live::reload_rules(&w);
            }
        },
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Resp;
    use crate::ui::tests::on_screen;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// 加好了：提示条上能撤销，不按时间消失；撤不了的说原因
    #[test]
    fn an_added_rule_can_be_undone() {
        on_screen(|s| {
            let sent = Arc::new(Mutex::new(Vec::<String>::new()));
            let log = sent.clone();
            let dir = tempfile::tempdir().unwrap();
            crate::ipc::fake(dir.path(), move |req| {
                let mut log = log.lock().unwrap();
                match req {
                    Req::AddRule(new) => log.push(format!("加 {} {}", new.sub, new.value)),
                    // 第二次撤不了
                    Req::UndoRule(_) if log.len() > 1 => {
                        return Resp::Err("改过了".into());
                    }
                    Req::UndoRule(line) => log.push(format!("撤销 {line}")),
                    _ => return Resp::Err("假的".into()),
                }
                Resp::Ok
            });
            let link = Link {
                dir: dir.path().into(),
                token: String::new(),
            };
            let b = s.w.global::<crate::Bridge>();
            notice::wire(&s.w, &link);
            wire(&s.w, &link);
            let notice = || (b.get_notice_kind(), String::from(b.get_notice()));
            let (add, undo) = ("加 甲 a.example", "撤销 DOMAIN,a.example,PROXY");
            for (undone, log) in [
                ((2, "已撤销"), &[add, undo][..]),
                ((4, "改过了"), &[add, undo, add]),
            ] {
                FORM.set(Some(Form {
                    sub: "甲".into(),
                    conn: None,
                }));
                b.set_rule_domain("a.example".into());
                b.set_rule_target("PROXY".into());
                b.set_rule_open(true);
                b.invoke_rule_changed();
                b.invoke_add_rule();
                s.until(|| b.get_notice_kind() != 1);
                assert_eq!(notice(), (2, "已加规则：DOMAIN,a.example,PROXY".into()));
                assert!(!b.get_rule_open());
                s.pass(Duration::from_secs(60));
                assert_eq!(b.get_notice_action(), "撤销");
                b.invoke_notice_act();
                assert_eq!((b.get_notice_kind(), &*b.get_notice_action()), (1, ""));
                s.until(|| b.get_notice_kind() != 1);
                assert_eq!(notice(), (undone.0, undone.1.into()));
                assert_eq!(*sent.lock().unwrap(), log);
            }
        });
    }
}
