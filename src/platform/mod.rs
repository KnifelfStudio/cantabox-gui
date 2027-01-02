//! 当前平台的 TUN 服务入口（3b 设计 §3）：调用处（`main.rs`、`engine`、`service`）只写 `platform::…`，不写 `cfg`。
//!
//! 三个平台模块（`macos.rs`、`linux.rs`、`windows.rs`）里生成脚本、unit、plist、SDDL 的纯函数在所有平台都编译并带单测，
//! 所以在一台 macOS 上就能测 Linux 的安装脚本与 Windows 的 PowerShell 引号；只有真正调系统的几行才用 `cfg`。
//! 每个平台模块对外只需提供：`SERVICE_SOCKET`、`install(&InstallArgs)`、`uninstall()`、`registered()`。
//! 其余（找安装者、起服务、把内核绑在服务生命期上）Unix 两个平台共用，写在这里。
// 三个平台的服务安装模块在所有平台都编译（纯函数带单测，在一台机器上就能测三个平台的脚本），
// 当前平台以外的那两个在正式构建里用不到，不为它们报 dead_code
#[allow(dead_code)]
pub(crate) mod linux;
#[allow(dead_code)]
pub(crate) mod macos;
pub(crate) mod sysproxy;
#[allow(dead_code)]
pub(crate) mod windows;

use crate::subscription::{clean, hide_urls};
use std::ffi::{OsStr, OsString};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

#[cfg(all(unix, not(target_os = "macos")))]
use linux as imp;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(windows)]
use windows as imp;

pub use imp::{SERVICE_SOCKET, no_ipv6, process_started};
#[cfg(windows)]
pub use imp::{bind_to_service, check_pipe_owner, current_owner, run_service};

/// Unix 上套接字在只有本人（服务的是 root）写得了的目录里，别人建不出同名的
#[cfg(unix)]
pub fn check_pipe_owner(
    _: &interprocess::local_socket::Stream,
    _mine: bool,
) -> std::io::Result<()> {
    Ok(())
}

/// 配置查看页用的等宽字体（各系统自带的）
pub const MONO_FONT: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(windows) {
    "Consolas"
} else {
    "DejaVu Sans Mono"
};

/// 汉字先用这些字体，都没有才听系统的。Windows：Slint 要备用字体时不说是哪种中文，英文系统上给的是日文字体，
/// 里面没有“页、订、规、则、查、询”这些简体字，画出来是空的（0.2.1 发布前在 CI 的截图上看到）。
/// 微软雅黑是每个 Windows 都带的
pub const HAN_FONTS: &[&str] = if cfg!(windows) {
    &["Microsoft YaHei UI", "Microsoft YaHei"]
} else {
    &[]
};

/// 网速写在托盘图标旁边（菜单栏放得下文字）。别的平台的托盘只有图标，写进悬停提示
pub const SPEED_IN_TITLE: bool = cfg!(target_os = "macos");

/// 应用的菜单在屏幕顶上，不占窗口的地方。别的平台上窗口里多一条菜单栏不值得，只留快捷键
pub const APP_MENU: bool = cfg!(target_os = "macos");

/// 窗口位置按逻辑坐标记。macOS 整个桌面用的就是它，各屏幕的倍率不一样也不乱；别的平台的桌面是按物理像素排的
pub const LOGICAL_POSITION: bool = cfg!(target_os = "macos");

/// 开发实例：不碰整台机器共用的东西（见 `engine::host`）。设了就算，写成 `=true` 之类也不能漏
pub fn dev_instance() -> bool {
    std::env::var_os("CANTABOX_DEV").is_some_and(|v| !v.is_empty())
}

/// 安装要复制进服务目录的东西，都由托盘（用户态）找好再传进来
pub struct InstallArgs {
    pub exe: PathBuf,
    pub mihomo: PathBuf,
    pub singbox: PathBuf,
    /// 用户态 mihomo 的家目录：里面的地理数据与 provider 缓存复制给 root 内核，免得它首次启动要联网下载
    pub user_mihomo_home: PathBuf,
    /// 安装者（Unix 的 uid / Windows 的 SID），写进服务的启动参数，服务只认这个用户。
    /// 会被拼进 unit、plist、`binPath`，所以进脚本前过 `valid_owner`
    pub owner: String,
}

// ---- 开机启动（5b 设计 §1）：当前用户级，不需要管理员 ----

/// 启动项指向的就是当前这个可执行文件
pub(crate) fn own_exe() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|e| trf!("找不到自己的路径：{e}", "Cannot find my own path: {e}"))?;
    let (appdir, appimage) = (std::env::var_os("APPDIR"), std::env::var_os("APPIMAGE"));
    Ok(launch_path(exe, appdir, appimage)
        .to_string_lossy()
        .into_owned())
}

/// AppImage 里 `current_exe` 在临时挂载点上（`$APPDIR` 里），下次就没了，要指向 `$APPIMAGE` 那个文件。
/// 两个变量会被子进程继承，程序不在 `$APPDIR` 里时不能信
pub(crate) fn launch_path(
    exe: PathBuf,
    appdir: Option<OsString>,
    appimage: Option<OsString>,
) -> PathBuf {
    match appimage {
        Some(file) if !file.is_empty() && in_appimage(&exe, appdir.as_deref()) => file.into(),
        _ => exe,
    }
}

/// `exe` 是否在 AppImage 的挂载点 `$APPDIR` 里
pub(crate) fn in_appimage(exe: &Path, appdir: Option<&OsStr>) -> bool {
    appdir.is_some_and(|dir| Path::new(dir).has_root() && exe.starts_with(dir))
}

