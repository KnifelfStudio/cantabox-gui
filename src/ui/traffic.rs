//! 流量曲线：最近 60 个样本（约 60 秒），只在窗口里存，关窗即清。
use std::collections::VecDeque;

pub const KEEP: usize = 60;
/// 曲线的视框，对应 `home.slint` 里 `Path` 的 `viewbox-*`
const W: f32 = 600.0;
const H: f32 = 150.0;

/// (上传, 下载)，字节每秒
#[derive(Default)]
pub struct Samples(VecDeque<(u64, u64)>);

pub fn parse(line: &str) -> Option<(u64, u64)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    Some((v["up"].as_u64()?, v["down"].as_u64()?))
}

pub fn speed(b: u64) -> (String, &'static str) {
    match b {
        0..1024 => (b.to_string(), "B/s"),
        1024..1048576 => ((b / 1024).to_string(), "KB/s"),
        _ => (format!("{:.1}", b as f64 / 1048576.0), "MB/s"),
    }
}

/// 纵轴刻度的文字
pub fn axis_label(b: u64) -> String {
    let (value, unit) = speed(b);
    format!("{} {unit}", value.trim_end_matches(".0"))
}

impl Samples {
    pub fn push(&mut self, up: u64, down: u64) {
        if self.0.len() == KEEP {
            self.0.pop_front();
        }
        self.0.push_back((up, down));
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// 纵轴上限：最大值向上凑到 1/2/4/5×10ⁿ（KB 或 MB），最低 10 KB/s
    pub fn ceiling(&self) -> u64 {
        let max = self.0.iter().map(|&(u, d)| u.max(d)).max().unwrap_or(0);
        let unit: u64 = if max > 1000 << 10 { 1 << 20 } else { 1 << 10 };
        let n = max.div_ceil(unit).max(if unit == 1 << 10 { 10 } else { 1 });
        let mut base = 1;
        loop {
            if let Some(m) = [1, 2, 4, 5].iter().map(|m| m * base).find(|m| *m >= n) {
                return m * unit;
            }
            base *= 10;
        }
    }

    /// (下载线, 下载面积, 上传线)，最新的样本贴右边
    pub fn paths(&self, ceiling: u64) -> (String, String, String) {
        let n = self.0.len();
        if n < 2 {
            return Default::default();
        }
        let x = |i: usize| W - (n - 1 - i) as f32 * W / (KEEP - 1) as f32;
        let line = |pick: fn(&(u64, u64)) -> u64| {
            let points: Vec<String> = self
                .0
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let y = H - pick(s) as f32 / ceiling as f32 * H;
                    format!("{:.1} {y:.1}", x(i))
                })
                .collect();
            format!("M {}", points.join(" L "))
        };
        let down = line(|s| s.1);
        let area = format!("{down} L {:.1} {H:.1} L {:.1} {H:.1} Z", x(n - 1), x(0));
        (down, area, line(|s| s.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cases() {
        // mihomo 多两个累计字段，sing-box 只有两项
        assert_eq!(
            parse(r#"{"up":1,"down":2,"upTotal":3,"downTotal":4}"#),
            Some((1, 2))
        );
        assert_eq!(parse(r#"{"up":1,"down":2}"#), Some((1, 2)));
        assert_eq!(parse("not json"), None);
        assert_eq!(parse(r#"{"up":1}"#), None);
    }

    #[test]
    fn ceiling_cases() {
        for (max, want) in [
            (0, 10 << 10),
            (10 << 10, 10 << 10),
            ((10 << 10) + 1, 20 << 10),
            (300 << 10, 400 << 10),
            (1000 << 10, 1000 << 10),
            ((1000 << 10) + 1, 1 << 20),
            (2_500_000, 4 << 20),
        ] {
            let mut s = Samples::default();
            s.push(0, max);
            assert_eq!(s.ceiling(), want, "{max}");
        }
    }

    #[test]
    fn paths_put_newest_at_the_right() {
        let mut s = Samples::default();
        assert_eq!(s.paths(100), Default::default());
        s.push(0, 0);
        assert_eq!(s.paths(100), Default::default()); // 一个点画不出线
        s.push(50, 100);
        let (down, area, up) = s.paths(100);
        assert_eq!(down, "M 589.8 150.0 L 600.0 0.0");
        assert_eq!(
            area,
            "M 589.8 150.0 L 600.0 0.0 L 600.0 150.0 L 589.8 150.0 Z"
        );
        assert_eq!(up, "M 589.8 150.0 L 600.0 75.0");
        for _ in 0..100 {
            s.push(1, 1);
        }
        let down = s.paths(100).0;
        assert!(down.starts_with("M 0.0 "), "{down}");
        assert_eq!(down.matches(" L ").count(), KEEP - 1);
        s.clear();
        assert_eq!(s.paths(100), Default::default());
    }

    #[test]
    fn axis_labels_drop_the_trailing_zero() {
        for (b, want) in [
            (10 << 10, "10 KB/s"),
            (4 << 20, "4 MB/s"),
            (5 << 19, "2.5 MB/s"),
        ] {
            assert_eq!(axis_label(b), want, "{b}");
        }
    }

    #[test]
    fn speed_units() {
        for (b, value, unit) in [
            (0, "0", "B/s"),
            (1023, "1023", "B/s"),
            (1024, "1", "KB/s"),
            ((1 << 20) - 1, "1023", "KB/s"),
            (1 << 20, "1.0", "MB/s"),
            (2_516_582, "2.4", "MB/s"),
        ] {
            assert_eq!(speed(b), (value.to_string(), unit), "{b}");
        }
    }
}
