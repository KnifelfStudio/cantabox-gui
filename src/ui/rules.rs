//! 规则页：内核 `/rules` → 表格行。纯函数。
use crate::config::{can_turn_off, has_fallback};
use crate::store::RuleOff;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rule {
    pub kind: String,
    pub payload: String,
    /// 出站或动作
    pub target: String,
    /// 规则集、geosite 里的条数；其他规则为空
    pub count: String,
    /// 配置里的原文，开关按它认。空 = 不给开关
    pub line: String,
    /// 停用着：内核那里没有这一条
    pub off: bool,
}

impl Rule {
    /// `needle` 要先转成小写（几万条规则只转一次）
    pub fn matches(&self, needle: &str) -> bool {
        [&self.kind, &self.payload, &self.target]
            .iter()
            .any(|s| s.to_lowercase().contains(needle))
    }
}

/// 顺序就是内核匹配的顺序。`providers` 是 `/providers/rules` 的应答，取规则集条数；
/// `geoip` 按代码数内核没数的 GEOIP 规则
pub fn parse(v: &Value, providers: &Value, geoip: impl Fn(&str) -> Option<u64>) -> Vec<Rule> {
    let mut matched = false;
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
            // mihomo 不知道条数时给 -1，sing-box 没有这个字段。GEOIP 例外：默认的库它不数、`lan` 不查库，给的是 0
            let size = match r["size"].as_u64() {
                Some(0) if kind == "GeoIP" => geoip(&text("payload")),
                Some(n) => Some(n),
                None => (kind == "RuleSet")
                    .then(|| text("payload"))
                    .and_then(|name| providers["providers"][name.as_str()]["ruleCount"].as_u64()),
            };
            let payload = if kind == "Match" && std::mem::replace(&mut matched, true) {
                // 前一条什么都收，走得到这里的只有它的节点不收的 UDP（见 `config::end_rules`）
                tr!("节点不支持的 UDP", "UDP the node cannot carry").into()
            } else if kind == "Match" {
                tr!("其余全部", "Everything else").into()
            } else {
                text("payload")
            };
            Rule {
                count: size.map_or_else(String::new, |n| trf!("{} 条", "Entries: {}", grouped(n))),
                kind,
                payload,
                target,
                ..Default::default()
            }
        })
        .collect()
}

/// 规则页的表：内核给的，加上停用的插回停用时的位置，去掉我们接在兜底后面的那条。
/// `lines` 是在用的配置里的规则，和内核的一条对一条。
/// 正好在换配置时两边会对不上，那样关掉的就不是看着的那条，所以条数、去向都一样才给开关
pub fn merge(mut rules: Vec<Rule>, lines: Vec<String>, mut off: Vec<RuleOff>) -> Vec<Rule> {
    let fallback = has_fallback(lines.iter().map(String::as_str));
    // 没生效的停用记录（见 `config::without`）不显示：那条规则在上面，正开着
    off.retain(|o| can_turn_off(&o.line) && (fallback || lines.is_empty()));
    if fallback && rules.len() == lines.len() {
        for (rule, line) in rules.iter_mut().zip(lines) {
            if can_turn_off(&line) && split(&line).is_some_and(|(_, _, to)| to == rule.target) {
                rule.line = line;
            }
        }
    }
    off.sort_by_key(|o| o.at);
    // ponytail: 订阅里已经没有的也照样列着，打开开关就没了
    for o in off {
        let at = o.at.min(rules.len());
        rules.insert(at, from_line(&o.line));
    }
    // 兜底后面那条（见 `config::end_rules`）在页面下面另有一行让用户选，不列出来。只拿最后的，
    // 前面各行的位置不变。停用的可能插在它后面，所以按类型找；停用的里没有 `Match`
    let is_match = |r: &Rule| r.kind == "Match";
    if let Some(last) = rules.iter().rposition(is_match)
        && matches!(&*rules[last].target, "REJECT" | "DIRECT")
        && rules[..last].iter().any(is_match)
    {
        rules.remove(last);
    }
    rules
}

/// 停用的一条，照内核的写法拼出来
fn from_line(line: &str) -> Rule {
    let (kind, payload, target) = split(line).unwrap_or((line.trim().into(), "", ""));
    Rule {
        kind,
        payload: payload.into(),
        target: target.into(),
        line: line.into(),
        off: true,
        ..Default::default()
    }
}

