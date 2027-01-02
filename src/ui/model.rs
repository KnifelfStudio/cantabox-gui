//! 界面要用的判断，全是纯函数：`.slint` 只管画，结论在这里得出。
use crate::TrayState;
use crate::backup::{File, ymd};
use crate::engine::{KernelInfo, Status, UpdateCheck};
use crate::kernel::groups::{Group, current_node, proxy_groups};
use crate::service::ServiceState;
use crate::update::AppCheck;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

fn gb(n: u64) -> String {
    format!("{:.1} GB", n as f64 / (1u64 << 30) as f64)
}

/// 订阅的用量和到期。`level` 是文字的颜色等级（`Theme.level`），`bar` 是流量条的：条只说流量，过期了不变红
#[derive(Debug, Default, PartialEq)]
pub struct Usage {
    pub text: String,
    pub level: i32,
    pub bar: i32,
}

/// 剩一成、剩七天起算“快了”
pub fn usage(used: Option<u64>, total: Option<u64>, expire: Option<u64>, now: u64) -> Usage {
    const DAY: u64 = 86400;
    let mut parts = Vec::new();
    let mut bar = 0;
    match (used, total) {
        (Some(u), Some(t)) if t > 0 && u >= t => {
            bar = 3;
            parts.push(trf!("{} 已用完", "All {} used", gb(t)));
        }
        (Some(u), Some(t)) if t > 0 && t - u <= t / 10 => {
            bar = 2;
            parts.push(trf!("只剩 {}，共 {}", "{} left of {}", gb(t - u), gb(t)));
        }
        (Some(u), Some(t)) => parts.push(format!("{} / {}", gb(u), gb(t))),
        (None, Some(t)) => parts.push(trf!("总量 {}", "Total {}", gb(t))),
        (Some(u), None) => parts.push(trf!("已用 {}", "Used {}", gb(u))),
        _ => {}
    }
    let mut level = bar;
    if let Some(e) = expire.filter(|e| *e > 0) {
        let days = e.checked_sub(now).filter(|left| *left > 0).map(|s| s / DAY);
        let (text, soon) = match days {
            None => (trf!("已过期 {}", "Expired {}", ymd(e)), 3),
            Some(0) => (tr!("不到 1 天就到期", "Expires in under a day").into(), 2),
            Some(days @ 1..=7) => (trf!("{days} 天后到期", "Expires in {days} d"), 2),
            Some(_) => (trf!("到期 {}", "Expires {}", ymd(e)), 0),
        };
        parts.push(text);
        level = level.max(soon);
    }
    Usage {
        text: parts.join(" · "),
        level,
        bar,
    }
}

/// 在自动组里点了节点：为什么没反应，要自己选去哪
pub fn auto_note(group: &str, groups: &[Group], mode: &str) -> String {
    // GLOBAL 只管全局模式，别的模式里选它没有用
    let helps = |g: &Group| g.manual && (g.name != "GLOBAL" || mode == "global");
    if groups.iter().any(helps) {
        trf!(
            "“{group}”是自动组，由内核挑节点；要自己选，点左边标着“手动”的组",
            "“{group}” is an automatic group, so the core picks the node. To choose one yourself, click a group marked “Manual” on the left"
        )
    } else {
        trf!(
            "“{group}”是自动组，由内核挑节点",
            "“{group}” is an automatic group, so the core picks the node"
        )
    }
}

/// 加规则时能选的去向：各策略组，再加直连和拒绝
pub fn rule_targets(v: &Value) -> Vec<String> {
    proxy_groups(v)
        .into_iter()
        .map(|g| g.name)
        // GLOBAL 是全局模式用的
        .filter(|n| n != "GLOBAL" && crate::config::overlay::usable_target(n))
        .chain(["DIRECT", "REJECT"].map(String::from))
        .collect()
}

