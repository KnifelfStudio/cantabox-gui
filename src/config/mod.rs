//! 订阅内容 + 客户端设置 → 内核配置（设计 §4）。纯函数。
//! 监听面（端口、控制接口、密钥）在订阅内容之后写入，订阅改不了。
pub(crate) mod mask;
pub(crate) mod overlay;
pub(crate) mod relay;
pub(crate) mod script;

use crate::kernel::Flavor;
use crate::store::{RuleOff, Settings};
use serde_json::{Map, Value as J, json};
use serde_yaml_ng::{Mapping, Value};
use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr};

#[derive(Clone, Default)]
pub struct RunParams {
    pub controller_port: u16,
    pub secret: String,
    /// 本机的局域网地址，局域网开着时 mihomo 逐个监听（见 `set_listen`）
    pub lan: Vec<Ipv4Addr>,
}

/// 订阅不得带进来的字段：额外监听端口与入站、外部界面目录、Unix 控制套接字、本机代理认证等
pub(crate) const STRIPPED: &[&str] = &[
    "port",
    "socks-port",
    "redir-port",
    "tproxy-port",
    "external-ui",
    "external-ui-url",
    "external-ui-name",
    "external-controller-unix",
    // Windows 的命名管道控制接口：不受 `external-controller` 约束（3b 设计 §3）
    "external-controller-pipe",
    "external-controller-tls",
    "external-controller-cors",
    "secret",
    "authentication",
    // 谁能从局域网连进来由客户端定（`set_listen`）
    "lan-allowed-ips",
    "lan-disallowed-ips",
    "skip-auth-prefixes",
    // 通用入站监听：监听地址由订阅自己定，远程订阅方能在用户态开出无认证的 0.0.0.0 监听；
    // 本机入口只有客户端自己的 mixed-port（设计 §4：监听面归客户端，订阅不可信）。
    // 代价：靠订阅自带 listeners 的人会失去它们，桌面客户端可以接受
    "listeners",
    "tunnels",
    // mihomo 1.19.35 仍有的内置服务端：按配置里的地址开监听，不受 `bind-address`/`allow-lan` 约束，
    // root 下还能绑特权端口（3a 设计 §5 实测）
    "ss-config",
    "vmess-config",
    "tuic-server",
    // Linux：root 下 mihomo 会自己装 iptables 规则去接 redir/tproxy 端口——端口已被我们删掉，
    // 规则却还在，等于把流量黑洞化（3b 设计 §3）
    "iptables",
    // 内核会按订阅给的地址下载，覆盖家目录里所有订阅共用的地理数据：换回别的订阅后 GEOSITE、GEOIP
    // 规则仍按它的内容走（实测）。地理数据只随应用升级更新（6a 设计 §3.2）
    "geox-url",
    "geo-auto-update",
    "geo-update-interval",
    // 超集标记在交给 mihomo 前要去掉（设计 §5）
    "cantabox",
];

/// 展开 YAML 合并键 `<<`，展开后仍有的 `<<` 与任何 YAML 标签一律拒绝（设计 §5）。
/// 不展开的话，内核（Go 的 YAML 解析）会把 `<<` 块再合并回来，带回我们刚删掉的 `socks-port`、`listeners` 等；
/// 标签则让 `dns: !x {listen: ..}` 这类写法在我们眼里不是映射、躲过清洗，Go 解析器却照常按映射读。
/// 合并键本身不能一刀切拒绝：订阅里常用 `<<: *anchor` 写代理组模板，模板本身也常再 `<<: *base`（链式模板）。
/// 托盘解析订阅（`parse`）与服务 `harden` 都调它，两边口径一致。
pub(crate) fn expand_merge(v: &mut Value) -> Result<(), String> {
    // `apply_merge` 一遍展不完嵌套：合并源里的 `<<` 被并进来后留在原处，要再来一遍。
    // 返回 true = 剩下的是合并键，false = 标签
    fn leftover(v: &Value) -> Option<bool> {
        match v {
            Value::Mapping(m) => m.iter().find_map(|(k, v)| {
                if k.as_str() == Some("<<") {
                    Some(true)
                } else {
                    leftover(k).or_else(|| leftover(v))
                }
            }),
            Value::Sequence(s) => s.iter().find_map(leftover),
            Value::Tagged(_) => Some(false),
            _ => None,
        }
    }
    // 最多 8 遍，剩下的照旧拒绝：不可信输入（服务里是 root）上的工作量要有上限。
    // 一遍约把合并链的深度减半（并进来的 `<<` 的值在同一遍里也会被访问），解析器的嵌套上限 128 层之内都够；
    // 实际剩下的是 apply_merge 不进去的地方，如映射的键里的 `<<`
    for _ in 0..8 {
        v.apply_merge().map_err(|e| {
            trf!(
                "订阅的 YAML 合并键不合法：{e}",
                "Invalid YAML merge key in the subscription: {e}"
            )
        })?;
        if leftover(v) != Some(true) {
            break;
        }
    }
    match leftover(v) {
        Some(merge) => {
            let what = if merge {
                tr!(
                    "展不开的合并键 <<",
                    "merge keys (<<) that cannot be expanded"
                )
            } else {
                tr!("YAML 标签", "YAML tags")
            };
            Err(trf!(
                "订阅含 {what}，不支持",
                "The subscription contains {what}, which is not supported"
            ))
        }
        None => Ok(()),
    }
}

fn parse(sub_yaml: &str) -> Result<Value, String> {
    let mut v: Value = serde_yaml_ng::from_str(sub_yaml).map_err(|e| {
        trf!(
            "订阅不是合法 YAML：{e}",
            "The subscription is not valid YAML: {e}"
        )
    })?;
    if !v.is_mapping() {
        return Err(tr!(
            "订阅顶层不是映射，不是 Clash 配置",
            "Not a Clash config: the top level of the subscription is not a mapping"
        )
        .into());
    }
    expand_merge(&mut v)?;
    Ok(v)
}

/// 用户自己的改动出错在哪一份上
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Part {
    Sub,
    /// 全局覆写
    Global,
    /// 订阅自己的覆写
    Own,
    /// 第几个脚本，从 0 起
    Script(usize),
}

/// 用户自己的改动，按顺序作用于解析后的订阅：全局覆写 → 订阅自己的覆写 → 全局脚本。
/// 返回值再交给 `build` / `build_cantabox`，端口、密钥、TUN 由它们最后写入，这里改不了。
pub fn customize(
    sub_yaml: &str,
    global: Option<&str>,
    own: Option<&str>,
    scripts: &[script::Script],
    cantabox: bool,
) -> Result<String, (Part, String)> {
    let mut v = parse(sub_yaml).map_err(|e| (Part::Sub, e))?;
    if cantabox {
        // 在这里就查：后面哪一步把版本号去掉就查不出来了
        crate::subscription::check_version(&v).map_err(|e| (Part::Sub, e))?;
    }
    for (part, text) in [(Part::Global, global), (Part::Own, own)] {
        if let Some(text) = text {
            let o = overlay::parse(text).map_err(|e| (part, e))?;
            overlay::apply(v.as_mapping_mut().expect("parse 已确认是映射"), o);
        }
    }
    let v = script::run_all(scripts, v).map_err(|(i, e)| (Part::Script(i), e))?;
    serde_yaml_ng::to_string(&v).map_err(|e| (Part::Sub, e.to_string()))
}

/// 本机的一个入口端口
#[derive(Debug, PartialEq)]
pub(crate) struct Entry {
    pub port: u16,
    /// UDP 也由这个端口收
    pub udp: bool,
    /// 对局域网监听
    pub lan: bool,
}

