//! 设置页里和更新有关的几行：两个内核、应用自己、地理数据，还有下载的进度与取消。判断在 `model.rs` 里。
use super::notice::{self, Shown};
use super::{Link, ask, model, reload, sync};
use crate::engine::{APP, Download, GEO, KernelInfo, Status, UpdateCheck, now};
use crate::ipc::{Req, Resp};
use crate::update::AppCheck;
use model::headline;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

thread_local! {
    pub(super) static KERNELS: RefCell<Kernels> = RefCell::default();
}

/// 内核行和检查更新的结果。更新要几分钟，设置页离开再进来会重建，所以放在这里
#[derive(Default)]
pub(super) struct Kernels {
    pub(super) info: Vec<KernelInfo>,
    pub(super) checks: Vec<UpdateCheck>,
    /// CantaBox 自己的
    pub(super) app: Option<Result<AppCheck, String>>,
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
    pub(super) rows: Rc<VecModel<crate::KernelRow>>,
    /// 弹窗里的发布说明。也原地更新：下载时每半秒重画一次，整个换掉滚动位置就丢了
    notes: Rc<VecModel<crate::NoteLine>>,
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

pub(super) fn render_kernels(b: &crate::Bridge<'_>) {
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
    let notes = KERNELS.with_borrow(|k| {
        let notes = match &k.app {
            Some(Ok(AppCheck::Newer { notes, .. })) => model::note_lines(notes),
            _ => Vec::new(),
        };
        sync(&k.notes, notes);
        k.notes.clone()
    });
    b.set_app_notes(ModelRc::from(notes));
    let note = model::upgrade_note(std::env::consts::OS, &row.newer);
    b.set_upgrade_note(note.into());
    b.set_app_status(row.status.into());
    b.set_app_newer(row.newer.into());
    b.set_app_error(row.error.into());
}

pub(super) fn load_kernels(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    ask(w, l, Req::About, |w, resp| {
        let Ok(Resp::About(info)) = resp else {
            return;
        };
        KERNELS.with_borrow_mut(|k| k.info = info);
        render_kernels(&w.global::<crate::Bridge>());
    });
}

/// 开窗时在后台查应用自己（托盘那边有缓存）。查不成不出声，手动查时看得到原因
pub(super) fn check_app(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    ask(w, l, Req::CheckApp, |w, resp| {
        let Ok(Resp::App(Ok(app))) = resp else {
            return;
        };
        KERNELS.with_borrow_mut(|k| k.app = Some(Ok(app)));
        render_kernels(&w.global::<crate::Bridge>());
    });
}

pub(super) fn check_updates(w: &slint::Weak<crate::MainWindow>, l: &Link) {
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
                if matches!(app, Ok(AppCheck::Newer { .. })) {
                    b.set_update_open(true);
                }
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
                let (version, notes) = (version.clone(), String::new());
                k.app = Some(Ok(AppCheck::Newer { version, notes }));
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

pub(super) fn cancel_download(w: &slint::Weak<crate::MainWindow>, l: &Link) {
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
pub(super) fn upgrade(w: &slint::Weak<crate::MainWindow>, l: &Link) {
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

pub(super) fn update_geo(w: &slint::Weak<crate::MainWindow>, l: &Link) {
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
pub(super) fn open_download(w: &slint::Weak<crate::MainWindow>) {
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

pub(super) fn update_kernel(w: &slint::Weak<crate::MainWindow>, l: &Link, name: String) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ServiceState;
    use crate::ui::settings::tests::open;
    use crate::ui::subs::tests::Tray;
    use crate::ui::tests::{Screen, nobody, on_screen};
    use slint::Model;
    use slint::platform::Key;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Arc, Mutex};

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

    /// 版本号再长，侧栏最下面的提醒也不画到右边的页面上
    #[test]
    fn a_long_version_stays_inside_the_sidebar() {
        on_screen(|s| {
            slint::select_bundled_translation("en").unwrap();
            let b = s.w.global::<crate::Bridge>();
            // 侧栏宽 176，最下面那一行在 484..508；右边是分隔线和页面的留白
            let outside = |version: &str| {
                b.set_app_newer(version.into());
                s.settle();
                let shot = s.shot();
                let row = |y: usize| shot[(y * 760 + 176) * 4..(y * 760 + 196) * 4].to_vec();
                (484..508).flat_map(row).collect::<Vec<u8>>()
            };
            let long = outside("100.200.300-beta.1");
            assert!(outside("1.0.0") == long, "画出了侧栏");
        });
    }

    /// 几行的说明换成一句进度，那一行还是那么高：下面的按钮不能跳走
    #[test]
    fn a_starting_download_moves_nothing() {
        // 从最后往回数第几个是它的“更新”。最后一个是“查看更新”，让地理数据下面也有个按钮可查
        for (what, back) in [("geo", 2), ("mihomo", 3)] {
            on_screen(move |s| {
                let tray = Slow::new(false);
                let b = s.w.global::<crate::Bridge>();
                open(s, &tray.link(), 4);
                one_kernel();
                KERNELS.with_borrow_mut(|k| {
                    k.info[0].path = "/a/long/folder".repeat(9);
                    let (version, notes) = ("9.9.9".into(), String::new());
                    k.app = Some(Ok(AppCheck::Newer { version, notes }));
                });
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
        for (what, back) in [("CantaBox", 1), ("geo", 2), ("mihomo", 3)] {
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
                // 从最后往回：[应用的取消]、更新地理数据、[它的取消]、更新内核、[它的取消]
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
}
