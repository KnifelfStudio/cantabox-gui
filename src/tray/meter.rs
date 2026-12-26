//! 托盘上的网速文字（7d 设计 §4）。

use crate::ui::traffic::speed;

/// 菜单栏上的写法，上下两行。字数恒定，配等宽字体（`macos::show_speed`）宽度就不跳：每秒变一次，跳起来很扎眼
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
    format!("↑{}\n↓{}", one(up), one(down))
}

/// `tip` 最长几个 UTF-16 单元
pub const TIP_MAX: usize = 28;

/// 悬停提示里的写法，也是两行
pub fn tip(up: u64, down: u64) -> String {
    let one = |b: u64| {
        let (value, unit) = speed(b.min(9999 << 20));
        format!("{value} {unit}")
    };
    format!("↑ {}\n↓ {}", one(up), one(down))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    /// 每秒变一次，哪一行的字数变了，菜单栏上左边的图标都会跟着挪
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
                let title = title(up, down);
                let lines: Vec<_> = title.lines().map(|l| l.chars().count()).collect();
                assert_eq!(lines, [6, 6], "{title:?}");
            }
        }
        for (up, down, want) in [
            (0, 0, "↑   0B\n↓   0B"),
            (340 << 10, 2 * MB + 400 * 1024, "↑ 340K\n↓ 2.4M"),
            (150 * MB, 1023, "↑ 150M\n↓1023B"),
            (u64::MAX, 99 * MB + 1000 * 1024, "↑9999M\n↓ 100M"),
        ] {
            assert_eq!(title(up, down), want);
        }
    }

    #[test]
    fn tip_fits_its_budget() {
        assert_eq!(
            tip(340 << 10, 2 * MB + 400 * 1024),
            "↑ 340 KB/s\n↓ 2.4 MB/s"
        );
        assert!(tip(u64::MAX, u64::MAX).encode_utf16().count() <= TIP_MAX);
    }
}
