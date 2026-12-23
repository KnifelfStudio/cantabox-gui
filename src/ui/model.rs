//! 界面要用的判断，全是纯函数：`.slint` 只管画，结论在这里得出。
use serde_json::Value;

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

pub fn format_usage(used: Option<u64>, total: Option<u64>, expire: Option<u64>) -> String {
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

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    /// 能不能手动选节点
    pub manual: bool,
    pub now: String,
    pub all: Vec<String>,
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
            .filter_map(|x| x.as_str().map(String::from))
            .collect();
        Some(Group {
            name: name.into(),
            manual,
            now: g["now"].as_str().unwrap_or("").into(),
            all: members,
        })
    };
    let mut out: Vec<Group> = all
        .get("GLOBAL")
        .and_then(|g| g["all"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .filter(|n| *n != "GLOBAL")
        .filter_map(group)
        .collect();
    out.extend(group("GLOBAL").filter(|g| g.manual));
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Delay {
    Unknown,
    Timeout,
    Ms(u32),
}

/// 页面初次加载时看内核历史：mihomo 失败记 0；sing-box 失败清空，只能显示“未测”
pub fn delay_from_history(proxy: &Value) -> Delay {
    match proxy["history"]
        .as_array()
        .and_then(|h| h.last())
        .and_then(|e| e["delay"].as_u64())
    {
        None => Delay::Unknown,
        Some(0) => Delay::Timeout,
        Some(ms) => Delay::Ms(ms as u32),
    }
}

/// (文字, 颜色等级)，等级含义见 `Theme.level`
pub fn delay_label(d: Delay) -> (String, i32) {
    match d {
        Delay::Unknown => ("未测".into(), 0),
        Delay::Timeout => ("超时".into(), 3),
        Delay::Ms(ms) => (format!("{ms} ms"), if ms <= 200 { 1 } else { 2 }),
    }
}

/// 节点卡片右侧的文字：组显示它当前选的，直连和拒绝不测速，其余显示延迟
pub fn node_detail(proxy: &Value, delay: Delay) -> (String, i32) {
    if let Some(now) = proxy["now"].as_str().filter(|n| !n.is_empty()) {
        return (now.into(), 0);
    }
    match proxy["type"].as_str() {
        Some("Direct") => ("直连".into(), 0),
        Some("Reject" | "RejectDrop") => ("拒绝".into(), 0),
        _ => delay_label(delay),
    }
}

/// 订阅类型：（存盘用的名字, 界面上的名字）；下拉框的选项在 .slint 里
pub const KINDS: [(&str, &str); 3] = [
    ("mihomo", "mihomo"),
    ("singbox", "sing-box"),
    ("cantabox", "CantaBox"),
];

pub fn kind_label(kind: &str) -> &'static str {
    KINDS.iter().find(|k| k.0 == kind).map_or("mihomo", |k| k.1)
}

/// 订阅上次更新时间的说法；0 = 没更新过
pub fn relative_time(updated_at: u64, now: u64) -> String {
    if updated_at == 0 {
        return String::new();
    }
    match now.saturating_sub(updated_at) {
        0..60 => "刚刚更新".into(),
        d @ 60..3600 => format!("{} 分钟前更新", d / 60),
        d @ 3600..86400 => format!("{} 小时前更新", d / 3600),
        d => format!("{} 天前更新", d / 86400),
    }
}

/// 用量条长度（0–1）；没有总量时 -1，界面不画条
pub fn used_ratio(used: Option<u64>, total: Option<u64>) -> f32 {
    match total {
        Some(t) if t > 0 => (used.unwrap_or(0) as f64 / t as f64).min(1.0) as f32,
        _ => -1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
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
    fn delay_from_history_cases() {
        for (json, want) in [
            (r#"{}"#, Delay::Unknown),
            (r#"{"history":[]}"#, Delay::Unknown), // sing-box 测速失败后也是这样
            (r#"{"history":[{"delay":0}]}"#, Delay::Timeout), // mihomo 失败记 0
            (r#"{"history":[{"delay":0},{"delay":42}]}"#, Delay::Ms(42)),
        ] {
            assert_eq!(delay_from_history(&v(json)), want, "{json}");
        }
    }

    #[test]
    fn node_detail_cases() {
        for (json, delay, want) in [
            (r#"{"type":"URLTest","now":"hk"}"#, Delay::Ms(1), ("hk", 0)),
            (r#"{"type":"Direct"}"#, Delay::Timeout, ("直连", 0)),
            (r#"{"type":"Reject"}"#, Delay::Unknown, ("拒绝", 0)),
            (r#"{"type":"Socks5"}"#, Delay::Unknown, ("未测", 0)),
            (r#"{"type":"Socks5"}"#, Delay::Timeout, ("超时", 3)),
            (r#"{"type":"Socks5"}"#, Delay::Ms(200), ("200 ms", 1)),
            (r#"{"type":"Socks5"}"#, Delay::Ms(201), ("201 ms", 2)),
        ] {
            let (text, level) = node_detail(&v(json), delay);
            assert_eq!((text.as_str(), level), want, "{json} {delay:?}");
        }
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

    #[test]
    fn relative_time_cases() {
        for (then, now, want) in [
            (0, 100, ""),
            (100, 159, "刚刚更新"),
            (200, 100, "刚刚更新"), // 时钟回拨
            (100, 160, "1 分钟前更新"),
            (100, 3700, "1 小时前更新"),
            (100, 100 + 2 * 86400, "2 天前更新"),
        ] {
            assert_eq!(relative_time(then, now), want, "{then} {now}");
        }
    }

    #[test]
    fn used_ratio_cases() {
        for (used, total, want) in [
            (Some(50), Some(100), 0.5),
            (Some(200), Some(100), 1.0),
            (None, Some(100), 0.0),
            (Some(1), None, -1.0),
            (Some(1), Some(0), -1.0),
        ] {
            assert_eq!(used_ratio(used, total), want, "{used:?} {total:?}");
        }
    }
}
