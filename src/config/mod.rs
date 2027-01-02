//! 订阅内容 + 客户端设置 → 内核配置（设计 §4）。纯函数。
//! 监听面（端口、控制接口、密钥）在订阅内容之后写入，订阅改不了。
pub(crate) mod mask;
pub(crate) mod overlay;
pub(crate) mod relay;
pub(crate) mod script;

use crate::kernel::Flavor;
use crate::store::{RuleOff, Settings, Tunnel};
use serde::de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor};
use serde_json::{Map, Value as J, json};
use serde_yaml_ng::{Mapping, Value};
use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr};

#[derive(Clone, Default)]
pub struct RunParams {
    pub controller_port: u16,
    pub secret: String,
    /// 本机的局域网地址，局域网开着时 mihomo 逐个监听（见 `set_listen`）。旁路由时调用处只给选定网卡的
    pub lan: Vec<Ipv4Addr>,
    /// 系统禁用了 IPv6（`platform::no_ipv6`）：TUN 网卡加不上 IPv6 地址
    pub no_ipv6: bool,
    /// 作为旁路由（只有 Linux）：开着 TUN 时内核还要接管别的设备转发来的流量
    pub gateway: bool,
    /// 旁路由时内核不接管的网卡（选定的以外，见 `service::gateway::exclude`）
    pub other_nics: Vec<String>,
    /// 节点测速入口的端口，0 = 不开
    pub speed_port: u16,
}

impl RunParams {
    /// 旁路由时是内核不接管的网卡，不是旁路由是 None（`clean_tun`、`clean_tun_inbound` 用）
    pub(crate) fn side_router(&self) -> Option<&[String]> {
        self.gateway.then_some(&self.other_nics[..])
    }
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

/// 别名展开后有多大，超了就拒绝。几 KB 的 `a: &a [x,…]`、`b: [*a,…]` 能展开成几个 GB（实测 20 KB 占 1.4 GB），
/// 所以不可信的 YAML 建成 `Value` 之前先数一遍。托盘读订阅与服务 `harden` 都调它。
/// 上限跟着原文的长度走：没有别名的不管多大都到不了，有别名的最多多占几十 MB。
/// 别的错误不在这里报，留给真正的解析
pub(crate) fn check_size(text: &str) -> Result<(), String> {
    const EXTRA: usize = 32 << 20;
    let left = Cell::new(Some(text.len().saturating_mul(NODE + 1) + EXTRA));
    let _ = Size(&left).deserialize(serde_yaml_ng::Deserializer::from_str(text));
    if left.get().is_some() {
        return Ok(());
    }
    Err(tr!(
        "YAML 别名展开后太大，拒绝使用",
        "Refusing the YAML: it is too large once its aliases are expanded"
    )
    .into())
}

/// 一个值大约占多少，字符串另算长度
const NODE: usize = 64;

/// `check_size` 用的：只数不存。里面是还能放多少，None 是已经超了
#[derive(Clone, Copy)]
struct Size<'a>(&'a Cell<Option<usize>>);

impl Size<'_> {
    fn take<E: de::Error>(self, len: usize) -> Result<(), E> {
        let left = self.0.get().and_then(|n| n.checked_sub(NODE + len));
        self.0.set(left);
        left.map(|_| ()).ok_or_else(|| E::custom("too large"))
    }
}