/// 配置里的一行 → 内核的类型名、内容、去向。后面 `no-resolve` 这样的参数不要
fn split(line: &str) -> Option<(String, &str, &str)> {
    let (kind, rest) = line.split_once(',')?;
    let kind = kind.trim().to_uppercase();
    let (payload, target) = match kind.as_str() {
        // 没有内容这一段
        "MATCH" => ("", rest.split(',').next()?),
        // 内容里可以有逗号，没有参数：最后一段是去向（和内核的拆法一样）
        "AND" | "OR" | "NOT" | "SUB-RULE" | "DOMAIN-REGEX" | "PROCESS-NAME-REGEX"
        | "PROCESS-PATH-REGEX" => rest.rsplit_once(',')?,
        _ => {
            let (payload, rest) = rest.split_once(',')?;
            (payload, rest.split(',').next()?)
        }
    };
    let word = |w: &str| match w {
        "IP" | "ASN" | "CIDR" | "AND" | "OR" | "NOT" | "DSCP" => w.to_string(),
        "CIDR6" => "CIDR".into(),
        "GEOIP" => "GeoIP".into(),
        "GEOSITE" => "GeoSite".into(),
        w => {
            let mut chars = w.chars();
            let first = chars.next().into_iter();
            first.chain(chars.flat_map(char::to_lowercase)).collect()
        }
    };
    let kind = kind.split('-').map(word).collect();
    Some((kind, payload.trim(), target.trim()))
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

/// 写法是 `line` 的规则可能是哪几行。内核把内容转成了小写；`MATCH` 那一格是我们写的说明，不比
fn matching<'a>(line: &'a str, rules: &'a [Rule]) -> Option<impl Iterator<Item = usize> + 'a> {
    let (kind, payload, target) = split(line)?;
    let payload = (kind != "Match").then(|| payload.to_lowercase());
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
        let geoip = |code: &str| (code == "cn").then_some(5404);
        parse(&serde_json::from_str(json).unwrap(), &providers, geoip)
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
          {"type":"GeoIP","payload":"cn","proxy":"DIRECT","size":0},
          {"type":"GeoIP","payload":"us","proxy":"PROXY","size":7},
          {"type":"GeoIP","payload":"xx","proxy":"PROXY","size":0},
          {"type":"Match","payload":"","proxy":"PROXY","size":-1},
          {"type":"Match","payload":"","proxy":"REJECT","size":-1}]}"#;
        assert_eq!(
            rules(mihomo),
            [
                row("DomainSuffix", "google.com", "", "PROXY"),
                row("GeoSite", "cn", "5,432 条", "DIRECT"),
                row("RuleSet", "empty", "0 条", "REJECT"),
                // 规则集的条数不在 `/rules` 里，要到 `/providers/rules` 找
                row("RuleSet", "apple", "1,200 条", "DIRECT"),
                row("RuleSet", "unknown", "", "DIRECT"),
                // GEOIP 的 0 是内核没数，自己数；数出来了的用内核的，都说不上来就空着
                row("GeoIP", "cn", "5,404 条", "DIRECT"),
                row("GeoIP", "us", "7 条", "PROXY"),
                row("GeoIP", "xx", "", "PROXY"),
                row("Match", "其余全部", "", "PROXY"),
                // 第二条 `MATCH`：别让人以为其余的都被拒绝了。我们接的那条 `merge` 里拿掉
                row("Match", "节点不支持的 UDP", "", "REJECT"),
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
            parse(&serde_json::json!({ "rules": rules }), &Value::Null, |_| {
                None
            })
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

    /// 停用的插回停用时的位置，写法和内核的一样；每行对应配置里哪一行，对得上的才给开关
    #[test]
    fn merge_cases() {
        let kernel = |rows: &[(&str, &str, &str)]| {
            let rules = rows.iter().map(|(kind, payload, proxy)| {
                serde_json::json!({"type": kind, "payload": payload, "proxy": proxy})
            });
            let rules: Vec<_> = rules.collect();
            parse(&serde_json::json!({ "rules": rules }), &Value::Null, |_| {
                None
            })
        };
        let two = kernel(&[("Domain", "a.example", "P"), ("Match", "", "P")]);
        let (a, m) = ("DOMAIN,A.example,P", "MATCH,P");
        let off = |list: &[(&str, usize)]| {
            let one = |(line, at): &(&str, usize)| RuleOff {
                line: line.to_string(),
                at: *at,
            };
            list.iter().map(one).collect::<Vec<_>>()
        };
        for (what, lines, off, want) in [
            // 兜底的没有开关
            (
                "都开着",
                vec![a, m],
                off(&[]),
                vec![("a.example", a, false), ("其余全部", "", false)],
            ),
            (
                "插回原位，记下的先后不论",
                vec![a, m],
                off(&[("DOMAIN,c.example,P", 2), ("DOMAIN,b.example,P", 0)]),
                vec![
                    ("b.example", "DOMAIN,b.example,P", true),
                    ("a.example", a, false),
                    ("c.example", "DOMAIN,c.example,P", true),
                    ("其余全部", "", false),
                ],
            ),
            (
                "订阅变短了",
                vec![a, m],
                off(&[("DOMAIN,b.example,P", 9)]),
                vec![
                    ("a.example", a, false),
                    ("其余全部", "", false),
                    ("b.example", "DOMAIN,b.example,P", true),
                ],
            ),
            (
                "条数对不上：开着的不给开关，关着的还能打开",
                vec![m],
                off(&[("DOMAIN,b.example,P", 0)]),
                vec![
                    ("b.example", "DOMAIN,b.example,P", true),
                    ("a.example", "", false),
                    ("其余全部", "", false),
                ],
            ),
            (
                "没有兜底的：不知道关掉的是不是正在兜底的那条，都不给；停用着的没生效，不显示",
                vec![a, "DOMAIN-SUFFIX,x,P"],
                off(&[(a, 0)]),
                vec![("a.example", "", false), ("其余全部", "", false)],
            ),
            (
                "手改记录里写了兜底的：没生效，不能显示成停用",
                vec![a, m],
                off(&[(m, 0)]),
                vec![("a.example", a, false), ("其余全部", "", false)],
            ),
            (
                "去向对不上：正好在换配置，不敢给",
                vec!["DOMAIN,a.example,Q", m],
                off(&[]),
                vec![("a.example", "", false), ("其余全部", "", false)],
            ),
        ] {
            let lines = lines.into_iter().map(String::from).collect();
            let got = merge(two.clone(), lines, off);
            let got: Vec<_> = got.iter().map(|r| (&*r.payload, &*r.line, r.off)).collect();
            assert_eq!(got, want, "{what}");
        }
    }

    /// 我们接在兜底后面的那条不列出来（页面下面另有一行说它）；订阅自己写的照旧
    #[test]
    fn our_last_rule_is_not_listed() {
        for (what, matches, off, want) in [
            (
                "漏下的拦截",
                &["PROXY", "REJECT"][..],
                false,
                &["PROXY"][..],
            ),
            ("漏下的直连", &["PROXY", "DIRECT"], false, &["PROXY"]),
            ("兜底是直连", &["DIRECT", "REJECT"], false, &["DIRECT"]),
            ("只有订阅的兜底", &["DIRECT"], false, &["DIRECT"]),
            (
                "第二条指向策略组",
                &["PROXY", "UDP"],
                false,
                &["PROXY", "UDP"],
            ),
            (
                "两条都有",
                &["PROXY", "UDP", "REJECT"],
                false,
                &["PROXY", "UDP"],
            ),
            ("停用的插在它后面", &["PROXY", "REJECT"], true, &["PROXY"]),
        ] {
            let row = |kind, to| serde_json::json!({"type": kind, "payload": "", "proxy": to});
            let mut rows = vec![row("Domain", "P")];
            rows.extend(matches.iter().map(|to| row("Match", to)));
            let list = parse(&serde_json::json!({ "rules": rows }), &Value::Null, |_| {
                None
            });
            let mut lines = vec!["DOMAIN,a.example,P".to_string()];
            lines.extend(matches.iter().map(|to| format!("MATCH,{to}")));
            // 订阅变短了，记下的位置在末尾之后
            let off = off.then(|| RuleOff {
                line: "DOMAIN,b.example,P".into(),
                at: 9,
            });
            let mut expected = vec![("Domain", "P", false)];
            expected.extend(want.iter().map(|to| ("Match", *to, false)));
            expected.extend(off.iter().map(|_| ("Domain", "P", true)));
            let got = merge(list, lines, off.into_iter().collect());
            let seen: Vec<_> = got.iter().map(|r| (&*r.kind, &*r.target, r.off)).collect();
            assert_eq!(seen, expected, "{what}");
            // 拿掉是在认出各行之后：别的规则的开关还在
            assert_eq!(got[0].line, "DOMAIN,a.example,P", "{what}");
        }
    }

    /// 停用的那几行照内核的写法来（类型名是实测的，mihomo 1.19.35）
    #[test]
    fn off_rows_look_like_the_kernels() {
        for (line, kind, payload, target) in [
            ("domain , WWW.x.com , P", "Domain", "WWW.x.com", "P"),
            (
                "DOMAIN-SUFFIX,a.example,节点 选择",
                "DomainSuffix",
                "a.example",
                "节点 选择",
            ),
            (
                "IP-CIDR,1.2.3.4/32,P,no-resolve",
                "IPCIDR",
                "1.2.3.4/32",
                "P",
            ),
            ("IP-CIDR6,::1/128,P", "IPCIDR", "::1/128", "P"),
            ("SRC-IP-CIDR,10.0.0.0/8,P", "SrcIPCIDR", "10.0.0.0/8", "P"),
            ("GEOIP,CN,DIRECT", "GeoIP", "CN", "DIRECT"),
            ("GEOSITE,cn,DIRECT", "GeoSite", "cn", "DIRECT"),
            ("IP-ASN,1,P", "IPASN", "1", "P"),
            ("DSCP,4,P", "DSCP", "4", "P"),
            ("RULE-SET,x,P", "RuleSet", "x", "P"),
            // 内容里有逗号，去向是最后一段
            ("DOMAIN-REGEX,^a{1,3}b,P", "DomainRegex", "^a{1,3}b", "P"),
            (
                "AND,((DOMAIN,a),(NETWORK,UDP)),香港 (HK)",
                "AND",
                "((DOMAIN,a),(NETWORK,UDP))",
                "香港 (HK)",
            ),
            // 手改坏的也要看得见、关得掉
            ("乱写", "乱写", "", ""),
        ] {
            let r = from_line(line);
            assert_eq!(
                (&*r.kind, &*r.payload, &*r.target),
                (kind, payload, target),
                "{line}"
            );
        }
    }

    #[test]
    fn filter_matches_any_column() {
        let r = Rule {
            kind: "DomainSuffix".into(),
            payload: "Google.com".into(),
            target: "流媒体".into(),
            ..Default::default()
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
