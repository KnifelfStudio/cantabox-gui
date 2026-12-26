//! 窗口进程的拉起与叫醒。
use std::ffi::OsString;
use std::io::{self, Write};
use std::process::{Child, Command, Stdio};

/// 记录托盘拉起的窗口进程，已在运行就不重复拉起。
pub struct WindowHandle {
    cmd: Vec<OsString>,
    child: Option<Child>,
}

impl WindowHandle {
    pub fn new(cmd: Vec<OsString>) -> Self {
        Self { cmd, child: None }
    }

    /// 拉起了新进程返回 true；原进程还活着就往它的标准输入写一行、返回 false，窗口读到会到前台并刷新。
    /// 走标准输入：窗口没有自己的套接字，而这条管道只有托盘写得进去
    pub fn ensure_open(&mut self) -> io::Result<bool> {
        if let Some(c) = &mut self.child
            && c.try_wait()?.is_none()
        {
            if let Some(pipe) = &mut c.stdin {
                // 写不进去就是它正在关，不算错
                let _ = pipe.write_all(b"show\n");
            }
            return Ok(false);
        }
        let mut cmd = Command::new(&self.cmd[0]);
        cmd.args(&self.cmd[1..]).stdin(Stdio::piped());
        self.child = Some(cmd.spawn()?);
        Ok(true)
    }

    pub fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Duration;

    /// 一个挂着不退的子进程当窗口
    fn sleeper() -> WindowHandle {
        let cmd: &[&str] = if cfg!(windows) {
            &["ping", "-n", "30", "127.0.0.1"]
        } else {
            &["/bin/sleep", "30"]
        };
        WindowHandle::new(cmd.iter().map(Into::into).collect())
    }

    #[test]
    fn ensure_open_respawns_after_child_dies() {
        let mut h = sleeper();
        assert!(h.ensure_open().unwrap());
        assert!(!h.ensure_open().unwrap());
        h.kill();
        assert!(h.ensure_open().unwrap());
        h.kill();
    }

    #[test]
    fn ensure_open_respawns_after_child_killed_externally() {
        let mut h = sleeper();
        assert!(h.ensure_open().unwrap());
        crate::kernel::kill9(h.child.as_ref().unwrap().id()); // 句柄仍持有已死的子进程
        assert!(h.ensure_open().unwrap());
        h.kill();
    }

    /// 窗口已经开着时再开一次：给它捎个信让它到前台，不起第二个
    #[cfg(unix)]
    #[test]
    fn open_window_pokes_the_running_one() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("got");
        let script = format!("exec cat >> '{}'", out.display());
        let mut h = WindowHandle::new(["/bin/sh", "-c", &script].map(Into::into).into());
        assert!(h.ensure_open().unwrap());
        assert!(!h.ensure_open().unwrap());
        assert!(!h.ensure_open().unwrap());
        let got = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::read_to_string(&out).is_ok_and(|s| s == "show\nshow\n")
        });
        // 先收掉再断言：留着的话它会占住测试的输出
        h.kill();
        assert!(got, "{:?}", std::fs::read_to_string(&out));
    }
}
