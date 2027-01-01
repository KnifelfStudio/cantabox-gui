//! Windows 的 TUN 服务（3b 设计 §5）：SCM 服务 + 命名管道 ACL + UAC 提权安装。
use crate::platform::{InstallArgs, is_sid, xml_escape};
#[cfg(windows)]
use std::path::Path;

/// 命名管道。点号让它不可能与托盘↔窗口之间的 `cantabox-gui-<用户名>` 重名（后者点号位置是连字符）
pub const SERVICE_SOCKET: &str = r"\\.\pipe\cantabox-gui.service";
pub const SERVICE_NAME: &str = "CantaBoxTun";

/// 当前用户的一种链接的打开方式（`HKCU` 下）
#[cfg(any(windows, test))]
fn link_key(scheme: &str) -> String {
    format!(r"Software\Classes\{scheme}")
}
/// 开机启动的注册表项（`HKCU` 下），值名 `CantaBox`
#[cfg(any(windows, test))]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Run 项的值是一条命令行，路径要带引号（Windows 路径里不会有 `"`）
pub fn run_value(exe: &str) -> String {
    format!("\"{exe}\"")
}

/// 开机启动用登录时触发的计划任务：`Run` 项会被系统排到登录后好一阵才起。
/// 任务库是整台机器共用的，名字带上 SID，两个用户不撞
#[cfg(windows)]
fn task_name(sid: &str) -> String {
    format!("CantaBox-{sid}")
}

/// 任务指着哪个程序的记号，放在说明里。全是 ASCII：`schtasks` 按控制台代码页输出，中文路径会花
fn task_mark(exe: &str) -> String {
    format!("cantabox:{}", crate::update::sha256(exe.as_bytes()))
}

/// 缺省值里会坏事的几项写死：优先级 7 低于正常、跑满三天被停掉、用电池时不启动
#[cfg_attr(not(windows), allow(dead_code))]
fn task_xml(exe: &str, sid: &str) -> String {
    let (mark, exe) = (task_mark(exe), xml_escape(exe));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>{mark}</Description></RegistrationInfo>
  <Triggers><LogonTrigger><UserId>{sid}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author">
    <UserId>{sid}</UserId>
    <LogonType>InteractiveToken</LogonType>
    <RunLevel>LeastPrivilege</RunLevel>
  </Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command></Exec></Actions>
</Task>
"#
    )
}

/// `schtasks /query /xml` 的输出是不是指着 `exe`、且没被停用。输出可能是 UTF-16：去掉 0 再找
#[cfg_attr(not(windows), allow(dead_code))]
fn task_is_ours(out: &[u8], exe: &str) -> bool {
    let bytes: Vec<u8> = out.iter().copied().filter(|b| *b != 0).collect();
    let text = String::from_utf8_lossy(&bytes);
    text.contains(&task_mark(exe)) && !text.contains("<Enabled>false</Enabled>")
}

/// 任务管理器“启动应用”里的开关（没有文档，实际如此）：第一个字节是奇数 = 停用
#[cfg_attr(not(windows), allow(dead_code))]
fn startup_disabled(value: &[u8]) -> bool {
    value.first().is_some_and(|b| b & 1 == 1)
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[cfg(windows)]
pub fn autostart_enabled(exe: &str) -> bool {
    run_entry_is(exe) || task_output().is_some_and(|out| task_is_ours(&out, exe))
}

/// 老版本写的、以及计划任务建不成时退回的 `Run` 项
#[cfg(windows)]
fn run_entry_is(exe: &str) -> bool {
    reg_get_sz(RUN_KEY, "CantaBox").is_some_and(|v| v == run_value(exe))
}

#[cfg(windows)]
fn own_sid() -> Result<&'static str, String> {
    static SID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(sid) = SID.get() {
        return Ok(sid);
    }
    let sid = current_owner()?;
    Ok(SID.get_or_init(|| sid))
}

#[cfg(windows)]
fn schtasks(args: &[&std::ffi::OsStr]) -> std::io::Result<std::process::Output> {
    quiet(&mut std::process::Command::new(system32("schtasks.exe")))
        .args(args)
        .output()
}

/// 我们那个任务的定义；没有这个任务是 None
#[cfg(windows)]
fn task_output() -> Option<Vec<u8>> {
    let name = task_name(own_sid().ok()?);
    let out = schtasks(&[
        "/query".as_ref(),
        "/tn".as_ref(),
        name.as_ref(),
        "/xml".as_ref(),
    ]);
    out.ok().filter(|o| o.status.success()).map(|o| o.stdout)
}

#[cfg(windows)]
fn create_task(exe: &str) -> Result<(), String> {
    let sid = own_sid()?;
    let cannot = |e: String| {
        trf!(
            "建计划任务失败：{e}",
            "Cannot create the scheduled task: {e}"
        )
    };
    // `schtasks` 要 UTF-16
    let xml: Vec<u8> = std::iter::once(0xfeff)
        .chain(task_xml(exe, sid).encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let file = std::env::temp_dir().join(format!("cantabox-task-{}.xml", std::process::id()));
    std::fs::write(&file, xml).map_err(|e| cannot(e.to_string()))?;
    let name = task_name(sid);
    let out = schtasks(&[
        "/create".as_ref(),
        "/tn".as_ref(),
        name.as_ref(),
        "/xml".as_ref(),
        file.as_os_str(),
        "/f".as_ref(),
    ]);
    let _ = std::fs::remove_file(&file);
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(cannot(
            String::from_utf8_lossy(&o.stderr).trim().to_string(),
        )),
        Err(e) => Err(cannot(e.to_string())),
    }
}

/// 本来就没有也算删掉了
#[cfg(windows)]
fn delete_task() -> Result<(), String> {
    if task_output().is_none() {
        return Ok(());
    }
    let name = task_name(own_sid()?);
    let out = schtasks(&[
        "/delete".as_ref(),
        "/tn".as_ref(),
        name.as_ref(),
        "/f".as_ref(),
    ]);
    match out {
        Ok(o) if o.status.success() => Ok(()),
        _ => Err(tr!("删计划任务失败", "Cannot delete the scheduled task").into()),
    }
}

/// 老版本开着的是 `Run` 项：换成计划任务。在任务管理器里停用了的不动；换不成就留着原样
#[cfg(windows)]
pub fn migrate_autostart(exe: &str) {
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    let disabled = reg_get_binary(APPROVED, "CantaBox").is_some_and(|v| startup_disabled(&v));
    if run_entry_is(exe) && !disabled && create_task(exe).is_ok() {
        reg_delete(RUN_KEY, "CantaBox");
    }
}

/// 打开链接的命令行，`%1` 是链接
#[cfg_attr(not(windows), allow(dead_code))]
fn link_command(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

// ponytail: 用户在系统设置里给链接选过程序的话（UserChoice，带校验值、别的程序写不了），以那个为准，
// 这里仍会说“已经是我们”。真有人碰到再去读它
#[cfg(windows)]
pub fn links_ours(exe: &str, scheme: &str) -> bool {
    reg_get_sz(&format!(r"{}\shell\open\command", link_key(scheme)), "")
        .is_some_and(|v| v == link_command(exe))
}

#[cfg(windows)]
pub fn claim_links(exe: &str, scheme: &str) -> Result<(), String> {
    let command = link_command(exe);
    let key = link_key(scheme);
    let title = format!("URL:{scheme}");
    for (key, name, value) in [
        (key.clone(), "", &*title),
        // 有这个值系统才当它是网址协议
        (key.clone(), "URL Protocol", ""),
        (format!(r"{key}\shell\open\command"), "", &*command),
    ] {
        let code = reg_set(&key, name, Reg::Sz(value));
        if code != 0 {
            return Err(trf!(
                "设为默认失败：错误 {code}",
                "Cannot make it the default: error {code}"
            ));
        }
    }
    Ok(())
}

/// 取消登记。只删还指着我们的：用户后来可能把它交给了别的程序
#[cfg(windows)]
pub fn release_links(exe: &str, scheme: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
    if !links_ours(exe, scheme) {
        return Ok(());
    }
    let key = wide(&link_key(scheme));
    // SAFETY: 键名以 0 结尾
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) } {
        0 => Ok(()),
        code => Err(trf!(
            "取消关联失败：错误 {code}",
            "Cannot remove the link association: error {code}"
        )),
    }
}

#[cfg(not(windows))]
pub fn release_links(_exe: &str, _scheme: &str) -> Result<(), String> {
    Err(tr!("只有 Windows 需要这样做", "Only Windows needs this").into())
}

/// 占住一个名字，别的进程占着时是 None。放开返回的东西或进程没了，系统就收回。
/// 句柄缺省不给子进程继承，托盘被杀后留下的内核不会替它占着
#[cfg(windows)]
pub fn own_name(name: &str) -> Option<Box<dyn std::any::Any>> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name = wide(name);
    // SAFETY: 名字以 0 结尾；错误码紧接着读，中间没有别的调用
    let (handle, code) = unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        (handle, GetLastError())
    };
    if handle.is_null() {
        // 占着它的是提了权的：打不开，但是有。别的错误说不准，不拦
        return (code != ERROR_ACCESS_DENIED).then(|| Box::new(()) as _);
    }
    // SAFETY: 刚建的句柄，只有这里拿着
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    (code != ERROR_ALREADY_EXISTS).then(|| Box::new(handle) as _)
}

/// 读 `HKCU\<key>` 下的一个字符串，读不到是 None。
/// 直接调注册表 API 而不是 `reg.exe`：它的输出是本地代码页，中文用户名的路径读回来是乱码
#[cfg(windows)]
pub fn reg_get_sz(key: &str, name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let (key, name) = (wide(key), wide(name));
    let mut buf = vec![0u16; 32768];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: 名字都以 0 结尾；`bytes` 是 `buf` 的字节长度，函数最多写这么多
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    let len = buf.iter().position(|c| *c == 0).unwrap_or(0);
    (code == 0).then(|| String::from_utf16_lossy(&buf[..len]))
}

/// 读 `HKCU\<key>` 下的一个二进制值，读不到是 None
#[cfg(windows)]
fn reg_get_binary(key: &str, name: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW,
    };
    let (key, name) = (wide(key), wide(name));
    let mut buf = vec![0u8; 64];
    let mut bytes = buf.len() as u32;
    // SAFETY: 名字都以 0 结尾；`bytes` 是 `buf` 的长度，函数最多写这么多
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    buf.truncate(bytes as usize);
    (code == 0).then_some(buf)
}

