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

pub fn build(sub_yaml: &str, s: &Settings, r: &RunParams) -> Result<String, String> {
    let mut v: Value =
        serde_yaml_ng::from_str(sub_yaml).map_err(|e| format!("订阅不是合法 YAML：{e}"))?;
    let m: &mut Mapping = v
        .as_mapping_mut()
        .ok_or("订阅顶层不是映射，不是 Clash 配置")?;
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
    serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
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

    #[test]
    fn rejects_non_mapping() {
        assert!(build("- a", &Settings::default(), &params()).is_err());
    }
}
