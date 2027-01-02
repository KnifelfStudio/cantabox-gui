//! 二级页的“后退”：鼠标侧键、触控板双指右滑。
use std::time::{Duration, Instant};

/// 隔这么久没动就算另一次手势。手指离开后的惯性紧跟着来，仍算同一次：一次滑动只退一步
const GAP: Duration = Duration::from_millis(250);
/// 滑够这么远才算，逻辑像素
const FAR: f64 = 80.;

/// 双指右滑。winit 不给这个手势，从滚动事件里认
#[derive(Default)]
pub struct Swipe {
    sum: (f64, f64),
    last: Option<Instant>,
    done: bool,
}

impl Swipe {
    /// 手指往右是正的。认出来的那一下给 true
    pub fn feed(&mut self, (dx, dy): (f64, f64), now: Instant) -> bool {
        if self
            .last
            .replace(now)
            .is_none_or(|t| now.saturating_duration_since(t) > GAP)
        {
            (self.sum, self.done) = ((0., 0.), false);
        }
        self.sum = (self.sum.0 + dx, self.sum.1 + dy.abs());
        // 正在竖着滚、带点歪的不算
        if self.done || self.sum.0 < FAR || self.sum.0 < 3. * self.sum.1 {
            return false;
        }
        self.done = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swipe_cases() {
        // 一串（毫秒，dx，dy），应当认出几次
        type Case = (&'static str, &'static [(u64, f64, f64)], usize);
        let cases: [Case; 7] = [
            (
                "慢慢往右够 80",
                &[(0, 30., 0.), (100, 30., 1.), (200, 20., 0.)],
                1,
            ),
            ("不到 80", &[(0, 40., 0.), (16, 39., 0.)], 0),
            ("往左", &[(0, -50., 0.), (16, -60., 0.)], 0),
            (
                "竖着滚带一点横",
                &[(0, 30., 100.), (16, 30., -100.), (32, 30., 100.)],
                0,
            ),
            // 惯性拖得比 `GAP` 长，一下紧跟一下，还是同一次
            (
                "右滑后惯性又给 300",
                &[
                    (0, 90., 0.),
                    (200, 100., 0.),
                    (400, 100., 0.),
                    (600, 100., 0.),
                ],
                1,
            ),
            ("隔 300 毫秒再滑一次", &[(0, 90., 0.), (300, 90., 0.)], 2),
            (
                "两段各 50，中间停 300 毫秒",
                &[(0, 50., 0.), (300, 50., 0.)],
                0,
            ),
        ];
        let start = Instant::now();
        for (what, events, want) in cases {
            let mut swipe = Swipe::default();
            let got = events
                .iter()
                .filter(|(ms, dx, dy)| swipe.feed((*dx, *dy), start + Duration::from_millis(*ms)))
                .count();
            assert_eq!(got, want, "{what}");
        }
    }
}
