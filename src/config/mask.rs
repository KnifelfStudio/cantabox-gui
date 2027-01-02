//! 给窗口看的最终配置（4c 设计 §3）：口令类的值在托盘里就换掉，不发给窗口。

use crate::kernel::Flavor;
use crate::subscription::{hide_urls, host_of};
use serde_yaml_ng::{Mapping, Value};

pub(crate) const MASK: &str = "••••••";

/// 值要整个换掉的键。宁可多遮：漏一个就是把口令摆到屏幕上
const SECRET_KEYS: &[&str] = &[
    "uuid",
    "psk",
    "userkey",
    // sudoku 的口令
    "key",
    "client-key",
    "primary-key",
    "auth",
    "auth-str",
    "auth-key",
    "authentication",
    "authorization",
    "proxy-authorization",
    "cookie",
    "username",
    "short-id",
    // ssr 多用户时是“编号:密码”
    "protocol-param",
    // mKCP 的混淆口令
    "seed",
];

/// 键名里带这些的一律遮：内核加协议时常见的命名（`network-secret`、`tls-crypt-v2`），自定义请求头也靠它（`X-Token`）
const SECRET_PARTS: &[&str] = &[
    "password",
    "passphrase",
    "secret",
    "token",
    "private-key",
    "shared-key",
    "api-key",
    "tls-crypt",
    "tls-auth",
];

/// `key` 已经转成小写、`_` 换成 `-`：mihomo 用连字符、sing-box 用下划线
pub(crate) fn is_secret(key: &str) -> bool {
    SECRET_KEYS.contains(&key) || SECRET_PARTS.iter().any(|p| key.contains(p))
}

/// 映射里的一项是什么
#[derive(Clone, Copy)]
enum Field {
    Secret,
    Url,
    Other,
}

/// 挨个看映射里的项。遮给窗口的和遮手写覆写的用同一套判断
fn entries(m: &mut Mapping, mut f: impl FnMut(Field, &mut Value)) {
    // hysteria 1 的 obfs 是口令；别的协议里同名键是混淆方式名
    let hysteria = m.get("type").and_then(Value::as_str) == Some("hysteria");
    for (k, v) in m.iter_mut() {
        let key = k.as_str().unwrap_or("").to_ascii_lowercase();
        let key = key.replace('_', "-");
        let field = if is_secret(&key) || (hysteria && key == "obfs") {
            Field::Secret
        } else if key == "url" {
            Field::Url
        } else {
            Field::Other
        };
        f(field, v);
    }
}

fn walk(v: &mut Value) {
    match v {
        Value::Mapping(m) => entries(m, |field, v| match (field, v.as_str()) {
            (Field::Secret, _) => *v = MASK.into(),
            // 订阅与规则集地址常带 token
            (Field::Url, Some(url)) => *v = host_of(url).into(),
            _ => walk(v),
        }),
        Value::Sequence(s) => s.iter_mut().for_each(walk),
        Value::Tagged(t) => walk(&mut t.value),
        _ => {}
    }
}

pub fn mihomo(yaml: &str) -> Result<String, String> {
    let mut v: Value = serde_yaml_ng::from_str(yaml)
        .map_err(|e| trf!("配置无法解析：{e}", "Cannot parse the config: {e}"))?;
    walk(&mut v);
    serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
}

pub fn singbox(json: &str) -> Result<String, String> {
    // 读进 YAML 的值类型：映射保持原来的键序，`serde_json::Value` 会重排
    let mut v: Value = serde_json::from_str(json)
        .map_err(|e| trf!("配置无法解析：{e}", "Cannot parse the config: {e}"))?;
    walk(&mut v);
    serde_json::to_string_pretty(&v).map_err(|e| e.to_string())
}

/// 换掉一个值，记下原文里该把什么换成什么
fn swap(v: &mut Value, to: String, out: &mut Vec<(String, String)>) {
    let from = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return,
    };
    if !from.is_empty() && from != to {
        out.push((from, to.clone()));
        *v = to.into();
    }
}

/// 口令键下面的每一个值都遮掉
fn blank(v: &mut Value, out: &mut Vec<(String, String)>) {
    match v {
        Value::Mapping(m) => m.iter_mut().for_each(|(_, v)| blank(v, out)),
        Value::Sequence(s) => s.iter_mut().for_each(|v| blank(v, out)),
        Value::Tagged(t) => blank(&mut t.value, out),
        v => swap(v, MASK.into(), out),
    }
}

