//! 订阅页的接线：更新、全部更新、编辑（4c 设计 §4）。判断在 `model.rs` 里。
use super::{Link, STATE, ask, model, reload};
use crate::engine::SubEdit;
use crate::ipc::{Req, Resp};
use model::headline;
use slint::{ComponentHandle, Model, SharedString};

/// 记下哪些订阅正在更新并反映到行上；定时刷新按这份记录重画
fn mark(ids: &[SharedString], on: bool) {
    STATE.with_borrow_mut(|s| {
        for id in ids {
            if on {
                s.updating.insert(id.clone());
            } else {
                s.updating.remove(id);
            }
        }
        for i in 0..s.subs.row_count() {
            if let Some(mut row) = s.subs.row_data(i) {
                let busy = s.updating.contains(&row.id);
                if row.busy != busy {
                    row.busy = busy;
                    s.subs.set_row_data(i, row);
                }
            }
        }
    });
}

fn update_one(w: &slint::Weak<crate::MainWindow>, l: &Link, id: SharedString) {
    mark(std::slice::from_ref(&id), true);
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::UpdateSub(id.to_string()), move |_, resp| {
        mark(&[id], false);
        let message = match resp {
            Ok(_) => tr!("已更新", "Updated").into(),
            Err(e) => headline(&e),
        };
        reload(&wk, &link, Some(message));
    });
}

/// 逐个调现有的更新请求：一个失败不耽误后面的，失败原因记在各自的订阅上
fn update_all(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let ids: Vec<SharedString> = STATE.with_borrow(|s| s.subs.iter().map(|r| r.id).collect());
    ui.global::<crate::Bridge>().set_updating_all(true);
    mark(&ids, true);
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let (mut ok, mut failed) = (0, 0);
        for id in ids {
            match l.call(Req::UpdateSub(id.to_string())) {
                Ok(Resp::Err(_)) | Err(_) => failed += 1,
                Ok(_) => ok += 1,
            }
            let _ = slint::invoke_from_event_loop(move || mark(&[id], false));
            reload(&w, &l, None);
        }
        let ui = w.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                ui.global::<crate::Bridge>().set_updating_all(false);
            }
        });
        reload(&w, &l, Some(model::update_summary(ok, failed)));
    });
}

fn open_edit(w: &slint::Weak<crate::MainWindow>, row: crate::SubRow) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    b.set_edit_error("".into());
    b.set_interval_error("".into());
    b.set_edit_busy(false);
    b.set_edit_url("".into());
    b.set_editing(row);
}

fn save(w: &slint::Weak<crate::MainWindow>, l: &Link, id: SharedString, edit: SubEdit) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    b.set_edit_error("".into());
    b.set_edit_busy(true);
    let (wk, link) = (w.clone(), l.clone());
    let req = Req::EditSub {
        id: id.to_string(),
        edit,
    };
    ask(w, l, req, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        // 等应答期间用户可能已经离开或在改另一份，别动那一页
        let here = b.get_editing().id == id;
        if here {
            b.set_edit_busy(false);
        }
        let message = match resp {
            Ok(_) => {
                if here {
                    b.set_editing(Default::default());
                }
                Some(tr!("已保存", "Saved").into())
            }
            Err(e) if here => {
                b.set_edit_error(headline(&e).into());
                None
            }
            Err(e) => Some(headline(&e)),
        };
        reload(&wk, &link, message);
    });
}

/// 系统文件对话框。挂在主窗口上；取消就什么都不改
fn pick_file(w: &slint::Weak<crate::MainWindow>, edit: bool) {
    let Some(ui) = w.upgrade() else { return };
    let dialog = rfd::AsyncFileDialog::new().set_parent(&ui.window().window_handle());
    let w = w.clone();
    // 对话框要从 UI 线程发起（macOS 的要求），所以不走后台线程
    let _ = slint::spawn_local(async move {
        let Some(file) = dialog.pick_file().await else {
            return;
        };
        let Some(ui) = w.upgrade() else { return };
        let b = ui.global::<crate::Bridge>();
        let path = file.path().to_string_lossy().into_owned().into();
        if edit {
            b.set_edit_url(path);
        } else {
            b.set_add_url(path);
        }
    });
}

pub(super) fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    {
        let wk = w.as_weak();
        b.on_pick_file(move |edit| pick_file(&wk, edit));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_update_sub(move |id| update_one(&wk, &l, id));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_update_all(move || update_all(&wk, &l));
    }
    {
        let wk = w.as_weak();
        b.on_edit_sub(move |row| open_edit(&wk, row));
    }
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_save_sub(move |id, name, url, kind, ua, interval| {
        let Some(ui) = wk.upgrade() else { return };
        let b = ui.global::<crate::Bridge>();
        if b.get_edit_busy() {
            return;
        }
        let interval = match model::parse_interval(&interval) {
            Ok(v) => v,
            Err(e) => return b.set_interval_error(e.into()),
        };
        b.set_interval_error("".into());
        let edit = SubEdit {
            name: name.into(),
            url: Some(url.into()),
            kind: model::kind_id(&kind).into(),
            ua: Some(ua.into()),
            interval,
        };
        save(&wk, &l, id, edit);
    });
}
