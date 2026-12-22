//! 订阅内容 + 客户端设置 → 内核配置（设计 §4）。纯函数。
//! 监听面（端口、控制接口、密钥）在订阅内容之后写入，订阅改不了。
use crate::store::Settings;
use serde_json::{Map, Value as J, json};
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
    if s.tun && relay.is_some() {
        // 兜底：sing-box 主要靠 auto_detect_interface 绑物理网卡不回环（phase1 报告），
        // 这条让万一进了 TUN 的 sing-box 流量也直连。
        // ponytail: 进程名写死 `sing-box`；Windows 上叫 `sing-box.exe`，做 Windows 阶段时按平台取
        let rules = m
            .entry("rules".into())
            .or_insert_with(|| Value::Sequence(vec![]));
        if let Some(r) = rules.as_sequence_mut() {
            r.insert(0, "PROCESS-NAME,sing-box,DIRECT".into());
        }
    }
    Ok(Built {
        mihomo: serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())?,
        relay,
    })
}

/// sing-box 解析键名不区分大小写（实测 1.14.10：`Type` 能盖掉 `type`），大写或非 ASCII 的写法能绕过
/// 下面按字段名做的过滤，一律拒绝。`headers`、`predefined` 是映射，里面的键是数据不是字段名。
fn check_keys(v: &J) -> Result<(), String> {
    match v {
        J::Object(m) => {
            for (k, v) in m {
                if !k.is_ascii() || k.bytes().any(|b| b.is_ascii_uppercase()) {
                    return Err(format!("订阅里的字段名 {k} 不是小写，拒绝使用"));
                }
                if k != "headers" && k != "predefined" {
                    check_keys(v)?;
                }
            }
        }
        J::Array(a) => a.iter().try_for_each(check_keys)?,
        _ => {}
    }
    Ok(())
}

/// 订阅原样带进来的顶层键；其余丢掉（`inbounds`、`log`、`experimental` 由下面重写）
const SINGBOX_KEPT: &[&str] = &[
    "dns",
    "ntp",
    "certificate",
    "http_clients",
    "endpoints",
    "outbounds",
    "route",
];

