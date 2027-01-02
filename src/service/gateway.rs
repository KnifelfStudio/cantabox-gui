//! 旁路由（只有 Linux）：内核自己接管转发来的流量（`auto-redirect`），服务管系统开关、挡住没进 TUN 的转发流量，
//! 停用时还原。做法照 `scripts/test-gateway.py` 的 `Gateway.on/off`（Debian 13 上 mihomo、sing-box 都验过）。
//!
//! 打开：原值记进 `gateway.json` → 策略路由 9120、9121 → `ip_forward=1`。先挡后开，任何时刻都没有“开了转发但没挡”。
//! 两条规则排在 TUN 的 9000–9010 之后：内核在跑时转发来的包先进 TUN；内核停了才落到这里，9120 让去局域网、
//! 容器网段（缺省路由以外）的照常走，9121 把要走缺省路由出去的拒掉。实测去掉这两条，内核被杀后设备的 UDP
//! 直接从主路由出去，露出真实地址。规则挡哪些网卡进来的见 `selector`；内核只接管选定的网卡，别的列进
//! `exclude-interface`（见 `exclude`），那边的包落到这两条规则上。
//! 停用倒着来：`ip_forward` 最先写回（写它会连带改每块网卡的 `forwarding` 和 `accept_redirects`），再把记下的
//! 逐个写回（sing-box 会改 `rp_filter`、IPv6 转发、`accept_ra`，而且不还原），都成了才删记录，最后删规则。
//! 内核自己退出、服务退出（重装、`systemctl stop`）时不还原：旁路由开着、内核没在跑就该断网（计划取舍 8）。
use crate::config::SIDE_TUN;
use crate::store::write_private;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// 跑一条命令（第一项是程序名），成功返回标准输出，失败返回标准错误。参数原样给程序，不经过 shell。测试换成假的
pub type Run = Arc<dyn Fn(&[String]) -> Result<String, String> + Send + Sync>;

/// 旁路由要动的系统：命令、`/proc/sys`、`/sys/class/net`（测试换成临时目录）
#[derive(Clone)]
pub struct Sys {
    pub run: Run,
    pub root: PathBuf,
    pub nics: PathBuf,
    /// 服务隔多久核对一次阻断规则（测试改短）
    pub every: Duration,
}

const FORWARD: &str = "ipv4/ip_forward";
/// IPv6 的总开关（sing-box 会打开，不还原）
const FORWARD6: &str = "ipv6/conf/all/forwarding";
/// 每块网卡（含 `all`、`default`）要记的开关。IPv4 的 `forwarding` 跟着 `ip_forward` 变，单独设过的也要写回
const V4: [&str; 3] = ["forwarding", "rp_filter", "accept_redirects"];
/// sing-box 会改的
const V6: [&str; 2] = ["forwarding", "accept_ra"];
const PREFS: [&str; 2] = ["9120", "9121"];
/// 两条规则在选择条件之后的动作，同 `PREFS` 的顺序
const ACTIONS: [&[&str]; 2] = [
    &["lookup", "main", "suppress_prefixlength", "0"],
    &["unreachable"],
];

/// `gateway.json`
#[derive(Serialize, Deserialize)]
struct Record {
    /// `/proc/sys/kernel/random/boot_id`：重启以后这些开关都回到开机时的样子，记下的原值不再算数
    boot: String,
    dev: String,
    /// `/proc/sys/net/` 下的相对路径 → 原值
    saved: BTreeMap<String, String>,
}

/// 内核接受的网卡名（`dev_valid_name`），另外这个值要拼进 `/proc/sys` 的路径
fn name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 15
        && n != "."
        && n != ".."
        && !n
            .chars()
            .any(|c| c == '/' || c == ':' || c.is_whitespace() || c.is_control())
}

/// 网卡名能不能用：形状对、系统里有、不是 `all`、`default`、`lo`（挡了 `lo` 本机自己就上不了网），也不是内核自己的
/// TUN（真网卡会全被排除、又不挡）。网卡名来自调用方
pub fn check_dev(root: &Path, dev: &str) -> Result<(), String> {
    if !name_ok(dev) || matches!(dev, "all" | "default" | "lo" | SIDE_TUN) {
        return Err(tr!("网卡名不合法", "Invalid network interface name").into());
    }
    if !root.join("net/ipv4/conf").join(dev).is_dir() {
        return Err(trf!(
            "找不到网卡 {dev}",
            "Network interface {dev} not found"
        ));
    }
    Ok(())
}

/// 启动参数关了 IPv6 的机器上没有 `net/ipv6`，`ip -6` 也用不了
fn families(root: &Path) -> &'static [&'static str] {
    if root.join("net/ipv6").is_dir() {
        &["-4", "-6"]
    } else {
        &["-4"]
    }
}

fn boot_id(root: &Path) -> Result<String, String> {
    std::fs::read_to_string(root.join("kernel/random/boot_id"))
        .map(|s| s.trim().to_string())
        .map_err(|e| trf!("读不到开机编号：{e}", "Cannot read the boot id: {e}"))
}

fn read(root: &Path, key: &str) -> io::Result<String> {
    std::fs::read_to_string(root.join("net").join(key)).map(|s| s.trim().to_string())
}

/// 同 `echo v > 文件`，只是不新建：已经没了的网卡不该凭空多出文件
fn write(root: &Path, key: &str, v: &str) -> io::Result<()> {
    #[cfg(test)]
    let old = read(root, key).ok();
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(root.join("net").join(key))?;
    f.write_all(format!("{v}\n").as_bytes())?;
    // 假的 `/proc/sys` 是普通文件，内核的连带改动要自己做
    #[cfg(test)]
    testing::cascade(root, &format!("net/{key}"), old.as_deref(), v);
    Ok(())
}

/// 记下的键只认这几种：记录在 root 的目录里，多防一层，写回时不会写到别处
fn known(key: &str) -> bool {
    if key == FORWARD {
        return true;
    }
    match key.split('/').collect::<Vec<_>>()[..] {
        ["ipv4", "conf", n, leaf] => name_ok(n) && V4.contains(&leaf),
        ["ipv6", "conf", n, leaf] => name_ok(n) && V6.contains(&leaf),
        _ => false,
    }
}

fn snapshot(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let fwd = read(root, FORWARD)
        .map_err(|e| trf!("读不到 ip_forward：{e}", "Cannot read ip_forward: {e}"))?;
    out.insert(FORWARD.to_string(), fwd);
    for (fam, leaves) in [("ipv4", &V4[..]), ("ipv6", &V6[..])] {
        let Ok(dir) = std::fs::read_dir(root.join("net").join(fam).join("conf")) else {
            continue;
        };
        for e in dir.flatten() {
            let Some(n) = e
                .file_name()
                .to_str()
                .filter(|n| name_ok(n))
                .map(String::from)
            else {
                continue;
            };
            for leaf in leaves {
                let key = format!("{fam}/conf/{n}/{leaf}");
                if let Ok(v) = read(root, &key) {
                    out.insert(key, v);
                }
            }
        }
    }
    Ok(out)
}

/// 没有记录、写坏了是 None。上次开机留下的丢掉
fn load(root: &Path, backup: &Path) -> Result<Option<Record>, String> {
    let bytes = match std::fs::read(backup) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        r => r.map_err(|e| {
            trf!(
                "读不到原来的转发设置：{e}",
                "Cannot read the previous forwarding settings: {e}"
            )
        })?,
    };
    // 写坏了（原子写入，只有 root 写得了，不该发生）就当没有：规则留着、转发开着也是挡着的
    let Ok(mut rec) = serde_json::from_slice::<Record>(&bytes) else {
        return Ok(None);
    };
    rec.saved
        .retain(|k, v| known(k) && v.parse::<i64>().is_ok());
    // 不知道 ip_forward 原来是几，就不能删规则（可能放出一个开着转发却没挡的系统）
    if !rec.saved.contains_key(FORWARD) {
        return Ok(None);
    }
    if rec.boot != boot_id(root)? {
        let _ = std::fs::remove_file(backup);
        return Ok(None);
    }
    Ok(Some(rec))
}