/// 内核配置里的本机入口，起内核前逐个查占用。读不懂的不算，留给内核自己报
pub(crate) fn entries(f: Flavor, config: &str) -> Vec<Entry> {
    let port = |p: Option<u64>| u16::try_from(p?).ok();
    match f {
        Flavor::Mihomo => {
            let v: Value = serde_yaml_ng::from_str(config).unwrap_or_default();
            let lan = v.get("allow-lan") == Some(&true.into());
            [("mixed-port", true), ("port", false), ("socks-port", true)]
                .into_iter()
                .filter_map(|(k, udp)| {
                    let port = port(v.get(k)?.as_u64())?;
                    Some(Entry { port, udp, lan })
                })
                .collect()
        }
        Flavor::SingBox => {
            let v: J = serde_json::from_str(config).unwrap_or_default();
            let inbounds = v["inbounds"].as_array().into_iter().flatten();
            inbounds
                .filter_map(|i| {
                    Some(Entry {
                        port: port(i["listen_port"].as_u64())?,
                        udp: false,
                        lan: i["listen"] == LAN_V4,
                    })
                })
                .collect()
        }
    }
}

/// 兼容模式开着 TUN 时我们自己插在最前面的，见 `build_cantabox`
pub fn relay_rule() -> String {
    format!("PROCESS-NAME,{},DIRECT", Flavor::SingBox.exe())
}

/// 逗号两边的空格内核不管
fn tidy(rule: &str) -> String {
    let parts: Vec<_> = rule.split(',').map(str::trim).collect();
    parts.join(",")
}

pub fn same_rule(a: &str, b: &str) -> bool {
    tidy(a) == tidy(b)
}

fn is_match(rule: &str) -> bool {
    let kind = rule.split(',').next().unwrap_or_default().trim();
    kind.eq_ignore_ascii_case("MATCH")
}

/// 有没有兜底的 `MATCH`。没有的话一条都不给停用：正在兜底的可能就是要停用的那条
/// （`IP-CIDR,0.0.0.0/0`、`NETWORK`、逻辑规则、`SUB-RULE` 都能兜底），停了就直连（实测）
pub fn has_fallback<'a>(rules: impl IntoIterator<Item = &'a str>) -> bool {
    rules.into_iter().any(is_match)
}

/// 能不能停用。没有兜底的 `MATCH`，没匹配上的流量会直连；`relay_rule` 防的是中转绕回 TUN
pub fn can_turn_off(rule: &str) -> bool {
    !is_match(rule) && !same_rule(rule, &relay_rule())
}

/// 去掉停用的规则。不用内核的 `PATCH /rules/disable`：它只管到下次重载（实测）。
/// 不能停用的在这里再挡一次：记录在文件里，可能是手改的
pub fn without(yaml: String, off: &[RuleOff]) -> Result<String, String> {
    let off = off.iter().map(|r| &r.line).filter(|l| can_turn_off(l));
    let off: HashSet<String> = off.map(|l| tidy(l)).collect();
    if off.is_empty() {
        return Ok(yaml);
    }
    let mut v = parse(&yaml)?;
    let Some(rules) = v.get_mut("rules").and_then(Value::as_sequence_mut) else {
        return Ok(yaml);
    };
    if !has_fallback(rules.iter().filter_map(Value::as_str)) {
        return Ok(yaml);
    }
    let before = rules.len();
    rules.retain(|r| r.as_str().is_none_or(|r| !off.contains(&tidy(r))));
    if rules.len() == before {
        return Ok(yaml);
    }
    serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
}

pub fn build(sub_yaml: &str, s: &Settings, r: &RunParams) -> Result<String, String> {
    let mut v = parse(sub_yaml)?;
    apply_settings(v.as_mapping_mut().expect("parse 已确认是映射"), s, r)?;
    serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
}

#[derive(Debug)]
pub struct Built {
    pub mihomo: String,
    pub relay: Option<relay::Relay>,
}

