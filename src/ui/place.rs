//! 关窗就是进程退出，窗口的尺寸和位置要自己记着，下次照着开。
//! 存在 `window.json` 里，只有窗口进程读写：设置文件归托盘写，两边一起写会互相覆盖。

use crate::platform::LOGICAL_POSITION;
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use slint::winit_030::{WinitWindowAccessor, winit};
use std::path::{Path, PathBuf};

/// 和 `ui/window.slint` 里的 `min-width`、`min-height` 一样
const MIN: (f32, f32) = (760., 520.);
/// 标题栏至少露出这么大一块才拖得动：(宽, 高)
const GRIP: (f32, f32) = (100., 30.);

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
struct Place {
    /// 逻辑像素，不含标题栏
    width: f32,
    height: f32,
    /// 左上角。macOS 上是逻辑坐标，别处是物理坐标；Wayland 不让问，是空的
    at: Option<(f32, f32)>,
}

/// (左, 上, 宽, 高)，单位和 `Place::at` 一样
type Rect = (f32, f32, f32, f32);

fn path(dir: &Path) -> PathBuf {
    dir.join("window.json")
}

/// 没有、读不懂、比最小的还小，都当没有
fn load(dir: &Path) -> Option<Place> {
    let place: Place = serde_json::from_slice(&std::fs::read(path(dir)).ok()?).ok()?;
    (place.width >= MIN.0 && place.height >= MIN.1).then_some(place)
}

/// 换算成 `Place::at` 的单位要除以多少
fn unit(scale: f64) -> f32 {
    if LOGICAL_POSITION { scale as f32 } else { 1. }
}

/// 窗口现在的样子。最大化、最小化、全屏时不算：下次打开要的是平常的大小
// ponytail: 最大化着关的，下次打开是平常的大小；要照样最大化就再存一个标记
fn now(w: &crate::MainWindow) -> Option<Place> {
    let normal = |w: &winit::window::Window| {
        let odd = w.is_maximized() || w.is_minimized() == Some(true) || w.fullscreen().is_some();
        (!odd).then(|| {
            let unit = unit(w.scale_factor());
            // macOS 上建窗口时给的位置算内容区的左上角，标题栏在它上面；记外框的话每开一次就往上挪一个标题栏
            let at = if LOGICAL_POSITION {
                w.inner_position()
            } else {
                w.outer_position()
            };
            let at = at.ok()?;
            Some((at.x as f32 / unit, at.y as f32 / unit))
        })
    };
    // 离屏测试里没有 winit 的窗口
    let at = w.window().with_winit_window(normal).unwrap_or(Some(None))?;
    let size = w.window().size().to_logical(w.window().scale_factor());
    Some(Place {
        width: size.width,
        height: size.height,
        at,
    })
}

/// 变了才写。拖着的时候不管，由调用处隔几秒来一次，关窗时再来一次
pub(super) fn keep(w: &crate::MainWindow, dir: &Path) {
    let Some(now) = now(w) else { return };
    if load(dir) == Some(now) {
        return;
    }
    if let Ok(json) = serde_json::to_vec(&now) {
        // 记不下来只是下次不在原处，不值得打断人
        let _ = crate::store::write_private(&path(dir), &json);
    }
}

/// 显示窗口之前调。这时还问不到有哪些屏幕，位置对不对等 `check` 看
pub(super) fn restore(w: &crate::MainWindow, dir: &Path) {
    let Some(place) = load(dir) else { return };
    let window = w.window();
    window.set_size(slint::LogicalSize::new(place.width, place.height));
    match place.at {
        Some((x, y)) if LOGICAL_POSITION => window.set_position(slint::LogicalPosition::new(x, y)),
        Some((x, y)) => window.set_position(slint::PhysicalPosition::new(x as i32, y as i32)),
        None => {}
    }
}

/// 等系统的窗口建好就看一眼位置。事件循环刚起来时它还没有，用定时器等会落空
pub(super) fn check_when_shown(w: &crate::MainWindow) {
    let w = w.as_weak();
    let _ = slint::spawn_local(async move {
        let Some(w) = w.upgrade() else { return };
        // 拿到的窗口当场放掉：留着的话关窗关不掉
        let shown = w.window().winit_window().await.is_ok();
        if shown {
            check(&w);
        }
    });
}

