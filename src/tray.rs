use std::error::Error;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

slint::include_modules!();

/// 单实例：持有返回的 File 期间锁有效；进程被杀后系统自动释放。
pub fn acquire_lock(dir: &Path) -> io::Result<Option<File>> {
    std::fs::create_dir_all(dir)?;
    let f = OpenOptions::new().create(true).write(true).truncate(false).open(dir.join("tray.lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

// ponytail: 临时目录 + 用户名，第二阶段确定正式数据目录后替换
fn lock_dir() -> PathBuf {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
    std::env::temp_dir().join(format!("cantabox-gui-{user}"))
}

pub fn run() -> Result<(), Box<dyn Error>> {
    let Some(_lock) = acquire_lock(&lock_dir())? else {
        eprintln!("cantabox-gui: 托盘已在运行");
        return Ok(());
    };
    let tray = TrayApp::new()?;
    // winit 在 didFinishLaunching 里把策略设回 Regular，所以要在事件循环起来之后再设
    slint::Timer::single_shot(std::time::Duration::ZERO, crate::macos::set_accessory);
    tray.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    tray.on_open_window(|| {}); // Task 2 接上
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let d = tempfile::tempdir().unwrap();
        let a = acquire_lock(d.path()).unwrap();
        assert!(a.is_some());
        assert!(acquire_lock(d.path()).unwrap().is_none());
        drop(a);
        assert!(acquire_lock(d.path()).unwrap().is_some());
    }
}
