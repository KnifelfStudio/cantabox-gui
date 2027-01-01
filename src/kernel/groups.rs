//! 从内核的 `/proxies` 应答里读策略组和节点，纯函数。引擎、托盘菜单、窗口共用。
use crate::config::SPEED_GROUP;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    /// 能不能手动选节点
    pub manual: bool,
    pub now: String,
    pub all: Vec<String>,
    /// 配置里给组写的图标，原样（`data:` 或网址），没写是空。sing-box 没有
    pub icon: String,
}

/// 顺序跟 GLOBAL 组里的列表一致（即配置文件里的顺序）。GLOBAL 只有能手动选时才列（mihomo），排最后
pub fn proxy_groups(v: &Value) -> Vec<Group> {
    let Some(all) = v.get("proxies").and_then(|p| p.as_object()) else {
        return vec![];
    };
    let group = |name: &str| {
        let g = all.get(name)?;
        let manual = match g["type"].as_str()? {
            "Selector" => true,
            "URLTest" | "Fallback" | "LoadBalance" => false,
            _ => return None,
        };
        let members = g["all"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .filter(|n| *n != SPEED_GROUP)
            .map(String::from)
            .collect();
        Some(Group {
            name: name.into(),
            manual,
            now: g["now"].as_str().unwrap_or("").into(),
            all: members,
            icon: g["icon"].as_str().unwrap_or("").into(),
        })
    };
    let mut out: Vec<Group> = all
        .get("GLOBAL")
        .and_then(|g| g["all"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .filter(|n| *n != "GLOBAL" && *n != SPEED_GROUP)
        .filter_map(group)
        .collect();
    out.extend(group("GLOBAL").filter(|g| g.manual));
    out
}

/// (组名, 节点名)。规则模式取第一个手动组，全局模式走 GLOBAL，沿 `now` 走到叶子（限 16 层防环）。
/// sing-box 的 GLOBAL 是合成的，全局模式实际走哪由 clash_mode 规则定，这种按规则模式显示
pub fn current_node(v: &Value, mode: &str) -> Option<(String, String)> {
    let groups = proxy_groups(v);
    let start = match mode {
        "direct" => return Some((String::new(), tr!("直连", "Direct").into())),
        // GLOBAL 只有能手动选时才在列表里
        "global" if groups.iter().any(|g| g.name == "GLOBAL") => "GLOBAL".to_string(),
        _ => {
            groups
                .into_iter()
                .find(|g| g.manual && g.name != "GLOBAL")?
                .name
        }
    };
    let mut cur = start.clone();
    for _ in 0..16 {
        match v["proxies"][cur.as_str()]["now"].as_str() {
            Some(n) if !n.is_empty() => cur = n.into(),
            _ => break,
        }
    }
    Some((start, cur))
}

/// 能单独测速的节点，也就是界面上显示延迟的那些（`ui::model::node_detail`）
pub fn testable(proxy: &Value) -> bool {
    proxy["now"].as_str().is_none_or(str::is_empty)
        && !matches!(
            proxy["type"].as_str(),
            None | Some("Direct" | "Reject" | "RejectDrop")
        )
}

/// 节点所在的节点集；不在集里的为 None
pub fn set_of(proxy: &Value) -> Option<&str> {
    proxy["provider-name"].as_str().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    /// 节点测速的组是我们塞进去的：不列出来，别的组（全局模式的 GLOBAL）里也看不到它
    #[test]
    fn speed_group_is_hidden() {
        let m = v(r#"{"proxies":{
          "CANTABOX-SPEEDTEST":{"type":"Selector","now":"a","all":["a"]},
          "a":{"type":"Socks5"},
          "GLOBAL":{"type":"Selector","now":"a","all":["CANTABOX-SPEEDTEST","a"]}}}"#);
        let g = proxy_groups(&m);
        assert_eq!(g.len(), 1);
        assert_eq!(
            (g[0].name.as_str(), &g[0].all[..]),
            ("GLOBAL", &["a".to_string()][..])
        );
    }

    #[test]
    fn proxy_groups_order_and_kinds() {
        let m = v(r#"{"proxies":{
          "Z组":{"type":"Selector","now":"b","all":["a","b"]},
          "A组":{"type":"Selector","now":"x","all":["x"]},
          "自动":{"type":"URLTest","now":"a","all":["a","b"]},
          "a":{"type":"Direct"},
          "GLOBAL":{"type":"Selector","now":"Z组","all":["Z组","A组","自动","a"]}}}"#);
        let g = proxy_groups(&m);
        assert_eq!(
            g.iter()
                .map(|g| (g.name.as_str(), g.manual))
                .collect::<Vec<_>>(),
            [
                ("Z组", true),
                ("A组", true),
                ("自动", false),
                ("GLOBAL", true)
            ]
        );
        assert_eq!((g[0].now.as_str(), g[0].all.len()), ("b", 2));
        // sing-box 的 GLOBAL 是合成的 Fallback，不列
        let sb = v(
            r#"{"proxies":{"P":{"type":"Selector","now":"d","all":["d"]},
          "GLOBAL":{"type":"Fallback","now":"P","all":["P"]}}}"#,
        );
        assert_eq!(proxy_groups(&sb).len(), 1);
        assert!(proxy_groups(&Value::Null).is_empty());
    }

    #[test]
    fn testable_cases() {
        for (json, want) in [
            (r#"{"type":"Socks5"}"#, true),
            (r#"{"type":"Socks5","now":""}"#, true),
            // 卡片上显示的不是延迟：测了也没地方看
            (r#"{"type":"URLTest","now":"hk"}"#, false),
            (r#"{"type":"Direct"}"#, false),
            (r#"{"type":"RejectDrop"}"#, false),
            // 组里有、内核没给的（比如节点集刚换过）
            ("null", false),
        ] {
            assert_eq!(testable(&v(json)), want, "{json}");
        }
    }

    #[test]
    fn current_node_follows_now() {
        let m = v(r#"{"proxies":{
          "P":{"type":"Selector","now":"自动","all":["自动"]},
          "自动":{"type":"URLTest","now":"hk","all":["hk"]},
          "hk":{"type":"Socks5"},
          "GLOBAL":{"type":"Selector","now":"hk","all":["P","自动","hk"]}}}"#);
        let c = |mode| current_node(&m, mode).map(|(g, n)| format!("{g}/{n}"));
        assert_eq!(c("rule"), Some("P/hk".into()));
        assert_eq!(c("global"), Some("GLOBAL/hk".into()));
        assert_eq!(c("direct"), Some("/直连".into()));
        assert_eq!(current_node(&Value::Null, "rule"), None);
        assert_eq!(current_node(&Value::Null, "global"), None);
        // 组指向自己也要能结束
        let ring = v(
            r#"{"proxies":{"环":{"type":"Selector","now":"环","all":["环"]},
          "GLOBAL":{"type":"Selector","now":"环","all":["环"]}}}"#,
        );
        assert_eq!(
            current_node(&ring, "rule"),
            Some(("环".into(), "环".into()))
        );
    }

    /// sing-box 合成的 GLOBAL 反映不了全局模式的实际出站，按规则模式显示
    #[test]
    fn current_node_ignores_a_synthetic_global() {
        let sb = v(
            r#"{"proxies":{"P":{"type":"Selector","now":"d","all":["d"]},
          "GLOBAL":{"type":"Fallback","now":"x","all":["P"]}}}"#,
        );
        assert_eq!(current_node(&sb, "global"), Some(("P".into(), "d".into())));
    }
}