/// 上次的屏幕可能拔掉了，落在外面的挪回来
fn check(w: &crate::MainWindow) {
    let moved = w.window().with_winit_window(|w| {
        let rect =
            |at: winit::dpi::PhysicalPosition<i32>, size: winit::dpi::PhysicalSize<u32>, scale| {
                let unit = unit(scale);
                let [x, y] = [at.x, at.y].map(|v| v as f32 / unit);
                let [width, height] = [size.width, size.height].map(|v| v as f32 / unit);
                (x, y, width, height)
            };
        let screen =
            |m: winit::monitor::MonitorHandle| rect(m.position(), m.size(), m.scale_factor());
        // 主屏在最前：要挪就挪到它上面
        let screens = w
            .primary_monitor()
            .into_iter()
            .chain(w.available_monitors());
        let screens: Vec<Rect> = screens.map(screen).collect();
        let here = rect(w.outer_position().ok()?, w.outer_size(), w.scale_factor());
        let frame = w.outer_size().height as f32 - w.inner_size().height as f32;
        let frame = frame / unit(w.scale_factor());
        fit(here, &screens).map(|(x, y, width, height)| (x, y, width, height - frame))
    });
    let Some(Some((x, y, width, height))) = moved else {
        return;
    };
    let window = w.window();
    if LOGICAL_POSITION {
        window.set_size(slint::LogicalSize::new(width, height));
        window.set_position(slint::LogicalPosition::new(x, y));
    } else {
        window.set_size(slint::PhysicalSize::new(width as u32, height as u32));
        window.set_position(slint::PhysicalPosition::new(x as i32, y as i32));
    }
}

/// 标题栏露在哪个屏幕上就留在哪；比屏幕还大的缩到屏幕那么大；哪个屏幕都够不着的放到第一个的中间。
/// 不用动的是空
fn fit((x, y, width, height): Rect, screens: &[Rect]) -> Option<Rect> {
    let reachable = |s: &&Rect| {
        let across = (x + width).min(s.0 + s.2) - x.max(s.0);
        across >= GRIP.0 && y >= s.1 && y + GRIP.1 <= s.1 + s.3
    };
    let home = screens.iter().find(reachable);
    let screen = home.or(screens.first())?;
    let (w, h) = (width.min(screen.2), height.min(screen.3));
    match home {
        Some(_) if (w, h) == (width, height) => None,
        Some(_) => Some((x, y, w, h)),
        None => Some((
            screen.0 + (screen.2 - w) / 2.,
            screen.1 + (screen.3 - h) / 2.,
            w,
            h,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::on_screen;

    /// 关了再开还是那么大；没存过、文件坏了、小得离谱，就用平常的大小
    #[test]
    fn the_window_opens_as_it_was_left() {
        on_screen(|s| {
            let dir = tempfile::tempdir().unwrap();
            let size = || {
                let size = s.w.window().size();
                (size.width, size.height)
            };
            let set = |w, h| s.w.window().set_size(slint::PhysicalSize::new(w, h));
            set(1100, 700);
            keep(&s.w, dir.path());
            set(800, 600);
            restore(&s.w, dir.path());
            assert_eq!(size(), (1100, 700));

            set(800, 600);
            for bad in [
                "",
                "{}",
                r#"{"width":10,"height":10}"#,
                r#"{"width":null,"height":700}"#,
            ] {
                std::fs::write(path(dir.path()), bad).unwrap();
                restore(&s.w, dir.path());
                assert_eq!(size(), (800, 600), "{bad}");
            }
        });
    }

    #[test]
    fn a_window_stays_within_reach() {
        let laptop = (0., 0., 1440., 900.);
        let right = (1440., -200., 2560., 1440.);
        for (window, screens, want) in [
            ((100., 100., 920., 650.), &[laptop][..], None),
            // 标题栏正好露出够拖的一块；少一点就不行
            ((1340., 100., 920., 650.), &[laptop], None),
            (
                (1341., 100., 920., 650.),
                &[laptop],
                Some((260., 125., 920., 650.)),
            ),
            // 原来在右边的屏幕上
            ((2000., 100., 920., 650.), &[laptop, right], None),
            (
                (2000., 100., 920., 650.),
                &[laptop],
                Some((260., 125., 920., 650.)),
            ),
            // 标题栏在屏幕上边外面、下边外面
            (
                (100., -40., 920., 650.),
                &[laptop],
                Some((260., 125., 920., 650.)),
            ),
            (
                (100., 880., 920., 650.),
                &[laptop],
                Some((260., 125., 920., 650.)),
            ),
            // 大屏幕上拉大的
            (
                (0., 0., 2000., 1200.),
                &[laptop],
                Some((0., 0., 1440., 900.)),
            ),
            (
                (3000., 0., 2000., 1200.),
                &[laptop],
                Some((0., 0., 1440., 900.)),
            ),
            // 问不出有哪些屏幕
            ((3000., 0., 920., 650.), &[], None),
        ] {
            assert_eq!(fit(window, screens), want, "{window:?} {screens:?}");
        }
    }
}
