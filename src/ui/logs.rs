//! 日志页：内核日志行的级别归并、脱敏、环形缓冲与复制。纯函数。
use std::collections::VecDeque;

/// 最多留这么多行
pub const KEEP: usize = 1000;
/// 单行上限：个别报错会带上整段应答
const MAX_BYTES: usize = 2000;

pub const DEBUG: u8 = 0;
pub const INFO: u8 = 1;
pub const WARN: u8 = 2;
pub const ERROR: u8 = 3;

pub fn level_name(level: u8) -> &'static str {
    match level.min(ERROR) {
        DEBUG => tr!("调试", "Debug"),
        INFO => tr!("信息", "Info"),
        WARN => tr!("警告", "Warn"),
        _ => tr!("错误", "Error"),
    }
}

/// 内核 `/logs` 的一行 → (级别, 正文)。sing-box 的级别名比 mihomo 多几个，归成同样四档
pub fn parse(line: &str) -> Option<(u8, String)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let level = match v["type"].as_str()? {
        "trace" | "debug" => DEBUG,
        "warn" | "warning" => WARN,
        "error" | "fatal" | "panic" => ERROR,
        _ => INFO,
    };
    Some((level, v["payload"].as_str()?.into()))
}

/// `http(s)://` 网址只留到域名：路径、查询、用户名密码换成 `…`。订阅地址里这几处就是密码
pub fn redact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        rest = tail;
        let scheme = head[..i].to_ascii_lowercase();
        if !(scheme.ends_with("http") || scheme.ends_with("https")) {
            continue;
        }
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
            .unwrap_or(tail.len());
        // 网址后面跟着的标点不算网址
        let url = tail[..end].trim_end_matches([')', ']', ',', '.', ':', ';']);
        let (auth, path) = url.split_at(url.find(['/', '?', '#']).unwrap_or(url.len()));
        match auth.rsplit_once('@') {
            Some((_, host)) => {
                out.push_str("…@");
                out.push_str(host);
            }
            None => out.push_str(auth),
        }
        // 只有一个 `/` 时没有可藏的
        out.push_str(if path.len() > 1 { "/…" } else { path });
        rest = &tail[url.len()..];
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub seq: u64,
    /// 窗口收到的本地时间：内核接口不带时间戳
    pub time: String,
    pub level: u8,
    /// 哪个内核；没有中转时不区分，为空
    pub source: &'static str,
    pub text: String,
}

impl Line {
    /// `needle` 要先转成小写
    pub fn matches(&self, min: u8, needle: &str) -> bool {
        self.level >= min
            && (needle.is_empty()
                || self.text.to_lowercase().contains(needle)
                || self.source.contains(needle))
    }
}

#[derive(Default)]
pub struct Book {
    /// 早的在前
    pub lines: VecDeque<Line>,
    next_seq: u64,
}

impl Book {
    /// 脱敏和截断在进缓冲时做，之后显示和复制拿到的都是处理过的
    pub fn push(&mut self, time: String, level: u8, source: &'static str, text: &str) {
        let mut text = redact(text);
        if text.len() > MAX_BYTES {
            let mut end = MAX_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push('…');
        }
        if self.lines.len() == KEEP {
            self.lines.pop_front();
        }
        self.lines.push_back(Line {
            seq: self.next_seq,
            time,
            level,
            source,
            text,
        });
        self.next_seq += 1;
    }

    /// 下一个序号：暂停时记下它
    pub fn seq(&self) -> u64 {
        self.next_seq
    }

    pub fn clear(&mut self) {
        self.lines.clear();
    }
}

