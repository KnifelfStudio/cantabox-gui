//! 界面要用的判断，全是纯函数：`.slint` 只管画，结论在这里得出。

fn gb(n: u64) -> String {
    format!("{:.1} GB", n as f64 / (1u64 << 30) as f64)
}

/// 秒 → `YYYY-MM-DD`（UTC）。不为一个日期格式引入日期库。
fn ymd(secs: u64) -> String {
    let z = (secs / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + i64::from(m <= 2))
}

pub fn format_usage(used: Option<u64>, total: Option<u64>, expire: Option<u64>) -> String {
    let mut parts = Vec::new();
    match (used, total) {
        (Some(u), Some(t)) => parts.push(format!("{} / {}", gb(u), gb(t))),
        (None, Some(t)) => parts.push(format!("总量 {}", gb(t))),
        (Some(u), None) => parts.push(format!("已用 {}", gb(u))),
        _ => {}
    }
    if let Some(e) = expire.filter(|e| *e > 0) {
        parts.push(format!("到期 {}", ymd(e)));
    }
    parts.join(" · ")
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

/// 订阅上次更新时间的说法；0 = 没更新过
pub fn relative_time(updated_at: u64, now: u64) -> String {
    if updated_at == 0 {
        return String::new();
    }
    match now.saturating_sub(updated_at) {
        0..60 => "刚刚更新".into(),
        d @ 60..3600 => format!("{} 分钟前更新", d / 60),
        d @ 3600..86400 => format!("{} 小时前更新", d / 3600),
        d => format!("{} 天前更新", d / 86400),
    }
}

/// 用量条长度（0–1）；没有总量时 -1，界面不画条
pub fn used_ratio(used: Option<u64>, total: Option<u64>) -> f32 {
    match total {
        Some(t) if t > 0 => (used.unwrap_or(0) as f64 / t as f64).min(1.0) as f32,
        _ => -1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_formatting() {
        assert_eq!(
            format_usage(Some(3 << 29), Some(100 << 30), Some(1798761600)),
            "1.5 GB / 100.0 GB · 到期 2027-01-01"
        );
        assert_eq!(format_usage(None, Some(1 << 30), None), "总量 1.0 GB");
        assert_eq!(format_usage(None, None, None), "");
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
