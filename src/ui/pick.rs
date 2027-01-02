//! 带搜索的下拉（`ui/pick.slint` 的 `PickBox`）：打开时按 `kind` 现算一张表，开着时只按输入的字筛。
use super::{STATE, State, model};
use crate::kernel::groups::{home_group, proxy_groups};
use crate::{Bridge, PickItem};
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

/// 不分大小写，包含即可
fn filter(all: &[PickItem], needle: &str) -> Vec<PickItem> {
    let needle = needle.to_lowercase();
    all.iter()
        .filter(|i| i.text.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

/// 连接页的出口：全部、直连，然后是当前订阅的全部节点
fn exit_items(proxies: &Value, chosen: &str) -> Vec<PickItem> {
    let (nodes, _) = model::exits(proxies);
    let item = |id: &str, text: &str| PickItem {
        id: id.into(),
        text: text.into(),
        on: id == chosen,
        ..Default::default()
    };
    [
        item("", tr!("全部出口", "All exits")),
        item("DIRECT", tr!("直连", "Direct")),
    ]
    .into_iter()
    .chain(nodes.iter().map(|n| item(n, n)))
    .collect()
}

/// 首页的组框：能手动选的组（GLOBAL 是全局模式的，不列），右边是它现在选的
fn group_items(s: &State) -> Vec<PickItem> {
    let chosen = home_group(&s.proxies, &s.mode, &s.home_group).unwrap_or_default();
    proxy_groups(&s.proxies)
        .into_iter()
        .filter(|g| g.manual && g.name != "GLOBAL")
        .map(|g| PickItem {
            on: g.name == chosen,
            id: g.name.as_str().into(),
            text: g.name.into(),
            note: g.now.into(),
            level: 0,
        })
        .collect()
}

/// 首页的节点框：首页那个组的成员，右边是延迟（成员是组的话是它现在选的）
fn node_items(s: &mut State) -> Vec<PickItem> {
    let chosen = home_group(&s.proxies, &s.mode, &s.home_group);
    s.listed_group = chosen.clone().unwrap_or_default();
    let groups = proxy_groups(&s.proxies);
    let Some(group) = groups
        .into_iter()
        .find(|g| Some(&g.name) == chosen.as_ref())
    else {
        return Vec::new();
    };
    group
        .all
        .into_iter()
        .map(|name| {
            let proxy = &s.proxies["proxies"][name.as_str()];
            let (note, level) = model::node_detail(proxy, s.delay_of(&name, proxy));
            PickItem {
                on: name == group.now,
                id: name.as_str().into(),
                text: name.into(),
                note: note.into(),
                level,
            }
        })
        .collect()
}

pub(super) fn wire(w: &crate::MainWindow) {
    let b = w.global::<Bridge>();
    let shown = Rc::new(VecModel::<PickItem>::default());
    // 打开时算出来的整张表，开着时后台刷新不换它：正要点的那行不能挪走
    let all = Rc::new(RefCell::new(Vec::new()));
    b.set_pick_items(ModelRc::from(shown.clone()));
    let (wk, list, whole) = (w.as_weak(), shown.clone(), all.clone());
    b.on_open_pick(move |kind| {
        let Some(w) = wk.upgrade() else { return };
        let b = w.global::<Bridge>();
        let items = match kind.as_str() {
            "exit" => STATE.with_borrow(|s| exit_items(&s.proxies, &b.get_conns_exit())),
            "group" => STATE.with_borrow(group_items),
            "node" => STATE.with_borrow_mut(node_items),
            _ => Vec::new(),
        };
        let at = items.iter().position(|i| i.on).unwrap_or(0);
        b.set_pick_at(at as i32);
        b.set_pick_filter("".into());
        list.set_vec(items.clone());
        *whole.borrow_mut() = items;
    });
    let wk = w.as_weak();
    b.on_filter_pick(move || {
        let Some(w) = wk.upgrade() else { return };
        let needle = w.global::<Bridge>().get_pick_filter();
        shown.set_vec(filter(&all.borrow(), &needle));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不分大小写，包含即可
    #[test]
    fn filter_cases() {
        let all = ["全部出口", "直连", "HK 01", "hk 02", "日本 01"].map(|text| crate::PickItem {
            text: text.into(),
            ..Default::default()
        });
        for (needle, want) in [
            ("", &["全部出口", "直连", "HK 01", "hk 02", "日本 01"][..]),
            ("hK", &["HK 01", "hk 02"]),
            ("01", &["HK 01", "日本 01"]),
            ("直", &["直连"]),
            ("美国", &[]),
        ] {
            let got: Vec<String> = filter(&all, needle)
                .into_iter()
                .map(|i| i.text.into())
                .collect();
            assert_eq!(got, want, "{needle}");
        }
    }
}