/// `walk` 的手写文件版：一个值一个值地换，键和结构不动；哪里的网址都只留域名
fn conceal(v: &mut Value, out: &mut Vec<(String, String)>) {
    match v {
        Value::Mapping(m) => entries(m, |field, v| match (field, v.as_str()) {
            (Field::Secret, _) => blank(v, out),
            (Field::Url, Some(url)) => {
                let to = host_of(url);
                swap(v, to, out);
            }
            _ => conceal(v, out),
        }),
        Value::Sequence(s) => s.iter_mut().for_each(|v| conceal(v, out)),
        Value::Tagged(t) => conceal(&mut t.value, out),
        Value::String(s) if s.contains("://") => {
            let to = hide_urls(s);
            swap(v, to, out);
        }
        _ => {}
    }
}

/// 把 `text` 里单独出现的 `from` 换掉。前后是别的字的不算：那是另一个值；后面是冒号的是键名
fn replace_token(text: &str, from: &str, to: &str) -> String {
    let left = |c: char| c.is_whitespace() || "\"'[{,:=(".contains(c);
    let right = |c: char| c.is_whitespace() || "\"'[]{},)".contains(c);
    let (mut out, mut done) = (String::new(), 0);
    for (at, _) in text.match_indices(from) {
        let end = at + from.len();
        let before = text.get(..at).and_then(|s| s.chars().next_back());
        let after = text.get(end..).and_then(|s| s.chars().next());
        if at < done || !before.is_none_or(left) || !after.is_none_or(right) {
            continue;
        }
        out += text.get(done..at).unwrap_or("");
        out += to;
        done = end;
    }
    out + text.get(done..).unwrap_or("")
}

/// 注释里的口令解析不出来，只能按行认：`#` 后面出现了口令键，就把整段注释换掉。
/// 冒号后面空着（值在下面几行）的，缩进更深的注释行一起换掉
fn mask_comments(text: &str) -> String {
    let mut block: Option<usize> = None;
    let lines = text.split_inclusive('\n').map(|line| {
        let (body, end) = line.split_at(line.trim_end_matches(['\r', '\n']).len());
        // `#` 在引号里的话换了会改到值，`text` 末尾的核对会发现、整份重排
        let at = body.match_indices('#').find(|(at, _)| {
            body.get(..*at)
                .is_some_and(|s| s.is_empty() || s.ends_with([' ', '\t']))
        });
        let Some((at, _)) = at else {
            block = None;
            return line.to_string();
        };
        let (code, comment) = body.split_at(at);
        let comment = comment.trim_start_matches('#');
        let depth = comment.len() - comment.trim_start().len();
        let inside = code.trim().is_empty() && block.is_some_and(|d| depth > d);
        let secret = comment.match_indices(':').find(|(colon, _)| {
            let head = comment
                .get(..*colon)
                .unwrap_or("")
                .trim_end_matches(['"', '\'']);
            let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            let key = &head[head.trim_end_matches(word).len()..];
            !key.is_empty() && is_secret(&key.to_ascii_lowercase().replace('_', "-"))
        });
        if !inside {
            block = secret.and_then(|(colon, _)| {
                let rest = comment.get(colon + 1..).unwrap_or("").trim();
                (rest.is_empty() || rest.starts_with(['|', '>', '&'])).then_some(depth)
            });
        }
        match inside || secret.is_some() {
            true => format!("{code}# {MASK}{end}"),
            false => line.to_string(),
        }
    });
    lines.collect()
}

/// 给 MCP 看的手写覆写：注释、引号、写法都不动，只换口令和网址，这样 AI 能照着原文做局部修改。
/// 换完解析一遍核对，和该有的结果不一样（转义、块标量、数字口令……）就退回整份重排版：宁可格式变了，不能漏
pub fn text(yaml: &str) -> Result<String, String> {
    crate::config::check_size(yaml)?;
    let mut want: Value = serde_yaml_ng::from_str(yaml).map_err(|e| {
        // 解析器的报错可能带着原文，只说在哪一行
        let line = e.location().map_or(0, |l| l.line());
        trf!(
            "不是合法 YAML（第 {line} 行附近）",
            "not valid YAML (near line {line})"
        )
    })?;
    let mut swaps = Vec::new();
    conceal(&mut want, &mut swaps);
    // 长的先换：短的可能是它的一部分
    swaps.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    let mut out = yaml.to_string();
    for (from, to) in &swaps {
        out = replace_token(&out, from, to);
    }
    let out = hide_urls(&mask_comments(&out));
    let same = serde_yaml_ng::from_str::<Value>(&out).is_ok_and(|got| got == want);
    // 还能找到原值的（写在别的字里、注释里）也算没遮住。太短的不查，哪儿都可能撞上
    let left = swaps
        .iter()
        .any(|(from, _)| from.chars().count() >= 6 && out.contains(from.as_str()));
    match same && !left {
        true => Ok(out),
        false => serde_yaml_ng::to_string(&want)
            .map(|s| hide_urls(&s))
            .map_err(|e| e.to_string()),
    }
}