/// 读 `HKCU\<key>` 下的一个整数，读不到是 None
#[cfg(windows)]
pub fn reg_get_dword(key: &str, name: &str) -> Option<u32> {
    reg_dword(
        windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
        key,
        name,
    )
}

/// 进程什么时候起的（1601 年起的 100 纳秒数）。没有这个进程、已经死了是 None
#[cfg(windows)]
pub fn process_started(pid: u32) -> Option<u64> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: 句柄只在这里用，`OwnedHandle` 负责关；几个输出都是本地变量
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let handle = OwnedHandle::from_raw_handle(handle);
        let (mut code, mut t) = (0, [FILETIME::default(); 4]);
        let [created, exited, kernel, user] = &mut t;
        let ok = GetExitCodeProcess(handle.as_raw_handle(), &mut code) != 0
            && GetProcessTimes(handle.as_raw_handle(), created, exited, kernel, user) != 0;
        let started = u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime);
        // 有人还拿着句柄的话，死了的也打得开
        (ok && code == STILL_ACTIVE as u32).then_some(started)
    }
}

/// 系统禁用了 IPv6：TUN 网卡加不上 IPv6 地址
#[cfg(windows)]
pub fn no_ipv6() -> bool {
    ipv6_off(reg_dword(
        windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters",
        "DisabledComponents",
    ))
}

/// 微软文档里 0x10 这一位管隧道（6to4、Teredo 这类）以外的所有网卡；缺省没有这个值
fn ipv6_off(disabled_components: Option<u32>) -> bool {
    disabled_components.is_some_and(|n| n & 0x10 != 0)
}

#[cfg(windows)]
fn reg_dword(
    root: windows_sys::Win32::System::Registry::HKEY,
    key: &str,
    name: &str,
) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RRF_RT_REG_DWORD, RegGetValueW};
    let (key, name) = (wide(key), wide(name));
    let (mut n, mut bytes) = (0u32, 4u32);
    // SAFETY: 名字都以 0 结尾；`bytes` 是 `n` 的字节长度
    let code = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut n).cast(),
            &mut bytes,
        )
    };
    (code == 0).then_some(n)
}

/// 告诉正在跑的程序系统代理变了；不通知的话部分程序要重开才生效
#[cfg(windows)]
pub fn proxy_changed() {
    use windows_sys::Win32::Networking::WinInet::{
        INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED, InternetSetOptionW,
    };
    for option in [INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH] {
        // SAFETY: 这两项都不带数据，句柄为空表示对整个系统
        unsafe { InternetSetOptionW(std::ptr::null(), option, std::ptr::null(), 0) };
    }
}

#[cfg(windows)]
pub enum Reg<'a> {
    Sz(&'a str),
    Dword(u32),
}

/// 写 `HKCU\<key>` 下的一个值，返回 Windows 错误码（0 = 成功）。
/// 不用 `reg.exe`：关系统代理发生在注销、关机途中，那时系统可能不让再起进程
#[cfg(windows)]
pub fn reg_set(key: &str, name: &str, value: Reg) -> u32 {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RegSetKeyValueW,
    };
    let (key, name) = (wide(key), wide(name));
    let (ty, data) = match value {
        Reg::Sz(s) => (
            REG_SZ,
            wide(s).iter().flat_map(|c| c.to_le_bytes()).collect(),
        ),
        Reg::Dword(n) => (REG_DWORD, n.to_le_bytes().to_vec()),
    };
    // SAFETY: 名字都以 0 结尾；`data` 是字节，长度就是它的字节数（字符串含结尾 0）
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            ty,
            data.as_ptr().cast(),
            data.len() as u32,
        )
    }
}

/// 删 `HKCU\<key>` 下的一个值，返回 Windows 错误码。本来就没有也算删掉了
#[cfg(windows)]
pub fn reg_delete(key: &str, name: &str) -> u32 {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyValueW};
    let (key, name) = (wide(key), wide(name));
    // SAFETY: 两个字符串都以 0 结尾
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) } {
        ERROR_FILE_NOT_FOUND => 0,
        code => code,
    }
}

#[cfg(windows)]
pub fn set_autostart(exe: &str, on: bool) -> Result<(), String> {
    let code = if !on {
        delete_task()?;
        reg_delete(RUN_KEY, "CantaBox")
    } else if create_task(exe).is_ok() {
        // 两个都在会起两遍
        reg_delete(RUN_KEY, "CantaBox")
    } else {
        // 建不了任务（组策略之类）：照原来的写 `Run` 项，晚点起总比不起强
        reg_set(RUN_KEY, "CantaBox", Reg::Sz(&run_value(exe)))
    };
    if code == 0 {
        Ok(())
    } else {
        Err(trf!(
            "写开机启动项失败：错误 {code}",
            "Cannot write the start-at-login entry: error {code}"
        ))
    }
}

#[cfg(windows)]
const SESSION_CLASS: &str = "CantaBoxSessionEnd";
#[cfg(windows)]
static ON_SESSION_END: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
unsafe extern "system" fn session_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    w: windows_sys::Win32::Foundation::WPARAM,
    l: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, WM_ENDSESSION, WM_QUERYENDSESSION,
    };
    match msg {
        WM_QUERYENDSESSION => 1,
        // wParam 为 0：别的程序拦下了注销，会话不结束
        WM_ENDSESSION if w == 0 => 0,
        WM_ENDSESSION => {
            if let Some(f) = ON_SESSION_END.get() {
                f();
            }
            0
        }
        // SAFETY: 参数原样来自系统
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

/// “设置 → 辅助功能 → 视觉效果 → 动画效果”关掉了。读不到就当没关
#[cfg(windows)]
pub fn reduce_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut on: windows_sys::core::BOOL = 1;
    // SAFETY: 这一项写回一个 BOOL，指针指着的就是
    let read =
        unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut on).cast(), 0) };
    read != 0 && on == 0
}

/// 注销、关机时调用 `f`（系统只等几秒）。没有别的通知渠道：GUI 程序收不到控制台事件，会话结束时
/// 系统给每个顶层窗口发消息，之后直接结束进程。所以自己建一个不显示的顶层窗口
/// （只收消息的窗口 `HWND_MESSAGE` 收不到这种广播），在单独的线程里等
#[cfg(windows)]
pub fn on_session_end(f: impl Fn() + Send + Sync + 'static) {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, WNDCLASSW,
        WS_OVERLAPPED,
    };
    if ON_SESSION_END.set(Box::new(f)).is_err() {
        return;
    }
    // SAFETY: 类名以 0 结尾、活到线程结束；结构体清零后只填必要的几项；窗口和消息循环在同一个线程
    std::thread::spawn(|| unsafe {
        let class = wide(SESSION_CLASS);
        let instance = GetModuleHandleW(std::ptr::null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(session_proc);
        wc.hInstance = instance;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            eprintln!("cantabox-gui: 注销时不会自动关系统代理：建不了窗口");
            return;
        }
        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&m);
        }
    });
}

fn install_steps() -> [&'static str; 6] {
    [
        tr!("停掉旧服务", "stopping the old service"),
        tr!("创建目录与权限", "creating directories and permissions"),
        tr!("复制程序与内核", "copying the program and cores"),
        tr!("复制地理数据", "copying geo data"),
        tr!("注册服务", "registering the service"),
        tr!("启动服务", "starting the service"),
    ]
}
fn uninstall_steps() -> [&'static str; 2] {
    [
        tr!("停止并删除服务", "stopping and deleting the service"),
        tr!("删除服务目录", "deleting the service directory"),
    ]
}

// ---- 纯函数：Base64、PowerShell 脚本、SDDL ----

