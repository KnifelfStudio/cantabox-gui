//! 连接页：`/connections` 快照 → 活动与已关闭两张表。纯函数。
use crate::config::overlay::{Match, rule_line, unprintable};
use crate::kernel::Flavor;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

/// 已关闭的最多留这么多，关窗即清
pub const KEEP_CLOSED: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct Conn {
    pub id: String,
    /// `主机:端口`
    pub host: String,
    /// 从策略组到节点
    pub chain: String,
    /// 程序 · 命中的规则 · 协议
    pub detail: String,
    /// 协议是 UDP
    pub udp: bool,
    /// 最后从哪个节点出去（不是经过的组），没有是空
    pub exit: String,
    pub up: u64,
    pub down: u64,
    /// Unix 秒
    pub start: Option<u64>,
    pub key: Key,
}

/// 给一条连接加规则时能匹配什么；空 = 写不出能命中它的规则
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Key {
    pub domain: String,
    pub ip: String,
    pub process: String,
}

impl Conn {
    /// `needle` 要先转成小写
    pub fn matches(&self, needle: &str) -> bool {
        [&self.host, &self.chain, &self.detail]
            .iter()
            .any(|s| s.to_lowercase().contains(needle))
    }
}

/// 连接页的筛选，几样一起起作用
#[derive(Default)]
pub struct Filter<'a> {
    /// 已转成小写
    pub needle: &'a str,
    pub udp: Option<bool>,
    pub exit: Exit<'a>,
}

/// 按出口节点筛
#[derive(Default)]
pub enum Exit<'a> {
    #[default]
    Any,
    /// 直连：哪些出站算直连
    Direct(&'a HashSet<String>),
    Node(&'a str),
}

impl Filter<'_> {
    pub fn shows(&self, c: &Conn) -> bool {
        self.udp.is_none_or(|udp| c.udp == udp)
            && match self.exit {
                Exit::Any => true,
                Exit::Direct(names) => names.contains(&c.exit),
                Exit::Node(name) => c.exit == name,
            }
            && c.matches(self.needle)
    }
}

/// `relay`：正用着 sing-box 中转（兼容模式）
pub fn parse(v: &Value, relay: bool) -> Vec<Conn> {
    v["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let m = &c["metadata"];
            let text = |v: &Value| v.as_str().unwrap_or("").to_string();
            let mut host = text(&m["host"]);
            if host.is_empty() {
                host = text(&m["destinationIP"]);
            }
            if host.contains(':') {
                host = format!("[{host}]");
            }
            // 两个内核都给字符串，数字也认
            let port = match &m["destinationPort"] {
                Value::Number(n) => n.to_string(),
                other => text(other),
            };
            // 两个内核的 `chains` 都是第一个是节点、最后一个是组
            let exit = text(&c["chains"][0]);
            let chain: Vec<String> = c["chains"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .map(text)
                .collect();
            // sing-box 的规则串带着动作（`… => route(X)`），出站已经在线路里了
            let rule = format!("{} {}", text(&c["rule"]), text(&c["rulePayload"]));
            let rule = rule.split(" => ").next().unwrap_or("").trim();
            let network = text(&m["network"]).to_uppercase();
            // 只管显示：换行之类会把这一行撑开。规则匹配用的值在 `key` 里，带这些的本来就不给
            let process = process_name(m).replace(unprintable, " ");
            Some(Conn {
                id: c["id"].as_str()?.into(),
                host: format!("{host}:{port}"),
                chain: chain.join(" → "),
                detail: [&process, rule, &network]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · "),
                udp: network == "UDP",
                exit,
                up: c["upload"].as_u64().unwrap_or(0),
                down: c["download"].as_u64().unwrap_or(0),
                start: c["start"].as_str().and_then(unix_secs),
                key: rule_key(m, relay),
            })
        })
        .collect()
}

/// `/connections` 里内核启动以来的总量（上传、下载），包含直连
pub fn totals(v: &Value) -> Option<(u64, u64)> {
    Some((v["uploadTotal"].as_u64()?, v["downloadTotal"].as_u64()?))
}