/// 脱敏关着时给 MCP 的最终配置：只去掉控制接口和它的密钥（拿到就能绕过全部开关），别的原样
pub fn control(flavor: Flavor, text: &str) -> Result<String, String> {
    let mut v: Value = serde_yaml_ng::from_str(text)
        .map_err(|e| trf!("配置无法解析：{e}", "Cannot parse the config: {e}"))?;
    let control = |k: &Value| {
        let k = k.as_str().unwrap_or("");
        k == "secret" || k.starts_with("external-controller")
    };
    match flavor {
        Flavor::Mihomo => {
            if let Some(m) = v.as_mapping_mut() {
                m.retain(|k, _| !control(k));
            }
            serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
        }
        Flavor::SingBox => {
            if let Some(m) = v.get_mut("experimental").and_then(Value::as_mapping_mut) {
                m.remove("clash_api");
            }
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_cases() {
        let y = mihomo(concat!(
            "proxies:\n",
            "  - {name: a, type: ss, server: s.example.com, password: S01, Uuid: S02, psk: S03, userkey: S04}\n",
            "  - {name: w, type: wireguard, private-key: S05, PRE_SHARED_KEY: S06, peers: [{pre-shared-key: S07}]}\n",
            "  - {name: h, type: hysteria, auth-str: S08, obfs: S09}\n",
            "  - {name: s, type: ss, obfs: http, plugin-opts: {mode: tls, headers: {Authorization: S10, cookie: S11}}}\n",
            "  - {name: k, type: sudoku, key: S16}\n",
            "  - {name: z, type: zerotier, identity-secret: S17}\n",
            "  - {name: o, type: openvpn, tls-crypt: S18, tls-crypt-v2: S19, tls-auth: S30}\n",
            "  - {name: m, type: vmess, mkcp-opts: {seed: S31}, tlsmirror-opts: {primary-key: S32}}\n",
            "  - {name: x, type: ss, local_private_key: S33, New-Token-Name: S34}\n",
            // ssr 多用户时这里是“编号:密码”
            "  - {name: r, type: ssr, protocol-param: S38}\n",
            "authentication: ['u:S12']\n",
            "secret: S13\n",
            "proxy-providers:\n",
            "  p: {type: http, url: 'https://user:S14@h.example.com:8443/s?token=S15', ",
            "age-secret-key: S35, header: {X-Token: [S36], X-Api-Key: [S37], User-Agent: [ua-kept]}}\n",
            "rules:\n",
            "  - MATCH,DIRECT\n",
        ))
        .unwrap();
        for n in (1..=19).chain(30..=38) {
            let secret = format!("S{n:02}");
            assert!(!y.contains(&secret), "{secret} 没遮住：\n{y}");
        }
        // 不是口令的原样留着
        for keep in [
            "s.example.com",
            "url: h.example.com",
            "mode: tls",
            "obfs: http",
            "MATCH,DIRECT",
            "ua-kept",
            "••••••",
        ] {
            assert!(y.contains(keep), "缺 {keep}：\n{y}");
        }

        let j = singbox(
            r#"{"outbounds":[
              {"type":"socks","tag":"a","username":"S20","password":"S21"},
              {"type":"hysteria","tag":"b","auth_str":"S22","obfs":"S23"},
              {"type":"vless","tag":"c","uuid":"S24","tls":{"reality":{"short_id":"S25"}}},
              {"type":"ssh","tag":"d","private_key":["S26"],"private_key_passphrase":"S27"},
              {"type":"naive","tag":"e","extra_headers":{"Proxy-Authorization":"S28"}}],
              "experimental":{"clash_api":{"secret":"S29"}}}"#,
        )
        .unwrap();
        for n in 20..=29 {
            assert!(!j.contains(&format!("S{n}")), "{j}");
        }
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["outbounds"][0]["tag"], "a");
        assert_eq!(v["outbounds"][0]["password"], "••••••");

        assert!(mihomo("a: [").is_err());
        assert!(singbox("{").is_err());
    }

    /// 手写的覆写：只有口令和网址变了，注释、引号、行内和块写法逐字不变
    #[test]
    fn text_mask_keeps_the_layout() {
        let yaml = r#"# 我的覆写
append-proxies:
  - {name: a, type: ss, server: s.example.com, port: 8388, password: p1-secret}
  - name: "b"
    type: vmess
    uuid: 'abcd-1234-efgh'   # 我的
    server: 192.168.1.2
# append-rules:
#   - DOMAIN,example.org,DIRECT
prepend-rules:
  - DOMAIN-SUFFIX,example.com,DIRECT
append-proxy-groups:
  - {name: g, type: url-test, url: http://www.gstatic.com/generate_204, proxies: [a, b]}
dns:
  nameserver: [https://doh.example.com/dns-query]
"#;
        let want = yaml
            .replace("p1-secret", "••••••")
            .replace("abcd-1234-efgh", "••••••")
            .replace("http://www.gstatic.com/generate_204", "www.gstatic.com")
            .replace("https://doh.example.com/dns-query", "doh.example.com");
        assert_eq!(text(yaml).unwrap(), want);
        for empty in ["", "# 只有注释\n"] {
            assert_eq!(text(empty).unwrap(), empty);
        }
    }

    #[test]
    fn text_mask_never_leaks() {
        for (yaml, gone) in [
            (r#"password: "p\"1secret""#, "1secret"),
            ("password: 'it''s-secret'", "s-secret"),
            ("private-key: |\n  BLOCKSECRET\n", "BLOCKSECRET"),
            ("password: >-\n  FOLDED\n  SECRET\n", "SECRET"),
            ("password: 0123", "0123"),
            ("password: 1e3", "1e3"),
            ("password: 12345678", "12345678"),
            ("a: 1\n# password: COMMENTED\n", "COMMENTED"),
            ("a: 1 # password: TRAILING\n", "TRAILING"),
            (
                "a: 1\n# authentication:\n#   - admin:LISTSECRET\n#   - b:LISTSECRET2\n",
                "LISTSECRET",
            ),
            ("a: 1\n#  private-key: |\n#    KEYBODY\n", "KEYBODY"),
            ("# see https://a.example/sub?token=INURL\na: 1\n", "INURL"),
            (
                "a: {password: &p ANCHORED}\nb: {password: *p}\n",
                "ANCHORED",
            ),
            ("password: dup-secret # was dup-secret\n", "dup-secret"),
            ("authentication: ['u:LISTED', 'v:LISTED2']", "LISTED"),
            (
                "dns: {nameserver: [https://a.example/INA,https://b.example/INB]}",
                "INA",
            ),
            (
                "dns: {nameserver: [https://a.example/INA,https://b.example/INB]}",
                "INB",
            ),
            (
                "proxies: [{type: hysteria, obfs: OBFSSECRET}]",
                "OBFSSECRET",
            ),
            ("{\"password\":\"JSONSTYLE\"}", "JSONSTYLE"),
            ("password: x7\nother: [x7]\n", "password: x7"),
        ] {
            let got = text(yaml).unwrap();
            assert!(!got.contains(gone), "{yaml:?} → {got:?}");
        }
    }

    #[test]
    fn broken_yaml_is_refused() {
        for bad in ["password: SECRET\n  bad: [", "a: 1\na: SECRET\n"] {
            let e = text(bad).unwrap_err();
            assert!(!e.contains("SECRET"), "{e}");
        }
    }

    #[test]
    fn raw_config_has_no_control_secret() {
        let got = control(
            Flavor::Mihomo,
            r#"{"secret":"CTL","external-controller":"127.0.0.1:9","external-controller-unix":"/tmp/x",
               "mixed-port":7890,"proxies":[{"name":"a","password":"KEPT"}]}"#,
        )
        .unwrap();
        assert!(
            !got.contains("CTL") && !got.contains("external-controller"),
            "{got}"
        );
        assert!(got.contains("KEPT") && got.contains("mixed-port"), "{got}");
        let got = control(
            Flavor::SingBox,
            r#"{"experimental":{"clash_api":{"secret":"CTL","external_controller":"127.0.0.1:9"},"cache_file":{}},
               "outbounds":[{"password":"KEPT"}]}"#,
        )
        .unwrap();
        assert!(!got.contains("CTL") && !got.contains("clash_api"), "{got}");
        assert!(got.contains("KEPT") && got.contains("cache_file"), "{got}");
        assert!(control(Flavor::Mihomo, "a: [").is_err());
    }
}
