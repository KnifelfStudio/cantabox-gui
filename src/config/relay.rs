//! 兼容模式（设计 §6）：哪些节点交给 sing-box 中转、怎么转。纯函数，不碰进程与文件。
use crate::kernel::free_port;
use crate::store::random_hex;
use serde_json::{Value as J, json};
use serde_yaml_ng::{Mapping, Value};

/// 每次应用配置时重新生成：端口与密码每次启动随机，本机其他程序用不了（§6）
#[derive(Clone)]
pub struct RelayParams {
    pub port: u16,
    pub password: String,
    /// sing-box 的 clash_api：只用来判断存活和托盘重启后接管
    pub controller_port: u16,
    pub secret: String,
}

impl RelayParams {
    pub fn fresh() -> Self {
        Self {
            port: free_port(),
            password: random_hex(16),
            controller_port: free_port(),
            secret: random_hex(16),
        }
    }
}

#[derive(Debug)]
pub struct Relay {
    pub singbox_json: String,
    /// 界面上的“兼容模式”原因，如 `naive ×2、snell ×1`
    pub summary: String,
}

fn name_of(n: &Mapping) -> &str {
    n.get("name").and_then(Value::as_str).unwrap_or("?")
}

fn text(n: &Mapping, k: &str) -> Result<String, String> {
    match n.get(k) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Value::Number(x)) => Ok(x.to_string()),
        _ => Err(trf!(
            "节点 {} 缺少 {k}",
            "Node {} is missing {k}",
            name_of(n)
        )),
    }
}

fn port(n: &Mapping) -> Result<u64, String> {
    n.get("port")
        .and_then(Value::as_u64)
        .ok_or_else(|| trf!("节点 {} 缺少 port", "Node {} is missing port", name_of(n)))
}

