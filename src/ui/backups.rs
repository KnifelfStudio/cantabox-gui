//! 设置页“备份”页签的接线：定时备份、存着的那几份、WebDAV（7e 设计 §5.1、§5.2）。
use super::notice::{self, Shown};
use super::{Link, act, ask, model, reload, settings, sync};
use crate::backup::File;
use crate::backup::webdav::Config;
use crate::engine::Status;
use crate::ipc::{Req, Resp};
use crate::store::Secret;
use model::headline;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::rc::Rc;

type Rows = Rc<VecModel<crate::BackupRow>>;
type Window = slint::Weak<crate::MainWindow>;

thread_local! {
    /// 原地更新：整个换掉会让键盘焦点丢失
    static LOCAL: Rows = Rows::default();
    static REMOTE: Rows = Rows::default();
}

fn fill(rows: &'static std::thread::LocalKey<Rows>, files: &[File]) {
    let now = super::sets::now();
    let new = files.iter().map(|f| model::backup_row(f, now)).collect();
    rows.with(|r| sync(r, new));
}

/// 随 5 秒一次的刷新走：后台随时可能多存一份，“几分钟前”也要跟着变
pub(super) fn show(b: &crate::Bridge<'_>, st: &Status, files: &[File]) {
    let error = |e: &Option<String>| e.as_deref().map(headline).unwrap_or_default();
    b.set_backup_every(i32::try_from(st.backup_every_h).unwrap_or(0));
    b.set_backup_error(error(&st.backup_error).into());
    fill(&LOCAL, files);
    b.set_webdav_set(st.webdav.is_some());
    b.set_webdav_error(error(&st.webdav_error).into());
    match &st.webdav {
        Some(d) => {
            b.set_webdav_url(d.url.as_str().into());
            b.set_webdav_user(d.user.0.as_str().into());
            b.set_webdav_auto(d.auto);
        }
        None => {
            b.set_webdav_url("".into());
            b.set_webdav_user("".into());
            b.set_webdav_auto(false);
            forget_remote(b);
        }
    }
}

/// 换了服务器：上一台的列表不能留着，点“删除”会删到新的那台上
fn forget_remote(b: &crate::Bridge<'_>) {
    b.set_remote_state(0);
    fill(&REMOTE, &[]);
}

/// 恢复、删除一份。`busy`、`done` 是进行中和成了之后的提示
fn run(
    w: &Window,
    l: &Link,
    remote: bool,
    name: &str,
    req: Req,
    (busy, done): (&'static str, &'static str),
) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let idle = b.get_backup_busy().is_empty() && b.get_remote_busy().is_empty();
    if !idle || b.get_restore_busy() {
        return;
    }
    if remote {
        b.set_remote_busy(name.into());
    } else {
        b.set_backup_busy(name.into());
    }
    let id = notice::begin(&ui, busy);
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, req, move |w, resp: Result<Resp, String>| {
        let b = w.global::<crate::Bridge>();
        b.set_backup_busy("".into());
        b.set_remote_busy("".into());
        let result = resp.map_or_else(|e| Shown::error(headline(&e)), |_| Shown::ok(done));
        if remote {
            load_remote(&wk, &link);
        }
        // 端口、测速地址这些输入框是进页面时填的，跟着恢复出来的设置重取
        settings::open_settings(&wk, &link);
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

fn load_remote(w: &Window, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_remote_state() == 1 {
        return;
    }
    let before = b.get_remote_state();
    b.set_remote_state(1);
    let busy = tr!(
        "正在读取 WebDAV 上的备份…",
        "Listing the backups on WebDAV…"
    );
    let id = notice::begin(&ui, busy);
    ask(w, l, Req::RemoteBackups, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        if b.get_remote_state() != 1 {
            return notice::end(w, id, None); // 等的时候换了服务器
        }
        let mut failed = None;
        match resp {
            Ok(Resp::Backups(files)) => {
                fill(&REMOTE, &files);
                b.set_remote_state(2);
            }
            Ok(_) => b.set_remote_state(before),
            Err(e) => {
                b.set_remote_state(before);
                failed = Some(Shown::error(headline(&e)));
            }
        }
        notice::end(w, id, failed);
    });
}