/// macOS、Linux 上启动项是一个文件：（路径，应有的内容）
#[cfg(not(windows))]
fn autostart_entry() -> Result<(PathBuf, String), String> {
    let exe = own_exe()?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| tr!("读不到 HOME", "HOME is not set").to_string())?;
    Ok(if cfg!(target_os = "macos") {
        let name = format!("{}.plist", macos::AGENT_LABEL);
        (
            home.join("Library/LaunchAgents").join(name),
            macos::launch_agent(&exe),
        )
    } else {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        (
            config.join("autostart/cantabox-gui.desktop"),
            linux::desktop_entry(&exe),
        )
    })
}

/// `content` 为 None = 删掉启动项（本来就没有也算成功）
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn set_entry(path: &Path, content: Option<&str>) -> std::io::Result<()> {
    let Some(content) = content else {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, content)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    Ok(())
}

#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn entry_matches(path: &Path, content: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| s == content)
}

/// 可执行文件是不是在系统给未安装应用临时挂的路径上
pub(crate) fn translocated(exe: &str) -> bool {
    exe.contains("/AppTranslocation/")
}

/// 开机启动开没开：直接看系统里那一项在不在、是否指向当前程序，不另存设置
pub fn autostart_enabled() -> bool {
    #[cfg(not(windows))]
    return autostart_entry().is_ok_and(|(path, content)| entry_matches(&path, &content));
    #[cfg(windows)]
    return own_exe().is_ok_and(|exe| imp::autostart_enabled(&exe));
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    if on && own_exe().is_ok_and(|exe| translocated(&exe)) {
        return Err(tr!(
            "请先把 CantaBox 拖到“应用程序”再打开开机启动",
            "Move CantaBox to Applications before turning on start at login"
        )
        .into());
    }
    #[cfg(not(windows))]
    return autostart_entry().and_then(|(path, content)| {
        set_entry(&path, on.then_some(content.as_str())).map_err(|e| {
            trf!(
                "写开机启动项失败：{e}",
                "Cannot write the start-at-login entry: {e}"
            )
        })
    });
    #[cfg(windows)]
    return own_exe().and_then(|exe| imp::set_autostart(&exe, on));
}

/// Windows 上老版本写的 `Run` 项换成计划任务；别的平台什么都不做。托盘启动时调
pub fn migrate_autostart() {
    #[cfg(windows)]
    if let Ok(exe) = own_exe() {
        imp::migrate_autostart(&exe);
    }
}

// ---- `clash://` 之类的链接交给谁打开（第七阶段设计 §3.3）：安装包只声明能处理，用户点了按钮才设为默认 ----

/// 这种链接（`deeplink::SCHEMES` 里的）现在是不是交给我们。Linux 上要起外部命令，别在 UI 线程上调
pub fn links_ours(scheme: &str) -> bool {
    own_exe().is_ok_and(|exe| imp::links_ours(&exe, scheme))
}

/// 设为默认。改的是整个用户账户共用的东西，开发实例里不许真改
pub fn claim_links(scheme: &str) -> Result<(), String> {
    claim_links_in(dev_instance(), scheme)
}

fn refuse_in_dev(dev: bool) -> Result<(), String> {
    match dev {
        true => Err(tr!(
            "开发实例，没有改默认程序",
            "Development instance; the default app was not changed"
        )
        .into()),
        false => Ok(()),
    }
}

fn claim_links_in(dev: bool, scheme: &str) -> Result<(), String> {
    refuse_in_dev(dev)?;
    let exe = own_exe()?;
    if translocated(&exe) {
        return Err(tr!(
            "请先把 CantaBox 拖到“应用程序”",
            "Move CantaBox to Applications first"
        )
        .into());
    }
    imp::claim_links(&exe, scheme)
}

/// 取消登记，不再由我们打开。只有绿色版给这个按钮：安装版卸载时会清掉，绿色版没有卸载程序
pub fn release_links(scheme: &str) -> Result<(), String> {
    release_links_in(dev_instance(), scheme)
}

fn release_links_in(dev: bool, scheme: &str) -> Result<(), String> {
    refuse_in_dev(dev)?;
    windows::release_links(&own_exe()?, scheme)
}