/// 按域名连过来的不给 IP：那个地址是后面的规则解析出来的，放在最前面的 IP 规则匹配不到（实测）
fn rule_key(metadata: &Value, relay: bool) -> Key {
    let text = |key: &str| metadata[key].as_str().unwrap_or("");
    let (host, sniffed) = (text("host"), text("sniffHost"));
    // 有的入站把 IP 也写在 host 里
    let (name, ip) = match host.parse::<std::net::IpAddr>() {
        Ok(_) => ("", host),
        Err(_) if host.is_empty() => ("", text("destinationIP")),
        Err(_) => (host, ""),
    };
    let usable = |kind, value: &str| match rule_line(kind, value, "DIRECT") {
        Ok(_) => value.to_string(),
        Err(_) => String::new(),
    };
    // 中转自己的连接按程序加规则没有用：`config::relay_rule` 排在覆写规则之前。内核比程序名不分大小写
    let mut process = process_name(metadata);
    if relay && process.eq_ignore_ascii_case(Flavor::SingBox.exe()) {
        process.clear();
    }
    Key {
        // 有嗅探结果时规则按它匹配
        domain: usable(
            Match::Domain,
            if sniffed.is_empty() { name } else { sniffed },
        ),
        ip: usable(Match::Ip, ip),
        process: usable(Match::Process, &process),
    }
}

/// mihomo 直接给程序名；sing-box 只给路径，后面可能跟着“ (用户名)”，查不到时只给一个用户编号
pub(crate) fn process_name(metadata: &Value) -> String {
    let text = |key: &str| metadata[key].as_str().unwrap_or("");
    let mut name = text("process");
    if name.is_empty() {
        let path = text("processPath");
        // Windows 的 `Program Files (x86)` 里也有 " ("，只去掉结尾的那一段
        let path = path
            .rsplit_once(" (")
            .filter(|(_, user)| user.ends_with(')'))
            .map_or(path, |(path, _)| path);
        // 不带分隔符的是用户编号
        name = path.rsplit_once(['/', '\\']).map_or("", |(_, name)| name);
    }
    // Linux 上程序升级后还在跑，读到的可执行文件名带着这个尾巴；重启它之后就没有了，规则按没有的写
    name.strip_suffix(" (deleted)").unwrap_or(name).into()
}

/// RFC 3339 → Unix 秒。内核的连接开始时间只有这一种写法，不为它引日期库
pub fn unix_secs(s: &str) -> Option<u64> {
    let num = |from: usize, to: usize| s.get(from..to)?.parse::<i64>().ok();
    if s.get(10..11)? != "T" {
        return None;
    }
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, min, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let zone = s
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.as_bytes().first()? {
        b'Z' => 0,
        sign @ (b'+' | b'-') => {
            let off = zone.get(1..3)?.parse::<i64>().ok()? * 3600
                + zone.get(4..6)?.parse::<i64>().ok()? * 60;
            if *sign == b'+' { off } else { -off }
        }
        _ => return None,
    };
    // 公历 → 自 1970-01-01 起的天数（3 月起算一年，闰日在年末）
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + min * 60 + sec - offset).ok()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub conn: Conn,
    pub up_speed: u64,
    pub down_speed: u64,
    /// 进当前这张表的先后（出现时、关闭时各记一次）：排序与“暂停后新增几条”用
    pub seq: u64,
    /// 已关闭：发现它不见的时间。比实际关闭晚至多一个取数间隔
    pub ended: Option<u64>,
}

/// 一行右侧的文字
pub struct Text {
    /// 只有已关闭的行用：累计量
    pub top: String,
    pub down: String,
    pub up: String,
    pub bottom: String,
}

impl Entry {
    fn end(&mut self, now: u64) {
        self.ended.get_or_insert(now);
        self.up_speed = 0;
        self.down_speed = 0;
    }

    pub fn text(&self, now: u64) -> Text {
        let c = &self.conn;
        let total = format!("{} / {}", size(c.down), size(c.up));
        let age = c
            .start
            .map(|s| duration(self.ended.unwrap_or(now).saturating_sub(s)));
        if self.ended.is_some() {
            return Text {
                top: total,
                down: String::new(),
                up: String::new(),
                bottom: age.map_or_else(String::new, |a| trf!("持续 {a}", "Duration {a}")),
            };
        }
        let speed = |b| {
            let (value, unit) = super::traffic::speed(b);
            format!("{value} {unit}")
        };
        Text {
            top: String::new(),
            down: speed(self.down_speed),
            up: speed(self.up_speed),
            bottom: age.map_or(total.clone(), |a| format!("{total} · {a}")),
        }
    }
}

