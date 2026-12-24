//! 测试页的接线（5d 设计）。请求和判定在 `probe.rs`，这里记结果、拼文字。结果只在内存里。

use super::model::headline;
use super::{Link, act, ask, reload, sync};
use crate::engine::Status;
use crate::ipc::{Req, Resp};
use crate::probe::{self, Latency, Service, State as Unlock, Verdict};
use crate::store::Site;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);
/// 每个请求
const UNLOCK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Default, PartialEq, Debug)]
enum Cell<T> {
    #[default]
    Idle,
    Busy,
    Done(T),
}

#[derive(Default)]
struct Page {
    sites: Vec<Site>,
    /// 内核的混合端口
    port: u16,
    active: Option<String>,
    /// 换订阅加一：之前发出去的请求回来按它丢掉
    generation: u64,
    /// 按网址记：删掉再加个同名的，不能显示上一个网址的结果
    latency: HashMap<String, Cell<Latency>>,
    /// 顺序同 `Service::ALL`
    unlocks: [Cell<Verdict>; Service::ALL.len()],
    site_rows: Rc<VecModel<crate::SiteRow>>,
    unlock_rows: Rc<VecModel<crate::UnlockRow>>,
}

thread_local! {
    static PAGE: RefCell<Page> = RefCell::default();
}

impl Page {
    fn switch(&mut self, active: Option<String>) {
        if self.active != active {
            self.active = active;
            self.generation += 1;
            self.latency.clear();
            self.unlocks = Default::default();
        }
    }

    /// 标上“测试中”，返回要发请求的网址。空名 = 全部；正在测的跳过
    fn start_latency(&mut self, name: &str) -> Vec<String> {
        let mut urls = Vec::new();
        for site in self
            .sites
            .iter()
            .filter(|s| name.is_empty() || s.name == name)
        {
            let cell = self.latency.entry(site.url.clone()).or_default();
            if *cell != Cell::Busy {
                *cell = Cell::Busy;
                urls.push(site.url.clone());
            }
        }
        urls
    }

    fn finish_latency(&mut self, generation: u64, url: &str, result: Latency) {
        if generation == self.generation {
            self.latency.insert(url.into(), Cell::Done(result));
        }
    }

    /// 同上；`only` 是行号，负数 = 全部
    fn start_unlocks(&mut self, only: i32) -> Vec<(usize, Service)> {
        let mut jobs = Vec::new();
        for (i, (cell, service)) in self.unlocks.iter_mut().zip(Service::ALL).enumerate() {
            let wanted = usize::try_from(only).map_or(true, |o| o == i);
            if wanted && *cell != Cell::Busy {
                *cell = Cell::Busy;
                jobs.push((i, service));
            }
        }
        jobs
    }

    fn finish_unlock(&mut self, generation: u64, row: usize, verdict: Verdict) {
        if generation == self.generation {
            self.unlocks[row] = Cell::Done(verdict);
        }
    }
}

/// (文字, 颜色等级)，等级含义见 `Theme.level`
fn latency_text(c: &Cell<Latency>) -> (String, i32) {
    match c {
        Cell::Idle => ("—".into(), 0),
        Cell::Busy => (tr!("测试中…", "Testing…").into(), 0),
        // 含建连和握手，分档比节点测速宽
        Cell::Done(Latency::Ms(ms)) => (format!("{ms} ms"), if *ms < 1000 { 1 } else { 2 }),
        Cell::Done(Latency::Timeout) => (tr!("超时", "Timeout").into(), 3),
        Cell::Done(Latency::Failed) => (tr!("失败", "Failed").into(), 3),
    }
}

