mod model;

use crate::engine::Status;
use crate::ipc::{Req, Resp, call};
use crate::kernel::Api;
use model::{
    Delay, KINDS, delay_from_history, format_usage, kind_label, node_detail, proxy_groups,
    relative_time, used_ratio,
};
use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 延迟测试的地址与超时（4a 设计 §4）
const TEST_URL: &str = "https://www.gstatic.com/generate_204";
const TEST_TIMEOUT_MS: u32 = 5000;

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// 只在 UI 线程上用。模型建一次、原地更新
#[derive(Default)]
struct State {
    subs: Rc<VecModel<crate::SubRow>>,
    groups: Rc<VecModel<crate::GroupRow>>,
    nodes: Rc<VecModel<crate::NodeRow>>,
    /// 内核 `/proxies` 的原样应答
    proxies: Value,
    /// 代理页选中的组
    group: String,
    /// 这次打开窗口后测过的结果，按节点名记
    delays: HashMap<String, Delay>,
    testing: bool,
    /// 当前订阅，换了就清掉上一份的测速结果和选中组
    active: Option<String>,
    api: Option<Api>,
}

/// 代理页整个按 `State` 重算一遍（测速结果回来、换组、定时刷新都走这里）
fn render_proxies(b: &crate::Bridge<'_>, s: &mut State) {
    let groups = proxy_groups(&s.proxies);
    if !groups.iter().any(|g| g.name == s.group) {
        s.group = groups.first().map(|g| g.name.clone()).unwrap_or_default();
    }
    let selected = groups.iter().find(|g| g.name == s.group);
    let nodes: Vec<crate::Node> = selected.map_or(vec![], |g| {
        g.all
            .iter()
            .map(|name| {
                let proxy = &s.proxies["proxies"][name.as_str()];
                let delay = s.delays.get(name).copied();
                let (detail, level) =
                    node_detail(proxy, delay.unwrap_or_else(|| delay_from_history(proxy)));
                crate::Node {
                    name: name.as_str().into(),
                    detail: detail.into(),
                    level,
                    current: *name == g.now,
                }
            })
            .collect()
    });
    let rows = nodes
        .chunks(2)
        .map(|c| crate::NodeRow {
            left: c[0].clone(),
            right: c.get(1).cloned().unwrap_or_default(),
        })
        .collect();
    b.set_group(s.group.as_str().into());
    b.set_group_manual(selected.is_some_and(|g| g.manual));
    b.set_testing(s.testing);
    let groups = groups
        .iter()
        .map(|g| crate::GroupRow {
            name: g.name.as_str().into(),
            detail: format!("{} · {}", if g.manual { "手动" } else { "自动" }, g.now).into(),
        })
        .collect();
    sync(&s.groups, groups);
    sync(&s.nodes, rows);
}

/// 整组测速放后台线程，结果按节点名记下
fn test_group(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    let job = STATE.with_borrow_mut(|s| {
        if s.testing {
            return None;
        }
        let api = s.api.clone()?;
        let g = proxy_groups(&s.proxies)
            .into_iter()
            .find(|g| g.name == s.group)?;
        s.testing = true;
        render_proxies(&ui.global::<crate::Bridge>(), s);
        Some((api, g, s.active.clone()))
    });
    let Some((api, group, active)) = job else {
        return;
    };
    let w = w.clone();
    std::thread::spawn(move || {
        let result = api.group_delay(&group.name, TEST_URL, TEST_TIMEOUT_MS);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            STATE.with_borrow_mut(|s| {
                s.testing = false;
                match result {
                    // 测的过程中换了订阅就丢掉：同名节点不是同一个
                    Ok(map) if s.active == active => {
                        for name in group.all {
                            let d = map.get(&name).map_or(Delay::Timeout, |ms| Delay::Ms(*ms));
                            s.delays.insert(name, d);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => b.set_message(format!("测速失败：{e}").into()),
                }
                render_proxies(&b, s);
            });
        });
    });
}

