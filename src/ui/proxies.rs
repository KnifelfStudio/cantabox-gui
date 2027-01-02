//! 代理页：组和节点的行、测速。首页的当前节点也在这里算，两处看的是同一份 `State`。
use super::model::{self, Delay, arrange_nodes, headline, keep_group, node_detail};
use super::notice::{self, Shown};
use super::{Link, STATE, State, ask, speed, sync, traffic};
use crate::config::SPEED_GROUP;
use crate::ipc::{Req, Resp};
use crate::kernel::groups::{home_group, leaf, proxy_groups, set_of, testable};
use crate::kernel::{Api, TEST_TIMEOUT_MS, test_url};
use slint::{ComponentHandle, Model};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Instant;

/// 一个节点的下载测速
#[derive(Clone, Copy, PartialEq, Debug)]
enum NodeSpeed {
    /// 现在的字节每秒，0 = 还没有数
    Testing(u64),
    Done(u64),
    Failed,
}

/// 测速结果和正在跑的那一轮。内核里只有一个测速组，同一时刻只能测一个节点。结果只在内存里
#[derive(Default)]
pub(super) struct Speeds {
    results: HashMap<String, NodeSpeed>,
    /// 正在跑的那一轮的停止标志
    run: Option<Arc<AtomicBool>>,
}

impl Speeds {
    /// 开始一轮；正在测的话是 None
    fn start(&mut self) -> Option<Arc<AtomicBool>> {
        if self.running() {
            return None;
        }
        let run: Arc<AtomicBool> = Arc::default();
        self.run = Some(run.clone());
        Some(run)
    }

    fn running(&self) -> bool {
        self.run.is_some()
    }

    fn current(&self, run: &Arc<AtomicBool>) -> bool {
        self.run.as_ref().is_some_and(|r| Arc::ptr_eq(r, run))
    }

    fn set(&mut self, run: &Arc<AtomicBool>, name: &str, now: NodeSpeed) {
        if self.current(run) {
            self.results.insert(name.into(), now);
        }
    }

    fn finish(&mut self, run: &Arc<AtomicBool>) {
        if self.current(run) {
            self.stop();
        }
    }

    /// 测完的留着，没测完的清掉
    fn stop(&mut self) {
        if let Some(run) = self.run.take() {
            run.store(true, Relaxed);
        }
        self.results
            .retain(|_, s| !matches!(s, NodeSpeed::Testing(_)));
    }

    pub(super) fn clear(&mut self) {
        self.stop();
        self.results.clear();
    }

    /// 排序用
    fn rate(&self, name: &str) -> Option<u64> {
        match self.results.get(name) {
            Some(NodeSpeed::Done(rate)) => Some(*rate),
            _ => None,
        }
    }

    fn text(&self, name: &str) -> String {
        match self.results.get(name) {
            None => String::new(),
            Some(NodeSpeed::Testing(0)) => "…".into(),
            Some(NodeSpeed::Testing(rate) | NodeSpeed::Done(rate)) => {
                let (value, unit) = traffic::speed(*rate);
                format!("{value} {unit}")
            }
            Some(NodeSpeed::Failed) => tr!("失败", "Failed").into(),
        }
    }
}

/// 首页节点框里写什么和它的延迟：(组, 节点, 延迟, 颜色等级)。组是空的 = 直连模式或没有可选的组，
/// 这时节点是说明文字
fn home_node(s: &State) -> (String, String, String, i32) {
    let Some(group) = home_group(&s.proxies, &s.mode, &s.home_group) else {
        let text = match s.mode.as_str() {
            "direct" => tr!("直连", "Direct"),
            _ => "—",
        };
        return (String::new(), text.into(), String::new(), 0);
    };
    let now = s.proxies["proxies"][group.as_str()]["now"]
        .as_str()
        .unwrap_or("");
    let last = leaf(&s.proxies, &group);
    let proxy = &s.proxies["proxies"][last.as_str()];
    let (delay, level) = node_detail(proxy, s.delay_of(&last, proxy));
    // 组里选着的是另一个组：光写叶子的话，点开列表里找不到它。节点在前，框窄时截掉的是组名
    let node = match now.is_empty() || now == last {
        true => last,
        false => format!("{last} · {now}"),
    };
    (group, node, delay, level)
}