fn verdict_text(c: &Cell<Verdict>) -> (String, i32) {
    let v = match c {
        Cell::Idle => return ("—".into(), 0),
        Cell::Busy => return (tr!("检测中…", "Checking…").into(), 0),
        Cell::Done(v) => v,
    };
    let (text, level) = match v.state {
        Unlock::Yes => (tr!("可用", "Available"), 1),
        Unlock::OriginalsOnly => (tr!("仅自制剧", "Originals only"), 2),
        Unlock::No => (tr!("不可用", "Unavailable"), 3),
        // 和“不可用”分开颜色：这是没查出来
        Unlock::Failed => (tr!("检测失败", "Check failed"), 2),
    };
    match &v.region {
        Some(region) => (format!("{text} · {region}"), level),
        None => (text.into(), level),
    }
}

fn render(b: &crate::Bridge<'_>, p: &Page) {
    let idle = Cell::Idle;
    let sites = p.sites.iter().map(|s| {
        let cell = p.latency.get(&s.url).unwrap_or(&idle);
        let (result, level) = latency_text(cell);
        crate::SiteRow {
            name: s.name.as_str().into(),
            host: crate::subscription::host_of(&s.url).into(),
            result: result.into(),
            level,
            busy: *cell == Cell::Busy,
        }
    });
    sync(&p.site_rows, sites.collect());
    let unlocks = p.unlocks.iter().zip(Service::ALL).map(|(cell, service)| {
        let (result, level) = verdict_text(cell);
        crate::UnlockRow {
            name: service.name().into(),
            result: result.into(),
            level,
            busy: *cell == Cell::Busy,
        }
    });
    sync(&p.unlock_rows, unlocks.collect());
    let testing = |s: &Site| p.latency.get(&s.url) == Some(&Cell::Busy);
    b.set_sites_busy(p.sites.iter().any(testing));
    b.set_unlocks_busy(p.unlocks.contains(&Cell::Busy));
}

/// 每次取到状态快照时调用
pub fn status(w: &crate::MainWindow, st: &Status) {
    PAGE.with_borrow_mut(|p| {
        p.switch(st.active.clone());
        p.sites = st.test_sites.clone();
        p.port = st.mixed_port;
        render(&w.global::<crate::Bridge>(), p);
    });
}

/// 请求放后台线程，结果回 UI 线程记下
fn spawn<T: Send + 'static>(
    w: &slint::Weak<crate::MainWindow>,
    job: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut Page, T) + Send + 'static,
) {
    let w = w.clone();
    std::thread::spawn(move || {
        let result = job();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            PAGE.with_borrow_mut(|p| {
                done(p, result);
                render(&w.global::<crate::Bridge>(), p);
            });
        });
    });
}

fn test_sites(w: &slint::Weak<crate::MainWindow>, name: &str) {
    let Some(ui) = w.upgrade() else { return };
    let (urls, port, generation) = PAGE.with_borrow_mut(|p| {
        let urls = p.start_latency(name);
        render(&ui.global::<crate::Bridge>(), p);
        (urls, p.port, p.generation)
    });
    for url in urls {
        let target = url.clone();
        spawn(
            w,
            move || probe::latency(port, &target, TIMEOUT),
            move |p, result| p.finish_latency(generation, &url, result),
        );
    }
}

fn check_unlocks(w: &slint::Weak<crate::MainWindow>, only: i32) {
    let Some(ui) = w.upgrade() else { return };
    let (jobs, port, generation) = PAGE.with_borrow_mut(|p| {
        let jobs = p.start_unlocks(only);
        render(&ui.global::<crate::Bridge>(), p);
        (jobs, p.port, p.generation)
    });
    for (row, service) in jobs {
        spawn(
            w,
            move || {
                probe::check(
                    service,
                    &probe::fetcher(port, UNLOCK_TIMEOUT, probe::PAGE_LIMIT),
                )
            },
            move |p, verdict| p.finish_unlock(generation, row, verdict),
        );
    }
}