fn set_webdav(w: &Window, l: &Link, url: &str, user: &str, auto: bool) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_webdav_saving() {
        return;
    }
    b.set_webdav_bad("".into());
    b.set_webdav_saving(true);
    let id = notice::begin(&ui, tr!("正在连接 WebDAV…", "Connecting to WebDAV…"));
    let new = Config {
        url: url.into(),
        user: Secret(user.trim().into()),
        pass: Secret(b.get_webdav_pass().into()),
        auto,
    };
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::SetWebdav(new), move |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_webdav_saving(false);
        let result = match resp {
            Ok(_) => {
                b.set_webdav_pass("".into());
                forget_remote(&b);
                Some(Shown::ok(tr!(
                    "已保存 WebDAV 设置",
                    "WebDAV settings saved"
                )))
            }
            Err(e) => {
                b.set_webdav_bad(headline(&e).into());
                None
            }
        };
        reload(&wk, &link, move |w| notice::end(w, id, result));
    });
}

fn upload(w: &Window, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_webdav_uploading() {
        return;
    }
    b.set_webdav_uploading(true);
    let id = notice::begin(&ui, tr!("正在上传备份…", "Uploading the backup…"));
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::UploadBackup, move |w, resp| {
        w.global::<crate::Bridge>().set_webdav_uploading(false);
        let result = match resp {
            Ok(_) => {
                load_remote(&wk, &link);
                Shown::ok(tr!("已上传", "Uploaded"))
            }
            Err(e) => Shown::error(headline(&e)),
        };
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

pub(super) fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    b.set_backups(ModelRc::from(LOCAL.with(Rc::clone)));
    b.set_remote_backups(ModelRc::from(REMOTE.with(Rc::clone)));
    macro_rules! hook {
        ($on:ident, |$wk:ident, $l:ident $(, $a:ident)*| $body:expr) => {{
            let ($wk, $l) = (w.as_weak(), link.clone());
            b.$on(move |$($a),*| $body);
        }};
    }
    hook!(on_set_backup_every, |wk, l, hours| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_backup_every(hours);
        }
        act(&wk, &l, Req::SetBackupEvery(hours.unsigned_abs()), "", "");
    });
    // 每次现取：语言可能换过
    let restore = || {
        (
            tr!("正在恢复备份…", "Restoring the backup…"),
            tr!("已恢复备份", "Backup restored"),
        )
    };
    let delete = || {
        (
            tr!("正在删除备份…", "Deleting the backup…"),
            tr!("已删除", "Deleted"),
        )
    };
    hook!(on_restore_backup, |wk, l, name| {
        let req = Req::RestoreBackup(name.to_string());
        run(&wk, &l, false, &name, req, restore());
    });
    hook!(on_remove_backup, |wk, l, name| {
        let req = Req::RemoveBackup(name.to_string());
        run(&wk, &l, false, &name, req, delete());
    });
    hook!(on_restore_remote, |wk, l, name| {
        let req = Req::RestoreRemote(name.to_string());
        run(&wk, &l, true, &name, req, restore());
    });
    hook!(on_remove_remote, |wk, l, name| {
        let req = Req::RemoveRemote(name.to_string());
        run(&wk, &l, true, &name, req, delete());
    });
    hook!(on_set_webdav, |wk, l, url, user| {
        let auto = wk
            .upgrade()
            .is_some_and(|w| w.global::<crate::Bridge>().get_webdav_auto());
        set_webdav(&wk, &l, &url, &user, auto);
    });
    // 只改这一项：地址和用户名用存着的，不带上输入框里改到一半的
    hook!(on_set_webdav_auto, |wk, l, on| {
        let Some(w) = wk.upgrade() else { return };
        let b = w.global::<crate::Bridge>();
        b.set_webdav_auto(on);
        let new = Config {
            url: b.get_webdav_url().into(),
            user: Secret(b.get_webdav_user().into()),
            pass: Secret::default(),
            auto: on,
        };
        act(&wk, &l, Req::SetWebdav(new), "", "");
    });
    hook!(on_remove_webdav, |wk, l| {
        let done = tr!("已移除 WebDAV 设置", "WebDAV settings removed");
        act(&wk, &l, Req::RemoveWebdav, "", done);
    });
    hook!(on_load_remote, |wk, l| load_remote(&wk, &l));
    hook!(on_upload_backup, |wk, l| upload(&wk, &l));
}