/// 标准 Base64（带填充）。PowerShell 的 `-EncodedCommand`、脚本里的字符串、WebDAV 的认证头都用它，
/// 为这点用处不引依赖（新依赖要有理由，见 CLAUDE.md）
pub(crate) fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(c.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(c.get(2).copied().unwrap_or(0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `-EncodedCommand` 要的是 UTF-16LE 再 Base64
pub(crate) fn encoded_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    b64(&bytes)
}

/// 在 PowerShell 脚本里以字符串表达式嵌入任意文本。路径一律走 Base64 再在脚本里解码：
/// PowerShell 把 `‘ ’ ‚ ‛` 也当单引号，单引号字符串的转义规则靠不住，Base64 里没有这类字符
fn ps_str(s: &str) -> String {
    format!("(Dec '{}')", b64(s.as_bytes()))
}

/// 脚本公共头：`Dec` 解码嵌入的字符串，`Ck` 在原生命令（icacls、sc、robocopy 之外的）失败时抛错，
/// `$s` 记当前步骤，失败时把 `100 + $s` 作为退出码传回（提权的 PowerShell 的 stderr 托盘读不到）
///
/// 模块只从系统目录装载：应用从 PowerShell 7 的终端里打开时，模块路径会一路传进来，7 的模块排在前面，
/// 5.1 照它的清单装出来的缺 `Get-FileHash`（CI 实测）；提权的脚本也不该去用户写得了的目录里找模块
const PS_HEAD: &str = r"$env:PSModulePath = $PSHOME + '\Modules'
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$s = 0
function Dec($b) { [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($b)) }
function Ck { if ($LASTEXITCODE -ne 0) { throw ('exit code ' + $LASTEXITCODE) } }
try {
";

/// 失败时：写一条应用程序日志方便事后查（尽力而为，不能因此改变退出码），然后以 `100 + 步骤` 退出
const PS_TAIL: &str = r"  exit 0
} catch {
  try {
    New-EventLog -LogName Application -Source CantaBox -ErrorAction SilentlyContinue
    Write-EventLog -LogName Application -Source CantaBox -EntryType Error -EventId 1 -Message ('step ' + $s + ': ' + $_.Exception.Message)
  } catch {}
  exit (100 + $s)
}
";

/// 提权运行的安装脚本（PowerShell 5.1）。重复执行 = 升级/重装。
/// 目录全放在 `%ProgramFiles%\CantaBox`：标准用户在 Program Files 下建不了目录，
/// 所以没有“用户预先建好同名目录、自己是属主”的路径（放 ProgramData 就有，属主随时能改回 ACL）。
/// `mihomo\`、`singbox\` 是内核家目录，去掉继承、只留 SYSTEM 与 Administrators；`bin\` 沿用 Program Files 的默认（人人可读、仅管理员可写）。
// ponytail: 信任前提同 macOS（3a 设计 §4.1）：复制来源都在用户可写路径上，用户点授权时那里是什么就以管理员装什么，
// 没有签名挡不住（6a 决定暂不签名）。应用若装在 `%ProgramFiles%\CantaBox\bin\`，`Copy-Item` 会拷到自己头上而失败，打包阶段一并处理。
pub fn install_script(a: &InstallArgs) -> String {
    let (exe, mihomo, singbox, home) = (
        ps_str(&a.exe.to_string_lossy()),
        ps_str(&a.mihomo.to_string_lossy()),
        ps_str(&a.singbox.to_string_lossy()),
        ps_str(&a.user_mihomo_home.to_string_lossy()),
    );
    let owner = ps_str(&a.owner);
    format!(
        r#"{PS_HEAD}  $name = '{SERVICE_NAME}'
  $root = Join-Path $env:ProgramFiles 'CantaBox'
  $bin = Join-Path $root 'bin'
  $s = 1
  if (Get-Service -Name $name -ErrorAction SilentlyContinue) {{
    sc.exe stop $name | Out-Null
    for ($i = 0; $i -lt 40 -and (Get-Service -Name $name).Status -ne 'Stopped'; $i++) {{ Start-Sleep -Milliseconds 500 }}
    if ((Get-Service -Name $name).Status -ne 'Stopped') {{ throw 'service did not stop' }}
  }}
  $s = 2
  New-Item -ItemType Directory -Force -Path $root, $bin | Out-Null
  foreach ($h in 'mihomo', 'singbox') {{
    $d = Join-Path $root $h
    New-Item -ItemType Directory -Force -Path $d | Out-Null
    icacls.exe $d /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Null; Ck
  }}
  $s = 3
  $mihomo = {mihomo}
  $singbox = {singbox}
  Copy-Item -LiteralPath {exe} -Destination (Join-Path $bin 'cantabox-gui.exe') -Force
  Copy-Item -LiteralPath $mihomo -Destination (Join-Path $bin 'mihomo.exe') -Force
  Copy-Item -LiteralPath $singbox -Destination (Join-Path $bin 'sing-box.exe') -Force
  foreach ($d in (Split-Path -Parent $mihomo), (Split-Path -Parent $singbox)) {{
    Get-ChildItem -LiteralPath $d -File | Where-Object {{ $_.Name -ieq 'wintun.dll' -or $_.Name -ilike 'libcronet*.dll' }} | Copy-Item -Destination $bin -Force
  }}
  $s = 4
  $u = {home}
  if (Test-Path -LiteralPath $u -PathType Container) {{
    robocopy.exe $u (Join-Path $root 'mihomo') /E /XJ /XF candidate.yaml good.yaml *.log cache.db /NFL /NDL /NJH /NJS /NP | Out-Null
    if ($LASTEXITCODE -ge 8) {{ throw ('robocopy ' + $LASTEXITCODE) }}
  }}
  $s = 5
  $bp = '"' + (Join-Path $bin 'cantabox-gui.exe') + '" service --owner-sid ' + {owner}
  if (Get-Service -Name $name -ErrorAction SilentlyContinue) {{
    $r = Get-CimInstance -ClassName Win32_Service | Where-Object {{ $_.Name -eq $name }} | Invoke-CimMethod -MethodName Change -Arguments @{{ PathName = $bp; StartMode = 'Automatic' }}
    if ($r.ReturnValue -ne 0) {{ throw ('Change ' + $r.ReturnValue) }}
  }} else {{
    New-Service -Name $name -BinaryPathName $bp -DisplayName 'CantaBox TUN Service' -Description 'Starts and stops the proxy kernel for CantaBox (TUN mode).' -StartupType Automatic | Out-Null
  }}
  sc.exe failure $name reset= 60 actions= restart/1000/restart/1000/restart/5000 | Out-Null; Ck
  $s = 6
  Start-Service -Name $name
{PS_TAIL}"#
    )
}

/// 提权运行的卸载脚本：停并删服务、删服务目录。别的东西（用户数据）不碰
pub fn uninstall_script() -> String {
    format!(
        r#"{PS_HEAD}  $name = '{SERVICE_NAME}'
  $root = Join-Path $env:ProgramFiles 'CantaBox'
  $s = 1
  if (Get-Service -Name $name -ErrorAction SilentlyContinue) {{
    sc.exe stop $name | Out-Null
    for ($i = 0; $i -lt 40 -and (Get-Service -Name $name).Status -ne 'Stopped'; $i++) {{ Start-Sleep -Milliseconds 500 }}
    if ((Get-Service -Name $name).Status -ne 'Stopped') {{ throw 'service did not stop' }}
    sc.exe delete $name | Out-Null; Ck
  }}
  $s = 2
  for ($i = 0; $i -lt 10 -and (Test-Path -LiteralPath $root); $i++) {{
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $root) {{ Start-Sleep -Milliseconds 500 }}
  }}
  if (Test-Path -LiteralPath $root) {{ throw 'cannot remove service directory' }}
{PS_TAIL}"#
    )
}

/// 托盘（非提权）运行的外壳脚本：用 UAC 起一个提权的 PowerShell 跑 `script`，把它的退出码原样带回。
/// 脚本以 `-EncodedCommand` 内联交给提权进程，不落临时文件：落盘的话，授权到执行之间同用户进程可以替换它（3a 设计 §4.1）。
/// UAC 被取消时 `Start-Process` 抛 Win32 错误 1223（`ERROR_CANCELLED`），原样作为退出码；别的启动失败退出 2
pub fn launcher_script(script: &str) -> String {
    format!(
        r"try {{
  $p = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', '{}'
  exit $p.ExitCode
}} catch {{
{LAUNCH_FAILED}",
        encoded_command(script)
    )
}

/// UAC 被取消是 1223，别的启动失败是 2
const LAUNCH_FAILED: &str = r"  $e = $_.Exception
  while ($e.InnerException) { $e = $e.InnerException }
  if ($e -is [ComponentModel.Win32Exception] -and $e.NativeErrorCode -eq 1223) { exit 1223 }
  exit 2
}";

/// 提权运行的升级脚本：复制到新目录、核对、等托盘（`tray` 是它的进程号）退出、静默安装。
/// 新目录建的时候就带着权限，只有 SYSTEM 与 Administrators 写得了。属主不给写（`OW`）：
/// 沿用 Program Files 的默认权限的话，属主可能是用户自己，没提权的程序也改得了，核对就白做了。
/// 安装程序在程序还开着时退出码是 2（`RefuseIfOpen`）：窗口和内核比托盘晚一点点才退完，等等再试
pub fn upgrade_script(setup: &str, sha256: &str, tray: u32) -> String {
    let setup = ps_str(setup);
    format!(
        r#"{PS_HEAD}  $d = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) ('CantaBox-upgrade-' + [Guid]::NewGuid())
  try {{
    $s = 1
    $acl = New-Object Security.AccessControl.DirectorySecurity
    $acl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;OW)')
    [IO.Directory]::CreateDirectory($d, $acl) | Out-Null
    $f = Join-Path $d 'setup.exe'
    Copy-Item -LiteralPath {setup} -Destination $f
    $s = 2
    if ((Get-FileHash -LiteralPath $f -Algorithm SHA256).Hash -ne '{sha256}') {{ throw 'sha256 mismatch' }}
    $s = 3
    $t = Get-Process -Id {tray} -ErrorAction SilentlyContinue
    if ($t -and -not $t.WaitForExit(120000)) {{ throw 'CantaBox did not quit' }}
    $s = 4
    for ($i = 0; ; $i++) {{
      $p = Start-Process -FilePath $f -ArgumentList '/S' -Wait -PassThru
      if ($p.ExitCode -eq 0) {{ break }}
      if ($p.ExitCode -ne 2 -or $i -ge 10) {{ throw ('setup exit code ' + $p.ExitCode) }}
      Start-Sleep -Seconds 1
    }}
  }} finally {{
    Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue
  }}
{PS_TAIL}"#
    )
}

/// `upgrade_script` 里 `$s` 各值对应的步骤名
pub fn upgrade_steps() -> [&'static str; 4] {
    [
        tr!("复制安装程序", "copying the installer"),
        tr!("核对安装程序", "checking the installer"),
        tr!("等待 CantaBox 退出", "waiting for CantaBox to quit"),
        tr!("运行安装程序", "running the installer"),
    ]
}

/// 提权运行：放行（或撤销）`sid` 这个用户装的应用商店程序，让它们连得上本机的代理（7f 计划 §5）。
/// - 提权的可能是另一个管理员账户，所以列的是传进来的用户的，不是“当前用户”的；按应用容器的 SID 改，
///   按名字改的话系统会去当前用户那里找。
/// - 应用商店的包名以 13 位的发布者编号结尾；浏览器自己建的沙箱没有，不碰。
/// - 每次改的退出码不看（撤销一个没放行过的也会报错），最后以系统列出来的为准：
///   一个程序都没有退出 3，有 n 个没成退出 2000 + n
fn store_apps_script(sid: &str, allow: bool) -> String {
    let sid = ps_str(sid);
    let (flag, want) = if allow {
        ("-a", "$true")
    } else {
        ("-d", "$false")
    };
    format!(
        r#"{PS_HEAD}  $s = 1
  $root = 'Registry::HKEY_USERS\' + {sid} + '_Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Mappings'
  $apps = @(Get-ChildItem -LiteralPath $root -ErrorAction SilentlyContinue | Where-Object {{ $_.PSChildName -match '^S-1-15-2-[0-9-]+$' -and $_.GetValue('Moniker') -match '_[a-z0-9]{{13}}$' }} | ForEach-Object {{ $_.PSChildName }})
  if ($apps.Count -eq 0) {{ exit 3 }}
  $s = 2
  $tool = Join-Path ([Environment]::SystemDirectory) 'CheckNetIsolation.exe'
  foreach ($a in $apps) {{ & $tool LoopbackExempt {flag} ('-p=' + $a) | Out-Null }}
  $s = 3
  $now = (& $tool LoopbackExempt -s) -split '\s+'
  $bad = @($apps | Where-Object {{ ($now -contains $_) -ne {want} }})
  if ($bad.Count -gt 0) {{ exit (2000 + [Math]::Min($bad.Count, 999)) }}
{PS_TAIL}"#
    )
}

