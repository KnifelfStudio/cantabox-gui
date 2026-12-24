//! 设置页与最终配置页的接线（4c 设计 §3）。判断在 `model.rs` 里。
use super::{Link, act, ask, model, reload, sync};
use crate::engine::{ConfigView, KernelInfo, Status, UpdateCheck, now};
use crate::hotkey::{self, Recorded};
use crate::ipc::{Req, Resp};
use crate::store::{PortKind, Store};
use crate::update::AppCheck;
use model::headline;
use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{ModifiersState, PhysicalKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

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
    /// 原地更新：整个换掉会让键盘焦点丢失
    rows: Rc<VecModel<crate::KernelRow>>,
}

thread_local! {
    /// 取回来的配置，切换“主内核 / 中转”时不用再问托盘
    static CONFIG: RefCell<Option<ConfigView>> = const { RefCell::new(None) };
    static KERNELS: RefCell<Kernels> = RefCell::default();
}

fn render_kernels(b: &crate::Bridge<'_>) {
    let rows = KERNELS.with_borrow(|k| {
        let rows = k.info.iter().map(|i| {
            let check = k.checks.iter().find(|c| c.name == i.name);
            model::kernel_row(i, check, k.busy.as_deref() == Some(&i.name))
        });
        sync(&k.rows, rows.collect());
        k.rows.clone()
    });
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
    ask(w, l, Req::CheckUpdates, |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_update_checking(false);
        match resp {
            Ok(Resp::Updates(checks, app)) => {
                KERNELS.with_borrow_mut(|k| {
                    k.checks = checks;
                    k.app = Some(app);
                });
                render_kernels(&b);
            }
            Ok(_) => {}
            Err(e) => b.set_message(headline(&e).into()),
        }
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
            } else if k.app.is_none() && name == "CantaBox" {
                k.app = Some(Ok(AppCheck::Newer(version.clone())));
            }
        }
    });
    render_kernels(b);
}

/// 成了的话托盘会退出，窗口跟着被关掉，等不到应答
fn upgrade(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let started = KERNELS.with_borrow_mut(|k| !std::mem::replace(&mut k.upgrading, true));
    if !started {
        return;
    }
    render_kernels(&ui.global::<crate::Bridge>());
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::Upgrade, move |w, resp| {
        let Err(e) = resp else { return };
        KERNELS.with_borrow_mut(|k| {
            k.upgrading = false;
            k.upgrade_error = Some(e.clone());
        });
        render_kernels(&w.global::<crate::Bridge>());
        reload(&wk, &link, Some(headline(&e)));
    });
}

fn update_geo(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_geo_busy() {
        return;
    }
    b.set_geo_busy(true);
    b.set_geo_error("".into());
    let (wk, link) = (w.clone(), l.clone());
    // 装了 TUN 服务的话可能一直停在系统授权框上
    ask(w, l, Req::UpdateGeo, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_geo_busy(false);
        let message = match resp {
            Ok(Resp::Changed(false)) => tr!("地理数据已是最新", "Geo data is up to date").into(),
            Ok(_) => tr!("地理数据已更新", "Geo data updated").into(),
            Err(e) => {
                b.set_geo_error(headline(&e).into());
                headline(&e)
            }
        };
        reload(&wk, &link, Some(message));
    });
}

/// 浏览器从窗口进程拉起，理由同 `edit`
fn open_download(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let version = b.get_app_newer();
    if let Err(e) = crate::platform::open_url(&crate::update::app_page(&version)) {
        b.set_message(trf!("打开下载页失败：{e}", "Cannot open the download page: {e}").into());
    }
}

