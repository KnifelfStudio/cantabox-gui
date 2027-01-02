//! 服务端强制覆盖（3a 设计 §5）。服务是 root 进程，不信调用方：托盘发来的最终配置在起内核前
//! 再清洗一遍，托盘自己生成的配置必须原样通过（见测试 `own_configs_pass_unchanged`）。
//!
//! 约束：release 下 panic=abort，服务一 panic 就是 root 进程退出，所以这里对任何形状的输入
//! 只返回 `Ok`/`Err`，不 `unwrap`、不对可能不是对象的值做 `[]` 赋值。
//! 输出一律是“解析后重新序列化”的结果：我们检查的就是内核读到的，数字写法（`010` 之类）、
//! 重复键这类解析器差异在重新序列化后不复存在。
use crate::config::{
    LAN_V4, LOOPBACK, RunParams, SPEED_TAG, STRIPPED, add_speed_listener, block_easytier,
    check_size, clean_tun, clean_tun_inbound, drop_provider_paths, expand_merge, mihomo_speed_port,
    reject_endpoint_inbound, sanitize_singbox, set_listen, singbox_speed_port, to_mihomo,
    tunnel_value,
};
use crate::kernel::Flavor;
use crate::store::{MAX_TUNNELS, Tunnel, check_tunnels};
use serde_json::{Map, Value as J, json};
use serde_yaml_ng::Value;
use std::path::{Component, Path};

/// 托盘写的那种样子的隧道（对象写法、只听本机、端口不低于 1024）才认，照它重新拼一份
fn loopback_tunnel(v: &Value) -> Option<Value> {
    let known = ["network", "address", "target", "proxy"];
    let keys_ok = v
        .as_mapping()?
        .keys()
        .all(|k| k.as_str().is_some_and(|k| known.contains(&k)));
    let network = v.get("network")?.as_sequence()?;
    let network: Vec<&str> = network.iter().map(Value::as_str).collect::<Option<_>>()?;
    let port = v.get("address")?.as_str()?;
    let port = port.strip_prefix(LOOPBACK)?.strip_prefix(':')?;
    let proxy = match v.get("proxy") {
        Some(p) => p.as_str()?,
        None => "",
    };
    let t = Tunnel {
        network: network.join("/"),
        port: port.parse().ok().filter(|_| !port.starts_with('+'))?,
        target: v.get("target")?.as_str()?.into(),
        proxy: proxy.into(),
    };
    let ok = keys_ok && check_tunnels(std::slice::from_ref(&t), [0; 3]).is_ok();
    ok.then(|| tunnel_value(&t))
}

/// 控制端口与三个入口端口必须 ≥ 1024：root 能绑特权端口（设计 §4.2）
fn user_port(what: &str, p: Option<u64>) -> Result<u64, String> {
    match p {
        Some(p) if (1024..=65535).contains(&p) => Ok(p),
        _ => Err(trf!(
            "{what} 必须是 1024–65535 的整数",
            "{what} must be an integer between 1024 and 65535"
        )),
    }
}

/// 控制接口的端口与密钥：root 不绑特权端口；空密钥 = 本机任何程序都能操作 root 内核的控制接口
pub fn check_control(port: u16, secret: &str) -> Result<(), String> {
    user_port(tr!("控制端口", "Control port"), Some(port.into()))?;
    if secret.is_empty() {
        return Err(tr!("控制密钥不能为空", "The control secret must not be empty").into());
    }
    Ok(())
}

/// 服务端强制覆盖（设计 §5）：删字段、强制监听面、校验端口与路径、tun/入站按白名单重建。
/// `p` 全由服务自己定：控制接口是服务与内核约定的，局域网地址、网卡、IPv6 是服务自己查到的，旁路由按请求给，
/// 配置里写的一律不算。
pub fn harden(f: Flavor, config: &str, p: &RunParams) -> Result<String, String> {
    check_control(p.controller_port, &p.secret)?;
    match f {
        Flavor::Mihomo => mihomo(config, p),
        Flavor::SingBox => singbox(config, p),
    }
}