/// `store_apps_script` 的退出码 → 给用户看的文字
fn store_apps_error(code: i32, allow: bool) -> String {
    match code {
        3 => tr!(
            "没有找到应用商店装的程序",
            "No Microsoft Store apps were found"
        )
        .into(),
        2001..=2999 if allow => trf!(
            "有 {} 个程序没有放行成功，其余的可以了",
            "{} apps could not be allowed; the rest are done",
            code - 2000
        ),
        2001..=2999 => trf!(
            "有 {} 个程序没有撤销成功，其余的可以了",
            "{} apps could not be reverted; the rest are done",
            code - 2000
        ),
        _ => exit_error(
            code,
            &[
                tr!("读取应用列表", "listing the apps"),
                tr!("修改设置", "changing the setting"),
                tr!("核对结果", "checking the result"),
            ],
            if allow {
                tr!("放行", "Allowing")
            } else {
                tr!("撤销", "Reverting")
            },
        ),
    }
}

/// 同 `launcher_script`，但授权之后先输出一行 `ready`：安装要等托盘退出，托盘又要等到授权了才能退出
pub fn ready_launcher(script: &str) -> String {
    format!(
        r"try {{
  $p = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -Verb RunAs -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', '{}'
  $h = $p.Handle
  [Console]::Out.WriteLine('ready')
  [Console]::Out.Flush()
  $p.WaitForExit()
  exit $p.ExitCode
}} catch {{
{LAUNCH_FAILED}",
        encoded_command(script)
    )
}

/// 非提权地跑一段外壳脚本的命令行
pub fn powershell(launcher: &str) -> Vec<String> {
    let exe = system32(r"WindowsPowerShell\v1.0\powershell.exe");
    let mut all = vec![exe.to_string_lossy().into_owned()];
    all.extend(
        [
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
        ]
        .map(String::from),
    );
    all.push(launcher.into());
    all
}

fn toast_xml(title: &str, body: &str) -> String {
    let lines = [title, body].into_iter().filter(|s| !s.is_empty());
    let lines: String = lines
        .map(|s| format!("<text>{}</text>", xml_escape(s)))
        .collect();
    format!(r#"<toast><visual><binding template="ToastGeneric">{lines}</binding></visual></toast>"#)
}

// ponytail: 借用 PowerShell 的应用标识，通知的署名是 Windows PowerShell。升级路径：安装时给开始菜单的快捷方式
// 设上自己的 AppUserModelID，这里换成它
pub(crate) fn toast_script(title: &str, body: &str) -> String {
    let xml = ps_str(&toast_xml(title, body));
    format!(
        r"{PS_HEAD}  [void][Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]
  [void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
  $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
  $xml.LoadXml({xml})
  $toast = New-Object Windows.UI.Notifications.ToastNotification $xml
  $from = '{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\WindowsPowerShell\v1.0\powershell.exe'
  [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($from).Show($toast)
{PS_TAIL}"
    )
}

/// 发系统通知的命令
pub fn notification(title: &str, body: &str) -> Vec<String> {
    let exe = system32(r"WindowsPowerShell\v1.0\powershell.exe");
    vec![
        exe.to_string_lossy().into_owned(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-EncodedCommand".into(),
        encoded_command(&toast_script(title, body)),
    ]
}

/// 提权脚本的退出码 → 给托盘看的文字（`steps` 是脚本里 `$s` 各值对应的步骤名，从 1 数起）
pub fn exit_error(code: i32, steps: &[&str], what: &str) -> String {
    let see_log = |e: String| {
        trf!(
            "{e}（详情见事件查看器 → Windows 日志 → 应用程序，来源 CantaBox）",
            "{e} (see Event Viewer → Windows Logs → Application, source CantaBox)"
        )
    };
    match code {
        1223 => tr!("用户取消了授权", "Authorization was cancelled").into(),
        2 => tr!(
            "无法启动提权的 PowerShell",
            "Cannot start an elevated PowerShell"
        )
        .into(),
        1 => tr!(
            "PowerShell 无法解析脚本（版本不兼容？）",
            "PowerShell cannot parse the script (incompatible version?)"
        )
        .into(),
        c if (101..=109).contains(&c) => see_log(match steps.get((c - 101) as usize) {
            Some(step) => trf!("{what}失败：{step}", "{what} failed while {step}"),
            None => trf!("{what}失败（步骤 {}）", "{what} failed (step {})", c - 100),
        }),
        0 => tr!("（成功）", "(succeeded)").into(),
        c => trf!("{what}失败（退出码 {c}）", "{what} failed (exit code {c})"),
    }
}

/// 管道的 DACL：只有 SYSTEM（服务自己）与安装者能打开，别的用户在 `CreateFile` 就被系统拒绝（设计 §8）。
/// `P` = 不继承。不含 Administrators：管理员本来也能读内核，但没有理由让他们的进程直接指挥我们的服务
pub fn pipe_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})")
}

/// `whoami /user /fo csv /nh` 的输出 `"DOMAIN\user","S-1-5-21-…"` → SID
pub fn parse_whoami_sid(out: &str) -> Option<String> {
    let last = out.trim().rsplit(',').next()?;
    let sid = last.trim().trim_matches('"');
    is_sid(sid).then(|| sid.to_string())
}

// ---- 调系统的部分 ----

pub fn install(a: &InstallArgs) -> Result<(), String> {
    run_privileged(
        &install_script(a),
        &install_steps(),
        tr!("安装", "Installation"),
    )
}

pub fn uninstall() -> Result<(), String> {
    run_privileged(
        &uninstall_script(),
        &uninstall_steps(),
        tr!("卸载", "Uninstallation"),
    )
}

/// 放行或撤销当前用户装的应用商店程序。弹 UAC，会阻塞到用户操作完
#[cfg(windows)]
pub fn store_apps(allow: bool) -> Result<(), String> {
    match elevate(&store_apps_script(&current_owner()?, allow))? {
        0 => Ok(()),
        code => Err(store_apps_error(code, allow)),
    }
}

#[cfg(not(windows))]
pub fn store_apps(_allow: bool) -> Result<(), String> {
    Err(tr!("只有 Windows 需要这样做", "Only Windows needs this").into())
}

/// 系统目录里的程序，不从 PATH 或程序目录找
pub(crate) fn system32(exe: &str) -> std::path::PathBuf {
    system_root().join("System32").join(exe)
}

pub(crate) fn system_root() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .unwrap_or_else(|| r"C:\Windows".into())
        .into()
}

#[cfg(windows)]
fn quiet(c: &mut std::process::Command) -> &mut std::process::Command {
    std::os::windows::process::CommandExt::creation_flags(c, 0x0800_0000); // CREATE_NO_WINDOW
    c
}

#[cfg(windows)]
fn run_privileged(script: &str, steps: &[&str], what: &str) -> Result<(), String> {
    match elevate(script)? {
        0 => Ok(()),
        code => Err(exit_error(code, steps, what)),
    }
}

/// 弹 UAC 并以管理员执行脚本，给出退出码；会阻塞到用户操作完，调用方放线程里
#[cfg(windows)]
fn elevate(script: &str) -> Result<i32, String> {
    let argv = powershell(&launcher_script(script));
    let out = quiet(std::process::Command::new(&argv[0]).args(&argv[1..]))
        .output()
        .map_err(|e| trf!("无法运行 PowerShell：{e}", "Cannot run PowerShell: {e}"))?;
    out.status
        .code()
        .ok_or_else(|| tr!("PowerShell 异常退出", "PowerShell exited abnormally").into())
}

#[cfg(not(windows))]
fn run_privileged(_script: &str, _steps: &[&str], _what: &str) -> Result<(), String> {
    Err(tr!(
        "Windows 的 TUN 服务只能在 Windows 上安装",
        "The Windows TUN service can only be installed on Windows"
    )
    .into())
}

/// 安装者 SID：托盘用户的，不是提权后的账户的（标准用户在 UAC 里输入管理员密码时二者不同）。
/// 用 `whoami` 取，不引依赖
#[cfg(windows)]
pub fn current_owner() -> Result<String, String> {
    let out = quiet(&mut std::process::Command::new(system32("whoami.exe")))
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .map_err(|e| trf!("无法运行 whoami：{e}", "Cannot run whoami: {e}"))?;
    parse_whoami_sid(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
        tr!(
            "无法确定当前用户的 SID",
            "Cannot determine the SID of the current user"
        )
        .to_string()
    })
}

/// 服务目录在就算注册过（`platform::registered`）。不去问 SCM：状态刷新很频繁，而没装服务正是多数人的常态，
/// 每次起一个 `sc.exe` 不值得。安装脚本先建目录再注册服务、卸载先删服务再删目录，所以目录是够用的痕迹：
/// 装到一半失败、卸载没删干净时目录都还在，托盘因此仍给出“卸载 TUN 服务”
#[cfg(windows)]
pub fn registered() -> bool {
    service_dir().exists()
}

#[cfg(not(windows))]
pub fn registered() -> bool {
    false
}

#[cfg(windows)]
fn service_dir() -> std::path::PathBuf {
    let pf = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    Path::new(&pf).join("CantaBox")
}

/// 给 `service::serve` 用的管道安全描述符（见 `pipe_sddl`）
#[cfg(windows)]
pub fn pipe_security(
    owner: &str,
) -> std::io::Result<interprocess::os::windows::security_descriptor::SecurityDescriptor> {
    if !is_sid(owner) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "owner 必须是 SID",
        ));
    }
    let sddl = widestring::U16CString::from_str(pipe_sddl(owner)).map_err(std::io::Error::other)?;
    interprocess::os::windows::security_descriptor::SecurityDescriptor::deserialize(&sddl)
}