fn update_kernel(w: &slint::Weak<crate::MainWindow>, l: &Link, name: String) {
    let Some(ui) = w.upgrade() else { return };
    let started = KERNELS.with_borrow_mut(|k| {
        if k.busy.is_some() {
            return false;
        }
        k.busy = Some(name.clone());
        if let Some(c) = k.checks.iter_mut().find(|c| c.name == name) {
            c.error = None;
        }
        true
    });
    if !started {
        return;
    }
    render_kernels(&ui.global::<crate::Bridge>());
    let (wk, link) = (w.clone(), l.clone());
    // 装了 TUN 服务的话可能一直停在系统授权框上
    ask(w, l, Req::UpdateKernel(name.clone()), move |w, resp| {
        let message = KERNELS.with_borrow_mut(|k| {
            k.busy = None;
            let check = k.checks.iter_mut().find(|c| c.name == name);
            match resp {
                Ok(_) => {
                    if let Some(c) = check {
                        c.newer = None;
                    }
                    trf!("{name} 已更新", "{name} updated")
                }
                Err(e) => {
                    if let Some(c) = check {
                        c.error = Some(e.clone());
                    }
                    headline(&e)
                }
            }
        });
        render_kernels(&w.global::<crate::Bridge>());
        load_kernels(&wk, &link);
        reload(&wk, &link, Some(message));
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
    b.set_links_error("".into());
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
        let wk = w.clone();
        ask(&w, &l, Req::Backup(path), move |_, resp| {
            let message = match resp {
                Ok(_) => trf!("已导出到 {shown}", "Exported to {shown}"),
                Err(e) => headline(&e),
            };
            if let Some(w) = wk.upgrade() {
                w.global::<crate::Bridge>().set_message(message.into());
            }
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
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::Restore(path.as_str().into()), move |w, resp| {
        w.global::<crate::Bridge>().set_restore_busy(false);
        let message = match resp {
            Ok(_) => tr!("已恢复备份", "Backup restored").into(),
            Err(e) => headline(&e),
        };
        // 端口、测速地址这些输入框是进页面时填的，跟着新设置重取
        open_settings(&wk, &link);
        reload(&wk, &link, Some(message));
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
    b.set_message("".into()); // 上一个端口的“已改为”
    b.set_port_busy(true);
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::SetPort(kind, port), move |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_port_busy(false);
        let message = match resp {
            Ok(_) if port == 0 => Some(tr!("端口已关闭", "Port closed").into()),
            Ok(_) => Some(trf!("端口已改为 {port}", "Port changed to {port}")),
            Err(e) => {
                b.set_port_error(headline(&e).into());
                None
            }
        };
        reload(&wk, &link, message);
    });
}

fn set_bypass(w: &slint::Weak<crate::MainWindow>, l: &Link, text: &str) {
    let Some(ui) = w.upgrade() else { return };
    ui.global::<crate::Bridge>().set_bypass_error("".into());
    let (wk, link) = (w.clone(), l.clone());
    let list = model::split_bypass(text);
    ask(w, l, Req::SetProxyBypass(list), move |w, resp| {
        let message = match resp {
            Ok(_) => Some(tr!("已保存绕过名单", "Bypass list saved").into()),
            Err(e) => {
                w.global::<crate::Bridge>()
                    .set_bypass_error(headline(&e).into());
                None
            }
        };
        reload(&wk, &link, message);
    });
}

fn set_url(w: &slint::Weak<crate::MainWindow>, l: &Link, url: String) {
    let Some(ui) = w.upgrade() else { return };
    ui.global::<crate::Bridge>().set_url_error("".into());
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::SetTestUrl(url), move |w, resp| {
        let message = match resp {
            Ok(_) => Some(tr!("已保存测速地址", "Test URL saved").into()),
            Err(e) => {
                w.global::<crate::Bridge>()
                    .set_url_error(headline(&e).into());
                None
            }
        };
        reload(&wk, &link, message);
    });
}

/// 用系统的编辑器打开脚本或覆写，`ensure` 在没有时写一份模板。
/// 编辑器从窗口进程拉起：有界面的进程拉起的才会到前台
fn edit(
    w: &slint::Weak<crate::MainWindow>,
    l: &Link,
    ensure: impl FnOnce(&Store) -> std::io::Result<std::path::PathBuf>,
) {
    let opened = Store::new(l.dir.clone())
        .and_then(|s| ensure(&s))
        .map_err(|e| e.to_string())
        .and_then(|path| crate::platform::edit_file(&path));
    if let (Err(e), Some(w)) = (opened, w.upgrade()) {
        w.global::<crate::Bridge>()
            .set_message(trf!("打开编辑器失败：{e}", "Cannot open the editor: {e}").into());
    }
}

/// `clash://` 链接归不归我们。Linux 上要起外部命令，放后台线程
fn load_links(w: &slint::Weak<crate::MainWindow>) {
    let w = w.clone();
    std::thread::spawn(move || {
        let ours = crate::platform::links_ours();
        let _ = w.upgrade_in_event_loop(move |w| w.global::<crate::Bridge>().set_links_ours(ours));
    });
}

fn claim_links(w: &slint::Weak<crate::MainWindow>) {
    let w = w.clone();
    std::thread::spawn(move || {
        let error = crate::platform::claim_links().err().unwrap_or_default();
        let shown = w.clone();
        let _ = shown.upgrade_in_event_loop(move |w| {
            w.global::<crate::Bridge>().set_links_error(error.into());
        });
        load_links(&w);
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
    let w = w.clone();
    std::thread::spawn(move || {
        // 可能一直停在系统授权框上
        let result = crate::platform::store_apps(allow);
        let _ = w.upgrade_in_event_loop(move |w| {
            let b = w.global::<crate::Bridge>();
            b.set_store_busy(0);
            match result {
                Ok(()) if allow => b.set_message(tr!("已放行", "Allowed").into()),
                Ok(()) => b.set_message(tr!("已撤销", "Reverted").into()),
                Err(e) => b.set_store_error(e.into()),
            }
        });
    });
}

fn uninstall(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    ui.global::<crate::Bridge>().set_uninstall_busy(true);
    let (wk, link) = (w.clone(), l.clone());
    // 可能一直停在系统授权框上
    ask(w, l, Req::UninstallService, move |w, resp| {
        w.global::<crate::Bridge>().set_uninstall_busy(false);
        let message = match resp {
            Ok(_) => tr!("已卸载 TUN 服务", "TUN service uninstalled").into(),
            Err(e) => headline(&e),
        };
        reload(&wk, &link, Some(message));
    });
}

fn update_service(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_service_update_busy() {
        return;
    }
    b.set_service_update_busy(true);
    let (wk, link) = (w.clone(), l.clone());
    // 可能一直停在系统授权框上
    ask(w, l, Req::UpdateService, move |w, resp| {
        w.global::<crate::Bridge>().set_service_update_busy(false);
        let message = match resp {
            Ok(_) => tr!("TUN 服务已更新", "TUN service updated").into(),
            Err(e) => headline(&e),
        };
        reload(&wk, &link, Some(message));
    });
}

/// 开机启动不经托盘：写的是当前用户的启动项，指向的就是本程序
fn set_autostart(w: &slint::Weak<crate::MainWindow>, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if let Err(e) = crate::platform::set_autostart(on) {
        b.set_message(headline(&e).into());
    }
    b.set_autostart(crate::platform::autostart_enabled());
}

fn set_hotkey(w: &slint::Weak<crate::MainWindow>, l: &Link, action: &str, keys: Option<String>) {
    let action = action.to_string();
    act(w, l, Req::SetHotkey { action, keys }, "");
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
    hook!(on_open_settings, |wk, l| open_settings(&wk, &l));
    hook!(on_check_updates, |wk, l| check_updates(&wk, &l));
    hook!(on_upgrade, |wk, l| upgrade(&wk, &l));
    hook!(on_update_geo, |wk, l| update_geo(&wk, &l));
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
        act(&wk, &l, Req::SetTheme(theme.into()), "");
    });
    hook!(on_set_lang, |wk, l, lang| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_lang(lang.clone());
            crate::i18n::set(&lang);
            crate::i18n::select_ui();
        }
        act(&wk, &l, Req::SetLang(lang.into()), "");
        // 内核与关于那几行是进页面时拼好的文字，重取一遍
        open_settings(&wk, &l);
    });
    hook!(on_set_port, |wk, l, row, text| set_port(
        &wk, &l, row, &text
    ));
    hook!(on_set_allow_lan, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_allow_lan(on);
        }
        act(&wk, &l, Req::SetAllowLan(on), "");
    });
    hook!(on_set_proxy_guard, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_proxy_guard(on);
        }
        act(&wk, &l, Req::SetProxyGuard(on), "");
    });
    hook!(on_set_proxy_bypass, |wk, l, text| set_bypass(
        &wk, &l, &text
    ));
    hook!(on_set_test_url, |wk, l, url| set_url(&wk, &l, url.into()));
    hook!(on_uninstall_service, |wk, l| uninstall(&wk, &l));
    hook!(on_update_service, |wk, l| update_service(&wk, &l));
    hook!(on_set_script, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_script(on);
        }
        act(&wk, &l, Req::SetScript(on), "");
    });
    hook!(on_edit_script, |wk, l| edit(&wk, &l, Store::ensure_script));
    hook!(on_edit_override, |wk, l, id| edit(&wk, &l, |s| s
        .ensure_override(
            Some(id.as_str()).filter(|id| !id.is_empty())
        )));
    hook!(on_claim_links, |wk, _l| claim_links(&wk));
    hook!(on_store_apps, |wk, _l, allow| store_apps(&wk, allow));
    hook!(on_set_autostart, |wk, _l, on| set_autostart(&wk, on));
    hook!(on_set_silent_start, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_silent_start(on);
        }
        act(&wk, &l, Req::SetSilentStart(on), "");
    });
    hook!(on_set_tray_speed, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_tray_speed(on);
        }
        act(&wk, &l, Req::SetTraySpeed(on), "");
    });
    hook!(on_set_auto_check, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_auto_check(on);
        }
        act(&wk, &l, Req::SetAutoCheck(on), "");
    });
    hook!(on_set_close_on_switch, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_close_on_switch(on);
        }
        act(&wk, &l, Req::SetCloseOnSwitch(on), "");
    });
    hook!(on_set_auto_test, |wk, l, minutes| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_auto_test(minutes);
        }
        act(&wk, &l, Req::SetAutoTest(minutes.unsigned_abs()), "");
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
