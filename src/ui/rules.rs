//! 规则页：内核 `/rules` → 表格行。纯函数。
use serde_json::Value;
use std::collections::HashMap;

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

/// 自己加的规则各是哪一行：行号 → 覆写里的写法。每条最多对上一行，从上往下第一个还没被对上的；
/// 对不上的（没生效的、内核换了种写法的）不在里面
pub fn own_rows(rules: &[Rule], own: Vec<String>) -> HashMap<usize, String> {
    let mut rows = HashMap::new();
    for line in own {
        let free = |i: &usize| !rows.contains_key(i);
        if let Some(i) = matching(&line, rules).and_then(|mut found| found.find(free)) {
            rows.insert(i, line);
        }
    }
    rows
}

/// 写法是 `line` 的规则在内核里可能是哪几行。内核给的类型没有连字符、IPv6 的也叫 `IPCIDR`，
/// 内容转成了小写，`no-resolve` 这样的参数不给
fn matching<'a>(line: &'a str, rules: &'a [Rule]) -> Option<impl Iterator<Item = usize> + 'a> {
    let mut parts = line.split(',').map(str::trim);
    let mut kind = parts.next()?.replace('-', "").to_lowercase();
    if kind == "ipcidr6" {
        kind = "ipcidr".into();
    }
    // `MATCH` 没有内容这一段，表里那一格是我们写的说明
    let payload = match kind.as_str() {
        "match" => None,
        _ => Some(parts.next()?.to_lowercase()),
    };
    let target = parts.next()?;
    let same = move |r: &Rule| {
        r.target == target
            && r.kind.eq_ignore_ascii_case(&kind)
            && payload
                .as_ref()
                .is_none_or(|p| r.payload.to_lowercase() == *p)
    };
    Some((0..rules.len()).filter(move |i| same(&rules[*i])))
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

    /// 内核给的写法是实测的（mihomo 1.19.35）
    #[test]
    fn own_rows_cases() {
        let kernel = |rows: &[(&str, &str, &str)]| {
            let rules = rows.iter().map(|(kind, payload, proxy)| {
                serde_json::json!({"type": kind, "payload": payload, "proxy": proxy, "size": -1})
            });
            let rules: Vec<_> = rules.collect();
            parse(&serde_json::json!({ "rules": rules }), &Value::Null)
        };
        for (line, row) in [
            (
                "DOMAIN-SUFFIX,Example.COM,节点 选择",
                ("DomainSuffix", "example.com", "节点 选择"),
            ),
            (
                "domain , WWW.x.com , DIRECT",
                ("Domain", "www.x.com", "DIRECT"),
            ),
            (
                "DOMAIN-SUFFIX,例子.中国,DIRECT",
                ("DomainSuffix", "例子.中国", "DIRECT"),
            ),
            (
                "IP-CIDR,1.2.3.4/32,PROXY,no-resolve",
                ("IPCIDR", "1.2.3.4/32", "PROXY"),
            ),
            (
                "IP-CIDR6,2001:DB8::1/128,PROXY",
                ("IPCIDR", "2001:db8::1/128", "PROXY"),
            ),
            (
                "SRC-IP-CIDR,192.168.1.0/24,PROXY",
                ("SrcIPCIDR", "192.168.1.0/24", "PROXY"),
            ),
            ("PROCESS-NAME,Curl,PROXY", ("ProcessName", "Curl", "PROXY")),
            ("Match , PROXY", ("Match", "", "PROXY")),
        ] {
            let rules = kernel(&[("Domain", "other.example", "PROXY"), row]);
            let got = own_rows(&rules, vec![line.into()]);
            assert_eq!(got, HashMap::from([(1, line.into())]), "{line}");
        }

        let rules = kernel(&[
            ("Domain", "a.example", "PROXY"),
            ("Domain", "a.example", "PROXY"),
            ("Domain", "a.example", "PROXY"),
            ("DomainSuffix", "a.example", "proxy"),
            ("Match", "", "PROXY"),
        ]);
        let a = "DOMAIN,a.example,PROXY";
        for (what, own, want) in [
            ("没有自己的", &[][..], &[][..]),
            ("只对第一行", &[a], &[(0, a)]),
            (
                "自己写了两遍",
                &[a, "domain,A.example,PROXY"],
                &[(0, a), (1, "domain,A.example,PROXY")],
            ),
            (
                "去向、类型、内容差一点都不算",
                &[
                    "DOMAIN,a.example,DIRECT",
                    "DOMAIN-SUFFIX,a.example,PROXY",
                    "DOMAIN-KEYWORD,a.example,PROXY",
                    "DOMAIN,b.example,PROXY",
                    "MATCH,DIRECT",
                ],
                &[],
            ),
            (
                "缺一段、写成逻辑规则的认不出",
                &[
                    "",
                    "MATCH",
                    "DOMAIN,a.example",
                    "AND,((DOMAIN,a.example)),PROXY",
                ],
                &[],
            ),
        ] {
            let own = own.iter().map(|s| s.to_string()).collect();
            let want = want.iter().map(|(i, s)| (*i, s.to_string())).collect();
            assert_eq!(own_rows(&rules, own), want, "{what}");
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
