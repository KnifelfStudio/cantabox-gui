use crate::ipc::{Req, Resp, call};
use crate::kernel::Api;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::error::Error;
use std::path::PathBuf;
use std::time::Duration;

thread_local! {
    static LAST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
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

fn gb(n: u64) -> String {
    format!("{:.1} GB", n as f64 / (1u64 << 30) as f64)
}

/// 秒 → `YYYY-MM-DD`（UTC）。不为一个日期格式引入日期库。
fn ymd(secs: u64) -> String {
    let z = (secs / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + i64::from(m <= 2))
}

fn format_usage(used: Option<u64>, total: Option<u64>, expire: Option<u64>) -> String {
    let mut parts = Vec::new();
    match (used, total) {
        (Some(u), Some(t)) => parts.push(format!("{} / {}", gb(u), gb(t))),
        (None, Some(t)) => parts.push(format!("总量 {}", gb(t))),
        (Some(u), None) => parts.push(format!("已用 {}", gb(u))),
        _ => {}
    }
    if let Some(e) = expire.filter(|e| *e > 0) {
        parts.push(format!("到期 {}", ymd(e)));
    }
    parts.join(" · ")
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

/// 订阅类型：（存盘用的名字, 界面上的名字）；下拉框的选项在 .slint 里
const KINDS: [(&str, &str); 3] = [
    ("mihomo", "mihomo"),
    ("singbox", "sing-box"),
    ("cantabox", "CantaBox"),
];

fn kind_label(kind: &str) -> &'static str {
    KINDS.iter().find(|k| k.0 == kind).map_or("mihomo", |k| k.1)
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
    let subs: Vec<crate::SubRow> = subs
        .into_iter()
        .map(|m| crate::SubRow {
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
            .map(|r| format!("{}{}{}{}{}", r.id, r.name, r.usage, r.active, r.kind))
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
                    b.set_subs(ModelRc::new(VecModel::from(v.subs)));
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
                    b.set_subs(ModelRc::default());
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

    #[test]
    fn usage_formatting() {
        assert_eq!(
            format_usage(Some(3 << 29), Some(100 << 30), Some(1798761600)),
            "1.5 GB / 100.0 GB · 到期 2027-01-01"
        );
        assert_eq!(format_usage(None, Some(1 << 30), None), "总量 1.0 GB");
        assert_eq!(format_usage(None, None, None), "");
    }
}
