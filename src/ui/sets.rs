//! 节点集与规则集（7a 设计 §1.6）：两种集共用一套接线和一个页面组件。解析是纯函数。
use super::conns::unix_secs;
use super::model::relative_time;
use super::rules::grouped;
use super::{Link, STATE, live, notice, reload, sync};
use crate::kernel::Api;
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

/// 更新失败的原因。内核会带上整条地址，和订阅地址一样可能含口令，去掉
fn reason(e: &str) -> String {
    let cause = e.strip_prefix("Get \"").and_then(|r| r.split_once("\": "));
    cause.map_or(e, |(_, cause)| cause).into()
}

/// `providers` 是集名 → 内核给的那一项。没有集时 sing-box 的规则集给的是空数组
pub fn parse(providers: &Value, now: u64) -> Vec<crate::SetRow> {
    let sets = providers.as_object().into_iter().flatten();
    sets.map(|(name, set)| {
        let count = match set["ruleCount"].as_u64() {
            Some(n) => trf!("{} 条", "Entries: {}", grouped(n)),
            None => {
                let n = set["proxies"].as_array().map_or(0, Vec::len);
                trf!("{n} 个节点", "Nodes: {n}")
            }
        };
        // 从没更新成功过时内核给公元 1 年，解析出来是 None
        let updated = match set["updatedAt"].as_str().and_then(unix_secs) {
            Some(at) => relative_time(at, now),
            None => tr!("没有更新过", "Never updated").into(),
        };
        crate::SetRow {
            name: name.into(),
            detail: format!("{count} · {updated}").into(),
            ..Default::default()
        }
    })
    .collect()
}

pub fn now() -> u64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH);
    d.map_or(0, |d| d.as_secs())
}

/// 用内核接口里的名字区分两种集
pub const NODES: &str = "proxies";
pub const RULES: &str = "rules";

/// 一种集在界面上的状态，只在 UI 线程上用
#[derive(Default)]
struct Kind {
    rows: Rc<VecModel<crate::SetRow>>,
    /// 内核给的，不带下面两样
    list: Vec<crate::SetRow>,
    busy: HashSet<String>,
    errors: HashMap<String, String>,
}

impl Kind {
    fn render(&self) {
        let rows = self.list.iter().map(|r| crate::SetRow {
            busy: self.busy.contains(r.name.as_str()),
            error: self
                .errors
                .get(r.name.as_str())
                .cloned()
                .unwrap_or_default()
                .into(),
            ..r.clone()
        });
        sync(&self.rows, rows.collect());
    }
}

thread_local! {
    static SETS: RefCell<(Kind, Kind)> = RefCell::default();
}

fn with(kind: &str, f: impl FnOnce(&mut Kind)) {
    SETS.with_borrow_mut(|(nodes, rules)| {
        let k = if kind == NODES { nodes } else { rules };
        f(k);
        k.render();
    });
}

/// 换上内核刚给的列表
pub fn show(kind: &str, list: Vec<crate::SetRow>) {
    with(kind, |k| k.list = list);
}

/// 换订阅了：同名的集不是同一个
pub fn reset() {
    for kind in [NODES, RULES] {
        with(kind, |k| {
            k.busy.clear();
            k.errors.clear();
        });
    }
}

fn set_all_busy(b: &crate::Bridge<'_>, kind: &str, on: bool) {
    if kind == NODES {
        b.set_node_sets_busy(on);
    } else {
        b.set_rule_sets_busy(on);
    }
}

fn read(api: &Api, kind: &str) -> Vec<crate::SetRow> {
    let sets = if kind == NODES {
        api.nodes().map(|n| n.sets)
    } else {
        api.rule_providers().map(|mut v| v["providers"].take())
    };
    parse(&sets.unwrap_or_default(), now())
}

/// 逐个更新，`only` 为空就是全部
fn update(w: &slint::Weak<crate::MainWindow>, l: &Link, kind: &'static str, only: Option<String>) {
    let Some(ui) = w.upgrade() else { return };
    let Some((api, active)) = STATE.with_borrow(|s| Some((s.api.clone()?, s.active.clone())))
    else {
        return;
    };
    let all = only.is_none();
    let mut names = vec![];
    with(kind, |k| {
        let wanted = |name: &String| only.as_ref().is_none_or(|o| o == name);
        names = k.list.iter().map(|r| r.name.to_string()).collect();
        // 已经在更新的不重复发
        names.retain(|n| wanted(n) && k.busy.insert(n.clone()));
    });
    if names.is_empty() {
        return;
    }
    notice::clear(&ui);
    if all {
        set_all_busy(&ui.global::<crate::Bridge>(), kind, true);
    }
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        for name in names {
            let result = api.update_provider(kind, &name);
            let (list, active) = (read(&api, kind), active.clone());
            let _ = slint::invoke_from_event_loop(move || {
                if STATE.with_borrow(|s| s.active != active) {
                    return;
                }
                with(kind, |k| {
                    k.busy.remove(&name);
                    match result {
                        Ok(()) => k.errors.remove(&name),
                        Err(e) => k.errors.insert(name, reason(&e)),
                    };
                    k.list = list;
                });
            });
        }
        let ui = w.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = ui.upgrade() else { return };
            if all {
                set_all_busy(&w.global::<crate::Bridge>(), kind, false);
            }
            if kind == RULES {
                live::reload_rules(&w); // 规则页里的条数也变了
            }
        });
        if kind == NODES {
            reload(&w, &l, |_| ()); // 组里的节点变了
        }
    });
}

pub fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    SETS.with_borrow(|(nodes, rules)| {
        b.set_node_sets(ModelRc::from(nodes.rows.clone()));
        b.set_rule_sets(ModelRc::from(rules.rows.clone()));
    });
    let id = |kind: &str| if kind == NODES { NODES } else { RULES };
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_update_set(move |kind, name| update(&wk, &l, id(&kind), Some(name.into())));
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_update_sets(move |kind| update(&wk, &l, id(&kind), None));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_cases() {
        let now = 1_709_208_000 + 7200;
        let rows = |v| -> Vec<(String, String)> {
            let rows = parse(&v, now).into_iter();
            rows.map(|r| (r.name.into(), r.detail.into())).collect()
        };
        let nodes = json!({
            "机场": {"proxies": [{"name": "a"}, {"name": "b"}], "updatedAt": "2024-02-29T12:00:00Z"},
            "坏的": {"proxies": [], "updatedAt": "0001-01-01T00:00:00Z"},
        });
        assert_eq!(
            rows(nodes),
            [
                ("坏的".into(), "0 个节点 · 没有更新过".into()),
                ("机场".into(), "2 个节点 · 2 小时前更新".into()),
            ]
        );
        let rules = json!({"广告": {"ruleCount": 12345, "updatedAt": "2024-02-29T12:00:00Z"}});
        assert_eq!(
            rows(rules),
            [("广告".into(), "12,345 条 · 2 小时前更新".into())]
        );
        for empty in [json!({}), json!([]), Value::Null] {
            assert!(rows(empty).is_empty());
        }
    }

    /// 集的地址和订阅地址一样可能带口令，内核的报错里有整条
    #[test]
    fn reason_drops_the_address() {
        for (e, want) in [
            (
                "Get \"https://a.example.com/x?token=S\": context deadline exceeded",
                "context deadline exceeded",
            ),
            ("404 File not found", "404 File not found"),
        ] {
            assert_eq!(reason(e), want);
        }
    }
}
