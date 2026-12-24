//! 节点集与规则集（7a 设计 §1.6）：两种集共用一套接线和一个页面组件。解析是纯函数。
use super::model::relative_time;
use super::rules::grouped;
use super::{Link, STATE, live, reload, sync};
use crate::kernel::Api;
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

/// 内核给的更新时间 → 秒。认不出或早于 1970 年（从没更新成功过时内核给公元 1 年）为 None。
/// 不为一个时间格式引入日期库
fn rfc3339(s: &str) -> Option<u64> {
    let n = |s: &str, from: usize| s.get(from..from + 2)?.parse::<i64>().ok();
    let year = s.get(..4)?.parse::<i64>().ok()?;
    let (month, day) = (n(s, 5)?, n(s, 8)?);
    let secs = n(s, 11)? * 3600 + n(s, 14)? * 60 + n(s, 17)?;
    // 秒后面可能有小数，再后面是 `Z` 或 `±hh:mm`
    let zone = s
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let ahead = |z: &str| Some(n(z, 0)? * 3600 + n(z, 3)? * 60);
    let offset = match zone.split_at_checked(1)? {
        ("Z", _) => 0,
        ("+", z) => ahead(z)?,
        ("-", z) => -ahead(z)?,
        _ => return None,
    };
    // 把三月当一年的开头，闰日就落在年尾
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days =
        365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day
            - 719_469;
    u64::try_from(days * 86400 + secs - offset).ok()
}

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
        let updated = match set["updatedAt"].as_str().and_then(rfc3339) {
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
            reload(&w, &l, None); // 组里的节点变了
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
    fn rfc3339_cases() {
        for (s, want) in [
            ("1970-01-02T00:00:01Z", Some(86401)),
            ("2024-02-29T12:00:00Z", Some(1_709_208_000)),
            // mihomo 给本地时区，小数秒位数不定
            ("2026-12-24T14:06:10.123456-08:00", Some(1_798_149_970)),
            ("2026-12-25T03:36:10.1+05:30", Some(1_798_149_970)),
            ("0001-01-01T00:00:00Z", None),
            ("2026-12-24", None),
            ("2026-12-24T14:06:10", None),
            ("时间不对的一串文字", None),
            ("", None),
        ] {
            assert_eq!(rfc3339(s), want, "{s}");
        }
    }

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
