mod model;

use crate::ipc::{Req, Resp, call};
use crate::kernel::Api;
use model::{KINDS, format_usage, kind_label, relative_time, used_ratio};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::error::Error;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

thread_local! {
    static LAST: RefCell<String> = const { RefCell::new(String::new()) };
    static STATE: State = State::default();
}

/// 只在 UI 线程上用。模型建一次、原地更新
#[derive(Default)]
struct State {
    subs: Rc<VecModel<crate::SubRow>>,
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

struct GroupData {
    name: String,
    now: String,
    all: Vec<String>,
}

/// 只取手动选择组（Selector）；顺序跟 GLOBAL 组里的列表一致（即配置文件里的顺序），GLOBAL 自己放最后。
/// 全局模式下流量走 GLOBAL，所以它也得能选。
fn proxy_groups(v: &serde_json::Value) -> Vec<GroupData> {
    let Some(all) = v.get("proxies").and_then(|p| p.as_object()) else {
        return vec![];
    };
    let selector = |n: &str| all.get(n).filter(|g| g["type"] == "Selector");
    let mut order: Vec<String> = all
        .get("GLOBAL")
        .and_then(|g| g["all"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(String::from))
        .collect();
    order.retain(|n| n != "GLOBAL" && selector(n).is_some());
    if selector("GLOBAL").is_some() {
        order.push("GLOBAL".into());
    }
    order
        .into_iter()
        .filter_map(|n| {
            let g = selector(&n)?;
            let list = g["all"]
                .as_array()?
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect();
            Some(GroupData {
                now: g["now"].as_str().unwrap_or("").into(),
                all: list,
                name: n,
            })
        })
        .collect()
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

struct View {
    /// 内容指纹：没变就不重设模型，否则每 5 秒刷新会把正在展开的下拉框关掉
    key: String,
    status: String,
    running: bool,
    compat: String,
    subs: Vec<crate::SubRow>,
    groups: Vec<GroupData>,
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

fn load(l: &Link) -> Result<View, String> {
    let Resp::Status(st) = l.call(Req::Status)? else {
        return Err("托盘返回了意外的内容".into());
    };
    let Resp::Subs(subs) = l.call(Req::Subs)? else {
        return Err("托盘返回了意外的内容".into());
    };
    let groups = match st
        .controller
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
    {
        Some(port) if st.running => Api {
            port,
            secret: st.secret.clone(),
        }
        .proxies()
        .map(|v| proxy_groups(&v))
        .unwrap_or_default(),
        _ => vec![],
    };
    let status = status_text(&st);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let subs: Vec<crate::SubRow> = subs
        .into_iter()
        .map(|m| crate::SubRow {
            ratio: used_ratio(m.used, m.total),
            updated: relative_time(m.updated_at, now).into(),
            active: st.active.as_deref() == Some(&m.id),
            usage: format_usage(m.used, m.total, m.expire).into(),
            host: m.url.into(),
            kind: kind_label(&m.kind).into(),
            name: m.name.into(),
            id: m.id.into(),
        })
        .collect();
    let key = format!(
        "{status}|{}|{}",
        subs.iter()
            .map(|r| format!(
                "{}{}{}{}{}{}",
                r.id, r.name, r.usage, r.active, r.kind, r.updated
            ))
            .collect::<String>(),
        groups
            .iter()
            .map(|g| format!("{}{}{:?}", g.name, g.now, g.all))
            .collect::<String>()
    );
    Ok(View {
        key,
        running: st.running,
        compat: st.compat.unwrap_or_default(),
        status,
        subs,
        groups,
    })
}

/// 套接字调用都放后台线程，结果回到 UI 线程再写属性（Slint 的模型不是 Send）。
fn reload(w: &slint::Weak<crate::MainWindow>, l: &Link, message: Option<String>) {
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let v = load(&l);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            match v {
                Ok(v) => {
                    if let Some(m) = message {
                        b.set_message(m.into());
                    }
                    if LAST.with(|l| l.replace(v.key.clone())) == v.key {
                        return;
                    }
                    b.set_running(v.running);
                    b.set_compat(v.compat.into());
                    b.set_status(v.status.into());
                    STATE.with(|s| sync(&s.subs, v.subs));
                    let rows: Vec<crate::GroupRow> = v
                        .groups
                        .into_iter()
                        .map(|g| crate::GroupRow {
                            name: g.name.into(),
                            now: g.now.into(),
                            all: ModelRc::new(VecModel::from(
                                g.all
                                    .into_iter()
                                    .map(SharedString::from)
                                    .collect::<Vec<_>>(),
                            )),
                        })
                        .collect();
                    b.set_groups(ModelRc::new(VecModel::from(rows)));
                }
                Err(e) => {
                    b.set_running(false);
                    b.set_status(e.into());
                    b.set_groups(ModelRc::default());
                }
            }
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
    w.global::<crate::Bridge>()
        .set_subs(ModelRc::from(STATE.with(|s| s.subs.clone())));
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
    hook!(
        on_select_proxy,
        |g, n| Req::Select {
            group: g.to_string(),
            name: n.to_string()
        },
        "已切换节点"
    );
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
    fn proxy_groups_keeps_config_order_and_global_last() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"proxies":{
              "Z组":{"type":"Selector","now":"b","all":["a","b"]},
              "A组":{"type":"Selector","now":"x","all":["x"]},
              "自动":{"type":"URLTest","now":"a","all":["a","b"]},
              "a":{"type":"Direct"},
              "GLOBAL":{"type":"Selector","now":"Z组","all":["Z组","A组","自动","DIRECT"]}}}"#,
        )
        .unwrap();
        let g = proxy_groups(&v);
        assert_eq!(
            g.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
            ["Z组", "A组", "GLOBAL"]
        );
        assert_eq!(
            (g[0].now.as_str(), g[0].all.clone()),
            ("b", vec!["a".to_string(), "b".to_string()])
        );
        assert!(proxy_groups(&serde_json::json!({})).is_empty());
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