/// 首页的当前节点和代理页整个按 `State` 重算一遍（测速结果回来、换组、定时刷新都走这里）
pub(super) fn render(b: &crate::Bridge<'_>, s: &mut State) {
    render_proxies(b, s);
    let (group, node, delay, level) = home_node(s);
    b.set_current_group(group.into());
    b.set_current_node(node.into());
    b.set_current_delay(delay.into());
    b.set_current_level(level);
    b.set_global_direct(model::global_direct(&s.proxies, &s.mode));
}

pub(super) fn render_proxies(b: &crate::Bridge<'_>, s: &mut State) {
    let groups = proxy_groups(&s.proxies);
    s.group = keep_group(&s.group, &groups);
    let selected = groups.iter().find(|g| g.name == s.group);
    let proxy = |name: &str| &s.proxies["proxies"][name];
    let delay = |name: &str| match proxy(name) {
        p if testable(p) => s.delay_of(name, p),
        _ => Delay::Unknown,
    };
    let mut names: Vec<_> = selected
        .into_iter()
        .flat_map(|g| &g.all)
        .map(|name| (name.clone(), delay(name), s.speeds.rate(name)))
        .collect();
    arrange_nodes(&mut names, &b.get_nodes_filter(), &b.get_node_sort());
    let nodes = names
        .into_iter()
        .map(|(name, delay, _)| {
            let (detail, level) = if s.testing_nodes.contains(&name) {
                ("…".into(), 0)
            } else {
                node_detail(proxy(&name), delay)
            };
            crate::Node {
                detail: detail.into(),
                level,
                current: selected.is_some_and(|g| g.now == name),
                testable: testable(proxy(&name)),
                speed: s.speeds.text(&name).into(),
                name: name.into(),
            }
        })
        .collect();
    b.set_group(s.group.as_str().into());
    b.set_group_manual(selected.is_some_and(|g| g.manual));
    b.set_testing(s.testing);
    b.set_speeding(s.speeds.running());
    let groups = groups
        .iter()
        .map(|g| crate::GroupRow {
            name: g.name.as_str().into(),
            detail: format!(
                "{} · {}",
                if g.manual {
                    tr!("手动", "Manual")
                } else {
                    tr!("自动", "Auto")
                },
                g.now
            )
            .into(),
            icon: s.icons.get(&g.icon),
        })
        .collect();
    sync(&s.groups, groups);
    sync(&s.nodes, nodes);
}

/// 下载来的图标补到已经画着的行上
pub(super) fn show_icons(s: &mut State) {
    for (i, g) in proxy_groups(&s.proxies).iter().enumerate() {
        if let Some(mut row) = s.groups.row_data(i)
            && row.name == g.name.as_str()
        {
            row.icon = s.icons.get(&g.icon);
            s.groups.set_row_data(i, row);
        }
    }
}

/// 整组测速放后台线程，结果按节点名记下
pub(super) fn test_group(w: &slint::Weak<crate::MainWindow>) {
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
        render(&ui.global::<crate::Bridge>(), s);
        Some((api, g, s.active.clone(), test_url(&s.test_url)))
    });
    let Some((api, group, active, url)) = job else {
        return;
    };
    let id = notice::begin(&ui, tr!("正在测速…", "Testing delays…"));
    let w = w.clone();
    std::thread::spawn(move || {
        let result = api.group_delay(&group.name, &url, TEST_TIMEOUT_MS);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            let failed = STATE.with_borrow_mut(|s| {
                s.testing = false;
                let mut failed = None;
                match result {
                    // 测的过程中换了订阅就丢掉：同名节点不是同一个
                    Ok(map) if s.active == active => {
                        for name in group.all {
                            let d = map.get(&name).map_or(Delay::Timeout, |ms| Delay::Ms(*ms));
                            s.delays.insert(name, (d, Instant::now()));
                        }
                    }
                    Ok(_) => {}
                    Err(e) => failed = Some(test_failed(&e)),
                }
                render(&b, s);
                failed
            });
            notice::end(&w, id, failed);
        });
    });
}