/// 原地更新模型：整个换掉会让列表滚回顶部
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    if model.row_count() != new.len() {
        model.set_vec(new);
        return;
    }
    for (i, v) in new.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&v) {
            model.set_row_data(i, v);
        }
    }
}

#[derive(Clone)]
struct Link {
    dir: PathBuf,
    token: String,
}

impl Link {
    fn call(&self, r: Req) -> Result<Resp, String> {
        call(&self.dir, &self.token, &r)
    }
}

/// 从状态里取内核控制接口
fn api_of(st: &Status) -> Option<Api> {
    let port = st.controller.rsplit_once(':')?.1.parse().ok()?;
    st.running.then(|| Api {
        port,
        secret: st.secret.clone(),
    })
}

/// 后台线程取回来的一次快照
struct Snapshot {
    status: Status,
    subs: Vec<crate::SubRow>,
    proxies: Value,
}

fn status_text(st: &crate::engine::Status) -> String {
    match (st.running, &st.error) {
        (true, _) => {
            let compat = st
                .compat
                .as_ref()
                .map_or(String::new(), |c| format!(" · 兼容模式（{c}）"));
            // 内核在跑但上一次应用失败（如后台重启中转失败）：别让界面看起来一切正常
            let err = st.error.as_ref().map_or(String::new(), |e| {
                format!(" · 上次应用失败：{}", e.lines().next().unwrap_or(""))
            });
            format!("内核运行中 · 混合端口 {}{compat}{err}", st.mixed_port)
        }
        (false, Some(e)) => format!("内核未运行：{e}"),
        (false, None) => "内核未运行".into(),
    }
}

fn load(l: &Link) -> Result<Snapshot, String> {
    let Resp::Status(status) = l.call(Req::Status)? else {
        return Err("托盘返回了意外的内容".into());
    };
    let Resp::Subs(subs) = l.call(Req::Subs)? else {
        return Err("托盘返回了意外的内容".into());
    };
    let proxies = api_of(&status)
        .and_then(|api| api.proxies().ok())
        .unwrap_or_default();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let subs = subs
        .into_iter()
        .map(|m| crate::SubRow {
            ratio: used_ratio(m.used, m.total),
            updated: relative_time(m.updated_at, now).into(),
            active: status.active.as_deref() == Some(&m.id),
            usage: format_usage(m.used, m.total, m.expire).into(),
            host: m.url.into(),
            kind: kind_label(&m.kind).into(),
            name: m.name.into(),
            id: m.id.into(),
        })
        .collect();
    Ok(Snapshot {
        status,
        subs,
        proxies,
    })
}

fn apply(w: &crate::MainWindow, v: Result<Snapshot, String>) {
    let b = w.global::<crate::Bridge>();
    let v = match v {
        Ok(v) => v,
        Err(e) => {
            b.set_running(false);
            b.set_status(e.into());
            return;
        }
    };
    b.set_running(v.status.running);
    b.set_compat(v.status.compat.clone().unwrap_or_default().into());
    b.set_status(status_text(&v.status).into());
    STATE.with_borrow_mut(|s| {
        if s.active != v.status.active {
            s.active = v.status.active.clone();
            s.delays.clear();
            s.group.clear();
        }
        s.api = api_of(&v.status);
        s.proxies = v.proxies;
        sync(&s.subs, v.subs);
        render_proxies(&b, s);
    });
}

/// 套接字调用都放后台线程，结果回到 UI 线程再写属性（Slint 的模型不是 Send）。
fn reload(w: &slint::Weak<crate::MainWindow>, l: &Link, message: Option<String>) {
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let v = load(&l);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            if let Some(m) = message {
                w.global::<crate::Bridge>().set_message(m.into());
            }
            apply(&w, v);
        });
    });
}

fn act(w: &slint::Weak<crate::MainWindow>, l: &Link, req: Req, ok: &'static str) {
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let msg = match l.call(req) {
            Ok(Resp::Err(e)) | Err(e) => e,
            Ok(_) => ok.to_string(),
        };
        reload(&w, &l, Some(msg));
    });
}

