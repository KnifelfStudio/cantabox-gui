//! 规则页：内核 `/rules` → 表格行。纯函数。
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub kind: String,
    pub payload: String,
    /// 出站或动作
    pub target: String,
    /// 规则集、geosite 里的条数；其他规则为空
    pub count: String,
}

impl Rule {
    /// `needle` 要先转成小写（几万条规则只转一次）
    pub fn matches(&self, needle: &str) -> bool {
        [&self.kind, &self.payload, &self.target]
            .iter()
            .any(|s| s.to_lowercase().contains(needle))
    }
}

/// 顺序就是内核匹配的顺序。`providers` 是 `/providers/rules` 的应答，取规则集条数
pub fn parse(v: &Value, providers: &Value) -> Vec<Rule> {
    v["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let text = |k: &str| r[k].as_str().unwrap_or("").to_string();
            let (kind, proxy) = (text("type"), text("proxy"));
            // sing-box 把出站写成 `route(X)`，其他动作（sniff、hijack-dns、reject…）原样显示
            let target = proxy
                .strip_prefix("route(")
                .and_then(|t| t.strip_suffix(')'))
                .map(str::to_string)
                .unwrap_or_else(|| proxy.clone());
            // mihomo 不知道条数时给 -1，sing-box 没有这个字段
            let size = r["size"].as_u64().or_else(|| {
                let name = (kind == "RuleSet").then(|| text("payload"))?;
                providers["providers"][name.as_str()]["ruleCount"].as_u64()
            });
            let payload = if kind == "Match" {
                tr!("其余全部", "Everything else").into()
            } else {
                text("payload")
            };
            Rule {
                count: size.map_or_else(String::new, |n| trf!("{} 条", "Entries: {}", grouped(n))),
                kind,
                payload,
                target,
            }
        })
        .collect()
}

/// 千分位
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(json: &str) -> Vec<(String, String, String, String)> {
        let providers = serde_json::json!({"providers": {"apple": {"ruleCount": 1200}}});
        parse(&serde_json::from_str(json).unwrap(), &providers)
            .into_iter()
            .map(|r| (r.kind, r.payload, r.count, r.target))
            .collect()
    }

    fn row(
        kind: &str,
        payload: &str,
        count: &str,
        target: &str,
    ) -> (String, String, String, String) {
        (kind.into(), payload.into(), count.into(), target.into())
    }

    #[test]
    fn parse_cases() {
        let mihomo = r#"{"rules":[
          {"type":"DomainSuffix","payload":"google.com","proxy":"PROXY","size":-1},
          {"type":"GeoSite","payload":"cn","proxy":"DIRECT","size":5432},
          {"type":"RuleSet","payload":"empty","proxy":"REJECT","size":0},
          {"type":"RuleSet","payload":"apple","proxy":"DIRECT","size":-1},
          {"type":"RuleSet","payload":"unknown","proxy":"DIRECT","size":-1},
          {"type":"Match","payload":"","proxy":"PROXY","size":-1}]}"#;
        assert_eq!(
            rules(mihomo),
            [
                row("DomainSuffix", "google.com", "", "PROXY"),
                row("GeoSite", "cn", "5,432 条", "DIRECT"),
                row("RuleSet", "empty", "0 条", "REJECT"),
                // 规则集的条数不在 `/rules` 里，要到 `/providers/rules` 找
                row("RuleSet", "apple", "1,200 条", "DIRECT"),
                row("RuleSet", "unknown", "", "DIRECT"),
                row("Match", "其余全部", "", "PROXY"),
            ]
        );
        // sing-box：出站包在 route(…) 里，别的动作原样
        let singbox = r#"{"rules":[
          {"type":"default","payload":"domain=a.example","proxy":"route(PROXY)"},
          {"type":"default","payload":"","proxy":"sniff"}]}"#;
        assert_eq!(
            rules(singbox),
            [
                row("default", "domain=a.example", "", "PROXY"),
                row("default", "", "", "sniff"),
            ]
        );
        for empty in [r#"{}"#, r#"{"rules":null}"#, r#"{"rules":[]}"#, "null"] {
            assert!(rules(empty).is_empty(), "{empty}");
        }
    }

    #[test]
    fn filter_matches_any_column() {
        let r = Rule {
            kind: "DomainSuffix".into(),
            payload: "Google.com".into(),
            target: "流媒体".into(),
            count: String::new(),
        };
        for (needle, want) in [
            ("", true),
            ("domainsuf", true),
            ("GOOGLE", true),
            ("流媒体", true),
            ("direct", false),
        ] {
            assert_eq!(r.matches(&needle.to_lowercase()), want, "{needle}");
        }
    }

    #[test]
    fn grouped_cases() {
        for (n, want) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(grouped(n), want);
        }
    }
}