/// 连接页能按哪些出口筛。前一个是当前订阅的全部节点：先按 `GLOBAL` 里的（配置里的）先后，再补上节点集里的；
/// 后一个是算直连的出站。`v` 是 `Api::nodes` 的 `proxies`
pub fn exits(v: &Value) -> (Vec<String>, HashSet<String>) {
    let mut direct = HashSet::from(["DIRECT".to_string()]);
    let Some(all) = v["proxies"].as_object() else {
        return (Vec::new(), direct);
    };
    // 组里一个节点都没有时，mihomo 用 `COMPATIBLE` 顶上，也是直连
    let is_direct = |p: &Value| matches!(p["type"].as_str(), Some("Direct" | "Compatible"));
    direct.extend(
        all.iter()
            .filter(|(_, p)| is_direct(p))
            .map(|(n, _)| n.clone()),
    );
    let node = |p: &Value| {
        !p["all"].is_array()
            && !is_direct(p)
            && !matches!(p["type"].as_str(), Some("Reject" | "RejectDrop" | "Pass"))
    };
    let mut seen = HashSet::new();
    let nodes = v["proxies"]["GLOBAL"]["all"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(all.keys().map(String::as_str))
        .filter(|name| all.get(*name).is_some_and(node) && seen.insert(*name))
        .map(String::from)
        .collect();
    (nodes, direct)
}

/// 设置页的热键行：每个动作一行
pub fn hotkey_rows(
    keys: &BTreeMap<String, String>,
    errors: &BTreeMap<String, String>,
    os: &str,
) -> Vec<crate::HotkeyRow> {
    crate::hotkey::ACTIONS
        .iter()
        .map(|action| {
            let title = match *action {
                "window" => tr!("打开窗口", "Open window"),
                "sysproxy" => tr!("开关系统代理", "Toggle system proxy"),
                "tun" => tr!("开关 TUN", "Toggle TUN"),
                "rule" => tr!("规则模式", "Rule mode"),
                "global" => tr!("全局模式", "Global mode"),
                _ => tr!("直连模式", "Direct mode"),
            };
            crate::HotkeyRow {
                action: (*action).into(),
                title: title.into(),
                keys: keys
                    .get(*action)
                    .map(|k| crate::hotkey::label(k, os))
                    .unwrap_or_default()
                    .into(),
                error: errors
                    .get(*action)
                    .map(|e| headline(e))
                    .unwrap_or_default()
                    .into(),
            }
        })
        .collect()
}

/// 图标说的是流量现在怎么走，不是开关拨到哪：内核没跑、系统代理被改走时不能显示成开着
pub fn icon_state(s: &Status) -> TrayState {
    match (s.running && s.tun, proxy_works(s)) {
        (true, _) => TrayState::Tun,
        (_, true) => TrayState::Proxy,
        _ => TrayState::Off,
    }
}

pub fn proxy_works(s: &Status) -> bool {
    s.running && s.system_proxy && s.proxy_error.is_none()
}

/// 内核不支持切模式（sing-box 订阅没有 clash_mode 规则）时，设置里残留的模式不作数
pub fn effective_mode(st: &Status) -> &str {
    if st.mode_switch { &st.mode } else { "rule" }
}

/// 选的是全局模式，实际却走直连：首页要说出来
pub fn global_direct(v: &Value, mode: &str) -> bool {
    let Some((group, node)) = current_node(v, mode) else {
        return false;
    };
    // 别的组名：直连模式，或 sing-box 合成的 GLOBAL，走哪不由它定
    mode == "global"
        && group == "GLOBAL"
        && matches!(
            v["proxies"][node.as_str()]["type"].as_str(),
            // 组里一个节点都没有时，mihomo 用 COMPATIBLE 顶上，也是直连
            Some("Direct" | "Compatible")
        )
}

/// 错误压成一行。内核自检失败给的是末尾几行日志，原因在 error/fatal 那行，第一行常是启动提示
pub fn headline(error: &str) -> String {
    let first = error.lines().next().unwrap_or("");
    let Some(cause) = error
        .lines()
        .find(|l| l.contains("level=error") || l.contains("level=fatal") || l.contains("FATAL["))
    else {
        return first.into();
    };
    // mihomo: msg="…"；sing-box: FATAL[0000] …
    let msg = cause
        .split_once("msg=\"")
        .map(|(_, m)| m.trim_end_matches('"'))
        .or_else(|| cause.split_once("] ").map(|(_, m)| m))
        .unwrap_or(cause);
    // 上下文和原因之间：中文报错用全角冒号，英文用 ": "。取靠前的那个，后面的可能是日志里的（节点名常带全角冒号）
    let before = |colon| first.split_once(colon).map(|(what, _)| what);
    let what = [before("："), before(": ")].into_iter().flatten();
    match what.min_by_key(|what| what.len()) {
        Some(what) => trf!("{what}：{msg}", "{what}: {msg}"),
        None => msg.into(),
    }
}

/// 去掉引擎加在前面的“……仍在用原来的。原因：”，只剩原因
pub fn cause(error: &str) -> &str {
    let after = |mark| error.split_once(mark).map(|(_, why)| why);
    after("。原因：")
        .or_else(|| after(". Reason: "))
        .unwrap_or(error)
}

/// 等宽字体里占几列。
/// ponytail: 中日韩字与 emoji 按两列估，和实际宽度有出入，只影响能横向滚多远、菜单上截在哪
pub fn columns(c: char) -> usize {
    if c >= '\u{2e80}' { 2 } else { 1 }
}

/// 横幅：(标题, 详情, 能否重试)
pub fn banner(st: Result<&Status, &str>) -> Option<(&'static str, String, bool)> {
    let st = match st {
        Err(e) => {
            return Some((
                tr!("连不上托盘", "Cannot reach the tray app"),
                e.into(),
                false,
            ));
        }
        Ok(st) => st,
    };
    let Some(e) = &st.error else {
        // 开关看着是开的，其实已经被别的程序改掉
        let e = st.proxy_error.as_ref()?;
        let title = if st.system_proxy {
            tr!("系统代理没有生效", "The system proxy is not in effect")
        } else {
            tr!(
                "系统代理没有关掉",
                "The system proxy could not be turned off"
            )
        };
        return Some((title, headline(e), false));
    };
    let title = match (st.running, st.bad_config) {
        (false, _) => tr!("内核未运行", "Core is not running"),
        (_, true) => tr!(
            "新的配置有错，仍在用原来的",
            "The new config has an error; still using the old one"
        ),
        (_, false) => tr!(
            "上次操作没有成功，内核照常在跑",
            "The last action did not succeed; the core is still running"
        ),
    };
    Some((title, headline(e), st.active.is_some()))
}

/// 内核没跑时，代理、连接、规则、日志四页说什么：(出了什么事, 原因或怎么办, 哪个按钮)，
/// 按钮的编号见 `Bridge.down-action`。`st` 是 None = 连不上托盘
pub fn core_down(st: Option<&Status>, subs: &[crate::SubRow]) -> (&'static str, String, i32) {
    let Some(st) = st else {
        return (
            tr!("连不上托盘", "Cannot reach the tray app"),
            // 先关窗口：macOS 上窗口还开着时再点图标，只会把它叫到前面
            tr!(
                "托盘程序没在运行。关掉这个窗口，再重新打开 CantaBox",
                "The tray app is not running. Close this window, then open CantaBox again"
            )
            .into(),
            0,
        );
    };
    if subs.is_empty() {
        let what = tr!(
            "还没有订阅，加一份就能用",
            "No subscriptions yet; add one to get started"
        );
        return (what, String::new(), 1);
    }
    let reason = st.error.as_deref().map(headline).unwrap_or_default();
    if subs.iter().any(|r| r.active) {
        (tr!("内核未运行", "Core is not running"), reason, 3)
    } else {
        let what = tr!("还没有选用哪份订阅", "No subscription is in use yet");
        (what, reason, 2)
    }
}

/// 加成一份订阅之后说什么，以及要不要给“设为当前”。`subs` 是刷新过的列表
pub fn added(id: &str, subs: &[crate::SubRow]) -> (String, bool) {
    let Some(new) = subs.iter().find(|r| r.id == id) else {
        return (tr!("已添加订阅", "Subscription added").into(), false);
    };
    let name = &new.name;
    let text = match subs.iter().find(|r| r.active) {
        Some(now) if now.id == id => {
            trf!("已添加并启用 {name}", "Added {name}, now in use")
        }
        Some(now) => trf!(
            "已添加 {name}；现在用的还是 {}",
            "Added {name}. Still using {}",
            now.name
        ),
        None => trf!("已添加 {name}", "Added {name}"),
    };
    (text, !new.active)
}

/// 代理页该选中哪个组。一时取不到节点列表时保持原样
pub fn keep_group(selected: &str, groups: &[Group]) -> String {
    if groups.is_empty() || groups.iter().any(|g| g.name == selected) {
        selected.into()
    } else {
        groups[0].name.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Delay {
    Unknown,
    Timeout,
    Ms(u32),
}

/// 这次打开窗口后测过的结果和测完的时刻，按节点名记
pub type Tested = HashMap<String, (Delay, Instant)>;

/// 页面初次加载时看内核历史：mihomo 失败记 0；sing-box 失败清空，只能显示“未测”
pub fn delay_from_history(proxy: &Value) -> Delay {
    match proxy["history"]
        .as_array()
        .and_then(|h| h.last())
        .and_then(|e| e["delay"].as_u64())
    {
        None => Delay::Unknown,
        Some(0) => Delay::Timeout,
        Some(ms) => Delay::Ms(ms as u32),
    }
}

/// (文字, 颜色等级)，等级含义见 `Theme.level`
pub fn delay_label(d: Delay) -> (String, i32) {
    match d {
        Delay::Unknown => (tr!("未测", "Not tested").into(), 0),
        Delay::Timeout => (tr!("超时", "Timeout").into(), 3),
        Delay::Ms(ms) => (format!("{ms} ms"), if ms <= 200 { 1 } else { 2 }),
    }
}

/// 节点卡片右侧的文字：组显示它当前选的，直连和拒绝不测速，其余显示延迟
pub fn node_detail(proxy: &Value, delay: Delay) -> (String, i32) {
    if let Some(now) = proxy["now"].as_str().filter(|n| !n.is_empty()) {
        return (now.into(), 0);
    }
    match proxy["type"].as_str() {
        Some("Direct") => (tr!("直连", "Direct").into(), 0),
        Some("Reject" | "RejectDrop") => (tr!("拒绝", "Reject").into(), 0),
        _ => delay_label(delay),
    }
}

/// 代理页的搜索与排序（取值见 `store::NODE_SORTS`）。没有延迟、网速可比的排最后，其余一样的保持配置里的先后
/// ponytail: 名称按字符编码比，中文不是拼音顺序、“2”排在“10”后面；要讲究就得引排序库
pub fn arrange_nodes(nodes: &mut Vec<(String, Delay, Option<u64>)>, filter: &str, sort: &str) {
    let needle = filter.trim().to_lowercase();
    nodes.retain(|(name, ..)| name.to_lowercase().contains(&needle));
    match sort {
        "delay" => nodes.sort_by_key(|(_, d, _)| match d {
            Delay::Ms(ms) => *ms,
            Delay::Timeout | Delay::Unknown => u32::MAX,
        }),
        "name" => nodes.sort_by_cached_key(|(name, ..)| name.to_lowercase()),
        "speed" => nodes.sort_by_key(|(.., speed)| std::cmp::Reverse(*speed)),
        _ => {}
    }
}

/// 内核历史里已经有的结果不用再记：之后以历史为准，托盘定时测出来的才显示得出来。
/// 读历史（`read_at`）之后才测完的留到下次；sing-box 失败时清空历史，“超时”只有这里记着，也留着
pub fn settle(tested: &mut Tested, proxies: &Value, read_at: Instant) {
    tested.retain(|name, (_, at)| {
        *at > read_at || delay_from_history(&proxies["proxies"][name.as_str()]) == Delay::Unknown
    });
}

/// 订阅类型：（存盘用的名字, 界面上的名字）；下拉框的选项在 .slint 里
pub const KINDS: [(&str, &str); 3] = [
    ("mihomo", "mihomo"),
    ("singbox", "sing-box"),
    ("cantabox", "CantaBox"),
];

pub fn kind_label(kind: &str) -> &'static str {
    KINDS.iter().find(|k| k.0 == kind).map_or("mihomo", |k| k.1)
}

/// 下拉框里的名字换回订阅类型
pub fn kind_id(label: &str) -> &'static str {
    KINDS
        .iter()
        .find(|x| x.1 == label)
        .map_or("mihomo", |x| x.0)
}

pub fn backup_row(f: &File, now: u64) -> crate::BackupRow {
    let detail = match f.size {
        Some(size) => format!("{} · {}", f.name, super::conns::size(size)),
        None => f.name.clone(),
    };
    crate::BackupRow {
        name: f.name.as_str().into(),
        when: ago(f.at, now).into(),
        detail: detail.into(),
    }
}

/// 别的机器写的时间可能比本机的钟快一点，也算刚刚
fn ago(then: u64, now: u64) -> String {
    match now.saturating_sub(then) {
        0..60 => tr!("刚刚", "just now").into(),
        d @ 60..3600 => trf!("{} 分钟前", "{} min ago", d / 60),
        d @ 3600..86400 => trf!("{} 小时前", "{} h ago", d / 3600),
        d => trf!("{} 天前", "{} d ago", d / 86400),
    }
}

/// 订阅上次更新时间的说法；0 = 没更新过
pub fn relative_time(updated_at: u64, now: u64) -> String {
    if updated_at == 0 {
        return String::new();
    }
    let ago = ago(updated_at, now);
    trf!("{ago}更新", "Updated {ago}")
}

/// 用量条长度（0–1）；没有总量时 -1，界面不画条
pub fn used_ratio(used: Option<u64>, total: Option<u64>) -> f32 {
    match total {
        Some(t) if t > 0 => (used.unwrap_or(0) as f64 / t as f64).min(1.0) as f32,
        _ => -1.0,
    }
}

/// 设置页 TUN 服务一栏：（标题, 说明, 颜色等级, 能否卸载）。坏的、旧的服务也要能卸；
/// 别的用户装的不给卸
pub fn service_text(s: ServiceState) -> (&'static str, &'static str, i32, bool) {
    match s {
        ServiceState::NotInstalled => (
            tr!("未安装", "Not installed"),
            tr!(
                "在首页打开 TUN 开关时安装",
                "Installed when you turn on TUN on the home page"
            ),
            0,
            false,
        ),
        ServiceState::Ready => (
            tr!("已安装，可用", "Installed and ready"),
            tr!(
                "开关在首页；卸载会先关掉 TUN，并请求管理员授权",
                "Toggle it on the home page. Uninstalling turns TUN off first and asks for administrator approval"
            ),
            1,
            true,
        ),
        ServiceState::Outdated => (
            tr!("需要更新", "Needs an update"),
            tr!(
                "服务里的程序和内核是别的版本装的；更新要管理员授权",
                "The service still runs another version of the app and cores. Updating needs administrator approval"
            ),
            2,
            true,
        ),
        ServiceState::OtherUser => (
            tr!("属于其他用户", "Owned by another user"),
            tr!(
                "不能使用，也不能在这里卸载",
                "It cannot be used or uninstalled here"
            ),
            2,
            false,
        ),
        ServiceState::Unavailable => (
            tr!("没有应答", "Not responding"),
            tr!("重开 TUN 开关会重装", "Turning TUN on again reinstalls it"),
            3,
            true,
        ),
    }
}

/// 设置页内核那一行的标题
pub fn kernel_title(name: &str, version: &str) -> String {
    if version.is_empty() {
        trf!("{name} · 未找到", "{name} · not found")
    } else {
        format!("{name} {version}")
    }
}

/// 设置页的内核行：`check` 是这个内核上次查更新的结果
pub fn kernel_row(k: &KernelInfo, check: Option<&UpdateCheck>, busy: bool) -> crate::KernelRow {
    let newer = check.and_then(|c| c.newer.as_deref());
    let error = check.and_then(|c| c.error.as_deref());
    let action = match newer {
        _ if busy => tr!("更新中…", "Updating…").into(),
        Some(v) if k.version.is_empty() => trf!("下载 {v}", "Download {v}"),
        Some(v) => trf!("更新到 {v}", "Update to {v}"),
        None => String::new(),
    };
    let current = check.is_some() && newer.is_none() && error.is_none() && !busy;
    crate::KernelRow {
        id: k.name.as_str().into(),
        title: kernel_title(&k.name, &k.version).into(),
        path: k.path.as_str().into(),
        action: action.into(),
        status: if current {
            tr!("已是最新", "Up to date").into()
        } else {
            Default::default()
        },
        error: error.map(headline).unwrap_or_default().into(),
    }
}

/// 正在下载的那一行说什么。`total` = 0 是还不知道有多大
pub fn download_text(done: u64, total: u64) -> String {
    let (unit, size) = match done.max(total) >> 30 {
        0 => ("MB", 1u64 << 20),
        _ => ("GB", 1 << 30),
    };
    let n = |bytes: u64| format!("{:.1}", bytes as f64 / size as f64);
    let done_text = n(done);
    if let Some(percent) = (done * 100).checked_div(total) {
        let (percent, total) = (percent.min(100), n(total));
        trf!(
            "下载中 {percent}%（{done_text} / {total} {unit}）",
            "Downloading {percent}% ({done_text} / {total} {unit})"
        )
    } else if done > 0 {
        trf!(
            "下载中（已下载 {done_text} {unit}）",
            "Downloading ({done_text} {unit} so far)"
        )
    } else {
        tr!("正在连接…", "Connecting…").into()
    }
}

/// 设置页 CantaBox 那一行。空串 = 不显示
#[derive(Debug, PartialEq, Default)]
pub struct AppRow {
    pub status: String,
    /// 可以下载的版本
    pub newer: String,
    pub error: String,
}

/// `failed`：上次升级没成的原因
pub fn app_row(
    check: Option<&Result<AppCheck, String>>,
    upgrading: bool,
    failed: Option<&str>,
) -> AppRow {
    let status = |s: &str| AppRow {
        status: s.into(),
        ..Default::default()
    };
    // 在装的时候版本号还在：弹窗要用它当标题
    if upgrading {
        let newer = match check {
            Some(Ok(AppCheck::Newer { version, .. })) => version.clone(),
            _ => String::new(),
        };
        // 下载的时候那一行显示的是进度，看不到这句
        return AppRow {
            newer,
            ..status(tr!("正在安装…", "Installing…"))
        };
    }
    let row = match check {
        None => AppRow::default(),
        Some(Ok(AppCheck::Newer { version: v, .. })) => AppRow {
            newer: v.clone(),
            ..status(&trf!("有新版本 {v}", "Version {v} is available"))
        },
        Some(Ok(AppCheck::Latest)) => status(tr!("已是最新", "Up to date")),
        Some(Ok(AppCheck::NoRelease)) => status(tr!("还没有发布版本", "No release published yet")),
        Some(Err(e)) => AppRow {
            error: headline(e),
            ..Default::default()
        },
    };
    match failed {
        Some(e) if row.error.is_empty() => AppRow {
            error: headline(e),
            ..row
        },
        _ => row,
    }
}

/// 发布说明最多显示这么多行
const NOTE_LINES: usize = 300;

/// `[字](地址)` 只留字
fn unlink(line: &str) -> String {
    let (mut out, mut rest) = (String::new(), line);
    while let Some((before, after)) = rest.split_once('[') {
        out += before;
        let link = after.split_once("](").and_then(|(text, tail)| {
            let (_, tail) = tail.split_once(')')?;
            (!text.contains('[')).then_some((text, tail))
        });
        match link {
            Some((text, tail)) => {
                out += text;
                rest = tail;
            }
            None => {
                out.push('[');
                rest = after;
            }
        }
    }
    out + rest
}

/// 发布说明（GitHub 上的 Markdown）→ 弹窗里的行。只认标题和列表，其余记号去掉；
/// 到“## 下载”为止：发布说明的惯例是把挑哪个文件写在最后，应用里自己挑
pub fn note_lines(md: &str) -> Vec<crate::NoteLine> {
    let line = |raw: &str| {
        let indent = &raw[..raw.len() - raw.trim_start().len()];
        let t = raw.trim();
        let title = t.trim_start_matches('#');
        let bold = |t: &str| {
            let inner = t.strip_prefix("**")?.strip_suffix("**")?;
            (!inner.contains("**")).then_some(())
        };
        let heading = (title.len() < t.len() && title.starts_with(' ')) || bold(t).is_some();
        let text = if heading { title.trim_start() } else { t };
        let text = match text.strip_prefix("- ").or_else(|| text.strip_prefix("* ")) {
            Some(item) => format!("{indent}• {item}"),
            None => text.into(),
        };
        let text = unlink(&text).replace("**", "").replace('`', "");
        (!text.is_empty()).then(|| crate::NoteLine {
            text: text.into(),
            heading,
        })
    };
    let shown = md.lines().take_while(|l| l.trim() != "## 下载");
    shown.filter_map(line).take(NOTE_LINES).collect()
}

/// 点“下载并安装”之后的说明。说的要和实际一样：托盘退出、内核停掉的几秒里流量不走代理
pub fn upgrade_note(os: &str, version: &str) -> String {
    let what = trf!(
        "下载 {version} 后 CantaBox 会退出再自动打开，中间几秒流量不走代理",
        "After downloading {version}, CantaBox quits and reopens by itself; traffic bypasses the proxy for a few seconds"
    );
    let ask = match os {
        "macos" => "",
        "windows" => tr!("；系统会弹出授权框", "; Windows asks for permission"),
        _ => tr!(
            "；用 deb 安装的会弹出授权框",
            "; a deb installation asks for authorization"
        ),
    };
    format!("{what}{ask}")
}

/// 地理数据那一行的说明。`service`：装着 TUN 服务，那边的一份也要换
pub fn geo_note(at: Option<u64>, now: u64, service: ServiceState) -> String {
    let have = match at {
        Some(at) => {
            let ago = ago(at, now);
            trf!("本机这份是{ago}更新的", "local copy updated {ago}")
        }
        None => tr!("本机还没有", "no local copy yet").into(),
    };
    // 和引擎重装服务的条件一样
    let ask = match service {
        ServiceState::NotInstalled | ServiceState::OtherUser => "",
        _ => tr!(
            "；TUN 服务里的也要换，会弹出授权框",
            "; the TUN service's copy is replaced too, which asks for authorization"
        ),
    };
    trf!(
        "按国家、网站分类的规则用它；{have}{ask}",
        "Used by rules that match countries and site categories; {have}{ask}"
    )
}

/// 绕过名单输入框：逗号、分号（含中文的）、空白都算分隔，从别的程序复制来的能直接用
pub fn split_bypass(s: &str) -> Vec<String> {
    s.split(|c: char| c.is_whitespace() || ",;，；、".contains(c))
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect()
}

/// 局域网里的设备该填的地址：(说明, 点“复制”拿到的)。有线、无线都连着时哪个都行，复制头一个
pub fn lan_text(addrs: &[std::net::Ipv4Addr], port: u16) -> (String, String) {
    let all: Vec<String> = addrs.iter().map(|ip| format!("{ip}:{port}")).collect();
    let Some(first) = all.first() else {
        let none = tr!("没有连上局域网", "Not connected to a local network");
        return (none.into(), String::new());
    };
    let text = trf!(
        "其他设备填 {}",
        "On other devices use {}",
        all.join(tr!(" 或 ", " or "))
    );
    (text, first.clone())
}

/// “允许局域网连接”下面那一行，同 `lan_text`。旁路由在用时（`side` 是选定的网卡）入口跟着变：mihomo 只开在
/// 那块网卡上，sing-box 订阅只听本机，再给地址就是让人填一个连不上的
pub fn lan_hint(
    devs: &[(String, std::net::Ipv4Addr)],
    port: u16,
    side: Option<&str>,
    singbox: bool,
) -> (String, String) {
    if side.is_some() && singbox {
        let none = tr!(
            "旁路由下 sing-box 订阅不开局域网代理端口",
            "As a side router, a sing-box subscription opens no proxy port on the network"
        );
        return (none.into(), String::new());
    }
    let chosen = devs.iter().filter(|(n, _)| side.is_none_or(|s| n == s));
    let addrs: Vec<_> = chosen.map(|d| d.1).collect();
    lan_text(&addrs, port)
}

/// 旁路由那一行：(别的设备该填什么, 点“复制”拿到的, 要提醒的话)。提醒和开关无关：停用时系统开关没还原成
/// 也在这里说
pub fn gateway_text(st: &Status) -> (String, String, String) {
    let note = st.gateway_note.clone().unwrap_or_default();
    let say = |line: &str| (line.to_string(), String::new());
    let (line, copy) = match st.gateway_addrs.first() {
        _ if !st.gateway => Default::default(),
        _ if !st.tun => say(tr!(
            "TUN 关着，没有生效",
            "TUN is off, so this has no effect"
        )),
        Some(first) => {
            let all: Vec<String> = st.gateway_addrs.iter().map(ToString::to_string).collect();
            let line = trf!(
                "网关和 DNS 都填 {}",
                "Set both the gateway and DNS to {}",
                all.join(tr!(" 或 ", " or "))
            );
            (line, first.to_string())
        }
        None if !st.running => say(tr!(
            "内核没在跑，现在没法用",
            "The core is not running, so this is not working now"
        )),
        None => say(tr!("没有连上局域网", "Not connected to a local network")),
    };
    (line, copy, note)
}

/// “局域网网卡”：(可选的几块, 现在显示哪块)。一块网卡几个地址只列一次；存着的那块拔了也留着，好换一块。
/// `default` 是默认路由那块：还没选过时先显示它，打开时记下的就是它
pub fn gateway_nics(
    devs: &[(String, std::net::Ipv4Addr)],
    saved: &str,
    default: Option<&str>,
) -> (Vec<String>, String) {
    let mut list: Vec<String> = Vec::new();
    for name in devs.iter().map(|d| d.0.as_str()).chain([saved]) {
        if !name.is_empty() && !list.iter().any(|n| n == name) {
            list.push(name.into());
        }
    }
    let shown = match (saved, default) {
        ("", Some(d)) => d.to_string(),
        // 只有一块就是它：默认路由走隧道、拨号时按默认路由找不到出口网卡，而这时界面上没有可选的
        ("", None) if list.len() == 1 => list[0].clone(),
        _ => saved.into(),
    };
    (list, shown)
}

/// 下拉框现在该显示哪块。`now` 是选着的，`applied` 是上次刷新时存着的那块：两者不同说明挑了还没应用，定时刷新
/// 不能盖掉它
pub fn shown_nic(now: &str, applied: &str, saved: &str, nics: &[String]) -> String {
    let picked = now != applied && nics.iter().any(|n| n == now);
    if picked { now.into() } else { saved.into() }
}

/// 端口输入框。和引擎用同一个范围，当场就能说清。`can_close`：空着或填 0 是关掉
pub fn parse_port(s: &str, can_close: bool) -> Result<u16, String> {
    if can_close && matches!(s.trim(), "" | "0") {
        return Ok(0);
    }
    s.trim().parse().ok().filter(|p| *p >= 1024).ok_or_else(|| {
        tr!(
            "端口要在 1024–65535 之间",
            "The port must be between 1024 and 65535"
        )
        .into()
    })
}

/// 更新间隔输入框：空 = 跟随订阅，0 = 不自动更新
pub fn parse_interval(s: &str) -> Result<Option<u64>, String> {
    match s.trim() {
        "" => Ok(None),
        t => t
            .parse()
            .map(Some)
            .map_err(|_| tr!("要填整数小时；留空跟随订阅，0 不自动更新", "Enter whole hours; leave empty to follow the subscription, 0 to disable auto update").into()),
    }
}

/// “全部更新”做完的提示
pub fn update_summary(ok: usize, failed: usize) -> String {
    match (ok, failed) {
        (_, 0) => trf!("已更新 {ok} 个订阅", "Subscriptions updated: {ok}"),
        (0, _) => trf!(
            "{failed} 个订阅更新失败",
            "Subscriptions that failed to update: {failed}"
        ),
        _ => trf!(
            "已更新 {ok} 个，{failed} 个失败",
            "Updated {ok}, {failed} failed"
        ),
    }
}

/// 配置查看页：按行拆开，并给出最长行占多少列（定横向滚动范围）
pub fn config_lines(s: &str) -> (Vec<String>, usize) {
    let lines: Vec<String> = s.lines().map(String::from).collect();
    let columns = lines
        .iter()
        .map(|l| l.chars().map(columns).sum())
        .max()
        .unwrap_or(0);
    (lines, columns)
}

/// 最终配置里查找：含这段字的是哪几行，不分大小写。空的什么都不算
pub fn config_matches(lines: impl Iterator<Item = impl AsRef<str>>, query: &str) -> Vec<usize> {
    let query = query.to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    lines
        .enumerate()
        .filter(|(_, l)| l.as_ref().to_lowercase().contains(&query))
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn v(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn rule_targets_skip_what_a_rule_cannot_name() {
        let v = serde_json::json!({"proxies": {
            "GLOBAL": {"type": "Selector", "now": "PROXY", "all": ["DIRECT", "PROXY", "a,b", " x", "自动 选择", "hk"]},
            "PROXY": {"type": "Selector", "now": "hk", "all": ["hk"]},
            "a,b": {"type": "Selector", "now": "hk", "all": ["hk"]},
            " x": {"type": "Selector", "now": "hk", "all": ["hk"]},
            "自动 选择": {"type": "URLTest", "now": "hk", "all": ["hk"]},
            "hk": {"type": "Shadowsocks"},
        }});
        // GLOBAL 是全局模式用的，规则里写它不对
        assert_eq!(rule_targets(&v), ["PROXY", "自动 选择", "DIRECT", "REJECT"]);
        assert_eq!(rule_targets(&Value::Null), ["DIRECT", "REJECT"]);
    }

    /// 出口清单：节点按配置里的先后、节点集里的补在后面，组和内建的不列；直连的出站另给一份
    #[test]
    fn exits_cases() {
        let group = |all: &[&str]| serde_json::json!({"type": "Selector", "all": all});
        let node = |kind: &str| serde_json::json!({"type": kind});
        let mihomo = serde_json::json!({"proxies": {
            "GLOBAL": group(&["DIRECT", "REJECT", "香港", "日本", "家里直连", "PROXY", "自动", "没有的"]),
            "PROXY": group(&["自动"]),
            "自动": {"type": "URLTest", "all": ["香港"]},
            "CANTABOX-SPEEDTEST": group(&["REJECT", "香港"]),
            "香港": node("Vmess"),
            "日本": node("Shadowsocks"),
            "家里直连": node("Direct"),
            "DIRECT": node("Direct"),
            "REJECT": node("Reject"),
            "REJECT-DROP": node("RejectDrop"),
            "COMPATIBLE": node("Compatible"),
            "PASS": node("Pass"),
            "集里的": node("Trojan"),
        }});
        // sing-box 的直连标签是配置里起的名字，`GLOBAL` 是它合成的
        let singbox = serde_json::json!({"proxies": {
            "GLOBAL": {"type": "Fallback", "all": ["PROXY", "hk", "jp"]},
            "PROXY": group(&["hk", "jp"]),
            "jp": node("VMess"),
            "hk": node("Shadowsocks"),
            "direct": node("Direct"),
            "block": node("Reject"),
        }});
        for (v, nodes, direct) in [
            (
                mihomo,
                &["香港", "日本", "集里的"][..],
                &["DIRECT", "COMPATIBLE", "家里直连"][..],
            ),
            (singbox, &["hk", "jp"], &["DIRECT", "direct"]),
            // 读不到时直连还认 `DIRECT`
            (Value::Null, &[], &["DIRECT"]),
        ] {
            let (got, names) = exits(&v);
            assert_eq!(got, nodes);
            assert_eq!(names, direct.iter().map(|s| s.to_string()).collect());
        }
    }

    #[test]
    fn delay_from_history_cases() {
        for (json, want) in [
            (r#"{}"#, Delay::Unknown),
            (r#"{"history":[]}"#, Delay::Unknown), // sing-box 测速失败后也是这样
            (r#"{"history":[{"delay":0}]}"#, Delay::Timeout), // mihomo 失败记 0
            (r#"{"history":[{"delay":0},{"delay":42}]}"#, Delay::Ms(42)),
        ] {
            assert_eq!(delay_from_history(&v(json)), want, "{json}");
        }
    }

    #[test]
    fn node_detail_cases() {
        for (json, delay, want) in [
            (r#"{"type":"URLTest","now":"hk"}"#, Delay::Ms(1), ("hk", 0)),
            (r#"{"type":"Direct"}"#, Delay::Timeout, ("直连", 0)),
            (r#"{"type":"Reject"}"#, Delay::Unknown, ("拒绝", 0)),
            (r#"{"type":"Socks5"}"#, Delay::Unknown, ("未测", 0)),
            (r#"{"type":"Socks5"}"#, Delay::Timeout, ("超时", 3)),
            (r#"{"type":"Socks5"}"#, Delay::Ms(200), ("200 ms", 1)),
            (r#"{"type":"Socks5"}"#, Delay::Ms(201), ("201 ms", 2)),
        ] {
            let (text, level) = node_detail(&v(json), delay);
            assert_eq!((text.as_str(), level), want, "{json} {delay:?}");
        }
    }

    /// 窗口自己测的结果只管到内核历史跟上为止，不然托盘定时测出来的一直显示不出来
    #[test]
    fn settle_prefers_newer_kernel_history() {
        let read_at = Instant::now();
        let (before, after) = (
            read_at - std::time::Duration::from_secs(1),
            read_at + std::time::Duration::from_secs(1),
        );
        let proxies = v(r#"{"proxies":{
          "历史有了":{"history":[{"delay":9}]},
          "读完才测的":{"history":[{"delay":9}]},
          "sing-box 失败清空历史":{"history":[]}}}"#);
        let mut tested = Tested::from([
            ("历史有了".into(), (Delay::Ms(1), before)),
            ("读完才测的".into(), (Delay::Ms(1), after)),
            ("sing-box 失败清空历史".into(), (Delay::Timeout, before)),
        ]);
        settle(&mut tested, &proxies, read_at);
        let mut left: Vec<&String> = tested.keys().collect();
        left.sort();
        assert_eq!(left, ["sing-box 失败清空历史", "读完才测的"]);
    }

    #[test]
    fn arrange_nodes_cases() {
        use Delay::{Ms, Timeout, Unknown};
        let all = [
            ("香港 02", Ms(300), Some(5)),
            ("自动选择", Unknown, None),
            ("HK b", Timeout, None),
            ("hk A", Ms(20), Some(9)),
            ("日本", Unknown, Some(5)),
            ("香港 01", Ms(20), None),
        ];
        for (filter, sort, want) in [
            ("", "default", "香港 02,自动选择,HK b,hk A,日本,香港 01"),
            // 没有延迟的都排最后，一样的保持原来的先后
            ("", "delay", "hk A,香港 01,香港 02,自动选择,HK b,日本"),
            ("", "name", "hk A,HK b,日本,自动选择,香港 01,香港 02"),
            // 快的在前；没测过、没测成的排最后
            ("", "speed", "hk A,香港 02,日本,自动选择,HK b,香港 01"),
            ("Hk", "default", "HK b,hk A"),
            (" 香港 ", "delay", "香港 01,香港 02"),
            ("没有", "name", ""),
        ] {
            let mut nodes: Vec<_> = all
                .iter()
                .map(|(n, d, v)| (n.to_string(), *d, *v))
                .collect();
            arrange_nodes(&mut nodes, filter, sort);
            let got: Vec<&str> = nodes.iter().map(|n| n.0.as_str()).collect();
            assert_eq!(got.join(","), want, "{filter:?} {sort}");
        }
    }

    #[test]
    fn global_direct_cases() {
        for (global, now, mode, want) in [
            ("Selector", "DIRECT", "global", true),
            ("Selector", "P", "global", true), // 主策略组自己选着直连
            ("Selector", "空组", "global", true),
            ("Selector", "hk", "global", false),
            ("Selector", "REJECT", "global", false),
            ("Selector", "没有了", "global", false),
            ("Selector", "DIRECT", "rule", false),
            // 用户自己选的直连模式，不用提醒
            ("Selector", "DIRECT", "direct", false),
            // sing-box 合成的，走哪不由它定
            ("Fallback", "DIRECT", "global", false),
        ] {
            let m = serde_json::json!({"proxies": {
                "P": {"type": "Selector", "now": "DIRECT", "all": ["DIRECT", "hk"]},
                "空组": {"type": "Selector", "now": "COMPATIBLE", "all": ["COMPATIBLE"]},
                "hk": {"type": "Socks5"},
                "DIRECT": {"type": "Direct"},
                "REJECT": {"type": "Reject"},
                "COMPATIBLE": {"type": "Compatible"},
                "GLOBAL": {"type": global, "now": now, "all": ["DIRECT", "REJECT", "hk", "P", "空组"]},
            }});
            assert_eq!(global_direct(&m, mode), want, "{global} {now} {mode}");
        }
        assert!(!global_direct(&Value::Null, "global"), "内核没跑");
    }

    /// 内核不支持切模式时，设置里残留的模式不作数
    #[test]
    fn effective_mode_needs_mode_switch() {
        let mut st = status(true, None, None);
        st.mode = "direct".into();
        assert_eq!(effective_mode(&st), "direct");
        st.mode_switch = false;
        assert_eq!(effective_mode(&st), "rule");
    }

    #[test]
    fn keep_group_cases() {
        let groups = proxy_groups(&v(r#"{"proxies":{
          "A":{"type":"Selector","now":"x","all":["x"]},
          "B":{"type":"Selector","now":"x","all":["x"]},
          "GLOBAL":{"type":"Selector","now":"A","all":["A","B"]}}}"#));
        assert_eq!(keep_group("B", &groups), "B");
        assert_eq!(keep_group("", &groups), "A");
        assert_eq!(keep_group("没有了", &groups), "A");
        // 一时取不到节点列表（内核重启中）不能丢掉选中的组
        assert_eq!(keep_group("B", &[]), "B");
    }

    /// 每个动作一行，顺序固定；绑了的显示成系统的写法，注册错误跟着自己那行
    #[test]
    fn hotkey_rows_cases() {
        let keys = [("tun".to_string(), "control+alt+KeyT".to_string())].into();
        let errors = [("tun".to_string(), "被占用\n细节".to_string())].into();
        let rows = hotkey_rows(&keys, &errors, "linux");
        let actions: Vec<&str> = rows.iter().map(|r| r.action.as_str()).collect();
        assert_eq!(actions, crate::hotkey::ACTIONS);
        assert!(rows.iter().all(|r| !r.title.is_empty()));
        let tun = &rows[2];
        assert_eq!(
            (tun.keys.as_str(), tun.error.as_str()),
            ("Ctrl+Alt+T", "被占用")
        );
        assert_eq!((rows[0].keys.as_str(), rows[0].error.as_str()), ("", ""));
    }

    pub(in crate::ui) fn status(
        running: bool,
        error: Option<&str>,
        active: Option<&str>,
    ) -> Status {
        Status {
            running,
            error: error.map(Into::into),
            bad_config: false,
            controller: String::new(),
            secret: String::new(),
            mode: "rule".into(),
            system_proxy: false,
            active: active.map(Into::into),
            mixed_port: 7890,
            http_port: 0,
            socks_port: 0,
            allow_lan: false,
            proxy_guard: false,
            proxy_bypass: Vec::new(),
            proxy_error: None,
            compat: None,
            relay: None,
            mode_switch: true,
            tun: false,
            gateway: false,
            gateway_dev: String::new(),
            gateway_note: None,
            gateway_addrs: vec![],
            service: crate::service::ServiceState::NotInstalled,
            scripts: vec![],
            applied: 0,
            override_error: None,
            sub_override_error: None,
            import: None,
            theme: "dark".into(),
            lang: "zh".into(),
            test_url: String::new(),
            test_sites: Vec::new(),
            silent_start: false,
            close_on_switch: true,
            tray_speed: false,
            tray_inline_modes: false,
            tray_inline_groups: false,
            backup_every_h: 0,
            backup_error: None,
            webdav: None,
            webdav_error: None,
            auto_check: false,
            can_upgrade: false,
            upgrading: false,
            upgrade_error: None,
            updates: Vec::new(),
            download: None,
            geo_at: None,
            node_sort: "default".into(),
            leftover_udp: "reject".into(),
            auto_test_min: 0,
            hotkeys: Default::default(),
            hotkey_errors: Default::default(),
        }
    }

    /// 内核自检的错误是几行日志，横幅只有一行，要挑出说明原因的那行
    #[test]
    fn headline_picks_the_cause() {
        for (error, want) in [
            (
                "mihomo 配置自检失败：time=\"T\" level=info msg=\"Start initial configuration in progress\"\n\
                 time=\"T\" level=error msg=\"proxy group[2]: 坏组: '不存在的节点' not found\"\n\
                 configuration file /x/demo.yaml test failed",
                "mihomo 配置自检失败：proxy group[2]: 坏组: '不存在的节点' not found",
            ),
            (
                "sing-box 配置自检失败：FATAL[0000] dependency[nope] not found for outbound[P]",
                "sing-box 配置自检失败：dependency[nope] not found for outbound[P]",
            ),
            // 英文报错用半角冒号
            (
                "mihomo config check failed: time=\"T\" level=info msg=\"Start: initial\"\n\
                 time=\"T\" level=error msg=\"boom\"",
                "mihomo config check failed：boom",
            ),
            // 节点名里的全角冒号不是上下文和原因之间的那个
            (
                "sing-box config check failed: FATAL[0000] dependency[剩余流量：1 GB] not found",
                "sing-box config check failed：dependency[剩余流量：1 GB] not found",
            ),
            // 前面还有一句话的：那句和原因都要在
            (
                "没有切换，仍在用原来的订阅。原因：mihomo 配置自检失败：time=\"T\" level=info msg=\"Start\"\n\
                 time=\"T\" level=error msg=\"proxy 'x' not found\"",
                "没有切换，仍在用原来的订阅。原因：proxy 'x' not found",
            ),
            (
                "The update has an error; still using the old one. Reason: sing-box config check failed: FATAL[0000] boom",
                "The update has an error; still using the old one. Reason：boom",
            ),
            (
                "更新的内容没有换上，仍在用原来的。原因：端口 7890（TCP）用不了：被占用",
                "更新的内容没有换上，仍在用原来的。原因：端口 7890（TCP）用不了：被占用",
            ),
            // 认不出的格式照旧取第一行
            ("端口 7890 被占用\n第二行", "端口 7890 被占用"),
            ("", ""),
        ] {
            assert_eq!(headline(error), want, "{error}");
        }
    }

    #[test]
    fn cause_drops_the_opening() {
        for (error, want) in [
            ("没有切换，仍在用原来的订阅。原因：甲：乙", "甲：乙"),
            (
                "Not switched; still using the previous subscription. Reason: a: b",
                "a: b",
            ),
            ("甲：乙\n第二行", "甲：乙\n第二行"),
            ("rejected, Reason: a", "rejected, Reason: a"),
        ] {
            assert_eq!(cause(error), want);
        }
    }

    #[test]
    fn banner_cases() {
        assert_eq!(
            banner(Err("连接被拒")),
            Some(("连不上托盘", "连接被拒".into(), false))
        );
        assert_eq!(banner(Ok(&status(true, None, Some("a")))), None);
        assert_eq!(banner(Ok(&status(false, None, None))), None);
        assert_eq!(
            banner(Ok(&status(false, Some("自检失败\n第二行"), Some("a")))),
            Some(("内核未运行", "自检失败".into(), true))
        );
        // 系统代理被别的程序改掉、已经停手：开关看着是开的，要说出来；内核的错误更要紧
        for (on, error, want) in [
            (true, None, ("系统代理没有生效", "已停手".into(), false)),
            (false, None, ("系统代理没有关掉", "已停手".into(), false)),
            (
                true,
                Some("出错"),
                ("上次操作没有成功，内核照常在跑", "出错".into(), true),
            ),
        ] {
            let mut st = status(true, error, Some("a"));
            st.system_proxy = on;
            st.proxy_error = Some("已停手".into());
            assert_eq!(banner(Ok(&st)), Some(want));
        }
        // 内核在跑但上次操作没成：不能看起来一切正常。自检没过才说是配置有错；别的可能是中转起不来，
        // 也可能是装服务时没授权，什么都没应用过
        let check = "sing-box 配置自检失败：FATAL[0000] boom";
        for (running, error, bad_config, title, detail) in [
            (
                true,
                "sing-box 启动失败",
                false,
                "上次操作没有成功，内核照常在跑",
                "sing-box 启动失败",
            ),
            (
                true,
                check,
                true,
                "新的配置有错，仍在用原来的",
                "sing-box 配置自检失败：boom",
            ),
            (
                false,
                check,
                true,
                "内核未运行",
                "sing-box 配置自检失败：boom",
            ),
        ] {
            let mut st = status(running, Some(error), Some("a"));
            st.bad_config = bad_config;
            assert_eq!(banner(Ok(&st)), Some((title, detail.into(), true)));
        }
        assert!(!banner(Ok(&status(false, Some("x"), None))).unwrap().2);
    }

    fn row(id: &str, name: &str, active: bool) -> crate::SubRow {
        crate::SubRow {
            id: id.into(),
            name: name.into(),
            active,
            ..Default::default()
        }
    }

    /// 四种没跑的情况各说各的，按钮带去能解决它的地方
    #[test]
    fn core_down_cases() {
        let failed = status(false, Some("端口被占用\n第二行"), Some("a"));
        let idle = status(false, None, Some("a"));
        let none = status(false, None, None);
        let gave_up = status(false, Some("端口被占用"), None);
        let (cur, other) = ([row("a", "甲", true)], [row("b", "乙", false)]);
        let offline = "托盘程序没在运行。关掉这个窗口，再重新打开 CantaBox";
        for (st, subs, want) in [
            (None, &cur[..], ("连不上托盘", offline, 0)),
            (None, &[], ("连不上托盘", offline, 0)),
            (Some(&none), &[], ("还没有订阅，加一份就能用", "", 1)),
            // 订阅文件都没了，设置里还记着
            (Some(&failed), &[], ("还没有订阅，加一份就能用", "", 1)),
            (Some(&none), &other, ("还没有选用哪份订阅", "", 2)),
            // 头一份加上了但没能启动：没有当前订阅，原因也要说
            (
                Some(&gave_up),
                &other,
                ("还没有选用哪份订阅", "端口被占用", 2),
            ),
            // 当前的那份已经不在列表里，重试也没用
            (
                Some(&failed),
                &other,
                ("还没有选用哪份订阅", "端口被占用", 2),
            ),
            (Some(&failed), &cur, ("内核未运行", "端口被占用", 3)),
            (Some(&idle), &cur, ("内核未运行", "", 3)),
        ] {
            let (what, detail, action) = core_down(st, subs);
            assert_eq!((what, detail.as_str(), action), want);
        }
    }

    /// 没自动切过去的要说清现在用的是哪个，不然以为已经在用新的了
    #[test]
    fn added_cases() {
        let subs = |rows: &[(&str, bool)]| -> Vec<_> {
            let mut names = ["甲", "乙", "丙"].iter();
            let mut name = || *names.next().unwrap();
            rows.iter().map(|(id, on)| row(id, name(), *on)).collect()
        };
        for (rows, want) in [
            (&[("new", true)][..], ("已添加并启用 甲", false)),
            (
                &[("a", true), ("b", false), ("new", false)],
                ("已添加 丙；现在用的还是 甲", true),
            ),
            (&[("a", false), ("new", false)], ("已添加 乙", true)),
            // 列表没刷新成（托盘刚好退出）：不知道名字，也不知道启用没有
            (&[("a", true)], ("已添加订阅", false)),
        ] {
            let (text, offer) = added("new", &subs(rows));
            assert_eq!((text.as_str(), offer), want, "{rows:?}");
        }
    }

    #[test]
    fn service_text_cases() {
        use crate::service::ServiceState::*;
        for (state, level, removable) in [
            (NotInstalled, 0, false),
            (Ready, 1, true),
            (Outdated, 2, true),
            (OtherUser, 2, false),
            (Unavailable, 3, true),
        ] {
            let (title, note, l, r) = service_text(state);
            assert_eq!((l, r), (level, removable), "{state:?}");
            assert!(!title.is_empty() && !note.is_empty());
        }
    }

    /// 发布说明是 Markdown，界面只认标题和列表，别的记号去掉
    #[test]
    fn note_lines_cases() {
        let lines = |md: &str| -> Vec<(String, bool)> {
            let lines = note_lines(md).into_iter();
            lines.map(|l| (l.text.to_string(), l.heading)).collect()
        };
        let md = "## 新增\r\n\r\n**节点链接导入**\n- 认得 `ss`、`vmess`\n  - 子项\n* 星号\n\
                  - [说明](https://example.com/x) 和 [没闭合\n普通的一句 **重点** 话\n#标签不是标题";
        let want = [
            ("新增", true),
            ("节点链接导入", true),
            ("• 认得 ss、vmess", false),
            ("  • 子项", false),
            ("• 星号", false),
            ("• 说明 和 [没闭合", false),
            ("普通的一句 重点 话", false),
            ("#标签不是标题", false),
        ];
        assert_eq!(lines(md), want.map(|(t, h)| (t.to_string(), h)));
        assert!(lines("").is_empty() && lines("\n \n").is_empty());
        assert_eq!(lines(&"- x\n".repeat(400)).len(), 300);
        // “下载”一节是给网页上的人看的：应用里不用挑文件，表格画出来也是一堆竖线
        let md = "## 修复\n- 甲\n\n## 下载\n\n| 系统 | 文件 |\n| --- | --- |\n\n**完整改动**：https://example.com";
        let want = [("修复", true), ("• 甲", false)];
        assert_eq!(lines(md), want.map(|(t, h)| (t.to_string(), h)));
    }

    #[test]
    fn app_row_cases() {
        let row = |status: &str, newer: &str, error: &str| AppRow {
            status: status.into(),
            newer: newer.into(),
            error: error.into(),
        };
        let newer = || {
            let (version, notes) = ("0.2.0".into(), String::new());
            Some(Ok(AppCheck::Newer { version, notes }))
        };
        for (check, upgrading, failed, want) in [
            (None, false, None, row("", "", "")),
            (newer(), false, None, row("有新版本 0.2.0", "0.2.0", "")),
            // 在装的时候版本号还在：弹窗要用它当标题
            (newer(), true, None, row("正在安装…", "0.2.0", "")),
            // 没成：还能再试，也能去下载页
            (
                newer(),
                false,
                Some("没空间\n更多"),
                row("有新版本 0.2.0", "0.2.0", "没空间"),
            ),
            // 退回来之后窗口是新开的，还没查过更新
            (None, false, Some("退回来了"), row("", "", "退回来了")),
            (
                Some(Ok(AppCheck::Latest)),
                false,
                None,
                row("已是最新", "", ""),
            ),
            (
                Some(Ok(AppCheck::NoRelease)),
                false,
                None,
                row("还没有发布版本", "", ""),
            ),
            (
                Some(Err("拉取 h 失败：x\n更多".into())),
                false,
                Some("上次的"),
                row("", "", "拉取 h 失败：x"),
            ),
        ] {
            let got = app_row(check.as_ref(), upgrading, failed);
            assert_eq!(got, want, "{check:?} {upgrading} {failed:?}");
        }
    }

    /// 授权框弹不弹各平台不一样，说错了用户会以为是假的
    #[test]
    fn upgrade_note_says_what_will_happen() {
        for (os, password) in [("macos", false), ("linux", true), ("windows", true)] {
            let s = upgrade_note(os, "0.2.0");
            assert!(s.contains("0.2.0") && s.contains("不走代理"), "{s}");
            assert_eq!(s.contains("授权"), password, "{os}: {s}");
        }
    }

    #[test]
    fn geo_note_cases() {
        for (at, service, age, password) in [
            (Some(1000), ServiceState::NotInstalled, "3 天前", false),
            (Some(1000), ServiceState::Ready, "3 天前", true),
            (Some(1000), ServiceState::Outdated, "3 天前", true),
            (Some(1000), ServiceState::Unavailable, "3 天前", true),
            // 别人的服务我们不去动
            (Some(1000), ServiceState::OtherUser, "3 天前", false),
            (None, ServiceState::NotInstalled, "还没有", false),
        ] {
            let s = geo_note(at, 1000 + 3 * 86400, service);
            assert!(s.contains(age), "{s}");
            assert_eq!(s.contains("授权"), password, "{service:?}: {s}");
        }
    }

    #[test]
    fn kernel_row_offers_updates() {
        let info = |version: &str| KernelInfo {
            name: "mihomo".into(),
            version: version.into(),
            path: "/p".into(),
        };
        let check = |newer: Option<&str>, error: Option<&str>| UpdateCheck {
            name: "mihomo".into(),
            newer: newer.map(Into::into),
            error: error.map(Into::into),
        };
        for (version, check, busy, want) in [
            ("1.0", None, false, ("", "", "")),
            ("1.0", Some(check(None, None)), false, ("", "已是最新", "")),
            (
                "1.0",
                Some(check(Some("2.0"), None)),
                false,
                ("更新到 2.0", "", ""),
            ),
            (
                "",
                Some(check(Some("2.0"), None)),
                false,
                ("下载 2.0", "", ""),
            ),
            (
                "1.0",
                Some(check(Some("2.0"), None)),
                true,
                ("更新中…", "", ""),
            ),
            // 更新失败：按钮留着能重试；长报错只给要紧的一行
            (
                "1.0",
                Some(check(Some("2.0"), Some("换不了\n细节"))),
                false,
                ("更新到 2.0", "", "换不了"),
            ),
        ] {
            let r = kernel_row(&info(version), check.as_ref(), busy);
            assert_eq!(
                (r.action.as_str(), r.status.as_str(), r.error.as_str()),
                want,
                "{version} {busy}"
            );
            assert_eq!((r.id.as_str(), r.path.as_str()), ("mihomo", "/p"));
        }
    }

    #[test]
    fn download_text_cases() {
        const MB: u64 = 1 << 20;
        for (done, total, want) in [
            (0, 0, "正在连接…"),
            (0, 29 * MB, "下载中 0%（0.0 / 29.0 MB）"),
            (12 * MB + MB / 3, 29 * MB, "下载中 42%（12.3 / 29.0 MB）"),
            // 差一个字节也不说成下完了
            (29 * MB - 1, 29 * MB, "下载中 99%（29.0 / 29.0 MB）"),
            (29 * MB, 29 * MB, "下载中 100%（29.0 / 29.0 MB）"),
            // 给的比说的多
            (30 * MB, 29 * MB, "下载中 100%（30.0 / 29.0 MB）"),
            (1, 0, "下载中（已下载 0.0 MB）"),
            (12 * MB, 0, "下载中（已下载 12.0 MB）"),
            (1536 * MB, 0, "下载中（已下载 1.5 GB）"),
            (512 * MB, 2048 * MB, "下载中 25%（0.5 / 2.0 GB）"),
        ] {
            assert_eq!(download_text(done, total), want, "{done} / {total}");
        }
    }

    #[test]
    fn kernel_title_cases() {
        assert_eq!(kernel_title("mihomo", "1.19.35"), "mihomo 1.19.35");
        assert_eq!(kernel_title("sing-box", ""), "sing-box · 未找到");
    }

    #[test]
    fn parse_port_cases() {
        for (input, want) in [
            ("7890", Some(7890)),
            (" 1024 ", Some(1024)),
            ("65535", Some(65535)),
            ("1023", None),
            ("65536", None),
            ("78a", None),
            ("-1", None),
        ] {
            for can_close in [true, false] {
                assert_eq!(parse_port(input, can_close).ok(), want, "{input:?}");
            }
        }
        // 单独的 HTTP、SOCKS 端口可以关，混合端口不行
        for input in ["", " ", "0"] {
            assert_eq!(parse_port(input, true), Ok(0), "{input:?}");
            assert!(parse_port(input, false).is_err(), "{input:?}");
        }
    }

    /// 从别处复制来的名单分隔符各不相同（Windows 用分号）
    #[test]
    fn split_bypass_cases() {
        for (input, want) in [
            ("", &[][..]),
            (" , ，", &[]),
            ("a.com", &["a.com"]),
            (
                "a.com, *.b.com，10.0.0.0/8",
                &["a.com", "*.b.com", "10.0.0.0/8"],
            ),
            (
                "a.com;b.com\nc.com d.com",
                &["a.com", "b.com", "c.com", "d.com"],
            ),
        ] {
            assert_eq!(split_bypass(input), want, "{input:?}");
        }
    }

    #[test]
    fn lan_text_cases() {
        let ip = |s: &str| s.parse().unwrap();
        for (addrs, want) in [
            (vec![], ("没有连上局域网", "")),
            (
                vec![ip("192.168.1.5")],
                ("其他设备填 192.168.1.5:7890", "192.168.1.5:7890"),
            ),
            (
                vec![ip("192.168.1.5"), ip("10.0.0.2")],
                (
                    "其他设备填 192.168.1.5:7890 或 10.0.0.2:7890",
                    "192.168.1.5:7890",
                ),
            ),
        ] {
            let (text, copy) = lan_text(&addrs, 7890);
            assert_eq!((text.as_str(), copy.as_str()), want);
        }
    }

    #[test]
    fn gateway_text_cases() {
        let ip = |s: &str| s.parse().unwrap();
        let mut st = status(true, None, Some("a"));
        (st.tun, st.gateway) = (true, true);
        st.gateway_addrs = vec![ip("192.168.1.5")];
        let check = |st: &Status, want: (&str, &str, &str)| {
            let (line, copy, note) = gateway_text(st);
            assert_eq!((line.as_str(), copy.as_str(), note.as_str()), want);
        };
        check(&st, ("网关和 DNS 都填 192.168.1.5", "192.168.1.5", ""));
        // 一块网卡两个地址：都说，复制头一个
        st.gateway_addrs.push(ip("10.0.0.2"));
        let both = "网关和 DNS 都填 192.168.1.5 或 10.0.0.2";
        check(&st, (both, "192.168.1.5", ""));
        // 没连上局域网：不给地址，也不给“复制”
        st.gateway_addrs.clear();
        check(&st, ("没有连上局域网", "", ""));
        st.running = false;
        check(&st, ("内核没在跑，现在没法用", "", ""));
        st.tun = false;
        check(&st, ("TUN 关着，没有生效", "", ""));
        // 开关关着什么都不说；有提示照样说（停用时系统开关没还原成），整段给，不只第一行
        st.gateway = false;
        check(&st, ("", "", ""));
        st.gateway_note = Some("甲\n乙".into());
        check(&st, ("", "", "甲\n乙"));
    }

    #[test]
    fn shown_nic_cases() {
        let nics = ["eth0".to_string(), "wlan0".to_string()];
        for (now, applied, saved, want) in [
            // 还没显示过
            ("", "", "eth0", "eth0"),
            // 没挑过别的：跟着存着的走
            ("eth0", "eth0", "wlan0", "wlan0"),
            // 挑了还没应用：定时刷新别盖掉
            ("wlan0", "eth0", "eth0", "wlan0"),
            // 应用成了
            ("wlan0", "eth0", "wlan0", "wlan0"),
            // 挑的那块没了
            ("usb0", "eth0", "eth0", "eth0"),
        ] {
            assert_eq!(
                shown_nic(now, applied, saved, &nics),
                want,
                "{now} {applied} {saved}"
            );
        }
    }

    #[test]
    fn gateway_nics_cases() {
        let devs = |names: &[&str]| -> Vec<(String, std::net::Ipv4Addr)> {
            let ip = |i| std::net::Ipv4Addr::new(192, 168, 1, i);
            let named = names.iter().zip(1..);
            named.map(|(n, i)| (n.to_string(), ip(i))).collect()
        };
        for (names, saved, default, list, shown) in [
            (
                &["eth0", "eth0", "wlan0"][..],
                "",
                Some("wlan0"),
                &["eth0", "wlan0"][..],
                "wlan0",
            ),
            (
                &["eth0", "wlan0"],
                "eth0",
                Some("wlan0"),
                &["eth0", "wlan0"],
                "eth0",
            ),
            // 存着的那块拔了也留着，好换一块
            (&["eth0"], "usb0", Some("eth0"), &["eth0", "usb0"], "usb0"),
            // 只有一块：默认路由走隧道时也定得下来
            (&["eth0"], "", None, &["eth0"], "eth0"),
            (&["eth0", "wlan0"], "", None, &["eth0", "wlan0"], ""),
            (&[], "", None, &[], ""),
        ] {
            let got = gateway_nics(&devs(names), saved, default);
            let want = (
                list.iter().map(|n| n.to_string()).collect(),
                shown.to_string(),
            );
            assert_eq!(got, want, "{names:?} {saved} {default:?}");
        }
    }

    /// 旁路由在用时入口跟着变：mihomo 只开在选定那块网卡上，sing-box 订阅只听本机
    #[test]
    fn lan_hint_follows_the_side_router() {
        let ip = |s: &str| s.parse().unwrap();
        let devs = [
            ("eth0".to_string(), ip("192.168.1.5")),
            ("wlan0".to_string(), ip("10.0.0.2")),
        ];
        let all = (
            "其他设备填 192.168.1.5:7890 或 10.0.0.2:7890",
            "192.168.1.5:7890",
        );
        let none = ("旁路由下 sing-box 订阅不开局域网代理端口", "");
        for (side, singbox, want) in [
            (None, false, all),
            (None, true, all),
            (
                Some("wlan0"),
                false,
                ("其他设备填 10.0.0.2:7890", "10.0.0.2:7890"),
            ),
            (Some("wlan0"), true, none),
        ] {
            let (text, copy) = lan_hint(&devs, 7890, side, singbox);
            assert_eq!((text.as_str(), copy.as_str()), want, "{side:?} {singbox}");
        }
    }

    /// 自动组里点了节点：有能手动选的组才指过去
    #[test]
    fn auto_note_points_to_a_group_that_helps() {
        let group = |name: &str, manual| Group {
            name: name.into(),
            manual,
            now: String::new(),
            all: vec![],
            icon: String::new(),
        };
        let auto = "“自动选择”是自动组，由内核挑节点";
        let pick = "“自动选择”是自动组，由内核挑节点；要自己选，点左边标着“手动”的组";
        for (other, mode, want) in [
            (None, "rule", auto),
            (Some(group("备用", false)), "rule", auto),
            (Some(group("节点选择", true)), "rule", pick),
            // GLOBAL 只在全局模式下管用
            (Some(group("GLOBAL", true)), "rule", auto),
            (Some(group("GLOBAL", true)), "global", pick),
        ] {
            let what = format!("{other:?} {mode}");
            let groups: Vec<_> = [Some(group("自动选择", false)), other]
                .into_iter()
                .flatten()
                .collect();
            assert_eq!(auto_note("自动选择", &groups, mode), want, "{what}");
        }
    }

    #[test]
    fn kind_names_round_trip() {
        for (id, label) in KINDS {
            assert_eq!((kind_id(label), kind_label(id)), (id, label));
        }
    }

    #[test]
    fn parse_interval_cases() {
        for (input, want) in [
            ("", Ok(None)),
            ("  ", Ok(None)),
            ("0", Ok(Some(0))),
            (" 24 ", Ok(Some(24))),
            ("-1", Err(())),
            ("1.5", Err(())),
            ("abc", Err(())),
            ("99999999999999999999999", Err(())),
        ] {
            assert_eq!(parse_interval(input).map_err(|_| ()), want, "{input:?}");
        }
    }

    #[test]
    fn update_summary_cases() {
        assert_eq!(update_summary(2, 0), "已更新 2 个订阅");
        assert_eq!(update_summary(0, 3), "3 个订阅更新失败");
        assert_eq!(update_summary(2, 1), "已更新 2 个，1 个失败");
    }

    #[test]
    fn config_lines_cases() {
        let (lines, cols) = config_lines("a: 1\n  香港: x\n\n");
        assert_eq!(lines, ["a: 1", "  香港: x", ""]);
        // 中日韩字占两列
        assert_eq!(cols, 9);
        assert_eq!(config_lines(""), (vec![], 0));
    }

    #[test]
    fn config_matches_cases() {
        let lines = ["\"DNS\": {", "  香港 dns dns", "x"];
        for (query, want) in [("dns", &[0, 1][..]), ("香港", &[1]), ("无", &[]), ("", &[])] {
            assert_eq!(config_matches(lines.iter(), query), want, "{query}");
        }
    }

    /// 快用完、快到期要看得出，不只靠颜色：字也跟着换
    #[test]
    fn usage_cases() {
        const DAY: u64 = 86400;
        let now = 1_798_761_600; // 2027-01-01
        let gib = |n: f64| Some((n * (1u64 << 30) as f64) as u64);
        for (used, total, expire, text, level, bar) in [
            (
                gib(1.5),
                gib(100.),
                Some(now + 90 * DAY),
                "1.5 GB / 100.0 GB · 到期 2027-04-01",
                0,
                0,
            ),
            (None, gib(1.), None, "总量 1.0 GB", 0, 0),
            (gib(1.), None, None, "已用 1.0 GB", 0, 0),
            (None, None, None, "", 0, 0),
            // 有的机场用 0 表示没有这一项
            (gib(1.), Some(0), Some(0), "1.0 GB / 0.0 GB", 0, 0),
            (gib(89.9), gib(100.), None, "89.9 GB / 100.0 GB", 0, 0),
            (gib(90.), gib(100.), None, "只剩 10.0 GB，共 100.0 GB", 2, 2),
            (gib(100.), gib(100.), None, "100.0 GB 已用完", 3, 3),
            (gib(120.), gib(100.), None, "100.0 GB 已用完", 3, 3),
            (None, None, Some(now + 8 * DAY), "到期 2027-01-09", 0, 0),
            (None, None, Some(now + 8 * DAY - 1), "7 天后到期", 2, 0),
            (None, None, Some(now + DAY), "1 天后到期", 2, 0),
            (None, None, Some(now + DAY - 1), "不到 1 天就到期", 2, 0),
            (None, None, Some(now), "已过期 2027-01-01", 3, 0),
            // 流量条说的是流量：过期了也不变红
            (
                gib(20.),
                gib(100.),
                Some(now - DAY),
                "20.0 GB / 100.0 GB · 已过期 2026-12-31",
                3,
                0,
            ),
        ] {
            let want = Usage {
                text: text.into(),
                level,
                bar,
            };
            assert_eq!(usage(used, total, expire, now), want);
        }
    }

    #[test]
    fn relative_time_cases() {
        for (then, now, want) in [
            (0, 100, ""),
            (100, 159, "刚刚更新"),
            (200, 100, "刚刚更新"), // 时钟回拨
            (100, 160, "1 分钟前更新"),
            (100, 3700, "1 小时前更新"),
            (100, 100 + 2 * 86400, "2 天前更新"),
        ] {
            assert_eq!(relative_time(then, now), want, "{then} {now}");
        }
    }

    #[test]
    fn backup_row_cases() {
        let file = |at, size| File {
            name: crate::backup::file_name(at),
            at,
            size,
        };
        let row = backup_row(&file(1_798_191_000, Some(20 << 10)), 1_798_191_000 + 7200);
        assert_eq!(row.when, "2 小时前");
        assert_eq!(row.name, "cantabox-20261225T093000Z.json");
        assert_eq!(row.detail, "cantabox-20261225T093000Z.json · 20 KB");
        // WebDAV 上的不知道大小；别的机器的时钟可能快一点
        let row = backup_row(&file(1_798_191_000, None), 1_798_190_990);
        assert_eq!(
            (row.when.as_str(), row.detail.as_str()),
            ("刚刚", "cantabox-20261225T093000Z.json")
        );
    }

    #[test]
    fn used_ratio_cases() {
        for (used, total, want) in [
            (Some(50), Some(100), 0.5),
            (Some(200), Some(100), 1.0),
            (None, Some(100), 0.0),
            (Some(1), None, -1.0),
            (Some(1), Some(0), -1.0),
        ] {
            assert_eq!(used_ratio(used, total), want, "{used:?} {total:?}");
        }
    }
}