#[derive(Default)]
pub struct Book {
    /// 新的在前
    pub active: Vec<Entry>,
    /// 刚关的在前
    pub closed: VecDeque<Entry>,
    next_seq: u64,
    last: Option<Instant>,
}

impl Book {
    /// 下一个序号：暂停时记下它，之后序号不小于它的都是新增
    pub fn seq(&self) -> u64 {
        self.next_seq
    }

    fn take_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq - 1
    }

    pub fn update(&mut self, mut list: Vec<Conn>, at: Instant, now: u64) {
        let gap = self
            .last
            .replace(at)
            .map_or(0.0, |t| at.saturating_duration_since(t).as_secs_f64());
        let mut old: HashMap<String, Entry> = std::mem::take(&mut self.active)
            .into_iter()
            .map(|e| (e.conn.id.clone(), e))
            .collect();
        // mihomo 给的顺序是随机的：按开始时间排好再编号，新的序号大
        list.sort_by(|a, b| (a.start, &a.id).cmp(&(b.start, &b.id)));
        let speed = |new: u64, old: u64| {
            if gap > 0.0 {
                (new.saturating_sub(old) as f64 / gap) as u64
            } else {
                0
            }
        };
        let mut active = Vec::with_capacity(list.len());
        for conn in list {
            active.push(match old.remove(&conn.id) {
                Some(e) => Entry {
                    up_speed: speed(conn.up, e.conn.up),
                    down_speed: speed(conn.down, e.conn.down),
                    conn,
                    ..e
                },
                None => Entry {
                    conn,
                    up_speed: 0,
                    down_speed: 0,
                    seq: self.take_seq(),
                    ended: None,
                },
            });
        }
        active.sort_by_key(|e| std::cmp::Reverse(e.seq));
        self.active = active;
        let mut gone: Vec<Entry> = old.into_values().collect();
        gone.sort_by_key(|e| e.seq);
        for mut e in gone {
            e.seq = self.take_seq();
            e.ended = Some(now);
            e.up_speed = 0;
            e.down_speed = 0;
            self.closed.push_front(e);
        }
        self.closed.truncate(KEEP_CLOSED);
    }

    pub fn clear_closed(&mut self) {
        self.closed.clear();
    }
}

/// 定住顺序时刷新屏幕上的行：去留和先后不动，数值取记录里最新的。
/// 记录里找不到的（关掉后又被挤出上限）留在原位，按已关闭算
pub fn refresh(shown: &mut [Entry], active: &[Entry], closed: &VecDeque<Entry>, now: u64) {
    let latest: HashMap<&str, &Entry> = closed
        .iter()
        .chain(active)
        .map(|e| (e.conn.id.as_str(), e))
        .collect();
    for e in shown {
        match latest.get(e.conn.id.as_str()) {
            Some(new) => *e = (*new).clone(),
            None => e.end(now),
        }
    }
}

/// 暂停时表是定住的：自己断开的原地标成已关闭，不然像是没断成。
/// 不从表里拿掉，下面的行一上移，同一个位置的 × 就换了连接
pub fn close_rows(shown: &mut [Entry], ids: &[String], now: u64) {
    for e in shown.iter_mut().filter(|e| ids.contains(&e.conn.id)) {
        e.end(now);
    }
}

/// 累计量
pub fn size(b: u64) -> String {
    let mb = b as f64 / (1u64 << 20) as f64;
    match b {
        0..1024 => format!("{b} B"),
        1024..1048576 => format!("{} KB", b / 1024),
        1048576..10485760 => format!("{mb:.1} MB"),
        10485760..1073741824 => format!("{} MB", b >> 20),
        _ => format!("{:.1} GB", mb / 1024.0),
    }
}