/// sing-box 类型（设计 §4、§8）。订阅是不可信内容，所以顶层按白名单取：监听面由客户端写，
/// 能执行程序、开远程访问或写任意路径的部分删掉或拒绝。全局脚本不作用于这里。
pub fn build_singbox(
    body: &str,
    s: &Settings,
    r: &RunParams,
    cache_id: &str,
) -> Result<String, String> {
    let v: J = serde_json::from_str(body).map_err(|e| format!("订阅不是合法 JSON：{e}"))?;
    check_keys(&v)?;
    let src = v
        .as_object()
        .ok_or("订阅顶层不是对象，不是 sing-box 配置")?;
    let mut out: Map<String, J> = src
        .iter()
        .filter(|(k, _)| SINGBOX_KEPT.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    // tor 出站能指定要运行的程序和参数
    let tor = |o: &J| o["type"].as_str() == Some("tor");
    if out
        .get("outbounds")
        .and_then(J::as_array)
        .is_some_and(|a| a.iter().any(tor))
    {
        return Err("订阅含 tor 出站（能执行本机程序），不支持".into());
    }
    // ponytail: 端点只放行 wireguard；tailscale 能开 SSH、openconnect 能跑外部脚本。要支持别的就逐个审字段
    for e in out
        .get_mut("endpoints")
        .and_then(J::as_array_mut)
        .into_iter()
        .flatten()
    {
        let t = e["type"].as_str().unwrap_or("?");
        if t != "wireguard" {
            return Err(format!("订阅含 {t} 端点，目前只支持 wireguard"));
        }
        if let Some(o) = e.as_object_mut() {
            o.remove("system"); // 建系统网卡
            o.remove("listen_port"); // 对外监听
        }
    }
    if let Some(n) = out.get_mut("ntp").and_then(J::as_object_mut) {
        n.remove("write_to_system"); // 改系统时钟
    }

    // 沿用订阅里的入站 tag，让按 `inbound` 匹配的路由与 DNS 规则继续生效
    let inbounds = src.get("inbounds").and_then(J::as_array);
    let tag = ["mixed", "http", "socks", "tun"]
        .iter()
        .find_map(|t| inbounds?.iter().find(|i| i["type"].as_str() == Some(t))?["tag"].as_str())
        .unwrap_or("mixed-in");
    out.insert(
        "inbounds".into(),
        json!([{"type": "mixed", "tag": tag, "listen": "127.0.0.1", "listen_port": s.mixed_port}]),
    );
    // log.output 会写任意文件，只留级别
    let level = v["log"]["level"].as_str().unwrap_or("warn");
    out.insert("log".into(), json!({"level": level, "timestamp": true}));

    let mut cache = v["experimental"]["cache_file"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    cache.remove("path");
    cache.insert("enabled".into(), true.into());
    // 按订阅分开缓存：两个订阅的同名策略组不互相带选择（设计 §11）
    cache.insert("cache_id".into(), cache_id.into());
    out.insert(
        "experimental".into(),
        json!({
            "clash_api": {
                "external_controller": format!("127.0.0.1:{}", r.controller_port),
                "secret": r.secret,
            },
            "cache_file": cache,
        }),
    );
    serde_json::to_string_pretty(&out).map_err(|e| e.to_string())
}

/// 这份配置是不是要开 TUN：决定内核由谁起（TUN 要 root 服务起，设计 §4.3）。
/// 解析失败当作不要，让后面的自检去报真正的格式错误。
// 引擎接线在后续任务；在那之前只有测试读
#[allow(dead_code)]
pub fn wants_tun(f: crate::kernel::Flavor, body: &str) -> bool {
    match f {
        crate::kernel::Flavor::Mihomo => {
            serde_yaml_ng::from_str::<Value>(body).is_ok_and(|v| v["tun"]["enable"] == true)
        }
        crate::kernel::Flavor::SingBox => serde_json::from_str::<J>(body).is_ok_and(|v| {
            v["inbounds"]
                .as_array()
                .is_some_and(|a| a.iter().any(|i| i["type"] == "tun"))
        }),
    }
}

/// mihomo `tun` 块的白名单（设计 §4.4、§5）：订阅是不可信内容，`device`、`file-descriptor`、
/// `auto-redirect` 等会改网卡名、接管别人的描述符或装 nftables 规则，一律丢掉。
/// 托盘生成配置与服务 `harden` 都调它，两边口径一致。
/// `stack` 缺省 `system`、`dns-hijack` 缺省 `["any:53"]`：都是第一阶段实测用的（phase1 报告）；
/// 没有 dns-hijack，缺省的 fake-ip DNS 收不到应用的查询。订阅明确写了（含空列表 = 不劫持）就照用。
pub(crate) fn clean_tun(t: &Mapping) -> Mapping {
    const KEPT: &[&str] = &[
        "stack",
        "mtu",
        "dns-hijack",
        "route-address",
        "route-exclude-address",
        "strict-route",
    ];
    let mut out = Mapping::new();
    for k in KEPT {
        if let Some(v) = t.get(*k) {
            out.insert((*k).into(), v.clone());
        }
    }
    out.entry("stack".into()).or_insert("system".into());
    out.entry("dns-hijack".into())
        .or_insert_with(|| Value::Sequence(vec!["any:53".into()]));
    for k in ["enable", "auto-route", "auto-detect-interface"] {
        out.insert(k.into(), true.into());
    }
    out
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
    if s.tun {
        let t = clean_tun(
            m.get("tun")
                .and_then(Value::as_mapping)
                .unwrap_or(&Mapping::new()),
        );
        m.insert("tun".into(), t.into());
        // fake-ip DNS 取值同 spikes/relay 里已验证的；订阅自己启用了 dns 就尊重它
        if m.get("dns").and_then(|d| d.get("enable")) != Some(&Value::Bool(true)) {
            m.insert(
                "dns".into(),
                serde_yaml_ng::from_str::<Value>(
                    "{enable: true, enhanced-mode: fake-ip, fake-ip-range: 198.18.0.1/16, \
                     default-nameserver: [223.5.5.5], nameserver: [223.5.5.5]}",
                )
                .expect("常量 YAML"),
            );
        }
    } else if let Some(t) = m.get_mut("tun").and_then(Value::as_mapping_mut) {
        // 没开 TUN 时内核在用户权限下跑，订阅自带的 tun 会让它起不来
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

    fn sb(body: &str) -> serde_json::Value {
        let out = build_singbox(body, &Settings::default(), &params(), "sub1").unwrap();
        serde_json::from_str(&out).unwrap()
    }

    fn sb_err(body: &str) -> String {
        build_singbox(body, &Settings::default(), &params(), "sub1").unwrap_err()
    }

    #[test]
    fn singbox_replaces_listeners_and_drops_unsafe_parts() {
        let out = sb(r#"{
          "$schema": "x",
          "log": {"level": "info", "output": "/tmp/x"},
          "ntp": {"enabled": true, "server": "a", "write_to_system": true},
          "inbounds": [{"type": "tun", "tag": "tun-in"}, {"type": "mixed", "tag": "m", "listen": "0.0.0.0", "set_system_proxy": true}],
          "outbounds": [{"type": "direct", "tag": "d", "headers": {"Host": "h"}}],
          "services": [{"type": "api", "listen": "0.0.0.0"}],
          "certificate_providers": [{"type": "acme", "data_directory": "/tmp"}],
          "network_namespaces": [{"type": "unshare", "pid_file": "/tmp/p"}],
          "route": {"final": "d"},
          "experimental": {
            "cache_file": {"path": "/tmp/c.db", "store_fakeip": true},
            "clash_api": {"external_controller": "0.0.0.0:9090", "external_ui": "/tmp/ui"},
            "v2ray_api": {"listen": "0.0.0.0:1"},
            "debug": {"listen": "0.0.0.0:2"}
          }
        }"#);
        assert_eq!(
            out["inbounds"],
            serde_json::json!([{"type": "mixed", "tag": "m", "listen": "127.0.0.1", "listen_port": 7890}]),
            "入站换成本地混合端口，沿用原 tag"
        );
        assert_eq!(
            out["experimental"],
            serde_json::json!({
                "clash_api": {"external_controller": "127.0.0.1:12345", "secret": "sek"},
                "cache_file": {"enabled": true, "store_fakeip": true, "cache_id": "sub1"}
            })
        );
        assert_eq!(
            out["log"],
            serde_json::json!({"level": "info", "timestamp": true})
        );
        assert_eq!(
            out["ntp"],
            serde_json::json!({"enabled": true, "server": "a"})
        );
        for k in [
            "$schema",
            "services",
            "certificate_providers",
            "network_namespaces",
        ] {
            assert!(out.get(k).is_none(), "{k} 应被删除");
        }
        assert_eq!(out["route"]["final"], "d");
        assert_eq!(out["outbounds"][0]["headers"]["Host"], "h");
    }

    #[test]
    fn singbox_defaults_without_optional_sections() {
        let out = sb(r#"{"outbounds": [{"type": "direct", "tag": "d"}]}"#);
        assert_eq!(out["inbounds"][0]["tag"], "mixed-in");
        assert_eq!(out["log"]["level"], "warn");
        assert_eq!(out["experimental"]["cache_file"]["enabled"], true);
        let tun_only = sb(r#"{"inbounds": [{"type": "tun", "tag": "tun-in"}], "outbounds": []}"#);
        assert_eq!(tun_only["inbounds"][0]["tag"], "tun-in");
    }

    #[test]
    fn singbox_rejects_exec_and_remote_access() {
        assert!(
            sb_err(r#"{"outbounds":[{"type":"tor","executable_path":"/bin/sh"}]}"#).contains("tor")
        );
        assert!(
            sb_err(r#"{"outbounds":[],"endpoints":[{"type":"tailscale","ssh_server":{}}]}"#)
                .contains("tailscale")
        );
        let out = sb(
            r#"{"outbounds":[],"endpoints":[{"type":"wireguard","tag":"w","system":true,"listen_port":5,"name":"utun9"}]}"#,
        );
        assert_eq!(
            out["endpoints"],
            serde_json::json!([{"type": "wireguard", "tag": "w", "name": "utun9"}])
        );
    }

    /// sing-box 解析键名不区分大小写（实测 1.14.10）：大写写法能绕过按字段名的过滤，一律拒绝
    #[test]
    fn singbox_rejects_case_tricks() {
        for body in [
            r#"{"outbounds":[{"type":"direct","tag":"x","Type":"tor"}]}"#,
            r#"{"outbounds":[],"experimental":{"cache_file":{"Path":"/tmp/x"}}}"#,
            r#"{"Services":[],"outbounds":[]}"#,
            r#"{"outbounds":[{"type":"direct","\u017fystem":true}]}"#,
        ] {
            assert!(sb_err(body).contains("字段名"), "{body}");
        }
    }

    fn tun_on() -> Settings {
        Settings {
            tun: true,
            ..Default::default()
        }
    }

    fn built(input: &str, s: &Settings) -> Value {
        serde_yaml_ng::from_str(&build(input, s, &params()).unwrap()).unwrap()
    }

    #[test]
    fn tun_on_forces_enable_and_whitelists_keys() {
        let out = built(
            "tun: {enable: false, auto-route: false, device: utun9, file-descriptor: 3, auto-redirect: true, stack: gvisor, mtu: 1400, dns-hijack: [\"any:53\"]}\nproxies: []",
            &tun_on(),
        );
        let t = &out["tun"];
        for k in ["enable", "auto-route", "auto-detect-interface"] {
            assert_eq!(t[k], true, "{k}");
        }
        assert_eq!(t["stack"], "gvisor");
        assert_eq!(t["mtu"], 1400);
        assert_eq!(t["dns-hijack"][0], "any:53");
        for k in ["device", "file-descriptor", "auto-redirect"] {
            assert!(t.get(k).is_none(), "{k} 应被丢掉");
        }
    }

    #[test]
    fn tun_on_without_tun_block_defaults_stack_system() {
        let out = built("proxies: []", &tun_on());
        assert_eq!(out["tun"]["stack"], "system");
        assert_eq!(out["tun"]["enable"], true);
        assert_eq!(out["tun"]["dns-hijack"][0], "any:53");
        assert_eq!(out["tun"]["dns-hijack"].as_sequence().unwrap().len(), 1);
    }

    #[test]
    fn clean_tun_dns_hijack_default_only_when_absent() {
        let tun = |y: &str| -> Mapping { serde_yaml_ng::from_str(y).unwrap() };
        let hijack = |y: &str| clean_tun(&tun(y))["dns-hijack"].clone();
        let seq = |y: &str| -> Value { serde_yaml_ng::from_str(y).unwrap() };
        assert_eq!(hijack("{}"), seq(r#"["any:53"]"#), "缺省劫持 any:53");
        assert_eq!(
            hijack("{dns-hijack: []}"),
            seq("[]"),
            "空列表 = 用户不要劫持，不补"
        );
        assert_eq!(
            hijack(r#"{dns-hijack: ["tcp://any:53"]}"#),
            seq(r#"["tcp://any:53"]"#)
        );
        // 服务端 harden 会对已清洗过的配置再调一次
        for y in ["{}", "{dns-hijack: []}", "{stack: gvisor, mtu: 1400}"] {
            let once = clean_tun(&tun(y));
            assert_eq!(clean_tun(&once), once, "{y}");
        }
    }

    #[test]
    fn tun_on_adds_default_dns_only_when_not_enabled() {
        let out = built("proxies: []", &tun_on());
        let d = &out["dns"];
        assert_eq!(d["enable"], true);
        assert_eq!(d["enhanced-mode"], "fake-ip");
        assert_eq!(d["fake-ip-range"], "198.18.0.1/16");
        assert_eq!(
            d["default-nameserver"],
            serde_yaml_ng::from_str::<Value>("[223.5.5.5]").unwrap()
        );
        assert_eq!(
            d["nameserver"],
            serde_yaml_ng::from_str::<Value>("[223.5.5.5]").unwrap()
        );

        let mine: Value =
            serde_yaml_ng::from_str("{enable: true, enhanced-mode: redir-host}").unwrap();
        let out = built(
            "dns: {enable: true, enhanced-mode: redir-host}\nproxies: []",
            &tun_on(),
        );
        assert_eq!(out["dns"], mine, "订阅已启用 dns 就原样不动");

        // 关 TUN 时不碰 dns，也不加 tun
        let out = built("proxies: []", &Settings::default());
        assert!(out.get("dns").is_none() && out.get("tun").is_none());
    }

    #[test]
    fn tun_with_relay_prepends_process_rule() {
        let input = "cantabox: 1\nproxies:\n  - {name: n, type: naive, server: a, port: 1, username: u, password: p}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [n]}\nrules:\n  - MATCH,PROXY\n";
        let rules = |s: &Settings, input: &str| -> Vec<String> {
            let b = build_cantabox(input, s, &params(), &rp()).unwrap();
            let out: Value = serde_yaml_ng::from_str(&b.mihomo).unwrap();
            out["rules"]
                .as_sequence()
                .map(|r| r.iter().map(|x| x.as_str().unwrap().to_string()).collect())
                .unwrap_or_default()
        };
        assert_eq!(
            rules(&tun_on(), input),
            ["PROCESS-NAME,sing-box,DIRECT", "MATCH,PROXY"]
        );
        assert_eq!(rules(&Settings::default(), input), ["MATCH,PROXY"]);
        // 没有中转节点就不加
        let plain = "cantabox: 1\nproxies: []\nrules:\n  - MATCH,DIRECT\n";
        assert_eq!(rules(&tun_on(), plain), ["MATCH,DIRECT"]);
    }

    #[test]
    fn wants_tun_cases() {
        use crate::kernel::Flavor::{Mihomo, SingBox};
        assert!(wants_tun(Mihomo, "tun: {enable: true}"));
        assert!(!wants_tun(Mihomo, "tun: {enable: false}"));
        assert!(!wants_tun(Mihomo, "tun: {stack: system}"));
        assert!(!wants_tun(Mihomo, "proxies: []"));
        assert!(!wants_tun(Mihomo, "- a"));
        assert!(!wants_tun(Mihomo, "tun: [: bad"));
        assert!(wants_tun(
            SingBox,
            r#"{"inbounds":[{"type":"mixed"},{"type":"tun"}]}"#
        ));
        assert!(!wants_tun(SingBox, r#"{"inbounds":[{"type":"mixed"}]}"#));
        assert!(!wants_tun(SingBox, r#"{"outbounds":[]}"#));
        assert!(!wants_tun(SingBox, "not json"));
        assert!(!wants_tun(SingBox, "[1]"));
    }

    #[test]
    fn rejects_non_mapping() {
        assert!(build("- a", &Settings::default(), &params()).is_err());
    }
}