fn test_failed(e: &str) -> Shown {
    Shown::error(trf!("测速失败：{e}", "Delay test failed: {e}"))
}

/// 只测一个节点，不改选中的
pub(super) fn test_node(w: &slint::Weak<crate::MainWindow>, name: String) {
    let Some(ui) = w.upgrade() else { return };
    let job = STATE.with_borrow_mut(|s| {
        let api = s.api.clone()?;
        if !s.testing_nodes.insert(name.clone()) {
            return None;
        }
        let set = set_of(&s.proxies["proxies"][name.as_str()]).map(str::to_string);
        render(&ui.global::<crate::Bridge>(), s);
        Some((api, set, s.active.clone(), test_url(&s.test_url)))
    });
    let Some((api, set, active, url)) = job else {
        return;
    };
    let id = notice::begin(&ui, tr!("正在测速…", "Testing delays…"));
    let w = w.clone();
    std::thread::spawn(move || {
        let result = api.node_delay(set.as_deref(), &name, &url, TEST_TIMEOUT_MS);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = w.upgrade() else { return };
            let b = w.global::<crate::Bridge>();
            let failed = STATE.with_borrow_mut(|s| {
                // 测的过程中换了订阅就丢掉：同名节点不是同一个
                if s.active != active {
                    return None;
                }
                s.testing_nodes.remove(&name);
                let mut failed = None;
                match result {
                    Ok(ms) => {
                        let d = ms.map_or(Delay::Timeout, Delay::Ms);
                        s.delays.insert(name, (d, Instant::now()));
                    }
                    Err(e) => failed = Some(test_failed(&e)),
                }
                render(&b, s);
                failed
            });
            notice::end(&w, id, failed);
        });
    });
}

/// 代理页选中的组里能测速的节点，挨个测下载
pub(super) fn test_group_speed(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let names = STATE.with_borrow(|s| {
        let groups = proxy_groups(&s.proxies);
        let group = groups.into_iter().find(|g| g.name == s.group);
        let all = group.map(|g| g.all).unwrap_or_default();
        all.into_iter()
            .filter(|n| testable(&s.proxies["proxies"][n.as_str()]))
            .collect()
    });
    test_speed(w, l, names);
}

pub(super) fn test_node_speed(w: &slint::Weak<crate::MainWindow>, l: &Link, name: String) {
    test_speed(w, l, vec![name]);
}

pub(super) fn stop_node_speed(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    STATE.with_borrow_mut(|s| {
        s.speeds.stop();
        render_proxies(&ui.global::<crate::Bridge>(), s);
    });
}

/// 先向托盘问测速入口的端口，再起一个线程挨个测
fn test_speed(w: &slint::Weak<crate::MainWindow>, l: &Link, names: Vec<String>) {
    let Some(ui) = w.upgrade() else { return };
    if names.is_empty() {
        let note = tr!("这个组里没有能测速的节点", "This group has no node to test");
        return notice::show(&ui, Shown::info(note.to_string()));
    }
    let started = STATE.with_borrow_mut(|s| {
        let api = s.api.clone()?;
        let run = s.speeds.start();
        render_proxies(&ui.global::<crate::Bridge>(), s);
        Some((api, run))
    });
    let Some((api, run)) = started else { return };
    let Some(run) = run else {
        let note = tr!(
            "正在测速，测完或停止后再试",
            "A speed test is running. Try again when it finishes or after stopping it"
        );
        return notice::show(&ui, Shown::info(note.to_string()));
    };
    let wk = w.clone();
    ask(w, l, Req::SpeedPort, move |w, resp| match resp {
        Ok(Resp::Port(port)) => measure_each(wk, api, port, names, run),
        other => {
            let e = other.err().unwrap_or_default();
            end_run(w, &run, &e);
        }
    });
}

