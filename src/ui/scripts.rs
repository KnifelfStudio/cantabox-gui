//! 设置页“规则”页签里的“全局脚本”（整改设计 §9）。存哪、怎么跑都由托盘定，这里只列出来、打开编辑器。
use super::notice::{self, Shown};
use super::{Link, STATE, act_then, ask, model::headline, reload, settings, sync};
use crate::engine::ScriptInfo;
use crate::ipc::{Req, Resp};
use slint::{ComponentHandle, ModelRc, SharedString};

fn rows(scripts: &[ScriptInfo]) -> Vec<crate::ScriptRow> {
    let row = |s: &ScriptInfo| crate::ScriptRow {
        id: s.id.as_str().into(),
        name: s.name.as_str().into(),
        on: s.on,
        error: s.error.as_deref().map(headline).unwrap_or_default().into(),
    };
    scripts.iter().map(row).collect()
}

fn add(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_script_adding() {
        return;
    }
    b.set_script_adding(true);
    let job = notice::begin(&ui, "");
    let (wk, link, name) = (w.clone(), l.clone(), b.get_script_name());
    ask(w, l, Req::AddScript(name.to_string()), move |w, resp| {
        let b = w.global::<crate::Bridge>();
        let result = match resp {
            Ok(Resp::Id(id)) => {
                // 等应答时可能已经在填下一个的名称了
                if b.get_script_name() == name {
                    b.set_script_name("".into());
                }
                settings::edit(&wk, &link, |s| s.ensure_script(&id));
                None
            }
            Ok(_) => None,
            Err(e) => Some(Shown::error(headline(&e))),
        };
        reload(&wk, &link, move |w| {
            w.global::<crate::Bridge>().set_script_adding(false);
            notice::end(w, job, result);
        });
    });
}

/// 开关、删除一个：做完之前别的都不给动，配置一次只换一回
fn change(
    w: &slint::Weak<crate::MainWindow>,
    l: &Link,
    id: SharedString,
    req: Req,
    ok: &'static str,
) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if !b.get_script_busy().is_empty() {
        return;
    }
    b.set_script_removing(matches!(req, Req::RemoveScript(_)));
    b.set_script_busy(id);
    act_then(w, l, req, settings::applying(), ok, |b| {
        b.set_script_busy("".into())
    });
}

pub(super) fn wire(w: &crate::MainWindow, l: &Link) {
    let b = w.global::<crate::Bridge>();
    b.set_scripts(ModelRc::from(STATE.with_borrow(|s| s.scripts.clone())));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_add_script(move || add(&wk, &link));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_edit_script(move |id| settings::edit(&wk, &link, |s| s.ensure_script(&id)));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_set_script(move |id, on| {
        let req = Req::SetScript {
            id: id.to_string(),
            on,
        };
        change(&wk, &link, id, req, "");
    });
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_remove_script(move |id| {
        let req = Req::RemoveScript(id.to_string());
        change(&wk, &link, id, req, tr!("已删除脚本", "Script deleted"));
    });
}

pub(super) fn show(scripts: &[ScriptInfo]) {
    STATE.with_borrow(|s| sync(&s.scripts, rows(scripts)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::ui::subs::tests::Tray;
    use crate::ui::tests::{Screen, on_screen};
    use slint::Model;
    use slint::platform::Key;

    fn names(b: &crate::Bridge<'_>) -> Vec<String> {
        b.get_scripts().iter().map(|r| r.name.into()).collect()
    }

    fn page(s: &Screen, tray: &Tray) {
        let link = tray.link();
        notice::wire(&s.w, &link);
        wire(&s.w, &link);
        s.w.set_settings_tab(2);
        s.open(7);
    }

    /// 内核没跑时也管得了：脚本写错可能正是它没起来的原因
    #[test]
    fn scripts_are_managed_in_settings() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            page(s, &tray);
            assert!(!b.get_running());
            let idle = || {
                s.until(|| !b.get_script_adding() && b.get_script_busy().is_empty());
                s.settle();
            };
            // 最后一个是“新建”，往前是名称框。没填名称：说原因，什么都不建
            s.back_and_enter(1);
            idle();
            assert_eq!(b.get_notice_kind(), 4);
            assert!(b.get_notice().contains("脚本名称"), "{}", b.get_notice());
            assert!(tray.status().scripts.is_empty());

            b.set_script_name("甲".into());
            s.enter();
            idle();
            let made = tray.status().scripts;
            assert_eq!((names(&b), made.len()), (vec!["甲".to_string()], 1));
            assert!(made[0].on);
            assert_eq!(b.get_script_name(), "", "加成了要清空");
            let store = Store::new(tray.link().dir).unwrap();
            let file = |id: &str| store.script_file(id).unwrap();
            let edited = crate::platform::take_edited;
            assert_eq!(edited(), [file(&made[0].id)], "新建完就打开");
            assert!(file(&made[0].id).exists());

            // 重名：名称留着给人改，不开编辑器
            b.set_script_name("甲".into());
            s.enter();
            idle();
            assert_eq!((b.get_notice_kind(), &*b.get_script_name()), (4, "甲"));
            b.set_script_name("乙".into());
            s.enter();
            idle();
            assert_eq!(names(&b), ["甲", "乙"]);
            let ids: Vec<_> = tray.status().scripts.into_iter().map(|m| m.id).collect();
            assert_eq!(edited(), [file(&ids[1])]);

            // 焦点还在“新建”：往后是第一行的编辑、垃圾桶、开关
            let on = || {
                tray.status()
                    .scripts
                    .iter()
                    .map(|m| m.on)
                    .collect::<Vec<_>>()
            };
            s.press(Key::Tab);
            s.enter();
            assert_eq!(edited(), [file(&ids[0])]);
            s.press(Key::Tab);
            s.press(Key::Tab);
            s.enter();
            idle();
            assert_eq!(on(), [false, true]);
            s.enter();
            idle();
            assert_eq!(on(), [true, true], "焦点还在这个开关上");

            // 垃圾桶上连按两下：第二下是“取消”，焦点回到垃圾桶
            s.back_and_enter(1);
            s.enter();
            assert_eq!(names(&b).len(), 2);
            s.enter();
            s.back_and_enter(1);
            idle();
            assert_eq!((names(&b), on()), (vec!["乙".to_string()], vec![true]));
            assert!(!file(&ids[0]).exists() && file(&ids[1]).exists());
        });
    }

    #[test]
    fn a_broken_script_says_why_on_its_row() {
        let script = |name: &str, on, error: Option<&str>| ScriptInfo {
            id: "0a1b2c3d".into(),
            name: name.into(),
            on,
            error: error.map(Into::into),
        };
        let all = rows(&[
            script("甲", true, Some("SyntaxError: x\nstack")),
            script("乙", false, None),
        ]);
        let row = |r: &crate::ScriptRow| (r.name.to_string(), r.on, r.error.to_string());
        assert_eq!(
            all.iter().map(row).collect::<Vec<_>>(),
            [
                ("甲".into(), true, "SyntaxError: x".into()),
                ("乙".into(), false, String::new())
            ]
        );
    }
}