/// 连上的管道是不是该建它的人建的。管道名谁先占就是谁的：本机另一个用户抢先建了同名的，
/// 带节点密码的配置、窗口的令牌就会发给他。属主是 SYSTEM 或管理员的，普通用户造不出来；
/// `mine` = 托盘自己的管道，属主还可以是当前用户
#[cfg(windows)]
pub fn check_pipe_owner(
    conn: &interprocess::local_socket::Stream,
    mine: bool,
) -> std::io::Result<()> {
    use interprocess::local_socket::Stream;
    use std::io::{Error, ErrorKind};
    use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Security::{
        EqualSid, GetKernelObjectSecurity, GetSecurityDescriptorOwner, GetTokenInformation,
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let Stream::NamedPipe(pipe) = conn;
    let pipe = pipe.inner().as_handle().as_raw_handle();
    let done = |ok| {
        if ok == 0 {
            Err(Error::last_os_error())
        } else {
            Ok(())
        }
    };
    // 两样都是一个小结构加一个 SID（最长 68 字节）；按 u64 要，对齐才够
    let (mut sd, mut token_user) = ([0u64; 32], [0u64; 32]);
    let size = size_of_val(&sd) as u32;
    let (mut owner, mut n, mut defaulted) = (std::ptr::null_mut(), 0, 0);
    // SAFETY: 缓冲区大小如实给，写成了才读；`owner`、`me` 指向上面两个数组里，它们活到函数结束
    let trusted = unsafe {
        let sd = sd.as_mut_ptr().cast();
        done(GetKernelObjectSecurity(
            pipe,
            OWNER_SECURITY_INFORMATION,
            sd,
            size,
            &mut n,
        ))?;
        done(GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted))?;
        let system = !owner.is_null()
            && [WinLocalSystemSid, WinBuiltinAdministratorsSid]
                .into_iter()
                .any(|known| IsWellKnownSid(owner, known) != 0);
        system
            || mine && !owner.is_null() && {
                let mut token = std::ptr::null_mut();
                done(OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY,
                    &mut token,
                ))?;
                let token = OwnedHandle::from_raw_handle(token);
                let buf = token_user.as_mut_ptr();
                done(GetTokenInformation(
                    token.as_raw_handle(),
                    TokenUser,
                    buf.cast(),
                    size,
                    &mut n,
                ))?;
                let me = (*buf.cast::<TOKEN_USER>()).User.Sid;
                EqualSid(owner, me) != 0
            }
    };
    if trusted {
        return Ok(());
    }
    let e = tr!(
        "管道是本机另一个用户建的",
        "the pipe was created by another user of this computer"
    );
    Err(Error::new(ErrorKind::PermissionDenied, e))
}

