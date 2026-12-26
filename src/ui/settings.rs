//! 设置页与最终配置页的接线（4c 设计 §3）。判断在 `model.rs` 里。
use super::notice::{self, Shown};
use super::{Link, STATE, act, act_then, ask, model, reload, subs, sync};
use crate::engine::{APP, ConfigView, Download, GEO, KernelInfo, Status, UpdateCheck, now};
use crate::hotkey::{self, Recorded};
use crate::ipc::{Req, Resp};
use crate::store::{PortKind, Store};
use crate::update::AppCheck;
use model::headline;
use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{ModifiersState, PhysicalKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

/// 内核行和检查更新的结果。更新要几分钟，设置页离开再进来会重建，所以放在这里
#[derive(Default)]
struct Kernels {
    info: Vec<KernelInfo>,
    checks: Vec<UpdateCheck>,
    /// CantaBox 自己的
    app: Option<Result<AppCheck, String>>,
    upgrading: bool,
    /// 上次升级没成的原因
    upgrade_error: Option<String>,
    /// 正在更新的那个
    busy: Option<String>,
    /// 正在下的，向托盘问来的。只由 `poll_download` 写：定时刷新带回来的可能是下完之前的样子
    download: Option<Download>,
    /// 点过“取消”，还没停下来
    cancelling: bool,
    /// 已经在问进度了
    polling: bool,
    /// 从这个窗口点的、还没有结果的更新有几个
    asked: usize,
    /// 原地更新：整个换掉会让键盘焦点丢失
    rows: Rc<VecModel<crate::KernelRow>>,
}

thread_local! {
    /// 取回来的配置，切换“主内核 / 中转”时不用再问托盘
    static CONFIG: RefCell<Option<ConfigView>> = const { RefCell::new(None) };
    static KERNELS: RefCell<Kernels> = RefCell::default();
}

impl Kernels {
    /// 正在下的就是 `what`。可能是关掉的那个窗口点的，这边没有记录
    fn downloading(&self, what: &str) -> bool {
        self.download.as_ref().is_some_and(|d| d.what == what)
    }

    /// 从这个窗口点的有结果了。别的还在下就不动：托盘一次只更新一样，这个是马上被拒绝的
    fn finished(&mut self, what: &str) {
        self.asked -= 1;
        if self.downloading(what) {
            self.download = None;
            self.cancelling = false;
        }
    }
}

fn render_kernels(b: &crate::Bridge<'_>) {
    let rows = KERNELS.with_borrow(|k| {
        let rows = k.info.iter().map(|i| {
            let check = k.checks.iter().find(|c| c.name == i.name);
            let busy = k.busy.as_deref() == Some(&i.name) || k.downloading(&i.name);
            model::kernel_row(i, check, busy)
        });
        sync(&k.rows, rows.collect());
        k.rows.clone()
    });
    let (what, text) = KERNELS.with_borrow(|k| match &k.download {
        Some(d) if k.cancelling => (d.what.clone(), tr!("正在取消…", "Cancelling…").to_string()),
        Some(d) => (d.what.clone(), model::download_text(d.done, d.total)),
        None => Default::default(),
    });
    b.set_download_what(what.into());
    b.set_download_text(text.into());
    b.set_kernels(ModelRc::from(rows));
    // 换语言也走这里，状态文字跟着换
    let row = KERNELS
        .with_borrow(|k| model::app_row(k.app.as_ref(), k.upgrading, k.upgrade_error.as_deref()));
    let note = model::upgrade_note(std::env::consts::OS, &row.newer);
    b.set_upgrade_note(note.into());
    b.set_app_status(row.status.into());
    b.set_app_newer(row.newer.into());
    b.set_app_error(row.error.into());
}

/// 留着的错误是旧语言的，多半由托盘拼好送来，这边翻不了：换语言时清掉，再做一次就有新的
fn drop_errors(b: &crate::Bridge<'_>) {
    KERNELS.with_borrow_mut(|k| {
        // 有新版本的留着，更新按钮靠它
        k.checks
            .retain_mut(|c| c.error.take().is_none() || c.newer.is_some());
        k.app = k.app.take().filter(Result::is_ok);
    });
    b.set_geo_error("".into());
    b.set_store_error("".into());
    edit_links(|row| row.error = "".into());
    b.set_port_error("".into());
    b.set_url_error("".into());
    b.set_bypass_error("".into());
    b.set_webdav_bad("".into());
    b.set_rule_error("".into());
    subs::drop_errors(b);
    render_kernels(b);
}

fn load_kernels(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    ask(w, l, Req::About, |w, resp| {
        let Ok(Resp::About(info)) = resp else {
            return;
        };
        KERNELS.with_borrow_mut(|k| k.info = info);
        render_kernels(&w.global::<crate::Bridge>());
    });
}

fn check_updates(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_update_checking() {
        return;
    }
    b.set_update_checking(true);
    let id = notice::begin(&ui, tr!("正在检查更新…", "Checking for updates…"));
    ask(w, l, Req::CheckUpdates, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_update_checking(false);
        let mut failed = None;
        match resp {
            Ok(Resp::Updates(checks, app)) => {
                KERNELS.with_borrow_mut(|k| {
                    k.checks = checks;
                    k.app = Some(app);
                });
                render_kernels(&b);
            }
            Ok(_) => {}
            Err(e) => failed = Some(Shown::error(headline(&e))),
        }
        notice::end(w, id, failed);
    });
}

/// 状态里和更新有关的。自动检查查到的，没手动查过就先照它显示
pub(super) fn show_updates(b: &crate::Bridge<'_>, st: &Status) {
    b.set_auto_check(st.auto_check);
    b.set_can_upgrade(st.can_upgrade);
    b.set_geo_note(model::geo_note(st.geo_at, now(), st.service).into());
    KERNELS.with_borrow_mut(|k| {
        k.upgrading = st.upgrading;
        k.upgrade_error = st.upgrade_error.clone();
        for (name, version) in &st.updates {
            if k.info.iter().any(|i| i.name == *name) {
                if !k.checks.iter().any(|c| c.name == *name) {
                    k.checks.push(UpdateCheck {
                        name: name.clone(),
                        newer: Some(version.clone()),
                        error: None,
                    });
                }
            } else if k.app.is_none() && name == APP {
                k.app = Some(Ok(AppCheck::Newer(version.clone())));
            }
        }
    });
    render_kernels(b);
}

/// 隔多久问一次下到哪了
const POLL: Duration = Duration::from_millis(500);

/// `after` 之后问一次下载进度，还在下就一直问下去。已经在问的不再起一份
pub(super) fn follow_download(w: &slint::Weak<crate::MainWindow>, l: &Link, after: Duration) {
    if KERNELS.with_borrow_mut(|k| std::mem::replace(&mut k.polling, true)) {
        return;
    }
    let (w, l) = (w.clone(), l.clone());
    slint::Timer::single_shot(after, move || poll_download(&w, &l));
}

fn poll_download(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::Progress, move |w, resp| {
        let now = match resp {
            Ok(Resp::Progress(now)) => now,
            _ => None,
        };
        let (more, stopped) = KERNELS.with_borrow_mut(|k| {
            k.polling = false;
            let had = std::mem::replace(&mut k.download, now).is_some();
            let has = k.download.is_some();
            k.cancelling &= has;
            // 点了更新，但还在查有没有新版本：接着等。下完了就不用问了
            (has || k.asked > 0 && !had, had && !has)
        });
        render_kernels(&w.global::<crate::Bridge>());
        if more {
            follow_download(&wk, &link, POLL);
        }
        // 关掉的那个窗口点的更新，这里等不到结果：是在装还是已经取消，状态里才有
        if stopped {
            reload(&wk, &link, |_| ());
        }
    });
}

