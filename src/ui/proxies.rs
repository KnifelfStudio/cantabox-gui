//! 代理页：组和节点的行、测速。首页的当前节点也在这里算，两处看的是同一份 `State`。
use super::model::{self, Delay, arrange_nodes, keep_group, node_detail};
use super::notice::{self, Shown};
use super::{STATE, State, sync};
use crate::kernel::groups::{current_node, proxy_groups, set_of, testable};
use crate::kernel::{TEST_TIMEOUT_MS, test_url};
use slint::{ComponentHandle, Model};
use std::time::Instant;

/// 首页的当前节点和代理页整个按 `State` 重算一遍（测速结果回来、换组、定时刷新都走这里）
pub(super) fn render(b: &crate::Bridge<'_>, s: &mut State) {
    render_proxies(b, s);
    let (group, node) = current_node(&s.proxies, &s.mode).unwrap_or((String::new(), "—".into()));
    // 直连模式没有组，也就没有延迟可说
    let (delay, level) = if group.is_empty() {
        Default::default()
    } else {
        let proxy = &s.proxies["proxies"][node.as_str()];
        node_detail(proxy, s.delay_of(&node, proxy))
    };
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
        .map(|name| (name.clone(), delay(name), None))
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
                name: name.into(),
            }
        })
        .collect();
    b.set_group(s.group.as_str().into());
    b.set_group_manual(selected.is_some_and(|g| g.manual));
    b.set_testing(s.testing);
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

    /// 自动组里的节点选不了：点了说清由内核挑、去哪自己选。延迟文字还是单独测速，键盘只停在它上面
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
            s.open(1);
            for x in [440., 620.] {
                notice::clear(&s.w);
                s.click(x, 134.);
                let want = "“自动选择”是自动组，由内核挑节点；要自己选，点左边标着“手动”的组";
                assert_eq!((b.get_notice_kind(), &*b.get_notice()), (3, want), "{x}");
            }
            notice::clear(&s.w);
            s.click(711., 134.);
            assert_eq!(b.get_notice_kind(), 0, "点延迟不是选节点");
            s.back_and_enter(1);
            s.back_and_enter(1);
            assert_eq!(tested.take(), ["日本", "日本", "香港"]);
        });
    }
}
