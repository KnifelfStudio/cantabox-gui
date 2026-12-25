//! 托盘上的网速文字（7d 设计 §4）。

use crate::ui::traffic::speed;

/// 菜单栏上的写法。字数恒定，配等宽字体（`macos::mono_title`）宽度就不跳：每秒变一次，跳起来很扎眼
pub fn title(up: u64, down: u64) -> String {
    let one = |b: u64| {
        // ponytail: 超过 9999 MB/s 显示成 9999M，四位数放不下。真有这么快的网再换单位
        let (value, unit) = speed(b.min(9999 << 20));
        // 99.9M 之后去掉小数，不然多一位
        let value = match value.len() {
            0..=4 => value.as_str(),
            _ => value.split('.').next().unwrap_or(""),
        };
        format!("{value:>4}{}", &unit[..1])
    };
    format!("↓{} ↑{}", one(down), one(up))
}

/// `tip` 最长几个 UTF-16 单元
pub const TIP_MAX: usize = 28;

/// 悬停提示里的写法
pub fn tip(up: u64, down: u64) -> String {
    let one = |b: u64| {
        let (value, unit) = speed(b.min(9999 << 20));
        format!("{value} {unit}")
    };
    format!("↓ {} ↑ {}", one(down), one(up))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    /// 每秒变一次，字数变了菜单栏上左边的图标都会跟着挪
    #[test]
    fn title_keeps_its_width() {
        let steps = [
            0,
            9,
            1023,
            1024,
            1023 << 10,
            MB,
            99 * MB + 900 * 1024,
            99 * MB + 1000 * 1024, // 四舍五入到 100.0
            1023 * MB,
            10 << 30,
            u64::MAX,
        ];
        for up in steps {
            for down in steps {
                assert_eq!(title(up, down).chars().count(), 13, "{:?}", title(up, down));
            }
        }
        for (up, down, want) in [
            (0, 0, "↓   0B ↑   0B"),
            (340 << 10, 2 * MB + 400 * 1024, "↓ 2.4M ↑ 340K"),
            (150 * MB, 1023, "↓1023B ↑ 150M"),
            (u64::MAX, 99 * MB + 1000 * 1024, "↓ 100M ↑9999M"),
        ] {
            assert_eq!(title(up, down), want);
        }
    }

    #[test]
    fn tip_fits_its_budget() {
        assert_eq!(tip(340 << 10, 2 * MB + 400 * 1024), "↓ 2.4 MB/s ↑ 340 KB/s");
        assert!(tip(u64::MAX, u64::MAX).encode_utf16().count() <= TIP_MAX);
    }
}