/// `shown` 是界面上的顺序（新的在前）；复制出去按时间从早到晚
pub fn copy_text(shown: &[&Line], with_source: bool) -> String {
    shown
        .iter()
        .rev()
        .map(|l| {
            let source = if with_source && !l.source.is_empty() {
                format!("{} ", l.source)
            } else {
                String::new()
            };
            format!("{} {} {source}{}", l.time, level_name(l.level), l.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_merges_levels() {
        for (kind, want) in [
            ("trace", DEBUG),
            ("debug", DEBUG),
            ("info", INFO),
            ("warn", WARN),
            ("warning", WARN),
            ("error", ERROR),
            ("fatal", ERROR),
            ("panic", ERROR),
            ("新级别", INFO),
        ] {
            let line = serde_json::json!({ "type": kind, "payload": "x" }).to_string();
            assert_eq!(parse(&line), Some((want, "x".into())), "{kind}");
        }
        for bad in ["", "not json", "{}", r#"{"type":"info"}"#] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    /// 订阅地址等同密码（主设计 §8）：网址只留到域名
    #[test]
    fn redact_keeps_only_the_domain() {
        for (input, want) in [
            (
                "GET https://a.example/s/TOKEN?x=1 ok",
                "GET https://a.example/… ok",
            ),
            ("http://a.example?token=T", "http://a.example/…"),
            ("http://a.example#T", "http://a.example/…"),
            ("https://u:pw@a.example/x", "https://…@a.example/…"),
            (
                "https://a.example and https://a.example/",
                "https://a.example and https://a.example/",
            ),
            (
                r#"Get "https://a.example/T": EOF"#,
                r#"Get "https://a.example/…": EOF"#,
            ),
            ("(https://a.example/T), next", "(https://a.example/…), next"),
            ("http://[::1]:80/T", "http://[::1]:80/…"),
            ("HTTPS://a.example/T", "HTTPS://a.example/…"),
            (
                "1: http://a.example/1 2: https://b.example/2",
                "1: http://a.example/… 2: https://b.example/…",
            ),
            ("订阅https://a.example/T失败", "订阅https://a.example/…"),
            ("tcp://1.2.3.4:53/x 和 ://", "tcp://1.2.3.4:53/x 和 ://"),
        ] {
            assert_eq!(redact(input), want, "{input}");
        }
    }

    fn book(lines: &[(u8, &'static str, &str)]) -> Book {
        let mut b = Book::default();
        for (level, source, text) in lines {
            b.push("10:00:00".into(), *level, source, text);
        }
        b
    }

    #[test]
    fn book_redacts_truncates_and_caps() {
        let mut b = book(&[(INFO, "mihomo", "see https://a.example/TOKEN")]);
        assert_eq!(b.lines[0].text, "see https://a.example/…");
        // “中”占 3 字节，2000 落在字符中间：退到边界上
        b.push("t".into(), INFO, "", &"中".repeat(1000));
        assert_eq!(b.lines[1].text, format!("{}…", "中".repeat(666)));
        b.push("t".into(), INFO, "", &"a".repeat(MAX_BYTES));
        assert_eq!(b.lines[2].text.len(), MAX_BYTES);

        let mut b = Book::default();
        for i in 0..KEEP + 5 {
            b.push("t".into(), INFO, "", &i.to_string());
        }
        assert_eq!(b.lines.len(), KEEP);
        assert_eq!(b.lines[0].text, "5");
        assert_eq!(b.seq(), KEEP as u64 + 5);
        b.clear();
        assert!(b.lines.is_empty());
        // 清空不退序号，暂停时算“新增”要靠它
        assert_eq!(b.seq(), KEEP as u64 + 5);
    }

    #[test]
    fn filter_by_level_and_text() {
        let b = book(&[(WARN, "sing-box", "Dial Failed")]);
        for (min, needle, want) in [
            (DEBUG, "", true),
            (WARN, "", true),
            (ERROR, "", false),
            (INFO, "dial", true),
            (INFO, "sing-box", true),
            (INFO, "mihomo", false),
        ] {
            assert_eq!(b.lines[0].matches(min, needle), want, "{min} {needle}");
        }
    }

    #[test]
    fn copy_is_chronological() {
        let b = book(&[(INFO, "mihomo", "first"), (ERROR, "sing-box", "second")]);
        // 界面上新的在前；复制出去从早到晚
        let shown: Vec<&Line> = b.lines.iter().rev().collect();
        assert_eq!(
            copy_text(&shown, true),
            "10:00:00 信息 mihomo first\n10:00:00 错误 sing-box second"
        );
        assert_eq!(
            copy_text(&shown, false),
            "10:00:00 信息 first\n10:00:00 错误 second"
        );
        assert_eq!(copy_text(&[], true), "");
    }
}
