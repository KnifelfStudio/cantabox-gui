use slint::ComponentHandle;
use std::error::Error;
use std::time::Duration;


fn curve_path(points: &[f32]) -> String {
    let mut s = String::new();
    for (i, y) in points.iter().enumerate() {
        s += &format!("{} {i} {y} ", if i == 0 { "M" } else { "L" });
    }
    s
}

/// 窗口进程：关窗后事件循环退出，进程随之退出。
pub fn run() -> Result<(), Box<dyn Error>> {
    // 软件渲染比 femtovg 省约 70 MB（见 docs/superpowers/phase1/report.md）；SLINT_BACKEND 可覆盖
    if std::env::var_os("SLINT_BACKEND").is_none() {
        slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).select()?;
    }
    let w = crate::MainWindow::new()?;
    let mut points = vec![50.0f32; 120];
    let mut seed = 12345u32;
    let weak = w.as_weak();
    let timer = slint::Timer::default();
    // 假数据：每秒推一个点，代表"有动画的页面"，用于量内存
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        points.remove(0);
        points.push((seed >> 24) as f32 / 255.0 * 100.0);
        if let Some(w) = weak.upgrade() {
            w.set_curve(curve_path(&points).into());
        }
    });
    w.run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn curve_path_starts_with_move_then_lines() {
        assert_eq!(super::curve_path(&[1.0, 2.0]), "M 0 1 L 1 2 ");
    }
}