fn save(backup: &Path, rec: &Record) -> Result<(), String> {
    let b = serde_json::to_vec(rec).map_err(|e| e.to_string())?;
    write_private(backup, &b).map_err(|e| {
        trf!(
            "无法保存原来的转发设置：{e}",
            "Cannot save the previous forwarding settings: {e}"
        )
    })
}

fn ip(sys: &Sys, args: &[&str]) -> Result<String, String> {
    let all: Vec<String> = ["ip"].iter().chain(args).map(|s| s.to_string()).collect();
    (sys.run)(&all)
}

/// 阻断规则管哪些进来的包，两族各看各的原值。`ip_forward` 是全局的：这一族本来没在转发，就挡下除了本机自己
/// 发的（`lo`）以外所有进来的，不然内核停了时别的网卡那边的设备也能直连出去；本来没人转发，全挡不坏任何事，
/// 内核从 TUN 写回给设备的包去的是直连网段，9120 放行。本来就在转发（Docker 主机之类）：只挡选定的网卡，
/// 别的照旧。做法同 `scripts/test-gateway.py` 的 `Gateway.selector`
fn selector<'a>(rec: &'a Record, fam: &str) -> Vec<&'a str> {
    let key = if fam == "-6" { FORWARD6 } else { FORWARD };
    match rec.saved.get(key).map(String::as_str) {
        Some("1") => vec!["iif", &rec.dev],
        _ => vec!["not", "iif", "lo"],
    }
}

/// 加一条阻断规则。已经有了（换内核时、补规则时）不算错：不先删再加，中间会有一段转发开着却没挡
fn add_rule(sys: &Sys, fam: &str, pref: &str, sel: &[&str], action: &[&str]) -> Result<(), String> {
    let mut args = vec![fam, "rule", "add", "pref", pref];
    args.extend(sel);
    args.extend(action);
    match ip(sys, &args) {
        Err(e) if e.contains("File exists") => Ok(()),
        r => r
            .map(|_| ())
            .map_err(|e| trf!("无法添加策略路由：{e}", "Cannot add the routing rule: {e}")),
    }
}

/// 这一族已有策略路由的优先级（`ip rule show` 每行开头是 `9121:`）
fn prefs(sys: &Sys, fam: &str) -> Result<Vec<String>, String> {
    let out = ip(sys, &[fam, "rule", "show"])?;
    Ok(out
        .lines()
        .filter_map(|l| Some(l.trim_start().split_once(':')?.0.to_string()))
        .collect())
}