/// provider 的 `path` 只能是服务目录里的相对路径：绝对路径、`~`、`..` 都能指到目录外
fn path_inside(p: &str) -> bool {
    !p.starts_with('~')
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

// ponytail: 字段清单来自 macOS 实测，Linux/Windows 只按文档补了 `iptables`、`external-controller-pipe`（见 `STRIPPED`），
// 没在这两个平台上实测过有没有别的会写文件或监听的键；升级路径：对着内核文档与源码再过一遍
fn mihomo(config: &str, p: &RunParams) -> Result<String, String> {
    let (port, secret) = (p.controller_port, p.secret.as_str());
    check_size(config)?;
    let mut v: Value = serde_yaml_ng::from_str(config).map_err(|e| {
        trf!(
            "配置不是合法 YAML：{e}",
            "The config is not valid YAML: {e}"
        )
    })?;
    // 托盘生成配置时已做过这一步；服务不信调用方，再做一遍
    expand_merge(&mut v)?;
    // 订阅外放行的第二样监听：节点测速的入口，照托盘写的样子重新拼
    let speed = mihomo_speed_port(&v).filter(|p| *p >= 1024);
    let m = v.as_mapping_mut().ok_or(tr!(
        "配置顶层不是映射",
        "The top level of the config is not a mapping"
    ))?;

    // 清单会删掉 `port`、`socks-port`（托盘靠它清掉订阅写的），所以先取出来，校验过再放回去
    let entries = ["mixed-port", "port", "socks-port"].map(|k| (k, m.remove(k)));
    // 流量隧道也开监听：只留托盘写的那种只听本机的
    let tunnels = m.remove("tunnels");
    let tunnels: Vec<Value> = tunnels
        .as_ref()
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(loopback_tunnel)
        .take(MAX_TUNNELS)
        .collect();
    for k in STRIPPED {
        m.remove(*k);
    }
    if !tunnels.is_empty() {
        m.insert("tunnels".into(), tunnels.into());
    }
    for (k, p) in entries {
        if let Some(p) = p {
            m.insert(k.into(), user_port(k, p.as_u64())?.into());
        }
    }
    // root 能绑 53
    if let Some(d) = m.get_mut("dns").and_then(Value::as_mapping_mut) {
        d.remove("listen");
    }
    // 实测 `ntp.write-to-system: true` 真的会改系统时间（设计 §6）；没有 ntp 就不新增键
    match m.get_mut("ntp") {
        Some(Value::Mapping(n)) => {
            n.insert("write-to-system".into(), false.into());
        }
        Some(_) => {
            m.remove("ntp");
        }
        None => {}
    }
    for k in ["proxy-providers", "rule-providers"] {
        let providers = m.get(k).and_then(Value::as_mapping).into_iter().flatten();
        for (name, p) in providers {
            // mihomo 按不区分大小写匹配 provider 的键名（实测 `Path`、`PATH` 都当 path 读），
            // 每个写法都查，不能让合格的那个掩护不合格的；ASCII 折叠就够（`path` 四个字母没有非 ASCII 的折叠对象）
            let paths = p.as_mapping().into_iter().flatten();
            for (key, path) in paths {
                if key.as_str().is_some_and(|s| s.eq_ignore_ascii_case("path"))
                    && !path.as_str().is_some_and(path_inside)
                {
                    let name = name.as_str().unwrap_or("?");
                    return Err(trf!(
                        "{k} 里 {name} 的 path 必须是不含 .. 的相对路径",
                        "In {k}, the path of {name} must be a relative path without .."
                    ));
                }
            }
        }
    }
    drop_provider_paths(m);
    block_easytier(m)?;
    // 只有开着的 tun 才按白名单留下；harden 自己不会把 TUN 打开
    match m.get("tun").and_then(Value::as_mapping) {
        Some(t) if t.get("enable") == Some(&Value::Bool(true)) => {
            let t = clean_tun(t, p.side_router());
            m.insert("tun".into(), t.into());
        }
        _ => {
            m.remove("tun");
        }
    }

    // 局域网开关是用户的选择，只收布尔值；听在哪由服务写
    let lan = m.get("allow-lan") == Some(&Value::Bool(true));
    set_listen(m, lan, &p.lan);
    if let Some(port) = speed {
        add_speed_listener(m, port);
    }
    m.insert(
        "external-controller".into(),
        format!("127.0.0.1:{port}").into(),
    );
    m.insert("secret".into(), secret.into());
    to_mihomo(&v)
}

fn singbox(config: &str, p: &RunParams) -> Result<String, String> {
    let (port, secret) = (p.controller_port, p.secret.as_str());
    // 入口只能整个听 0.0.0.0：旁路由时只听本机，同 `build_singbox`
    let lan_ok = !p.gateway;
    let v: J = serde_json::from_str(config).map_err(|e| {
        trf!(
            "配置不是合法 JSON：{e}",
            "The config is not valid JSON: {e}"
        )
    })?;
    // 与托盘共用：字段名大小写、顶层白名单、出站与端点的类型、ntp.write_to_system
    let mut out = sanitize_singbox(&v)?;
    reject_endpoint_inbound(&mut out);

    // 入站由服务重建：只放 tun（白名单）与三种入口端口（≥ 1024，只听本机或全部 IPv4 地址），
    // 每种至多一个，沿用原顺序与 tag
    let mut seen = Vec::new();
    let mut speed = false;
    let mut inbounds = Vec::new();
    let given = match v.get("inbounds") {
        None | Some(J::Null) => &[][..],
        Some(J::Array(a)) => a,
        Some(_) => return Err(tr!("inbounds 不是数组", "inbounds is not an array").into()),
    };
    for i in given {
        let kind = i
            .get("type")
            .and_then(J::as_str)
            .ok_or(tr!("入站缺少 type", "An inbound has no type"))?;
        // 节点测速的入口不占 `mixed` 的名额
        if let Some(port) = singbox_speed_port(i)
            && !std::mem::replace(&mut speed, true)
        {
            let port = user_port(SPEED_TAG, Some(port.into()))?;
            inbounds.push(
                json!({"type": "mixed", "tag": SPEED_TAG, "listen": LOOPBACK, "listen_port": port}),
            );
            continue;
        }
        if seen.contains(&kind) {
            return Err(trf!(
                "{kind} 入站最多一个",
                "At most one {kind} inbound is allowed"
            ));
        }
        seen.push(kind);
        let mut o = match kind {
            "tun" => match clean_tun_inbound(i, p.no_ipv6, p.side_router()) {
                J::Object(o) => o,
                _ => Map::new(), // clean_tun_inbound 总返回对象
            },
            "mixed" | "http" | "socks" => {
                let what = trf!(
                    "{kind} 入站的 listen_port",
                    "listen_port of the {kind} inbound"
                );
                let p = user_port(&what, i.get("listen_port").and_then(J::as_u64))?;
                let lan = lan_ok && i.get("listen").and_then(J::as_str) == Some(LAN_V4);
                let mut o = Map::new();
                o.insert("type".into(), kind.into());
                o.insert("listen".into(), if lan { LAN_V4 } else { LOOPBACK }.into());
                o.insert("listen_port".into(), p.into());
                o
            }
            _ => {
                return Err(trf!(
                    "不允许 {kind} 入站，只放行 tun、mixed、http、socks",
                    "Inbound {kind} is not allowed; only tun, mixed, http and socks are"
                ));
            }
        };
        match i.get("tag") {
            None => {}
            Some(J::String(t)) => {
                o.insert("tag".into(), t.clone().into());
            }
            Some(_) => {
                return Err(tr!("入站的 tag 不是字符串", "An inbound tag is not a string").into());
            }
        }
        inbounds.push(J::Object(o));
    }
    out.insert("inbounds".into(), J::Array(inbounds));

    // log.output 会写任意文件，只留级别与时间戳
    if let Some(l) = v.get("log").and_then(J::as_object) {
        let kept: Map<String, J> = l
            .iter()
            .filter(|(k, _)| matches!(k.as_str(), "level" | "timestamp"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        out.insert("log".into(), J::Object(kept));
    }

    // experimental 只留 clash_api（强制）与 cache_file（去掉 path）；v2ray_api、debug 能对外监听
    let mut exp = Map::new();
    exp.insert(
        "clash_api".into(),
        json!({"external_controller": format!("127.0.0.1:{port}"), "secret": secret}),
    );
    if let Some(c) = v["experimental"]["cache_file"].as_object() {
        let mut c = c.clone();
        c.remove("path");
        exp.insert("cache_file".into(), J::Object(c));
    }
    out.insert("experimental".into(), J::Object(exp));
    // ponytail: dns/route/outbounds 经 sanitize_singbox 原样放行，其中 `rule_set.path`、`certificate_path`、
    // ssh 出站 `private_key_path`、hosts 的 `path` 等会让 root 内核读任意文件，而这些路径来自远程订阅，不是同用户。
    // 目前没找到把文件内容带出去的强通道：它们只被当作 CA、规则集、hosts、ssh 密钥材料使用。
    // 收紧路径：在 sanitize_singbox 里要求 `path` 与 `*_path` 键是家目录内不含 `..` 的相对路径（同 mihomo 的 provider path）
    serde_json::to_string_pretty(&out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, RunParams, STRIPPED};
    use crate::kernel::Flavor::{Mihomo, SingBox};
    use crate::store::Settings;
    use serde_json::{Value as J, json};
    use serde_yaml_ng::Value;
    use std::net::Ipv4Addr;

    const PORT: u16 = 12345;
    const SECRET: &str = "sek";
    const LAN: [Ipv4Addr; 2] = [Ipv4Addr::new(192, 168, 1, 5), Ipv4Addr::new(10, 0, 0, 2)];

    fn y(s: &str) -> Value {
        serde_yaml_ng::from_str(s).unwrap()
    }

    fn hm(input: &str) -> Value {
        y(&harden(Mihomo, input, &params()).unwrap())
    }

    fn hm_err(input: &str) -> String {
        harden(Mihomo, input, &params()).unwrap_err()
    }

    fn hs(input: &str) -> J {
        serde_json::from_str(&harden(SingBox, input, &params()).unwrap()).unwrap()
    }

    fn hs_err(input: &str) -> String {
        harden(SingBox, input, &params()).unwrap_err()
    }

    /// 我们自己给节点集打开 UDP 的那句表达式放行（见 `config::FORCE_UDP`）；
    /// 多一句、少一个字、换个写法照旧整份拒绝
    #[test]
    fn only_our_udp_expression_gets_through() {
        let s = Settings {
            leftover_udp: "proxy".into(),
            ..tun(true)
        };
        let expr = config::FORCE_UDP;
        let sub = "proxies: []\nproxy-providers: {p: {type: http, url: u}}\n";
        let ours = config::build(sub, &s, &params()).unwrap();
        let out = y(&harden(Mihomo, &ours, &params()).unwrap());
        let p = &out["proxy-providers"]["p"];
        assert_eq!(p["override"]["override-expr"][0], expr);
        for bad in [
            json!([expr, ".udp = true"]),
            json!([expr, expr]),
            json!([&expr[1..]]),
            json!([format!("{expr} ")]),
            json!(expr),
            json!([]),
        ] {
            let sub = json!({"proxy-providers": {"p": {
                "type": "http", "url": "u", "override": {"override-expr": bad},
            }}})
            .to_string();
            for r in [
                config::build(&sub, &s, &params()),
                harden(Mihomo, &sub, &params()),
            ] {
                let e = r.unwrap_err();
                assert!(e.contains("override-expr"), "{sub}: {e}");
            }
        }
    }

    /// 流量隧道是唯一放行的订阅外监听：只认托盘写的那种样子，只听本机的非特权端口；不合的整条丢掉
    #[test]
    fn only_loopback_tunnels_survive() {
        let ok = "tunnels:
- {network: [tcp, udp], address: '127.0.0.1:6000', target: 'a.com:443', proxy: P}
- {network: [udp], address: '127.0.0.1:6001', target: '1.1.1.1:53'}
";
        assert_eq!(hm(ok)["tunnels"], y(ok)["tunnels"]);
        let merged = "a: &a {tunnels: [{network: [tcp], address: '127.0.0.1:6000', target: 'a.com:1'}, {network: [tcp], address: '0.0.0.0:6002', target: 'a.com:1'}]}\n<<: *a\n";
        assert_eq!(hm(merged)["tunnels"].as_sequence().unwrap().len(), 1);
        for bad in [
            "'tcp,127.0.0.1:6000,a.com:1,P'",
            "{network: [tcp], address: '0.0.0.0:6000', target: 'a.com:1'}",
            "{network: [tcp], address: '[::]:6000', target: 'a.com:1'}",
            "{network: [tcp], address: '127.0.0.1:53', target: 'a.com:1'}",
            "{network: [tcp], address: '127.0.0.1:+6000', target: 'a.com:1'}",
            "{network: [tcp], address: '127.0.0.1:6000', target: 'a.com'}",
            "{network: [], address: '127.0.0.1:6000', target: 'a.com:1'}",
            "{network: [sctp], address: '127.0.0.1:6000', target: 'a.com:1'}",
            "{network: tcp, address: '127.0.0.1:6000', target: 'a.com:1'}",
            "{network: [tcp], address: '127.0.0.1:6000', target: 'a.com:1', extra: 1}",
            "{network: [tcp], address: '127.0.0.1:6000', target: 'a.com:1', proxy: [P]}",
        ] {
            let out = hm(&format!("tunnels: [{bad}]\n"));
            assert!(out.get("tunnels").is_none(), "{bad}");
        }
    }

    /// 节点测速的入口：只认托盘写的那种只听本机、指给测速组的，多出来的键不带过去
    #[test]
    fn only_the_speed_entry_survives() {
        let ours = "{name: cantabox-speedtest, type: mixed, listen: 127.0.0.1, port: 6100, udp: false, proxy: CANTABOX-SPEEDTEST}";
        let more = ours.replace("udp: false", "udp: true, users: [{username: u}]");
        for given in [ours.to_string(), more] {
            let out = hm(&format!("listeners: [{given}]\n"));
            assert_eq!(out["listeners"], y(&format!("[{ours}]")), "{given}");
        }
        for (from, to) in [
            ("127.0.0.1", "0.0.0.0"),
            ("6100", "80"),
            ("6100", "'6100'"),
            ("name: cantabox-speedtest", "name: other"),
            ("type: mixed", "type: tproxy"),
            ("proxy: CANTABOX-SPEEDTEST", "proxy: DIRECT"),
        ] {
            let out = hm(&format!("listeners: [{}]\n", ours.replace(from, to)));
            assert!(out.get("listeners").is_none(), "{to}");
        }

        let user = r#"{"type": "mixed", "tag": "m", "listen_port": 7890}"#;
        let speed = r#"{"type": "mixed", "tag": "cantabox-speedtest", "listen": "127.0.0.1", "listen_port": 6100}"#;
        let with = |second: &str| format!(r#"{{"inbounds": [{user}, {second}]}}"#);
        let more = speed.replace("6100", r#"6100, "set_system_proxy": true"#);
        for given in [speed.to_string(), more] {
            let want: J = serde_json::from_str(speed).unwrap();
            assert_eq!(hs(&with(&given))["inbounds"][1], want, "{given}");
        }
        // 对外听的、换了名字的按普通入站算：已经有一个 mixed 了
        for bad in [
            speed.replace("127.0.0.1", "0.0.0.0"),
            speed.replace("cantabox-speedtest", "other"),
            speed.replace("6100", "80"),
            format!("{speed}, {speed}"),
        ] {
            hs_err(&with(&bad));
        }
    }

    #[test]
    fn mihomo_forces_listeners() {
        // STRIPPED 的每一项都塞进输入（迭代常量，清单加项时测试自动跟上），再加上 harden 自己多删的
        const EXTRA: &[&str] = &[
            "listeners",
            "tunnels",
            "ss-config",
            "vmess-config",
            "tuic-server",
            "iptables",
            "external-controller-pipe",
            "geox-url",
            "geo-auto-update",
            "geo-update-interval",
        ];
        let mut keys: Vec<&str> = STRIPPED.iter().chain(EXTRA).copied().collect();
        // 这两个端口校验后留下（见 `ports_and_lan`）
        keys.retain(|k| !["port", "socks-port"].contains(k));
        keys.sort_unstable();
        keys.dedup(); // YAML 不允许重复键
        let junk: String = keys.iter().map(|k| format!("{k}: x\n")).collect();
        let out = hm(&format!(
            r#"
{junk}
external-controller: 0.0.0.0:9090
bind-address: "*"
mixed-port: 7890
dns: {{enable: true, listen: 0.0.0.0:53, enhanced-mode: fake-ip}}
ntp: {{enable: true, write-to-system: true, server: time.apple.com}}
proxies: []
"#
        ));
        assert_eq!(out["external-controller"], "127.0.0.1:12345");
        assert_eq!(out["secret"], "sek");
        assert_eq!(out["allow-lan"], false);
        assert_eq!(out["bind-address"], "127.0.0.1");
        assert_eq!(out["mixed-port"], 7890);
        for k in &keys {
            // secret 在 STRIPPED 里但随后被强制写成参数值
            if *k != "secret" {
                assert!(out.get(*k).is_none(), "{k} 应被删除");
            }
        }
        assert!(out["dns"].get("listen").is_none());
        assert_eq!(out["dns"]["enable"], true);
        assert_eq!(out["dns"]["enhanced-mode"], "fake-ip");
        assert_eq!(out["ntp"]["write-to-system"], false);
        assert_eq!(out["ntp"]["enable"], true);
        assert_eq!(out["ntp"]["server"], "time.apple.com");
    }

    /// 局域网开关只认布尔值；听在哪由服务写，调用方写的不算
    #[test]
    fn lan_is_only_a_boolean() {
        for (given, lan) in [
            ("true", true),
            ("false", false),
            ("'true'", false),
            ("1", false),
            ("[true]", false),
            ("", false),
        ] {
            let out = hm(&format!(
                "allow-lan: {given}\nbind-address: 1.2.3.4\nlan-allowed-ips: ['::/0']\nskip-auth-prefixes: ['::/0']\nmixed-port: 7890\nlisteners: [{{name: x, type: mixed, listen: '::', port: 7890}}]\n"
            ));
            let want = if lan {
                "{allow-lan: true, bind-address: 127.0.0.1, external-controller: '127.0.0.1:12345', secret: sek, mixed-port: 7890, listeners: [
                    {name: lan-mixed-10.0.0.2, type: mixed, listen: 10.0.0.2, port: 7890, udp: true},
                    {name: lan-mixed-192.168.1.5, type: mixed, listen: 192.168.1.5, port: 7890, udp: true}]}"
            } else {
                "{allow-lan: false, bind-address: 127.0.0.1, external-controller: '127.0.0.1:12345', secret: sek, mixed-port: 7890}"
            };
            assert_eq!(out, y(want), "allow-lan: {given}");
        }
        for (listen, want) in [
            (r#""0.0.0.0""#, "0.0.0.0"),
            (r#""127.0.0.1""#, "127.0.0.1"),
            (r#""::""#, "127.0.0.1"),
            (r#""192.168.1.2""#, "127.0.0.1"),
            ("true", "127.0.0.1"),
            ("null", "127.0.0.1"),
        ] {
            for kind in ["mixed", "http", "socks"] {
                let out = hs(&format!(
                    r#"{{"inbounds": [{{"type": "{kind}", "listen": {listen}, "listen_port": 7890}}]}}"#
                ));
                assert_eq!(
                    out["inbounds"],
                    json!([{"type": kind, "listen": want, "listen_port": 7890}]),
                    "{listen}"
                );
            }
        }
    }

    #[test]
    fn mihomo_rejects_low_ports_and_escaping_paths() {
        for key in ["mixed-port", "port", "socks-port"] {
            // 字符串不算端口
            for bad in ["80", "0", "65536", "'7890'"] {
                let e = hm_err(&format!("{key}: {bad}"));
                assert!(e.contains(key) && e.contains("1024"), "{key} {bad}: {e}");
            }
            assert_eq!(hm(&format!("{key}: 7891"))[key], 7891);
        }
        assert!(
            harden(
                Mihomo,
                "mixed-port: 7890",
                &RunParams {
                    controller_port: 80,
                    ..params()
                }
            )
            .unwrap_err()
            .contains("1024")
        );
        assert!(
            harden(
                SingBox,
                "{}",
                &RunParams {
                    controller_port: 80,
                    ..params()
                }
            )
            .unwrap_err()
            .contains("1024")
        );
        // 没写 mixed-port 不算错（托盘总会写，但服务不替它补）
        assert!(hm("proxies: []").get("mixed-port").is_none());

        for kind in ["proxy-providers", "rule-providers"] {
            for bad in ["/etc/x", "../x", "a/../../x", "~/x", "./a/../../x"] {
                let e = hm_err(&format!("{kind}:\n  p: {{type: file, path: '{bad}'}}"));
                assert!(e.contains(kind) && e.contains("path"), "{kind} {bad}: {e}");
            }
            // mihomo 的 provider 解码按不区分大小写匹配键名（实测 `Path`、`PATH` 都当 path 读）
            for key in ["Path", "PATH", "pAtH"] {
                let e = hm_err(&format!("{kind}:\n  p: {{type: file, {key}: /etc/x}}"));
                assert!(e.contains(kind) && e.contains("path"), "{kind} {key}: {e}");
                assert!(hm_err(&format!("{kind}:\n  p: {{{key}: ../x}}")).contains("path"));
                assert!(hm_err(&format!("{kind}:\n  p: {{{key}: 5}}")).contains("path"));
            }
            // 同时写两个写法：每个都要查，合格的那个不能掩护不合格的
            for pair in [
                "{path: ./ok.yaml, Path: /etc/x}",
                "{Path: /etc/x, path: ./ok.yaml}",
                "{path: /etc/x, PATH: ./ok.yaml}",
            ] {
                assert!(
                    hm_err(&format!("{kind}:\n  p: {pair}")).contains("path"),
                    "{pair}"
                );
            }
            assert_eq!(
                hm(&format!("{kind}:\n  p: {{Path: ./ok.yaml}}"))[kind]["p"]["Path"],
                "./ok.yaml"
            );
            // path 不是字符串
            assert!(hm_err(&format!("{kind}:\n  p: {{path: 5}}")).contains("path"));
            assert!(hm_err(&format!("{kind}:\n  p: {{path: [a]}}")).contains("path"));
            // 合格的与没写 path 的都放行
            let ok = hm(&format!(
                "{kind}:\n  a: {{type: file, path: ./providers/a.yaml}}\n  b: {{type: http, url: 'https://x/y'}}\n  c: 5\n"
            ));
            assert_eq!(ok[kind]["a"]["path"], "./providers/a.yaml");
            // 会下载的不许指定存哪，能写到服务自己的 candidate.yaml 上（规则与边界见 config 里的测试）
            let http = "{type: http, url: 'https://x/y', path: ./candidate.yaml}";
            let ok = hm(&format!("{kind}:\n  p: {http}\n"));
            assert!(ok[kind]["p"].get("path").is_none());
        }
    }

    /// EasyTier 节点能让对端反向连进来（见 `config::block_easytier`）。托盘和服务两条路都要挡
    #[test]
    fn easytier_nodes_are_blocked() {
        let both = |sub: &str| {
            let tray = config::build(sub, &tun(true), &params());
            [tray, harden(Mihomo, sub, &params())]
        };
        for sub in [
            "proxies: [{name: a, type: easytier}]",
            "proxies: [{name: a, type: direct}, {name: b, type: EasyTier}]",
            // 内核先按 exclude-type 筛、再执行 override，表达式能在筛过之后把类型改回来
            "proxy-providers: {p: {type: http, url: u, override: {override-expr: ['.udp = true']}}}",
            "proxy-providers: {p: {type: http, url: u, Override: {Override-Expr: ['.udp = true']}}}",
        ] {
            for r in both(sub) {
                let e = r.unwrap_err();
                assert!(
                    e.contains("easytier") || e.contains("override-expr"),
                    "{sub}: {e}"
                );
            }
        }
        // provider 的正文我们看不到，靠内核按类型筛；订阅自己写的要留着
        for (given, want) in [
            ("", "easytier"),
            (", exclude-type: ss|http", "ss|http|easytier"),
            (", Exclude-Type: ss", "ss|easytier"),
            (", exclude-type: EasyTier|ss", "EasyTier|ss"),
            // 内核按 `|` 切开后不去空格
            (", exclude-type: 'ss| easytier'", "ss| easytier|easytier"),
            (", exclude-type: [1]", "easytier"),
        ] {
            let sub = format!(
                "proxy-providers: {{p: {{type: http, url: u, override: {{udp: true}}{given}}}}}"
            );
            for r in both(&sub) {
                let p = &y(&r.unwrap())["proxy-providers"]["p"];
                assert_eq!(p["exclude-type"], want, "{sub}");
                assert_eq!(p.as_mapping().unwrap().len(), 4, "{sub}");
            }
        }
        // 同类的 tailscale、zerotier 没有入向通道，照常能用
        for r in both("proxies: [{name: a, type: tailscale}, {name: b, type: zerotier}]") {
            r.unwrap();
        }
    }

    #[test]
    fn mihomo_whitelists_tun() {
        let out = hm(
            "tun: {enable: true, auto-route: false, auto-detect-interface: false, device: utun9, file-descriptor: 3, auto-redirect: true, stack: gvisor, mtu: 1400, dns-hijack: [\"any:53\"]}\nproxies: []",
        );
        let t = &out["tun"];
        for k in ["enable", "auto-route", "auto-detect-interface"] {
            assert_eq!(t[k], true, "{k}");
        }
        assert_eq!(t["stack"], "gvisor");
        assert_eq!(t["mtu"], 1400);
        for k in ["device", "file-descriptor", "auto-redirect"] {
            assert!(t.get(k).is_none(), "{k} 应被丢掉");
        }
        // 没写的取缺省，与托盘一致
        let t = &hm("tun: {enable: true}")["tun"];
        assert_eq!(t["stack"], "system");
        assert_eq!(t["dns-hijack"], y(r#"["any:53"]"#));
    }

    /// harden 自己不会把 TUN 打开：没开（或形状不对）的 tun 整个删掉，没有就不加
    #[test]
    fn mihomo_tun_only_kept_when_enabled() {
        for tun in [
            "tun: {enable: false, device: utun9}",
            "tun: {stack: system}",
            "tun: {enable: yes}",
            "tun: {enable: 'true'}",
            "tun: x",
            "tun: [1]",
            "tun:",
        ] {
            let out = hm(&format!("{tun}\nproxies: []"));
            assert!(out.get("tun").is_none(), "{tun}");
        }
        assert!(hm("proxies: []").get("tun").is_none());
    }

    #[test]
    fn mihomo_ntp_only_touched_when_present() {
        assert!(hm("proxies: []").get("ntp").is_none(), "不新增 ntp 键");
        assert_eq!(hm("ntp: {enable: false}")["ntp"]["write-to-system"], false);
        assert_eq!(
            hm("ntp: {write-to-system: true}")["ntp"]["write-to-system"],
            false
        );
        assert!(hm("ntp: 5").get("ntp").is_none(), "形状不对的 ntp 直接删");
        assert!(hm("ntp:").get("ntp").is_none());
    }

    #[test]
    fn mihomo_dns_only_loses_listen() {
        let d = &hm(
            "dns: {enable: true, listen: ':53', nameserver: [1.1.1.1], fake-ip-range: 198.18.0.1/16}",
        )["dns"];
        assert_eq!(
            *d,
            y("{enable: true, nameserver: [1.1.1.1], fake-ip-range: 198.18.0.1/16}")
        );
        // 不是映射的 dns 原样放着，内核自己会拒
        assert_eq!(hm("dns: x")["dns"], "x");
    }

    /// 合并键与标签：序列化回去后内核（Go 的 YAML）会把它们展开，能把被删的字段再带回来
    #[test]
    fn mihomo_merge_keys_and_tags_cannot_smuggle() {
        // 正常的合并键展开后交给内核，不留 `<<`
        let out =
            hm("base: &b {type: select, proxies: [a]}\nproxy-groups:\n  - {<<: *b, name: PROXY}\n");
        assert_eq!(
            out["proxy-groups"][0],
            y("{type: select, proxies: [a], name: PROXY}")
        );
        let text = harden(Mihomo, "x: &b {k: v}\ny: {<<: *b}\n", &params()).unwrap();
        assert!(!text.contains("<<"), "{text}");

        // 顶层合并键带 listeners
        let out = hm(
            "a: &a {listeners: [{name: l, type: mixed, port: 80}], tunnels: [x], redir-port: 2}\n<<: *a\n",
        );
        for k in ["listeners", "tunnels", "redir-port"] {
            assert!(out.get(k).is_none(), "{k}");
        }
        // 合并源里再套一层合并键：逐层展开，带进来的字段照样删掉
        let out = hm("a: &a {<<: {listeners: [1], redir-port: 2}}\n<<: *a\n");
        for k in ["<<", "listeners", "redir-port"] {
            assert!(out.get(k).is_none(), "{k}");
        }
        // 展不开的（映射的键里的 `<<`）拒绝而不是放过
        let e = hm_err("? {<<: {listeners: [1]}}\n: v\n");
        assert!(e.contains("<<"), "{e}");
        // 标签让 Go 的解析器照常按映射读
        assert!(hm_err("dns: !x {enable: true, listen: '0.0.0.0:53'}").contains("标签"));
        assert!(hm_err("a: !x {b: 1}").contains("标签"));
        // 合并键不是映射
        assert!(!hm_err("<<: 5").is_empty());
    }

    #[test]
    fn rejects_bad_params_and_garbage() {
        assert!(
            harden(
                Mihomo,
                "proxies: []",
                &RunParams {
                    controller_port: 1023,
                    ..params()
                }
            )
            .unwrap_err()
            .contains("1024")
        );
        assert!(
            harden(
                Mihomo,
                "proxies: []",
                &RunParams {
                    secret: String::new(),
                    ..params()
                }
            )
            .unwrap_err()
            .contains("密钥")
        );
        assert!(
            harden(
                SingBox,
                "{}",
                &RunParams {
                    secret: String::new(),
                    ..params()
                }
            )
            .unwrap_err()
            .contains("密钥")
        );
        assert!(
            harden(
                Mihomo,
                "proxies: []",
                &RunParams {
                    controller_port: 1024,
                    ..params()
                }
            )
            .is_ok()
        );
        for bad in ["- a", "5", "", "x: [", "~"] {
            assert!(harden(Mihomo, bad, &params()).is_err(), "{bad:?}");
        }
        for bad in ["[]", "5", "", "{", "null", "\"x\""] {
            assert!(harden(SingBox, bad, &params()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn singbox_rebuilds_inbounds() {
        let out = hs(r#"{"inbounds": [
            {"type": "mixed", "tag": "m", "listen": "10.0.0.1", "listen_port": 7890,
             "set_system_proxy": true, "users": [{"username": "a", "password": "b"}]},
            {"type": "tun", "tag": "t", "auto_redirect": true, "auto_route": false,
             "interface_name": "utun9", "platform": {"http_proxy": {"enabled": true}},
             "stack": "gvisor", "mtu": 1400}
          ], "outbounds": []}"#);
        assert_eq!(
            out["inbounds"],
            json!([
                {"type": "mixed", "tag": "m", "listen": "127.0.0.1", "listen_port": 7890},
                {"type": "tun", "tag": "t", "auto_route": true,
                 "address": ["172.19.0.1/30", "fdfe:dcba:9876::1/126"], "stack": "gvisor", "mtu": 1400}
            ])
        );

        for (inbound, want) in [
            (r#"{"type": "socks", "listen_port": 80}"#, "socks"),
            (r#"{"type": "http"}"#, "http"),
            (
                r#"{"type": "shadowsocks", "listen_port": 7890}"#,
                "shadowsocks",
            ),
            (r#"{"type": "redirect"}"#, "redirect"),
            (r#"{"type": "direct", "listen_port": 53}"#, "direct"),
            (r#"{"type": "mixed", "listen_port": 80}"#, "1024"),
            (r#"{"type": "mixed"}"#, "1024"),
            (r#"{"type": "mixed", "listen_port": "7890"}"#, "1024"),
            (r#"{"type": "mixed", "listen_port": 7890, "tag": 5}"#, "tag"),
            (r#"{"tag": "x"}"#, "type"),
            (r#"5"#, "type"),
        ] {
            let e = hs_err(&format!(r#"{{"inbounds": [{inbound}], "outbounds": []}}"#));
            assert!(e.contains(want), "{inbound}: {e}");
        }
        // 每种最多一个
        let t = r#"{"type": "tun"}"#;
        for kind in ["tun", "mixed", "http", "socks"] {
            let one = |port: u16| format!(r#"{{"type": "{kind}", "listen_port": {port}}}"#);
            let two = format!(r#"{{"inbounds": [{}, {}]}}"#, one(7890), one(7891));
            assert!(hs_err(&two).contains(kind));
        }
        // 没有入站、tag 缺省都放行；tun 不写 tag 就不补
        assert_eq!(hs(r#"{"outbounds": []}"#)["inbounds"], json!([]));
        assert_eq!(hs(r#"{"inbounds": null}"#)["inbounds"], json!([]));
        assert_eq!(
            hs(&format!(r#"{{"inbounds": [{t}]}}"#))["inbounds"][0]["tag"],
            J::Null
        );
    }

    #[test]
    fn singbox_reuses_sanitizer() {
        for (body, want) in [
            (r#"{"Outbounds": []}"#, "字段名"),
            (
                r#"{"outbounds": [{"type": "direct", "Tag": "x"}]}"#,
                "字段名",
            ),
            (r#"{"outbounds": [{"type": "tor"}]}"#, "tor"),
            (r#"{"endpoints": [{"type": "tailscale"}]}"#, "tailscale"),
            (r#"[]"#, "对象"),
        ] {
            let e = hs_err(body);
            assert!(e.contains(want), "{body}: {e}");
        }

        let out = hs(r#"{
          "$schema": "x",
          "services": [{"type": "api", "listen": "0.0.0.0"}],
          "ntp": {"enabled": true, "write_to_system": true},
          "log": {"level": "info", "output": "/tmp/x", "timestamp": false, "disabled": true},
          "outbounds": [{"type": "direct", "tag": "d"}],
          "route": {"final": "d"},
          "experimental": {
            "clash_api": {"external_controller": "0.0.0.0:9090", "secret": "x", "external_ui": "/tmp/ui", "default_mode": "x"},
            "cache_file": {"enabled": true, "path": "/tmp/c.db", "cache_id": "s", "store_fakeip": true},
            "v2ray_api": {"listen": "0.0.0.0:1"},
            "debug": {"listen": "0.0.0.0:2"}
          }
        }"#);
        assert!(out.get("$schema").is_none() && out.get("services").is_none());
        assert_eq!(out["ntp"], json!({"enabled": true}));
        assert_eq!(out["log"], json!({"level": "info", "timestamp": false}));
        assert_eq!(
            out["experimental"],
            json!({
                "clash_api": {"external_controller": "127.0.0.1:12345", "secret": "sek"},
                "cache_file": {"enabled": true, "cache_id": "s", "store_fakeip": true}
            })
        );
        assert_eq!(out["route"]["final"], "d");
        // 什么都没写：clash_api 仍强制写入（服务要靠它等内核起来），log 与 cache_file 不替它补
        let out = hs("{}");
        assert_eq!(
            out["experimental"],
            json!({"clash_api": {"external_controller": "127.0.0.1:12345", "secret": "sek"}})
        );
        assert!(out.get("log").is_none());
    }

    /// wireguard 端点是双向的（见 `config::reject_endpoint_inbound`）：对端发来的连接在第一条规则就要拒掉
    #[test]
    fn singbox_endpoint_inbound_is_rejected() {
        let sub = r#"{"endpoints": [{"type": "wireguard", "tag": "w"}, {"type": "wireguard"}, {"type": "wireguard", "tag": ""}],
            "outbounds": [], "route": {"rules": [{"action": "sniff"}]}}"#;
        // 没写 tag 的，sing-box 用它的序号当 tag
        let block = json!({"inbound": ["w", "1", "2"], "action": "reject"});
        let tray = |on| config::build_singbox(sub, &tun(on), &params(), "s").unwrap();
        for (body, len) in [
            (tray(false), 2),
            // 开 TUN 时多一条 DNS 劫持，也不能排在前面
            (tray(true), 3),
            (harden(SingBox, sub, &params()).unwrap(), 2),
        ] {
            let v: J = serde_json::from_str(&body).unwrap();
            assert_eq!(v["route"]["rules"][0], block, "{body}");
            assert_eq!(v["route"]["rules"].as_array().unwrap().len(), len, "{body}");
            assert_eq!(v["endpoints"][1]["tag"], "1");
        }
        // 形状不对的 route 不能让规则写不进去
        for route in ["null", "[]", r#"{"rules": null}"#, r#"{"rules": {}}"#] {
            let out = hs(&format!(
                r#"{{"endpoints": [{{"type": "wireguard", "tag": "w"}}], "route": {route}}}"#
            ));
            assert_eq!(out["route"]["rules"][0]["action"], "reject", "{route}");
        }
        assert!(hs(r#"{"endpoints": []}"#).get("route").is_none());
    }

    // ---- 契约：托盘自己生成的配置，服务不能拒绝，也不该改动 ----

    fn params() -> RunParams {
        RunParams {
            controller_port: PORT,
            secret: SECRET.into(),
            lan: LAN.into(),
            ..Default::default()
        }
    }

    /// 旁路由的机器多半还有一块接外网的网卡
    fn gw(on: bool) -> RunParams {
        RunParams {
            gateway: on,
            other_nics: vec!["ppp0".into(), "wlan0".into()],
            ..params()
        }
    }

    fn tun(on: bool) -> Settings {
        Settings {
            tun: on,
            ..Default::default()
        }
    }

    /// 托盘会发给服务的配置：TUN、局域网、单独端口、旁路由的全部组合
    fn tray_configs() -> Vec<(Flavor, String, String, bool)> {
        let rp = crate::config::relay::RelayParams {
            port: 4567,
            password: "pw".into(),
            controller_port: 4568,
            secret: "rs".into(),
        };
        // 后两个：内核读得出引号、认得转义，见 `config::to_mihomo`
        let plain = "proxies:\n  - {name: a, type: ss, server: 1.2.3.4, port: 1, cipher: aes-128-gcm, password: p}\n  - {name: '1_000', type: ss, server: 1.2.3.4, port: 1, cipher: aes-128-gcm, password: '2024-01-02'}\n  - {name: \"\\u0085\\u2028\\ufeff\\x7f\", type: ss, server: 1.2.3.4, port: 1, cipher: aes-128-gcm, password: '~'}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a]}\nrules:\n  - MATCH,PROXY\n";
        // 订阅里常见的相对路径 provider、dns 与 ntp 也不能被拒
        let providers = "proxies: []\nproxy-providers:\n  p: {type: http, url: 'https://x/y', path: ./providers/p.yaml}\nrule-providers:\n  r: {type: file, path: ./rules/r.yaml, behavior: domain}\nntp: {enable: true, write-to-system: false}\nrules: []\n";
        let relay = "cantabox: 1\nproxies:\n  - {name: n, type: naive, server: a, port: 1, username: u, password: p}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [n]}\nrules:\n  - MATCH,PROXY\n";
        let sb = r#"{
          "log": {"level": "info", "output": "/tmp/x"},
          "inbounds": [{"type": "tun", "tag": "t", "stack": "gvisor", "auto_redirect": true}, {"type": "mixed", "tag": "m"}],
          "outbounds": [{"type": "direct", "tag": "d"}, {"type": "block", "tag": "b"}, {"type": "socks", "tag": "n", "server": "127.0.0.1", "server_port": 1}],
          "route": {"final": "d", "rules": [{"inbound": "t", "outbound": "d"}]},
          "ntp": {"enabled": true, "write_to_system": true},
          "experimental": {"cache_file": {"path": "/tmp/c.db", "store_fakeip": true}}
        }"#;
        let wg = r#"{"endpoints": [{"type": "wireguard", "address": ["10.0.0.2/32"], "private_key": "kCWoTaz88Jga2t4faL/OoVxSs2CotZhVMxTB73oF8Hk=", "peers": []}], "outbounds": [{"type": "direct", "tag": "d"}]}"#;
        let mut all = Vec::new();
        for bits in 0..16 {
            let (tun, lan, ports) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
            // 旁路由只在开着 TUN 时有
            let gateway = bits & 8 != 0;
            if gateway && !tun {
                continue;
            }
            let params = || RunParams {
                gateway,
                speed_port: 6100,
                ..gw(gateway)
            };
            let s = Settings {
                tun,
                allow_lan: lan,
                http_port: if ports { 7891 } else { 0 },
                socks_port: if ports { 7892 } else { 0 },
                tunnels: vec![crate::store::Tunnel {
                    network: "tcp/udp".into(),
                    port: 6000,
                    target: "[2001:db8::1]:53".into(),
                    proxy: if ports {
                        "DIRECT".into()
                    } else {
                        String::new()
                    },
                }],
                ..Default::default()
            };
            let mihomo = |sub| config::build(sub, &s, &params()).unwrap();
            let cantabox = config::build_cantabox(relay, &s, &params(), &rp).unwrap();
            let singbox = |sub| config::build_singbox(sub, &s, &params(), "sub").unwrap();
            for (f, name, config) in [
                (Mihomo, "plain", mihomo(plain)),
                (Mihomo, "providers", mihomo(providers)),
                (Mihomo, "relay", cantabox.mihomo),
                (SingBox, "singbox", singbox(sb)),
                (SingBox, "endpoint", singbox(wg)),
            ] {
                all.push((
                    f,
                    format!("{name} tun={tun} lan={lan} ports={ports} gateway={gateway}"),
                    config,
                    gateway,
                ));
            }
        }
        all
    }

    fn parsed(f: Flavor, s: &str) -> J {
        match f {
            Mihomo => serde_json::to_value(y(s)).unwrap(),
            SingBox => serde_json::from_str(s).unwrap(),
        }
    }

    #[test]
    fn own_configs_pass_unchanged() {
        for (f, name, input, gateway) in tray_configs() {
            let out = harden(f, &input, &gw(gateway)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(parsed(f, &out), parsed(f, &input), "{name} 被改动");
            assert_eq!(harden(f, &out, &gw(gateway)).unwrap(), out, "{name} 不幂等");
        }
    }

    /// 要不要接管转发来的流量按请求定，配置里写的不算
    #[test]
    fn gateway_follows_the_request() {
        let m = |config: &str, gateway| {
            y(&harden(Mihomo, config, &gw(gateway)).unwrap())["tun"].clone()
        };
        let s = |config: &str, gateway| -> J {
            let out = harden(SingBox, config, &gw(gateway)).unwrap();
            serde_json::from_str::<J>(&out).unwrap()["inbounds"][0].clone()
        };
        for extra in ["", ", auto-redirect: true", ", auto-redirect: false"] {
            let config = format!("tun: {{enable: true{extra}}}");
            assert!(m(&config, false).get("auto-redirect").is_none(), "{extra}");
            assert_eq!(m(&config, true)["auto-redirect"], true, "{extra}");
        }
        for extra in [
            "",
            r#", "auto_redirect": true"#,
            r#", "auto_redirect": false"#,
        ] {
            let config = format!(r#"{{"inbounds": [{{"type": "tun"{extra}}}]}}"#);
            assert!(s(&config, false).get("auto_redirect").is_none(), "{extra}");
            assert_eq!(s(&config, true)["auto_redirect"], true, "{extra}");
        }
        // 没开 TUN 的，请求说是旁路由也不替它开
        assert!(m("proxies: []", true).is_null());
        assert!(s("{}", true).is_null());

        // 旁路由时 TUN 的名字由服务定（排除清单靠它认出内核自己的），别的时候不写
        let named = "tun: {enable: true, device: tun7}";
        let named_sb = r#"{"inbounds": [{"type": "tun", "interface_name": "tun7"}]}"#;
        assert!(m(named, false).get("device").is_none());
        assert_eq!(m(named, true)["device"], "cbxtun");
        assert!(s(named_sb, false).get("interface_name").is_none());
        assert_eq!(s(named_sb, true)["interface_name"], "cbxtun");

        // 内核只接管选定的网卡：排除清单是服务算的，配置里写的（排除、只接管哪些）都不算
        let others = serde_json::to_value(gw(true).other_nics).unwrap();
        let config = "tun: {enable: true, include-interface: [eth0], exclude-interface: [eth9]}";
        for gateway in [false, true] {
            let t = serde_json::to_value(m(config, gateway)).unwrap();
            assert!(t.get("include-interface").is_none(), "{t}");
            assert_eq!(
                t.get("exclude-interface"),
                gateway.then_some(&others),
                "{t}"
            );
        }
        let config = r#"{"inbounds": [{"type": "tun", "include_interface": ["eth0"], "exclude_interface": "eth9"}]}"#;
        for gateway in [false, true] {
            let t = s(config, gateway);
            assert!(t.get("include_interface").is_none(), "{t}");
            assert_eq!(
                t.get("exclude_interface"),
                gateway.then_some(&others),
                "{t}"
            );
        }
    }

    /// 旁路由时 sing-box 的入口只听本机：它只能整个听 0.0.0.0，拨号、VPN、容器的网卡一样够得着。
    /// 也不能绑在选定的网卡上（`bind_interface` 是 `SO_BINDTODEVICE`）：本机自己连 127.0.0.1 走的是 `lo`，会被拒。
    /// 配置里写的听哪不算
    #[test]
    fn gateway_keeps_singbox_entries_off_other_nics() {
        let config = r#"{"inbounds": [{"type": "mixed", "listen": "0.0.0.0", "listen_port": 7890, "bind_interface": "eth0"}]}"#;
        for (gateway, want) in [(false, LAN_V4), (true, LOOPBACK)] {
            let out: J =
                serde_json::from_str(&harden(SingBox, config, &gw(gateway)).unwrap()).unwrap();
            assert_eq!(
                out["inbounds"][0],
                json!({"type": "mixed", "listen": want, "listen_port": 7890}),
                "{gateway}"
            );
        }
    }

    /// 清洗后的配置还要能过真实内核的自检（没有内核就跳过，同 config 里的做法）
    #[test]
    fn hardened_configs_pass_kernel_check() {
        let find = |var: &str, name: &str| {
            let p = std::env::var_os(var)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("spikes/relay/bin")
                        .join(name)
                });
            p.exists().then_some(p)
        };
        let dir = tempfile::tempdir().unwrap();
        let mihomo = find("CANTABOX_MIHOMO", "mihomo");
        let singbox = find("CANTABOX_SINGBOX", "sing-box");
        if mihomo.is_none() || singbox.is_none() {
            eprintln!("部分跳过：找不到内核（设置 CANTABOX_MIHOMO / CANTABOX_SINGBOX）");
        }
        for (f, name, input, gateway) in tray_configs() {
            let Some(bin) = (match f {
                Mihomo => &mihomo,
                SingBox => &singbox,
            }) else {
                continue;
            };
            // sing-box 在别的系统上自检就拒绝 `auto_redirect`
            if gateway && f == SingBox && !cfg!(target_os = "linux") {
                continue;
            }
            let cfg = dir
                .path()
                .join(format!("{f:?}-{}.cfg", name.replace(' ', "_")));
            let out = harden(f, &input, &gw(gateway)).unwrap();
            std::fs::write(&cfg, out).unwrap();
            crate::kernel::check(f, bin, dir.path(), &cfg)
                .unwrap_or_else(|e| panic!("{name}: {}", e.why));
        }
    }

    /// 服务是 root 进程、release 下 panic=abort：任何形状的输入都只能得到 Ok 或 Err，不能 panic
    #[test]
    fn weird_shapes_never_panic() {
        for body in [
            "tun: x",
            "tun: [1, 2]",
            "tun: {enable: [true]}",
            "tun: !x {enable: true}",
            "dns: x",
            "dns: [1]",
            "dns: {listen: [1]}",
            "ntp: [1]",
            "ntp: !x {write-to-system: true}",
            "proxy-providers: [1, 2]",
            "proxy-providers: x",
            "proxy-providers: {a: [1], b: x, c: null, d: {path: null}}",
            "rule-providers: {a: {path: {x: 1}}}",
            "listeners: 5",
            "tunnels: {a: b}",
            "mixed-port: [1]",
            "mixed-port: -5",
            "mixed-port: 1.5",
            "mixed-port: 99999999999999999999",
            "secret: [1]",
            "external-controller: {a: 1}",
            "? [a, b]\n: c",
            "? {a: 1}\n: c",
            "<<: [1]",
            "<<: [[1]]",
            "<<: [!x {a: 1}]",
            "- - - - a",
            "&a [*a]",
            "a: &a [*a]",
            "!!binary x",
            "---\n---\n",
            "\u{feff}a: 1",
            "a: \u{0}",
        ] {
            let _ = harden(Mihomo, body, &params());
        }
        // 别名炸弹：展开之前就拒绝（`config::check_size`）。序列化库自己只按事件数的 100 倍限制展开次数，拦不住第二个
        let (x, a) = ("x,".repeat(1000), "*a,".repeat(1000));
        let e = hm_err(&format!("a: &a [{x}]\nb: [{a}]\n"));
        assert!(e.contains("别名"), "{e}");
        let mut bomb = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..9 {
            let refs = vec![format!("*a{}", i - 1); 10].join(", ");
            bomb += &format!("a{i}: &a{i} [{refs}]\n");
        }
        assert!(harden(Mihomo, &bomb, &params()).is_err());
        for body in [
            r#"{"inbounds": {}}"#,
            r#"{"inbounds": "x"}"#,
            r#"{"inbounds": [1, null, [], "x", {}]}"#,
            r#"{"inbounds": [{"type": ["tun"]}]}"#,
            r#"{"inbounds": [{"type": "tun", "tag": null}]}"#,
            r#"{"inbounds": [{"type": "mixed", "listen_port": -1}]}"#,
            r#"{"inbounds": [{"type": "mixed", "listen_port": 1.5}]}"#,
            r#"{"inbounds": [{"type": "mixed", "listen_port": 99999999999999999999}]}"#,
            r#"{"log": "x"}"#,
            r#"{"log": [1]}"#,
            r#"{"log": null}"#,
            r#"{"experimental": 5}"#,
            r#"{"experimental": {"cache_file": 5}}"#,
            r#"{"experimental": {"cache_file": null, "clash_api": []}}"#,
            r#"{"endpoints": [1]}"#,
            r#"{"endpoints": {"type": "wireguard"}}"#,
            r#"{"outbounds": [1, null, "tor"]}"#,
            r#"{"outbounds": {"type": "tor"}}"#,
            r#"{"ntp": 5}"#,
            r#"{"ntp": [1]}"#,
            r#"{"route": 5}"#,
            "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]",
            "{\"a\": 1, \"a\": 2}",
            "\u{feff}{}",
        ] {
            let _ = harden(SingBox, body, &params());
        }
    }
}
