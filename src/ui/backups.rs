//! 设置页“备份”页签的接线：定时备份和存着的那几份（7e 设计 §5.1）。
use super::{Link, act, ask, model, reload, settings, sync};
use crate::backup::File;
use crate::ipc::{Req, Resp};
use model::headline;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::rc::Rc;

thread_local! {
    /// 原地更新：整个换掉会让键盘焦点丢失
    static ROWS: Rc<VecModel<crate::BackupRow>> = Rc::default();
}

/// 随 5 秒一次的刷新走：后台随时可能多存一份，“几分钟前”也要跟着变
pub(super) fn show(files: &[File]) {
    let now = super::sets::now();
    let rows = files.iter().map(|f| model::backup_row(f, now)).collect();
    ROWS.with(|r| sync(r, rows));
}

/// 恢复、删除一份。`done` 是成了之后的提示
fn run(w: &slint::Weak<crate::MainWindow>, l: &Link, name: &str, req: Req, done: &'static str) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if !b.get_backup_busy().is_empty() || b.get_restore_busy() {
        return;
    }
    b.set_backup_busy(name.into());
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, req, move |w, resp: Result<Resp, String>| {
        w.global::<crate::Bridge>().set_backup_busy("".into());
        let message = resp.map_or_else(|e| headline(&e), |_| done.into());
        // 端口、测速地址这些输入框是进页面时填的，跟着恢复出来的设置重取
        settings::open_settings(&wk, &link);
        reload(&wk, &link, Some(message));
    });
}

pub(super) fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    b.set_backups(ModelRc::from(ROWS.with(Rc::clone)));
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_set_backup_every(move |hours| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_backup_every(hours);
        }
        act(&wk, &l, Req::SetBackupEvery(hours.unsigned_abs()), "");
    });
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_restore_backup(move |name| {
        let done = tr!("已恢复备份", "Backup restored");
        run(&wk, &l, &name, Req::RestoreBackup(name.to_string()), done);
    });
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_remove_backup(move |name| {
        let done = tr!("已删除", "Deleted");
        run(&wk, &l, &name, Req::RemoveBackup(name.to_string()), done);
    });
}