pub fn duration(secs: u64) -> String {
    match secs {
        0..60 => trf!("{secs} 秒", "{secs} s"),
        60..3600 => trf!("{} 分钟", "{} min", secs / 60),
        _ => trf!("{} 小时", "{} h", secs / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::time::Duration;

    fn list(json: &str) -> Vec<Conn> {
        parse(&serde_json::from_str(json).unwrap(), false)
    }

    #[test]
    fn parse_cases() {
        // mihomo：域名在 host，chains 叶子在前
        let m = list(
            r#"{"connections":[{"id":"a","upload":1,"download":2,
          "start":"2026-12-23T10:53:17.962235+08:00","chains":["香港 naive","PROXY","流媒体"],
          "rule":"DomainSuffix","rulePayload":"youtube.com",
          "metadata":{"network":"tcp","host":"www.youtube.com","destinationIP":"1.2.3.4","destinationPort":"443"}}]}"#,
        );
        assert_eq!(
            m,
            [Conn {
                id: "a".into(),
                host: "www.youtube.com:443".into(),
                chain: "流媒体 → PROXY → 香港 naive".into(),
                detail: "DomainSuffix youtube.com · TCP".into(),
                udp: false,
                exit: "香港 naive".into(),
                up: 1,
                down: 2,
                start: Some(1797994397),
                key: Key {
                    domain: "www.youtube.com".into(),
                    ip: String::new(),
                    process: String::new(),
                },
            }]
        );
        // 目标是 IP 时 host 为空；IPv6 要加方括号；sing-box 的规则带动作，和线路重复，去掉
        let s = list(
            r#"{"connections":[{"id":"b","chains":["direct"],"rule":"ip_cidr=::1/128 => route(direct)",
          "metadata":{"network":"udp","host":"","destinationIP":"::1","destinationPort":"53"}},
          {"id":"c","chains":[],"rule":"Match","rulePayload":"","metadata":{"destinationIP":"10.0.0.1","destinationPort":80}},
          {"no":"id"}]}"#,
        );
        assert_eq!(
            s.iter()
                .map(|c| (
                    c.host.as_str(),
                    c.chain.as_str(),
                    c.detail.as_str(),
                    c.start
                ))
                .collect::<Vec<_>>(),
            [
                ("[::1]:53", "direct", "ip_cidr=::1/128 · UDP", None),
                ("10.0.0.1:80", "", "Match", None),
            ]
        );
        assert_eq!(
            s.iter().map(|c| (c.udp, &*c.exit)).collect::<Vec<_>>(),
            [(true, "direct"), (false, "")]
        );
        // 内核给小写，大写也认
        let upper = list(r#"{"connections":[{"id":"x","metadata":{"network":"UDP"}}]}"#);
        assert!(upper[0].udp);
        // 没有连接：mihomo 给 null，sing-box 给空数组
        for empty in [r#"{"connections":null}"#, r#"{"connections":[]}"#, "{}"] {
            assert!(list(empty).is_empty(), "{empty}");
        }
    }

    /// 两个内核都是这两个字段。认不出就当不知道，不能说成 0
    #[test]
    fn totals_cases() {
        for (json, want) in [
            (r#"{"downloadTotal":7,"uploadTotal":3}"#, Some((3, 7))),
            (r#"{"downloadTotal":0,"uploadTotal":0}"#, Some((0, 0))),
            (r#"{"downloadTotal":7}"#, None),
            (r#"{"downloadTotal":-1,"uploadTotal":3}"#, None),
            ("{}", None),
        ] {
            assert_eq!(totals(&serde_json::from_str(json).unwrap()), want, "{json}");
        }
    }

    /// 实测（mihomo 1.19.35）：嗅探出来的域名在 `sniffHost`，规则按它匹配，这时原来的 IP 也匹配得到；
    /// 按域名连的，`destinationIP` 是后面的规则解析出来的，最前面的 IP 规则匹配不到，不给
    #[test]
    fn rule_key_cases() {
        for (meta, domain, ip) in [
            (
                r#""host":"a.example","destinationIP":"1.2.3.4""#,
                "a.example",
                "",
            ),
            (
                r#""host":"","sniffHost":"s.example","destinationIP":"1.2.3.4""#,
                "s.example",
                "1.2.3.4",
            ),
            (
                r#""host":"a.example","sniffHost":"s.example","destinationIP":"1.2.3.4""#,
                "s.example",
                "",
            ),
            (
                r#""host":"a.example","sniffHost":"","destinationIP":"198.18.0.9""#,
                "a.example",
                "",
            ),
            (r#""host":"","destinationIP":"1.2.3.4""#, "", "1.2.3.4"),
            (
                r#""host":"","destinationIP":"2001:db8::1""#,
                "",
                "2001:db8::1",
            ),
            // 有的入站把 IP 也写在 host 里
            (r#""host":"1.2.3.4","destinationIP":"""#, "", "1.2.3.4"),
            // 临时编的地址、写不进规则的域名：不给
            (
                r#""host":"","sniffHost":"s.example","destinationIP":"198.18.0.9""#,
                "s.example",
                "",
            ),
            (r#""host":"","destinationIP":"198.18.0.9""#, "", ""),
            (r#""host":"a,b","destinationIP":"1.2.3.4""#, "", ""),
            (r#""host":"""#, "", ""),
        ] {
            let c = list(&format!(
                r#"{{"connections":[{{"id":"x","metadata":{{{meta}}}}}]}}"#
            ));
            let key = &c[0].key;
            assert_eq!((&*key.domain, &*key.ip), (domain, ip), "{meta}");
        }
        // 程序名和域名各认各的；只剩程序名也能加规则
        for (meta, domain, process) in [
            (
                r#""host":"a.example","process":"curl""#,
                "a.example",
                "curl",
            ),
            (
                r#""host":"","destinationIP":"198.18.0.9","processPath":"/usr/bin/curl (me)""#,
                "",
                "curl",
            ),
            // 写不进规则的名字不给
            (r#""host":"a.example","process":"a,b""#, "a.example", ""),
        ] {
            let c = list(&format!(
                r#"{{"connections":[{{"id":"x","metadata":{{{meta}}}}}]}}"#
            ));
            let key = &c[0].key;
            assert_eq!((&*key.domain, &*key.process), (domain, process), "{meta}");
            assert_ne!(*key, Key::default(), "{meta}");
        }
    }

    /// 兼容模式下中转自己的连接不给“此程序”：我们插的直连规则排在覆写前面，加了也不会命中
    #[test]
    fn the_relay_is_not_offered_as_a_program() {
        let exe = Flavor::SingBox.exe();
        for (relay, program, want) in [
            (true, exe, ""),
            (true, "curl", "curl"),
            // 没有中转时它就是用户自己在跑的一个程序
            (false, exe, exe),
        ] {
            let v = serde_json::json!({"connections": [
                {"id": "x", "metadata": {"host": "a.example", "process": program}}
            ]});
            let c = &parse(&v, relay)[0];
            assert_eq!(
                (&*c.key.domain, &*c.key.process),
                ("a.example", want),
                "{relay} {program}"
            );
            assert!(c.detail.starts_with(program), "{}", c.detail);
        }
    }

    /// mihomo 直接给名字；sing-box 只有路径，后面可能跟着用户名，查不到时只有用户编号
    #[test]
    fn process_name_cases() {
        for (meta, want) in [
            (r#"{"process":"Safari"}"#, "Safari"),
            (
                r#"{"process":"Chrome Helper (GPU)","processPath":"/a/Chrome Helper (GPU)"}"#,
                "Chrome Helper (GPU)",
            ),
            (
                r#"{"processPath":"/Applications/A b.app/Contents/MacOS/A b (me)"}"#,
                "A b",
            ),
            (
                r#"{"processPath":"C:\\Program Files (x86)\\x\\a.exe"}"#,
                "a.exe",
            ),
            // Linux 上程序升级后还在跑
            (r#"{"process":"firefox (deleted)"}"#, "firefox"),
            (
                r#"{"processPath":"/usr/lib/firefox/firefox (deleted) (me)"}"#,
                "firefox",
            ),
            (r#"{"processPath":"501"}"#, ""),
            (r#"{"process":"","processPath":""}"#, ""),
            ("{}", ""),
        ] {
            let meta: Value = serde_json::from_str(meta).unwrap();
            assert_eq!(process_name(&meta), want, "{meta}");
        }
        // 写在那一行上，连接页能按它筛
        let c = list(
            r#"{"connections":[{"id":"x","rule":"DOMAIN","rulePayload":"a",
          "metadata":{"process":"Safari","network":"tcp"}}]}"#,
        );
        assert_eq!(c[0].detail, "Safari · DOMAIN a · TCP");
        assert!(c[0].matches("safari"));
        // 程序名里的换行不能把那一行撑开；规则用的值不动，带换行的本来就写不进规则
        let c = list(r#"{"connections":[{"id":"x","metadata":{"process":"a\nb\u2028c"}}]}"#);
        assert_eq!(c[0].detail, "a b c");
        assert_eq!(c[0].key.process, "");
    }

    #[test]
    fn unix_secs_cases() {
        for (s, want) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("2026-12-23T02:53:17Z", Some(1797994397)),
            ("2026-12-23T10:53:17.962235+08:00", Some(1797994397)),
            ("2026-12-22T21:23:17-05:30", Some(1797994397)),
            ("2028-02-29T00:00:00Z", Some(1835395200)), // 闰日
            ("0001-01-01T00:00:00Z", None),             // 集从没更新成功过时给的
            ("", None),
            ("2026-12-23", None),
            ("2026-12-23T02:53:17", None), // 没有时区
            ("2026-13-23T02:53:17Z", None),
            ("中文中文中文中文中文中文中文", None),
        ] {
            assert_eq!(unix_secs(s), want, "{s}");
        }
    }

    fn conn(id: &str, up: u64, down: u64, start: u64) -> Conn {
        Conn {
            id: id.into(),
            host: format!("{id}.example:443"),
            chain: "PROXY → hk".into(),
            detail: "Match · TCP".into(),
            udp: false,
            exit: "hk".into(),
            up,
            down,
            start: Some(start),
            key: Key::default(),
        }
    }

    #[test]
    fn book_tracks_speed_and_closed() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut b = Book::default();
        // 内核给的顺序不定，新的排前面
        b.update(
            vec![conn("b", 0, 0, 20), conn("a", 10, 100, 10)],
            at(0),
            100,
        );
        let ids = |v: &[Entry]| v.iter().map(|e| e.conn.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&b.active), ["b", "a"]);
        assert_eq!((b.active[1].up_speed, b.active[1].down_speed), (0, 0));
        let seen = b.seq();

        b.update(
            vec![conn("a", 30, 500, 10), conn("c", 0, 0, 30)],
            at(2),
            102,
        );
        assert_eq!(ids(&b.active), ["c", "a"]);
        assert_eq!((b.active[1].up_speed, b.active[1].down_speed), (10, 200));
        assert_eq!(
            ids(&b.closed.clone().into_iter().collect::<Vec<_>>()),
            ["b"]
        );
        assert_eq!(b.closed[0].ended, Some(102));
        // 暂停之后新出现和新关闭的都算“新增”
        assert!(b.active[0].seq >= seen && b.closed[0].seq >= seen);
        assert!(b.active[1].seq < seen);

        b.update(vec![], at(3), 103);
        assert!(b.active.is_empty());
        assert_eq!(
            ids(&b.closed.clone().into_iter().collect::<Vec<_>>()),
            ["c", "a", "b"]
        );
        let many = (0..KEEP_CLOSED as u64 + 5)
            .map(|i| conn(&i.to_string(), 0, 0, i))
            .collect();
        b.update(many, at(4), 104);
        b.update(vec![], at(5), 105);
        assert_eq!(b.closed.len(), KEEP_CLOSED);
        assert_eq!(b.closed[0].conn.id, (KEEP_CLOSED + 4).to_string());
        b.clear_closed();
        assert!(b.closed.is_empty());
    }

    /// 定住顺序时行不能挪：指着的那个 × 换成别的连接就断错了
    #[test]
    fn held_rows_keep_their_places() {
        let entry = |id: &str, down: u64, ended: Option<u64>| Entry {
            conn: conn(id, 0, down, 1),
            up_speed: 7,
            down_speed: 7,
            seq: 0,
            ended,
        };
        let mut shown = vec![
            entry("b", 1, None),
            entry("a", 1, None),
            entry("evicted", 1, None),
        ];
        // 之后：a 涨了流量，b 关了，来了 c，evicted 关掉后已被挤出两张表
        let active = vec![entry("c", 9, None), entry("a", 5, None)];
        let closed = VecDeque::from([entry("b", 3, Some(100))]);
        refresh(&mut shown, &active, &closed, 200);
        let got: Vec<_> = shown
            .iter()
            .map(|e| (e.conn.id.as_str(), e.conn.down, e.ended, e.down_speed))
            .collect();
        assert_eq!(
            got,
            [
                ("b", 3, Some(100), 7),
                ("a", 5, None, 7),
                ("evicted", 1, Some(200), 0),
            ]
        );
    }

    #[test]
    fn rows_closed_by_hand_stay_in_a_paused_list() {
        let entry = |id: &str| Entry {
            conn: conn(id, 0, 1, 1),
            up_speed: 7,
            down_speed: 7,
            seq: 0,
            ended: None,
        };
        let mut shown = vec![entry("a"), entry("b")];
        close_rows(&mut shown, &["a".to_string()], 200);
        let got: Vec<_> = shown.iter().map(|e| (e.ended, e.down_speed)).collect();
        assert_eq!(got, [(Some(200), 0), (None, 7)]);
    }

    #[test]
    fn filter_matches_host_chain_and_rule() {
        let c = conn("Git", 0, 0, 0);
        for (needle, want) in [
            ("", true),
            ("git", true),
            (":443", true),
            ("proxy → hk", true),
            ("match", true),
            ("udp", false),
        ] {
            assert_eq!(c.matches(needle), want, "{needle}");
        }
    }

    /// 协议、出口、搜索词几样一起起作用
    #[test]
    fn filters_work_together() {
        let list = [
            ("a", false, "香港", "PROXY → 自动 → 香港"),
            ("b", true, "direct", "direct"),
            ("c", false, "COMPATIBLE", "PROXY → COMPATIBLE"),
            ("d", true, "日本", "PROXY → 日本"),
        ]
        .map(|(id, udp, exit, chain)| Conn {
            udp,
            exit: exit.into(),
            chain: chain.into(),
            ..conn(id, 0, 0, 0)
        });
        let direct: HashSet<String> = ["DIRECT", "direct", "COMPATIBLE"].map(String::from).into();
        let direct = || Exit::Direct(&direct);
        for (needle, udp, exit, want) in [
            ("", None, Exit::Any, "abcd"),
            ("", Some(true), Exit::Any, "bd"),
            ("", Some(false), Exit::Any, "ac"),
            ("", None, direct(), "bc"),
            ("", None, Exit::Node("香港"), "a"),
            // 按节点，不按经过的组
            ("", None, Exit::Node("自动"), ""),
            ("b.example", None, Exit::Any, "b"),
            ("", Some(true), direct(), "b"),
            ("d.", Some(true), Exit::Node("日本"), "d"),
            ("", Some(false), Exit::Node("日本"), ""),
            ("a.", None, direct(), ""),
        ] {
            let filter = Filter { needle, udp, exit };
            let shown: String = list
                .iter()
                .filter(|c| filter.shows(c))
                .map(|c| &*c.id)
                .collect();
            assert_eq!(shown, want, "{needle} {udp:?}");
        }
        assert!(list.iter().all(|c| Filter::default().shows(c)));
    }

    #[test]
    fn row_text_for_active_and_closed() {
        let mut e = Entry {
            conn: conn("a", 2 << 20, 186 << 20, 1000),
            up_speed: 48 << 10,
            down_speed: 0,
            seq: 0,
            ended: None,
        };
        let r = e.text(1180);
        assert_eq!(
            (
                r.top.as_str(),
                r.down.as_str(),
                r.up.as_str(),
                r.bottom.as_str()
            ),
            ("", "0 B/s", "48 KB/s", "186 MB / 2.0 MB · 3 分钟")
        );
        e.ended = Some(1022);
        let r = e.text(9999);
        assert_eq!(
            (
                r.top.as_str(),
                r.down.as_str(),
                r.up.as_str(),
                r.bottom.as_str()
            ),
            ("186 MB / 2.0 MB", "", "", "持续 22 秒")
        );
        // 内核没给开始时间：不写时长
        e.conn.start = None;
        assert_eq!(e.text(0).bottom, "");
    }

    #[test]
    fn size_and_duration_cases() {
        for (n, want) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1 KB"),
            ((1 << 20) - 1, "1023 KB"),
            (1 << 20, "1.0 MB"),
            (10 << 20, "10 MB"),
            (3 << 29, "1.5 GB"),
        ] {
            assert_eq!(size(n), want, "{n}");
        }
        for (s, want) in [
            (0, "0 秒"),
            (59, "59 秒"),
            (60, "1 分钟"),
            (3599, "59 分钟"),
            (3600, "1 小时"),
            (90000, "25 小时"),
        ] {
            assert_eq!(duration(s), want, "{s}");
        }
    }
}
