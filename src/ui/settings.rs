//! 设置页与最终配置页的接线（4c 设计 §3）。判断在 `model.rs` 里。
use super::notice::{self, Shown};
use super::updates::{
    KERNELS, cancel_download, check_updates, load_kernels, open_download, render_kernels,
    update_geo, update_kernel, upgrade,
};
use super::{Link, STATE, act, act_then, ask, back, model, reload, subs, sync};
use crate::engine::ConfigView;
use crate::hotkey::{self, Recorded};
use crate::ipc::{Req, Resp};
use crate::portable::{self, Touch};
use crate::service::ServiceState;
use crate::store::{PortKind, Store};
use model::headline;
use slint::winit_030::winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use slint::winit_030::winit::keyboard::{ModifiersState, PhysicalKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::time::Instant;

thread_local! {
    /// 取回来的配置，切换“主内核 / 中转”时不用再问托盘
    static CONFIG: RefCell<Option<ConfigView>> = const { RefCell::new(None) };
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
    b.set_mcp_error("".into());
    b.set_mcp_port_error("".into());
    b.set_webdav_bad("".into());
    b.set_rule_error("".into());
    subs::drop_errors(b);
    render_kernels(b);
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
    find_config(b, 0);
}

/// 按查找框里的字重查一遍，停在第 `at` 处（两头绕回来），并让界面滚过去
fn find_config(b: &crate::Bridge<'_>, at: i32) {
    let lines = b.get_config_lines();
    let found = model::config_matches(lines.iter(), &b.get_config_find());
    let count = i32::try_from(found.len()).unwrap_or(i32::MAX);
    let at = at.checked_rem_euclid(count).unwrap_or(0);
    let mut hits = vec![false; lines.row_count()];
    found.iter().for_each(|&i| hits[i] = true);
    let line = found.get(at as usize).map_or(-1, |&i| i as i32);
    b.set_config_hits(ModelRc::new(VecModel::from(hits)));
    b.set_config_hit_count(count);
    b.set_config_hit(at);
    b.set_config_hit_line(line);
    // 停的还是那一行（只有一处）也要滚回去，所以另记一个次数
    b.set_config_jump(b.get_config_jump().wrapping_add(1));
}

fn open_config(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if !b.get_running() {
        b.set_config_state(2);
        return;
    }
    // 上次查的字不留：列表还没建出来，滚不过去
    b.set_config_find("".into());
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
    b.set_mcp_error("".into());
    b.set_mcp_port_error("".into());
    super::mcp::load(w, l);
    b.set_recording("".into());
    b.set_restore_file("".into());
    b.set_webdav_pass("".into());
    b.set_webdav_bad("".into());
    // ponytail: Windows 上查计划任务要起一次 `schtasks`（几十毫秒），在 UI 线程上；卡得明显再挪到后台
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
    let w = w.clone();
    let claim = move || change_links(&w, row, crate::platform::claim_links);
    portable::ask(&ui, Touch::Links, claim);
}

/// 登记或取消一行管的几种链接
fn change_links(
    w: &slint::Weak<crate::MainWindow>,
    row: SharedString,
    change: fn(&str) -> Result<(), String>,
) {
    let Some(ui) = w.upgrade() else { return };
    notice::clear(&ui);
    let w = w.clone();
    std::thread::spawn(move || {
        let mut all = LINK_ROWS.iter().filter(|r| row == r.0).flat_map(|r| r.1);
        let error = all.find_map(|scheme| change(scheme).err());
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

/// 开关旁路由、换网卡：可能停在装服务的授权框上，一定要重启内核。同 `set_allow_lan`，开关做完了才动
fn set_gateway(w: &slint::Weak<crate::MainWindow>, l: &Link, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_gateway_busy() {
        return;
    }
    b.set_gateway_busy(true);
    // 打开时带上界面上显示的那块；关的时候不带，存着的不改
    let dev = match on {
        true => b.get_gateway_nic().into(),
        false => String::new(),
    };
    let ready = STATE.with_borrow(|s| s.service == Some(ServiceState::Ready));
    let busy = if on && !ready {
        tr!("等待管理员授权…", "Waiting for administrator approval…")
    } else {
        applying()
    };
    let ok = match (on, b.get_gateway()) {
        (false, _) => tr!("已关闭旁路由", "Side router turned off"),
        (true, false) => tr!("已打开旁路由", "Side router turned on"),
        (true, true) => tr!("已换局域网网卡", "LAN interface changed"),
    };
    act_then(w, l, Req::SetGateway { on, dev }, busy, ok, |b| {
        b.set_gateway_busy(false);
    });
}

/// 开着旁路由时点了网卡旁的“应用”。关着时只是挑着，打开时带上
fn apply_gateway_nic(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_gateway() && b.get_tun() && b.get_gateway_nic() != b.get_gateway_applied_nic() {
        set_gateway(w, l, true);
    }
}

/// 在文件管理器里打开数据目录。从窗口进程拉起，理由同 `edit`
fn open_data_dir(w: &slint::Weak<crate::MainWindow>, dir: &std::path::Path) {
    let Some(ui) = w.upgrade() else { return };
    let id = notice::begin(&ui, "");
    let failed = crate::platform::open_dir(dir).err();
    notice::end(&ui, id, failed.map(Shown::error));
}

/// 浏览器打开仓库主页。从窗口进程拉起，理由同 `edit`
fn open_source(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    let id = notice::begin(&ui, "");
    let failed = crate::platform::open_url(&crate::update::repo_page()).err();
    notice::end(&ui, id, failed.map(Shown::error));
}

/// 开机启动不经托盘：写的是当前用户的启动项，指向的就是本程序
fn set_autostart(w: &slint::Weak<crate::MainWindow>, on: bool) {
    let Some(ui) = w.upgrade() else { return };
    if !on {
        return write_autostart(w, on);
    }
    let w = w.clone();
    portable::ask(&ui, Touch::Autostart, move || write_autostart(&w, on));
}

fn write_autostart(w: &slint::Weak<crate::MainWindow>, on: bool) {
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

/// 录热键时接管键盘。认物理键位（`KeyP`）：Slint 给界面的是逻辑字符，macOS 上 Option+A 是 `å`。
/// 平时认“后退”的鼠标侧键和右滑（一个窗口只能挂一个这样的钩子）
fn watch_keys(w: &crate::MainWindow, link: &Link) {
    let (wk, link) = (w.as_weak(), link.clone());
    let mut mods = ModifiersState::empty();
    let mut swipe = back::Swipe::default();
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
            match event {
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Back,
                    ..
                } => {
                    w.invoke_go_back();
                    return EventResult::PreventDefault;
                }
                // 事件照样往下传：页面该滚还滚
                WindowEvent::MouseWheel {
                    delta: MouseScrollDelta::PixelDelta(d),
                    ..
                } if cfg!(target_os = "macos") => {
                    let d = d.to_logical::<f64>(w.window().scale_factor().into());
                    if swipe.feed((d.x, d.y), Instant::now()) {
                        w.invoke_go_back();
                    }
                }
                _ => {}
            }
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
        // 内核那几行里有托盘拼好的文字，MCP 的权限名称是进设置页时拼的：等托盘也换了语言再重取。
        // 只取这两样，不重开设置页：等应答的几秒里用户可能已经在填密码、录热键
        let (w, link) = (wk.clone(), l.clone());
        act_then(&wk, &l, Req::SetLang(lang.into()), "", "", move |_| {
            load_kernels(&w, &link);
            super::mcp::load(&w, &link);
        });
    });
    hook!(on_set_port, |wk, l, row, text| set_port(
        &wk, &l, row, &text
    ));
    hook!(on_set_allow_lan, |wk, l, on| set_allow_lan(&wk, &l, on));
    hook!(on_set_gateway, |wk, l, on| set_gateway(&wk, &l, on));
    hook!(on_apply_gateway_nic, |wk, l| apply_gateway_nic(&wk, &l));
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
    hook!(on_edit_sub_script, |wk, l, id| edit(&wk, &l, |s| s
        .ensure_sub_script(&id)));
    hook!(on_open_data_dir, |wk, l| open_data_dir(&wk, &l.dir));
    hook!(on_open_source, |wk, _l| open_source(&wk));
    hook!(on_claim_links, |wk, _l, row| claim_links(&wk, row));
    hook!(on_release_links, |wk, _l, row| change_links(
        &wk,
        row,
        crate::platform::release_links
    ));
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
    hook!(on_set_tray_inline_modes, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_tray_inline_modes(on);
        }
        act(&wk, &l, Req::SetTrayInlineModes(on), "", "");
    });
    hook!(on_set_tray_inline_groups, |wk, l, on| {
        if let Some(w) = wk.upgrade() {
            w.global::<crate::Bridge>().set_tray_inline_groups(on);
        }
        act(&wk, &l, Req::SetTrayInlineGroups(on), "", "");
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
    {
        let wk = w.as_weak();
        b.on_find_config(move || {
            if let Some(w) = wk.upgrade() {
                find_config(&w.global::<crate::Bridge>(), 0);
            }
        });
    }
    {
        let wk = w.as_weak();
        b.on_step_config(move |by| {
            if let Some(w) = wk.upgrade() {
                let b = w.global::<crate::Bridge>();
                find_config(&b, b.get_config_hit() + by);
            }
        });
    }
    let wk = w.as_weak();
    b.on_close_config(move || {
        // 配置可能有几万行，离开就丢掉
        CONFIG.set(None);
        if let Some(w) = wk.upgrade() {
            let b = w.global::<crate::Bridge>();
            b.set_config_lines(ModelRc::default());
            b.set_config_hits(ModelRc::default());
        }
    });
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::engine::{KernelInfo, UpdateCheck};
    use crate::ui::notice;
    use crate::ui::subs::tests::Tray;
    use crate::ui::tests::{Screen, nobody, on_screen};
    use slint::platform::Key;
    use std::rc::Rc;
    use std::sync::atomic::Ordering::SeqCst;

    /// 接上线，停在某个页签。进设置页会去看这台机器的启动项和默认程序，测试里不看
    pub fn open(s: &Screen, l: &Link, tab: i32) {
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
            // 键盘拨一下：侧栏八个、页签八个、端口框三个（没改过，“应用”按不动），然后是它
            for _ in 0..8 + 8 + 3 + 1 {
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
            for _ in 0..8 + 8 + 3 + 1 {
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

    /// 打开旁路由要装服务、重启内核：做完之前再点不算，没做成开关是原来的样子，连不上托盘也放开
    #[test]
    fn the_side_router_switch_waits_for_the_kernel() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            open(s, &tray.link(), 1);
            b.invoke_set_gateway(true);
            assert!(b.get_gateway_busy(), "点了没反应");
            b.invoke_set_gateway(true);
            s.until(|| !b.get_gateway_busy());
            assert_eq!(tray.sent.load(SeqCst), 1, "请求次数");
            // 这里的引擎不能作为旁路由：做不成
            let said = (b.get_gateway(), b.get_notice_kind());
            assert_eq!(said, (false, 4), "{}", b.get_notice());
            wire(&s.w, &nobody());
            b.invoke_set_gateway(true);
            s.until(|| !b.get_gateway_busy());
        });
    }

    /// 记下窗口发来的旁路由请求（`on`、`dev`）的假托盘，一律回 `Ok`
    #[cfg(unix)]
    fn recorder() -> (
        tempfile::TempDir,
        Link,
        std::sync::mpsc::Receiver<(bool, String)>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        let dir = tempfile::tempdir().unwrap();
        let socket = std::os::unix::net::UnixListener::bind(dir.path().join("tray.sock")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for mut conn in socket.incoming().map_while(Result::ok) {
                let mut line = String::new();
                let _ = BufReader::new(&conn).read_line(&mut line);
                let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                if let Some(req) = v["req"].get("SetGateway") {
                    let dev = req["dev"].as_str().unwrap_or_default().to_string();
                    let _ = tx.send((req["on"] == true, dev));
                }
                let _ = conn.write_all(b"\"Ok\"\n");
            }
        });
        let link = Link {
            dir: dir.path().into(),
            token: String::new(),
        };
        (dir, link, rx)
    }

    /// 打开时带上界面上显示的那块网卡，关的时候不带（存着的不改）；开着时换一块马上换，
    /// 关着、TUN 关着时只是挑着，不能顺手把旁路由或 TUN 打开
    #[cfg(unix)]
    #[test]
    fn the_side_router_sends_the_nic_on_screen() {
        on_screen(|s| {
            let (_d, link, sent) = recorder();
            let b = s.w.global::<crate::Bridge>();
            open(s, &link, 1);
            b.set_gateway_nic("wlan0".into());
            let asked = |what: &dyn Fn()| {
                what();
                s.until(|| !b.get_gateway_busy());
                sent.try_iter().collect::<Vec<_>>()
            };
            let wlan = (true, "wlan0".to_string());
            assert_eq!(
                asked(&|| b.invoke_set_gateway(true)),
                [(true, "wlan0".into())]
            );
            let off = (false, String::new());
            assert_eq!(asked(&|| b.invoke_set_gateway(false)), [off]);
            assert_eq!(asked(&|| b.invoke_apply_gateway_nic()), []);
            b.set_gateway(true);
            assert_eq!(asked(&|| b.invoke_apply_gateway_nic()), []);
            b.set_tun(true);
            // 选着的就是在用的那块：没什么可换
            b.set_gateway_applied_nic("wlan0".into());
            assert_eq!(asked(&|| b.invoke_apply_gateway_nic()), []);
            b.set_gateway_applied_nic("eth0".into());
            assert_eq!(asked(&|| b.invoke_apply_gateway_nic()), [wlan]);
        });
    }

    /// 只有能作为旁路由的平台（Linux）有这张卡片；只有一块网卡时没有“局域网网卡”；地址能复制
    #[test]
    fn the_side_router_card() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 1);
            let got = Rc::new(RefCell::new(Vec::new()));
            let log = got.clone();
            b.on_set_gateway(move |on| log.borrow_mut().push(format!("gateway {on}")));
            let log = got.clone();
            b.on_apply_gateway_nic(move || log.borrow_mut().push("nic".into()));
            let log = got.clone();
            b.on_set_proxy_guard(move |_| log.borrow_mut().push("guard".into()));
            let nics = |list: &[&str]| {
                let list: Vec<SharedString> = list.iter().map(|&n| n.into()).collect();
                b.set_gateway_nics(ModelRc::new(VecModel::from(list)));
                s.settle();
            };
            // 往后走一个，按回车
            let next = || {
                s.press(Key::Tab);
                s.settle();
                s.enter();
                got.take()
            };
            // 走到局域网开关（同 `the_lan_address_can_be_copied`），再过一个“管理流量隧道”
            for _ in 0..8 + 8 + 3 + 1 + 1 {
                s.press(Key::Tab);
            }
            assert_eq!(next(), ["guard"], "不能作旁路由的平台没有这张卡片");
            s.press(Key::Backtab);
            b.set_router(true);
            s.settle();
            assert_eq!(next(), ["gateway true"]);
            nics(&["eth0"]);
            assert_eq!(next(), ["guard"], "只有一块网卡没得选");
            s.press(Key::Backtab);
            b.set_gateway_nic("eth0".into());
            b.set_gateway_applied_nic("eth0".into());
            nics(&["eth0", "wlan0"]);
            s.press(Key::Tab);
            s.settle();
            // 换了选项不马上应用：下拉框有焦点时滚轮、方向键都会换选项，换走网卡会让原网卡那边的设备直连
            s.press(Key::DownArrow);
            s.settle();
            assert_eq!((got.take(), &*b.get_gateway_nic()), (vec![], "wlan0"));
            // 开着旁路由时点“应用”才换
            b.set_gateway(true);
            b.set_tun(true);
            s.settle();
            s.press(Key::Tab);
            s.settle();
            s.enter();
            assert_eq!(got.take(), ["nic"]);
            s.press(Key::Backtab);
            b.set_gateway(false);
            s.settle();
            // “复制”在开关前面；地址没了按钮跟着没，焦点交给开关
            s.press(Key::Backtab);
            b.set_gateway_copy("192.168.1.5".into());
            s.settle();
            s.press(Key::Backtab);
            s.enter();
            assert_eq!(*s.clipboard.borrow(), "192.168.1.5");
            b.set_gateway_copy("".into());
            s.settle();
            s.enter();
            assert_eq!(got.take(), ["gateway true"], "焦点丢了");
        });
    }

    /// 最终配置里能查找：⌘F 进查找框，敲字就滚到第一处
    #[test]
    fn the_final_config_can_be_searched() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 0);
            b.on_open_config(|| ());
            s.w.set_settings_tab(6);
            s.settle();
            let lines: Vec<SharedString> = (0..200)
                .map(|i| match i {
                    90 | 150 => format!("  \"Needle\": {i}").into(),
                    _ => format!("line {i}").into(),
                })
                .collect();
            b.set_config_lines(ModelRc::new(VecModel::from(lines)));
            b.set_config_state(1);
            s.settle();
            // 菜单项只在内核运行时可用
            b.set_running(true);
            s.settle();
            let control = SharedString::from(Key::Control);
            let key = |down| {
                let text = control.clone();
                s.w.window().dispatch_event(match down {
                    true => slint::platform::WindowEvent::KeyPressed { text },
                    false => slint::platform::WindowEvent::KeyReleased { text },
                });
            };
            key(true);
            s.press("f");
            key(false);
            s.settle();
            "needle"
                .chars()
                .for_each(|c| s.press(SharedString::from(c)));
            s.settle();
            // 停在第几处、哪一行；停着的那行在不在画面上（去掉底色看变不变）
            let at = || {
                let hits = b.get_config_hits();
                let seen = s.changed_rows(|| b.set_config_hits(ModelRc::default()));
                b.set_config_hits(hits);
                s.settle();
                let found = (b.get_config_hit(), b.get_config_hit_count());
                // 只看列表那一块：查找框里的光标也在闪
                let seen = seen.is_some_and(|(_, bottom)| bottom > 160);
                (found, b.get_config_hit_line(), seen)
            };
            assert_eq!(at(), ((0, 2), 90, true));
            s.enter();
            assert_eq!(at(), ((1, 2), 150, true));
            // 到头绕回来，往回走也一样
            s.enter();
            assert_eq!(at(), ((0, 2), 90, true));
            b.invoke_step_config(-1);
            s.settle();
            assert_eq!(at(), ((1, 2), 150, true));
            // 查不到
            b.set_config_find("nothing".into());
            b.invoke_find_config();
            s.settle();
            assert_eq!(at(), ((0, 0), -1, false));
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

    /// 数据目录打不开要说出来
    #[test]
    fn a_missing_data_folder_is_told() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 7);
            // “关于”页最后一个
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

    /// 绿色版没有卸载程序，已经归我们的链接要能在这里取消
    #[test]
    fn the_portable_copy_can_give_links_back() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            open(s, &nobody(), 0);
            let asked = Rc::new(RefCell::new(Vec::<String>::new()));
            let log = asked.clone();
            b.on_claim_links(move |row| log.borrow_mut().push(format!("要 {row}")));
            let log = asked.clone();
            b.on_release_links(move |row| log.borrow_mut().push(format!("还 {row}")));
            show_links([false, false, true]);
            let last = |portable: bool, ours: bool| {
                b.set_portable(portable);
                show_links([true, ours, true]);
                s.open(0);
                s.open(7);
                s.back_and_enter(1);
                asked.take()
            };
            assert_eq!(last(true, true), ["还 sing-box"]);
            assert_eq!(last(true, false), ["要 sing-box"]);
            assert!(!last(false, true).contains(&"还 sing-box".to_string()));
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