fn cancelled() -> Shown {
    Shown::info(tr!("已取消下载", "Download cancelled"))
}

fn cancel_download(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    if KERNELS.with_borrow_mut(|k| std::mem::replace(&mut k.cancelling, true)) {
        return;
    }
    render_kernels(&ui.global::<crate::Bridge>());
    let id = notice::begin(&ui, "");
    ask(w, l, Req::CancelDownload, move |w, resp| {
        let result = match resp {
            // 托盘答应了就一定会停。从这个窗口点的更新自己会有结果，到那时再说；关掉的那个窗口点的没有
            Ok(_) => KERNELS.with_borrow(|k| k.asked == 0).then(cancelled),
            Err(e) => {
                KERNELS.with_borrow_mut(|k| k.cancelling = false);
                render_kernels(&w.global::<crate::Bridge>());
                Some(Shown::error(headline(&e)))
            }
        };
        notice::end(w, id, result);
    });
}

/// 成了的话托盘会退出，窗口跟着被关掉，等不到应答
fn upgrade(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let started = KERNELS.with_borrow_mut(|k| !std::mem::replace(&mut k.upgrading, true));
    if !started {
        return;
    }
    KERNELS.with_borrow_mut(|k| k.asked += 1);
    follow_download(w, l, POLL);
    render_kernels(&ui.global::<crate::Bridge>());
    let id = notice::begin(&ui, tr!("正在安装新版本…", "Installing the new version…"));
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::Upgrade, move |w, resp| {
        let (failed, result) = match resp {
            Ok(Resp::Cancelled) => (None, cancelled()),
            Ok(_) => return,
            Err(e) => (Some(e.clone()), Shown::error(headline(&e))),
        };
        KERNELS.with_borrow_mut(|k| {
            k.finished(APP);
            k.upgrading = false;
            k.upgrade_error = failed;
        });
        render_kernels(&w.global::<crate::Bridge>());
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

fn update_geo(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_geo_busy() || KERNELS.with_borrow(|k| k.downloading(GEO)) {
        return;
    }
    KERNELS.with_borrow_mut(|k| k.asked += 1);
    follow_download(w, l, POLL);
    b.set_geo_busy(true);
    b.set_geo_error("".into());
    let id = notice::begin(&ui, tr!("正在更新地理数据…", "Updating geo data…"));
    let (wk, link) = (w.clone(), l.clone());
    // 装了 TUN 服务的话可能一直停在系统授权框上
    ask(w, l, Req::UpdateGeo, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_geo_busy(false);
        KERNELS.with_borrow_mut(|k| k.finished(GEO));
        render_kernels(&b);
        let result = match resp {
            Ok(Resp::Cancelled) => cancelled(),
            Ok(Resp::Changed(false)) => {
                Shown::info(tr!("地理数据已是最新", "Geo data is up to date"))
            }
            Ok(_) => Shown::ok(tr!("地理数据已更新", "Geo data updated")),
            Err(e) => {
                b.set_geo_error(headline(&e).into());
                Shown::error(headline(&e))
            }
        };
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

/// 浏览器从窗口进程拉起，理由同 `edit`
fn open_download(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    let id = notice::begin(&ui, "");
    let version = ui.global::<crate::Bridge>().get_app_newer();
    let opened = crate::platform::open_url(&crate::update::app_page(&version));
    let failed = opened.err().map(|e| {
        Shown::error(trf!(
            "打开下载页失败：{e}",
            "Cannot open the download page: {e}"
        ))
    });
    notice::end(&ui, id, failed);
}

fn update_kernel(w: &slint::Weak<crate::MainWindow>, l: &Link, name: String) {
    let Some(ui) = w.upgrade() else { return };
    let started = KERNELS.with_borrow_mut(|k| {
        if k.busy.is_some() || k.downloading(&name) {
            return false;
        }
        k.busy = Some(name.clone());
        k.asked += 1;
        if let Some(c) = k.checks.iter_mut().find(|c| c.name == name) {
            c.error = None;
        }
        true
    });
    if !started {
        return;
    }
    follow_download(w, l, POLL);
    render_kernels(&ui.global::<crate::Bridge>());
    let id = notice::begin(&ui, &trf!("正在更新 {name}…", "Updating {name}…"));
    let (wk, link) = (w.clone(), l.clone());
    // 装了 TUN 服务的话可能一直停在系统授权框上
    ask(w, l, Req::UpdateKernel(name.clone()), move |w, resp| {
        let result = KERNELS.with_borrow_mut(|k| {
            k.finished(&name);
            k.busy = None;
            let check = k.checks.iter_mut().find(|c| c.name == name);
            match resp {
                Ok(Resp::Cancelled) => cancelled(),
                Ok(_) => {
                    if let Some(c) = check {
                        c.newer = None;
                    }
                    Shown::ok(trf!("{name} 已更新", "{name} updated"))
                }
                Err(e) => {
                    if let Some(c) = check {
                        c.error = Some(e.clone());
                    }
                    Shown::error(headline(&e))
                }
            }
        });
        render_kernels(&w.global::<crate::Bridge>());
        load_kernels(&wk, &link);
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

fn show_lines(b: &crate::Bridge<'_>, relay: bool) {
    let text = CONFIG.with_borrow(|c| {
        c.as_ref().map(|c| match &c.relay {
            Some(r) if relay => r.clone(),
            _ => c.main.clone(),
        })
    });
    let (lines, columns) = model::config_lines(text.as_deref().unwrap_or(""));
    let lines: Vec<SharedString> = lines.into_iter().map(Into::into).collect();
    b.set_config_show_relay(relay);
    b.set_config_columns(i32::try_from(columns).unwrap_or(i32::MAX));
    b.set_config_lines(ModelRc::new(VecModel::from(lines)));
}

fn open_config(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if !b.get_running() {
        b.set_config_state(2);
        return;
    }
    b.set_config_state(0);
    ask(w, l, Req::Config, |w, resp| {
        let b = w.global::<crate::Bridge>();
        match resp {
            Ok(Resp::Config(c)) => {
                b.set_config_kernel(c.kernel.as_str().into());
                b.set_config_relay(c.relay.is_some());
                CONFIG.set(Some(c));
                show_lines(&b, false);
                b.set_config_state(1);
            }
            Ok(_) => {}
            Err(e) => {
                b.set_config_error(headline(&e).into());
                b.set_config_state(3);
            }
        }
    });
}

pub(super) fn open_settings(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    b.set_port_error("".into());
    b.set_url_error("".into());
    b.set_bypass_error("".into());
    b.set_recording("".into());
    b.set_restore_file("".into());
    b.set_webdav_pass("".into());
    b.set_webdav_bad("".into());
    b.set_autostart(crate::platform::autostart_enabled());
    edit_links(|row| row.error = "".into());
    load_links(w);
    load_kernels(w, l);
}

/// 保存与打开对话框要从 UI 线程发起（macOS 的要求），同订阅页的选文件
fn backup(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&ui.window().window_handle())
        .set_file_name("cantabox-backup.json");
    let (w, l) = (w.clone(), l.clone());
    let _ = slint::spawn_local(async move {
        let Some(file) = dialog.save_file().await else {
            return;
        };
        let path = file.path().to_path_buf();
        let shown = path.display().to_string();
        let Some(ui) = w.upgrade() else { return };
        let id = notice::begin(&ui, tr!("正在导出备份…", "Exporting the backup…"));
        ask(&w, &l, Req::Backup(path), move |w, resp| {
            let result = match resp {
                Ok(_) => Shown::ok(trf!("已导出到 {shown}", "Exported to {shown}")),
                Err(e) => Shown::error(headline(&e)),
            };
            notice::end(w, id, Some(result));
        });
    });
}

fn pick_restore(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    let dialog = rfd::AsyncFileDialog::new().set_parent(&ui.window().window_handle());
    let w = w.clone();
    let _ = slint::spawn_local(async move {
        let Some(file) = dialog.pick_file().await else {
            return;
        };
        let Some(ui) = w.upgrade() else { return };
        let b = ui.global::<crate::Bridge>();
        b.set_restore_name(file.file_name().into());
        b.set_restore_file(file.path().to_string_lossy().into_owned().into());
    });
}

fn restore(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let path = b.get_restore_file();
    if path.is_empty() || b.get_restore_busy() {
        return;
    }
    b.set_restore_file("".into());
    b.set_restore_busy(true);
    let id = notice::begin(&ui, tr!("正在恢复备份…", "Restoring the backup…"));
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::Restore(path.as_str().into()), move |w, resp| {
        w.global::<crate::Bridge>().set_restore_busy(false);
        let result = match resp {
            Ok(_) => Shown::ok(tr!("已恢复备份", "Backup restored")),
            Err(e) => Shown::error(headline(&e)),
        };
        // 端口、测速地址这些输入框是进页面时填的，跟着新设置重取
        open_settings(&wk, &link);
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

/// `row`：哪个端口，按 `PortKind` 排
fn set_port(w: &slint::Weak<crate::MainWindow>, l: &Link, row: i32, text: &str) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_port_busy() {
        return;
    }
    b.set_port_row(row);
    let kind = match row {
        0 => PortKind::Mixed,
        1 => PortKind::Http,
        _ => PortKind::Socks,
    };
    let port = match model::parse_port(text, kind != PortKind::Mixed) {
        Ok(p) => p,
        Err(e) => return b.set_port_error(e.into()),
    };
    b.set_port_error("".into());
    b.set_port_busy(true);
    let id = notice::begin(&ui, tr!("正在更换端口…", "Changing the port…"));
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::SetPort(kind, port), move |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_port_busy(false);
        let result = match resp {
            Ok(_) if port == 0 => Some(Shown::ok(tr!("端口已关闭", "Port closed"))),
            Ok(_) => Some(Shown::ok(trf!(
                "端口已改为 {port}",
                "Port changed to {port}"
            ))),
            Err(e) => {
                b.set_port_error(headline(&e).into());
                None
            }
        };
        reload(&wk, &link, move |w| notice::end(w, id, result));
    });
}

fn set_bypass(w: &slint::Weak<crate::MainWindow>, l: &Link, text: &str) {
    let Some(ui) = w.upgrade() else { return };
    ui.global::<crate::Bridge>().set_bypass_error("".into());
    // 系统代理开着的话要重设一遍
    let id = notice::begin(&ui, tr!("正在保存绕过名单…", "Saving the bypass list…"));
    let (wk, link) = (w.clone(), l.clone());
    let list = model::split_bypass(text);
    ask(w, l, Req::SetProxyBypass(list), move |w, resp| {
        let result = match resp {
            Ok(_) => Some(Shown::ok(tr!("已保存绕过名单", "Bypass list saved"))),
            Err(e) => {
                w.global::<crate::Bridge>()
                    .set_bypass_error(headline(&e).into());
                None
            }
        };
        reload(&wk, &link, move |w| notice::end(w, id, result));
    });
}

fn set_url(w: &slint::Weak<crate::MainWindow>, l: &Link, url: String) {
    let Some(ui) = w.upgrade() else { return };
    ui.global::<crate::Bridge>().set_url_error("".into());
    let id = notice::begin(&ui, "");
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::SetTestUrl(url), move |w, resp| {
        let result = match resp {
            Ok(_) => Some(Shown::ok(tr!("已保存测速地址", "Test URL saved"))),
            Err(e) => {
                w.global::<crate::Bridge>()
                    .set_url_error(headline(&e).into());
                None
            }
        };
        reload(&wk, &link, move |w| notice::end(w, id, result));
    });
}

/// 用系统的编辑器打开脚本或覆写，`ensure` 在没有时写一份模板。
/// 编辑器从窗口进程拉起：有界面的进程拉起的才会到前台
pub(super) fn edit(
    w: &slint::Weak<crate::MainWindow>,
    l: &Link,
    ensure: impl FnOnce(&Store) -> std::io::Result<std::path::PathBuf>,
) {
    let Some(ui) = w.upgrade() else { return };
    let id = notice::begin(&ui, "");
    let opened = Store::new(l.dir.clone())
        .and_then(|s| ensure(&s))
        .map_err(|e| e.to_string())
        .and_then(|path| crate::platform::edit_file(&path));
    let failed = opened
        .err()
        .map(|e| Shown::error(trf!("打开编辑器失败：{e}", "Cannot open the editor: {e}")));
    notice::end(&ui, id, failed);
}

/// 改“链接”那几行，没变的不动
fn edit_links(change: impl Fn(&mut crate::LinkRow)) {
    let rows = STATE.with_borrow(|s| s.links.clone());
    let mut new: Vec<_> = rows.iter().collect();
    new.iter_mut().for_each(change);
    sync(&rows, new);
}

/// “从网页导入”里的一行，和它管的几种链接
const LINK_ROWS: [(&str, &[&str]); 3] = [
    ("clash", &["clash"]),
    // 两种写法，用户不用分别点
    ("sing-box", &["sing-box", "singbox"]),
    // 安装时已经登记过，别的程序也不会抢：没归我们才出现，见 `show_links`
    ("cantabox", &["cantabox"]),
];

/// 各种链接归不归我们。Linux 上要起外部命令，放后台线程
fn load_links(w: &slint::Weak<crate::MainWindow>) {
    let w = w.clone();
    std::thread::spawn(move || {
        let ours = LINK_ROWS.map(|(_, all)| all.iter().all(|s| crate::platform::links_ours(s)));
        let _ = w.upgrade_in_event_loop(move |_| show_links(ours));
    });
}

/// `ours` 和 `LINK_ROWS` 一一对应。出现过的行留着：刚登记成功的那行要能看到“已经好了”
fn show_links(ours: [bool; LINK_ROWS.len()]) {
    let rows = STATE.with_borrow(|s| s.links.clone());
    let mut new: Vec<_> = rows.iter().collect();
    for ((scheme, _), ours) in LINK_ROWS.iter().zip(ours) {
        match new.iter_mut().find(|row| row.scheme == *scheme) {
            Some(row) => row.ours = ours,
            None if !ours => new.push(crate::LinkRow {
                scheme: (*scheme).into(),
                ..Default::default()
            }),
            None => {}
        }
    }
    sync(&rows, new);
}

fn claim_links(w: &slint::Weak<crate::MainWindow>, row: SharedString) {
    let Some(ui) = w.upgrade() else { return };
    notice::clear(&ui);
    let w = w.clone();
    std::thread::spawn(move || {
        let mut all = LINK_ROWS.iter().filter(|r| row == r.0).flat_map(|r| r.1);
        let error = all.find_map(|scheme| crate::platform::claim_links(scheme).err());
        let _ = w.upgrade_in_event_loop(move |_| link_error(&row, error));
        load_links(&w);
    });
}

/// 只写在点的那一行；做成了，那一行上次的错误也不留
fn link_error(scheme: &str, error: Option<String>) {
    edit_links(|row| {
        if row.scheme == scheme {
            row.error = error.clone().unwrap_or_default().into();
        }
    });
}

/// 放行（撤销）应用商店程序。只碰系统设置，不经托盘
fn store_apps(w: &slint::Weak<crate::MainWindow>, allow: bool) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_store_busy() != 0 {
        return;
    }
    b.set_store_busy(if allow { 1 } else { 2 });
    b.set_store_error("".into());
    let busy = tr!("等待管理员授权…", "Waiting for administrator approval…");
    let id = notice::begin(&ui, busy);
    let w = w.clone();
    std::thread::spawn(move || {
        // 可能一直停在系统授权框上
        let result = crate::platform::store_apps(allow);
        let _ = w.upgrade_in_event_loop(move |w| {
            let b = w.global::<crate::Bridge>();
            b.set_store_busy(0);
            let result = match result {
                Ok(()) if allow => Some(Shown::ok(tr!("已放行", "Allowed"))),
                Ok(()) => Some(Shown::ok(tr!("已撤销", "Reverted"))),
                Err(e) => {
                    b.set_store_error(e.into());
                    None
                }
            };
            notice::end(&w, id, result);
        });
    });
}

fn uninstall(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_uninstall_busy() {
        return;
    }
    b.set_uninstall_busy(true);
    let id = notice::begin(
        &ui,
        tr!("正在卸载 TUN 服务…", "Uninstalling the TUN service…"),
    );
    let (wk, link) = (w.clone(), l.clone());
    // 可能一直停在系统授权框上
    ask(w, l, Req::UninstallService, move |w, resp| {
        w.global::<crate::Bridge>().set_uninstall_busy(false);
        let result = match resp {
            Ok(_) => Shown::ok(tr!("已卸载 TUN 服务", "TUN service uninstalled")),
            Err(e) => Shown::error(headline(&e)),
        };
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

fn update_service(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_service_update_busy() {
        return;
    }
    b.set_service_update_busy(true);
    let id = notice::begin(&ui, tr!("正在更新 TUN 服务…", "Updating the TUN service…"));
    let (wk, link) = (w.clone(), l.clone());
    // 可能一直停在系统授权框上
    ask(w, l, Req::UpdateService, move |w, resp| {
        w.global::<crate::Bridge>().set_service_update_busy(false);
        let result = match resp {
            Ok(_) => Shown::ok(tr!("TUN 服务已更新", "TUN service updated")),
            Err(e) => Shown::error(headline(&e)),
        };
        reload(&wk, &link, move |w| notice::end(w, id, Some(result)));
    });
}

/// 要重新应用配置的开关：内核自检、重载或重启
pub(super) fn applying() -> &'static str {
    tr!("正在应用…", "Applying…")
}

/// 要重启内核，所以不是一点就变：开关等做完了才动，没做成就还是原来的样子
fn set_allow_lan(w: &slint::Weak<crate::MainWindow>, l: &Link, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_lan_busy() {
        return;
    }
    b.set_lan_busy(true);
    let ok = if on {
        tr!("已允许局域网连接", "LAN connections allowed")
    } else {
        tr!("已关闭局域网连接", "LAN connections turned off")
    };
    act_then(w, l, Req::SetAllowLan(on), applying(), ok, |b| {
        b.set_lan_busy(false);
    });
}

/// 在文件管理器里打开数据目录。从窗口进程拉起，理由同 `edit`
fn open_data_dir(w: &slint::Weak<crate::MainWindow>, dir: &std::path::Path) {
    let Some(ui) = w.upgrade() else { return };
    let id = notice::begin(&ui, "");
    let failed = crate::platform::open_dir(dir).err();
    notice::end(&ui, id, failed.map(Shown::error));
}

/// 开机启动不经托盘：写的是当前用户的启动项，指向的就是本程序
fn set_autostart(w: &slint::Weak<crate::MainWindow>, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let id = notice::begin(&ui, "");
    let failed = crate::platform::set_autostart(on).err();
    ui.global::<crate::Bridge>()
        .set_autostart(crate::platform::autostart_enabled());
    notice::end(&ui, id, failed.map(|e| Shown::error(headline(&e))));
}

fn set_hotkey(w: &slint::Weak<crate::MainWindow>, l: &Link, action: &str, keys: Option<String>) {
    let action = action.to_string();
    act(w, l, Req::SetHotkey { action, keys }, "", "");
}

/// 录热键时接管键盘。认物理键位（`KeyP`）：Slint 给界面的是逻辑字符，macOS 上 Option+A 是 `å`
fn watch_keys(w: &crate::MainWindow, link: &Link) {
    let (wk, link) = (w.as_weak(), link.clone());
    let mut mods = ModifiersState::empty();
    w.window().on_winit_window_event(move |_, event| {
        if let WindowEvent::ModifiersChanged(m) = event {
            mods = m.state();
        }
        let Some(w) = wk.upgrade() else {
            return EventResult::Propagate;
        };
        let b = w.global::<crate::Bridge>();
        let action = b.get_recording();
        if action.is_empty() {
            return EventResult::Propagate;
        }
        let stop = || {
            b.set_recording("".into());
            b.set_hotkey_hint("".into());
        };
        match event {
            // 点到别处或切走窗口：放弃录入
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            }
            | WindowEvent::Focused(false) => stop(),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed => {
                let PhysicalKey::Code(code) = event.physical_key else {
                    return EventResult::PreventDefault;
                };
                if event.repeat {
                    return EventResult::PreventDefault;
                }
                let recorded = hotkey::record(
                    mods.control_key(),
                    mods.alt_key(),
                    mods.shift_key(),
                    mods.super_key(),
                    &format!("{code:?}"),
                );
                match recorded {
                    Recorded::Ignore => return EventResult::Propagate,
                    Recorded::Leave => {
                        stop();
                        return EventResult::Propagate;
                    }
                    Recorded::Cancel => stop(),
                    Recorded::Clear => {
                        stop();
                        set_hotkey(&wk, &link, &action, None);
                    }
                    Recorded::Set(keys) => {
                        stop();
                        set_hotkey(&wk, &link, &action, Some(keys));
                    }
                    Recorded::Invalid(e) => b.set_hotkey_hint(e.into()),
                }
                return EventResult::PreventDefault;
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

pub(super) fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    macro_rules! hook {
        ($on:ident, |$wk:ident, $l:ident $(, $a:ident)*| $body:expr) => {{
            let ($wk, $l) = (w.as_weak(), link.clone());
            b.$on(move |$($a),*| $body);
        }};
    }
    let links = STATE.with_borrow(|s| s.links.clone());
    // 头两行一直在；还没查到归不归我们，先当不归
    links.set_vec(["clash", "sing-box"].map(|scheme| crate::LinkRow {
        scheme: scheme.into(),
        ..Default::default()
    }));
    b.set_links(links.into());
    hook!(on_open_settings, |wk, l| open_settings(&wk, &l));
    hook!(on_check_updates, |wk, l| check_updates(&wk, &l));
    hook!(on_upgrade, |wk, l| upgrade(&wk, &l));
    hook!(on_update_geo, |wk, l| update_geo(&wk, &l));
    hook!(on_cancel_download, |wk, l| cancel_download(&wk, &l));
    hook!(on_open_download, |wk, _l| open_download(&wk));
    hook!(on_update_kernel, |wk, l, name| update_kernel(
        &wk,
        &l,
        name.into()
    ));
    hook!(on_backup, |wk, l| backup(&wk, &l));
    hook!(on_pick_restore, |wk, _l| pick_restore(&wk));
    hook!(on_restore, |wk, l| restore(&wk, &l));
    // 外观和语言先在界面上生效，再让托盘记下
    hook!(on_set_theme, |wk, l, theme| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_theme(theme.clone());
        }
        act(&wk, &l, Req::SetTheme(theme.into()), "", "");
    });
    hook!(on_set_lang, |wk, l, lang| {
        if let Some(w) = wk.upgrade() {
            let b = w.global::<crate::Bridge>();
            b.set_lang(lang.clone());
            crate::i18n::set(&lang);
            crate::i18n::select_ui();
            drop_errors(&b);
        }
        // 内核那几行里有托盘拼好的文字：等它也换了语言再重取。只取这个，不重开设置页：
        // 等应答的几秒里用户可能已经在填密码、录热键
        let (w, link) = (wk.clone(), l.clone());
        act_then(&wk, &l, Req::SetLang(lang.into()), "", "", move |_| {
            load_kernels(&w, &link);
        });
    });
    hook!(on_set_port, |wk, l, row, text| set_port(
        &wk, &l, row, &text
    ));
    hook!(on_set_allow_lan, |wk, l, on| set_allow_lan(&wk, &l, on));
    hook!(on_set_proxy_guard, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_proxy_guard(on);
        }
        act(&wk, &l, Req::SetProxyGuard(on), "", "");
    });
    hook!(on_set_proxy_bypass, |wk, l, text| set_bypass(
        &wk, &l, &text
    ));
    hook!(on_set_test_url, |wk, l, url| set_url(&wk, &l, url.into()));
    hook!(on_uninstall_service, |wk, l| uninstall(&wk, &l));
    hook!(on_update_service, |wk, l| update_service(&wk, &l));
    hook!(on_edit_override, |wk, l, id| edit(&wk, &l, |s| s
        .ensure_override(
            Some(id.as_str()).filter(|id| !id.is_empty())
        )));
    hook!(on_open_data_dir, |wk, l| open_data_dir(&wk, &l.dir));
    hook!(on_claim_links, |wk, _l, row| claim_links(&wk, row));
    hook!(on_store_apps, |wk, _l, allow| store_apps(&wk, allow));
    hook!(on_set_autostart, |wk, _l, on| set_autostart(&wk, on));
    hook!(on_set_silent_start, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_silent_start(on);
        }
        act(&wk, &l, Req::SetSilentStart(on), "", "");
    });
    hook!(on_set_tray_speed, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_tray_speed(on);
        }
        act(&wk, &l, Req::SetTraySpeed(on), "", "");
    });
    hook!(on_set_auto_check, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_auto_check(on);
        }
        act(&wk, &l, Req::SetAutoCheck(on), "", "");
    });
    hook!(on_set_close_on_switch, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_close_on_switch(on);
        }
        act(&wk, &l, Req::SetCloseOnSwitch(on), "", "");
    });
    hook!(on_set_auto_test, |wk, l, minutes| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_auto_test(minutes);
        }
        act(&wk, &l, Req::SetAutoTest(minutes.unsigned_abs()), "", "");
    });
    hook!(on_record_hotkey, |wk, _l, action| {
        if let Some(w) = wk.upgrade() {
            let b = w.global::<crate::Bridge>();
            b.set_hotkey_hint("".into());
            let again = b.get_recording() == action;
            b.set_recording(if again { "".into() } else { action });
        }
    });
    hook!(on_clear_hotkey, |wk, l, action| set_hotkey(
        &wk, &l, &action, None
    ));
    watch_keys(w, link);
    hook!(on_open_config, |wk, l| open_config(&wk, &l));
    {
        let wk = w.as_weak();
        b.on_pick_config(move |relay| {
            if let Some(w) = wk.upgrade() {
                show_lines(&w.global::<crate::Bridge>(), relay);
            }
        });
    }
    let wk = w.as_weak();
    b.on_close_config(move || {
        // 配置可能有几万行，离开就丢掉
        CONFIG.set(None);
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>()
                .set_config_lines(ModelRc::default());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ServiceState;
    use crate::ui::notice;
    use crate::ui::subs::tests::Tray;
    use crate::ui::tests::{Screen, nobody, on_screen};
    use slint::platform::Key;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Arc, Mutex};

    /// 接上线，停在某个页签。进设置页会去看这台机器的启动项和默认程序，测试里不看
    fn open(s: &Screen, l: &Link, tab: i32) {
        wire(&s.w, l);
        notice::wire(&s.w, l);
        s.w.global::<crate::Bridge>().on_open_settings(|| ());
        s.w.set_settings_tab(tab);
        s.open(7);
    }

    /// 开关局域网要重启内核：做完之前再点不算，没做成开关是原来的样子，连不上托盘也一样
    #[test]
    fn the_lan_switch_waits_for_the_kernel() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            open(s, &tray.link(), 1);
            let toggle = |on: bool, requests, want: (bool, i32, &str)| {
                tray.sent.store(0, SeqCst);
                b.invoke_set_allow_lan(on);
                assert!(b.get_lan_busy(), "点了没反应");
                assert_eq!((b.get_notice_kind(), &*b.get_notice()), (1, "正在应用…"));
                b.invoke_set_allow_lan(on);
                s.until(|| !b.get_lan_busy());
                assert_eq!(tray.sent.load(SeqCst), requests, "请求次数");
                let (switch, kind, notice) = want;
                assert_eq!((b.get_allow_lan(), b.get_notice_kind()), (switch, kind));
                assert!(b.get_notice().contains(notice), "{}", b.get_notice());
            };
            toggle(true, 1, (true, 2, "已允许局域网连接"));
            toggle(false, 1, (false, 2, "已关闭局域网连接"));
            // 这里没有内核，有订阅就应用不成
            tray.have("a", "机场", 1);
            tray.use_sub(Some("a"));
            toggle(true, 1, (false, 4, ""));
            wire(&s.w, &nobody());
            toggle(true, 0, (false, 4, ""));
        });
    }

    /// 正在应用时说明换成那句话，下面的内容不跟着跳
    #[test]
    fn a_busy_lan_row_keeps_its_height() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 1);
            b.on_set_allow_lan(|_| ());
            b.set_lan_address("其他设备填 192.168.1.5:7890".into());
            s.settle();
            let row = s.changed_rows(|| b.set_allow_lan(true)).unwrap();
            // 键盘拨一下：侧栏八个、页签五个、端口框三个（没改过，“应用”按不动），然后是它
            for _ in 0..8 + 5 + 3 + 1 {
                s.press(Key::Tab);
            }
            s.settle();
            let (top, bottom) = s
                .changed_rows(|| {
                    s.enter();
                    b.set_lan_busy(true);
                })
                .expect("没有变样");
            assert!(top + 60 > row.0 && bottom < row.1 + 60, "{top}..{bottom}");
        });
    }

    /// 局域网地址能复制；地址没了按钮跟着没，焦点交给旁边的开关
    #[test]
    fn the_lan_address_can_be_copied() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 1);
            let toggled = Rc::new(RefCell::new(Vec::new()));
            let log = toggled.clone();
            b.on_set_allow_lan(move |on| log.borrow_mut().push(on));
            b.set_lan_copy("192.168.1.5:7890".into());
            s.settle();
            for _ in 0..8 + 5 + 3 + 1 {
                s.press(Key::Tab);
            }
            s.enter();
            assert_eq!(*s.clipboard.borrow(), "192.168.1.5:7890");
            let said = (b.get_notice_kind(), String::from(b.get_notice()));
            assert_eq!(said, (2, "已复制 192.168.1.5:7890".into()));
            assert!(toggled.borrow().is_empty());
            b.set_lan_copy("".into());
            s.settle();
            s.enter();
            assert_eq!(toggled.take(), [true], "焦点丢了");
        });
    }

    /// 移除 WebDAV 要再点一次确认：焦点先落在“取消”上，取消了回到“移除”；换页签、换页就当没问过
    #[test]
    fn removing_webdav_takes_two_clicks() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_webdav_set(true);
            open(s, &nobody(), 3);
            let removed = Rc::new(std::cell::Cell::new(0));
            let count = removed.clone();
            b.on_remove_webdav(move || count.set(count.get() + 1));
            let saved = Rc::new(std::cell::Cell::new(0));
            let count = saved.clone();
            b.on_set_webdav(move |_, _| count.set(count.get() + 1));
            // 从最后往回：立即上传、列出、同时上传、移除
            for _ in 0..4 {
                s.press(Key::Backtab);
            }
            s.settle();
            // 按钮在一行的正中间：换成“取消”之后还在原来的高度，就是行高没变、上下都没动
            let (_, place) = s.focused_box();
            s.changed_rows(|| s.enter()).expect("没问");
            assert_eq!(s.focused_box().1, place, "行高变了");
            let asking = s.shot();
            s.enter();
            assert_eq!(removed.get(), 0, "焦点不在“取消”上");
            s.enter();
            assert!(s.shot() == asking, "取消之后焦点不在“移除”上");
            s.w.set_settings_tab(0);
            s.settle();
            s.w.set_settings_tab(3);
            s.settle();
            let idle = s.shot();
            for what in ["换页签", "换页"] {
                for _ in 0..4 {
                    s.press(Key::Backtab);
                }
                s.enter();
                assert!(s.shot() != idle, "{what}");
                match what {
                    "换页" => s.open(0),
                    _ => s.w.set_settings_tab(0),
                }
                s.settle();
                s.w.set_settings_tab(3);
                s.open(7);
                assert!(s.shot() == idle, "{what}回来还在问");
            }
            for _ in 0..4 {
                s.press(Key::Backtab);
            }
            s.enter();
            s.back_and_enter(1);
            assert_eq!((removed.get(), saved.get()), (1, 0));
            // “移除”没有了，焦点在“保存”上
            s.enter();
            assert_eq!((removed.get(), saved.get()), (1, 1));
        });
    }

    /// 移除了 WebDAV，框里改到一半的也清掉；没移除成就都留着
    #[test]
    fn removing_webdav_empties_the_boxes() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_webdav_set(true);
            b.set_webdav_url("https://dav.example.com".into());
            b.set_webdav_user("me".into());
            open(s, &nobody(), 3);
            let boxes = Rc::new(RefCell::new(Vec::<String>::new()));
            let (log, wk) = (boxes.clone(), s.w.as_weak());
            b.on_set_webdav(move |url, user| {
                let pass = wk.unwrap().global::<crate::Bridge>().get_webdav_pass();
                *log.borrow_mut() = [url, user, pass].map(Into::into).into();
            });
            // 从最后往回：立即上传、列出、同时上传、移除、保存、密码、用户名、地址
            (0..5).for_each(|_| s.press(Key::Backtab));
            for _ in 0..3 {
                s.press(Key::Backtab);
                s.press('x');
            }
            let submit = || {
                s.enter();
                boxes.take()
            };
            let typed = submit();
            assert!(typed.iter().all(|t| t.contains('x')), "{typed:?}");
            // 定时刷新不冲掉；没移除成，`webdav-set` 不会变
            b.set_webdav_url("https://dav.example.com".into());
            s.settle();
            assert_eq!(submit(), typed);
            b.set_webdav_set(false);
            s.settle();
            assert_eq!(submit(), ["", "", ""]);
        });
    }

    /// 换语言：之前的提示、留着的错误都是旧语言的，清掉。查到的新版本还在，说成“已是最新”就错了
    #[test]
    fn switching_the_language_drops_old_errors() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            open(s, &tray.link(), 0);
            let check = |name: &str, newer: Option<&str>| UpdateCheck {
                name: name.into(),
                newer: newer.map(Into::into),
                error: Some("旧的".into()),
            };
            KERNELS.with_borrow_mut(|k| {
                k.info = ["mihomo", "sing-box"]
                    .map(|name| KernelInfo {
                        name: name.into(),
                        version: "1.0".into(),
                        path: String::new(),
                    })
                    .into();
                k.checks = vec![check("mihomo", None), check("sing-box", Some("2.0"))];
                k.app = Some(Err("旧的".into()));
            });
            b.set_geo_error("旧的".into());
            b.set_store_error("旧的".into());
            b.set_port_error("旧的".into());
            b.set_url_error("旧的".into());
            b.set_bypass_error("旧的".into());
            link_error("clash", Some("旧的".into()));
            b.set_webdav_bad("旧的".into());
            b.set_add_error("旧的".into());
            b.set_add_exists("a".into());
            b.set_import_error("旧的".into());
            b.set_edit_error("旧的".into());
            b.set_interval_error("旧的".into());
            b.set_rule_error("旧的".into());
            render_kernels(&b);
            notice::show(&s.w, Shown::error("旧的"));
            b.on_open_settings(|| panic!("会清掉正在填的密码、正在录的热键"));

            // 测试不能真的换成英文：别的测试在并行断言中文
            b.invoke_set_lang("zh".into());
            assert_eq!(b.get_notice_kind(), 0);
            let rows = KERNELS.with_borrow(|k| k.rows.clone());
            let rows = rows
                .iter()
                .map(|r| [r.action, r.status, r.error].map(String::from));
            assert_eq!(
                rows.collect::<Vec<_>>(),
                [["", "", ""], ["更新到 2.0", "", ""]]
            );
            let left = [b.get_app_error(), b.get_app_status(), b.get_geo_error()];
            assert_eq!(left.map(String::from), ["", "", ""]);
            assert_eq!(b.get_store_error(), "");
            assert!(b.get_links().iter().all(|row| row.error.is_empty()));
            let left = [b.get_port_error(), b.get_url_error(), b.get_bypass_error()];
            assert_eq!(left.map(String::from), ["", "", ""]);
            assert_eq!(b.get_webdav_bad(), "");
            // 订阅页的
            let left = [b.get_add_error(), b.get_add_exists(), b.get_import_error()];
            assert_eq!(left.map(String::from), ["", "", ""], "“更新它”跟着红字走");
            let left = [b.get_edit_error(), b.get_interval_error()];
            assert_eq!(left.map(String::from), ["", ""]);
            assert_eq!(b.get_rule_error(), "", "连接页加规则的表单");
            // 那几行里有托盘拼的文字：等它也换了语言再重取
            let version = || KERNELS.with_borrow(|k| k.info[0].version.clone());
            assert_eq!(version(), "1.0");
            s.until(|| version() != "1.0");
            assert_eq!(tray.sent.load(SeqCst), 1);
            assert_eq!(b.get_notice_kind(), 0, "{}", b.get_notice());
        });
    }

    /// 假的托盘：更新请求一直等着，`finish` 给了结果才应答
    struct Slow {
        dir: tempfile::TempDir,
        now: Arc<Mutex<Option<Download>>>,
        /// 问过几次进度
        asked: Arc<AtomicUsize>,
        cancels: Arc<AtomicUsize>,
        /// 正在更新应用，包括下载前后
        upgrading: Arc<AtomicBool>,
        finish: Sender<Resp>,
    }

    impl Slow {
        /// `late`：点取消时已经下载完了
        fn new(late: bool) -> Slow {
            let dir = tempfile::tempdir().unwrap();
            let (finish, results) = channel();
            let now: Arc<Mutex<Option<Download>>> = Arc::default();
            let (asked, cancels): (Arc<AtomicUsize>, Arc<AtomicUsize>) = Default::default();
            let upgrading: Arc<AtomicBool> = Arc::default();
            let (n, a, c) = (now.clone(), asked.clone(), cancels.clone());
            let u = upgrading.clone();
            let results = Mutex::new(results);
            let tray = Tray::new();
            crate::ipc::fake(dir.path(), move |req| match req {
                Req::UpdateKernel(_) | Req::Upgrade | Req::UpdateGeo => {
                    // 真的托盘也是一次只更新一样
                    let Ok(results) = results.try_lock() else {
                        return Resp::Err("正在更新".into());
                    };
                    u.store(matches!(req, Req::Upgrade), SeqCst);
                    // 测试完了就没人给结果了
                    let result = results.recv().unwrap_or(Resp::Ok);
                    u.store(false, SeqCst);
                    result
                }
                Req::Progress => {
                    a.fetch_add(1, SeqCst);
                    Resp::Progress(n.lock().unwrap().clone())
                }
                Req::CancelDownload => {
                    c.fetch_add(1, SeqCst);
                    match late {
                        true => Resp::Err("已经下载完".into()),
                        false => Resp::Ok,
                    }
                }
                Req::Status => Resp::Status(Status {
                    download: n.lock().unwrap().clone(),
                    upgrading: u.load(SeqCst),
                    ..tray.status()
                }),
                Req::Subs => Resp::Subs(Vec::new()),
                Req::Backups => Resp::Backups(Vec::new()),
                _ => Resp::Err("假的".into()),
            });
            Slow {
                dir,
                now,
                asked,
                cancels,
                upgrading,
                finish,
            }
        }

        fn link(&self) -> Link {
            Link {
                dir: self.dir.path().into(),
                token: String::new(),
            }
        }

        fn at(&self, what: &str, done: u64) {
            *self.now.lock().unwrap() = Some(Download {
                what: what.into(),
                done: done << 20,
                total: 20 << 20,
            });
        }

        /// 过半秒，等到问过一次。上一次的应答可能还没处理，那之后才会定下一次，所以要反复拨
        fn poll(&self, s: &Screen) {
            let before = self.asked.load(SeqCst);
            s.until(|| {
                let asked = self.asked.load(SeqCst) > before;
                if !asked {
                    s.pass(POLL);
                }
                asked
            });
        }

        /// 过半分钟，一次也没问
        fn quiet(&self, s: &Screen) -> bool {
            let before = self.asked.load(SeqCst);
            for _ in 0..60 {
                s.pass(POLL);
            }
            std::thread::sleep(Duration::from_millis(100));
            self.asked.load(SeqCst) == before
        }
    }

    /// 三样都能下，各自的名字和怎么开始
    const DOWNLOADS: [&str; 3] = ["mihomo", "CantaBox", "geo"];

    fn start(b: &crate::Bridge<'_>, what: &str) {
        match what {
            "geo" => b.invoke_update_geo(),
            "CantaBox" => b.invoke_upgrade(),
            _ => b.invoke_update_kernel(what.into()),
        }
    }

    fn one_kernel() {
        KERNELS.with_borrow_mut(|k| {
            k.info = vec![KernelInfo {
                name: "mihomo".into(),
                version: "1.0".into(),
                path: "/p/mihomo".into(),
            }];
            k.checks = vec![UpdateCheck {
                name: "mihomo".into(),
                newer: Some("2.0".into()),
                error: None,
            }];
        });
    }

    /// 下载时那一行说下到哪了，下完就不再问；取消只发一次，停下来之后说一声，不出红字
    #[test]
    fn a_download_is_followed_and_can_be_cancelled() {
        for what in DOWNLOADS {
            on_screen(move |s| {
                let tray = Slow::new(false);
                let b = s.w.global::<crate::Bridge>();
                open(s, &tray.link(), 4);
                one_kernel();
                render_kernels(&b);
                assert!(tray.quiet(s), "{what}：没在下载也问");
                let row = || (b.get_download_what(), b.get_download_text());
                let said = |text: &str| {
                    s.until(|| b.get_download_text() == text);
                    assert_eq!(row(), (what.into(), text.into()), "{what}");
                };

                start(&b, what);
                // 还在查有没有新版本，没开始下
                tray.poll(s);
                assert_eq!(row().0, "", "{what}");
                tray.at(what, 5);
                tray.poll(s);
                said("下载中 25%（5.0 / 20.0 MB）");
                tray.at(what, 10);
                tray.poll(s);
                said("下载中 50%（10.0 / 20.0 MB）");
                // 开始替换了
                tray.now.lock().unwrap().take();
                tray.poll(s);
                said_nothing(s, &b, what);
                let installing = if what == APP { "正在安装…" } else { "" };
                assert_eq!(b.get_app_status(), installing);
                assert!(tray.quiet(s), "{what}：下完了还在问");
                tray.finish.send(Resp::Err("换不了".into())).unwrap();
                s.until(|| b.get_notice_kind() == 4);

                start(&b, what);
                tray.at(what, 5);
                tray.poll(s);
                said("下载中 25%（5.0 / 20.0 MB）");
                b.invoke_cancel_download();
                b.invoke_cancel_download();
                said("正在取消…");
                tray.now.lock().unwrap().take();
                tray.finish.send(Resp::Cancelled).unwrap();
                s.until(|| b.get_notice_kind() != 1);
                let notice = (b.get_notice_kind(), &*b.get_notice());
                assert_eq!(notice, (3, "已取消下载"), "{what}");
                assert_eq!(tray.cancels.load(SeqCst), 1, "{what}");
                said_nothing(s, &b, what);
                let errors = [b.get_app_error(), b.get_geo_error()];
                assert_eq!(errors.map(String::from), ["", ""], "{what}");
                let kernel = b.get_kernels().row_data(0).unwrap();
                assert_eq!(
                    (&*kernel.action, &*kernel.error),
                    ("更新到 2.0", ""),
                    "{what}"
                );
                // 马上能再来
                start(&b, what);
                assert_eq!(b.get_notice_kind(), 1, "{what}");
                tray.at(what, 5);
                tray.poll(s);
                said("下载中 25%（5.0 / 20.0 MB）");
                tray.finish.send(Resp::Cancelled).unwrap();
            });
        }
    }

    fn said_nothing(s: &Screen, b: &crate::Bridge<'_>, what: &str) {
        s.until(|| b.get_download_what().is_empty());
        assert_eq!(b.get_download_text(), "", "{what}");
    }

    /// 关窗再开：从状态里知道还在下，接着显示，也能取消
    #[test]
    fn a_reopened_window_picks_up_the_download() {
        for what in DOWNLOADS {
            on_screen(move |s| {
                let tray = Slow::new(false);
                let b = s.w.global::<crate::Bridge>();
                let l = tray.link();
                open(s, &l, 4);
                one_kernel();
                let refresh = || {
                    reload(&s.w.as_weak(), &l, |w| {
                        w.global::<crate::Bridge>().set_add_name("好了".into());
                    });
                    s.until(|| b.get_add_name() == "好了");
                    b.set_add_name("".into());
                };
                // 取消过一次，下一次还是一样
                for times in 1..=2 {
                    tray.at(what, 5);
                    tray.upgrading.store(what == APP, SeqCst);
                    refresh();
                    s.pass(Duration::ZERO);
                    s.until(|| b.get_download_what() == what);
                    assert_eq!(b.get_download_text(), "下载中 25%（5.0 / 20.0 MB）");
                    if what == "mihomo" {
                        let kernel = b.get_kernels().row_data(0).unwrap();
                        assert_eq!(kernel.action, "更新中…");
                    }
                    start(&b, what);
                    assert_eq!(b.get_notice_kind(), 0, "{what}：正在下，又更新一次");
                    // 定时刷新不多起一份
                    refresh();
                    let before = tray.asked.load(SeqCst);
                    tray.poll(s);
                    assert_eq!(tray.asked.load(SeqCst), before + 1);

                    b.invoke_cancel_download();
                    assert_eq!(b.get_download_text(), "正在取消…");
                    s.until(|| b.get_notice_kind() != 0);
                    assert_eq!((b.get_notice_kind(), &*b.get_notice()), (3, "已取消下载"));
                    assert_eq!(tray.cancels.load(SeqCst), times);
                    tray.now.lock().unwrap().take();
                    tray.upgrading.store(false, SeqCst);
                    tray.poll(s);
                    said_nothing(s, &b, what);
                    // 不等下一次定时刷新
                    s.until(|| b.get_app_status().is_empty());
                    assert!(tray.quiet(s));
                }
            });
        }
    }

    /// 几行的说明换成一句进度，那一行还是那么高：下面的按钮不能跳走
    #[test]
    fn a_starting_download_moves_nothing() {
        // 从最后往回数第几个是它的“更新”
        for (what, back) in [("geo", 2), ("mihomo", 3)] {
            on_screen(move |s| {
                let tray = Slow::new(false);
                let b = s.w.global::<crate::Bridge>();
                open(s, &tray.link(), 4);
                one_kernel();
                KERNELS.with_borrow_mut(|k| k.info[0].path = "/a/long/folder".repeat(9));
                render_kernels(&b);
                b.set_geo_note(model::geo_note(Some(0), 1, ServiceState::Ready).into());
                s.settle();
                (1..back).for_each(|_| s.press(Key::Backtab));
                s.settle();
                let below = s.focused_box();
                s.back_and_enter(1);
                tray.at(what, 5);
                tray.poll(s);
                s.until(|| b.get_download_what() == what);
                s.press(Key::Tab);
                s.settle();
                assert_eq!(s.focused_box(), below, "{what}");
            });
        }
    }

    /// 正在下一样时点了另一样，托盘马上拒绝：下着的那行照旧
    #[test]
    fn a_refused_update_leaves_the_download_alone() {
        on_screen(|s| {
            let tray = Slow::new(false);
            let b = s.w.global::<crate::Bridge>();
            open(s, &tray.link(), 4);
            start(&b, "geo");
            tray.at("geo", 5);
            tray.poll(s);
            s.until(|| b.get_download_what() == "geo");
            one_kernel();
            start(&b, "mihomo");
            s.until(|| b.get_notice_kind() == 4);
            assert_eq!(b.get_download_what(), "geo");
            tray.at("geo", 10);
            tray.poll(s);
            s.until(|| b.get_download_text() == "下载中 50%（10.0 / 20.0 MB）");
        });
    }

    /// 点取消时已经下载完了：说清楚，不说“已取消”
    #[test]
    fn a_late_cancel_is_told() {
        on_screen(|s| {
            let tray = Slow::new(true);
            let b = s.w.global::<crate::Bridge>();
            open(s, &tray.link(), 4);
            start(&b, "geo");
            tray.at("geo", 20);
            tray.poll(s);
            s.until(|| b.get_download_what() == "geo");
            b.invoke_cancel_download();
            s.until(|| b.get_notice_kind() == 4);
            assert_eq!(b.get_notice(), "已经下载完");
            assert_eq!(b.get_download_text(), "下载中 100%（20.0 / 20.0 MB）");
            tray.finish.send(Resp::Changed(true)).unwrap();
            s.until(|| b.get_notice_kind() == 2);
            assert_eq!(b.get_notice(), "地理数据已更新");
        });
    }

    /// “取消”会消失：焦点在它上面的话要有地方去
    #[test]
    fn a_vanishing_cancel_hands_over_the_focus() {
        for (what, back) in [("CantaBox", 1), ("geo", 3), ("mihomo", 4)] {
            on_screen(move |s| {
                let b = s.w.global::<crate::Bridge>();
                open(s, &nobody(), 4);
                KERNELS.with_borrow_mut(|k| {
                    k.download = Some(Download {
                        what: what.into(),
                        done: 0,
                        total: 0,
                    });
                });
                one_kernel();
                render_kernels(&b);
                let log = Rc::new(RefCell::new(Vec::new()));
                let (l1, l2) = (log.clone(), log.clone());
                b.on_cancel_download(move || l1.borrow_mut().push("取消"));
                b.on_check_updates(move || l2.borrow_mut().push("检查更新"));
                s.settle();
                // 从最后往回：[应用的取消]、打开数据目录、更新地理数据、[它的取消]、更新内核、[它的取消]
                s.back_and_enter(back);
                assert_eq!(log.take(), ["取消"], "{what}");
                KERNELS.with_borrow_mut(|k| k.download = None);
                render_kernels(&b);
                s.settle();
                s.enter();
                assert_eq!(log.take(), ["检查更新"], "{what}：焦点丢了");
            });
        }
    }

    /// 数据目录打不开要说出来
    #[test]
    fn a_missing_data_folder_is_told() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 4);
            // 没有新版本时它是最后一个
            s.back_and_enter(1);
            assert_eq!(b.get_notice_kind(), 4);
            assert!(b.get_notice().contains("目录不存在"), "{}", b.get_notice());
        });
    }

    /// 每种链接都有一行管着，错误写在点的那一行；已经归我们的按不动。
    /// `cantabox://` 装好就是我们的，也没有别人抢：没归我们才提
    #[test]
    fn each_kind_of_link_has_its_own_row() {
        let covered = LINK_ROWS.iter().flat_map(|(_, all)| *all);
        assert!(covered.eq(crate::deeplink::SCHEMES.iter().map(|s| &s.0)));
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 0);
            let asked = Rc::new(RefCell::new(Vec::<String>::new()));
            let log = asked.clone();
            // 真的去登记会改这台电脑的默认程序
            b.on_claim_links(move |row| log.borrow_mut().push(row.into()));
            let rows = || {
                let row = |r: crate::LinkRow| (r.scheme.into(), r.error.into());
                b.get_links()
                    .iter()
                    .map(row)
                    .collect::<Vec<(String, String)>>()
            };
            let row = |scheme: &str, error: &str| (scheme.to_string(), error.to_string());
            show_links([true, false, true]);
            assert_eq!(rows(), [row("clash", ""), row("sing-box", "")]);
            // 重新进这一页，没有热键的时候最后一个能按的
            let last = || {
                s.open(0);
                s.open(7);
                s.back_and_enter(1);
                asked.take()
            };
            assert_eq!(last(), ["sing-box"]);
            show_links([false, true, true]);
            assert_eq!(last(), ["clash"]);

            show_links([true, true, false]);
            assert_eq!(last(), ["cantabox"]);
            link_error("cantabox", Some("没成".into()));
            assert_eq!(rows()[1..], [row("sing-box", ""), row("cantabox", "没成")]);
            // 登记成了：这一行留着说已经好了，不在眼前消失
            link_error("cantabox", None);
            show_links([true; 3]);
            assert_eq!(rows()[2..], [row("cantabox", "")]);
            assert!(last().is_empty());
        });
    }

    /// 没改过就没有什么可应用的；应用之后框里换成记下的写法
    #[test]
    fn apply_wakes_up_on_a_change() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 1);
            b.set_mixed_port(9527);
            let asked = Rc::new(RefCell::new(Vec::<String>::new()));
            let log = asked.clone();
            b.on_set_port(move |_, text| log.borrow_mut().push(text.into()));
            s.settle();
            // 第一行：混合端口
            let apply = || {
                s.settle();
                s.click(696., 96.);
                asked.take()
            };
            // 各平台的字宽窄不一，点下去光标落在哪个字旁边说不准，再往右走到头。
            // 不用 End：macOS 上输入框不认它
            let edit = |key: SharedString| {
                s.click(613., 96.);
                (0..5).for_each(|_| s.press(Key::RightArrow));
                s.press(key);
            };
            assert!(apply().is_empty(), "没改过");
            edit("0".into());
            assert_eq!(apply(), ["95270"]);
            edit(Key::Backspace.into());
            assert!(apply().is_empty(), "又改回来了");
            edit(" ".into());
            assert_eq!(apply(), ["9527 "]);
            b.set_mixed_port(9528);
            assert!(apply().is_empty(), "已经应用了");
            edit("0".into());
            assert_eq!(apply(), ["95280"]);
        });
    }
}
