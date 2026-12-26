//! 代理页：组和节点的行、测速。首页的当前节点也在这里算，两处看的是同一份 `State`。
use super::model::{self, Delay, arrange_nodes, keep_group, node_detail};
use super::notice::{self, Shown};
use super::{STATE, State, sync};
use crate::kernel::groups::{current_node, proxy_groups, set_of, testable};
use crate::kernel::{TEST_TIMEOUT_MS, test_url};
use slint::ComponentHandle;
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
        .map(|name| (name.clone(), delay(name)))
        .collect();
    arrange_nodes(&mut names, &b.get_nodes_filter(), &b.get_node_sort());
    let nodes = names
        .into_iter()
        .map(|(name, delay)| {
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
        })
        .collect();
    sync(&s.groups, groups);
    sync(&s.nodes, nodes);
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