/// CantaBox 类型（设计 §5、§6）：先检查格式版本，把 mihomo 不认的节点拆给 sing-box，再写入客户端设置。
pub fn build_cantabox(
    sub_yaml: &str,
    s: &Settings,
    r: &RunParams,
    rp: &relay::RelayParams,
) -> Result<Built, String> {
    let mut v = parse(sub_yaml)?;
    crate::subscription::check_version(&v)?;
    let m = v.as_mapping_mut().expect("parse 已确认是映射");
    let relay = relay::split(m, rp)?;
    apply_settings(m, s, r)?;
    if s.tun && relay.is_some() {
        // 兜底：sing-box 主要靠 auto_detect_interface 绑物理网卡不回环（phase1 报告），
        // 这条让万一进了 TUN 的 sing-box 流量也直连
        let rules = m
            .entry("rules".into())
            .or_insert_with(|| Value::Sequence(vec![]));
        if let Some(r) = rules.as_sequence_mut() {
            r.insert(0, relay_rule().into());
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
                    return Err(trf!(
                        "订阅里的字段名 {k} 不是小写，拒绝使用",
                        "Refusing the subscription: field name {k} is not lowercase"
                    ));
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

/// sing-box 订阅的共用清洗（设计 §4、§8）：整份拒绝大小写写法、顶层按白名单取、拒绝能执行程序的 `tor`
/// 出站与 wireguard 以外的端点、去掉 `ntp.write_to_system`。托盘生成配置与服务 `harden` 都调它，
/// 两边口径一致。入站、`log`、`experimental` 不在这里处理，由调用方按各自的权限重写。
pub(crate) fn sanitize_singbox(v: &J) -> Result<Map<String, J>, String> {
    check_keys(v)?;
    let src = v.as_object().ok_or(tr!(
        "订阅顶层不是对象，不是 sing-box 配置",
        "Not a sing-box config: the top level of the subscription is not an object"
    ))?;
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
        return Err(tr!("订阅含 tor 出站（能执行本机程序），不支持", "The subscription has a tor outbound (it can run local programs), which is not supported").into());
    }
    // ponytail: 端点只放行 wireguard；tailscale 能开 SSH、openconnect 能跑外部脚本。要支持别的就逐个审字段
    for (i, e) in out
        .get_mut("endpoints")
        .and_then(J::as_array_mut)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let t = e["type"].as_str().unwrap_or("?");
        if t != "wireguard" {
            return Err(trf!(
                "订阅含 {t} 端点，目前只支持 wireguard",
                "The subscription has a {t} endpoint; only wireguard is supported"
            ));
        }
        if let Some(o) = e.as_object_mut() {
            o.remove("system"); // 建系统网卡
            o.remove("listen_port"); // 对外监听
            // `reject_endpoint_inbound` 按 tag 拒绝，必须有；没写时 sing-box 自己也用序号
            if o.get("tag").and_then(J::as_str).is_none_or(str::is_empty) {
                o.insert("tag".into(), i.to_string().into());
            }
        }
    }
    if let Some(n) = out.get_mut("ntp").and_then(J::as_object_mut) {
        n.remove("write_to_system"); // 改系统时钟
    }
    Ok(out)
}

/// 路由规则。订阅可能把 `route`/`rules` 写成 `null` 等非预期形状（Go 的空切片），sing-box 自检照样放行，
/// 所以形状不对就整个换掉，保证我们的规则一定写得进去，不能“跳过”
fn route_rules(out: &mut Map<String, J>) -> &mut Vec<J> {
    let route = out.entry("route").or_insert(J::Null);
    if !route.is_object() {
        *route = json!({});
    }
    let rules = &mut route["rules"];
    if !rules.is_array() {
        *rules = json!([]);
    }
    rules.as_array_mut().expect("上面已保证是数组")
}

/// 拒绝从 wireguard 端点进来的连接。隧道是双向的：对端（订阅方定的）发起的连接也走路由规则，
/// 落到直连出站就进了本机回环和局域网（实测 1.14.10），而且订阅一启用隧道就建立，不用选节点。
/// 我们自己经隧道发出去的不受影响（实测）。必须是第一条，所以在别的规则都写完之后调；
/// 托盘生成配置与服务 `harden` 都调它，重复调结果不变
pub(crate) fn reject_endpoint_inbound(out: &mut Map<String, J>) {
    let endpoints = out.get("endpoints").and_then(J::as_array);
    let tags: Vec<J> = endpoints
        .into_iter()
        .flatten()
        .filter_map(|e| e.get("tag").cloned())
        .collect();
    if tags.is_empty() {
        return;
    }
    let block = json!({"inbound": tags, "action": "reject"});
    let rules = route_rules(out);
    rules.retain(|r| *r != block);
    rules.insert(0, block);
}

/// sing-box `tun` 入站的白名单（设计 §4.4、§5）：订阅是不可信内容，`auto_redirect` 会装 nftables 规则、
/// `platform`、`set_system_proxy`、`interface_name` 等会改系统设置或网卡名，一律丢掉。
/// 托盘生成配置与服务 `harden` 都调它。`tag` 由调用方定（要沿用订阅里的，让按 `inbound` 匹配的规则继续生效）。
/// `address` 缺省 `172.19.0.1/30`、`stack` 缺省 `system`：与 mihomo 一侧的取值一致（phase1 报告）。
pub(crate) fn clean_tun_inbound(i: &J) -> J {
    const KEPT: &[&str] = &[
        "address",
        "mtu",
        "stack",
        "route_address",
        "route_exclude_address",
        "strict_route",
    ];
    let mut out = Map::new();
    for k in KEPT {
        if let Some(v) = i.get(*k) {
            out.insert((*k).into(), v.clone());
        }
    }
    out.entry("address")
        .or_insert_with(|| json!(["172.19.0.1/30"]));
    out.entry("stack").or_insert_with(|| "system".into());
    out.insert("type".into(), "tun".into());
    out.insert("auto_route".into(), true.into());
    J::Object(out)
}

/// sing-box 类型（设计 §4、§8）。订阅是不可信内容，所以顶层按白名单取：监听面由客户端写，
/// 能执行程序、开远程访问或写任意路径的部分删掉或拒绝。全局脚本不作用于这里。
pub fn build_singbox(
    body: &str,
    s: &Settings,
    r: &RunParams,
    cache_id: &str,
) -> Result<String, String> {
    let v: J = serde_json::from_str(body).map_err(|e| {
        trf!(
            "订阅不是合法 JSON：{e}",
            "The subscription is not valid JSON: {e}"
        )
    })?;
    let mut out = sanitize_singbox(&v)?;

    // 沿用订阅里的入站 tag，让按 `inbound` 匹配的路由与 DNS 规则继续生效
    let inbounds = v.get("inbounds").and_then(J::as_array);
    let tag_of = |kinds: &[&str]| {
        kinds
            .iter()
            .find_map(|t| inbounds?.iter().find(|i| i["type"].as_str() == Some(t))?["tag"].as_str())
    };
    let tun_tag = s.tun.then(|| tag_of(&["tun"]).unwrap_or("tun-in"));
    // 开 TUN 时混合端口的 tag 不能再借 tun 的
    let mixed_tag = match tun_tag {
        Some(_) => tag_of(&["mixed", "http", "socks"]),
        None => tag_of(&["mixed", "http", "socks", "tun"]),
    };
    // sing-box 要求 tag 唯一。端点的也算：和端点同名的入站会被 `reject_endpoint_inbound` 整个挡掉
    let endpoints = out.get("endpoints").and_then(J::as_array);
    let mut used: Vec<String> = endpoints
        .into_iter()
        .flatten()
        .filter_map(|e| e["tag"].as_str())
        .chain(tun_tag)
        .map(String::from)
        .collect();
    let listen = if s.allow_lan { LAN_V4 } else { LOOPBACK };
    let mut list = Vec::new();
    for (kind, tag, port) in [
        ("mixed", mixed_tag.unwrap_or("mixed-in"), s.mixed_port),
        ("http", "http-in", s.http_port),
        ("socks", "socks-in", s.socks_port),
    ] {
        if port == 0 {
            continue;
        }
        let mut tag = tag.to_string();
        while used.contains(&tag) {
            tag.push_str("-local");
        }
        list.push(json!({"type": kind, "tag": tag, "listen": listen, "listen_port": port}));
        used.push(tag);
    }
    if let Some(tag) = tun_tag {
        // 订阅的 tun 入站只沿用白名单字段
        let sub_tun = inbounds.and_then(|a| a.iter().find(|i| i["type"] == "tun"));
        let mut tun = clean_tun_inbound(sub_tun.unwrap_or(&J::Null));
        tun["tag"] = tag.into();
        list.push(tun);
        let rules = route_rules(&mut out);
        // 没有劫持规则，进 TUN 的 DNS 查询没人接。按端口匹配：`protocol: dns` 要前面有 sniff 才认得出来，
        // 放在第一条永远不命中（实测）
        if !rules.iter().any(|x| x["action"] == "hijack-dns") {
            rules.insert(0, json!({"port": 53, "action": "hijack-dns"}));
        }
        // 绑物理网卡出站，sing-box 自己的流量才不会回环进 TUN（phase1 报告）
        out["route"]["auto_detect_interface"] = true.into();
    }
    out.insert("inbounds".into(), J::Array(list));
    reject_endpoint_inbound(&mut out);
    // log.output 会写任意文件，不沿用；级别见 `apply_settings` 里的 `log-level`
    out.insert("log".into(), json!({"level": "warn", "timestamp": true}));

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
pub fn wants_tun(f: Flavor, body: &str) -> bool {
    match f {
        Flavor::Mihomo => {
            serde_yaml_ng::from_str::<Value>(body).is_ok_and(|v| v["tun"]["enable"] == true)
        }
        Flavor::SingBox => serde_json::from_str::<J>(body).is_ok_and(|v| {
            v["inbounds"]
                .as_array()
                .is_some_and(|a| a.iter().any(|i| i["type"] == "tun"))
        }),
    }
}

/// mihomo `tun` 块的白名单（设计 §4.4、§5）：订阅是不可信内容，`device`、`file-descriptor`、
/// `auto-redirect` 等会改网卡名、接管别人的描述符或装 nftables 规则，一律丢掉。
/// 托盘生成配置与服务 `harden` 都调它，两边口径一致。
/// 不变式（这里与 `clean_tun_inbound` 都是）：永远不放行“接管继承来的描述符”的字段（mihomo `tun.file-descriptor`）。
/// macOS 上 accept 与设 CLOEXEC 是两步，服务起的内核可能继承到别的客户端连接的描述符，放行就等于让配置去接管它们。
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

/// 会联网下载的 provider 不许自己定存哪：内核把下载内容写到 `path`，指向我们的 `candidate.yaml`、`good.yaml`
/// 就能换掉已清洗、已自检的配置（实测能让订阅开出 0.0.0.0 监听）。去掉后内核按网址哈希自己存。
/// 只有 `type: file`（只读不写）才留；键名不区分大小写，每个写法都看，不能让一个掩护另一个
pub(crate) fn drop_provider_paths(m: &mut Mapping) {
    let is = |k: &Value, want: &str| k.as_str().is_some_and(|s| s.eq_ignore_ascii_case(want));
    for k in ["proxy-providers", "rule-providers"] {
        let Some(all) = m.get_mut(k).and_then(Value::as_mapping_mut) else {
            continue;
        };
        for p in all.values_mut().filter_map(Value::as_mapping_mut) {
            if p.iter()
                .any(|(k, v)| is(k, "type") && v.as_str() != Some("file"))
            {
                p.retain(|k, _| !is(k, "path"));
            }
        }
    }
}

/// 拒绝 mihomo 的 EasyTier 节点：它是组网，不是单向出站，对端能经它反向连进本机回环和局域网，还按订阅给的地址
/// 开监听（实测 1.19.35）。同类的 tailscale、zerotier 没有入向通道（看过同版本源码），照常放行。
/// provider 的正文由内核自己下载、我们看不到，靠 `exclude-type` 让内核筛掉。但内核先筛、再执行 `override`，
/// `override-expr` 能在筛过之后把类型改回来（实测），表达式又能拼字符串、没法静态判断，所以有它就整份拒绝。
/// 键名不区分大小写的理由同 `drop_provider_paths`。托盘生成配置与服务 `harden` 都调它
pub(crate) fn block_easytier(m: &mut Mapping) -> Result<(), String> {
    const TYPE: &str = "easytier";
    let is = |v: &Value, want: &str| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(want));
    let nodes = m.get("proxies").and_then(Value::as_sequence);
    if nodes
        .into_iter()
        .flatten()
        .filter_map(Value::as_mapping)
        .flatten()
        .any(|(k, v)| is(k, "type") && is(v, TYPE))
    {
        return Err(tr!(
            "订阅含 easytier 节点（对方能经它反向连进本机和局域网），不支持",
            "The subscription has an easytier node (the other side can use it to reach this computer and your local network), which is not supported"
        )
        .into());
    }
    fn has_expr(v: &Value) -> bool {
        match v {
            Value::Mapping(m) => m.iter().any(|(k, v)| {
                k.as_str()
                    .is_some_and(|k| k.eq_ignore_ascii_case("override-expr"))
                    || has_expr(v)
            }),
            Value::Sequence(s) => s.iter().any(has_expr),
            _ => false,
        }
    }
    let Some(all) = m.get_mut("proxy-providers").and_then(Value::as_mapping_mut) else {
        return Ok(());
    };
    for (name, p) in all.iter_mut() {
        if has_expr(p) {
            let name = name.as_str().unwrap_or("?");
            return Err(trf!(
                "proxy-providers 里 {name} 用了 override-expr（能改节点类型、绕过检查），不支持",
                "In proxy-providers, {name} uses override-expr (it can change node types and bypass checks), which is not supported"
            ));
        }
        let Some(p) = p.as_mapping_mut() else {
            continue;
        };
        let mut types: Vec<String> = p
            .iter()
            .filter(|(k, _)| is(k, "exclude-type"))
            .filter_map(|(_, v)| v.as_str())
            .flat_map(|v| v.split('|'))
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect();
        if !types.iter().any(|t| t.eq_ignore_ascii_case(TYPE)) {
            types.push(TYPE.into());
        }
        p.retain(|k, _| !is(k, "exclude-type"));
        p.insert("exclude-type".into(), types.join("|").into());
    }
    Ok(())
}

pub(crate) const LOOPBACK: &str = "127.0.0.1";
/// sing-box 的入站对局域网开着时听这个
pub(crate) const LAN_V4: &str = "0.0.0.0";

/// 三个入口端口听在哪（7b 设计 §2.2），端口写好之后调。托盘生成配置与服务 `harden` 都调它，
/// 订阅和调用方写的地址一律不算（`STRIPPED` 先删掉 `listeners`）。
/// 端口自己永远只听本机，局域网开着时再按 `addrs` 逐个加监听。不能听通配地址：mihomo 会连 IPv6 一起听
/// （`bind-address` 写 `0.0.0.0` 也一样），家用宽带的 IPv6 多半是公网地址，等于对公网开了个没有密码的代理；
/// `lan-allowed-ips` 只管 TCP，直接往端口发的 SOCKS UDP 包照样转发（实测 1.19.35）
pub(crate) fn set_listen(m: &mut Mapping, lan: bool, addrs: &[Ipv4Addr]) {
    // 听在哪不看它，留着给服务和 `entries` 认“局域网开着”
    m.insert("allow-lan".into(), lan.into());
    m.insert("bind-address".into(), LOOPBACK.into());
    if !lan {
        return;
    }
    let mut list = Vec::new();
    // 两块网卡可能有同一个地址，而监听的名字不能重
    for ip in addrs.iter().collect::<BTreeSet<_>>() {
        for (key, kind) in [
            ("mixed-port", "mixed"),
            ("port", "http"),
            ("socks-port", "socks"),
        ] {
            let Some(port) = m.get(key) else { continue };
            let fields: [(&str, Value); 5] = [
                ("name", format!("lan-{kind}-{ip}").into()),
                ("type", kind.into()),
                ("listen", ip.to_string().into()),
                ("port", port.clone()),
                ("udp", (kind != "http").into()),
            ];
            let fields = fields.map(|(k, v)| (Value::from(k), v));
            list.push(Value::Mapping(fields.into_iter().collect()));
        }
    }
    if !list.is_empty() {
        m.insert("listeners".into(), Value::Sequence(list));
    }
}

/// mihomo 配置里听着哪些局域网地址，和现在的一比就知道换没换网络
pub(crate) fn lan_listens(config: &str) -> BTreeSet<Ipv4Addr> {
    let v: Value = serde_yaml_ng::from_str(config).unwrap_or_default();
    let list = v.get("listeners").and_then(Value::as_sequence);
    list.into_iter()
        .flatten()
        .filter_map(|l| l.get("listen")?.as_str()?.parse().ok())
        .collect()
}

/// `ip` 是这份配置里内核临时编给域名的假地址：下次就换了，不能拿来写规则
pub(crate) fn is_fake_ip(config: &str, ip: IpAddr) -> bool {
    let v: Value = serde_yaml_ng::from_str(config).unwrap_or_default();
    let bits = |ip: IpAddr| match ip.to_canonical() {
        // 左对齐，v4、v6 就能用同一种比法
        IpAddr::V4(ip) => (u128::from(ip.to_bits()) << 96, 32),
        IpAddr::V6(ip) => (ip.to_bits(), 128),
    };
    ["fake-ip-range", "fake-ip-range6"].iter().any(|key| {
        let range = v.get("dns").and_then(|d| d.get(*key)?.as_str());
        let Some((net, len)) = range.and_then(|r| r.split_once('/')) else {
            return false;
        };
        let (Ok(net), Ok(len)) = (net.parse::<IpAddr>(), len.parse::<u32>()) else {
            return false;
        };
        let ((net, size), (ip, ip_size)) = (bits(net), bits(ip));
        // 移 128 位（/0）会溢出，得到 None：什么都算在内
        size == ip_size && len <= size && (net ^ ip).checked_shr(128 - len).unwrap_or(0) == 0
    })
}

/// 监听面在订阅内容之后写入，订阅改不了（设计 §4）。
fn apply_settings(m: &mut Mapping, s: &Settings, r: &RunParams) -> Result<(), String> {
    for k in STRIPPED {
        m.remove(*k);
    }
    drop_provider_paths(m);
    block_easytier(m)?;
    let mut set = |k: &str, val: Value| {
        m.insert(k.into(), val);
    };
    set("mixed-port", s.mixed_port.into());
    for (k, port) in [("port", s.http_port), ("socks-port", s.socks_port)] {
        if port != 0 {
            set(k, port.into());
        }
    }
    set_listen(m, s.allow_lan, &r.lan);
    let mut set = |k: &str, val: Value| {
        m.insert(k.into(), val);
    };
    set(
        "external-controller",
        format!("127.0.0.1:{}", r.controller_port).into(),
    );
    set("secret", r.secret.clone().into());
    set("mode", s.mode.clone().into());
    // 不沿用订阅的：日志文件不轮转，`info` 每个连接记一行，常驻几周能涨到几百 MB。
    // 日志页读控制接口的 `/logs`，不受它影响（实测）
    set("log-level", "warning".into());
    // 不然订阅能让内核在所有网卡上开一个 DNS 服务器
    if let Some(d) = m.get_mut("dns").and_then(Value::as_mapping_mut) {
        d.remove("listen");
    }
    // 内核缺省关：延迟会算上建连和握手，是开着它的 Clash Verge Rev 的两倍多
    if !m.contains_key("unified-delay") {
        m.insert("unified-delay".into(), true.into());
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 停用的规则去掉，空格不论；兜底的 `MATCH` 和我们自己插的那条，写在里面也不去
    #[test]
    fn without_cases() {
        let ours = relay_rule();
        let body = format!(
            "x: 1\nrules:\n  - DOMAIN,a.example,P\n  - '{ours}'\n  - 'DOMAIN , a.example , P'\n  - DOMAIN,a.example,Q\n  - MATCH,P\n"
        );
        let all = [
            "DOMAIN,a.example,P",
            &ours,
            "DOMAIN , a.example , P",
            "DOMAIN,a.example,Q",
            "MATCH,P",
        ];
        for (off, left) in [
            (vec![], &[0, 1, 2, 3, 4][..]),
            // 写了两遍的要都去掉，不然关了等于没关
            (vec!["DOMAIN,a.example,P"], &[1, 3, 4]),
            (vec!["DOMAIN,a.example,Q", "没有这条"], &[0, 1, 2, 4]),
            (vec!["MATCH,P", "match , P", &ours], &[0, 1, 2, 3, 4]),
        ] {
            let off: Vec<_> = off
                .into_iter()
                .map(|line| RuleOff {
                    line: line.into(),
                    at: 0,
                })
                .collect();
            let out = without(body.clone(), &off).unwrap();
            let v: Value = serde_yaml_ng::from_str(&out).unwrap();
            let want: Vec<_> = left.iter().map(|i| Value::from(all[*i])).collect();
            assert_eq!(v["rules"], Value::Sequence(want), "{off:?}");
            assert_eq!(v["x"], 1);
        }
        let off = ["DOMAIN,a.example,P", "NETWORK,TCP,P"].map(|line| RuleOff {
            line: line.into(),
            at: 0,
        });
        for none in [
            "proxies: []\n",
            "rules: null\n",
            "rules: []\n",
            // 没有兜底的 `MATCH`：兜底的可能就是要停用的这条，一条都不去
            "rules: [\"DOMAIN,a.example,P\", \"NETWORK,TCP,P\"]\n",
        ] {
            assert_eq!(without(none.into(), &off).unwrap(), none);
        }
    }
    use crate::store::Settings;
    use serde_yaml_ng::Value;

    fn params() -> RunParams {
        RunParams {
            controller_port: 12345,
            secret: "sek".into(),
            // 没排序、还有重的
            lan: ["192.168.1.5", "10.0.0.2", "192.168.1.5"]
                .map(|ip| ip.parse().unwrap())
                .into(),
        }
    }

    #[test]
    fn only_file_providers_keep_their_path() {
        for (p, kept) in [
            ("{type: http, url: u, path: ./good.yaml}", false),
            ("{type: http, url: u, Path: ./a, PATH: ./b}", false),
            ("{Type: http, url: u, path: ./a}", false),
            ("{type: http, Type: file, path: ./a}", false),
            ("{type: file, path: ./a}", true),
        ] {
            for k in ["proxy-providers", "rule-providers"] {
                let sub = format!("proxies: []\n{k}:\n  p: {p}\n");
                let out = build(&sub, &Settings::default(), &params()).unwrap();
                let v: Value = serde_yaml_ng::from_str(&out).unwrap();
                let has = v[k]["p"].as_mapping().unwrap().keys().any(|k| {
                    let k = k.as_str().unwrap();
                    k.eq_ignore_ascii_case("path")
                });
                assert_eq!(has, kept, "{k} {p}");
                assert!(v[k]["p"].as_mapping().unwrap().len() >= 2, "别的键要留着");
            }
        }
        // 形状不对的留给内核自检报错，这里不能崩
        for odd in ["null", "5", "[1]", "{a: 1, b: null, c: [x]}"] {
            let sub = format!("proxies: []\nproxy-providers: {odd}\n");
            build(&sub, &Settings::default(), &params()).unwrap();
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
        assert_eq!(out["mixed-port"], 9527);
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
    fn unified_delay_defaults_to_on() {
        for (input, want) in [
            ("proxies: []", true),
            ("unified-delay: false\nproxies: []", false),
        ] {
            let out = built(input, &Settings::default());
            assert_eq!(out["unified-delay"], want, "{input}");
        }
    }

    /// 这些字段都按订阅选的地址开监听，不受 `bind-address`/`allow-lan` 约束：
    /// `ss-config`、`vmess-config`、`tuic-server`（mihomo 1.19.35 实测）与通用的 `listeners`、`tunnels`
    #[test]
    fn drops_extra_listener_keys() {
        let input = "ss-config: ss://aes-128-gcm:p@0.0.0.0:80\nvmess-config: x\ntuic-server: {enable: true, listen: '0.0.0.0:443'}\nlisteners: [{name: l, type: mixed, listen: 0.0.0.0, port: 7000}]\ntunnels: ['tcp,0.0.0.0:7001,1.1.1.1:53,DIRECT']\nproxies: []\n";
        let out = built(input, &Settings::default());
        for k in [
            "ss-config",
            "vmess-config",
            "tuic-server",
            "listeners",
            "tunnels",
        ] {
            assert!(out.get(k).is_none(), "{k} 应被删除");
        }
        assert!(out.get("proxies").is_some(), "其他键不受影响");
    }

    /// 合并键 `<<` 不展开的话，被删掉的字段会由内核（Go 的 YAML 解析）从合并块里带回来
    #[test]
    fn merge_keys_cannot_bring_back_stripped_fields() {
        let input = "a: &a {x-keep: 1, socks-port: 9, listeners: [{name: l, type: mixed, port: 80}], tunnels: ['tcp,0.0.0.0:7001,1.1.1.1:53,DIRECT'], ss-config: 'ss://x@0.0.0.0:80'}\n<<: *a\nproxies: []\n";
        let text = build(input, &Settings::default(), &params()).unwrap();
        assert!(!text.contains("<<"), "{text}");
        let out: Value = serde_yaml_ng::from_str(&text).unwrap();
        for k in ["socks-port", "listeners", "tunnels", "ss-config"] {
            assert!(out.get(k).is_none(), "{k}");
        }
        // 合并确实展开了：合并块里无害的键现在在顶层
        assert_eq!(out["x-keep"], 1);
        // 嵌套合并逐层展开：带进来的字段照样被删掉
        let text = build(
            "a: &a {<<: {socks-port: 9, x-deep: 1}}\n<<: *a\nproxies: []",
            &Settings::default(),
            &params(),
        )
        .unwrap();
        assert!(!text.contains("<<"), "{text}");
        let out: Value = serde_yaml_ng::from_str(&text).unwrap();
        assert!(out.get("socks-port").is_none(), "{text}");
        assert_eq!(out["x-deep"], 1);
    }

    /// 链式模板（模板本身又 `<<: *base`）：main 上能用，逐层展开
    #[test]
    fn chained_merge_templates_expand() {
        let input = "base: &b {type: select, proxies: [a]}\ntpl: &t {<<: *b, url: u}\nproxy-groups:\n  - {<<: *t, name: PROXY}\nproxies: []\n";
        let text = build(input, &Settings::default(), &params()).unwrap();
        assert!(!text.contains("<<"), "{text}");
        let out: Value = serde_yaml_ng::from_str(&text).unwrap();
        let want: Value =
            serde_yaml_ng::from_str("[{type: select, proxies: [a], url: u, name: PROXY}]").unwrap();
        assert_eq!(out["proxy-groups"], want);
        // 解析器允许的最深的链（嵌套上限 128 层）也在 8 遍之内展开
        let mut deep = "t0: &t0 {x-deep: 1}\n".to_string();
        for i in 1..127 {
            deep += &format!("t{i}: &t{i} {{<<: *t{}}}\n", i - 1);
        }
        deep += "<<: *t126\nproxies: []\n";
        let out: Value =
            serde_yaml_ng::from_str(&build(&deep, &Settings::default(), &params()).unwrap())
                .unwrap();
        assert_eq!(out["x-deep"], 1);
        // apply_merge 不进映射的键：展不开的 `<<` 照旧拒绝
        let e = build(
            "? {<<: {socks-port: 9}}\n: v\nproxies: []\n",
            &Settings::default(),
            &params(),
        )
        .unwrap_err();
        assert!(e.contains("<<"), "{e}");
    }

    /// 订阅里最常见的合并键用法（代理组模板）要照常展开
    #[test]
    fn merge_key_templates_still_expand() {
        let input = "tpl: &t {type: select, proxies: [a]}\nproxy-groups:\n  - {<<: *t, name: PROXY}\n  - {<<: *t, name: OTHER, proxies: [b]}\nproxies: []\n";
        let text = build(input, &Settings::default(), &params()).unwrap();
        assert!(!text.contains("<<"), "{text}");
        let out: Value = serde_yaml_ng::from_str(&text).unwrap();
        let want: Value =
            serde_yaml_ng::from_str("[{type: select, proxies: [a], name: PROXY}, {type: select, proxies: [b], name: OTHER}]").unwrap();
        assert_eq!(out["proxy-groups"], want);
    }

    /// 标签：Go 的 YAML 解析对未知标签照常按映射读，`dns: !x {listen: ..}` 能躲过按映射形状做的清洗
    #[test]
    fn yaml_tags_rejected() {
        for input in [
            "dns: !x {listen: \"0.0.0.0:53\"}\nproxies: []",
            "proxies: [!x {name: a}]",
            "!x {proxies: []}",
        ] {
            let e = build(input, &Settings::default(), &params()).unwrap_err();
            assert!(e.contains("标签"), "{input}: {e}");
            let e = build_cantabox(
                &format!("cantabox: 1\n{input}"),
                &Settings::default(),
                &params(),
                &rp(),
            );
            assert!(e.is_err(), "{input}");
        }
    }

    /// 日志文件不轮转：订阅写 `info` 时每个连接都记一行，常驻几周能涨到几百 MB。
    /// 日志页读的是控制接口，不受这个级别影响（两个内核都实测过）
    #[test]
    fn core_log_level_is_ours() {
        for level in ["debug", "info", "silent"] {
            let sub = format!("log-level: {level}\nproxies: []");
            let out = built(&sub, &Settings::default());
            assert_eq!(out["log-level"], "warning");
            assert!(out.get("tun").is_none(), "没写 tun 就不添");
            let out = sb(&format!(
                r#"{{"log": {{"level": "{level}"}}, "outbounds": []}}"#
            ));
            assert_eq!(out["log"]["level"], "warn");
        }
    }

    fn with(lan: bool, http: u16, socks: u16) -> Settings {
        Settings {
            allow_lan: lan,
            http_port: http,
            socks_port: socks,
            ..Default::default()
        }
    }

    /// 监听面全由设置决定：局域网开关、三个端口，两种内核都是。订阅自己写的一律不算
    #[test]
    fn listeners_follow_settings_only() {
        let sub = "allow-lan: true\nbind-address: 10.0.0.1\nlan-allowed-ips: ['::/0']\nlan-disallowed-ips: [192.168.0.0/16]\nskip-auth-prefixes: [0.0.0.0/0]\nlisteners: [{name: x, type: mixed, listen: '::', port: 1}]\nport: 1\nsocks-port: 2\nproxies: []\n";
        let keys = [
            "allow-lan",
            "bind-address",
            "lan-allowed-ips",
            "lan-disallowed-ips",
            "skip-auth-prefixes",
            "listeners",
            "external-controller",
            "mixed-port",
            "port",
            "socks-port",
        ];
        for (s, want) in [
            (
                with(false, 0, 0),
                "{allow-lan: false, bind-address: 127.0.0.1, external-controller: '127.0.0.1:12345', mixed-port: 9527}",
            ),
            (
                with(true, 0, 0),
                "{allow-lan: true, bind-address: 127.0.0.1, external-controller: '127.0.0.1:12345', mixed-port: 9527, listeners: [
                    {name: lan-mixed-10.0.0.2, type: mixed, listen: 10.0.0.2, port: 9527, udp: true},
                    {name: lan-mixed-192.168.1.5, type: mixed, listen: 192.168.1.5, port: 9527, udp: true}]}",
            ),
            (
                with(true, 7891, 7892),
                "{allow-lan: true, bind-address: 127.0.0.1, external-controller: '127.0.0.1:12345', mixed-port: 9527, port: 7891, socks-port: 7892, listeners: [
                    {name: lan-mixed-10.0.0.2, type: mixed, listen: 10.0.0.2, port: 9527, udp: true},
                    {name: lan-http-10.0.0.2, type: http, listen: 10.0.0.2, port: 7891, udp: false},
                    {name: lan-socks-10.0.0.2, type: socks, listen: 10.0.0.2, port: 7892, udp: true},
                    {name: lan-mixed-192.168.1.5, type: mixed, listen: 192.168.1.5, port: 9527, udp: true},
                    {name: lan-http-192.168.1.5, type: http, listen: 192.168.1.5, port: 7891, udp: false},
                    {name: lan-socks-192.168.1.5, type: socks, listen: 192.168.1.5, port: 7892, udp: true}]}",
            ),
            (
                with(false, 7891, 7892),
                "{allow-lan: false, bind-address: 127.0.0.1, external-controller: '127.0.0.1:12345', mixed-port: 9527, port: 7891, socks-port: 7892}",
            ),
        ] {
            let out = built(sub, &s);
            let got: Mapping = keys
                .iter()
                .filter_map(|k| Some(((*k).into(), out.get(*k)?.clone())))
                .collect();
            let want: Mapping = serde_yaml_ng::from_str(want).unwrap();
            assert_eq!(got, want, "{s:?}");
        }

        for lan in [false, true] {
            for tun in [false, true] {
                let mut s = with(lan, 7891, 7892);
                s.tun = tun;
                let out = build_singbox(r#"{"outbounds": []}"#, &s, &params(), "c").unwrap();
                let out: J = serde_json::from_str(&out).unwrap();
                let listen = if lan { "0.0.0.0" } else { "127.0.0.1" };
                let mut want = vec![
                    json!({"type": "mixed", "tag": "mixed-in", "listen": listen, "listen_port": 9527}),
                    json!({"type": "http", "tag": "http-in", "listen": listen, "listen_port": 7891}),
                    json!({"type": "socks", "tag": "socks-in", "listen": listen, "listen_port": 7892}),
                ];
                if tun {
                    let mut t = clean_tun_inbound(&J::Null);
                    t["tag"] = "tun-in".into();
                    want.push(t);
                }
                assert_eq!(out["inbounds"], J::Array(want), "lan={lan} tun={tun}");
                assert_eq!(
                    out["experimental"]["clash_api"]["external_controller"],
                    "127.0.0.1:12345"
                );
            }
        }
    }

    /// 起内核前要逐个查的入口：mihomo 的混合、SOCKS 端口连 UDP 一起要，别的只要 TCP
    #[test]
    fn entries_cases() {
        let built = |f, s: &Settings| match f {
            Flavor::Mihomo => build("proxies: []", s, &params()).unwrap(),
            Flavor::SingBox => build_singbox(r#"{"outbounds": []}"#, s, &params(), "c").unwrap(),
        };
        let e = |port, udp, lan| Entry { port, udp, lan };
        for (f, s, want) in [
            (
                Flavor::Mihomo,
                with(false, 0, 0),
                vec![e(9527, true, false)],
            ),
            (
                Flavor::Mihomo,
                with(true, 7891, 7892),
                vec![
                    e(9527, true, true),
                    e(7891, false, true),
                    e(7892, true, true),
                ],
            ),
            (
                Flavor::SingBox,
                with(false, 0, 7892),
                vec![e(9527, false, false), e(7892, false, false)],
            ),
            (
                Flavor::SingBox,
                Settings {
                    tun: true,
                    ..with(true, 7891, 0)
                },
                vec![e(9527, false, true), e(7891, false, true)],
            ),
        ] {
            assert_eq!(entries(f, &built(f, &s)), want, "{f:?} {s:?}");
        }
        for junk in [
            "",
            "[]",
            "5",
            "{",
            "mixed-port: x",
            r#"{"inbounds": [1, {}]}"#,
        ] {
            for f in [Flavor::Mihomo, Flavor::SingBox] {
                assert_eq!(entries(f, junk), [], "{junk}");
            }
        }
    }

    /// sing-box 要求 tag 唯一；和端点同名的入站还会被“拒绝端点入向”那条规则整个挡掉
    #[test]
    fn singbox_inbound_tags_stay_unique() {
        for body in [
            r#"{"inbounds": [{"type": "mixed", "tag": "http-in"}], "outbounds": []}"#,
            r#"{"inbounds": [{"type": "tun", "tag": "socks-in"}, {"type": "mixed", "tag": "socks-in"}], "outbounds": []}"#,
            r#"{"endpoints": [{"type": "wireguard", "tag": "mixed-in"}, {"type": "wireguard", "tag": "http-in"}, {"type": "wireguard", "tag": "http-in-local"}], "outbounds": []}"#,
        ] {
            for tun in [false, true] {
                let mut s = with(false, 7891, 7892);
                s.tun = tun;
                let out = build_singbox(body, &s, &params(), "c").unwrap();
                let out: J = serde_json::from_str(&out).unwrap();
                let tags: Vec<&str> = ["inbounds", "endpoints"]
                    .iter()
                    .filter_map(|k| out[*k].as_array())
                    .flatten()
                    .map(|i| i["tag"].as_str().unwrap())
                    .collect();
                let unique: std::collections::BTreeSet<&&str> = tags.iter().collect();
                assert_eq!(unique.len(), tags.len(), "{body} tun={tun}: {tags:?}");
            }
        }
    }

    /// `dns.listen: 0.0.0.0:53` 会让内核在所有网卡上开一个 DNS 服务器（实测真的监听）
    #[test]
    fn dns_listen_is_dropped() {
        let sub = "dns: {enable: true, listen: '0.0.0.0:1053', nameserver: [1.1.1.1]}\nproxies: []";
        for s in [Settings::default(), tun_on()] {
            let dns = built(sub, &s)["dns"].clone();
            assert!(dns.get("listen").is_none(), "tun={}", s.tun);
            assert_eq!(dns["nameserver"][0], "1.1.1.1", "别的键不动");
        }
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

    fn rp() -> relay::RelayParams {
        relay::RelayParams {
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
        assert_eq!(out["mixed-port"], 9527);
        assert_eq!(out["secret"], "sek");
        assert_eq!(b.relay.unwrap().summary, "naive ×1");
        assert!(
            !b.mihomo.contains("naive"),
            "mihomo 配置里不能再有 naive 节点"
        );
    }

    fn scripted(input: &str, source: &str, cantabox: bool) -> Result<String, String> {
        let script = script::Script {
            source: source.into(),
            profile: "s".into(),
        };
        customize(input, None, None, &[script], cantabox).map_err(|(_, e)| e)
    }

    #[test]
    fn script_cannot_override_client_settings() {
        let source = "function main(c) { return { ...c, 'mixed-port': 1, secret: 'x', 'allow-lan': true, 'external-controller': '0.0.0.0:9090', added: 1 } }";
        let out = built(
            &scripted("proxies: []\n", source, false).unwrap(),
            &Settings::default(),
        );
        assert_eq!(out["added"], 1, "脚本要生效");
        assert_eq!(out["mixed-port"], 9527);
        assert_eq!(out["secret"], "sek");
        assert_eq!(out["allow-lan"], false);
        assert_eq!(out["external-controller"], "127.0.0.1:12345");
    }

    #[test]
    fn script_nodes_reach_the_relay() {
        let source = "function main(c) { c.proxies.push({ name: 'n', type: 'naive', server: 'a', port: 1, username: 'u', password: 'p' }); return c }";
        let text = scripted("cantabox: 1\nproxies: []\n", source, true).unwrap();
        let b = build_cantabox(&text, &Settings::default(), &params(), &rp()).unwrap();
        assert_eq!(b.relay.unwrap().summary, "naive ×1");
    }

    /// 格式版本认不得时不能让脚本抹掉版本号再当普通配置用
    #[test]
    fn newer_format_is_refused_before_the_script() {
        let e = scripted(
            "cantabox: 99\nproxies: []\n",
            "function main(c) { delete c.cantabox; return c }",
            true,
        )
        .unwrap_err();
        assert!(e.contains("请升级客户端"), "{e}");
    }

    /// 全局 → 订阅自己的 → 脚本，后面的看得到前面的结果
    #[test]
    fn overrides_run_before_the_script() {
        let good = [script::Script {
            source: "function main(c) { c.rules.unshift('S' + c.rules.length); return c }".into(),
            profile: "s".into(),
        }];
        let run = |sub: &str, global, own, scripts, cantabox| {
            customize(sub, global, own, scripts, cantabox).map(|text| {
                serde_yaml_ng::from_str::<Value>(&text).unwrap()["rules"]
                    .as_sequence()
                    .unwrap()
                    .iter()
                    .map(|r| r.as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        };
        let sub = "cantabox: 1\nrules: [r, 'MATCH,X']\n";
        let global = Some("prepend-rules: [g]\nappend-rules: [gz, 'MATCH,G']\n");
        let own = Some("prepend-rules: [o]\nappend-rules: [oz]\n");
        for (g, o, s, want) in [
            (None, None, &[][..], "r MATCH,X"),
            (global, None, &[], "g r gz MATCH,G MATCH,X"),
            (global, own, &[], "o g r gz oz MATCH,G MATCH,X"),
            (global, own, &good, "S7 o g r gz oz MATCH,G MATCH,X"),
        ] {
            assert_eq!(run(sub, g, o, s, true).unwrap(), want);
        }
        let bad = Some("rules: []");
        let broken = [script::Script {
            source: "nonsense(".into(),
            profile: "s".into(),
        }];
        for (sub, g, o, s, part) in [
            ("rules: {", global, own, &[][..], Part::Sub),
            // 版本认不得时先说这个，不能让后面的步骤抹掉版本号
            ("cantabox: 99", bad, bad, &broken, Part::Sub),
            (sub, bad, bad, &broken, Part::Global),
            (sub, global, bad, &broken, Part::Own),
            (sub, global, own, &broken, Part::Script(0)),
        ] {
            assert_eq!(run(sub, g, o, s, true).unwrap_err().0, part);
        }
    }

    /// 覆写也算配置来源：监听面、TUN 开关、控制接口由设置决定，要拆给中转、要拒绝的节点照旧
    #[test]
    fn overrides_cannot_touch_client_settings() {
        let own = "dns: {enable: true, listen: '0.0.0.0:53', nameserver: [1.1.1.1]}\ntun: {enable: true, stack: gvisor, device: evil0, file-descriptor: 3, mtu: 1400}\n";
        let custom = |own: &str, sub: &str| customize(sub, None, Some(own), &[], true).unwrap();
        let sub = "cantabox: 1\nproxies: []\n";
        let off = built(&custom(own, sub), &Settings::default());
        assert_eq!(off["tun"]["enable"], false);
        assert_eq!(off["tun"]["mtu"], 1400);
        let on = built(&custom(own, sub), &tun_on());
        assert_eq!(on["tun"]["enable"], true);
        assert_eq!(on["tun"]["stack"], "gvisor");
        assert!(on["tun"].get("file-descriptor").is_none(), "过白名单");
        for out in [&off, &on] {
            assert_eq!(out["dns"]["nameserver"][0], "1.1.1.1", "别的要生效");
            assert!(out["dns"].get("listen").is_none());
            assert_eq!(out["mixed-port"], 9527);
            assert_eq!(out["allow-lan"], false);
            assert_eq!(out["external-controller"], "127.0.0.1:12345");
            assert_eq!(out["secret"], "sek");
        }
        let relay = "append-proxies:\n  - {name: n, type: naive, server: a, port: 1, username: u, password: p}\n  - {name: s, type: snell, server: a, port: 1, psk: p, version: 5, userkey: k}\n";
        let b = build_cantabox(&custom(relay, sub), &Settings::default(), &params(), &rp());
        assert_eq!(b.unwrap().relay.unwrap().summary, "naive ×1、snell ×1");
        let easytier = "prepend-proxies: [{name: e, type: easytier}]";
        let e = build(&custom(easytier, sub), &Settings::default(), &params()).unwrap_err();
        assert!(e.contains("easytier"), "{e}");
    }

    #[test]
    fn fake_ip_ranges() {
        let custom = "dns: {fake-ip-range: 10.9.200.1/20, fake-ip-range6: 'fdfe:dcba:9876::1/64'}";
        for (config, ip, fake) in [
            (custom, "10.9.192.0", true),
            (custom, "10.9.207.255", true),
            (custom, "10.9.208.0", false),
            (custom, "fdfe:dcba:9876::ffff", true),
            (custom, "fdfe:dcba:9876:1::1", false),
            (custom, "198.18.0.1", false),
            ("dns: {fake-ip-range: 1.2.3.4/32}", "1.2.3.4", true),
            ("dns: {fake-ip-range: 1.2.3.4/32}", "1.2.3.5", false),
            ("dns: {fake-ip-range: 0.0.0.0/0}", "9.9.9.9", true),
            ("dns: {fake-ip-range: x/99}", "9.9.9.9", false),
            ("dns: {fake-ip-range: 1.2.3.4/99}", "1.2.3.4", false),
            ("{}", "1.2.3.4", false),
        ] {
            assert_eq!(
                is_fake_ip(config, ip.parse().unwrap()),
                fake,
                "{config} {ip}"
            );
        }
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
            serde_json::json!([{"type": "mixed", "tag": "m", "listen": "127.0.0.1", "listen_port": 9527}]),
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
            serde_json::json!({"level": "warn", "timestamp": true})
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
            [
                format!("PROCESS-NAME,{},DIRECT", Flavor::SingBox.exe()),
                "MATCH,PROXY".into()
            ]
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

    fn sb_tun(body: &str) -> serde_json::Value {
        let out = build_singbox(body, &tun_on(), &params(), "sub1").unwrap();
        serde_json::from_str(&out).unwrap()
    }

    #[test]
    fn singbox_tun_adds_tun_inbound_and_route_flags() {
        let out = sb_tun(r#"{"outbounds": [{"type": "direct", "tag": "d"}]}"#);
        assert_eq!(
            out["inbounds"],
            json!([
                {"type": "mixed", "tag": "mixed-in", "listen": "127.0.0.1", "listen_port": 9527},
                {"type": "tun", "tag": "tun-in", "auto_route": true,
                 "address": ["172.19.0.1/30"], "stack": "system"}
            ])
        );
        assert_eq!(out["route"]["auto_detect_interface"], true);
        assert_eq!(
            out["route"]["rules"],
            json!([{"port": 53, "action": "hijack-dns"}])
        );
    }

    #[test]
    fn singbox_tun_keeps_sub_tag_and_existing_hijack_rule() {
        let out = sb_tun(
            r#"{
              "inbounds": [{"type": "tun", "tag": "t", "stack": "gvisor", "mtu": 1400, "auto_redirect": true}],
              "outbounds": [],
              "route": {"rules": [{"port": 53, "action": "hijack-dns"}, {"outbound": "d"}]}
            }"#,
        );
        let tun = &out["inbounds"][1];
        assert_eq!(tun["tag"], "t");
        assert_eq!(tun["stack"], "gvisor");
        assert_eq!(tun["mtu"], 1400);
        assert!(tun.get("auto_redirect").is_none());
        assert_ne!(
            out["inbounds"][0]["tag"], "t",
            "mixed 与 tun 的 tag 不能相同"
        );
        let rules = out["route"]["rules"].as_array().unwrap();
        assert_eq!(
            rules.iter().filter(|r| r["action"] == "hijack-dns").count(),
            1,
            "订阅已有 hijack-dns 就不再补"
        );
        assert_eq!(rules.len(), 2);
    }

    #[test]
    fn singbox_tun_mixed_tag_never_collides_with_tun_tag() {
        // 订阅里 mixed 与 tun 用了同一个 tag（或 tun 恰好叫默认的 mixed-in）：sing-box 要求 tag 唯一
        for body in [
            r#"{"inbounds": [{"type": "mixed", "tag": "x"}, {"type": "tun", "tag": "x"}], "outbounds": []}"#,
            r#"{"inbounds": [{"type": "tun", "tag": "mixed-in"}], "outbounds": []}"#,
        ] {
            let out = sb_tun(body);
            assert_ne!(
                out["inbounds"][0]["tag"], out["inbounds"][1]["tag"],
                "{body}"
            );
        }
    }

    /// Go 生成的配置常把空切片序列化成 `null`，sing-box 也接受；订阅是不可信内容，
    /// 无论 `route`/`rules` 是什么形状，开 TUN 就必须有 `auto_detect_interface` 与劫持规则（否则可能回环）
    #[test]
    fn singbox_tun_route_shapes_never_skip_flags() {
        for route in [
            r#""route": null,"#,
            r#""route": "x","#,
            r#""route": [],"#,
            r#""route": {"rules": null},"#,
            r#""route": {"rules": {}},"#,
            r#""route": {"rules": "x"},"#,
            r#""route": {"rules": [], "auto_detect_interface": false},"#,
            r#""route": {"final": "d"},"#,
            "",
        ] {
            let out = sb_tun(&format!(r#"{{{route} "outbounds": []}}"#));
            assert_eq!(out["route"]["auto_detect_interface"], true, "{route}");
            assert_eq!(
                out["route"]["rules"],
                json!([{"port": 53, "action": "hijack-dns"}]),
                "{route}"
            );
        }
        // 合法形状里的其他字段不丢
        let out = sb_tun(r#"{"route": {"final": "d", "rules": null}, "outbounds": []}"#);
        assert_eq!(out["route"]["final"], "d");
    }

    #[test]
    fn singbox_tun_off_has_no_tun_inbound() {
        let out = sb(
            r#"{"inbounds": [{"type": "tun", "tag": "t", "stack": "gvisor"}], "outbounds": [], "route": {"rules": []}}"#,
        );
        let ins = out["inbounds"].as_array().unwrap();
        assert!(ins.iter().all(|i| i["type"] != "tun"));
        assert!(out["route"].get("auto_detect_interface").is_none());
        assert_eq!(out["route"]["rules"], json!([]), "关 TUN 不动路由");
    }

    #[test]
    fn clean_tun_inbound_whitelist_and_idempotent() {
        let dirty = json!({
            "type": "mixed", "tag": "evil", "auto_route": false,
            "auto_redirect": true, "platform": {"http_proxy": {"enabled": true}},
            "set_system_proxy": true, "interface_name": "utun9",
            "address": ["10.0.0.1/30"], "mtu": 1400, "stack": "gvisor",
            "route_address": ["1.0.0.0/8"], "route_exclude_address": ["2.0.0.0/8"],
            "strict_route": true
        });
        let c = clean_tun_inbound(&dirty);
        assert_eq!(
            c,
            json!({
                "type": "tun", "auto_route": true,
                "address": ["10.0.0.1/30"], "mtu": 1400, "stack": "gvisor",
                "route_address": ["1.0.0.0/8"], "route_exclude_address": ["2.0.0.0/8"],
                "strict_route": true
            }),
            "只留白名单键，强制 type 与 auto_route，不带 tag"
        );
        // 缺省值；非对象输入也不 panic
        for empty in [json!({}), J::Null, json!("x")] {
            assert_eq!(
                clean_tun_inbound(&empty),
                json!({"type": "tun", "auto_route": true, "address": ["172.19.0.1/30"], "stack": "system"})
            );
        }
        // 服务端 harden 会对已清洗过的配置再调一次
        for x in [dirty, json!({}), json!({"stack": "mixed"})] {
            let once = clean_tun_inbound(&x);
            assert_eq!(clean_tun_inbound(&once), once);
        }
    }

    /// 两种内核的 TUN 配置都要能在普通用户下过自检，托盘才能先于服务端 `Start` 自检（3a 设计 §6）
    #[test]
    fn tun_configs_pass_user_side_check() {
        use crate::kernel::{Flavor, check};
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
        if let Some(b) = find("CANTABOX_MIHOMO", "mihomo") {
            let cfg = dir.path().join("m.yaml");
            std::fs::write(
                &cfg,
                build("proxies: []\nrules: []\n", &tun_on(), &params()).unwrap(),
            )
            .unwrap();
            check(Flavor::Mihomo, &b, dir.path(), &cfg).unwrap();
        } else {
            eprintln!("跳过 mihomo：找不到内核（设置 CANTABOX_MIHOMO）");
        }
        if let Some(b) = find("CANTABOX_SINGBOX", "sing-box") {
            let cfg = dir.path().join("s.json");
            let body = r#"{"outbounds": [{"type": "direct", "tag": "d"}]}"#;
            std::fs::write(
                &cfg,
                build_singbox(body, &tun_on(), &params(), "sub1").unwrap(),
            )
            .unwrap();
            check(Flavor::SingBox, &b, dir.path(), &cfg).unwrap();
        } else {
            eprintln!("跳过 sing-box：找不到内核（设置 CANTABOX_SINGBOX）");
        }
    }

    #[test]
    fn rejects_non_mapping() {
        assert!(build("- a", &Settings::default(), &params()).is_err());
    }
}