/// 窗口进程：关窗后事件循环退出，进程随之退出。
pub fn run() -> Result<(), Box<dyn Error>> {
    // 软件渲染比 femtovg 省约 70 MB（见 docs/superpowers/phase1/report.md）；SLINT_BACKEND 可覆盖
    if std::env::var_os("SLINT_BACKEND").is_none() {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select()?;
    }
    let dir = crate::store::data_dir();
    let link = Link {
        token: crate::store::Store::new(dir.clone())?.token()?,
        dir,
    };
    let w = crate::MainWindow::new()?;
    let bridge = w.global::<crate::Bridge>();
    STATE.with_borrow(|s| {
        bridge.set_subs(ModelRc::from(s.subs.clone()));
        bridge.set_groups(ModelRc::from(s.groups.clone()));
        bridge.set_nodes(ModelRc::from(s.nodes.clone()));
    });
    let wk = w.as_weak();
    macro_rules! hook {
        ($on:ident, |$($a:ident),*| $req:expr, $ok:expr) => {{
            let (wk, l) = (wk.clone(), link.clone());
            w.global::<crate::Bridge>()
                .$on(move |$($a),*| act(&wk, &l, $req, $ok));
        }};
    }
    hook!(
        on_add_sub,
        |n, u, k| Req::AddSub {
            name: n.to_string(),
            url: u.to_string(),
            kind: KINDS
                .iter()
                .find(|x| k == x.1)
                .map_or("mihomo", |x| x.0)
                .into(),
            ua: None
        },
        "已添加订阅"
    );
    hook!(on_update_sub, |id| Req::UpdateSub(id.to_string()), "已更新");
    hook!(
        on_activate_sub,
        |id| Req::Activate(id.to_string()),
        "已切换订阅"
    );
    hook!(on_remove_sub, |id| Req::RemoveSub(id.to_string()), "已删除");
    {
        let wk = wk.clone();
        bridge.on_pick_group(move |name| {
            let Some(w) = wk.upgrade() else { return };
            STATE.with_borrow_mut(|s| {
                s.group = name.to_string();
                render_proxies(&w.global::<crate::Bridge>(), s);
            });
        });
    }
    {
        let (wk, l) = (wk.clone(), link.clone());
        bridge.on_select_node(move |name| {
            let req = Req::Select {
                group: STATE.with_borrow(|s| s.group.clone()),
                name: name.to_string(),
            };
            act(&wk, &l, req, "已切换节点");
        });
    }
    {
        let wk = wk.clone();
        bridge.on_test_group(move || test_group(&wk));
    }
    reload(&wk, &link, None);
    let timer = slint::Timer::default();
    {
        let (wk, l) = (wk.clone(), link.clone());
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(5),
            move || reload(&wk, &l, None),
        );
    }
    slint::Timer::single_shot(Duration::ZERO, crate::macos::set_dark_chrome);
    w.run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_keeps_model_in_step() {
        use slint::Model;
        let m = VecModel::from(vec![1, 2, 3]);
        for new in [vec![1, 5, 3], vec![9], vec![], vec![4, 4]] {
            sync(&m, new.clone());
            assert_eq!(m.iter().collect::<Vec<_>>(), new);
        }
    }

    #[test]
    fn status_text_shows_compat() {
        let mut st = crate::engine::Status {
            running: true,
            error: None,
            controller: String::new(),
            secret: String::new(),
            mode: "rule".into(),
            system_proxy: false,
            active: None,
            mixed_port: 7890,
            compat: Some("naive ×1".into()),
            mode_switch: true,
            tun: false,
            service: crate::service::ServiceState::NotInstalled,
        };
        assert!(status_text(&st).contains("兼容模式（naive ×1）"));
        st.compat = None;
        assert!(!status_text(&st).contains("兼容模式"));
        st.error = Some("sing-box 启动失败".into());
        assert!(
            status_text(&st).contains("上次应用失败：sing-box 启动失败"),
            "内核在跑时后台出的错也要看得到"
        );
    }
}