/// 收掉这一轮；`error` 非空就说出来。已经停掉的那一轮什么都不做
fn end_run(w: &crate::MainWindow, run: &Arc<AtomicBool>, error: &str) {
    let current = STATE.with_borrow_mut(|s| {
        let current = s.speeds.current(run);
        s.speeds.finish(run);
        render_proxies(&w.global::<crate::Bridge>(), s);
        current
    });
    if current && !error.is_empty() {
        let e = headline(error);
        notice::show(
            w,
            Shown::error(trf!("下载测速失败：{e}", "Download test failed: {e}")),
        );
    }
}

fn measure_each(
    w: slint::Weak<crate::MainWindow>,
    api: Api,
    port: u16,
    names: Vec<String>,
    run: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let post = |name: &str, now: NodeSpeed| {
            let (w, run, name) = (w.clone(), run.clone(), name.to_string());
            let _ = slint::invoke_from_event_loop(move || {
                let Some(w) = w.upgrade() else { return };
                STATE.with_borrow_mut(|s| {
                    s.speeds.set(&run, &name, now);
                    render_proxies(&w.global::<crate::Bridge>(), s);
                });
            });
        };
        let mut error = String::new();
        for name in &names {
            if run.load(Relaxed) {
                break;
            }
            post(name, NodeSpeed::Testing(0));
            // 切不过去多半是内核停了或换了：剩下的也测不成，整轮停下
            if let Err(e) = api.select(SPEED_GROUP, name) {
                error = e;
                break;
            }
            let mut live = |rate| post(name, NodeSpeed::Testing(rate));
            let got = speed::measure(port, speed::BASE, speed::LIMITS, &run, &mut live);
            if run.load(Relaxed) {
                break;
            }
            post(name, got.map_or(NodeSpeed::Failed, NodeSpeed::Done));
        }
        let run = run.clone();
        let _ = w.upgrade_in_event_loop(move |w| end_run(&w, &run, &error));
    });
}

