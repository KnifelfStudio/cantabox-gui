//! 首页的出口 IP（7d 设计 §4）：点了“查询”才发，经混合端口走用户现在的规则。
//! 结果是用户真实的出口地址，只留在内存里，不落盘、不进日志。

use super::notice;
use crate::engine::Status;
use crate::kernel::groups::proxy_groups;
use crate::ui::probe::{self, Exit};
use serde_json::Value;
use slint::ComponentHandle;
use std::cell::RefCell;
use std::time::Duration;

/// 每家最多等这么久
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);
/// 正常的应答不到 1 KB
pub(crate) const LIMIT: u64 = 64 << 10;

/// 出口由什么决定。变了，查过的结果就不一定对
/// ponytail: 改覆写、改脚本也可能换出口，那两样没算进来；真有人被误导再加
#[derive(Clone, Default, PartialEq)]
struct Route {
    sub: Option<String>,
    mode: String,
    /// (策略组, 现在选的)
    groups: Vec<(String, String)>,
}

#[derive(Default)]
struct Look {
    route: Route,
    port: u16,
    busy: bool,
    /// 开始查之后路线变过
    stale: bool,
    /// None = 没查过；里面的 None = 没查到
    result: Option<Option<Exit>>,
}

thread_local! {
    static LOOK: RefCell<Look> = RefCell::default();
}

impl Look {
    fn track(&mut self, route: Route) {
        if self.route != route {
            self.route = route;
            self.stale = self.busy || self.result.is_some();
        }
    }

    /// 已经在查了就给 false
    fn start(&mut self) -> bool {
        if self.busy {
            return false;
        }
        (self.busy, self.stale, self.result) = (true, false, None);
        true
    }

    fn finish(&mut self, result: Option<Exit>) {
        (self.busy, self.result) = (false, Some(result));
    }

    /// (IP, 说明)
    fn text(&self) -> (String, String) {
        let note = match &self.result {
            Some(Some(e)) => {
                let place = [&e.country, &e.city, &e.isp].map(String::as_str);
                let place: Vec<_> = place.into_iter().filter(|s| !s.is_empty()).collect();
                let place = match place.is_empty() {
                    true => tr!("不知道在哪", "Unknown location").into(),
                    false => place.join(" · "),
                };
                return (e.ip.clone(), place);
            }
            Some(None) => tr!(
                "没查到：两个查询网站都连不上，或给的内容认不出来",
                "Not found: neither lookup site gave a usable answer"
            ),
            None if self.busy => tr!("查询中…", "Looking up…"),
            None => tr!(
                "点“查询”才会经当前规则问 api.ip.sb 或 ipwho.is",
                "Asks api.ip.sb or ipwho.is through the current rules, only when you click"
            ),
        };
        (String::new(), note.into())
    }
}

fn render(w: &crate::MainWindow, l: &Look) {
    let b = w.global::<crate::Bridge>();
    let (ip, note) = l.text();
    b.set_exit_ip(ip.into());
    b.set_exit_note(note.into());
    b.set_exit_busy(l.busy);
    b.set_exit_stale(l.stale && matches!(l.result, Some(Some(_))));
}

/// 每次取到状态快照时调用。内核没在跑时读不到策略组，那不算变
pub fn status(w: &crate::MainWindow, st: &Status, mode: &str, proxies: &Value) {
    LOOK.with_borrow_mut(|l| {
        l.port = st.mixed_port;
        if proxies["proxies"].is_object() {
            let groups = proxy_groups(proxies).into_iter();
            l.track(Route {
                sub: st.active.clone(),
                mode: mode.into(),
                groups: groups.map(|g| (g.name, g.now)).collect(),
            });
        }
        render(w, l);
    });
}

pub fn wire(w: &crate::MainWindow) {
    let wk = w.as_weak();
    w.global::<crate::Bridge>().on_look_up_exit(move || {
        let Some(ui) = wk.upgrade() else { return };
        let port = LOOK.with_borrow_mut(|l| {
            let start = l.start();
            render(&ui, l);
            start.then_some(l.port)
        });
        let Some(port) = port else { return };
        notice::clear(&ui);
        let wk = wk.clone();
        std::thread::spawn(move || {
            let result = probe::exit_ip(&probe::fetcher(port, TIMEOUT, LIMIT));
            let _ = wk.upgrade_in_event_loop(move |w| {
                LOOK.with_borrow_mut(|l| {
                    l.finish(result);
                    render(&w, l);
                });
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(node: &str) -> Route {
        Route {
            sub: Some("s".into()),
            mode: "rule".into(),
            groups: vec![("PROXY".into(), node.into())],
        }
    }

    fn found(ip: &str) -> Option<Exit> {
        Some(Exit {
            ip: ip.into(),
            country: "Canada".into(),
            isp: "Some ISP".into(),
            ..Default::default()
        })
    }

    #[test]
    fn stale_after_anything_on_the_route_changes() {
        let other = |f: fn(&mut Route)| {
            let mut r = route("a");
            f(&mut r);
            r
        };
        for changed in [
            route("b"),
            other(|r| r.mode = "global".into()),
            other(|r| r.sub = Some("t".into())),
        ] {
            let mut l = Look::default();
            l.track(route("a"));
            l.track(changed.clone());
            assert!(!l.stale, "还没查过");
            assert!(l.start() && !l.start(), "同时只查一个");
            l.finish(found("203.0.113.7"));
            l.track(changed.clone());
            assert!(!l.stale, "没变");
            l.track(route("a"));
            assert!(l.stale);
            // 切回去也还标：中间的连接可能还没换回来
            l.track(changed.clone());
            assert!(l.stale);
            assert!(l.start());
            assert!(!l.stale && l.result.is_none(), "重查时旧结果不留");
            // 查的过程中切了：结果说不清是哪边的
            l.track(route("a"));
            l.finish(found("203.0.113.8"));
            assert!(l.stale);
        }
    }

    #[test]
    fn text_cases() {
        let done = |result| {
            let mut l = Look::default();
            assert!(l.start());
            l.finish(result);
            l
        };
        let mut busy = Look::default();
        busy.start();
        for (l, ip, detail) in [
            (
                Look::default(),
                "",
                "点“查询”才会经当前规则问 api.ip.sb 或 ipwho.is",
            ),
            (busy, "", "查询中…"),
            (
                done(None),
                "",
                "没查到：两个查询网站都连不上，或给的内容认不出来",
            ),
            (
                done(found("203.0.113.7")),
                "203.0.113.7",
                "Canada · Some ISP",
            ),
            (
                done(Some(Exit {
                    ip: "2001:db8::1".into(),
                    ..Default::default()
                })),
                "2001:db8::1",
                "不知道在哪",
            ),
        ] {
            assert_eq!(l.text(), (ip.to_string(), detail.to_string()));
        }
    }
}
