//! 订阅 YAML + 客户端设置 → mihomo 配置（设计 §4）。纯函数。
//! 监听面（端口、控制接口、密钥）在订阅内容之后写入，订阅改不了。
use crate::store::Settings;
use serde_yaml_ng::{Mapping, Value};

#[derive(Clone)]
pub struct RunParams {
    pub controller_port: u16,
    pub secret: String,
}

/// 订阅不得带进来的字段：额外监听端口、外部界面目录、Unix 控制套接字、本机代理认证等
const STRIPPED: &[&str] = &[
    "port",
    "socks-port",
    "redir-port",
    "tproxy-port",
    "external-ui",
    "external-ui-url",
    "external-ui-name",
    "external-controller-unix",
    "external-controller-tls",
    "external-controller-cors",
    "secret",
    "authentication",
    // 超集标记在交给 mihomo 前要去掉（设计 §5）
    "cantabox",
];

fn parse(sub_yaml: &str) -> Result<Value, String> {
    let v: Value =
        serde_yaml_ng::from_str(sub_yaml).map_err(|e| format!("订阅不是合法 YAML：{e}"))?;
    if !v.is_mapping() {
        return Err("订阅顶层不是映射，不是 Clash 配置".into());
    }
    Ok(v)
}

pub fn build(sub_yaml: &str, s: &Settings, r: &RunParams) -> Result<String, String> {
    let mut v = parse(sub_yaml)?;
    apply_settings(v.as_mapping_mut().expect("parse 已确认是映射"), s, r);
    serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
}

#[derive(Debug)]
pub struct Built {
    pub mihomo: String,
    pub relay: Option<crate::relay::Relay>,
}

/// CantaBox 类型（设计 §5、§6）：先检查格式版本，把 mihomo 不认的节点拆给 sing-box，再写入客户端设置。
pub fn build_cantabox(
    sub_yaml: &str,
    s: &Settings,
    r: &RunParams,
    rp: &crate::relay::RelayParams,
) -> Result<Built, String> {
    let mut v = parse(sub_yaml)?;
    crate::subscription::check_version(&v)?;
    let m = v.as_mapping_mut().expect("parse 已确认是映射");
    let relay = crate::relay::split(m, rp)?;
    apply_settings(m, s, r);
    Ok(Built {
        mihomo: serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())?,
        relay,
    })
}

/// 监听面在订阅内容之后写入，订阅改不了（设计 §4）。
fn apply_settings(m: &mut Mapping, s: &Settings, r: &RunParams) {
    for k in STRIPPED {
        m.remove(*k);
    }
    let mut set = |k: &str, val: Value| {
        m.insert(k.into(), val);
    };
    set("mixed-port", s.mixed_port.into());
    set("allow-lan", false.into());
    set("bind-address", "127.0.0.1".into());
    set(
        "external-controller",
        format!("127.0.0.1:{}", r.controller_port).into(),
    );
    set("secret", r.secret.clone().into());
    set("mode", s.mode.clone().into());
    if !m.contains_key("log-level") {
        m.insert("log-level".into(), "warning".into());
    }
    // 第三阶段才开放 TUN；非 root 下订阅自带的 tun 会让内核起不来
    if let Some(t) = m.get_mut("tun").and_then(Value::as_mapping_mut) {
        t.insert("enable".into(), false.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Settings;
    use serde_yaml_ng::Value;

    fn params() -> RunParams {
        RunParams {
            controller_port: 12345,
            secret: "sek".into(),
        }
    }

    #[test]
    fn overrides_listeners() {
        let input = "port: 1\nsocks-port: 2\nredir-port: 3\nallow-lan: true\nexternal-controller: 0.0.0.0:9090\nsecret: x\nexternal-ui: /tmp\nexternal-controller-unix: /tmp/s\nauthentication: [a:b]\ncantabox: 1\nmode: global\ntun: {enable: true, stack: gvisor}\nproxies: []\n";
        let out: Value =
            serde_yaml_ng::from_str(&build(input, &Settings::default(), &params()).unwrap())
                .unwrap();
        for k in [
            "port",
            "socks-port",
            "redir-port",
            "external-ui",
            "external-controller-unix",
            "authentication",
            "cantabox",
        ] {
            assert!(out.get(k).is_none(), "{k} 应被删除");
        }
        assert_eq!(out["mixed-port"], 7890);
        assert_eq!(out["allow-lan"], false);
        assert_eq!(out["bind-address"], "127.0.0.1");
        assert_eq!(out["external-controller"], "127.0.0.1:12345");
        assert_eq!(out["secret"], "sek");
        assert_eq!(out["mode"], "rule");
        assert_eq!(out["tun"]["enable"], false);
        assert_eq!(out["tun"]["stack"], "gvisor");
        assert_eq!(out["log-level"], "warning");
    }

    #[test]
    fn keeps_user_log_level_and_no_tun_key_added() {
        let out: Value = serde_yaml_ng::from_str(
            &build(
                "log-level: debug\nproxies: []",
                &Settings::default(),
                &params(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(out["log-level"], "debug");
        assert!(out.get("tun").is_none());
    }

    #[test]
    fn keeps_proxies_and_rules() {
        let input = "proxies:\n  - {name: a, type: ss, server: 1.2.3.4, port: 1, cipher: aes-128-gcm, password: p}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a]}\nrules:\n  - MATCH,PROXY\n";
        let a: Value = serde_yaml_ng::from_str(input).unwrap();
        let b: Value =
            serde_yaml_ng::from_str(&build(input, &Settings::default(), &params()).unwrap())
                .unwrap();
        for k in ["proxies", "proxy-groups", "rules"] {
            assert_eq!(a[k], b[k]);
        }
    }

    fn rp() -> crate::relay::RelayParams {
        crate::relay::RelayParams {
            port: 4567,
            password: "pw".into(),
            controller_port: 4568,
            secret: "rs".into(),
        }
    }

    #[test]
    fn cantabox_version_gate_and_key_removed() {
        let e = build_cantabox(
            "cantabox: 2\nproxies: []",
            &Settings::default(),
            &params(),
            &rp(),
        )
        .unwrap_err();
        assert!(e.contains("请升级客户端"), "{e}");
        let b = build_cantabox(
            "cantabox: 1\nproxies: []",
            &Settings::default(),
            &params(),
            &rp(),
        )
        .unwrap();
        assert!(b.relay.is_none());
        let out: Value = serde_yaml_ng::from_str(&b.mihomo).unwrap();
        assert!(out.get("cantabox").is_none());
    }

    #[test]
    fn cantabox_splits_relay_and_still_overrides_listeners() {
        let input = "cantabox: 1\nmixed-port: 1\nsecret: x\nproxies:\n  - {name: n, type: naive, server: a, port: 1, username: u, password: p}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [n]}\n";
        let b = build_cantabox(input, &Settings::default(), &params(), &rp()).unwrap();
        let out: Value = serde_yaml_ng::from_str(&b.mihomo).unwrap();
        assert_eq!(out["proxies"][0]["type"], "socks5");
        assert_eq!(out["proxies"][0]["name"], "n");
        assert_eq!(out["mixed-port"], 7890);
        assert_eq!(out["secret"], "sek");
        assert_eq!(b.relay.unwrap().count, 1);
        assert!(
            !b.mihomo.contains("naive"),
            "mihomo 配置里不能再有 naive 节点"
        );
    }

    #[test]
    fn rejects_non_mapping() {
        assert!(build("- a", &Settings::default(), &params()).is_err());
    }
}