impl<'de> DeserializeSeed<'de> for Size<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Size<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("YAML")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        self.take(0)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        self.take(0)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        self.take(0)
    }
    // 后两种 `Value` 自己不收，这里也得认：在它们身上停下，后面的就没数到
    fn visit_u128<E: de::Error>(self, _: u128) -> Result<(), E> {
        self.take(0)
    }
    fn visit_i128<E: de::Error>(self, _: i128) -> Result<(), E> {
        self.take(0)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        self.take(0)
    }
    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        self.take(0)
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.take(0)
    }
    fn visit_str<E: de::Error>(self, s: &str) -> Result<(), E> {
        self.take(s.len())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<(), A::Error> {
        self.take(0)?;
        while a.next_element_seed(self)?.is_some() {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<(), A::Error> {
        self.take(0)?;
        while a.next_entry_seed(self, self)?.is_some() {}
        Ok(())
    }
    // 标签
    fn visit_enum<A: EnumAccess<'de>>(self, a: A) -> Result<(), A::Error> {
        let (_, v) = a.variant::<de::IgnoredAny>()?;
        v.newtype_variant_seed(self)
    }
}

/// 交给 mihomo 的配置写成 JSON（它也是 YAML）。`serde_yaml_ng` 按 YAML 1.2 决定加不加引号，内核（Go 的 YAML 解析）
/// 还认 1.1 的数字和日期：`"1_000"` 写出去没了引号，密码就成了 1000，日期则整份被拒（实测 1.19.35）。
/// JSON 里字符串一律带引号
pub(crate) fn to_mihomo(v: &Value) -> Result<String, String> {
    // 键是空值、列表的 JSON 写不出来，照旧写 YAML
    let Ok(json) = serde_json::to_string_pretty(v) else {
        return serde_yaml_ng::to_string(v).map_err(|e| e.to_string());
    };
    // 这些字符 JSON 允许原样写，YAML 里不是换行就是不合法。它们只会出现在字符串里
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '\u{7f}'..='\u{9f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{feff}'
            | '\u{fffe}'
            | '\u{ffff}' => {
                out += &format!("\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

fn parse(sub_yaml: &str) -> Result<Value, String> {
    check_size(sub_yaml)?;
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

/// 去掉订阅自带的 `find-process-mode: strict`：它是内核的缺省值，mihomo 的示例配置里就写着，不算用户选的。
/// 要在覆写和脚本之前做，之后还写着 `strict` 的才是用户自己写的（`apply_settings` 照它的）
pub fn without_default_lookup(sub_yaml: String) -> Result<String, String> {
    let mut v = parse(&sub_yaml)?;
    let m = v.as_mapping_mut().expect("parse 已确认是映射");
    let mode = m.get("find-process-mode").and_then(Value::as_str);
    if !mode.is_some_and(|v| v.eq_ignore_ascii_case("strict")) {
        return Ok(sub_yaml);
    }
    m.remove("find-process-mode");
    serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
}

/// 用户自己的改动，按顺序作用于解析后的订阅：全局覆写 → 订阅自己的覆写 → 全局脚本 → 订阅自己的脚本。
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
            // ponytail: 只收 UDP 的隧道也查 TCP 占用；有人撞上再给 `Entry` 加一个 tcp 字段
            let tunnels = v.get("tunnels").and_then(Value::as_sequence);
            let tunnels = tunnels.into_iter().flatten().filter_map(|t| {
                let (_, at) = t.get("address")?.as_str()?.rsplit_once(':')?;
                let network = t.get("network")?.as_sequence()?;
                Some(Entry {
                    port: at.parse().ok()?,
                    udp: network.contains(&"udp".into()),
                    lan: false,
                })
            });
            [("mixed-port", true), ("port", false), ("socks-port", true)]
                .into_iter()
                .filter_map(|(k, udp)| {
                    let port = port(v.get(k)?.as_u64())?;
                    Some(Entry { port, udp, lan })
                })
                .chain(tunnels)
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
    to_mihomo(&v)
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
        mihomo: to_mihomo(&v)?,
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

/// 放行的出站类型：sing-box 1.14.11 登记的全部出站，去掉 `tor`（能执行本机程序）和 `bridge`（不用选中，内核一启动
/// 就改路由表：Linux 上能清空主路由表，macOS 上会打开 IP 转发、加载 pf 规则）
// ponytail: 应用内更新内核后，新内核才有的出站类型也会被拒；看过它的代码再加进来
const SINGBOX_OUTBOUNDS: &[&str] = &[
    "direct",
    "block",
    "selector",
    "urltest",
    "socks",
    "http",
    "shadowsocks",
    "snell",
    "vmess",
    "vless",
    "trojan",
    "naive",
    "ssh",
    "shadowtls",
    "anytls",
    "hysteria",
    "hysteria2",
    "tuic",
];

/// sing-box 订阅的共用清洗（设计 §4、§8）：整份拒绝大小写写法、顶层按白名单取、出站类型按 `SINGBOX_OUTBOUNDS`、
/// 拒绝 wireguard 以外的端点、去掉 `ntp.write_to_system`。托盘生成配置与服务 `harden` 都调它，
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

    let outbounds = out.get("outbounds").and_then(J::as_array);
    for o in outbounds.into_iter().flatten() {
        let t = o["type"].as_str().unwrap_or("?");
        if !SINGBOX_OUTBOUNDS.contains(&t) {
            return Err(trf!(
                "订阅含 {t} 出站，不支持",
                "The subscription has a {t} outbound, which is not supported"
            ));
        }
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

/// 旁路由时内核 TUN 的网卡名。固定下来，服务才认得出哪块是内核自己的、不列进排除清单（`service::gateway::exclude`）：
/// 按“是不是 TUN”认的话，本机上别的 VPN（OpenVPN、ZeroTier、n2n）那边的设备也能用上这台机器的代理
pub(crate) const SIDE_TUN: &str = "cbxtun";

/// sing-box `tun` 入站的白名单（设计 §4.4、§5）：订阅是不可信内容，`auto_redirect` 会装 nftables 规则、
/// `platform`、`set_system_proxy`、`interface_name` 等会改系统设置或网卡名，一律丢掉。
/// `auto_redirect` 只在 `gateway`（旁路由）时由我们写上，连同网卡名 `SIDE_TUN`、不接管的网卡
/// `exclude_interface`（见 `clean_tun`）。
/// 托盘生成配置与服务 `harden` 都调它。`tag` 由调用方定（要沿用订阅里的，让按 `inbound` 匹配的规则继续生效）。
/// `stack` 缺省 `system`：与 mihomo 一侧的取值一致（phase1 报告）。
/// `address` 里 IPv4、IPv6 缺哪个补哪个：sing-box 只给网卡上有地址的那种加路由，缺了就全部直连。
/// `no_ipv6` 见 `RunParams`，那时订阅写的 IPv6 地址也去掉，不然内核起不来
pub(crate) fn clean_tun_inbound(i: &J, no_ipv6: bool, gateway: Option<&[String]>) -> J {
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
    // 单个的可以不写成列表
    let mut address = match out.remove("address") {
        Some(J::Array(a)) => a,
        None | Some(J::Null) => vec![],
        Some(one) => vec![one],
    };
    let is_v6 = |a: &J| a.as_str().is_some_and(|a| a.contains(':'));
    if no_ipv6 {
        address.retain(|a| !is_v6(a));
    }
    if address.iter().all(is_v6) {
        address.push("172.19.0.1/30".into());
    }
    if !no_ipv6 && !address.iter().any(is_v6) {
        address.push("fdfe:dcba:9876::1/126".into());
    }
    out.insert("address".into(), J::Array(address));
    out.entry("stack").or_insert_with(|| "system".into());
    out.insert("type".into(), "tun".into());
    out.insert("auto_route".into(), true.into());
    if let Some(others) = gateway {
        out.insert("interface_name".into(), SIDE_TUN.into());
        out.insert("auto_redirect".into(), true.into());
        // 同 `clean_tun`
        if !others.is_empty() {
            out.insert("exclude_interface".into(), others.into());
        }
    }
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
    // sing-box 的入口只能整个听 `0.0.0.0`：旁路由的机器上拨号的公网、VPN、容器的网卡也够得着，等于开出没有密码的
    // 代理，所以只听本机。不能绑在选定的网卡上（`bind_interface` 是 `SO_BINDTODEVICE`）：本机自己连 127.0.0.1
    // 走的是 `lo`，会被拒，窗口的测试页、系统代理就用不了了
    // ponytail: 旁路由时 sing-box 订阅没有局域网入口（设备走网关就行）。要的话另开一个绑在 `lo` 上的 127.0.0.1
    // 入站，再开一个绑在选定网卡上的 0.0.0.0 入站，两个绑了不同网卡的才不冲突
    let lan = s.allow_lan && !r.gateway;
    let listen = if lan { LAN_V4 } else { LOOPBACK };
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
        let mut tun = clean_tun_inbound(sub_tun.unwrap_or(&J::Null), r.no_ipv6, r.side_router());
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
        if r.gateway {
            out.values_mut().for_each(drop_singbox_marks);
        }
    }
    out.insert("inbounds".into(), J::Array(list));
    if r.speed_port != 0 {
        add_speed_singbox(&mut out, r.speed_port);
    }
    reject_endpoint_inbound(&mut out);
    // 连接页要说是哪个程序；缺省只在有进程类规则时才查。没写的补上；形状不对的原样留着，让自检拒掉、
    // 保住旧配置，换成空的等于把订阅的路由丢了还照样加载
    let route = out.entry("route").or_insert(J::Null);
    if route.is_null() {
        *route = json!({});
    }
    if let Some(route) = route.as_object_mut() {
        route.insert("find_process".into(), true.into());
    }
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
/// `auto-redirect` 只在 `gateway`（旁路由）时由我们写上，网卡名那时也由我们定（`SIDE_TUN`）。
/// 托盘生成配置与服务 `harden` 都调它，两边口径一致。
/// 不变式（这里与 `clean_tun_inbound` 都是）：永远不放行“接管继承来的描述符”的字段（mihomo `tun.file-descriptor`）。
/// macOS 上 accept 与设 CLOEXEC 是两步，服务起的内核可能继承到别的客户端连接的描述符，放行就等于让配置去接管它们。
/// `stack` 缺省 `system`、`dns-hijack` 缺省 `["any:53"]`：都是第一阶段实测用的（phase1 报告）；
/// 没有 dns-hijack，缺省的 fake-ip DNS 收不到应用的查询。订阅明确写了（含空列表 = 不劫持）就照用；
/// 旁路由例外：别的设备把这台机器当 DNS 用，“不劫持”不能照办。
/// `gateway` 是旁路由时内核不接管的网卡（`RunParams::side_router`），写进 `exclude-interface`：
/// 不然别的网卡那边的设备也能经 `auto-redirect` 和 DNS 劫持用上这台机器的代理。`include-interface` 不在白名单里，
/// 永远不写：它让本机自己的流量绕开内核（虚拟机上实测，`scripts/test-gateway.py --filter include`）
pub(crate) fn clean_tun(t: &Mapping, gateway: Option<&[String]>) -> Mapping {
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
    let none = |v: &Value| v.is_null() || v.as_sequence().is_some_and(Vec::is_empty);
    if out
        .get("dns-hijack")
        .is_none_or(|v| gateway.is_some() && none(v))
    {
        out.insert("dns-hijack".into(), Value::Sequence(vec!["any:53".into()]));
    }
    for k in ["enable", "auto-route", "auto-detect-interface"] {
        out.insert(k.into(), true.into());
    }
    if let Some(others) = gateway {
        out.insert("device".into(), SIDE_TUN.into());
        out.insert("auto-redirect".into(), true.into());
        if !others.is_empty() {
            let list = others.iter().map(|n| Value::from(n.as_str())).collect();
            out.insert("exclude-interface".into(), Value::Sequence(list));
        }
    }
    out
}

/// `auto-redirect` 靠打在包上的标记认出内核自己发出的流量，订阅另设的标记要去掉：全局的让 mihomo 建不起 TUN
/// （自检查不出来），节点上的让流量又绕回内核；sing-box 两种都是连接时报错（看过 1.19.35、1.14.11 源码）
// ponytail: 节点集里节点自带的标记在内核自己下载的内容里，这里看不到；真有人遇到，再给节点集加 `override`
fn drop_marks(m: &mut Mapping) {
    fn within(v: &mut Value) {
        match v {
            Value::Mapping(m) => drop_marks(m),
            Value::Sequence(s) => s.iter_mut().for_each(within),
            _ => {}
        }
    }
    // 节点里的键名内核不分大小写
    let mark = |k: &Value| {
        k.as_str()
            .is_some_and(|k| k.eq_ignore_ascii_case("routing-mark"))
    };
    m.retain(|k, _| !mark(k));
    m.iter_mut().for_each(|(_, v)| within(v));
}

/// 同 `drop_marks`，sing-box 的。大写的键名 `check_keys` 已经整份拒绝
fn drop_singbox_marks(v: &mut J) {
    match v {
        J::Object(m) => {
            m.retain(|k, _| k != "routing_mark" && k != "default_mark");
            m.values_mut().for_each(drop_singbox_marks);
        }
        J::Array(a) => a.iter_mut().for_each(drop_singbox_marks),
        _ => {}
    }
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
/// 只放行 `force_udp` 写的那一句原文（`[FORCE_UDP]`）：它只改 `udp`，改不了类型。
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
                if k.as_str()
                    .is_some_and(|k| k.eq_ignore_ascii_case("override-expr"))
                {
                    !matches!(v.as_sequence().map(Vec::as_slice), Some([e]) if e.as_str() == Some(FORCE_UDP))
                } else {
                    has_expr(v)
                }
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

/// 给节点集里能走 UDP 的节点打开它。集的内容由内核下载、我们看不到，只能写成表达式。
/// snell v1、v2（没写版本就是 v1）打开了会让整个集都用不了，跳过（实测 1.19.35）。
/// 服务只放行这一句原文（见 `block_easytier`），改它要让 `service::PROTO` 加一
pub(crate) const FORCE_UDP: &str = r#"(select(.type != "snell" or .version == 3 or .version == 4 or .version == 5) | .udp) = true"#;

pub(crate) const LOOPBACK: &str = "127.0.0.1";
/// sing-box 的入站对局域网开着时听这个
pub(crate) const LAN_V4: &str = "0.0.0.0";

/// 节点测速的组和入口：专用端口固定走这个组，窗口切组里的节点再下载，用户选着的不动。
/// 订阅自己占了这个组名就不开
pub(crate) const SPEED_GROUP: &str = "CANTABOX-SPEEDTEST";
pub(crate) const SPEED_TAG: &str = "cantabox-speedtest";

/// 配置里的测速端口，只认我们写的那个样子
pub(crate) fn speed_port(f: Flavor, config: &str) -> Option<u16> {
    match f {
        Flavor::Mihomo => mihomo_speed_port(&serde_yaml_ng::from_str(config).ok()?),
        Flavor::SingBox => {
            let v: J = serde_json::from_str(config).ok()?;
            v["inbounds"]
                .as_array()?
                .iter()
                .find_map(singbox_speed_port)
        }
    }
}

pub(crate) fn mihomo_speed_port(v: &Value) -> Option<u16> {
    let ours = v.get("listeners")?.as_sequence()?.iter().find(|l| {
        let is = |k: &str, want: &str| l.get(k).and_then(Value::as_str) == Some(want);
        is("name", SPEED_TAG)
            && is("type", "mixed")
            && is("listen", LOOPBACK)
            && is("proxy", SPEED_GROUP)
    })?;
    u16::try_from(ours.get("port")?.as_u64()?).ok()
}

pub(crate) fn singbox_speed_port(inbound: &J) -> Option<u16> {
    let ours =
        inbound["tag"] == SPEED_TAG && inbound["type"] == "mixed" && inbound["listen"] == LOOPBACK;
    u16::try_from(inbound["listen_port"].as_u64()?)
        .ok()
        .filter(|_| ours)
}

/// 缺省选中 `REJECT`：还没选节点时是不通，不是直连，量不出假的网速
fn add_speed_group(m: &mut Mapping) -> bool {
    if ["proxy-groups", "proxies"]
        .iter()
        .filter_map(|k| m.get(*k)?.as_sequence())
        .flatten()
        .any(|p| p.get("name").and_then(Value::as_str) == Some(SPEED_GROUP))
    {
        return false;
    }
    let group = format!(
        "{{name: {SPEED_GROUP}, type: select, proxies: [REJECT], include-all: true, hidden: true}}"
    );
    let groups = m
        .entry("proxy-groups".into())
        .or_insert_with(|| Value::Sequence(vec![]));
    let Some(groups) = groups.as_sequence_mut() else {
        return false;
    };
    groups.push(serde_yaml_ng::from_str(&group).expect("常量 YAML"));
    true
}

/// 接在局域网的监听后面，所以在 `set_listen` 之后调。服务 `harden` 也照它拼
pub(crate) fn add_speed_listener(m: &mut Mapping, port: u16) {
    let listener = format!(
        "{{name: {SPEED_TAG}, type: mixed, listen: {LOOPBACK}, port: {port}, udp: false, proxy: {SPEED_GROUP}}}"
    );
    let list = m
        .entry("listeners".into())
        .or_insert_with(|| Value::Sequence(vec![]));
    if let Some(list) = list.as_sequence_mut() {
        list.push(serde_yaml_ng::from_str(&listener).expect("常量 YAML"));
    }
}

/// sing-box 的同一件事：一个可选出站、一个入站、一条把入站指给它的规则
fn add_speed_singbox(out: &mut Map<String, J>, port: u16) {
    let list = |k: &str| out.get(k).and_then(J::as_array).into_iter().flatten();
    let taken = list("outbounds")
        .chain(list("endpoints"))
        .any(|o| o["tag"] == SPEED_GROUP);
    let nodes: Vec<J> = list("outbounds")
        .filter(|o| {
            !matches!(
                o["type"].as_str(),
                Some("selector" | "urltest" | "direct" | "block")
            )
        })
        .chain(list("endpoints"))
        .filter_map(|o| o["tag"].as_str().map(J::from))
        .collect();
    if taken || nodes.is_empty() {
        return;
    }
    let group = json!({"type": "selector", "tag": SPEED_GROUP, "outbounds": nodes});
    let inbound =
        json!({"type": "mixed", "tag": SPEED_TAG, "listen": LOOPBACK, "listen_port": port});
    for (key, value) in [("outbounds", group), ("inbounds", inbound)] {
        if let Some(list) = out.get_mut(key).and_then(J::as_array_mut) {
            list.push(value);
        }
    }
    route_rules(out).insert(
        0,
        json!({"inbound": [SPEED_TAG], "action": "route", "outbound": SPEED_GROUP}),
    );
}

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
        // 测速入口听本机，不是局域网地址
        .filter(|l| l.get("name").and_then(Value::as_str) != Some(SPEED_TAG))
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

/// 兜底的 `MATCH` 之后再接一条。选中的节点不收 UDP（没写 `udp: true`，或是 http、ssh 这类）时，
/// mihomo 跳过这条规则接着往下找，规则走完就直连（实测 1.19.35）：QUIC、WebRTC 会带着真实 IP 出去。
/// 所以缺省接 `MATCH,REJECT`，用户选了 `direct` 才接 `MATCH,DIRECT`。别的流量在前一条就命中了，走不到这里
// ponytail: 只管走完规则的。兜底是 `MATCH,DIRECT` 的订阅里，指给节点的 UDP 节点不收就落到它上面，
// 照样直连，接什么都到不了；要管得给每条指向节点的规则各配一条
fn end_rules(m: &mut Mapping, choice: &str) {
    let ours = if choice == "direct" {
        "DIRECT"
    } else {
        "REJECT"
    };
    let Some(rules) = m.get_mut("rules").and_then(Value::as_sequence_mut) else {
        return;
    };
    if !has_fallback(rules.iter().filter_map(Value::as_str)) {
        return;
    }
    // 末尾是 `MATCH` 时它的去向。类型内核不分大小写，去向的名字分
    let last = rules.last().and_then(Value::as_str);
    let last = last.filter(|r| is_match(r)).and_then(|r| r.split_once(','));
    let last = last.map(|(_, to)| to.trim());
    if last == Some(ours) {
        return;
    }
    // 订阅自己在兜底后面接的那条，换成用户选的。它是唯一的 `MATCH` 时是订阅的兜底，不能换
    let theirs = matches!(last, Some("REJECT" | "DIRECT"));
    let earlier = rules[..rules.len() - 1].iter().filter_map(Value::as_str);
    if theirs && has_fallback(earlier) {
        rules.pop();
    }
    rules.push(format!("MATCH,{ours}").into());
}

/// 给节点和节点集打开 UDP，节点不支持的 UDP 就走节点。打开了也收不了的（http、ssh）照样落到末尾的拒绝。
/// 节点集不能用 `override: {udp: true}`：集里有一个老 snell 整个集就变空，用它的组退回直连（实测）
fn force_udp(m: &mut Mapping) {
    // 内核不分键名大小写，订阅写的别的写法留着会盖过我们的
    let is = |k: &Value, want: &str| k.as_str().is_some_and(|s| s.eq_ignore_ascii_case(want));
    if let Some(nodes) = m.get_mut("proxies").and_then(Value::as_sequence_mut) {
        for p in nodes.iter_mut().filter_map(Value::as_mapping_mut) {
            let snell = p.iter().any(|(k, v)| is(k, "type") && is(v, "snell"));
            // snell v1、v2 打开了整份配置自检失败（实测）。版本写成字符串内核也认
            let new_snell = p.iter().any(|(k, v)| {
                let version = v.as_u64().or_else(|| v.as_str()?.parse().ok());
                is(k, "version") && matches!(version, Some(3..=5))
            });
            if snell && !new_snell {
                continue;
            }
            p.retain(|k, _| !is(k, "udp"));
            p.insert("udp".into(), true.into());
        }
    }
    let Some(all) = m.get_mut("proxy-providers").and_then(Value::as_mapping_mut) else {
        return;
    };
    for p in all.values_mut().filter_map(Value::as_mapping_mut) {
        if !p.keys().any(|k| is(k, "override")) {
            p.insert("override".into(), Value::Null);
        }
        for (_, o) in p.iter_mut().filter(|(k, _)| is(k, "override")) {
            // `null`、不是表的当没有
            let mut new = o.as_mapping().cloned().unwrap_or_default();
            new.retain(|k, _| !is(k, "udp") && !is(k, "override-expr"));
            new.insert("override-expr".into(), vec![Value::from(FORCE_UDP)].into());
            *o = new.into();
        }
    }
}

/// 策略组和节点的名字，组在前。节点集里的节点不在其中：隧道也指不到它们
fn names(m: &Mapping) -> impl Iterator<Item = &str> {
    ["proxy-groups", "proxies"]
        .iter()
        .filter_map(|k| m.get(*k)?.as_sequence())
        .flatten()
        .filter_map(|p| p.get("name")?.as_str())
        .filter(|n| *n != SPEED_GROUP)
}

/// 已经生成好的 mihomo 配置里可以当隧道出口的名字
pub(crate) fn outbounds(config: &str) -> Vec<String> {
    let v: Result<Mapping, _> = serde_yaml_ng::from_str(config);
    v.map(|m| names(&m).map(String::from).collect())
        .unwrap_or_default()
}

/// 一条隧道交给内核的样子。服务那边 `harden` 也照它拼
pub(crate) fn tunnel_value(t: &Tunnel) -> Value {
    let mut out = Mapping::new();
    let network: Vec<Value> = t.network.split('/').map(Value::from).collect();
    out.insert("network".into(), network.into());
    out.insert("address".into(), format!("{LOOPBACK}:{}", t.port).into());
    out.insert("target".into(), t.target.clone().into());
    if !t.proxy.is_empty() {
        out.insert("proxy".into(), t.proxy.clone().into());
    }
    out.into()
}

/// 写入设置里的流量隧道。出口不在这份配置里的整条不写：内核见了不认识的名字，整份配置自检失败（实测 1.19.35）；
/// 改成不带出口又会照规则走，可能直连
fn set_tunnels(m: &mut Mapping, tunnels: &[Tunnel]) {
    let names: HashSet<&str> = names(m).collect();
    let known = |p: &str| p.is_empty() || p == "DIRECT" || names.contains(p);
    let list: Vec<Value> = tunnels
        .iter()
        .filter(|t| known(&t.proxy))
        .map(tunnel_value)
        .collect();
    if !list.is_empty() {
        m.insert("tunnels".into(), list.into());
    }
}

/// 监听面在订阅内容之后写入，订阅改不了（设计 §4）。
fn apply_settings(m: &mut Mapping, s: &Settings, r: &RunParams) -> Result<(), String> {
    for k in STRIPPED {
        m.remove(*k);
    }
    drop_provider_paths(m);
    // 在 `block_easytier` 之前：它是 `include-all` 组
    let speed = r.speed_port != 0 && add_speed_group(m);
    block_easytier(m)?;
    if s.leftover_udp == "proxy" {
        force_udp(m);
    }
    end_rules(m, &s.leftover_udp);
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
    if speed {
        add_speed_listener(m, r.speed_port);
    }
    let mut set = |k: &str, val: Value| {
        m.insert(k.into(), val);
    };
    set(
        "external-controller",
        format!("127.0.0.1:{}", r.controller_port).into(),
    );
    set("secret", r.secret.clone().into());
    set("mode", s.mode.clone().into());
    set_tunnels(m, &s.tunnels);
    let mut set = |k: &str, val: Value| {
        m.insert(k.into(), val);
    };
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
    // 连接页要说是哪个程序；内核缺省的 `strict` 只在有进程类规则时才查，没人选过就设成 `always`。
    // 到这里还写着 `strict` 的是用户的覆写或脚本（订阅自带的已由 `without_default_lookup` 去掉）
    let mode = m.get("find-process-mode").and_then(Value::as_str);
    let chosen = |v: &str| ["strict", "off"].iter().any(|m| v.eq_ignore_ascii_case(m));
    if !mode.is_some_and(chosen) {
        m.insert("find-process-mode".into(), "always".into());
    }
    if s.tun {
        if r.gateway {
            drop_marks(m);
        }
        let t = clean_tun(
            m.get("tun")
                .and_then(Value::as_mapping)
                .unwrap_or(&Mapping::new()),
            r.side_router(),
        );
        m.insert("tun".into(), t.into());
        // 订阅关了 `ipv6`，内核连 TUN 的 IPv6 都不接管，直接连 IPv6 地址的程序就走真实地址出去了。
        // 开着它，再替订阅关掉域名的 IPv6 结果，和原来一样。系统禁用了 IPv6 时内核自己会跳过（看过 1.19.35 源码）
        let v6 = m.insert("ipv6".into(), true.into());
        if v6.is_some_and(|v| v != Value::Bool(true))
            && let Some(d) = m.get_mut("dns").and_then(Value::as_mapping_mut)
        {
            d.insert("ipv6".into(), false.into());
        }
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
    use crate::store::{Settings, Tunnel};
    use serde_yaml_ng::Value;

    fn params() -> RunParams {
        RunParams {
            controller_port: 12345,
            secret: "sek".into(),
            // 没排序、还有重的
            lan: ["192.168.1.5", "10.0.0.2", "192.168.1.5"]
                .map(|ip| ip.parse().unwrap())
                .into(),
            ..Default::default()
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

    /// 连接页要显示程序名：缺省的 `strict` 只在有进程类规则时才查，没写的设成 `always`。
    /// 写明了 `strict`、`off` 的照它的
    #[test]
    fn process_lookup_is_on() {
        for (mode, want) in [
            ("", "always"),
            ("find-process-mode: strict\n", "strict"),
            ("find-process-mode: off\n", "off"),
            // 内核读它不分大小写
            ("find-process-mode: Strict\n", "Strict"),
            ("find-process-mode: Off\n", "Off"),
        ] {
            let out = built(&format!("{mode}proxies: []"), &Settings::default());
            assert_eq!(out["find-process-mode"], want, "{mode}");
        }
        for (route, want) in [
            ("", json!({"find_process": true})),
            (r#""route": null,"#, json!({"find_process": true})),
            (
                r#""route": {"rules": [{"outbound": "d"}]},"#,
                json!({"rules": [{"outbound": "d"}], "find_process": true}),
            ),
            // 形状不对的原样交给内核自检去拒，保住旧配置，不能换成空的照样加载
            (r#""route": "x","#, json!("x")),
            (r#""route": [],"#, json!([])),
            (
                r#""route": {"rules": "x"},"#,
                json!({"rules": "x", "find_process": true}),
            ),
        ] {
            let out = sb(&format!(r#"{{{route} "outbounds": []}}"#));
            assert_eq!(out["route"], want, "{route}");
        }
    }

    /// 订阅自带的 `strict` 去掉，别的原样返回（一个字节都不动）
    #[test]
    fn default_lookup_is_dropped() {
        for (sub, kept) in [
            ("find-process-mode: strict\na: 1\n", false),
            ("{find-process-mode: STRICT, a: 1}", false),
            ("x: &x {find-process-mode: strict}\n<<: *x\na: 1\n", false),
            ("find-process-mode: off\na: 1\n", true),
            ("find-process-mode: always\na: 1\n", true),
            ("find-process-mode:\na: 1\n", true),
            ("a: 1\n", true),
        ] {
            let out = without_default_lookup(sub.into()).unwrap();
            if kept {
                assert_eq!(out, sub);
            } else {
                let v: Value = serde_yaml_ng::from_str(&out).unwrap();
                assert!(v.get("find-process-mode").is_none(), "{sub}: {out}");
                assert_eq!(v["a"], 1, "{sub}: {out}");
            }
        }
        assert!(without_default_lookup("- a".into()).is_err());
        // 去掉之后是重新输出的一份，长得像数字、日期、布尔的字符串读回来还得是字符串
        let tricky = [
            "1_000",
            "2024-01-01",
            "0x1F",
            "0o17",
            "0b11",
            "012",
            "+12",
            "1e3",
            "12:30",
            ".inf",
            ".nan",
            "null",
            "Null",
            "~",
            "true",
            "TRUE",
            "yes",
            "on",
            "off",
            "",
            "<<",
        ];
        let list = tricky.map(|v| format!("'{v}'")).join(", ");
        let sub = format!("find-process-mode: strict\nv: [{list}]\n");
        let out = without_default_lookup(sub).unwrap();
        let v: Value = serde_yaml_ng::from_str(&out).unwrap();
        let want: Vec<Value> = tricky.map(Value::from).to_vec();
        assert_eq!(v["v"], Value::from(want), "{out}");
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

    /// 带引号的数字、日期要一直是字符串：引号丢了，内核（Go 的 YAML 解析）会把密码 `1_000` 读成 1000，
    /// 日期则整份拒绝（实测 1.19.35）
    #[test]
    fn quoted_strings_stay_strings() {
        for (word, quoted) in [
            ("1_000", r#""1_000""#),
            ("0X1F", r#""0X1F""#),
            ("2024-01-02", r#""2024-01-02""#),
            ("0o17", r#""0o17""#),
            ("~", r#""~""#),
            ("a\"\\\n", r#""a\"\\\n""#),
            // 这几个字符在 YAML 里不是换行就是不合法，不能原样写出去
            (
                "\u{7f}\u{85}\u{2028}\u{feff}",
                r#""\u007f\u0085\u2028\ufeff""#,
            ),
            ("节点🇭🇰", r#""节点🇭🇰""#),
        ] {
            let sub = format!(
                "proxies:\n  - {{name: a, type: ss, server: h, port: 1, cipher: aes-128-gcm, password: {quoted}}}\nrules: ['MATCH,a']\n"
            );
            let cantabox = build_cantabox(&sub, &tun_on(), &params(), &rp())
                .unwrap()
                .mihomo;
            for text in [
                build(&sub, &Settings::default(), &params()).unwrap(),
                cantabox,
            ] {
                assert!(text.contains(quoted), "{word}: {text}");
                assert_eq!(parse(&text).unwrap()["proxies"][0]["password"], word);
            }
        }
        // 键的先后、数字和布尔值不变；JSON 写不出来的键照旧能用
        let odd = "b: 1\na: [1.5, true, null, 18446744073709551615, {1: x}]\nproxies: []\n";
        let text = build(odd, &tun_on(), &params()).unwrap();
        let v = parse(&text).unwrap();
        assert_eq!(
            v["a"],
            parse("a: [1.5, true, null, 18446744073709551615, {'1': x}]").unwrap()["a"]
        );
        build(&format!("{odd}~: x\n"), &tun_on(), &params()).unwrap();
        let keys: Vec<_> = v.as_mapping().unwrap().keys().take(3).collect();
        assert_eq!(keys, ["b", "a", "proxies"]);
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

    /// 测速通道：专用端口固定走一个隐藏的可选组，只听本机；两种内核都是
    #[test]
    fn speed_channel_is_added_for_both_kernels() {
        const PORT: u16 = 23456;
        let p = |speed_port| RunParams {
            speed_port,
            ..params()
        };
        let mihomo = |sub: &str, port| {
            let out = build(sub, &with(true, 0, 0), &p(port)).unwrap();
            (serde_yaml_ng::from_str::<Value>(&out).unwrap(), out)
        };
        let sub = "proxies: [{name: a, type: direct}]\n";
        let (v, out) = mihomo(sub, PORT);
        let group: Value = serde_yaml_ng::from_str(
            "{name: CANTABOX-SPEEDTEST, type: select, proxies: [REJECT], include-all: true, hidden: true}",
        )
        .unwrap();
        let groups = v["proxy-groups"].as_sequence().unwrap();
        let mut got = groups.last().unwrap().clone();
        // 和别的 `include-all` 组一样要挡 easytier
        got.as_mapping_mut().unwrap().remove("exclude-type");
        assert_eq!(got, group);
        let listener: Value = serde_yaml_ng::from_str(
            "{name: cantabox-speedtest, type: mixed, listen: 127.0.0.1, port: 23456, udp: false, proxy: CANTABOX-SPEEDTEST}",
        )
        .unwrap();
        let listeners = v["listeners"].as_sequence().unwrap();
        assert_eq!(listeners.last(), Some(&listener));
        assert!(listeners.len() > 1, "局域网的监听还在");
        assert_eq!(speed_port(Flavor::Mihomo, &out), Some(PORT));
        assert!(!lan_listens(&out).contains(&Ipv4Addr::LOCALHOST));
        assert!(!outbounds(&out).contains(&SPEED_GROUP.to_string()));
        // 端口没分配、订阅自己占了名字：什么都不加
        let taken = "proxies: [{name: CANTABOX-SPEEDTEST, type: direct}]\n";
        for (sub, port) in [(sub, 0), (taken, PORT)] {
            let (_, out) = mihomo(sub, port);
            assert_eq!(speed_port(Flavor::Mihomo, &out), None, "{sub} {port}");
        }

        let single = |body: &str, port| {
            let out = build_singbox(body, &Settings::default(), &p(port), "s").unwrap();
            (serde_json::from_str::<J>(&out).unwrap(), out)
        };
        let body = r#"{"outbounds": [
            {"type": "selector", "tag": "sel", "outbounds": ["n"]},
            {"type": "urltest", "tag": "auto", "outbounds": ["n"]},
            {"type": "direct", "tag": "d"}, {"type": "block", "tag": "b"},
            {"type": "socks", "tag": "n", "server": "127.0.0.1", "server_port": 1}],
            "endpoints": [{"type": "wireguard", "tag": "wg"}],
            "route": {"rules": [{"domain": ["a.invalid"], "outbound": "d"}]}}"#;
        let (v, out) = single(body, PORT);
        assert_eq!(
            v["outbounds"].as_array().unwrap().last().unwrap(),
            &json!({"type": "selector", "tag": SPEED_GROUP, "outbounds": ["n", "wg"]})
        );
        assert_eq!(
            v["inbounds"].as_array().unwrap().last().unwrap(),
            &json!({"type": "mixed", "tag": SPEED_TAG, "listen": LOOPBACK, "listen_port": PORT})
        );
        let rules = v["route"]["rules"].as_array().unwrap();
        // 端点进来的连接仍然先被拒，然后才轮到测速，订阅的规则在后面
        assert_eq!(rules[0]["action"], "reject");
        assert_eq!(
            rules[1],
            json!({"inbound": [SPEED_TAG], "action": "route", "outbound": SPEED_GROUP})
        );
        assert_eq!(speed_port(Flavor::SingBox, &out), Some(PORT));
        let none = r#"{"outbounds": [{"type": "direct", "tag": "d"}]}"#;
        let taken = r#"{"outbounds": [{"type": "socks", "tag": "CANTABOX-SPEEDTEST"}]}"#;
        for (body, port) in [(body, 0), (none, PORT), (taken, PORT)] {
            let (_, out) = single(body, port);
            assert_eq!(speed_port(Flavor::SingBox, &out), None, "{body} {port}");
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
                    let mut t = clean_tun_inbound(&J::Null, false, None);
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

    /// 流量隧道只看设置：订阅自带的不算，只听本机，出口不在这份配置里的整条不写
    #[test]
    fn tunnels_come_from_the_settings_only() {
        let body = "proxies: [{name: '甲, 乙', type: direct}]\nproxy-groups: [{name: PICK, type: select, proxies: [DIRECT]}]\ntunnels: ['tcp,0.0.0.0:7001,1.1.1.1:53,DIRECT']\nrules: ['MATCH,PICK']\n";
        let t = |port, network: &str, proxy: &str| Tunnel {
            network: network.into(),
            port,
            target: "example.com:443".into(),
            proxy: proxy.into(),
        };
        let s = Settings {
            tunnels: vec![
                t(7001, "tcp", ""),
                t(7002, "tcp/udp", "PICK"),
                t(7003, "udp", "甲, 乙"),
                t(7004, "tcp", "DIRECT"),
                t(7005, "tcp", "没有的"),
            ],
            ..Default::default()
        };
        let built = build(body, &s, &params()).unwrap();
        let v: Value = serde_yaml_ng::from_str(&built).unwrap();
        let want: Value = serde_yaml_ng::from_str(
            "[{network: [tcp], address: '127.0.0.1:7001', target: 'example.com:443'},
              {network: [tcp, udp], address: '127.0.0.1:7002', target: 'example.com:443', proxy: PICK},
              {network: [udp], address: '127.0.0.1:7003', target: 'example.com:443', proxy: '甲, 乙'},
              {network: [tcp], address: '127.0.0.1:7004', target: 'example.com:443', proxy: DIRECT}]",
        )
        .unwrap();
        assert_eq!(v["tunnels"], want);
        // 起内核前这些端口也要查占用
        let ports: Vec<_> = entries(Flavor::Mihomo, &built)
            .iter()
            .map(|e| (e.port, e.udp, e.lan))
            .collect();
        assert_eq!(
            ports,
            [
                (9527, true, false),
                (7001, false, false),
                (7002, true, false),
                (7003, true, false),
                (7004, false, false),
            ]
        );
        let none = build(body, &Settings::default(), &params()).unwrap();
        let v: Value = serde_yaml_ng::from_str(&none).unwrap();
        assert!(v.get("tunnels").is_none(), "{none}");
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

    /// 选中的节点不收 UDP 时，内核跳过这条规则接着往下找，规则走完就直连（实测 1.19.35），真实 IP 就漏了。
    /// 兜底的 `MATCH` 之后还要有一条拒绝的接住它们；没有兜底的本来就让没匹配上的直连，不添
    #[test]
    fn udp_never_falls_past_the_last_rule() {
        for (rules, want) in [
            ("['MATCH,PROXY']", &["MATCH,PROXY", "MATCH,REJECT"][..]),
            ("['match , PROXY']", &["match , PROXY", "MATCH,REJECT"]),
            // 自己写了的不重复添
            (
                "['MATCH,PROXY', 'MATCH, REJECT']",
                &["MATCH,PROXY", "MATCH, REJECT"],
            ),
            ("['DOMAIN,a.example,PROXY']", &["DOMAIN,a.example,PROXY"]),
            ("[]", &[]),
        ] {
            let sub = format!("cantabox: 1\nproxies: []\nrules: {rules}\n");
            let relay = build_cantabox(&sub, &Settings::default(), &params(), &rp());
            for text in [
                build(&sub, &Settings::default(), &params()).unwrap(),
                relay.unwrap().mihomo,
            ] {
                let v = parse(&text).unwrap();
                let got: Vec<_> = v["rules"].as_sequence().unwrap().iter().collect();
                assert_eq!(got, want.iter().collect::<Vec<_>>(), "{rules}");
            }
        }
        for sub in ["proxies: []", "rules: null", "rules: 5"] {
            build(sub, &Settings::default(), &params()).unwrap();
        }
    }

    fn leftover(choice: &str) -> Settings {
        Settings {
            leftover_udp: choice.into(),
            ..Default::default()
        }
    }

    /// 节点不收的 UDP 怎么办由用户定：`direct` 放它直连，其余照旧拒绝。订阅自己接的那条换成用户选的
    #[test]
    fn leftover_udp_goes_where_the_user_says() {
        for (choice, rules, want) in [
            (
                "direct",
                "['MATCH,PROXY']",
                &["MATCH,PROXY", "MATCH,DIRECT"][..],
            ),
            (
                "direct",
                "['MATCH,PROXY', 'MATCH, REJECT']",
                &["MATCH,PROXY", "MATCH,DIRECT"],
            ),
            (
                "reject",
                "['MATCH,PROXY', 'match , DIRECT']",
                &["MATCH,PROXY", "MATCH,REJECT"],
            ),
            // 一样的不重复添
            (
                "direct",
                "['MATCH,PROXY', 'MATCH, DIRECT']",
                &["MATCH,PROXY", "MATCH, DIRECT"],
            ),
            ("direct", "['MATCH,DIRECT']", &["MATCH,DIRECT"]),
            // 订阅只有这一条兜底时不是它“接的”，不能换掉
            (
                "reject",
                "['MATCH,DIRECT']",
                &["MATCH,DIRECT", "MATCH,REJECT"],
            ),
            (
                "direct",
                "['MATCH,REJECT']",
                &["MATCH,REJECT", "MATCH,DIRECT"],
            ),
            // 没有兜底的不动
            (
                "direct",
                "['DOMAIN,a.example,PROXY']",
                &["DOMAIN,a.example,PROXY"],
            ),
            ("proxy", "['MATCH,PROXY']", &["MATCH,PROXY", "MATCH,REJECT"]),
            // 认不出的值按拒绝算
            ("", "['MATCH,PROXY']", &["MATCH,PROXY", "MATCH,REJECT"]),
        ] {
            let sub = format!("cantabox: 1\nproxies: []\nrules: {rules}\n");
            let s = leftover(choice);
            let relay = build_cantabox(&sub, &s, &params(), &rp());
            for text in [build(&sub, &s, &params()).unwrap(), relay.unwrap().mihomo] {
                let v = parse(&text).unwrap();
                let got: Vec<_> = v["rules"].as_sequence().unwrap().iter().collect();
                assert_eq!(got, want.iter().collect::<Vec<_>>(), "{choice} {rules}");
            }
        }
    }

    /// 选“走节点”时给认得出能走 UDP 的节点打开它；snell v1、v2 打开了整份配置自检失败（实测）
    #[test]
    fn udp_is_forced_on_nodes_that_can() {
        for (node, forced) in [
            ("type: ss", true),
            ("type: ss, udp: false", true),
            ("type: ss, UDP: false", true),
            ("type: ss, udp: false, Udp: false", true),
            ("type: snell", false),
            ("type: snell, version: 1", false),
            ("type: snell, version: '2'", false),
            ("type: Snell, Version: 2", false),
            ("type: snell, version: 3", true),
            ("type: snell, version: '4'", true),
            ("type: snell, version: 5", true),
        ] {
            let sub = format!("proxies: [{{name: a, {node}}}]\n");
            let given = &parse(&sub).unwrap()["proxies"][0];
            let got = built(&sub, &leftover("proxy"))["proxies"][0].clone();
            if forced {
                let m = got.as_mapping().unwrap();
                let udp: Vec<_> = m
                    .iter()
                    .filter(|(k, _)| k.as_str().unwrap().eq_ignore_ascii_case("udp"))
                    .collect();
                assert_eq!(udp, [(&Value::from("udp"), &Value::from(true))], "{node}");
            } else {
                assert_eq!(&got, given, "{node}");
            }
            for choice in ["reject", "direct"] {
                let kept = built(&sub, &leftover(choice));
                assert_eq!(&kept["proxies"][0], given, "{choice} {node}");
            }
        }
    }

    /// 节点集的内容由内核下载，只能靠 `override` 里的表达式打开；别的覆盖项要留着
    #[test]
    fn udp_is_forced_on_node_sets() {
        let expr = format!("override-expr: ['{FORCE_UDP}']");
        for (given, key, want) in [
            (
                ", override: {udp: false, skip-cert-verify: true}",
                "override",
                format!("{{skip-cert-verify: true, {expr}}}"),
            ),
            ("", "override", format!("{{{expr}}}")),
            (", override: null", "override", format!("{{{expr}}}")),
            (", override: 5", "override", format!("{{{expr}}}")),
            (
                ", Override: {UDP: false, additional-prefix: x}",
                "Override",
                format!("{{additional-prefix: x, {expr}}}"),
            ),
        ] {
            let sub = format!("proxy-providers: {{p: {{type: http, url: u{given}}}, q: 5}}\n");
            let out = built(&sub, &leftover("proxy"));
            let p = out["proxy-providers"]["p"].as_mapping().unwrap();
            let want: Value = serde_yaml_ng::from_str(&want).unwrap();
            assert_eq!(p[key], want, "{given}");
            let overrides = p
                .keys()
                .filter(|k| k.as_str().unwrap().eq_ignore_ascii_case("override"));
            assert_eq!(overrides.count(), 1, "{given}");
            for choice in ["reject", "direct"] {
                let kept = built(&sub, &leftover(choice));
                let p = &kept["proxy-providers"]["p"];
                assert_eq!(
                    p.get(key),
                    parse(&sub).unwrap()["proxy-providers"]["p"].get(key)
                );
            }
        }
    }

    #[test]
    fn keeps_proxies_and_rules() {
        let input = "proxies:\n  - {name: a, type: ss, server: 1.2.3.4, port: 1, cipher: aes-128-gcm, password: p}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a]}\nrules:\n  - MATCH,PROXY\n";
        let a: Value = serde_yaml_ng::from_str(input).unwrap();
        let b: Value =
            serde_yaml_ng::from_str(&build(input, &Settings::default(), &params()).unwrap())
                .unwrap();
        for k in ["proxies", "proxy-groups"] {
            assert_eq!(a[k], b[k]);
        }
        assert_eq!(a["rules"][0], b["rules"][0]);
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

    /// 出站按类型白名单放行。`bridge` 不用选中，内核一启动就动路由表：Linux 上能把 root 的主路由表清空，
    /// macOS 上会打开 IP 转发、加载 pf 规则
    #[test]
    fn singbox_outbound_types_are_whitelisted() {
        let one = |kind: &str| {
            let body = format!(r#"{{"outbounds": [{{"type": {kind}, "tag": "x"}}]}}"#);
            build_singbox(&body, &tun_on(), &params(), "c")
        };
        for kind in ["bridge", "tor", "以后新加的"] {
            let e = one(&format!("\"{kind}\"")).unwrap_err();
            assert!(e.contains(kind), "{kind}: {e}");
        }
        for odd in ["5", "null", "[\"bridge\"]"] {
            assert!(one(odd).is_err(), "{odd}");
        }
        for kind in SINGBOX_OUTBOUNDS {
            one(&format!("\"{kind}\"")).unwrap();
        }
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
        let hijack = |y: &str| clean_tun(&tun(y), None)["dns-hijack"].clone();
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
            let once = clean_tun(&tun(y), None);
            assert_eq!(clean_tun(&once, None), once, "{y}");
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
                "MATCH,PROXY".into(),
                "MATCH,REJECT".into(),
            ]
        );
        assert_eq!(
            rules(&Settings::default(), input),
            ["MATCH,PROXY", "MATCH,REJECT"]
        );
        // 没有中转节点就不加
        let plain = "cantabox: 1\nproxies: []\nrules:\n  - MATCH,DIRECT\n";
        assert_eq!(rules(&tun_on(), plain), ["MATCH,DIRECT", "MATCH,REJECT"]);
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
                 "address": ["172.19.0.1/30", "fdfe:dcba:9876::1/126"], "stack": "system"}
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
            assert_eq!(out["route"]["find_process"], true, "{route}");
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

    /// TUN 网卡没有 IPv6 地址，sing-box 就不加 IPv6 路由，双栈网站全走真实地址
    #[test]
    fn singbox_tun_takes_ipv6_too() {
        const V4: &str = "172.19.0.1/30";
        const V6: &str = "fdfe:dcba:9876::1/126";
        for (address, want) in [
            ("", vec![V4, V6]),
            (r#", "address": ["10.0.0.1/30"]"#, vec!["10.0.0.1/30", V6]),
            // sing-box 也收单个字符串
            (r#", "address": "10.0.0.1/30""#, vec!["10.0.0.1/30", V6]),
            (r#", "address": ["fd00::1/64"]"#, vec!["fd00::1/64", V4]),
            (
                r#", "address": ["fd00::1/64", "10.0.0.1/30"]"#,
                vec!["fd00::1/64", "10.0.0.1/30"],
            ),
            (r#", "address": null"#, vec![V4, V6]),
        ] {
            let body = format!(
                r#"{{"inbounds": [{{"type": "tun", "tag": "t"{address}}}], "outbounds": []}}"#
            );
            let out = sb_tun(&body);
            assert_eq!(out["inbounds"][1]["address"], json!(want), "{address}");
            // 系统禁用了 IPv6：网卡加不上这种地址，写了内核就起不来
            let p = RunParams {
                no_ipv6: true,
                ..params()
            };
            let out = build_singbox(&body, &tun_on(), &p, "c").unwrap();
            let out: J = serde_json::from_str(&out).unwrap();
            let v4: Vec<_> = want.into_iter().filter(|a| !a.contains(':')).collect();
            assert_eq!(out["inbounds"][1]["address"], json!(v4), "{address}");
        }
    }

    /// 订阅写了 `ipv6: false` 时内核连 TUN 的 IPv6 都不接管，直接连 IPv6 地址的程序就漏了。
    /// 订阅不想要的只是 IPv6 的解析结果，这个照旧
    #[test]
    fn tun_takes_ipv6_even_if_the_subscription_turns_it_off() {
        for off in ["false", "no", "'false'"] {
            let sub = format!(
                "ipv6: {off}\ndns: {{enable: true, ipv6: true, nameserver: [1.1.1.1]}}\nproxies: []"
            );
            let out = built(&sub, &tun_on());
            assert_eq!(out["ipv6"], true, "{off}");
            assert_eq!(out["dns"]["ipv6"], false, "{off}");
        }
        for sub in ["proxies: []", "ipv6: true\nproxies: []"] {
            let sub = format!("{sub}\ndns: {{enable: true, ipv6: true}}");
            let out = built(&sub, &tun_on());
            assert_eq!(
                (&out["ipv6"], &out["dns"]["ipv6"]),
                (&true.into(), &true.into())
            );
        }
        let out = built("ipv6: false\nproxies: []", &Settings::default());
        assert_eq!(out["ipv6"], false, "没开 TUN 就不碰");
    }

    /// 旁路由要内核自己接管转发来的流量。开不开只看客户端，订阅写的一律不算
    #[test]
    fn gateway_turns_on_redirect() {
        let own = "tun: {auto-redirect: false, auto-redirect-input-mark: 1, auto-redirect-output-mark: 2}\nproxies: []";
        let own_sb = r#"{"inbounds": [{"type": "tun", "auto_redirect": false, "auto_redirect_input_mark": "0x1", "auto_redirect_output_mark": "0x2"}], "outbounds": []}"#;
        for gateway in [false, true] {
            let p = RunParams {
                gateway,
                ..params()
            };
            for sub in [
                "proxies: []",
                own,
                "tun: {auto-redirect: true}\nproxies: []",
            ] {
                let out = parse(&build(sub, &tun_on(), &p).unwrap()).unwrap();
                let got: Vec<_> = out["tun"]
                    .as_mapping()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| k.as_str().unwrap().contains("redirect"))
                    .map(|(k, v)| (k.as_str().unwrap(), v.as_bool()))
                    .collect();
                let want = gateway.then_some(("auto-redirect", Some(true)));
                assert_eq!(got, Vec::from_iter(want), "{gateway} {sub}");
            }
            for sub in [r#"{"outbounds": []}"#, own_sb] {
                let out = build_singbox(sub, &tun_on(), &p, "c").unwrap();
                let out: J = serde_json::from_str(&out).unwrap();
                let got: Vec<_> = out["inbounds"][1]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| k.contains("redirect"))
                    .map(|(k, v)| (k.as_str(), v.as_bool()))
                    .collect();
                let want = gateway.then_some(("auto_redirect", Some(true)));
                assert_eq!(got, Vec::from_iter(want), "{gateway} {sub}");
            }
            // 设备把这台机器当 DNS 用，订阅写的“不劫持”不能照办
            for (given, off, on) in [
                ("[]", "[]", r#"["any:53"]"#),
                ("null", "null", r#"["any:53"]"#),
                (
                    r#"["tcp://any:53"]"#,
                    r#"["tcp://any:53"]"#,
                    r#"["tcp://any:53"]"#,
                ),
            ] {
                let sub = format!("tun: {{dns-hijack: {given}}}\nproxies: []");
                let out = parse(&build(&sub, &tun_on(), &p).unwrap()).unwrap();
                let want: Value = serde_yaml_ng::from_str(if gateway { on } else { off }).unwrap();
                assert_eq!(out["tun"]["dns-hijack"], want, "{gateway} {given}");
            }
        }
    }

    /// `auto-redirect` 靠打在包上的标记认出内核自己的流量，订阅另设的标记要去掉
    #[test]
    fn gateway_drops_subscription_marks() {
        let sub = "routing-mark: 6666\nproxies: [{name: a, type: direct, routing-mark: 1}, {name: b, type: direct, Routing-Mark: 2}]\nproxy-providers: {p: {type: http, url: u, override: {routing-mark: 3, udp: true}}}\n";
        let sb = r#"{"outbounds": [{"type": "direct", "tag": "d", "routing_mark": 1}], "route": {"default_mark": 2}, "dns": {"servers": [{"type": "udp", "server": "1.1.1.1", "routing_mark": 3}]}}"#;
        for (gateway, tun) in [(false, true), (true, false), (true, true)] {
            let p = RunParams {
                gateway,
                ..params()
            };
            let s = Settings {
                tun,
                ..Default::default()
            };
            let kept = !(gateway && tun);
            let m = build(sub, &s, &p).unwrap().to_ascii_lowercase();
            assert_eq!(
                m.matches("routing-mark").count(),
                if kept { 4 } else { 0 },
                "{gateway} {tun} {m}"
            );
            assert!(m.contains(r#""udp": true"#), "别的键不动：{m}");
            let out = build_singbox(sb, &s, &p, "c").unwrap();
            assert_eq!(
                out.matches("_mark").count(),
                if kept { 3 } else { 0 },
                "{gateway} {tun} {out}"
            );
        }
    }

    /// 局域网和旁路由都开着时只对选定网卡开入口。mihomo 按调用处筛好的地址逐个监听；sing-box 只能听
    /// `0.0.0.0`，就只听本机：数出来只有一块局域网网卡也不行，拨号、VPN、容器的网卡不算局域网网卡，却一样够得着
    #[test]
    fn gateway_keeps_entries_off_other_nics() {
        let s = with(true, 0, 0);
        let p = RunParams {
            gateway: true,
            lan: vec![Ipv4Addr::new(192, 168, 1, 5)],
            ..params()
        };
        let out = build("proxies: []", &s, &p).unwrap();
        assert_eq!(lan_listens(&out), p.lan.iter().copied().collect());

        for (gateway, want) in [(false, LAN_V4), (true, LOOPBACK)] {
            let p = RunParams {
                gateway,
                ..params()
            };
            let out = build_singbox(r#"{"outbounds": []}"#, &s, &p, "c").unwrap();
            let out: J = serde_json::from_str(&out).unwrap();
            assert_eq!(out["inbounds"][0]["listen"], want, "{gateway}");
        }
    }

    /// 旁路由时内核只接管选定的网卡：别的（服务按现有网卡算好的）列进排除清单，订阅写的排除清单不算。
    /// 只接管哪些（`include-interface`）会让本机自己的流量绕开内核（虚拟机上实测），任何时候都不能出现
    #[test]
    fn gateway_excludes_the_other_nics() {
        let sub = "tun: {device: tun7, include-interface: [eth0], exclude-interface: [eth9]}\nproxies: []";
        let sub_sb = r#"{"inbounds": [{"type": "tun", "interface_name": "tun7", "include_interface": ["eth0"], "exclude_interface": ["eth9"]}], "outbounds": []}"#;
        let two = || vec!["ppp0".to_string(), "wlan0".into()];
        for (gateway, others, want) in [
            (false, two(), None),
            (true, vec![], None),
            (true, two(), Some(two())),
        ] {
            let p = RunParams {
                gateway,
                other_nics: others,
                ..params()
            };
            let list = |v: Option<&Value>| {
                v.map(|v| serde_yaml_ng::from_value::<Vec<String>>(v.clone()).unwrap())
            };
            // 内核的 TUN 用固定的名字，排除清单靠名字认出它（别的 TUN 都要排除）
            let name = gateway.then_some("cbxtun");
            let out = parse(&build(sub, &tun_on(), &p).unwrap()).unwrap();
            assert_eq!(list(out["tun"].get("include-interface")), None);
            assert_eq!(list(out["tun"].get("exclude-interface")), want, "{gateway}");
            assert_eq!(out["tun"].get("device").and_then(Value::as_str), name);

            let out = build_singbox(sub_sb, &tun_on(), &p, "c").unwrap();
            let t = &serde_json::from_str::<J>(&out).unwrap()["inbounds"][1];
            assert_eq!(t["type"], "tun");
            assert_eq!(t.get("interface_name").and_then(J::as_str), name);
            assert!(t.get("include_interface").is_none(), "{t}");
            let got = t
                .get("exclude_interface")
                .map(|v| serde_json::from_value::<Vec<String>>(v.clone()).unwrap());
            assert_eq!(got, want, "{gateway}");
        }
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
        let c = clean_tun_inbound(&dirty, false, None);
        assert_eq!(
            c,
            json!({
                "type": "tun", "auto_route": true,
                "address": ["10.0.0.1/30", "fdfe:dcba:9876::1/126"], "mtu": 1400, "stack": "gvisor",
                "route_address": ["1.0.0.0/8"], "route_exclude_address": ["2.0.0.0/8"],
                "strict_route": true
            }),
            "只留白名单键，强制 type 与 auto_route，不带 tag"
        );
        // 缺省值；非对象输入也不 panic
        for empty in [json!({}), J::Null, json!("x")] {
            assert_eq!(
                clean_tun_inbound(&empty, false, None),
                json!({"type": "tun", "auto_route": true,
                    "address": ["172.19.0.1/30", "fdfe:dcba:9876::1/126"], "stack": "system"})
            );
        }
        // 服务端 harden 会对已清洗过的配置再调一次
        for x in [dirty, json!({}), json!({"stack": "mixed"})] {
            let once = clean_tun_inbound(&x, false, None);
            assert_eq!(clean_tun_inbound(&once, false, None), once);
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