/// 同一个用户只跑一个托盘。数据目录里的锁管不到别的数据目录：绿色版和安装版各有各的，而 TUN 服务、
/// 系统代理只有一份，后起的那个会把前一个在服务里的内核当成孤儿停掉。
/// 拿着返回的东西期间有效，进程被杀系统会收回；None = 已经有一个。
// ponytail: 只有 Windows 有绿色版，别的平台不查；0.2.5 和更早的版本不占这个名字，和它们同时跑拦不住
pub fn only_tray() -> Option<Box<dyn std::any::Any>> {
    #[cfg(windows)]
    if !dev_instance() {
        // 前一个可能正在退出，等它一会儿
        for _ in 0..20 {
            if let Some(name) = imp::own_name(r"Local\CantaBoxTray") {
                return Some(name);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        return None;
    }
    Some(Box::new(()))
}

/// 用户在系统里要求少一点动画。
/// 我们自己读：Slint 1.19.1 只在 Windows 上读，而且只管 `animate`，管不到等待时轮流亮的点
// ponytail: 只在打开窗口时读一次，开着的时候改了要重开窗口；Linux 上各家桌面不一样，没有接
pub fn reduce_motion() -> bool {
    #[cfg(any(target_os = "macos", windows))]
    return imp::reduce_motion();
    #[cfg(not(any(target_os = "macos", windows)))]
    false
}

/// 应用商店装的程序缺省连不上本机的代理，要单独放行。只有 Windows 这样
pub const STORE_APPS: bool = cfg!(windows);

/// 放行，或撤销放行。改的是整台机器的设置，开发实例里不许真改。会弹授权框，放后台线程
pub fn store_apps(allow: bool) -> Result<(), String> {
    store_apps_in(dev_instance(), allow)
}

fn store_apps_in(dev: bool, allow: bool) -> Result<(), String> {
    if dev {
        return Err(tr!(
            "开发实例，没有改系统设置",
            "Development instance; system settings were not changed"
        )
        .into());
    }
    windows::store_apps(allow)
}

/// 打开脚本用的程序与参数。Windows 不能走默认关联：`.js` 默认交给脚本宿主**执行**
fn editor(os: &str) -> (&'static str, &'static [&'static str]) {
    match os {
        "macos" => ("open", &["-t"]),
        "windows" => ("notepad.exe", &[]),
        _ => ("xdg-open", &[]),
    }
}

#[cfg(test)]
thread_local! {
    static EDITED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 这个线程上到现在打开过哪些文件
#[cfg(test)]
pub fn take_edited() -> Vec<PathBuf> {
    EDITED.take()
}

/// 用系统的文本编辑器打开文件
pub fn edit_file(path: &Path) -> Result<(), String> {
    // 跑测试时别真的弹出编辑器，只记下来
    #[cfg(test)]
    if true {
        EDITED.with_borrow_mut(|v| v.push(path.into()));
        return Ok(());
    }
    let (program, args) = editor(std::env::consts::OS);
    launch(program.as_ref(), args, path.as_os_str())
}

/// 起一个界面程序就不管了
fn launch(program: &Path, args: &[&str], target: &OsStr) -> Result<(), String> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .arg(target)
        .spawn()
        .map_err(|e| {
            let program = program.display();
            trf!("运行 {program} 失败：{e}", "Cannot run {program}: {e}")
        })?;
    // xdg-open、记事本要等开出来的程序关掉才退出：另起线程收尸，不挡界面
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// 用默认浏览器打开网址的程序与参数。Windows 不经 `cmd`：`cmd /c start` 会把地址里的 `&` 之类当命令解释
fn browser(os: &str) -> (PathBuf, &'static [&'static str]) {
    match os {
        "macos" => ("open".into(), &[]),
        "windows" => (
            windows::system32("rundll32.exe"),
            &["url.dll,FileProtocolHandler"],
        ),
        _ => ("xdg-open".into(), &[]),
    }
}

/// 用默认浏览器打开。只给应用自己拼的地址用
pub fn open_url(url: &str) -> Result<(), String> {
    let (program, args) = browser(std::env::consts::OS);
    launch(&program, args, url.as_ref())
}

/// 打开目录的程序。资源管理器在系统目录里，不在 System32
fn file_manager(os: &str) -> PathBuf {
    match os {
        "macos" => "/usr/bin/open".into(),
        "windows" => windows::system_root().join("explorer.exe"),
        _ => "xdg-open".into(),
    }
}

/// 在文件管理器里打开目录
pub fn open_dir(path: &Path) -> Result<(), String> {
    open_dir_with(&file_manager(std::env::consts::OS), path)
}

fn open_dir_with(program: &Path, path: &Path) -> Result<(), String> {
    // 得自己先看：程序起来之后的事 `launch` 不管，何况资源管理器打开成功也返回非零
    if !path.is_dir() {
        let path = path.display();
        return Err(trf!("目录不存在：{path}", "No such folder: {path}"));
    }
    launch(program, &[], path.as_os_str())
}

/// 从标准输入收文字、放进剪贴板的程序，依次试。Linux 上装了哪个、是 Wayland 还是 X11 都不一定
fn clipboard(os: &str) -> Vec<(PathBuf, Vec<String>)> {
    let programs: &[(&str, &[&str])] = match os {
        "macos" => &[("/usr/bin/pbcopy", &[])],
        "windows" => return vec![(windows::system32("clip.exe"), vec![])],
        _ => &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ],
    };
    let owned = |args: &[&str]| args.iter().map(|a| a.to_string()).collect();
    programs.iter().map(|(p, a)| (p.into(), owned(a))).collect()
}

/// 放进剪贴板
pub fn copy_text(text: &str) -> Result<(), String> {
    copy_with(&clipboard(std::env::consts::OS), text)
}

fn copy_with(programs: &[(PathBuf, Vec<String>)], text: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};
    for (program, args) in programs {
        // Linux 的那几个会留一个进程在后台一直占着剪贴板：输出不接到空设备的话，它会一直拿着托盘的标准输出
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let Ok(mut child) = crate::kernel::quiet(&mut cmd).spawn() else {
            continue;
        };
        // 写完要关掉它才知道收完了；临时值在这一句末尾就丢掉
        let sent = std::io::Write::write_all(&mut child.stdin.take().unwrap(), text.as_bytes());
        // 连不上显示服务器的会马上报错退出；一秒还没退出就是留在前台占着剪贴板，也算成了
        let ended = (0..100).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            child.try_wait().ok().flatten()
        });
        if ended.is_none() {
            std::thread::spawn(move || child.wait());
        }
        if sent.is_ok() && ended.is_none_or(|s| s.success()) {
            return Ok(());
        }
    }
    let tried: Vec<_> = programs.iter().map(|(p, _)| p.to_string_lossy()).collect();
    Err(trf!(
        "写剪贴板失败，试过 {}",
        "Cannot write to the clipboard; tried {}",
        tried.join(" ")
    ))
}

/// 通知里最多几个字，再长桌面也不显示
const NOTICE_MAX: usize = 200;