fn snell_version(n: &Mapping) -> Option<u64> {
    match n.get("version")? {
        Value::Number(x) => x.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// 一个要中转的节点；出站都不含 tag
struct Hit {
    /// 汇总里用的名称
    label: &'static str,
    out: J,
    /// UDP 优先走的出站，不通时退回 `out`；None 表示 UDP 也走 `out`
    udp_first: Option<J>,
}

/// 兼容模式的那张表（设计 §6）：加协议就加一行。
/// None 表示留给 mihomo，自检失败按原文报错，不自动转交。
fn convert(n: &Mapping) -> Result<Option<Hit>, String> {
    match n.get("type").and_then(Value::as_str) {
        Some("naive") => {
            let server = text(n, "server")?;
            let sni = text(n, "sni").unwrap_or_else(|_| server.clone());
            let mut o = json!({
                "type": "naive",
                "server": server,
                "server_port": port(n)?,
                "username": text(n, "username")?,
                "password": text(n, "password")?,
                "tls": {"enabled": true, "server_name": sni},
            });
            // 缺省开：naive 自己不转发 UDP，面板也不写这个字段。服务端不认 UoT 时 UDP 不通，但不会直连
            if n.get("udp-over-tcp").and_then(Value::as_bool) != Some(false) {
                o["udp_over_tcp"] = json!({"enabled": true});
            }
            let mut quic = o.clone();
            quic["quic"] = true.into();
            if let Ok(c) = text(n, "congestion-controller") {
                quic["quic_congestion_control"] = c.into();
            }
            // 没写 quic 时只有 UDP 优先走 QUIC：TCP 留在 HTTP/2 上，不受 UDP 被封、限速的影响
            let (out, udp_first) = match n.get("quic").and_then(Value::as_bool) {
                Some(true) => (quic, None),
                None if o.get("udp_over_tcp").is_some() => (o, Some(quic)),
                _ => (o, None),
            };
            Ok(Some(Hit {
                label: "naive",
                out,
                udp_first,
            }))
        }
        // mihomo 报 `userkey is only supported on version 6`，所以 v4/v5 带 userkey 的交给 sing-box，出站统一写 4
        Some("snell") if n.contains_key("userkey") && matches!(snell_version(n), Some(4 | 5)) => {
            let mut o = json!({
                "type": "snell",
                "server": text(n, "server")?,
                "server_port": port(n)?,
                "psk": text(n, "psk")?,
                "userkey": text(n, "userkey")?,
                "version": 4,
            });
            if let Some(ob) = n.get("obfs-opts").and_then(Value::as_mapping) {
                if let Ok(m) = text(ob, "mode") {
                    o["obfs_mode"] = m.into();
                }
                if let Ok(h) = text(ob, "host") {
                    o["obfs_host"] = h.into();
                }
            }
            Ok(Some(Hit {
                label: "snell",
                out: o,
                udp_first: None,
            }))
        }
        _ => Ok(None),
    }
}

/// 用第一个，不通时换下一个。没有测速结果时 urltest 用第一个，之后只有别的快出 50 毫秒（缺省容差）才换。
/// 间隔缺省 3 分钟，UDP 中途被封要断好几分钟，30 秒时实测断 31～61 秒；没 UDP 流量 1 分钟就停测。
/// ponytail: urltest 按延迟选、不认优先级：退回后要等 HTTP/2 比 QUIC 慢 50 毫秒以上才换回来
/// （实测 28～30 秒），两者一样快的线路会一直停在 HTTP/2。真要认优先级得换成 selector、由托盘测速切换
fn prefer_first(tag: &str, members: [&str; 2]) -> J {
    json!({
        "type": "urltest",
        "tag": tag,
        "outbounds": members,
        "url": "http://www.gstatic.com/generate_204",
        "interval": "30s",
        "idle_timeout": "1m",
    })
}

/// 第一个 IP 形式的服务器（DoH/DoT 地址不算），都没有用 223.5.5.5（§6 第 3 点）
fn pick_dns(root: &Mapping) -> String {
    let dns = root.get("dns").and_then(Value::as_mapping);
    ["proxy-server-nameserver", "default-nameserver"]
        .iter()
        .filter_map(|k| dns?.get(*k)?.as_sequence())
        .flatten()
        .filter_map(|v| v.as_str())
        .find(|s| s.parse::<std::net::IpAddr>().is_ok())
        .unwrap_or("223.5.5.5")
        .to_string()
}

/// 把命中表的节点就地换成同名 socks5（一律 `udp: true`），并生成 sing-box 配置。
/// 出错时 `root` 保持原样；没有命中返回 `Ok(None)`。
pub fn split(root: &mut Mapping, p: &RelayParams) -> Result<Option<Relay>, String> {
    let dns = pick_dns(root);
    let Some(proxies) = root.get_mut("proxies").and_then(Value::as_sequence_mut) else {
        return Ok(None);
    };
    let mut hits: Vec<(usize, Hit)> = Vec::new();
    for (i, n) in proxies.iter().enumerate() {
        let Some(m) = n.as_mapping() else { continue };
        if let Some(hit) = convert(m)? {
            if m.contains_key("dialer-proxy") {
                return Err(trf!(
                    "节点 {} 写了 dialer-proxy，兼容模式的中转节点不支持",
                    "Node {} uses dialer-proxy, which relay nodes in compatibility mode do not support",
                    name_of(m)
                ));
            }
            hits.push((i, hit));
        }
    }
    if hits.is_empty() {
        return Ok(None);
    }
    let (mut users, mut outbounds, mut rules) = (vec![], vec![], vec![]);
    let mut counts: Vec<(&str, usize)> = vec![];
    for (k, (i, mut hit)) in hits.into_iter().enumerate() {
        let user = format!("n{k}");
        let name = proxies[i]["name"].clone();
        let mut s = Mapping::new();
        for (key, val) in [
            ("name", name),
            ("type", "socks5".into()),
            ("server", "127.0.0.1".into()),
            ("port", p.port.into()),
            ("username", user.clone().into()),
            ("password", p.password.clone().into()),
            ("udp", true.into()),
        ] {
            s.insert(key.into(), val);
        }
        proxies[i] = Value::Mapping(s);
        hit.out["tag"] = user.clone().into();
        outbounds.push(hit.out);
        if let Some(mut quic) = hit.udp_first {
            let (first, group) = (format!("{user}-quic"), format!("{user}-udp"));
            quic["tag"] = first.clone().into();
            outbounds.push(quic);
            outbounds.push(prefer_first(&group, [&first, &user]));
            rules.push(json!({"auth_user": [user], "network": "udp", "action": "route", "outbound": group}));
        }
        users.push(json!({"username": user, "password": p.password}));
        rules.push(json!({"auth_user": [user], "action": "route", "outbound": user}));
        match counts.iter_mut().find(|c| c.0 == hit.label) {
            Some(c) => c.1 += 1,
            None => counts.push((hit.label, 1)),
        }
    }
    rules.push(json!({"action": "reject"}));
    let cfg = json!({
        "log": {"level": "warn"},
        "inbounds": [{
            "type": "socks", "tag": "in", "listen": "127.0.0.1",
            "listen_port": p.port, "users": users,
        }],
        "outbounds": &outbounds,
        // auto_detect_interface：出站绑物理网卡，TUN 下不回环；不写死网卡名（phase1 报告）
        "route": {
            "auto_detect_interface": true,
            "default_domain_resolver": "phys",
            "rules": rules,
        },
        "dns": {"servers": [{"type": "udp", "tag": "phys", "server": dns}]},
        "experimental": {"clash_api": {
            "external_controller": format!("127.0.0.1:{}", p.controller_port),
            "secret": p.secret,
        }},
    });
    Ok(Some(Relay {
        singbox_json: serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?,
        summary: counts
            .iter()
            .map(|(l, c)| format!("{l} ×{c}"))
            .collect::<Vec<_>>()
            .join(tr!("、", ", ")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value as J, json};
    use serde_yaml_ng::{Mapping, Value};

    fn rp() -> RelayParams {
        RelayParams {
            port: 4567,
            password: "pw".into(),
            controller_port: 4568,
            secret: "sek".into(),
        }
    }

    fn root(yaml: &str) -> Mapping {
        serde_yaml_ng::from_str::<Value>(yaml)
            .unwrap()
            .as_mapping()
            .unwrap()
            .clone()
    }

    /// 单个节点 → sing-box 出站（None 表示不转交）
    fn conv(node: &str) -> Option<J> {
        let mut r = root(&format!("proxies:\n  - {node}\n"));
        let relay = split(&mut r, &rp()).unwrap()?;
        let v: J = serde_json::from_str(&relay.singbox_json).unwrap();
        Some(v["outbounds"][0].clone())
    }

    #[test]
    fn table_rows() {
        let n = "type: naive, server: a, port: 1, username: u, password: p";
        assert!(conv(&format!("{{name: x, {n}}}")).is_some());
        let sn =
            |extra: &str| format!("{{name: x, type: snell, server: a, port: 1, psk: p{extra}}}");
        assert_eq!(conv(&sn(", userkey: k, version: 4")).unwrap()["version"], 4);
        assert_eq!(conv(&sn(", userkey: k, version: 5")).unwrap()["version"], 4);
        assert!(
            conv(&sn(", userkey: k, version: 6")).is_none(),
            "v6 留给 mihomo"
        );
        assert!(
            conv(&sn(", version: 5")).is_none(),
            "无 userkey 留给 mihomo"
        );
        assert!(
            conv(&sn(", userkey: k")).is_none(),
            "缺 version 留给 mihomo"
        );
        assert!(
            conv("{name: x, type: ss, server: a, port: 1, cipher: aes-128-gcm, password: p}")
                .is_none()
        );
        assert!(conv("{name: x, type: vmess, server: a, port: 1}").is_none());
    }

    #[test]
    fn naive_fields() {
        assert_eq!(
            conv("{name: 香港 naive, type: naive, server: hk.example.com, port: 443, username: alice, password: secret, quic: false}").unwrap(),
            json!({"type":"naive","tag":"n0","server":"hk.example.com","server_port":443,"username":"alice","password":"secret","tls":{"enabled":true,"server_name":"hk.example.com"},"udp_over_tcp":{"enabled":true}})
        );
        let o = conv("{name: x, type: naive, server: hk.example.com, port: 443, username: u, password: p, sni: s.example.com, quic: true, congestion-controller: bbr, udp-over-tcp: true}").unwrap();
        assert_eq!(o["tls"]["server_name"], "s.example.com");
        assert_eq!(o["quic"], true);
        assert_eq!(o["quic_congestion_control"], "bbr");
        assert_eq!(o["udp_over_tcp"], json!({"enabled": true}));
        let plain = conv("{name: x, type: naive, server: a, port: 1, username: u, password: p, quic: false, udp-over-tcp: false}").unwrap();
        assert!(
            plain.get("udp_over_tcp").is_none(),
            "写了 false 就不开，UDP 由 sing-box 拒绝"
        );
        assert!(plain.get("quic").is_none());
    }

    /// 没写 quic：TCP 走 HTTP/2；UDP 先走 QUIC，不通退回 HTTP/2。写了 true/false 就全用那一种（上面的 naive_fields）
    #[test]
    fn naive_without_quic_field_sends_only_udp_over_quic() {
        let relayed = |extra: &str| {
            let mut r = root(&format!(
                "proxies:\n  - {{name: x, type: naive, server: a, port: 1, username: u, password: p, congestion-controller: bbr{extra}}}\n"
            ));
            let relay = split(&mut r, &rp()).unwrap().unwrap();
            assert_eq!(relay.summary, "naive ×1", "一个节点只算一个");
            serde_json::from_str::<J>(&relay.singbox_json).unwrap()
        };
        let v = relayed("");
        let base = json!({"type":"naive","server":"a","server_port":1,"username":"u","password":"p","tls":{"enabled":true,"server_name":"a"},"udp_over_tcp":{"enabled":true}});
        let (mut quic, mut h2) = (base.clone(), base);
        h2["tag"] = "n0".into();
        quic["tag"] = "n0-quic".into();
        quic["quic"] = true.into();
        quic["quic_congestion_control"] = "bbr".into();
        let outs = v["outbounds"].as_array().unwrap();
        assert_eq!(outs[..2], [h2, quic]);
        assert_eq!(outs[2]["type"], "urltest");
        assert_eq!(outs[2]["tag"], "n0-udp");
        // 第一个是测速结果出来之前用的，必须是 QUIC
        assert_eq!(outs[2]["outbounds"], json!(["n0-quic", "n0"]));
        assert_eq!(
            v["route"]["rules"],
            json!([
                {"auth_user":["n0"],"network":"udp","action":"route","outbound":"n0-udp"},
                {"auth_user":["n0"],"action":"route","outbound":"n0"},
                {"action":"reject"}
            ])
        );
        // 关了 UDP 就用不上 QUIC，不多起一个出站
        let off = relayed(", udp-over-tcp: false");
        assert_eq!(off["outbounds"].as_array().unwrap().len(), 1);
        assert_eq!(off["route"]["rules"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn snell_fields() {
        assert_eq!(
            conv("{name: x, type: snell, server: jp.example.com, port: 8443, psk: p, userkey: k, version: 5, obfs-opts: {mode: http, host: h.example.com}}").unwrap(),
            json!({"type":"snell","tag":"n0","server":"jp.example.com","server_port":8443,"psk":"p","userkey":"k","version":4,"obfs_mode":"http","obfs_host":"h.example.com"})
        );
    }

    #[test]
    fn missing_required_field_names_the_node() {
        let mut r =
            root("proxies:\n  - {name: 坏的, type: naive, server: a, port: 1, username: u}\n");
        let e = split(&mut r, &rp()).unwrap_err();
        assert!(e.contains("坏的") && e.contains("password"), "{e}");
    }

    #[test]
    fn mihomo_side_is_socks5_udp_true_and_names_kept() {
        let mut r = root(
            "proxies:\n  - {name: 香港 naive, type: naive, server: a, port: 1, username: u, password: p}\n  - {name: ss1, type: ss, server: b, port: 2, cipher: aes-128-gcm, password: p}\n  - {name: 日本 snell, type: snell, server: c, port: 3, psk: p, userkey: k, version: 5}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [香港 naive, ss1, 日本 snell]}\n",
        );
        let before_groups = r["proxy-groups"].clone();
        let relay = split(&mut r, &rp()).unwrap().unwrap();
        assert_eq!(relay.summary, "naive ×1、snell ×1");
        assert_eq!(r["proxy-groups"], before_groups);
        let ps = r["proxies"].as_sequence().unwrap();
        let names: Vec<_> = ps.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["香港 naive", "ss1", "日本 snell"]);
        for (i, user) in [(0, "n0"), (2, "n1")] {
            let p = &ps[i];
            assert_eq!(p["type"], "socks5");
            assert_eq!(p["server"], "127.0.0.1");
            assert_eq!(p["port"], 4567);
            assert_eq!(p["username"], user);
            assert_eq!(p["password"], "pw");
            // udp: false 在规则模式会直连泄漏真实 IP（phase1 报告 §4），必须是布尔 true
            assert_eq!(p["udp"], Value::Bool(true));
        }
        assert_eq!(ps[1]["type"], "ss");
    }

    #[test]
    fn no_match_leaves_root_untouched() {
        let mut r = root(
            "proxies:\n  - {name: a, type: ss, server: b, port: 2, cipher: aes-128-gcm, password: p}\n",
        );
        let before = r.clone();
        assert!(split(&mut r, &rp()).unwrap().is_none());
        assert_eq!(r, before);
        let mut none = root("rules: []\n");
        assert!(split(&mut none, &rp()).unwrap().is_none());
    }

    #[test]
    fn dialer_proxy_rejected_only_for_relayed_nodes() {
        let mut r = root(
            "proxies:\n  - {name: 带链, type: naive, server: a, port: 1, username: u, password: p, dialer-proxy: x}\n",
        );
        let before = r.clone();
        let e = split(&mut r, &rp()).unwrap_err();
        assert!(e.contains("带链") && e.contains("dialer-proxy"), "{e}");
        assert_eq!(r, before, "报错时不改动配置");
        let mut ok = root(
            "proxies:\n  - {name: a, type: ss, server: b, port: 2, cipher: aes-128-gcm, password: p, dialer-proxy: x}\n",
        );
        assert!(split(&mut ok, &rp()).unwrap().is_none());
    }

    #[test]
    fn singbox_shape() {
        let mut r = root(
            "proxies:\n  - {name: a, type: naive, server: s1, port: 1, username: u, password: p, quic: false}\n  - {name: b, type: snell, server: s2, port: 2, psk: p, userkey: k, version: 4}\n",
        );
        let relay = split(&mut r, &rp()).unwrap().unwrap();
        let v: J = serde_json::from_str(&relay.singbox_json).unwrap();
        let inb = &v["inbounds"][0];
        assert_eq!(inb["type"], "socks");
        assert_eq!(inb["listen"], "127.0.0.1");
        assert_eq!(inb["listen_port"], 4567);
        assert_eq!(
            inb["users"],
            json!([{"username":"n0","password":"pw"},{"username":"n1","password":"pw"}])
        );
        assert_eq!(
            v["route"]["rules"],
            json!([
                {"auth_user":["n0"],"action":"route","outbound":"n0"},
                {"auth_user":["n1"],"action":"route","outbound":"n1"},
                {"action":"reject"}
            ])
        );
        assert_eq!(v["route"]["auto_detect_interface"], true);
        assert_eq!(
            v["experimental"]["clash_api"]["external_controller"],
            "127.0.0.1:4568"
        );
        assert_eq!(v["experimental"]["clash_api"]["secret"], "sek");
    }

    #[test]
    fn dns_pick() {
        let node =
            "proxies:\n  - {name: a, type: naive, server: s, port: 1, username: u, password: p}\n";
        let dns_of = |extra: &str| {
            let mut r = root(&format!("{node}{extra}"));
            let relay = split(&mut r, &rp()).unwrap().unwrap();
            let v: J = serde_json::from_str(&relay.singbox_json).unwrap();
            assert_eq!(v["route"]["default_domain_resolver"], "phys");
            assert_eq!(v["dns"]["servers"][0]["tag"], "phys");
            v["dns"]["servers"][0]["server"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            dns_of(
                "dns:\n  proxy-server-nameserver: ['https://dns.example/q', 1.1.1.1]\n  default-nameserver: [9.9.9.9]\n"
            ),
            "1.1.1.1"
        );
        assert_eq!(dns_of("dns:\n  default-nameserver: [8.8.8.8]\n"), "8.8.8.8");
        assert_eq!(dns_of(""), "223.5.5.5");
        assert_eq!(
            dns_of("dns:\n  default-nameserver: ['https://x/q']\n"),
            "223.5.5.5"
        );
    }
}
