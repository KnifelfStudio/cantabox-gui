//! Windows 绿色版：数据放在程序旁边的 `data\`，往系统里写东西之前先问一句。
//! 安装版和别的平台上什么都不变：`data_dir` 是 None，`ask` 直接放行。
use rfd::{AsyncMessageDialog, MessageButtons, MessageDialog, MessageDialogResult};
use slint::ComponentHandle;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 有这个文件就是绿色版，只有 zip 里带（`scripts/package-windows.sh`）。
/// 不能看有没有 `uninstall.exe`：开发时编译出来的程序旁边也没有
const MARK: &str = "portable.txt";

fn data_beside(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    dir.join(MARK).is_file().then(|| dir.join("data"))
}

/// 绿色版的数据目录。托盘和窗口是同一个程序，各自算出来一样
pub fn data_dir() -> Option<PathBuf> {
    let exe = cfg!(windows).then(std::env::current_exe)?;
    data_beside(&exe.ok()?)
}

/// 绿色版程序所在的目录；安装版、别的平台是 None
pub fn app_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if true {
        return APP_DIR.with_borrow(Clone::clone);
    }
    data_dir()?.parent().map(Path::to_path_buf)
}

#[cfg(test)]
thread_local! {
    /// 测试里的回答，不真的弹出来。None = 不是绿色版
    pub static ANSWER: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// 测试里的程序目录
    pub static APP_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

pub fn on() -> bool {
    #[cfg(test)]
    if true {
        return ANSWER.get().is_some();
    }
    data_dir().is_some()
}

/// 要往系统里写的是哪一样
#[derive(Clone, Copy)]
pub enum Touch {
    Autostart,
    Links,
    Tun,
}

impl Touch {
    /// 标题和正文
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Touch::Autostart => (
                tr!("开机启动", "Start at login"),
                tr!(
                    "将在注册表中添加启动项，更换位置或设备需重新开启。",
                    "This will add a startup entry to the registry. If you move the folder or use another device, turn it on again."
                ),
            ),
            Touch::Links => (
                tr!("关联链接", "Link association"),
                tr!(
                    "将在注册表中登记链接，更换位置或设备需重新关联。",
                    "This will register the link in the registry. If you move the folder or use another device, link it again."
                ),
            ),
            // 服务用的是复制过去的那份程序，挪文件夹不影响它
            Touch::Tun => (
                tr!("开启 TUN", "Turn on TUN"),
                tr!(
                    "将在系统目录中安装服务，更换设备需重新安装。",
                    "This will install a service in a system folder. On another device, install it again."
                ),
            ),
        }
    }
}

/// 窗口里用：绿色版先问，点了“确定”才做 `then`；不是绿色版马上做。UI 线程上调
pub fn ask(ui: &crate::MainWindow, what: Touch, then: impl FnOnce() + 'static) {
    if !on() {
        return then();
    }
    #[cfg(test)]
    if true {
        if ANSWER.get() == Some(true) {
            then();
        }
        return;
    }
    let (title, body) = what.words();
    let dialog = AsyncMessageDialog::new()
        .set_parent(&ui.window().window_handle())
        .set_title(title)
        .set_description(body)
        .set_buttons(MessageButtons::OkCancel);
    let _ = slint::spawn_local(async move {
        if dialog.show().await == MessageDialogResult::Ok {
            then();
        }
    });
}

/// 托盘菜单和热键用，那时可能没有窗口。会等到用户回答，别在 UI 线程上调。
/// 没有父窗口挡着，热键还能再按：已经在问就不再弹一个
pub fn confirm(what: Touch) -> bool {
    static ASKING: Mutex<()> = Mutex::new(());
    if !on() {
        return true;
    }
    let Ok(_one) = ASKING.try_lock() else {
        return false;
    };
    let (title, body) = what.words();
    let dialog = MessageDialog::new().set_title(title).set_description(body);
    dialog.set_buttons(MessageButtons::OkCancel).show() == MessageDialogResult::Ok
}

/// 托盘起不来的原因：打包出来的程序没有控制台，不弹出来就是双击没反应
pub fn tell(body: &str) {
    MessageDialog::new()
        .set_title("CantaBox")
        .set_description(body)
        .show();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只认程序旁边的那个标记文件
    #[test]
    fn the_mark_beside_the_program_makes_it_portable() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("cantabox-gui.exe");
        assert_eq!(data_beside(&exe), None, "没有标记");
        std::fs::create_dir(d.path().join(MARK)).unwrap();
        assert_eq!(data_beside(&exe), None, "是个目录");
        std::fs::remove_dir(d.path().join(MARK)).unwrap();
        std::fs::write(d.path().join(MARK), "").unwrap();
        assert_eq!(data_beside(&exe), Some(d.path().join("data")));
        assert_eq!(data_beside(&d.path().join("bin").join("x.exe")), None);
    }
}