/// 发一条系统通知就不管了：发不出去只写 stderr，菜单第一行另有失败原因
pub fn notify(title: &str, body: &str) {
    // 单测里也不能真的弹出来
    let dev = dev_instance() || cfg!(test);
    let Some(command) = notification(dev, std::env::consts::OS, title, body) else {
        return eprintln!("cantabox-gui: 开发实例，没有发通知（{title}）");
    };
    std::thread::spawn(move || {
        let mut run = std::process::Command::new(&command[0]);
        run.args(&command[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        // 等它退出：不收的话会一直留着僵尸进程
        match crate::kernel::quiet(&mut run).status() {
            Ok(s) if s.success() => {}
            Ok(s) => eprintln!("cantabox-gui: 发通知失败: {s}"),
            Err(e) => eprintln!("cantabox-gui: 发通知失败: {}: {e}", command[0]),
        }
    });
}

/// 发一条系统通知的命令。开发实例不发。
/// 锁屏上也看得到，所以网址只留域名。先清理再找网址，看不见的字符藏不住它；最后才截，截断的网址认不全
fn notification(dev: bool, os: &str, title: &str, body: &str) -> Option<Vec<String>> {
    if dev {
        return None;
    }
    let [title, body] = [title, body].map(|s| {
        let words: Vec<&str> = s.split_whitespace().collect();
        let line = clean(&words.join(" "), usize::MAX);
        clean(&hide_urls(&line), NOTICE_MAX)
    });
    Some(match os {
        "macos" => macos::notification(&title, &body),
        "windows" => windows::notification(&title, &body),
        _ => linux::notification(&title, &body),
    })
}

/// 本地时间 `年-月-日 时:分:秒`。标准库只给 UTC，时区问系统
pub fn now_local() -> String {
    #[cfg(unix)]
    let (y, mo, d, h, m, s) = {
        // SAFETY: `time` 接受空指针；`localtime_r` 只写传进去的 `tm`，全零是它的合法初值
        let tm = unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&now, &mut tm);
            tm
        };
        let (y, mo) = (tm.tm_year + 1900, tm.tm_mon + 1);
        (y, mo, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    };
    #[cfg(windows)]
    let (y, mo, d, h, m, s) = {
        // SAFETY: `GetLocalTime` 只写传进去的结构，全零是它的合法初值
        let t = unsafe {
            let mut t = std::mem::zeroed();
            windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
            t
        };
        (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    };
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

/// 本地时间 `时:分:秒`，日志页用
pub fn now_hms() -> String {
    let now = now_local();
    now.get(now.len().saturating_sub(8)..)
        .unwrap_or(&now)
        .into()
}

/// 纯数字且装得进 u32：Unix 的 uid
pub fn is_uid(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u32>().is_ok()
}

/// `S-1-` 开头、后面全是数字与连字符的 SID。只认形状：这个值要拼进命令行，不能含空白与引号
pub fn is_sid(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("S-1-") else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('-')
        && !rest.ends_with('-')
        && !rest.contains("--")
        && rest.bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

/// 当前平台接受的安装者写法
pub fn valid_owner(s: &str) -> bool {
    if cfg!(windows) { is_sid(s) } else { is_uid(s) }
}

/// POSIX sh 单引号转义：整串包在 `'…'` 里，内部的 `'` 写成 `'\''`
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// XML 与桌面通知的标记里嵌入任意文本
pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 用户 mihomo 家目录必须是绝对路径且不是根：脚本以管理员身份把它的内容复制进服务目录
fn check_user_home(p: &Path) -> Result<(), String> {
    if p.is_absolute() && p.parent().is_some() {
        Ok(())
    } else {
        Err(trf!(
            "用户 mihomo 目录不合法：{}",
            "Invalid user mihomo directory: {}",
            p.display()
        ))
    }
}

/// 弹系统授权框并安装（会阻塞到用户操作完，调用方放线程里）。重复执行 = 升级/重装
pub fn install_service(a: &InstallArgs) -> Result<(), String> {
    check_user_home(&a.user_mihomo_home)?;
    if !valid_owner(&a.owner) {
        return Err(trf!(
            "安装者标识不合法：{}",
            "Invalid installer id: {}",
            a.owner
        ));
    }
    imp::install(a)
}

pub fn uninstall_service() -> Result<(), String> {
    imp::uninstall()
}

/// 系统里有没有这个服务的痕迹（注册项或服务目录），不管它此刻有没有在应答。
/// `service::state` 靠它把“装失败留下的残骸”报成“没响应”而不是“未安装”，托盘才给出卸载项
pub fn registered() -> bool {
    imp::registered()
}

/// 安装者 = 运行托盘的用户
#[cfg(unix)]
pub fn current_owner() -> Result<String, String> {
    // SAFETY: 没有参数，不会失败
    Ok(unsafe { libc::getuid() }.to_string())
}

/// 以 root 起 TUN 服务并永久阻塞（macOS 由 launchd、Linux 由 systemd 拉起）。
/// 查 root 只是防手滑的栏杆，真正的信任边界是套接字权限与 euid 核对
#[cfg(unix)]
pub fn run_service(owner: String) -> Result<(), String> {
    // SAFETY: 没有参数，不会失败
    if unsafe { libc::geteuid() } != 0 {
        return Err("service 必须以 root 运行（由安装的系统服务启动，不要手动运行）".into());
    }
    if !valid_owner(&owner) {
        return Err(format!("安装者标识不合法：{owner}"));
    }
    let dir = PathBuf::from(imp::SERVICE_DIR);
    crate::service::run(crate::service::Opts {
        socket: SERVICE_SOCKET.into(),
        bin_dir: dir.join("bin"),
        dir,
        owner,
        no_tun: false,
        dns: imp::dns_tool(),
        gateway: imp::gateway(),
    })
    .map_err(|e| e.to_string())
}

/// 本进程结束前调用 `f`：菜单退出、注销、关机、被 SIGTERM 都算。`f` 可能被调用不止一次。
/// macOS 注销、关机时 AppKit 直接调 `exit()`，事件循环不会返回，只有 `atexit` 接得住
#[cfg(unix)]
pub fn on_exit(f: impl Fn() + Send + Sync + 'static) {
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicI32, Ordering};
    static F: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
    static WAKE: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn run() {
        if let Some(f) = F.get() {
            f();
        }
    }
    // 信号处理函数里几乎什么都不能做：只叫醒下面的线程，由它正常退出（触发上面的 `run`）
    extern "C" fn signalled(_: libc::c_int) {
        // SAFETY: `write` 可以在信号处理函数里调；描述符一直开着
        unsafe { libc::write(WAKE.load(Ordering::Relaxed), b"x".as_ptr().cast(), 1) };
    }
    if F.set(Box::new(f)).is_err() {
        return;
    }
    // SAFETY: `run` 不收参数、不展开
    unsafe { libc::atexit(run) };
    let Ok((mut woken, wake)) = std::os::unix::net::UnixStream::pair() else {
        return;
    };
    WAKE.store(wake.into_raw_fd(), Ordering::Relaxed);
    std::thread::spawn(move || {
        if woken.read_exact(&mut [0]).is_ok() {
            std::process::exit(0);
        }
    });
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: `signalled` 只做信号处理函数里允许的事。原本被忽略的（nohup、后台任务）保持忽略
        unsafe {
            if libc::signal(s, signalled as *const () as libc::sighandler_t) == libc::SIG_IGN {
                libc::signal(s, libc::SIG_IGN);
            }
        }
    }
}

/// Windows 上只管注销、关机（从菜单退出由调用方自己收尾）。收尾完立刻退出：系统结束进程前可能还有几秒，
/// 看护线程会以为内核死了，又起一个、再把系统代理打开
#[cfg(windows)]
pub fn on_exit(f: impl Fn() + Send + Sync + 'static) {
    windows::on_session_end(move || {
        f();
        std::process::exit(0);
    });
}

/// 把内核的生命期绑在服务上：服务进程没了（正常退出、被杀、崩溃），内核也要跟着没。
/// Unix 上 launchd 清进程组、systemd 清控制组，用不着做什么；Windows 不会清子进程，见 `windows::bind_to_service`
#[cfg(not(windows))]
pub fn bind_to_service(_: &std::process::Child) -> Result<(), String> {
    Ok(())
}

// ---- 本机的局域网地址（7b 设计 §2.2）：显示给用户抄到别的设备上，mihomo 对局域网也只听这几个 ----

/// 别的设备连得到吗。TUN 与虚拟机、容器的网段它们到不了，显示出来会误导，也不监听
fn is_lan(name: &str, ip: Ipv4Addr) -> bool {
    const VIRTUAL: [&str; 6] = ["bridge", "br-", "docker", "veth", "virbr", "vmnet"];
    // 198.18.0.0/15 是 mihomo 给 TUN 用的
    let tun = ip.octets()[0] == 198 && ip.octets()[1] & 0xfe == 18;
    !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || tun)
        && !VIRTUAL.iter().any(|v| name.starts_with(v))
}

/// 旁路由要读的目录（`/proc/net`、`/sys/class/net`）。None = 这个平台不能作为旁路由
pub fn router_dirs() -> Option<(PathBuf, PathBuf)> {
    cfg!(target_os = "linux").then(|| ("/proc/net".into(), "/sys/class/net".into()))
}

/// 有局域网地址的网卡和它的地址（一块网卡可以有几个）。旁路由时服务只对选定那块网卡开入口
#[cfg(unix)]
pub fn lan_devs() -> Vec<(String, Ipv4Addr)> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: 成功时 `list` 指向系统分配的链表，读完用 `freeifaddrs` 还掉，中途不留引用
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut at = list;
        while let Some(i) = at.as_ref() {
            at = i.ifa_next;
            // 点对点的是隧道
            let skip = i.ifa_flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) as u32 != 0;
            if skip
                || i.ifa_addr.is_null()
                || (*i.ifa_addr).sa_family != libc::AF_INET as libc::sa_family_t
            {
                continue;
            }
            let addr = i.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
            let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr));
            let name = std::ffi::CStr::from_ptr(i.ifa_name).to_string_lossy();
            if is_lan(&name, ip) {
                found.push((name.into_owned(), ip));
            }
        }
        libc::freeifaddrs(list);
    }
    found
}

