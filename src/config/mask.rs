//! 给窗口看的最终配置（4c 设计 §3）：口令类的值在托盘里就换掉，不发给窗口。

use crate::subscription::host_of;
use serde_yaml_ng::Value;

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

fn walk(v: &mut Value) {
    match v {
        Value::Mapping(m) => {
            // hysteria 1 的 obfs 是口令；别的协议里同名键是混淆方式名
            let hysteria = m.get("type").and_then(Value::as_str) == Some("hysteria");
            for (k, v) in m.iter_mut() {
                let key = k.as_str().unwrap_or("").to_ascii_lowercase();
                let key = key.replace('_', "-");
                if is_secret(&key) || (hysteria && key == "obfs") {
                    *v = MASK.into();
                } else if let ("url", Some(url)) = (key.as_str(), v.as_str()) {
                    // 订阅与规则集地址常带 token
                    *v = host_of(url).into();
                } else {
                    walk(v);
                }
            }
        }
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
}