fn add(w: &slint::Weak<crate::MainWindow>, l: &Link, name: String, url: String) {
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::AddTestSite { name, url }, move |w, resp| {
        let message = match resp {
            Ok(Resp::Ok) => {
                let b = w.global::<crate::Bridge>();
                b.set_site_name("".into());
                b.set_site_url("".into());
                tr!("已添加", "Added").into()
            }
            Ok(_) => tr!("托盘返回了意外的内容", "Unexpected reply from the tray app").into(),
            // 填的内容留着，改了再加
            Err(e) => headline(&e),
        };
        reload(&wk, &link, Some(message));
    });
}

pub fn wire(w: &crate::MainWindow, l: &Link) {
    let b = w.global::<crate::Bridge>();
    PAGE.with_borrow(|p| {
        b.set_sites(ModelRc::from(p.site_rows.clone()));
        b.set_unlocks(ModelRc::from(p.unlock_rows.clone()));
        render(&b, p);
    });
    let wk = w.as_weak();
    b.on_test_site(move |name| test_sites(&wk, &name));
    let wk = w.as_weak();
    b.on_check_unlock(move |row| check_unlocks(&wk, row));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_add_site(move |name, url| add(&wk, &link, name.into(), url.into()));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_remove_site(move |name| {
        let req = Req::RemoveTestSite(name.into());
        act(&wk, &link, req, tr!("已删除", "Deleted"));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_texts() {
        use Cell::{Busy, Done, Idle};
        for (cell, want) in [
            (Idle, ("—", 0)),
            (Busy, ("测试中…", 0)),
            (Done(Latency::Ms(999)), ("999 ms", 1)),
            (Done(Latency::Ms(1000)), ("1000 ms", 2)),
            (Done(Latency::Timeout), ("超时", 3)),
            (Done(Latency::Failed), ("失败", 3)),
        ] {
            let (text, level) = latency_text(&cell);
            assert_eq!((text.as_str(), level), want, "{cell:?}");
        }
        let v = |state, region: Option<&str>| {
            Done(Verdict {
                state,
                region: region.map(Into::into),
            })
        };
        for (cell, want) in [
            (Idle, ("—", 0)),
            (Busy, ("检测中…", 0)),
            (v(Unlock::Yes, Some("CA")), ("可用 · CA", 1)),
            (v(Unlock::Yes, None), ("可用", 1)),
            (v(Unlock::OriginalsOnly, None), ("仅自制剧", 2)),
            (v(Unlock::No, Some("CN")), ("不可用 · CN", 3)),
            (v(Unlock::Failed, None), ("检测失败", 2)),
        ] {
            let (text, level) = verdict_text(&cell);
            assert_eq!((text.as_str(), level), want, "{cell:?}");
        }
    }

    #[test]
    fn results_belong_to_one_subscription() {
        let site = |name: &str, url: &str| Site {
            name: name.into(),
            url: url.into(),
        };
        let mut p = Page {
            sites: vec![site("a", "http://a"), site("b", "http://b")],
            ..Default::default()
        };
        // 在测的不重复发起
        assert_eq!(p.start_latency("a"), ["http://a"]);
        assert_eq!(p.start_latency(""), ["http://b"]);
        assert!(p.start_latency("").is_empty());
        assert_eq!(p.start_unlocks(1), [(1, Service::DisneyPlus)]);
        assert_eq!(p.start_unlocks(-1).len(), 11);
        let old = p.generation;
        p.finish_latency(old, "http://a", Latency::Ms(1));
        assert_eq!(p.latency["http://a"], Cell::Done(Latency::Ms(1)));
        // 换订阅：清掉，之前发出去的请求回来也不算数
        p.switch(Some("s2".into()));
        p.finish_latency(old, "http://b", Latency::Ms(2));
        p.finish_unlock(
            old,
            1,
            Verdict {
                state: Unlock::Yes,
                region: None,
            },
        );
        assert!(p.latency.is_empty());
        assert!(p.unlocks.iter().all(|c| *c == Cell::Idle));
        // 订阅没变就不清
        p.start_latency("a");
        p.switch(Some("s2".into()));
        assert_eq!(p.latency["http://a"], Cell::Busy);
    }
}