/// 我们的优先级上还有规则。查不了返回错误：猜“有”会把本来开着的转发记成没开，猜“没有”会把自己开的当原值
fn ours_left(sys: &Sys) -> Result<bool, String> {
    for fam in families(&sys.root) {
        let have = prefs(sys, fam).map_err(|e| {
            trf!(
                "无法查看策略路由：{e}",
                "Cannot list the routing rules: {e}"
            )
        })?;
        if have.iter().any(|p| PREFS.contains(&p.as_str())) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 打开旁路由，或换内核时再打开一次。同一次开机里已经开着同一块网卡：原值不重记（内核已经改过一些了），
/// 只补上缺的规则；换了网卡先把旧的还原。有一步做不成就整个还原，返回错误；原来开着的网卡再装回去
pub fn set(sys: &Sys, backup: &Path, dev: &str) -> Result<(), String> {
    let old = load(&sys.root, backup)?.map(|r| r.dev);
    set_dev(sys, backup, dev).inspect_err(|_| {
        // 换网卡做到一半时旧网卡的开关已经还原、规则已经删了，而旧内核还按旧网卡在跑（内核没在跑时本该挡着）
        if let Some(old) = old {
            let _ = set_dev(sys, backup, &old);
        }
    })
}

fn set_dev(sys: &Sys, backup: &Path, dev: &str) -> Result<(), String> {
    check_dev(&sys.root, dev)?;
    let rec = match load(&sys.root, backup)? {
        Some(r) if r.dev == dev => r,
        old => {
            if old.is_some() {
                // 查不了就别动旧的：下面查新的要等旧规则删掉以后，那时才报错，服务里留着的旧内核就没有阻断规则了
                ours_left(sys)?;
                restore(sys, backup)?;
            }
            let mut saved = snapshot(&sys.root)?;
            // 记录丢了（不该发生）而自己加的规则还在：现在开着的转发多半是自己开的，不能当原值，
            // 不然停用时会留下一台开着转发、却不再挡的机器。`all`、`default`、每块网卡的也算：写回一个开着的
            // `ipv4/conf/all/forwarding`，内核会连带把 `ip_forward` 打开
            if ours_left(sys)? {
                for (k, v) in &mut saved {
                    if k == FORWARD || k.ends_with("/forwarding") {
                        *v = "0".into();
                    }
                }
            }
            Record {
                boot: boot_id(&sys.root)?,
                dev: dev.into(),
                saved,
            }
        }
    };
    // 先记下再改：中途被杀也还原得回来
    save(backup, &rec)?;
    let on = || -> Result<(), String> {
        for fam in families(&sys.root) {
            for (pref, action) in PREFS.iter().zip(ACTIONS) {
                add_rule(sys, fam, pref, &selector(&rec, fam), action)?;
            }
        }
        if read(&sys.root, FORWARD).ok().as_deref() != Some("1") {
            write(&sys.root, FORWARD, "1")
                .map_err(|e| trf!("无法打开转发：{e}", "Cannot turn on forwarding: {e}"))?;
        }
        Ok(())
    };
    on().inspect_err(|_| {
        // 还原不了也只能报最初那个错；记录和规则都留着，下次停用再试
        let _ = restore(sys, backup);
    })
}

/// 停用，按记录还原。没有记录什么都不做。没还原完的留着记录和规则，下次再试
pub fn restore(sys: &Sys, backup: &Path) -> Result<(), String> {
    let Some(rec) = load(&sys.root, backup)? else {
        return Ok(());
    };
    let back = |key: &str, want: &str| -> Result<(), String> {
        match read(&sys.root, key) {
            // 网卡已经没了
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Ok(now) if now == want => return Ok(()),
            _ => {}
        }
        write(&sys.root, key, want)
            .map_err(|e| trf!("无法还原 {key}：{e}", "Cannot restore {key}: {e}"))
    };
    // `load` 保证有它；服务里不用会 panic 的下标
    if let Some(v) = rec.saved.get(FORWARD) {
        back(FORWARD, v)?;
    }
    // `all` 先写、`default` 其次：写 IPv6 的 `all/forwarding` 会改掉每块网卡的，单独设过的要在它后面写回
    let rank = |k: &str| match k.split('/').nth(2) {
        Some("all") => 0,
        Some("default") => 1,
        _ => 2,
    };
    let mut rest: Vec<_> = rec.saved.iter().filter(|(k, _)| *k != FORWARD).collect();
    rest.sort_by_key(|(k, _)| (rank(k), *k));
    let mut failed = None;
    for (k, v) in rest {
        if let Err(e) = back(k, v) {
            failed = Some(e);
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    std::fs::remove_file(backup).map_err(|e| {
        trf!(
            "无法删除原来的转发设置：{e}",
            "Cannot remove the previous forwarding settings: {e}"
        )
    })?;
    for fam in families(&sys.root) {
        for pref in PREFS {
            // 老内核不查重复的规则，可能加过几次。删不掉（已经没了）就停
            for _ in 0..8 {
                if ip(sys, &[fam, "rule", "del", "pref", pref]).is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// 服务启动时调：丢掉上次开机留下的记录。同一次开机的不还原，服务崩溃重启的这一会儿不能放行
pub fn forget_stale(sys: &Sys, backup: &Path) {
    let _ = load(&sys.root, backup);
}

/// 开着旁路由时补上被别人删掉的阻断规则：systemd-networkd 重新配置网卡时会删掉不是它加的策略路由。
/// 只看优先级上有没有规则，有就不动：老内核不查重复，照样加会越积越多。没有记录什么都不做
pub fn ensure(sys: &Sys, backup: &Path) -> Result<(), String> {
    let Some(rec) = load(&sys.root, backup)? else {
        return Ok(());
    };
    for fam in families(&sys.root) {
        let have = prefs(sys, fam)?;
        for (pref, action) in PREFS.iter().zip(ACTIONS) {
            if !have.iter().any(|p| p == pref) {
                add_rule(sys, fam, pref, &selector(&rec, fam), action)?;
            }
        }
    }
    Ok(())
}

/// 内核不接管的网卡（`tun.exclude-interface`），按现在有的网卡算。网卡名来自 `/sys/class/net`。
/// 读不到返回错误：当成“没有别的网卡”就什么都不排除了
pub fn others(sys: &Sys, dev: &str) -> Result<Vec<String>, String> {
    others_in(&sys.nics, dev)
}

/// 同 `others`，给定 `/sys/class/net`。托盘的看护也按它算，清单变了才重起内核
pub fn others_in(nics: &Path, dev: &str) -> Result<Vec<String>, String> {
    let entries: Vec<_> = std::fs::read_dir(nics)
        .and_then(Iterator::collect)
        .map_err(|e| {
            trf!(
                "读不到网卡清单：{e}",
                "Cannot list the network interfaces: {e}"
            )
        })?;
    // 网桥端口、bond 成员：内核看到的流量从上层网卡进来。只有 `master` 的（VRF 成员、OVS 内部口）自己就收得到包
    let port = |p: &Path| p.join("brport").exists() || p.join("bonding_slave").exists();
    if port(&nics.join(dev)) {
        return Err(trf!(
            "{dev} 挂在网桥或 bond 上，旁路由要选那个网桥或 bond",
            "{dev} is a bridge or bond port; choose the bridge or bond instead"
        ));
    }
    let nics: Vec<String> = entries
        .into_iter()
        // `vnetN` 之类随虚拟机来来去去，列进来的话每变一次重起一次内核
        .filter(|e| e.path().is_dir() && !port(&e.path()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| name_ok(n))
        .collect();
    Ok(exclude(&nics, dev))
}

/// 选定的网卡以外都不让内核接管，不然别的网卡那边（另一个网络、VPN、拨号的公网）的设备能把这台机器当没有密码的
/// 代理和 DNS 用。不能反过来只列选定的（`include-interface`）：本机自己的流量就绕开内核直连了。两条都在虚拟机上
/// 实测过（`scripts/test-gateway.py --filter`）。例外，留给内核接管：
/// - `lo`；内核自己的 TUN（`SIDE_TUN`，换内核时旧的还在）。别的 TUN/TAP 不算
/// - 容器网桥和 veth：Docker 主机上容器的流量要经过代理。Docker 自建网络的网桥是 `br-` 加网络编号的前 12 位
///   十六进制；`br-lan` 这类是别的网络
// ponytail: 名字前缀是常见的几种（Docker、Podman、libvirt、CNI、flannel）；LXC 的 `lxcbr0` 之类会被排除，
// 容器流量直连。有人用到再加前缀
fn exclude(nics: &[String], dev: &str) -> Vec<String> {
    const SERVED: [&str; 6] = ["docker", "veth", "virbr", "cni", "podman", "flannel"];
    let docker_net = |n: &str| {
        n.strip_prefix("br-")
            .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let taken = |n: &str| {
        n == dev
            || n == "lo"
            || n == SIDE_TUN
            || SERVED.iter().any(|p| n.starts_with(p))
            || docker_net(n)
    };
    let mut out: Vec<String> = nics.iter().filter(|n| !taken(n)).cloned().collect();
    out.sort();
    out.dedup();
    out
}

/// 防火墙缺省不放行转发时说明是谁挡的：内核不替主机放行 FORWARD，这时设备的 UDP 不通。
/// 只提示、不去改（计划取舍 9）。两个命令都没有就不提示
pub fn problem(run: &Run) -> Option<String> {
    let out = |args: &[&str]| run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    // iptables-nft、Docker、ufw、firewalld 都在 nftables 里；找不到再看旧的 iptables
    let mut found = out(&["nft", "list", "ruleset"])
        .map(|t| nft_drops(&t))
        .unwrap_or_default();
    if found.is_empty() {
        found.extend(iptables_drop(&out(&["iptables", "-S", "FORWARD"]).ok()?));
    }
    if found.is_empty() {
        return None;
    }
    let list: Vec<String> = found.iter().map(describe).collect();
    let list = list.join(if crate::i18n::en() { "; " } else { "；" });
    Some(trf!(
        "防火墙挡着转发（{list}），其他设备的 UDP 不通；请放行这块网卡的转发",
        "The firewall blocks forwarding ({list}), so other devices' UDP fails; allow this interface"
    ))
}

/// 挡着转发的一处：nftables 的哪张表哪条链（None = 旧的 iptables），看着是谁设的
#[derive(Debug, PartialEq)]
struct Blocker {
    place: Option<(String, String, String)>,
    who: Vec<&'static str>,
}

fn describe(b: &Blocker) -> String {
    let place = match &b.place {
        Some((fam, table, chain)) => trf!(
            "nftables 表 {fam} {table} 的 {chain} 链",
            "nftables table {fam} {table}, chain {chain}"
        ),
        None => tr!("iptables 的 FORWARD 链", "the iptables FORWARD chain").into(),
    };
    if b.who.is_empty() {
        return place;
    }
    let who = b.who.join(if crate::i18n::en() { ", " } else { "、" });
    trf!("{place}，看着是 {who} 设的", "{place}, looks like {who}")
}

/// 看字样猜是谁：Docker 的链名大写带 DOCKER，ufw 的都以 ufw 开头，firewalld 的表叫 firewalld、链带 `FORWARD_`
fn who(text: &str) -> Vec<&'static str> {
    [
        ("DOCKER", "Docker"),
        ("ufw", "ufw"),
        ("firewalld", "firewalld"),
        ("FORWARD_", "firewalld"),
    ]
    .iter()
    .filter(|(mark, _)| text.contains(mark))
    .map(|(_, name)| *name)
    .fold(Vec::new(), |mut v, n| {
        if !v.contains(&n) {
            v.push(n);
        }
        v
    })
}

/// 一行里引号、`#` 注释以外的部分
fn code(line: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            '#' if !quoted => break,
            c if !quoted => out.push(c),
            _ => {}
        }
    }
    out
}

/// 不带条件的丢弃、拒绝（firewalld 的转发链缺省放行，最后一条拒绝）。前面可以有计数
fn verdict_drops(words: &[&str]) -> bool {
    let w = match words {
        ["counter", "packets", _, "bytes", _, rest @ ..] => rest,
        w => w,
    };
    matches!(w.first(), Some(&"drop" | &"reject"))
}

/// `nft list ruleset` 里挡着 IPv4 转发的链：挂在 forward 上、缺省丢弃或最后无条件丢弃。
/// 只看 `ip`、`inet` 两族：设备的 IPv6 本来就不经过这里（计划取舍 7）
fn nft_drops(text: &str) -> Vec<Blocker> {
    /// 正在读的链
    #[derive(Default)]
    struct Chain {
        name: String,
        body: String,
        forward: bool,
        policy_drop: bool,
        /// 最后一条语句是无条件丢弃
        last_drops: bool,
    }
    let mut out = Vec::new();
    let (mut depth, mut table, mut chain) = (0usize, None::<(String, String)>, None::<Chain>);
    for line in text.lines() {
        let c = code(line);
        let words: Vec<&str> = c.split_whitespace().collect();
        match (depth, &words[..], chain.as_mut()) {
            (0, ["table", fam, name, "{", ..], _) => {
                table = Some((fam.to_string(), name.to_string()));
            }
            (1, ["chain", name, "{", ..], _) => {
                chain = Some(Chain {
                    name: name.to_string(),
                    ..Default::default()
                });
            }
            // 链里的一条语句（跨行的集合只看第一行）
            (2, w, Some(ch)) if !w.is_empty() && w != ["}"] => {
                ch.body.push_str(line);
                ch.body.push('\n');
                if c.contains("hook forward") {
                    ch.forward = true;
                    ch.policy_drop = c.contains("policy drop");
                } else {
                    ch.last_drops = verdict_drops(w);
                }
            }
            _ => {}
        }
        depth = (depth + c.matches('{').count()).saturating_sub(c.matches('}').count());
        if depth <= 1
            && let Some(ch) = chain.take()
            && let Some((fam, t)) = &table
            && ch.forward
            && (ch.policy_drop || ch.last_drops)
            && matches!(fam.as_str(), "ip" | "inet")
        {
            out.push(Blocker {
                who: who(&format!("{t}\n{}\n{}", ch.name, ch.body)),
                place: Some((fam.clone(), t.clone(), ch.name)),
            });
        }
        if depth == 0 {
            table = None;
        }
    }
    out
}

/// `iptables -S FORWARD`：缺省丢弃，或者有一条无条件的丢弃、拒绝。按词比，跳到 `DROPPED_LOG` 这类自定义链的不算
fn iptables_drop(text: &str) -> Option<Blocker> {
    let blocks = text.lines().any(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        matches!(
            w[..],
            ["-P", "FORWARD", "DROP"]
                | ["-A", "FORWARD", "-j", "DROP"]
                | ["-A", "FORWARD", "-j", "REJECT"]
                | ["-A", "FORWARD", "-j", "REJECT", "--reject-with", _]
        )
    });
    blocks.then(|| Blocker {
        place: None,
        who: who(text),
    })
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::sync::Mutex;

    pub const BOOT: &str = "6a1f0c3e-0000-4000-8000-000000000001";

    /// 假的 `ip`、`nft`、`iptables`。策略路由记在内存里；每条命令连同当时的 `ip_forward` 记下来，
    /// 好查“先挡后开、先关转发再删规则”
    pub struct Fake {
        pub root: PathBuf,
        /// （族、优先级、优先级之后的整段，如 `not iif lo unreachable`）
        pub rules: Mutex<Vec<[String; 3]>>,
        /// 跑过的命令，原样的参数
        pub cmds: Mutex<Vec<Vec<String>>>,
        /// `命令 | 当时的 ip_forward`
        pub log: Mutex<Vec<String>>,
        /// 命令里含这段就失败
        pub fail: Mutex<Option<String>>,
        /// `nft list ruleset`、`iptables -S FORWARD` 的输出；None = 没装
        pub nft: Mutex<Option<String>>,
        pub iptables: Mutex<Option<String>>,
    }

    impl Fake {
        pub fn new(root: &Path) -> Arc<Fake> {
            Arc::new(Fake {
                root: root.into(),
                rules: Default::default(),
                cmds: Default::default(),
                log: Default::default(),
                fail: Default::default(),
                nft: Default::default(),
                iptables: Default::default(),
            })
        }

        pub fn sys(self: &Arc<Fake>) -> Sys {
            Sys {
                run: self.run(),
                root: self.root.clone(),
                nics: nics_dir(&self.root),
                every: Duration::from_secs(10),
            }
        }

        pub fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }

        pub fn rules(&self) -> Vec<[String; 3]> {
            self.rules.lock().unwrap().clone()
        }

        pub fn run(self: &Arc<Fake>) -> Run {
            let f = self.clone();
            Arc::new(move |args: &[String]| {
                let line = args.join(" ");
                let fwd =
                    std::fs::read_to_string(f.root.join("net/ipv4/ip_forward")).unwrap_or_default();
                f.log
                    .lock()
                    .unwrap()
                    .push(format!("{line} | {}", fwd.trim()));
                f.cmds.lock().unwrap().push(args.to_vec());
                if let Some(s) = f.fail.lock().unwrap().as_deref()
                    && line.contains(s)
                {
                    return Err("RTNETLINK answers: Operation not permitted".into());
                }
                let a: Vec<&str> = args.iter().map(String::as_str).collect();
                let mut rules = f.rules.lock().unwrap();
                match a.as_slice() {
                    ["ip", fam, "rule", "add", "pref", pref, spec @ ..] => {
                        let r = [fam.to_string(), pref.to_string(), spec.join(" ")];
                        if rules.contains(&r) {
                            return Err("RTNETLINK answers: File exists".into());
                        }
                        rules.push(r);
                        Ok(String::new())
                    }
                    // 真的输出形如 `9121:\tnot from all iif lo unreachable`，只认开头的优先级
                    ["ip", fam, "rule", "show"] => Ok(rules
                        .iter()
                        .filter(|r| r[0] == *fam)
                        .map(|r| format!("{}:\tfrom all {}\n", r[1], r[2]))
                        .collect()),
                    ["ip", fam, "rule", "del", "pref", pref] => {
                        match rules.iter().position(|r| r[0] == *fam && r[1] == *pref) {
                            Some(i) => {
                                rules.remove(i);
                                Ok(String::new())
                            }
                            None => Err("RTNETLINK answers: No such file or directory".into()),
                        }
                    }
                    ["nft", "list", "ruleset"] => {
                        f.nft.lock().unwrap().clone().ok_or("找不到 nft".into())
                    }
                    ["iptables", "-S", "FORWARD"] => f
                        .iptables
                        .lock()
                        .unwrap()
                        .clone()
                        .ok_or("找不到 iptables".into()),
                    other => panic!("没料到的命令：{other:?}"),
                }
            })
        }
    }

    /// 假的 `/sys/class/net`，放在 `root` 旁边：`tree(root)` 只比 `/proc/sys`
    pub fn nics_dir(root: &Path) -> PathBuf {
        root.with_file_name("class-net")
    }

    /// 一份假的 `/proc/sys`：网卡 `devs` 另加 `all`、`default`、`lo`；`ipv6` 关掉就没有 `net/ipv6`（启动参数关了 IPv6）
    pub fn lab(root: &Path, devs: &[&str], ipv6: bool) {
        put(root, "kernel/random/boot_id", BOOT);
        put(root, "net/ipv4/ip_forward", "0");
        for d in ["all", "default", "lo"].iter().chain(devs) {
            add_nic(root, d, ipv6);
        }
    }

    /// 多一块网卡（像是内核建的 TUN、新插的网卡）。`/sys/class/net` 里没有 `all`、`default`
    pub fn add_nic(root: &Path, dev: &str, ipv6: bool) {
        if !matches!(dev, "all" | "default") {
            std::fs::create_dir_all(nics_dir(root).join(dev)).unwrap();
        }
        let rp = if matches!(dev, "all" | "lo") {
            "0"
        } else {
            "2"
        };
        for (leaf, v) in [
            ("forwarding", "0"),
            ("rp_filter", rp),
            ("accept_redirects", "1"),
            ("send_redirects", "1"),
        ] {
            put(root, &format!("net/ipv4/conf/{dev}/{leaf}"), v);
        }
        if ipv6 {
            for (leaf, v) in [
                ("forwarding", "0"),
                ("accept_ra", "1"),
                ("disable_ipv6", "0"),
            ] {
                put(root, &format!("net/ipv6/conf/{dev}/{leaf}"), v);
            }
        }
    }

    /// 同 `echo v > 文件`，没有就新建
    pub fn put(root: &Path, key: &str, v: &str) {
        let p = root.join(key);
        let old = std::fs::read_to_string(&p).ok();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!("{v}\n")).unwrap();
        cascade(root, key, old.as_deref().map(str::trim), v);
    }

    /// 写转发开关时内核连带改的（`devinet.c` 的 `inet_forward_change`、`addrconf.c` 的 `addrconf_fixup_forwarding`）：
    /// - `ip_forward` 和 `ipv4/conf/all/forwarding` 是同一个变量；值变了，`default`、每块网卡的 `forwarding`
    ///   跟着变，`all/accept_redirects` 设成相反的
    /// - 写 `ipv6/conf/all/forwarding`，`default`、每块网卡的跟着变
    pub fn cascade(root: &Path, key: &str, old: Option<&str>, v: &str) {
        let (fam, changed) = match key {
            "net/ipv4/ip_forward" | "net/ipv4/conf/all/forwarding" => {
                ("ipv4", old.is_some_and(|o| o != v))
            }
            "net/ipv6/conf/all/forwarding" => ("ipv6", true),
            _ => return,
        };
        if !changed {
            return;
        }
        // 只改已经有的文件，也不再往下连带
        let set = |p: PathBuf, v: &str| {
            if p.is_file() {
                std::fs::write(p, format!("{v}\n")).unwrap();
            }
        };
        let conf = root.join("net").join(fam).join("conf");
        for e in std::fs::read_dir(&conf).into_iter().flatten().flatten() {
            set(e.path().join("forwarding"), v);
        }
        if fam == "ipv4" {
            set(root.join("net/ipv4/ip_forward"), v);
            let redirects = if v == "0" { "1" } else { "0" };
            set(conf.join("all/accept_redirects"), redirects);
        }
    }

    pub fn get(root: &Path, key: &str) -> String {
        std::fs::read_to_string(root.join(key))
            .unwrap()
            .trim()
            .into()
    }

    /// 整棵树：相对路径 → 内容
    pub fn tree(root: &Path) -> BTreeMap<String, String> {
        fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, String>) {
            for e in std::fs::read_dir(at).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    // Windows 上是反斜杠：键统一写 `/`，断言里按它认
                    let k = p.strip_prefix(root).unwrap().to_string_lossy();
                    let k = k.replace(std::path::MAIN_SEPARATOR, "/");
                    out.insert(k, std::fs::read_to_string(&p).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    /// sing-box 开 `auto_redirect` 时改的（`redirect_linux.go` `enableForwarding`），它不还原
    pub fn like_singbox(root: &Path) {
        for e in std::fs::read_dir(root.join("net/ipv4/conf"))
            .unwrap()
            .flatten()
        {
            let n = e.file_name().into_string().unwrap();
            put(root, &format!("net/ipv4/conf/{n}/rp_filter"), "0");
        }
        let Ok(v6) = std::fs::read_dir(root.join("net/ipv6/conf")) else {
            return;
        };
        for e in v6.flatten() {
            let n = e.file_name().into_string().unwrap();
            if n != "all" && get(root, &format!("net/ipv6/conf/{n}/accept_ra")) == "1" {
                put(root, &format!("net/ipv6/conf/{n}/accept_ra"), "2");
            }
            put(root, &format!("net/ipv6/conf/{n}/forwarding"), "1");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    /// 先看有没有自己留下的规则（记录丢了的时候），再挡。本来没在转发：除了本机自己发的都挡
    const ADD: [&str; 6] = [
        "ip -4 rule show | 0",
        "ip -6 rule show | 0",
        "ip -4 rule add pref 9120 not iif lo lookup main suppress_prefixlength 0 | 0",
        "ip -4 rule add pref 9121 not iif lo unreachable | 0",
        "ip -6 rule add pref 9120 not iif lo lookup main suppress_prefixlength 0 | 0",
        "ip -6 rule add pref 9121 not iif lo unreachable | 0",
    ];

    fn fake(devs: &[&str], ipv6: bool) -> (tempfile::TempDir, PathBuf, Arc<Fake>, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("sys");
        lab(&root, devs, ipv6);
        let backup = d.path().join("gateway.json");
        let f = Fake::new(&root);
        (d, root, f, backup)
    }

    /// 本来就在转发的机器（Docker 主机之类）
    fn forwarding(root: &Path) {
        put(root, "net/ipv4/ip_forward", "1");
        put(root, "net/ipv6/conf/all/forwarding", "1");
    }

    /// （族、优先级、规则）里只取（族、规则），排好序
    fn specs(f: &Fake) -> Vec<(String, String)> {
        let mut v: Vec<_> = f
            .rules()
            .into_iter()
            .map(|[fam, _, spec]| (fam, spec))
            .collect();
        v.sort();
        v
    }

    /// 先记原值、再挡、最后开转发；停用时先关转发、再写回别的、删记录、最后删规则。中间多出来的网卡不碰，
    /// 已经没了的网卡不报错，其余每个文件和打开前一样
    #[test]
    fn on_blocks_before_forwarding_and_off_puts_everything_back() {
        let (_d, root, f, backup) = fake(&["eth0", "wlan0"], true);
        let before = tree(&root);
        set(&f.sys(), &backup, "eth0").unwrap();
        assert_eq!(f.log(), ADD, "规则全在开转发之前");
        assert_eq!(get(&root, "net/ipv4/ip_forward"), "1");
        assert!(backup.exists());
        assert_eq!(f.rules().len(), 4);

        // 内核起来以后：sing-box 改了一堆开关，建了 TUN，一块 USB 网卡拔掉了
        like_singbox(&root);
        add_nic(&root, "Meta", true);
        put(&root, "net/ipv4/conf/Meta/rp_filter", "0");
        let meta: BTreeMap<_, _> = tree(&root)
            .into_iter()
            .filter(|(k, _)| k.contains("/Meta/"))
            .collect();
        for fam in ["ipv4", "ipv6"] {
            std::fs::remove_dir_all(root.join(format!("net/{fam}/conf/wlan0"))).unwrap();
        }

        f.log.lock().unwrap().clear();
        restore(&f.sys(), &backup).unwrap();
        let mut want = before.clone();
        want.retain(|k, _| !k.contains("/wlan0/"));
        want.extend(meta);
        assert_eq!(tree(&root), want);
        assert!(!backup.exists());
        assert!(f.rules().is_empty());
        let log = f.log();
        assert!(!log.is_empty());
        assert!(
            log.iter()
                .all(|l| l.contains(" rule del pref ") && l.ends_with("| 0")),
            "删规则时转发已经关了：{log:?}"
        );
        // 再停一次什么都不做
        f.log.lock().unwrap().clear();
        restore(&f.sys(), &backup).unwrap();
        assert!(f.log().is_empty());
    }

    /// 网卡名原样成为参数数组里的一项，不经过 shell。Windows 上这种名字建不出假网卡的目录
    #[cfg(unix)]
    #[test]
    fn dev_name_goes_in_as_one_argument() {
        let odd = "x;$(id)'`\"*";
        let (_d, root, f, backup) = fake(&[odd], true);
        forwarding(&root);
        set(&f.sys(), &backup, odd).unwrap();
        let cmds = f.cmds.lock().unwrap().clone();
        let adds: Vec<_> = cmds.iter().filter(|c| c[3] == "add").collect();
        assert_eq!(adds.len(), 4);
        for c in adds {
            assert_eq!(c[0], "ip");
            assert_eq!(c[c.iter().position(|a| a == "iif").unwrap() + 1], odd);
        }
        restore(&f.sys(), &backup).unwrap();
        assert_eq!(get(&root, "net/ipv4/ip_forward"), "1");
    }

    /// `ip_forward` 是全局的：本来没在转发，就挡下除了本机自己发的以外所有进来的（内核停了时别的网卡那边的设备
    /// 也出不去）；本来就在转发（Docker 主机），只挡选定的网卡，别的照旧。两族各看各的
    #[test]
    fn the_rules_follow_what_was_forwarding_before() {
        let all = "not iif lo";
        for (v4, v6, want4, want6) in [
            ("0", "0", all, all),
            ("1", "1", "iif eth0", "iif eth0"),
            ("1", "0", "iif eth0", all),
            ("0", "1", all, "iif eth0"),
        ] {
            let (_d, root, f, backup) = fake(&["eth0", "wlan0"], true);
            put(&root, "net/ipv4/ip_forward", v4);
            put(&root, "net/ipv6/conf/all/forwarding", v6);
            let before = tree(&root);
            set(&f.sys(), &backup, "eth0").unwrap();
            let want = |fam: &str, sel: &str| {
                [
                    (
                        fam.into(),
                        format!("{sel} lookup main suppress_prefixlength 0"),
                    ),
                    (fam.into(), format!("{sel} unreachable")),
                ]
            };
            let mut all_rules = [want("-4", want4), want("-6", want6)].concat();
            all_rules.sort();
            assert_eq!(specs(&f), all_rules, "{v4} {v6}");
            assert_eq!(get(&root, "net/ipv4/ip_forward"), "1");
            restore(&f.sys(), &backup).unwrap();
            assert!(f.rules().is_empty(), "{v4} {v6}");
            assert_eq!(tree(&root), before, "{v4} {v6}");
        }
    }

    /// 记录丢了、自己加的规则还在：现在的 `ip_forward` 多半是自己开的，不能当原值，按没在转发算
    #[test]
    fn lost_record_with_our_rules_counts_as_not_forwarding() {
        let (_d, root, f, backup) = fake(&["eth0", "wlan0"], true);
        set(&f.sys(), &backup, "eth0").unwrap();
        like_singbox(&root);
        std::fs::remove_file(&backup).unwrap();
        set(&f.sys(), &backup, "eth0").unwrap();
        restore(&f.sys(), &backup).unwrap();
        // `all`、`default`、每块网卡的也都得记成关着：还原时照原样写回任何一个开着的 `all/forwarding`，
        // 内核会连带把 `ip_forward` 重新打开，而这时记录和阻断规则都要删了
        assert_eq!(get(&root, "net/ipv4/ip_forward"), "0");
        let on: Vec<_> = tree(&root)
            .into_iter()
            .filter(|(k, v)| k.ends_with("/forwarding") && v.trim() != "0")
            .map(|(k, _)| k)
            .collect();
        assert_eq!(on, Vec::<String>::new());
        assert!(f.rules().is_empty());

        // 没有自己的规则：现在的值就是原值（Docker 主机本来就开着转发）
        let (_d, root, f, backup) = fake(&["eth0"], true);
        forwarding(&root);
        set(&f.sys(), &backup, "eth0").unwrap();
        restore(&f.sys(), &backup).unwrap();
        assert_eq!(get(&root, "net/ipv4/ip_forward"), "1");
    }

    /// 查不了现有的规则，就不知道开着的转发是不是自己开的：记录都不存就报错。当成“规则还在”继续的话，
    /// 原值记成没在转发，本来开着转发的机器（Docker 主机）会在还原时被关掉
    #[test]
    fn unreadable_rules_change_nothing() {
        for step in ["-4 rule show", "-6 rule show", "rule"] {
            let (_d, root, f, backup) = fake(&["eth0"], true);
            forwarding(&root);
            let before = tree(&root);
            *f.fail.lock().unwrap() = Some(step.into());
            assert!(set(&f.sys(), &backup, "eth0").is_err(), "{step}");
            assert!(!backup.exists(), "{step}");
            assert_eq!(tree(&root), before, "{step}");
            assert!(
                f.log().iter().all(|l| l.contains(" rule show ")),
                "{step}：只查过 {:?}",
                f.log()
            );
        }

        // 换网卡时查不了：旧网卡的记录和阻断规则原样留着，服务里的旧内核还在跑
        let (_d, root, f, backup) = fake(&["eth0", "wlan0"], true);
        set(&f.sys(), &backup, "eth0").unwrap();
        let (before, rules) = (tree(&root), f.rules());
        *f.fail.lock().unwrap() = Some("rule show".into());
        assert!(set(&f.sys(), &backup, "wlan0").is_err());
        assert_eq!(f.rules(), rules);
        assert_eq!(tree(&root), before);
        assert_eq!(load(&root, &backup).unwrap().unwrap().dev, "eth0");
    }

    /// 换网卡做到一半失败：旧网卡的开关已经还原、规则已经删了，而旧内核还按旧网卡在跑，要装回去
    #[test]
    fn a_failed_switch_puts_the_old_nic_back() {
        let (_d, root, f, backup) = fake(&["eth0", "wlan0"], true);
        // 本来就在转发的机器规则按网卡写，分得清是哪块的
        forwarding(&root);
        let before = tree(&root);
        set(&f.sys(), &backup, "eth0").unwrap();
        let rules = specs(&f);
        *f.fail.lock().unwrap() = Some("iif wlan0".into());
        assert!(set(&f.sys(), &backup, "wlan0").is_err());
        assert_eq!(specs(&f), rules);
        assert_eq!(load(&root, &backup).unwrap().unwrap().dev, "eth0");
        *f.fail.lock().unwrap() = None;
        restore(&f.sys(), &backup).unwrap();
        assert_eq!(tree(&root), before);
        assert!(f.rules().is_empty());
    }

    /// 别人删了阻断规则（systemd-networkd 重新配置网卡时删不是它加的）：有记录就补上；规则在就不动，
    /// 也不重复加（老内核不查重复，每次照加会越积越多）；没有记录什么都不做
    #[test]
    fn ensure_puts_back_rules_someone_removed() {
        let (_d, _root, f, backup) = fake(&["eth0"], true);
        ensure(&f.sys(), &backup).unwrap();
        assert!(f.log().is_empty(), "没有记录不跑命令");

        set(&f.sys(), &backup, "eth0").unwrap();
        let full = specs(&f);
        f.rules
            .lock()
            .unwrap()
            .retain(|r| r[0] == "-6" && r[1] == "9121");
        ensure(&f.sys(), &backup).unwrap();
        assert_eq!(specs(&f), full);

        f.log.lock().unwrap().clear();
        ensure(&f.sys(), &backup).unwrap();
        assert_eq!(specs(&f), full);
        assert!(
            f.log().iter().all(|l| l.contains(" rule show ")),
            "{:?}",
            f.log()
        );
    }

    /// 内核不接管的网卡：选定的、`lo`、内核自己的 TUN、容器网桥和 veth 以外的都排除
    #[test]
    fn others_are_every_nic_but_the_chosen_one() {
        let nics: Vec<String> = [
            "lo",
            "eth0",
            "eth1",
            "wlan0",
            "docker0",
            "br-3f2a9c1d8e7b",
            "veth12ab",
            "virbr0",
            "cni0",
            "podman0",
            "flannel.1",
            "cbxtun",
            "br-lan",
            "br-3f2a9c1d8e7g",
            "br-3f2a9c1d8e7b0",
            "Meta",
            "tun0",
            "tap0",
            "ztabcdefgh",
            "edge0",
            "ppp0",
            "wg0",
            "tailscale0",
        ]
        .map(String::from)
        .into();
        // 别的 VPN（OpenVPN、ZeroTier、n2n）建的 TUN/TAP 那边也是别的网络
        assert_eq!(
            exclude(&nics, "eth0"),
            [
                "Meta",
                "br-3f2a9c1d8e7b0",
                "br-3f2a9c1d8e7g",
                "br-lan",
                "edge0",
                "eth1",
                "ppp0",
                "tailscale0",
                "tap0",
                "tun0",
                "wg0",
                "wlan0",
                "ztabcdefgh"
            ]
        );
        // 选定的是哪块都不排除，哪怕名字像别的
        assert!(!exclude(&nics, "wg0").contains(&"wg0".to_string()));
        assert_eq!(exclude(&["eth0".into()], "eth0"), Vec::<String>::new());

        // 从 `/sys/class/net` 读：不是目录的（`bonding_masters`）不算
        let (_d, root, f, _) = fake(&["eth0", "wlan0", "cbxtun"], true);
        put(&nics_dir(&root), "bonding_masters", "");
        assert_eq!(others(&f.sys(), "eth0").unwrap(), ["wlan0"]);
        assert_eq!(others(&f.sys(), "wlan0").unwrap(), ["eth0"]);
    }

    /// 换内核时再打开一次：原值不能被内核改过的值盖掉，规则不重复；换了网卡先还原旧的
    #[test]
    fn turning_on_again_keeps_the_first_values() {
        let (_d, root, f, backup) = fake(&["eth0", "wlan0"], true);
        let before = tree(&root);
        set(&f.sys(), &backup, "eth0").unwrap();
        like_singbox(&root);
        set(&f.sys(), &backup, "eth0").unwrap();
        assert_eq!(f.rules().len(), 4, "{:?}", f.rules());
        restore(&f.sys(), &backup).unwrap();
        assert_eq!(tree(&root), before);

        set(&f.sys(), &backup, "eth0").unwrap();
        like_singbox(&root);
        f.log.lock().unwrap().clear();
        set(&f.sys(), &backup, "wlan0").unwrap();
        let log = f.log();
        let first_add = log.iter().position(|l| l.contains(" add ")).unwrap();
        assert!(first_add > 0, "{log:?}");
        assert!(
            log[..first_add]
                .iter()
                .all(|l| l.contains(" show ") || (l.contains(" del ") && l.ends_with("| 0"))),
            "先把旧的还原了，删规则时转发已经关了（查询不改东西，什么时候都行）：{log:?}"
        );
        assert!(
            log[first_add..].iter().all(|l| l.ends_with("| 0")),
            "新网卡也是先挡后开：{log:?}"
        );
        assert_eq!(f.rules().len(), 4);
        assert_eq!(load(&root, &backup).unwrap().unwrap().dev, "wlan0");
        assert_eq!(get(&root, "net/ipv4/ip_forward"), "1");
        restore(&f.sys(), &backup).unwrap();
        assert_eq!(tree(&root), before);
    }

    /// 上次开机留下的记录：那时的原值现在不算数，丢掉、什么都不写；同一次开机的留着
    #[test]
    fn records_from_another_boot_are_dropped() {
        let (_d, root, f, backup) = fake(&["eth0"], true);
        let stale = r#"{"boot":"another","dev":"eth0","saved":{"ipv4/ip_forward":"1","ipv4/conf/eth0/rp_filter":"0"}}"#;
        let before = tree(&root);
        for drop_it in [
            &(|f: &Arc<Fake>, b: &Path| restore(&f.sys(), b).unwrap())
                as &dyn Fn(&Arc<Fake>, &Path),
            &|f, b| forget_stale(&f.sys(), b),
        ] {
            std::fs::write(&backup, stale).unwrap();
            drop_it(&f, &backup);
            assert!(!backup.exists());
            assert_eq!(tree(&root), before);
            assert!(f.log().is_empty());
        }
        // 打开时也不用它：原值是现在的
        std::fs::write(&backup, stale).unwrap();
        set(&f.sys(), &backup, "eth0").unwrap();
        restore(&f.sys(), &backup).unwrap();
        assert_eq!(tree(&root), before);

        set(&f.sys(), &backup, "eth0").unwrap();
        forget_stale(&f.sys(), &backup);
        assert!(backup.exists(), "同一次开机的不丢");
        assert_eq!(get(&root, "net/ipv4/ip_forward"), "1", "也不还原");
    }

    /// 网卡名来自调用方：不合法的什么都不改
    #[test]
    fn bad_names_change_nothing() {
        let long = "abcdefghijklmnop";
        // 内核自己的 TUN 也不行：拿它当局域网网卡，真网卡全被排除、又不挡
        let (_d, root, f, backup) = fake(&["eth0", long, SIDE_TUN], true);
        let before = tree(&root);
        for bad in [
            "", ".", "..", "../eth0", "eth0/", "a/b", "eth0:1", "eth 0", "eth0\n", "eth0\0", long,
            "nope", "all", "default", "lo", SIDE_TUN,
        ] {
            assert!(set(&f.sys(), &backup, bad).is_err(), "{bad:?}");
            assert!(check_dev(&root, bad).is_err(), "{bad:?}");
            assert!(f.log().is_empty(), "{bad:?}");
            assert!(!backup.exists(), "{bad:?}");
            assert_eq!(tree(&root), before, "{bad:?}");
        }
        assert!(check_dev(&root, "eth0").is_ok());
        assert!(check_dev(&root, &long[..15]).is_err(), "系统里没有");
    }

    /// 网桥端口、bond 成员不列：流量从上层网卡进来，libvirt 的 `vnetN` 之类来来去去不该重起内核。只有 `master` 的
    /// （VRF 成员、OVS 的内部口）自己就收得到包，照样要排除。它们也不能选作旁路由网卡：规则里的 `iif` 匹配不到
    #[test]
    fn bridge_and_bond_ports_are_left_out() {
        let (_d, root, f, _) = fake(&["eth0", "eth1", "vnet0", "br-ex", "br0"], true);
        let mark = |n: &str, leaf: &str| {
            std::fs::create_dir(nics_dir(&root).join(n).join(leaf)).unwrap();
        };
        mark("eth1", "brport");
        mark("vnet0", "bonding_slave");
        mark("br-ex", "master");
        assert_eq!(others(&f.sys(), "eth0").unwrap(), ["br-ex", "br0"]);
        for port in ["eth1", "vnet0"] {
            assert!(others(&f.sys(), port).is_err(), "{port}");
        }
    }

    /// 有一步做不成：前面改过的还原，返回错误
    #[test]
    fn a_failed_step_undoes_the_rest() {
        for step in ["-4 rule add pref 9120", "-6 rule add pref 9121"] {
            let (_d, root, f, backup) = fake(&["eth0"], true);
            let before = tree(&root);
            *f.fail.lock().unwrap() = Some(step.into());
            assert!(set(&f.sys(), &backup, "eth0").is_err(), "{step}");
            assert!(f.rules().is_empty(), "{step}");
            assert!(!backup.exists(), "{step}");
            assert_eq!(tree(&root), before, "{step}");
        }
        // 记不下原值就什么都不动
        let (d, root, f, _) = fake(&["eth0"], true);
        let before = tree(&root);
        let nowhere = d.path().join("no/such/dir/gateway.json");
        assert!(set(&f.sys(), &nowhere, "eth0").is_err());
        assert!(f.rules().is_empty());
        assert!(
            f.log().iter().all(|l| l.contains(" rule show ")),
            "只查过：{:?}",
            f.log()
        );
        assert_eq!(tree(&root), before);
    }

    /// 写不回去的留着记录和规则，下次再试；`ip_forward` 照样最先写回
    #[test]
    fn a_failed_restore_is_retried() {
        let (_d, root, f, backup) = fake(&["eth0"], true);
        let before = tree(&root);
        set(&f.sys(), &backup, "eth0").unwrap();
        like_singbox(&root);
        // 文件换成目录：读写都失败，root 也一样
        let rp = root.join("net/ipv4/conf/eth0/rp_filter");
        std::fs::remove_file(&rp).unwrap();
        std::fs::create_dir(&rp).unwrap();
        assert!(restore(&f.sys(), &backup).is_err());
        assert_eq!(get(&root, "net/ipv4/ip_forward"), "0");
        assert!(backup.exists());
        assert_eq!(f.rules().len(), 4, "没还原完不删规则");

        std::fs::remove_dir(&rp).unwrap();
        put(&root, "net/ipv4/conf/eth0/rp_filter", "0");
        restore(&f.sys(), &backup).unwrap();
        assert_eq!(tree(&root), before);
        assert!(f.rules().is_empty());
    }

    /// 启动参数关了 IPv6（没有 `net/ipv6`）：只加、只删 IPv4 的
    #[test]
    fn no_ipv6_means_ipv4_rules_only() {
        let (_d, root, f, backup) = fake(&["eth0"], false);
        let before = tree(&root);
        set(&f.sys(), &backup, "eth0").unwrap();
        restore(&f.sys(), &backup).unwrap();
        assert!(
            f.log().iter().all(|l| l.starts_with("ip -4 ")),
            "{:?}",
            f.log()
        );
        assert_eq!(tree(&root), before);
    }

    // 下面的样本是照 Docker、ufw、firewalld 的实际格式手写的（没有真机输出），iptables-nft 后端
    const DOCKER_NFT: &str = "table ip nat {
\tchain DOCKER {
\t\tiifname \"docker0\" counter packets 0 bytes 0 return
\t}

\tchain POSTROUTING {
\t\ttype nat hook postrouting priority srcnat; policy accept;
\t\tip saddr 172.17.0.0/16 oifname != \"docker0\" counter packets 0 bytes 0 masquerade
\t}
}
table ip filter {
\tchain DOCKER {
\t}

\tchain DOCKER-ISOLATION-STAGE-1 {
\t\tiifname \"docker0\" oifname != \"docker0\" counter packets 0 bytes 0 jump DOCKER-ISOLATION-STAGE-2
\t\tcounter packets 0 bytes 0 return
\t}

\tchain DOCKER-ISOLATION-STAGE-2 {
\t\toifname \"docker0\" counter packets 0 bytes 0 drop
\t\tcounter packets 0 bytes 0 return
\t}

\tchain FORWARD {
\t\ttype filter hook forward priority filter; policy drop;
\t\tcounter packets 0 bytes 0 jump DOCKER-USER
\t\tcounter packets 0 bytes 0 jump DOCKER-ISOLATION-STAGE-1
\t\toifname \"docker0\" ct state related,established counter packets 0 bytes 0 accept
\t\toifname \"docker0\" counter packets 0 bytes 0 jump DOCKER
\t\tiifname \"docker0\" oifname != \"docker0\" counter packets 0 bytes 0 accept
\t\tiifname \"docker0\" oifname \"docker0\" counter packets 0 bytes 0 accept
\t}

\tchain DOCKER-USER {
\t\tcounter packets 0 bytes 0 return
\t}
}
table ip6 filter {
\tchain FORWARD {
\t\ttype filter hook forward priority filter; policy drop;
\t\tcounter packets 0 bytes 0 jump DOCKER-USER
\t}

\tchain DOCKER-USER {
\t\tcounter packets 0 bytes 0 return
\t}
}
";

    const UFW_NFT: &str = "table ip filter {
\tchain ufw-before-logging-input {
\t}

\tchain INPUT {
\t\ttype filter hook input priority filter; policy drop;
\t\tcounter packets 812 bytes 61203 jump ufw-before-logging-input
\t\tcounter packets 812 bytes 61203 jump ufw-before-input
\t}

\tchain FORWARD {
\t\ttype filter hook forward priority filter; policy drop;
\t\tcounter packets 0 bytes 0 jump ufw-before-logging-forward
\t\tcounter packets 0 bytes 0 jump ufw-before-forward
\t\tcounter packets 0 bytes 0 jump ufw-after-forward
\t\tcounter packets 0 bytes 0 jump ufw-after-logging-forward
\t\tcounter packets 0 bytes 0 jump ufw-reject-forward
\t\tcounter packets 0 bytes 0 jump ufw-track-forward
\t}

\tchain OUTPUT {
\t\ttype filter hook output priority filter; policy accept;
\t\tcounter packets 640 bytes 70113 jump ufw-before-logging-output
\t}

\tchain ufw-before-forward {
\t\tct state related,established counter packets 0 bytes 0 accept
\t\tmeta l4proto icmp icmp type { destination-unreachable, time-exceeded, parameter-problem, echo-request } counter packets 0 bytes 0 accept
\t}
}
";

    /// firewalld 的转发链缺省放行，最后一条拒绝
    const FIREWALLD_NFT: &str = "table inet firewalld { # progname firewalld
\tflags owner,persist

\tchain filter_FORWARD {
\t\ttype filter hook forward priority filter + 10; policy accept;
\t\tct state { established, related } accept
\t\tct status dnat accept
\t\tiifname \"lo\" accept
\t\tct state invalid drop
\t\tjump filter_FORWARD_POLICIES
\t\treject with icmpx admin-prohibited
\t}

\tchain filter_FORWARD_POLICIES {
\t\tiifname \"eth0\" oifname \"eth0\" jump filter_FWD_public
\t}
}
";

    const ACCEPT_NFT: &str = "table inet filter {
\tchain forward {
\t\ttype filter hook forward priority filter; policy accept;
\t\tcomment \"{ not a block }\"
\t}
}
";

    const DOCKER_IPT: &str = "-P FORWARD DROP
-A FORWARD -j DOCKER-USER
-A FORWARD -j DOCKER-ISOLATION-STAGE-1
-A FORWARD -o docker0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
-A FORWARD -o docker0 -j DOCKER
-A FORWARD -i docker0 ! -o docker0 -j ACCEPT
-A FORWARD -i docker0 -o docker0 -j ACCEPT
";

    const UFW_IPT: &str = "-P FORWARD DROP
-A FORWARD -j ufw-before-logging-forward
-A FORWARD -j ufw-before-forward
-A FORWARD -j ufw-after-forward
-A FORWARD -j ufw-after-logging-forward
-A FORWARD -j ufw-reject-forward
-A FORWARD -j ufw-track-forward
";

    const FIREWALLD_IPT: &str = "-P FORWARD ACCEPT
-A FORWARD -m conntrack --ctstate RELATED,ESTABLISHED,DNAT -j ACCEPT
-A FORWARD -i lo -j ACCEPT
-A FORWARD -j FORWARD_direct
-A FORWARD -j FORWARD_IN_ZONES
-A FORWARD -j FORWARD_OUT_ZONES
-A FORWARD -m conntrack --ctstate INVALID -j DROP
-A FORWARD -j REJECT --reject-with icmp-host-prohibited
";

    fn place(fam: &str, table: &str, chain: &str) -> Option<(String, String, String)> {
        Some((fam.into(), table.into(), chain.into()))
    }

    #[test]
    fn finds_who_drops_forwarding() {
        assert_eq!(
            nft_drops(DOCKER_NFT),
            [Blocker {
                place: place("ip", "filter", "FORWARD"),
                who: vec!["Docker"],
            }],
            "IPv6 的不管：设备的 IPv6 本来就不经过这里"
        );
        assert_eq!(
            nft_drops(UFW_NFT),
            [Blocker {
                place: place("ip", "filter", "FORWARD"),
                who: vec!["ufw"],
            }],
            "INPUT 缺省丢弃不算"
        );
        assert_eq!(
            nft_drops(FIREWALLD_NFT),
            [Blocker {
                place: place("inet", "firewalld", "filter_FORWARD"),
                who: vec!["firewalld"],
            }]
        );
        assert_eq!(nft_drops(ACCEPT_NFT), []);
        assert_eq!(nft_drops(""), []);
        assert_eq!(nft_drops(&format!("{DOCKER_NFT}{UFW_NFT}")).len(), 2);

        for (text, who) in [
            (DOCKER_IPT, Some(vec!["Docker"])),
            (UFW_IPT, Some(vec!["ufw"])),
            (FIREWALLD_IPT, Some(vec!["firewalld"])),
            ("-P FORWARD DROP\n", Some(vec![])),
            ("-P FORWARD ACCEPT\n-A FORWARD -i docker0 -j DROP\n", None),
            ("-P FORWARD ACCEPT\n-A FORWARD -j DROP\n", Some(vec![])),
            // 跳到名字以 DROP、REJECT 开头的自定义链不算
            ("-P FORWARD ACCEPT\n-A FORWARD -j DROPPED_LOG\n", None),
            ("-P FORWARD ACCEPT\n-A FORWARD -j REJECT_IF_BAD\n", None),
            ("-P FORWARD DROPPY\n", None),
            ("", None),
        ] {
            assert_eq!(iptables_drop(text).map(|b| b.who), who, "{text}");
        }
    }

    /// 先看 nftables（iptables-nft、Docker、ufw、firewalld 都在这里），没找到再看旧的 iptables；都没装就不提示
    #[test]
    fn problem_reads_nft_then_iptables() {
        let (_d, _root, f, _) = fake(&[], true);
        let run = f.run();
        assert_eq!(problem(&run), None, "都没装");
        *f.iptables.lock().unwrap() = Some(UFW_IPT.into());
        let p = problem(&run).unwrap();
        assert!(p.contains("iptables") && p.contains("ufw"), "{p}");
        *f.nft.lock().unwrap() = Some(ACCEPT_NFT.into());
        assert!(
            problem(&run).unwrap().contains("ufw"),
            "nftables 没挡，旧的 iptables 挡了"
        );
        *f.nft.lock().unwrap() = Some(DOCKER_NFT.into());
        f.log.lock().unwrap().clear();
        let p = problem(&run).unwrap();
        assert!(p.contains("ip filter") && p.contains("Docker"), "{p}");
        assert!(!p.contains("ufw"), "{p}");
        assert_eq!(f.log().len(), 1, "nftables 里找到了就不再问 iptables");
        *f.iptables.lock().unwrap() = Some("-P FORWARD ACCEPT\n".into());
        *f.nft.lock().unwrap() = Some(ACCEPT_NFT.into());
        assert_eq!(problem(&run), None);
    }
}
