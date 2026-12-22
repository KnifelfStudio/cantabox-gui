use std::cell::RefCell;
use std::error::Error;
use std::ffi::OsString;
use std::process::{Child, Command};
use std::rc::Rc;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};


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

/// 记录托盘拉起的窗口进程，已在运行就不重复拉起。
pub struct WindowHandle {
    cmd: Vec<OsString>,
    child: Option<Child>,
}

impl WindowHandle {
    pub fn new(cmd: Vec<OsString>) -> Self {
        Self { cmd, child: None }
    }

    /// 拉起了新进程返回 true；原进程还活着返回 false。
    pub fn ensure_open(&mut self) -> io::Result<bool> {
        if let Some(c) = &mut self.child {
            if c.try_wait()?.is_none() {
                return Ok(false);
            }
        }
        self.child = Some(Command::new(&self.cmd[0]).args(&self.cmd[1..]).spawn()?);
        Ok(true)
    }

    pub fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn run() -> Result<(), Box<dyn Error>> {
    let Some(_lock) = acquire_lock(&lock_dir())? else {
        eprintln!("cantabox-gui: 托盘已在运行");
        return Ok(());
    };
    let tray = crate::TrayApp::new()?;
    // winit 在 didFinishLaunching 里把策略设回 Regular，所以要在事件循环起来之后再设
    slint::Timer::single_shot(std::time::Duration::ZERO, crate::macos::set_accessory);
    let win = Rc::new(RefCell::new(WindowHandle::new(vec![
        std::env::current_exe()?.into_os_string(),
        "ui".into(),
    ])));
    let w = win.clone();
    tray.on_quit(move || {
        w.borrow_mut().kill(); // 托盘退出时一并关掉窗口
        let _ = slint::quit_event_loop();
    });
    let w = win.clone();
    tray.on_open_window(move || {
        if let Err(e) = w.borrow_mut().ensure_open() {
            eprintln!("cantabox-gui: 打开窗口失败: {e}");
        }
    });
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_open_respawns_after_child_dies() {
        let mut h = WindowHandle::new(vec!["/bin/sleep".into(), "30".into()]);
        assert!(h.ensure_open().unwrap());
        assert!(!h.ensure_open().unwrap());
        h.kill();
        assert!(h.ensure_open().unwrap());
        h.kill();
    }

    #[test]
    fn ensure_open_respawns_after_child_killed_externally() {
        let mut h = WindowHandle::new(vec!["/bin/sleep".into(), "30".into()]);
        assert!(h.ensure_open().unwrap());
        let pid = h.child.as_ref().unwrap().id();
        Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300)); // 句柄仍持有已死的子进程
        assert!(h.ensure_open().unwrap());
        h.kill();
    }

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