/// 自动组里的节点点了不会切，得说为什么
pub(super) fn explain_auto(w: &slint::Weak<crate::MainWindow>) {
    let Some(ui) = w.upgrade() else { return };
    let note =
        STATE.with_borrow(|s| model::auto_note(&s.group, &proxy_groups(&s.proxies), &s.mode));
    notice::show(&ui, Shown::info(note));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{auto_group, on_screen};
    use slint::ModelRc;
    use slint::platform::Key;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// 窗口宽了一行多放几个，窄了也有两个；点哪个就是哪个
    #[test]
    fn wide_windows_get_more_columns() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            b.set_running(true);
            let names = ["甲", "乙", "丙", "丁", "戊"];
            STATE.with_borrow_mut(|s| {
                s.mode = "rule".into();
                s.proxies = serde_json::json!({"proxies": {
                    "GLOBAL": {"type": "Selector", "now": "PROXY", "all": ["PROXY"]},
                    "PROXY": {"type": "Selector", "now": "甲", "all": names},
                }});
                b.set_nodes(ModelRc::from(s.nodes.clone()));
                render(&b, s);
            });
            let picked = Rc::new(RefCell::new(String::new()));
            let log = picked.clone();
            b.on_select_node(move |name| *log.borrow_mut() = name.into());
            let pick = |x, y| {
                s.click(x, y);
                picked.take()
            };
            s.open(1);
            // 列表从 393 开始，每行高 52
            assert_eq!([pick(410., 134.), pick(590., 134.)], ["甲", "乙"]);
            assert_eq!([pick(410., 186.), pick(590., 186.)], ["丙", "丁"]);
            assert_eq!([pick(410., 238.), pick(590., 238.)], ["戊", ""]);
            s.w.window().set_size(slint::PhysicalSize::new(1700, 520));
            s.settle();
            let row = |y| [410., 740., 1060., 1390.].map(|x| pick(x, y));
            assert_eq!(row(134.), ["甲", "乙", "丙", "丁"]);
            assert_eq!(row(186.), ["戊", "", "", ""]);
            // 定时刷新换了延迟：焦点还在原来那个上
            s.press(Key::Backtab);
            STATE.with_borrow_mut(|s| {
                let node = serde_json::json!({"type": "Vless", "history": [{"delay": 88}]});
                s.proxies["proxies"]["甲"] = node;
                render(&b, s);
            });
            s.settle();
            s.enter();
            assert_eq!(picked.take(), "戊");
        });
    }

    /// 首页和代理页各记各的组；换订阅两个都清。组里选着自动组时写明它现在走哪个节点
    #[test]
    fn home_keeps_its_own_group() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            crate::ui::wire_home(&s.w, &crate::ui::tests::nobody());
            let proxies = serde_json::json!({"proxies": {
                "GLOBAL": {"type": "Selector", "now": "PROXY", "all": ["PROXY", "视频", "自动选择"]},
                "PROXY": {"type": "Selector", "now": "自动选择", "all": ["自动选择", "日本"]},
                "视频": {"type": "Selector", "now": "日本", "all": ["日本"]},
                "自动选择": {"type": "URLTest", "now": "香港", "all": ["香港"]},
                "香港": {"type": "Vless", "history": [{"delay": 88}]},
                "日本": {"type": "Vless", "history": [{"delay": 99}]},
            }});
            STATE.with_borrow_mut(|s| {
                s.mode = "rule".into();
                s.proxies = proxies.clone();
                render(&b, s);
            });
            let home = || {
                let node = b.get_current_node().to_string();
                (
                    b.get_current_group().to_string(),
                    node,
                    b.get_current_delay().to_string(),
                )
            };
            let shows = |g: &str, n: &str, d: &str| (g.to_string(), n.to_string(), d.to_string());
            assert_eq!(home(), shows("PROXY", "香港 · 自动选择", "88 ms"));
            b.invoke_pick_home_group("视频".into());
            assert_eq!(home(), shows("视频", "日本", "99 ms"));
            assert_eq!(b.get_group(), "PROXY", "代理页的组跟着换了");
            b.invoke_pick_home_group("PROXY".into());
            STATE.with_borrow_mut(|s| {
                s.group = "视频".into();
                render(&b, s);
            });
            assert_eq!(b.get_group(), "视频");
            assert_eq!(home().0, "PROXY", "首页的组跟着换了");
            b.invoke_pick_home_group("视频".into());

            let mut status = crate::ui::subs::tests::Tray::new().status();
            status.lang = "zh".into();
            status.active = Some("另一份".into());
            let snapshot = crate::ui::Snapshot {
                status,
                subs: vec![],
                proxies,
                read_at: Instant::now(),
                sets: vec![],
                lan: Default::default(),
                nics: Default::default(),
                backups: vec![],
            };
            crate::ui::apply(&s.w, Ok(snapshot));
            assert_eq!(home().0, "PROXY", "换了订阅，首页还停在挑过的组");
            assert_eq!(b.get_group(), "PROXY");
        });
    }

    /// 内核里只有一个测速组，同一时刻只能测一轮；停下后没测完的清掉，那一轮迟到的结果不要
    #[test]
    fn one_speed_run_at_a_time() {
        use NodeSpeed::{Done, Failed, Testing};
        let mut s = Speeds::default();
        let run = s.start().unwrap();
        assert!(s.start().is_none(), "测着时再开始无效");
        s.set(&run, "甲", Done(5 << 20));
        s.set(&run, "乙", Testing(0));
        assert_eq!(
            (s.text("甲"), s.text("乙")),
            ("5.0 MB/s".into(), "…".into())
        );
        s.set(&run, "乙", Testing(2048));
        // 排序只认测完的：边测边动的数会让卡片跳来跳去
        assert_eq!((s.rate("甲"), s.rate("乙")), (Some(5 << 20), None));
        s.stop();
        assert!(run.load(Relaxed) && !s.running());
        assert_eq!(
            (s.text("甲"), s.text("乙")),
            ("5.0 MB/s".into(), String::new())
        );
        s.set(&run, "乙", Done(1));
        assert_eq!(s.text("乙"), "", "停掉的那一轮");
        let next = s.start().unwrap();
        s.set(&run, "丙", Failed);
        s.finish(&run);
        assert!(s.running(), "旧的一轮收尾不算数");
        s.set(&next, "丙", Failed);
        s.finish(&next);
        assert!(!s.running());
        assert_eq!(s.text("丙"), "失败");
        s.clear();
        assert_eq!((s.text("甲"), s.text("丙")), (String::new(), String::new()));
    }

    /// 纯品红的图，界面自己没有这个颜色
    const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"8\" height=\"8\">\
        <path d=\"M0 0h8v8H0z\" fill=\"#ff00ff\"/></svg>";
    const SVG_B64: &str = "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSI4IiBoZWlnaHQ9IjgiPjxwYXRoIGQ9Ik0wIDBoOHY4SDB6IiBmaWxsPSIjZmYwMGZmIi8+PC9zdmc+";
    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAEUlEQVR42mP4z/AfjhiI4wAAPSEf4aXOOfwAAAAASUVORK5CYII=";
    /// 2048×16：宽超过上限
    const WIDE_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAACAAAAAAQCAIAAAAN/AibAAAAlElEQVR42u3ZMQ0AAAzDsPIn3ZHoNVkygrxJUwAAAAAA4JlIAAAAAAAABgAAAAAAAGAAAAAAAAAABgAAAAAAAGAAAAAAAAAABgAAAAAAABgAAAAAAACAAQAAAAAAABgAAAAAAACAAQAAAAAAABgAAAAAAABgAKgAAAAAAAAGAAAAAAAAYAAAAAAAAAAGAAAAAAAAsHBf0Q7ykbU+EwAAAABJRU5ErkJggg==";

    /// 只有一个组、带着这个 `icon` 时代理页的样子
    fn with_icon(s: &crate::ui::tests::Screen, icon: &str) {
        let b = s.w.global::<crate::Bridge>();
        b.set_running(true);
        STATE.with_borrow_mut(|state| {
            state.mode = "rule".into();
            state.proxies = serde_json::json!({"proxies": {
                "GLOBAL": {"type": "Selector", "now": "PROXY", "all": ["PROXY"]},
                "PROXY": {"type": "Selector", "now": "甲", "all": ["甲"], "icon": icon},
            }});
            b.set_groups(ModelRc::from(state.groups.clone()));
            b.set_nodes(ModelRc::from(state.nodes.clone()));
            render(&b, state);
        });
        s.open(1);
    }

    fn painted(s: &crate::ui::tests::Screen) -> bool {
        s.shot().chunks(4).any(|p| p[..3] == [255, 0, 255])
    }

    /// 订阅给策略组写的 `icon` 画在组名旁边。认不出、太大、想读本机文件的不画
    #[test]
    fn group_icons_are_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("local.svg");
        std::fs::write(&file, SVG).unwrap();
        let file = file.display();
        let svg = |body: &str| {
            format!(
                "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>{body}</svg>"
            )
        };
        for (what, icon, want) in [
            ("没配", String::new(), false),
            (
                "SVG base64",
                format!("data:image/svg+xml;base64,{SVG_B64}"),
                true,
            ),
            ("SVG 原文", format!("data:image/svg+xml,{SVG}"), true),
            (
                "SVG 百分号编码",
                format!(
                    "data:image/svg+xml,{}",
                    SVG.replace('<', "%3C").replace('#', "%23")
                ),
                true,
            ),
            ("PNG", format!("data:image/png;base64,{PNG_B64}"), true),
            (
                "尺寸超限",
                format!("data:image/png;base64,{WIDE_PNG_B64}"),
                false,
            ),
            ("不是图", "data:image/png;base64,aGVsbG8=".into(), false),
            ("不认识的写法", "just text".into(), false),
            ("本机文件的网址", format!("file://{file}"), false),
            (
                "SVG 引用本机文件",
                svg(&format!("<image href='{file}' width='8' height='8'/>")),
                false,
            ),
            (
                "SVG 滤镜引用本机文件",
                svg(&format!(
                    "<filter id='f' x='0' y='0' width='1' height='1'><feImage href='{file}'/></filter>\
                     <rect width='8' height='8' filter='url(#f)'/>"
                )),
                false,
            ),
        ] {
            let got = on_screen(move |s| {
                with_icon(s, &icon);
                painted(s)
            });
            assert_eq!(got, want, "{what}");
        }
    }

    /// 网址写的图标经混合端口下载一次，以后读盘上的；下载不成、太大的不画也不存
    #[test]
    fn url_icons_are_downloaded_once() {
        use crate::ui::probe::tests::{answer, proxy};
        let (port, seen) = proxy(|req| {
            let status = match req.contains("GET /gone ") {
                true => "404 Not Found",
                false => "200 OK",
            };
            let padding = match req.contains("GET /big ") {
                true => " ".repeat(600 << 10),
                false => String::new(),
            };
            answer(status, "", &format!("{SVG}{padding}"))
        });
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("icons");
        let stored = || std::fs::read_dir(&cache).map_or(0, |d| d.count());
        let open = |path: &'static str, want: bool| {
            let cache = cache.clone();
            on_screen(move |s| {
                STATE.with_borrow_mut(|state| {
                    (state.icons.port, state.icons.dir) = (port, Some(cache));
                });
                with_icon(s, &format!("http://a.invalid/{path}"));
                assert!(!painted(s), "还没下完");
                s.one_job();
                s.settle();
                assert_eq!(painted(s), want, "{path}");
            });
        };
        open("gone", false);
        open("big", false);
        assert_eq!(stored(), 0);
        open("i.svg", true);
        assert_eq!(stored(), 1);
        open("i.svg", true);
        let requests = std::iter::from_fn(|| seen.try_recv().ok());
        assert_eq!(requests.filter(|r| r.contains("GET /i.svg ")).count(), 1);
    }

    /// 自动组里的节点选不了：点了说清由内核挑、去哪自己选。延迟文字还是单独测速，下面是下载测速，
    /// 键盘只停在这两个上面
    #[test]
    fn an_auto_group_says_who_picks() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            auto_group(&b);
            let wk = s.w.as_weak();
            b.on_explain_auto(move || explain_auto(&wk));
            b.on_select_node(|name| panic!("去切了 {name}"));
            let tested = Rc::new(RefCell::new(Vec::<String>::new()));
            let log = tested.clone();
            b.on_test_node(move |name| log.borrow_mut().push(name.into()));
            let log = tested.clone();
            b.on_test_node_speed(move |name| log.borrow_mut().push(format!("下载 {name}")));
            s.open(1);
            for x in [440., 620.] {
                notice::clear(&s.w);
                s.click(x, 134.);
                let want = "“自动选择”自动选节点；要自己选，点左侧“手动”的组";
                assert_eq!((b.get_notice_kind(), &*b.get_notice()), (3, want), "{x}");
            }
            notice::clear(&s.w);
            s.click(711., 124.);
            s.click(711., 144.);
            assert_eq!(b.get_notice_kind(), 0, "点延迟、点网速都不是选节点");
            assert_eq!(tested.take(), ["日本", "下载 日本"]);
            s.back_and_enter(1);
            s.back_and_enter(1);
            assert_eq!(tested.take(), ["下载 日本", "日本"]);
        });
    }
}