// ponytail: 按计算机名解析，拿不到网卡名（都给空名字），虚拟机网卡（Hyper-V、WSL）和 sing-box 的 TUN 会混进来，
// 多显示、多监听几个别的设备连不上的地址；有人被误导、或者有地址查漏了，再换成 `GetAdaptersAddresses`
#[cfg(windows)]
pub fn lan_devs() -> Vec<(String, Ipv4Addr)> {
    use std::net::{IpAddr, ToSocketAddrs};
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    let all = (name.as_str(), 0).to_socket_addrs();
    all.into_iter()
        .flatten()
        .filter_map(|a| match a.ip() {
            IpAddr::V4(ip) if is_lan("", ip) => Some((String::new(), ip)),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 不碰真剪贴板：用脚本扮演那几个程序。`xclip` 之类会留在后台占着剪贴板，不能等它，
    /// 也不能让它拿着我们的标准输出（谁在等那条管道读完，谁就一直卡着）
    #[cfg(unix)]
    #[test]
    fn copy_tries_each_program() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("got");
        let save = format!(
            "cat > '{0}'; [ /dev/stdout -ef /dev/null ] && [ /dev/stderr -ef /dev/null ] || echo 泄漏 > '{0}'",
            out.display()
        );
        let stay = format!("{save}; sleep 30 &");
        let hang = format!("{save}; exec sleep 30");
        let sh = |script: &str| {
            (
                PathBuf::from("/bin/sh"),
                vec!["-c".into(), script.to_string()],
            )
        };
        let none = (PathBuf::from("/没有这个程序"), vec![]);
        for (name, programs, ok) in [
            ("头一个就行", vec![sh(&save)], true),
            ("头一个没装", vec![none.clone(), sh(&save)], true),
            (
                "头一个连不上显示服务器",
                vec![sh("exit 1"), sh(&save)],
                true,
            ),
            ("留在后台", vec![sh(&stay)], true),
            ("一直不退出", vec![sh(&hang)], true),
            ("都不行", vec![none, sh("exit 1")], false),
        ] {
            let _ = std::fs::remove_file(&out);
            let start = std::time::Instant::now();
            assert_eq!(copy_with(&programs, "代理 a\nb").is_ok(), ok, "{name}");
            assert!(
                start.elapsed().as_secs() < 5,
                "{name}：等了 {:?}",
                start.elapsed()
            );
            let got = std::fs::read_to_string(&out).ok();
            assert_eq!(got.as_deref(), ok.then_some("代理 a\nb"), "{name}");
        }
        assert!(copy_with(&[], "x").is_err());
    }

    /// 节点名、订阅名、内核的报错都从网上来，要当命令的一部分交出去。`(原文, 清理后)`
    pub(crate) fn hostile() -> Vec<(String, String)> {
        let same = [
            r#"a"b"#,
            r"结尾是反斜杠\",
            r#"\"; do shell script "id"; ""#,
            r#"" & (do shell script "id") & ""#,
            "</text></binding><x>&amp;",
            "$(id) `id` ${HOME} %PATH% $env:PATH",
            "'); calc; ('",
            "‘’‚‛“”„",
            r"\n \u0041 \101",
            "🇭🇰 香港 01 😀",
            "-e",
            "",
        ];
        let mut all: Vec<_> = same.map(|s| (s.to_string(), s.to_string())).into();
        all.push(("a\nb\r\n\tc\u{0}\u{202e}d".into(), "a b cd".into()));
        all.push(("😀&".repeat(500), "😀&".repeat(100)));
        // XML 里不许有，Windows 上整条通知都发不出
        all.push(("a\u{fffe}b\u{ffff}c".into(), "abc".into()));
        // 锁屏上也看得到，网址只留域名。先换再截：截断的网址认不全。看不见的字符藏不住它
        for (raw, text) in [
            (
                r#"Get "http://r.example/r.srs?token=SECRET": EOF"#,
                r#"Get "r.example": EOF"#,
            ),
            (
                "https://user:SECRET@r.example:8443/x：超时",
                "r.example：超时",
            ),
            ("ht\u{200b}tps://r.example/SECRET", "r.example"),
        ] {
            all.push((raw.into(), text.into()));
        }
        let long = format!(
            "{} https://r.example/{}",
            "长".repeat(180),
            "SECRET".repeat(99)
        );
        all.push((long, format!("{} r.example", "长".repeat(180))));
        all
    }

    /// 三个系统上都是：只有这几个参数，外来的文字不会多出一个参数、一句命令
    #[test]
    fn notification_commands() {
        for (raw, text) in hostile() {
            let of = |os| notification(false, os, "标题", &raw).unwrap();
            let mac = of("macos");
            assert_eq!(mac[..2], ["/usr/bin/osascript", "-e"]);
            let quoted = macos::applescript_quote(&text);
            let want = format!("display notification \"{quoted}\" with title \"标题\"");
            assert_eq!(mac[2..], [want]);

            let linux = of("linux");
            let head = [
                "notify-send",
                "-a",
                "CantaBox",
                "-i",
                "cantabox-gui",
                "--",
                "标题",
            ];
            assert_eq!(linux[..7], head);
            // 没有正文就不给：给空的会多一行空白
            let body = xml_escape(&text).replace('\\', r"\\");
            let body: Vec<String> = [body].into_iter().filter(|b| !b.is_empty()).collect();
            assert_eq!(linux[7..], body);

            let windows = of("windows");
            assert!(windows[0].ends_with("powershell.exe"), "{}", windows[0]);
            assert_eq!(
                windows[1..],
                [
                    "-NoProfile".to_string(),
                    "-NonInteractive".into(),
                    "-EncodedCommand".into(),
                    windows::encoded_command(&windows::toast_script("标题", &text)),
                ]
            );
            // 命令行上限 32767
            assert!(windows[4].len() < 20_000, "{}", windows[4].len());
        }
        // 标题一样要清理
        let mac = notification(false, "macos", "a\n\"b", "").unwrap();
        assert_eq!(mac[2], r#"display notification "" with title "a \"b""#);
    }

    /// 开发实例不发，起都不起
    #[test]
    fn dev_instance_never_notifies() {
        for os in ["macos", "linux", "windows"] {
            assert_eq!(notification(true, os, "标题", "正文"), None, "{os}");
        }
    }

    #[test]
    fn dev_instance_never_claims_links() {
        for f in [claim_links_in, release_links_in] {
            let e = f(true, "clash").unwrap_err();
            assert!(e.contains("开发实例"), "{e}");
        }
    }

    #[test]
    fn dev_instance_never_touches_store_apps() {
        for allow in [true, false] {
            let e = store_apps_in(true, allow).unwrap_err();
            assert!(e.contains("开发实例"), "{e}");
        }
    }

    /// 只显示别的设备真的连得到的地址：TUN、容器和虚拟机的网段它们到不了
    #[test]
    fn lan_addrs_skip_tunnels_and_bridges() {
        for (name, ip, want) in [
            ("en0", "192.168.1.5", true),
            ("wlan0", "10.0.0.2", true),
            ("以太网", "172.16.3.4", true),
            // 有的办公网直接发公网地址
            ("eth0", "203.0.113.7", true),
            ("lo", "127.0.0.1", false),
            ("en1", "169.254.3.3", false),
            // mihomo 的 TUN（Windows 上看不出是隧道）
            ("Meta", "198.18.0.1", false),
            ("Meta", "198.19.255.1", false),
            ("docker0", "172.17.0.1", false),
            ("br-1a2b", "172.18.0.1", false),
            ("veth12", "172.17.0.2", false),
            ("virbr0", "192.168.122.1", false),
            ("bridge100", "192.168.64.1", false),
            ("vmnet8", "192.168.150.1", false),
            ("en2", "0.0.0.0", false),
        ] {
            assert_eq!(is_lan(name, ip.parse().unwrap()), want, "{name} {ip}");
        }
        // 真的读一遍本机：不出错，也不混进回环地址
        assert!(lan_devs().iter().all(|(_, ip)| !ip.is_loopback()));
    }

    /// 同一个 pid 靠起始时间区分是不是原来那个进程；死了的（没回收的也算）读不到
    #[test]
    fn process_started_tells_processes_apart() {
        let me = process_started(std::process::id());
        assert!(me.is_some());
        assert_eq!(process_started(std::process::id()), me);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let (cmd, args): (_, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "30", "127.0.0.1"])
        } else {
            ("sleep", &["30"])
        };
        let mut child = std::process::Command::new(cmd)
            .args(args)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let other = process_started(child.id());
        assert!(other.is_some() && other != me, "{other:?} {me:?}");
        child.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while process_started(child.id()).is_some() {
            assert!(std::time::Instant::now() < deadline, "死了还读得到");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        child.wait().unwrap();
    }

    /// AppImage 里的当前程序在临时挂载点上，启动项要指向那个文件本身。
    /// 两个变量会被子进程继承（从别的 AppImage 里的终端启动我们），所以要核对程序确实在挂载点里
    #[test]
    fn appimage_launch_path() {
        const EXE: &str = "/tmp/.mount_Ab/usr/lib/cantabox-gui/cantabox-gui";
        const FILE: &str = "/home/u/CantaBox.AppImage";
        for (exe, appdir, appimage, want) in [
            (EXE, Some("/tmp/.mount_Ab"), Some(FILE), FILE),
            // 继承来的变量：程序不在那个挂载点里
            (
                "/usr/bin/cantabox-gui",
                Some("/tmp/.mount_Ab"),
                Some(FILE),
                "/usr/bin/cantabox-gui",
            ),
            // 前缀按路径分段比
            (EXE, Some("/tmp/.mount_A"), Some(FILE), EXE),
            (EXE, None, Some(FILE), EXE),
            (EXE, Some("/tmp/.mount_Ab"), None, EXE),
            (EXE, Some("/tmp/.mount_Ab"), Some(""), EXE),
            (EXE, Some(""), Some(FILE), EXE),
        ] {
            let got = launch_path(exe.into(), appdir.map(Into::into), appimage.map(Into::into));
            assert_eq!(got, PathBuf::from(want), "{appdir:?} {appimage:?} {exe}");
        }
    }

    /// 只给下一个测试当子进程：信号处理是整个进程的，不能装在测试进程里
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn exit_hook_child() {
        use std::io::Write;
        let Some(log) = std::env::var_os("CANTABOX_EXIT_HOOK_LOG") else {
            return;
        };
        let say = move |s: &str| {
            let mut f = std::fs::OpenOptions::new();
            let mut f = f.create(true).append(true).open(&log).unwrap();
            f.write_all(s.as_bytes()).unwrap();
        };
        let hook = say.clone();
        on_exit(move || hook("exit\n"));
        say("ready\n");
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    #[cfg(unix)]
    #[test]
    fn exit_hook_runs_on_sigterm() {
        use std::time::{Duration, Instant};
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("log");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "platform::tests::exit_hook_child"])
            .env("CANTABOX_EXIT_HOOK_LOG", &log)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let said = || std::fs::read_to_string(&log).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while said() != "ready\n" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // SAFETY: 发给自己刚起、还没回收的子进程
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let status = child.wait().unwrap();
        assert_eq!(said(), "ready\nexit\n");
        assert!(status.success(), "{status}");
    }

    /// 没拖进“应用程序”就打开的下载件跑在临时路径上，写进启动项下次就找不到了
    #[test]
    fn translocated_paths() {
        for (exe, want) in [
            (
                "/private/var/folders/x/T/AppTranslocation/AB-12/d/CantaBox.app/Contents/MacOS/cantabox-gui",
                true,
            ),
            (
                "/Applications/CantaBox.app/Contents/MacOS/cantabox-gui",
                false,
            ),
            // 开发机的编译目录在另一个卷上，不能被误伤
            (
                "/Volumes/AppleDisk/Project/cantabox-gui/target/release/cantabox-gui",
                false,
            ),
            ("", false),
        ] {
            assert_eq!(translocated(exe), want, "{exe}");
        }
    }

    /// 开关状态 = 启动项在且指向当前程序
    #[test]
    fn autostart_entry_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        // 上级目录可能还不存在（新账户没有 LaunchAgents、autostart）
        let p = d.path().join("LaunchAgents/x.plist");
        assert!(!entry_matches(&p, "mine"));
        set_entry(&p, Some("mine")).unwrap();
        assert!(entry_matches(&p, "mine"));
        // launchd 不加载组或其他人可写的 plist（umask 为 002 的机器上会写成这样）
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o022, 0, "{mode:o}");
        }
        // 程序挪了位置：旧项还在，但指向别处，算关
        assert!(!entry_matches(&p, "moved"));
        set_entry(&p, None).unwrap();
        assert!(!p.exists());
        set_entry(&p, None).unwrap();
    }

    /// Windows 上 `.js` 的默认关联是脚本宿主，走默认关联就是执行它
    #[test]
    fn editor_never_executes_the_script() {
        for (os, program, args) in [
            ("macos", "open", &["-t"][..]),
            ("windows", "notepad.exe", &[]),
            ("linux", "xdg-open", &[]),
        ] {
            assert_eq!(editor(os), (program, args), "{os}");
        }
    }

    /// 网址不能经 shell：`cmd /c start` 会把地址里的 `&` 之类当命令解释
    #[test]
    fn browser_opens_without_a_shell() {
        for (os, program, args) in [
            ("macos", "open", &[][..]),
            ("windows", "rundll32.exe", &["url.dll,FileProtocolHandler"]),
            ("linux", "xdg-open", &[]),
        ] {
            let (got, got_args) = browser(os);
            assert!(got.ends_with(program), "{os}: {}", got.display());
            assert_eq!(got_args, args, "{os}");
        }
        // Windows 不按名字找：程序目录里放个同名文件就能顶替
        assert!(
            browser("windows")
                .0
                .parent()
                .is_some_and(|p| p.ends_with("System32"))
        );
    }

    #[test]
    fn file_manager_is_the_systems_own() {
        for (os, program) in [
            ("macos", "/usr/bin/open"),
            // 不在 System32 里
            ("windows", "explorer.exe"),
            ("linux", "xdg-open"),
        ] {
            let got = file_manager(os);
            assert!(got.ends_with(program), "{os}: {}", got.display());
        }
        // Windows 不按名字找，理由同上
        let windows = file_manager("windows");
        let system32 = windows::system32("x.exe");
        assert_eq!(windows.parent(), system32.parent().unwrap().parent());
    }

    /// 打不开要说出来。不真的打开：一个目录不在，一个程序不在
    #[test]
    fn a_folder_that_cannot_be_opened() {
        let d = tempfile::tempdir().unwrap();
        let gone = d.path().join("没有这个目录");
        let e = open_dir_with(Path::new("/没有这个程序"), &gone).unwrap_err();
        assert!(e.contains("目录不存在"), "{e}");
        let e = open_dir_with(Path::new("/没有这个程序"), d.path()).unwrap_err();
        assert!(e.contains("没有这个程序"), "{e}");
    }

    #[test]
    fn now_hms_shape() {
        let t = now_hms();
        let parts: Vec<u32> = t.split(':').map(|p| p.parse().unwrap()).collect();
        assert_eq!((t.len(), parts.len()), (8, 3), "{t}");
        assert!(parts[0] < 24 && parts[1] < 60 && parts[2] < 61, "{t}");
        // 用的是本地时间：和系统 `date` 差不超过几秒
        #[cfg(unix)]
        {
            let out = std::process::Command::new("date")
                .arg("+%H %M %S")
                .output()
                .unwrap();
            let d: Vec<u32> = String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .map(|p| p.parse().unwrap())
                .collect();
            let secs = |v: &[u32]| (v[0] * 3600 + v[1] * 60 + v[2]) as i64;
            let diff = (secs(&parts) - secs(&d)).rem_euclid(86400);
            assert!(diff.min(86400 - diff) <= 3, "{t} {d:?}");
        }
    }

    #[test]
    fn now_local_shape() {
        #[cfg(unix)]
        let today = || {
            let out = std::process::Command::new("date").arg("+%F").output();
            String::from_utf8_lossy(&out.unwrap().stdout)
                .trim()
                .to_string()
        };
        #[cfg(unix)]
        let before = today();
        let t = now_local();
        let shape: String = t
            .chars()
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect();
        assert_eq!(shape, "0000-00-00 00:00:00", "{t}");
        // 正好跨过零点时前后两次的日期不一样
        #[cfg(unix)]
        assert!(t.starts_with(&before) || t.starts_with(&today()), "{t}");
    }

    #[test]
    fn sh_quote_cases() {
        assert_eq!(sh_quote("a b'c"), "'a b'\\''c'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("plain"), "'plain'");
    }

    /// 真交给 sh 解析再回显：引号规则写错的话，这里比字符串比较先炸
    #[cfg(unix)]
    #[test]
    fn sh_quote_survives_real_shell() {
        for s in ["a b'c", "''", "$HOME `id` \"x\" \\ ;", "中 文\n换行", "a'"] {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("printf %s {}", sh_quote(s))])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), s, "{s:?}");
        }
    }

    #[test]
    fn owner_shapes() {
        for ok in ["0", "501", "4294967295"] {
            assert!(is_uid(ok), "{ok}");
        }
        for bad in [
            "",
            "-1",
            "4294967296",
            "5 1",
            "501\n",
            "0x1f",
            "+5",
            "５０１",
        ] {
            assert!(!is_uid(bad), "{bad:?}");
        }
        for ok in [
            "S-1-5-21-1004336348-1177238915-682003330-1000",
            "S-1-5-18",
            "S-1-12-1-1-2-3-4",
        ] {
            assert!(is_sid(ok), "{ok}");
        }
        for bad in [
            "",
            "S-1-",
            "S-1--5",
            "S-1-5-",
            "S-1-5--18",
            "S-2-5-18",
            "s-1-5-18",
            "S-1-5-18 ",
            "S-1-5-18'",
            "S-1-5-18\"; calc",
            "S-1-5-1８",
        ] {
            assert!(!is_sid(bad), "{bad:?}");
        }
        // 当前平台只认自己的写法：Windows 的服务不会被塞一个 uid，反之亦然
        assert_eq!(valid_owner("501"), !cfg!(windows));
        assert_eq!(valid_owner("S-1-5-18"), cfg!(windows));
    }

    /// 家目录是空串或 `/` 时复制源成了根，会把整个根目录以管理员身份复制进服务目录
    #[test]
    fn install_refuses_bad_input() {
        for bad in ["", "/", "relative/mihomo"] {
            let e = check_user_home(Path::new(bad)).unwrap_err();
            assert!(e.contains("mihomo 目录"), "{bad:?}: {e}");
        }
        let a = |home: &str, owner: &str| InstallArgs {
            exe: "/x".into(),
            mihomo: "/x".into(),
            singbox: "/x".into(),
            user_mihomo_home: home.into(),
            owner: owner.into(),
        };
        // 不合法的安装者在到达任何平台实现之前就被拒（不会弹授权框）
        let ok_home = if cfg!(windows) {
            r"C:\ok\mihomo"
        } else {
            "/ok/mihomo"
        };
        let e = install_service(&a(ok_home, "5; reboot")).unwrap_err();
        assert!(e.contains("安装者"), "{e}");
        let e = install_service(&a("/", "501")).unwrap_err();
        assert!(e.contains("mihomo 目录"), "{e}");
    }
}