/// 把内核放进 Job Object（`KILL_ON_JOB_CLOSE`）：Windows 不会在父进程死后清子进程，
/// 服务被杀或崩溃时 root 的 TUN 内核会一直留着；放进 Job 后，服务进程的句柄一关系统就终止内核。
/// 绑不上就报错、不让内核留着：宁可 TUN 起不来，也不要一个没人管的 SYSTEM 内核
#[cfg(windows)]
pub fn bind_to_service(child: &std::process::Child) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    // 整个服务进程共用一个 Job；句柄故意不关，随进程结束
    static JOB: OnceLock<Result<usize, String>> = OnceLock::new();
    let job = JOB.get_or_init(|| unsafe {
        let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if h.is_null() {
            return Err(trf!(
                "CreateJobObject 失败：{}",
                "CreateJobObject failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            return Err(trf!(
                "SetInformationJobObject 失败：{}",
                "SetInformationJobObject failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(h as usize)
    });
    let job = job.clone()?;
    let ok = unsafe { AssignProcessToJobObject(job as _, child.as_raw_handle() as _) };
    if ok == 0 {
        return Err(trf!(
            "AssignProcessToJobObject 失败：{}",
            "AssignProcessToJobObject failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// `service` 子命令：向 SCM 报到并阻塞到服务停止
#[cfg(windows)]
pub fn run_service(owner: String) -> Result<(), String> {
    if !is_sid(&owner) {
        return Err(format!("安装者标识不合法：{owner}"));
    }
    let dir = service_dir();
    let opts = crate::service::Opts {
        socket: SERVICE_SOCKET.into(),
        bin_dir: dir.join("bin"),
        dir,
        owner,
        no_tun: false,
        dns: None,
        gateway: None,
    };
    scm::start(opts)
}

#[cfg(windows)]
mod scm {
    use crate::service::{self, Opts};
    use std::ffi::OsString;
    use std::sync::{OnceLock, mpsc};
    use std::time::Duration;
    use windows_service::define_windows_service;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};

    static OPTS: OnceLock<Opts> = OnceLock::new();

    define_windows_service!(ffi_service_main, service_main);

    /// 向 SCM 报到并阻塞到服务停止（宏生成的入口函数是私有的，所以派发要在这个模块里调）
    pub fn start(opts: Opts) -> Result<(), String> {
        OPTS.set(opts)
            .map_err(|_| "service 只能启动一次".to_string())?;
        windows_service::service_dispatcher::start(super::SERVICE_NAME, ffi_service_main).map_err(
            |e| match &e {
                // ERROR_FAILED_SERVICE_CONTROLLER_CONNECT：不是服务管理器拉起的
                windows_service::Error::Winapi(io) if io.raw_os_error() == Some(1063) => {
                    "service 必须由 Windows 服务管理器启动（不要在命令行里手动运行）".to_string()
                }
                _ => format!("无法连接服务管理器：{e}"),
            },
        )
    }

    /// SCM 在后台线程里调它。没有 stdout/stderr，出错写到服务目录里的 service.log
    fn service_main(_args: Vec<OsString>) {
        if let Err(e) = run()
            && let Some(o) = OPTS.get()
        {
            let _ = std::fs::write(o.dir.join("service.log"), e);
        }
    }

    fn run() -> Result<(), String> {
        let opts = OPTS.get().ok_or("缺少启动参数")?.clone();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = service_control_handler::register(super::SERVICE_NAME, move |ev| match ev {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop_tx.send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })
        .map_err(|e| format!("无法注册服务控制处理器：{e}"))?;
        let report = |state, accept, code, checkpoint| {
            let _ = handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: accept,
                exit_code: code,
                checkpoint,
                wait_hint: Duration::from_secs(10),
                process_id: None,
            });
        };
        let none = ServiceControlAccept::empty();
        report(
            ServiceState::StartPending,
            none,
            ServiceExitCode::Win32(0),
            1,
        );
        let served = match service::serve(opts) {
            Ok(s) => s,
            Err(e) => {
                report(
                    ServiceState::Stopped,
                    none,
                    ServiceExitCode::ServiceSpecific(1),
                    0,
                );
                return Err(format!("无法监听管道：{e}"));
            }
        };
        report(
            ServiceState::Running,
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            ServiceExitCode::Win32(0),
            0,
        );
        let _ = stop_rx.recv();
        report(
            ServiceState::StopPending,
            none,
            ServiceExitCode::Win32(0),
            1,
        );
        served.stop_kernel();
        report(ServiceState::Stopped, none, ServiceExitCode::Win32(0), 0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 服务的管道只认 SYSTEM、管理员建的；托盘的还认自己建的
    #[cfg(windows)]
    #[test]
    fn pipes_of_other_users_are_refused() {
        use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Stream, prelude::*};
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        let me = current_owner().unwrap();
        // 属主写明是自己：以管理员身份跑测试时缺省是管理员组
        let sddl = format!("O:{me}{}", pipe_sddl(&me));
        let sddl = widestring::U16CString::from_str(sddl).unwrap();
        let name = format!("cantabox-test-owner-{}", std::process::id());
        let name = name.to_ns_name::<GenericNamespaced>().unwrap();
        let _listener = ListenerOptions::new()
            .name(name.borrow())
            .security_descriptor(SecurityDescriptor::deserialize(&sddl).unwrap())
            .create_sync()
            .unwrap();
        let conn = Stream::connect(name).unwrap();
        check_pipe_owner(&conn, true).unwrap();
        let e = check_pipe_owner(&conn, false).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    }

    /// 真的发一次会话结束消息：取消的注销不算，确定要结束才调
    #[cfg(windows)]
    #[test]
    fn session_end_calls_the_hook() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION,
        };
        static CALLS: AtomicU32 = AtomicU32::new(0);
        on_session_end(|| {
            CALLS.fetch_add(1, Ordering::SeqCst);
        });
        let class = wide(SESSION_CLASS);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let hwnd = loop {
            // SAFETY: 类名以 0 结尾；窗口名不限
            let h = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
            if !h.is_null() {
                break h;
            }
            assert!(std::time::Instant::now() < deadline, "窗口没建起来");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // SAFETY: 窗口是上面刚找到的，参数是普通整数
        let send = |msg, w| unsafe { SendMessageW(hwnd, msg, w, 0) };
        assert_eq!(send(WM_QUERYENDSESSION, 0), 1, "不能拦着用户注销");
        send(WM_ENDSESSION, 0);
        assert_eq!(CALLS.load(Ordering::SeqCst), 0, "注销被取消");
        send(WM_ENDSESSION, 1);
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ipv6_off_cases() {
        for (value, off) in [
            (None, false),
            (Some(0), false),
            // 只是优先用 IPv4
            (Some(0x20), false),
            // 只关隧道接口
            (Some(0x01), false),
            (Some(0x10), true),
            (Some(0x11), true),
            (Some(0xff), true),
            (Some(u32::MAX), true),
        ] {
            assert_eq!(ipv6_off(value), off, "{value:?}");
        }
    }

    /// 只写自己的测试键，不碰真的系统代理
    #[cfg(windows)]
    #[test]
    fn registry_values_roundtrip() {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
        const KEY: &str = r"Software\CantaBoxTest";
        assert_eq!(reg_set(KEY, "s", Reg::Sz("127.0.0.1:7890")), 0);
        assert_eq!(reg_set(KEY, "n", Reg::Dword(1)), 0);
        let (n, no_n) = (reg_get_dword(KEY, "n"), reg_get_dword(KEY, "s"));
        let (s, missing) = (reg_get_sz(KEY, "s"), reg_get_sz(KEY, "没有"));
        let key = wide(KEY);
        // SAFETY: 键名以 0 结尾，只删自己的测试键
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) };
        assert_eq!(s.as_deref(), Some("127.0.0.1:7890"));
        assert_eq!(missing, None);
        assert_eq!((n, no_n), (Some(1), None));
    }

    /// 只删还指着自己的登记：后来交给别的程序的不动。用的是自己的测试链接
    #[cfg(windows)]
    #[test]
    fn links_are_given_back_only_when_ours() {
        const SCHEME: &str = "cantabox-test";
        let (a, b) = (r"C:\a\cantabox-gui.exe", r"C:\b\other.exe");
        claim_links(b, SCHEME).unwrap();
        release_links(a, SCHEME).unwrap();
        assert!(links_ours(b, SCHEME), "删了别人的");
        release_links(b, SCHEME).unwrap();
        assert!(!links_ours(b, SCHEME));
        assert_eq!(reg_get_sz(&link_key(SCHEME), "URL Protocol"), None);
        // 本来就没有
        release_links(b, SCHEME).unwrap();
    }

    /// 占着时别处拿不到，放开就能拿
    #[cfg(windows)]
    #[test]
    fn a_name_has_one_owner() {
        let name = format!(r"Local\CantaBoxTest-{}", std::process::id());
        let first = own_name(&name);
        assert!(first.is_some());
        assert!(own_name(&name).is_none());
        drop(first);
        assert!(own_name(&name).is_some());
    }

    /// 登录时触发、当前用户、普通权限；缺省值里会坏事的几项（低优先级、跑满三天被停、用电池不启动）写死
    #[test]
    fn logon_task_definition() {
        let exe = r"C:\Program Files\A & B\cantabox-gui.exe";
        let xml = task_xml(exe, "S-1-5-21-1-2-3-1001");
        for want in [
            "<LogonTrigger>",
            "<UserId>S-1-5-21-1-2-3-1001</UserId>",
            "<LogonType>InteractiveToken</LogonType>",
            "<RunLevel>LeastPrivilege</RunLevel>",
            "<Priority>5</Priority>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            r"<Command>C:\Program Files\A &amp; B\cantabox-gui.exe</Command>",
        ] {
            assert!(xml.contains(want), "{want}");
        }
        assert!(task_is_ours(xml.as_bytes(), exe));
        // `schtasks` 可能按 UTF-16 输出
        let wide: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(task_is_ours(&wide, exe));
        assert!(!task_is_ours(xml.as_bytes(), r"D:\other.exe"));
        let off = xml.replace("</Settings>", "<Enabled>false</Enabled></Settings>");
        assert!(!task_is_ours(off.as_bytes(), exe), "停用了");
    }

    /// 任务管理器里停用了启动项的，不能因为换成计划任务又给打开
    #[test]
    fn startup_apps_switch_is_respected() {
        for (value, disabled) in [
            (&[2u8, 0, 0, 0][..], false),
            (&[6, 0, 0, 0], false),
            (&[3, 0, 0, 0], true),
            (&[7, 0, 0, 0], true),
            (&[], false),
        ] {
            assert_eq!(startup_disabled(value), disabled, "{value:?}");
        }
    }

    /// 真的建、查、删一遍。只在 CI 上跑：会动当前用户的启动项
    #[cfg(windows)]
    #[test]
    fn logon_task_roundtrip() {
        if std::env::var_os("CI").is_none() {
            return;
        }
        let exe = r"C:\测 试\cantabox-gui.exe";
        set_autostart(exe, true).unwrap();
        assert!(autostart_enabled(exe));
        assert_eq!(reg_get_sz(RUN_KEY, "CantaBox"), None, "退回了 `Run` 项");
        assert!(!autostart_enabled(r"C:\other.exe"));
        set_autostart(exe, false).unwrap();
        assert!(!autostart_enabled(exe));
        // 老版本的 `Run` 项换成任务
        assert_eq!(reg_set(RUN_KEY, "CantaBox", Reg::Sz(&run_value(exe))), 0);
        migrate_autostart(exe);
        assert_eq!(reg_get_sz(RUN_KEY, "CantaBox"), None);
        assert!(autostart_enabled(exe));
        // 卸载程序里删任务的那一句，原样跑一遍。它是 32 位的，起的是 SysWOW64 里的 PowerShell
        let (_, rest) = include_str!("../../packaging/windows/installer.nsi")
            .lines()
            .find_map(|l| l.split_once(r#"-Command "Get-ScheduledTask"#))
            .unwrap();
        let script = rest.trim_end_matches(['`', '"']).replace("$$", "$");
        let powershell = std::path::Path::new(&std::env::var_os("SystemRoot").unwrap())
            .join(r"SysWOW64\WindowsPowerShell\v1.0\powershell.exe");
        let status = std::process::Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("Get-ScheduledTask{script}"))
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!autostart_enabled(exe), "卸载没删掉任务");
    }

    /// 开机启动起来的托盘做应用内升级时先退出、由子进程（收尾进程）接手：计划任务不能在主进程退出时
    /// 把子进程一起结束。只在 CI 上跑；那里没有交互会话，任务改用 SYSTEM 起，别的设置原样
    #[cfg(windows)]
    #[test]
    fn children_outlive_the_logon_task_action() {
        if std::env::var_os("CI").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (script, mark) = (dir.path().join("run.cmd"), dir.path().join("alive"));
        let child = format!(
            "@start \"\" /min cmd /c \"ping -n 8 127.0.0.1 >nul & type nul > \"{}\"\"\r\n",
            mark.display()
        );
        std::fs::write(&script, child).unwrap();
        let xml = task_xml(&script.to_string_lossy(), "S-1-5-18")
            .replace("<LogonType>InteractiveToken</LogonType>", "")
            .replace("<RunLevel>LeastPrivilege</RunLevel>", "");
        let file = dir.path().join("task.xml");
        let utf16: Vec<u8> = std::iter::once(0xfeff)
            .chain(xml.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(&file, utf16).unwrap();
        let name = format!("CantaBoxTest-{}", std::process::id());
        let run = |args: &[&str]| {
            let args: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_ref()).collect();
            let out = schtasks(&args).unwrap();
            assert!(out.status.success(), "{args:?} {out:?}");
        };
        run(&[
            "/create",
            "/tn",
            &name,
            "/xml",
            file.to_str().unwrap(),
            "/f",
        ]);
        run(&["/run", "/tn", &name]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !mark.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        run(&["/delete", "/tn", &name, "/f"]);
        assert!(mark.exists(), "子进程跟着任务一起没了");
    }

    /// 安装程序是静态脚本：卸载应用要删的服务与开机启动项得和这里一致；
    /// 应用不能装进服务目录（卸载服务会整个删掉它）
    #[test]
    fn nsis_installer_agrees_with_the_service_layout() {
        let nsi = include_str!("../../packaging/windows/installer.nsi");
        for line in [
            format!("!define SERVICE \"{SERVICE_NAME}\""),
            r#"!define SERVICE_DIR "$PROGRAMFILES64\CantaBox""#.into(),
            r#"InstallDir "$PROGRAMFILES64\CantaBox GUI""#.into(),
            format!("DeleteRegValue HKCU \"{RUN_KEY}\" \"CantaBox\""),
            r#"nsExec::ExecToLog `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "Get-ScheduledTask -TaskName 'CantaBox-*' -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$$false"`"#.into(),
        ] {
            assert!(nsi.lines().any(|l| l.trim() == line), "缺: {line}");
        }
        // 服务目录的名字来自安装脚本
        assert!(uninstall_script().contains("Join-Path $env:ProgramFiles 'CantaBox'"));
    }

    /// 能选装到哪（整改设计 §12）；装过的装回原处，应用内升级（`/S`）靠它。
    /// 这里只管写的和读的是同一个地方，真的装一遍在 `smoke-windows.ps1`
    #[test]
    fn installer_goes_back_to_where_it_was() {
        let nsi = include_str!("../../packaging/windows/installer.nsi");
        let part = |from: &str, to: &str| {
            let rest = nsi
                .split_once(from)
                .unwrap_or_else(|| panic!("缺 {from}"))
                .1;
            let part = rest.split_once(to).unwrap().0;
            part.lines().map(str::trim).collect::<Vec<_>>()
        };
        let init = part("Function .onInit", "FunctionEnd");
        let install = part("\nSection\n", "SectionEnd");
        for (lines, line) in [
            (
                &init,
                r#"ReadRegStr $0 HKLM "${UNINSTALL}" "InstallLocation""#,
            ),
            (
                &install,
                r#"WriteRegStr HKLM "${UNINSTALL}" "InstallLocation" "$INSTDIR""#,
            ),
        ] {
            let at = |line: &str| lines.iter().position(|l| *l == line);
            let place = at(line).unwrap_or_else(|| panic!("缺 {line}"));
            // 不写这句，读写的是 32 位程序的那一份
            assert!(
                at("SetRegView 64").is_some_and(|view| view < place),
                "{line}"
            );
        }
        // 装到一半失败时退出码不能是 0，升级脚本会当成装好了：放在最后，前面都做完才清
        assert_eq!(
            install.iter().rfind(|l| !l.is_empty()),
            Some(&"SetErrorLevel 0")
        );
        assert_eq!(nsi.matches("SetErrorLevel 0").count(), 1);
        let page = |name| nsi.find(&format!("!insertmacro MUI_PAGE_{name}")).unwrap();
        assert!(page("DIRECTORY") < page("INSTFILES"));
        // 静默安装没有那一页，两处都要拦
        for from in ["Function .onInit", "Function LeavePlace"] {
            assert!(
                part(from, "FunctionEnd").contains(&"Call CheckPlace"),
                "{from}"
            );
        }
    }

    /// 安装程序不抢链接；卸载时只有还指着我们才删，别的客户端后来设的不能动
    #[test]
    fn installer_leaves_links_of_others_alone() {
        let nsi = include_str!("../../packaging/windows/installer.nsi");
        let (install, uninstall) = nsi.split_once("Section \"Uninstall\"").unwrap();
        let lines: Vec<&str> = uninstall.lines().map(str::trim).collect();
        let command = link_command(r"$INSTDIR\cantabox-gui.exe");
        for (scheme, _) in crate::deeplink::SCHEMES {
            let key = link_key(scheme);
            assert!(!install.contains(&key), "安装程序不写");
            let want = [
                format!("ReadRegStr $0 HKCU \"{key}\\shell\\open\\command\" \"\""),
                format!("${{If}} $0 == '{command}'"),
                format!("DeleteRegKey HKCU \"{key}\""),
                "${EndIf}".into(),
            ];
            assert!(lines.windows(4).any(|w| w == want), "缺: {want:#?}");
        }
        assert_eq!(
            link_command(r"C:\a b\cantabox-gui.exe"),
            r#""C:\a b\cantabox-gui.exe" "%1""#
        );
    }

    /// Run 项的值是一条命令行：带空格的路径不加引号会被截断
    #[test]
    fn run_value_is_quoted() {
        assert_eq!(
            run_value(r"C:\Program Files\CantaBox\cantabox-gui.exe"),
            r#""C:\Program Files\CantaBox\cantabox-gui.exe""#
        );
    }

    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1000";

    fn args() -> InstallArgs {
        InstallArgs {
            exe: r"C:\Users\张 三\it's ‘fancy’\cantabox-gui.exe".into(),
            mihomo: r"C:\k\mihomo.exe".into(),
            singbox: r"C:\k\sing-box.exe".into(),
            user_mihomo_home: r"C:\Users\张 三\AppData\Roaming\cantabox-gui\mihomo".into(),
            owner: SID.into(),
        }
    }

    /// RFC 4648 的标准向量，加各种余数长度
    #[test]
    fn b64_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64(i.as_bytes()), o, "{i}");
        }
        // 非 ASCII 走 UTF-8 字节；全部 256 个字节值都出得来
        assert_eq!(b64("张".as_bytes()), "5byg");
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(b64(&all).len(), 344);
    }

    /// `-EncodedCommand` 是 UTF-16LE：`"a"` → 61 00 → `YQA=`；`"é"`（U+00E9）→ E9 00 → `6QA=`
    #[test]
    fn encoded_command_is_utf16le() {
        assert_eq!(encoded_command("a"), "YQA=");
        assert_eq!(encoded_command("é"), "6QA=");
        // 增补平面字符是代理对：U+1F600 → D83D DE00 → 3D D8 00 DE
        assert_eq!(encoded_command("😀"), "PdgA3g==");
    }

    #[test]
    fn ps_str_hides_every_quote() {
        let s = ps_str(r#"C:\a'b‘c’d"e$f`g"#);
        assert!(s.starts_with("(Dec '") && s.ends_with("')"), "{s}");
        // 里面只剩 Base64 的字符集：没有任何引号、`$`、反引号
        let inner = &s[6..s.len() - 2];
        assert!(
            inner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
            "{inner}"
        );
    }

    #[test]
    fn install_script_shape() {
        let s = install_script(&args());
        // 路径与 SID 一律不以明文出现（含引号与花引号的路径靠 Base64 免疫）
        for plain in ["张 三", "it's", "fancy", "S-1-5-21-1004336348", r"C:\k"] {
            assert!(!s.contains(plain), "{plain} 不该以明文出现\n{s}");
        }
        assert!(s.contains(&ps_str(r"C:\k\mihomo.exe")));
        assert!(s.contains(&ps_str(SID)));
        // 步骤标记递增，且顺序正确
        let pos = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("缺 {needle}\n{s}"));
        for w in 1..=6 {
            assert!(s.contains(&format!("$s = {w}\n")), "缺步骤 {w}");
        }
        assert!(pos("$s = 1") < pos("sc.exe stop"));
        assert!(pos("sc.exe stop") < pos("$s = 2"));
        assert!(pos("icacls.exe") < pos("$s = 3"));
        assert!(pos("Copy-Item") < pos("$s = 4"));
        assert!(pos("robocopy.exe") < pos("$s = 5"));
        assert!(pos("New-Service") < pos("sc.exe failure"));
        assert!(pos("sc.exe failure") < pos("$s = 6"));
        assert!(pos("$s = 6") < pos("Start-Service"));
        // 数据目录排除清单、wintun/cronet、失败重启策略、家目录收紧、安装者写进 binPath
        for want in [
            "/XF candidate.yaml good.yaml *.log cache.db",
            "wintun.dll",
            "libcronet*.dll",
            "restart/1000/restart/1000/restart/5000",
            "/inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F'",
            "service --owner-sid ",
            // 两个 API 的“自动启动”都要写 Automatic；'Auto' 只是读属性时看到的值，传给 Change 返回 21
            "-StartupType Automatic",
            "StartMode = 'Automatic' }",
            "exit (100 + $s)",
        ] {
            assert!(s.contains(want), "缺 {want}\n{s}");
        }
        // 收紧权限的是内核家目录，不是 bin（bin 要让用户能读，TUN 服务的程序不是秘密）
        assert!(s.contains("foreach ($h in 'mihomo', 'singbox')"));
        // `sc` 在 PowerShell 里是 Set-Content 的别名：必须写成 sc.exe
        for l in s.lines() {
            let t = l.trim_start();
            assert!(!t.starts_with("sc "), "裸 sc：{l}");
        }
        // 没有任何一处把明文双引号拼进外层字符串（binPath 的引号在脚本里由单引号字符串提供）
        assert!(s.contains(r#"$bp = '"' + "#));
    }

    #[test]
    fn uninstall_script_shape() {
        let s = uninstall_script();
        let pos = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("缺 {needle}\n{s}"));
        assert!(pos("sc.exe stop") < pos("sc.exe delete"));
        assert!(pos("sc.exe delete") < pos("$s = 2"));
        assert!(pos("$s = 2") < pos("Remove-Item"));
        // 只删我们自己的目录，路径由环境变量与固定名字拼成，没有任何外部输入
        assert!(s.contains("Join-Path $env:ProgramFiles 'CantaBox'"));
        assert_eq!(s.matches("Remove-Item").count(), 1);
        assert!(!s.contains("Dec '"), "卸载脚本不该嵌入任何外部字符串");
    }

    /// 脚本里的每个 `{`、`(` 都成对：format! 的双花括号写错时最先在这里露馅
    #[test]
    fn scripts_are_balanced() {
        for (name, s) in [
            ("install", install_script(&args())),
            ("uninstall", uninstall_script()),
            ("launcher", launcher_script("exit 0")),
            ("upgrade", upgrade_script(r"C:\x", &"a".repeat(64), 1)),
            ("store apps", store_apps_script(SID, true)),
            ("ready", ready_launcher("exit 0")),
        ] {
            for (o, c) in [('{', '}'), ('(', ')')] {
                // Base64 与引号里的字符串里没有括号；删掉单引号字符串再数，免得 '(OI)(CI)' 之类的扰乱
                let mut depth = 0i32;
                let mut in_str = false;
                for ch in s.chars() {
                    match ch {
                        '\'' => in_str = !in_str,
                        x if x == o && !in_str => depth += 1,
                        x if x == c && !in_str => depth -= 1,
                        _ => {}
                    }
                    assert!(depth >= 0, "{name}: {c} 多了\n{s}");
                }
                assert_eq!(depth, 0, "{name}: {o}{c} 不成对\n{s}");
                assert!(!in_str, "{name}: 单引号不成对");
            }
        }
    }

    /// 改模块路径要在第一条命令之前：装载过的不会重来
    #[test]
    fn elevated_scripts_load_modules_from_the_system_only() {
        for s in [
            install_script(&args()),
            uninstall_script(),
            upgrade_script(r"C:\x", &"a".repeat(64), 1),
            store_apps_script(SID, true),
        ] {
            assert!(
                s.starts_with("$env:PSModulePath = $PSHOME + '\\Modules'\n"),
                "{s}"
            );
        }
    }

    /// 真的用系统自带的 5.1 跑。假的模块照 PowerShell 7 的清单写
    #[cfg(windows)]
    #[test]
    fn modules_of_powershell_7_do_not_get_in_the_way() {
        let dir = tempfile::tempdir().unwrap();
        let name = "Microsoft.PowerShell.Utility";
        std::fs::create_dir(dir.path().join(name)).unwrap();
        std::fs::write(
            dir.path().join(name).join(format!("{name}.psd1")),
            "@{ GUID = '1DA87E53-152B-403E-98DC-74D7B4D63D59'; ModuleVersion = '7.0.0.0'; PowerShellVersion = '3.0'; \
             CompatiblePSEditions = @('Core'); FunctionsToExport = @(); CmdletsToExport = @('Get-FileHash', 'New-Object'); \
             NestedModules = @('Microsoft.PowerShell.Commands.Utility.dll') }",
        )
        .unwrap();
        let path = format!(
            r"{};{}",
            dir.path().display(),
            system32(r"WindowsPowerShell\v1.0\Modules").display()
        );
        let run = |head: &str| {
            let script = format!(
                "{head}  New-Object Object | Out-Null\n  Get-FileHash -LiteralPath {} | Out-Null\n  exit 0\n}} catch {{ exit 7 }}",
                ps_str(&system32("whoami.exe").to_string_lossy())
            );
            std::process::Command::new(system32(r"WindowsPowerShell\v1.0\powershell.exe"))
                .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
                .arg(encoded_command(&script))
                .env("PSModulePath", &path)
                .status()
                .unwrap()
                .code()
        };
        // 后一个去掉了改模块路径的那行：它得真的不行，不然前一个证明不了什么
        let without = PS_HEAD.split_once('\n').unwrap().1;
        assert_eq!((run(PS_HEAD), run(without)), (Some(0), Some(7)));
    }

    /// 文字只在 `<text>` 里，整段 XML 又只以 Base64 出现在脚本里
    #[test]
    fn toast_text_stays_inside() {
        for (_, text) in crate::platform::tests::hostile() {
            let xml = toast_xml("标题", &text);
            let inside = xml
                .strip_prefix(
                    r#"<toast><visual><binding template="ToastGeneric"><text>标题</text>"#,
                )
                .and_then(|rest| rest.strip_suffix("</binding></visual></toast>"))
                .unwrap_or_else(|| panic!("{xml}"));
            // 没有正文就没有第二行
            let body = match text.is_empty() {
                true => inside,
                false => inside
                    .strip_prefix("<text>")
                    .and_then(|rest| rest.strip_suffix("</text>"))
                    .unwrap_or_else(|| panic!("{xml}")),
            };
            assert!(!body.contains(['<', '>']), "{xml}");
            let read = body.replace("&lt;", "<").replace("&gt;", ">");
            assert_eq!(read.replace("&amp;", "&"), text);

            let script = toast_script("标题", &text);
            assert_eq!(script.matches(&ps_str(&xml)).count(), 1, "{script}");
            // 去掉它就是固定的脚本
            assert_eq!(
                script.replace(&ps_str(&xml), ""),
                toast_script("", "").replace(&ps_str(&toast_xml("", "")), "")
            );
        }
        let script = toast_script("a", "b");
        for part in [
            "[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]",
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]",
            r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe",
            ".LoadXml(",
            ".Show(",
        ] {
            assert!(script.contains(part), "缺 {part}\n{script}");
        }
    }

    #[test]
    fn launcher_embeds_encoded_script_without_double_quotes() {
        let inner = "Write-Output 'hi'";
        let l = launcher_script(inner);
        assert!(l.contains(&format!("'{}'", encoded_command(inner))), "{l}");
        // 外壳经 `-Command` 传，Rust 在 Windows 上会给含空格的参数加双引号：自己不能再含双引号
        assert!(!l.contains('"'), "{l}");
        assert!(l.contains("-Verb RunAs") && l.contains("-Wait") && l.contains("-PassThru"));
        assert!(l.contains("1223"));
        // 命令行上限 32767 字符：真实安装脚本套上外壳后留足余量
        let long = launcher_script(&install_script(&args()));
        assert!(
            long.len() < 20_000,
            "外壳 {} 字符，离 32767 上限太近",
            long.len()
        );
    }

    /// 用 PowerShell 自己的解析器检查语法（`Parser::ParseFile`，只解析不执行）。
    /// 返回 None = 这台机器没有 pwsh 也没有 powershell（macOS、Linux 常见），调用方跳过；
    /// Windows 上 `cargo test` 会用自带的 powershell.exe 真的检查
    fn ps_syntax_errors(script: &str) -> Option<String> {
        const CHECK: &str = "$e = $null; $t = $null; [void][System.Management.Automation.Language.Parser]::ParseFile($env:PSCHECK_FILE, [ref]$t, [ref]$e); if ($e) { $e | ForEach-Object { $_.ToString() }; exit 1 }";
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("check.ps1");
        std::fs::write(&file, script).unwrap();
        for exe in ["pwsh", "powershell"] {
            let out = std::process::Command::new(exe)
                .args(["-NoProfile", "-NonInteractive", "-Command", CHECK])
                .env("PSCHECK_FILE", &file)
                .output();
            match out {
                Ok(o) if o.status.success() => return Some(String::new()),
                Ok(o) => return Some(String::from_utf8_lossy(&o.stdout).into_owned()),
                Err(_) => continue,
            }
        }
        None
    }

    #[test]
    fn scripts_parse_in_powershell_when_available() {
        let inner = install_script(&args());
        for (name, script) in [
            ("install", inner.clone()),
            ("uninstall", uninstall_script()),
            ("launcher", launcher_script(&inner)),
            ("upgrade", upgrade_script(r"C:\x", &"a".repeat(64), 1)),
            ("store apps", store_apps_script(SID, true)),
            ("ready", ready_launcher(&inner)),
            ("toast", toast_script("标题", "正文")),
        ] {
            // 纯 ASCII：脚本文本不依赖任何编码/区域设置（路径都在 Base64 里）
            assert!(script.is_ascii(), "{name} 含非 ASCII 字符");
            match ps_syntax_errors(&script) {
                None => eprintln!("跳过 {name}：没有 PowerShell"),
                Some(errs) => assert!(errs.is_empty(), "{name} 语法错误：\n{errs}"),
            }
        }
    }

    /// 列出来 → 逐个改 → 用系统自己报的核对。列的是点按钮的那个用户装的，不是提权账户的
    #[test]
    fn store_apps_script_shape() {
        for (allow, flag, not) in [
            (true, "LoopbackExempt -a ", " -d "),
            (false, "LoopbackExempt -d ", " -a "),
        ] {
            let s = store_apps_script(SID, allow);
            assert!(!s.contains("S-1-5-21") && !s.contains("HKCU") && !s.contains("CURRENT_USER"));
            assert!(!s.contains(not), "{s}");
            let order = [
                "$s = 1\n",
                r"HKEY_USERS\",
                &ps_str(SID),
                "exit 3",
                "$s = 2\n",
                // 不靠 PATH
                "Join-Path ([Environment]::SystemDirectory) 'CheckNetIsolation.exe'",
                flag,
                "$s = 3\n",
                "LoopbackExempt -s",
                "exit (2000 + ",
                "exit 0",
            ];
            let at: Vec<_> = order.iter().map(|w| s.find(w).expect(w)).collect();
            assert!(at.is_sorted(), "{at:?}\n{s}");
            assert_eq!(s.matches("CheckNetIsolation").count(), 1);
        }
    }

    #[test]
    fn store_apps_errors_are_told_apart() {
        for (code, allow, want) in [
            (1223, true, "用户取消了授权"),
            (3, true, "没有找到"),
            (2001, true, "有 1 个程序没有放行"),
            (2012, false, "有 12 个程序没有撤销"),
            (101, true, "放行失败：读取应用列表"),
            (103, false, "撤销失败：核对结果"),
            (2, true, "无法启动提权的 PowerShell"),
        ] {
            let e = store_apps_error(code, allow);
            assert!(e.contains(want), "{code}: {e}");
        }
    }

    /// 冒烟脚本用（`scripts/smoke-windows.ps1`）：真的提权放行、撤销，结果由脚本用系统的工具查
    #[cfg(windows)]
    #[test]
    #[ignore = "会改整台机器的设置，由冒烟脚本带着环境变量跑"]
    fn smoke_store_apps() {
        store_apps(std::env::var("SMOKE_ALLOW").unwrap() == "1").unwrap();
    }

    /// 冒烟脚本用：真的提权装一遍 TUN 服务。脚本事先放了一个同名服务，走的是“服务已经在”的那一支——
    /// 换内核、换地理数据、升级应用之后的重装都走它，上面的单测只看得到脚本文本
    #[cfg(windows)]
    #[test]
    #[ignore = "会改整台机器的服务，由冒烟脚本带着环境变量跑"]
    fn smoke_reinstall_service() {
        let app = std::path::PathBuf::from(std::env::var("SMOKE_APP").unwrap());
        let appdata = std::path::PathBuf::from(std::env::var("APPDATA").unwrap());
        install(&InstallArgs {
            exe: app.join("cantabox-gui.exe"),
            mihomo: app.join("mihomo.exe"),
            singbox: app.join("sing-box.exe"),
            user_mihomo_home: appdata.join(r"cantabox-gui\mihomo"),
            owner: current_owner().unwrap(),
        })
        .unwrap();
    }

    /// 复制到只有管理员能写的地方、核对、等托盘退出、安装：顺序错了就能被换掉，或者被自己拒绝
    #[test]
    fn upgrade_script_shape() {
        let path = r"C:\Users\it's\upgrade\CantaBox-2.0.0-windows-x64-setup.exe";
        let s = upgrade_script(path, &"a".repeat(64), 4321);
        assert!(!s.contains("it's") && s.contains(&ps_str(path)));
        let order = [
            "GetFolderPath('ProgramFiles')",
            "Copy-Item",
            "Get-FileHash",
            &"a".repeat(64),
            "4321",
            "'/S'",
            "Remove-Item",
            "exit 0",
        ];
        let at: Vec<_> = order.iter().map(|w| s.find(w).expect(w)).collect();
        assert!(at.is_sorted(), "{at:?}\n{s}");
        // 装的是复制出来、核对过的那份
        assert_eq!(s.matches(&ps_str(path)).count(), 1);

        let l = ready_launcher(&s);
        assert!(l.contains(&encoded_command(&s)) && !l.contains('"'));
        let at: Vec<_> = ["-Verb RunAs", "ready", "WaitForExit", "1223"]
            .iter()
            .map(|w| l.find(w).expect(w))
            .collect();
        assert!(at.is_sorted(), "{l}");
        assert!(!l.contains("-Wait "), "等它跑完就没法说“好了”");
    }

    #[test]
    fn exit_error_cases() {
        assert_eq!(exit_error(1223, &install_steps(), "安装"), "用户取消了授权");
        assert!(exit_error(2, &install_steps(), "安装").contains("提权"));
        assert!(exit_error(101, &install_steps(), "安装").contains("停掉旧服务"));
        assert!(exit_error(105, &install_steps(), "安装").contains("注册服务"));
        assert!(exit_error(106, &install_steps(), "安装").contains("启动服务"));
        assert!(exit_error(102, &uninstall_steps(), "卸载").contains("删除服务目录"));
        // 步骤表之外的不 panic
        assert!(exit_error(109, &uninstall_steps(), "卸载").contains("步骤 9"));
        assert!(exit_error(100, &install_steps(), "安装").contains("退出码 100"));
        assert!(exit_error(5, &install_steps(), "安装").contains("退出码 5"));
        assert!(exit_error(101, &install_steps(), "安装").contains("CantaBox"));
    }

    #[test]
    fn sddl_and_sid_parsing() {
        assert_eq!(
            pipe_sddl("S-1-5-21-1-2-3-1000"),
            "D:P(A;;GA;;;SY)(A;;GA;;;S-1-5-21-1-2-3-1000)"
        );
        assert_eq!(
            parse_whoami_sid("\"DESKTOP-AB1\\knif elf\",\"S-1-5-21-1-2-3-1001\"\r\n").as_deref(),
            Some("S-1-5-21-1-2-3-1001")
        );
        assert_eq!(parse_whoami_sid("").as_deref(), None);
        assert_eq!(parse_whoami_sid("\"a\",\"not-a-sid\"").as_deref(), None);
        assert_eq!(parse_whoami_sid("ERROR: something").as_deref(), None);
    }

    #[test]
    fn pipe_name_cannot_collide_with_tray_ipc() {
        // 托盘↔窗口用 `cantabox-gui-<USERNAME>`（ipc.rs）：服务名在 gui 后面是点号，任何用户名都撞不上
        assert!(SERVICE_SOCKET.ends_with("cantabox-gui.service"));
        assert!(!SERVICE_SOCKET.contains("cantabox-gui-"));
    }
}
