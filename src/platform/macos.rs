use crate::platform::{InstallArgs, sh_quote, xml_escape};

/// 托盘进程不占 Dock。必须在事件循环启动之后调用（winit 在 didFinishLaunching 里会设回 Regular）。
#[cfg(target_os = "macos")]
pub fn set_accessory() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    if let Some(mtm) = MainThreadMarker::new() {
        NSApplication::sharedApplication(mtm)
            .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_accessory() {}

/// 菜单栏上我们的那个按钮。Slint 不给，从自己的窗口里找；托盘进程只有这一个
#[cfg(target_os = "macos")]
fn status_button(
    mtm: objc2::MainThreadMarker,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSStatusBarButton>> {
    use objc2::rc::Retained;
    use objc2_app_kit::{NSApplication, NSStatusBarButton, NSView};
    fn find(view: Retained<NSView>, depth: u32) -> Option<Retained<NSStatusBarButton>> {
        match view.downcast::<NSStatusBarButton>() {
            Ok(button) => Some(button),
            Err(view) if depth < 8 => view.subviews().iter().find_map(|v| find(v, depth + 1)),
            Err(_) => None,
        }
    }
    let windows = NSApplication::sharedApplication(mtm).windows();
    windows.iter().find_map(|w| find(w.contentView()?, 0))
}

/// 菜单栏图标旁的网速，上下两行；空串 = 不显示。Slint 的 `title` 只会 `setTitle`：换行时上面一行被裁掉，
/// 系统字体里 `1` 和空格又比别的数字窄，宽度每秒跳一次。所以自己设带行高的等宽富文本
#[cfg(target_os = "macos")]
pub fn show_speed(text: &str) {
    use objc2::{AnyThread, MainThreadMarker, runtime::AnyObject};
    use objc2_app_kit::{
        NSBaselineOffsetAttributeName, NSColor, NSFont, NSFontAttributeName, NSFontWeightRegular,
        NSForegroundColorAttributeName, NSMutableParagraphStyle, NSParagraphStyleAttributeName,
    };
    use objc2_foundation::{NSAttributedString, NSDictionary, NSNumber, NSString};
    let Some(button) = MainThreadMarker::new().and_then(status_button) else {
        return;
    };
    if text.is_empty() {
        return button.setTitle(&NSString::new());
    }
    let style = NSMutableParagraphStyle::new();
    style.setMinimumLineHeight(LINE);
    style.setMaximumLineHeight(LINE);
    // 按钮按整段文字居中，行高压过之后字偏上，往下挪一点
    let offset = NSNumber::new_f64(BASELINE);
    // 不写颜色就是黑的，深色菜单栏上看不见
    let color = NSColor::labelColor();
    // SAFETY: AppKit 导出的常量；每个键配的都是它要的类型
    let title = unsafe {
        let font = NSFont::monospacedSystemFontOfSize_weight(9.0, NSFontWeightRegular);
        let attributes = NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                NSFontAttributeName,
                NSParagraphStyleAttributeName,
                NSForegroundColorAttributeName,
                NSBaselineOffsetAttributeName,
            ],
            &[&font, &style, &color, &offset],
        );
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &NSString::from_str(text),
            Some(&attributes),
        )
    };
    button.setAttributedTitle(&title);
}

/// 两行 9 号字的行高和基线，照着菜单栏上看定的
#[cfg(target_os = "macos")]
const LINE: f64 = 10.0;
#[cfg(target_os = "macos")]
const BASELINE: f64 = -4.0;

#[cfg(not(target_os = "macos"))]
pub fn show_speed(_text: &str) {}

/// 收系统发来的事件（Apple Event、通知）。应用代理被 winit 占着不能换，所以都绕开它单独装。
/// 只能在主线程上调用
#[cfg(target_os = "macos")]
mod events {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{AnyThread, DefinedClass, class, define_class, msg_send, sel};
    use objc2_foundation::NSString;
    use std::cell::RefCell;

    define_class!(
        // SAFETY: NSObject 对子类没有额外要求，本类型没有实现 Drop
        #[unsafe(super(NSObject))]
        #[ivars = Box<dyn Fn(&AnyObject)>]
        struct Handler;

        impl Handler {
            #[unsafe(method(event:reply:))]
            fn event(&self, event: &AnyObject, _reply: &AnyObject) {
                (self.ivars())(event);
            }

            #[unsafe(method(notice:))]
            fn notice(&self, notice: &AnyObject) {
                (self.ivars())(notice);
            }
        }
    );

    thread_local! {
        // 事件管理器、通知中心都不持有处理器对象，要自己留着
        static KEEP: RefCell<Vec<Retained<Handler>>> = const { RefCell::new(Vec::new()) };
    }

    fn handler(f: impl Fn(&AnyObject) + 'static) -> Retained<Handler> {
        let this = Handler::alloc().set_ivars(Box::new(f));
        // SAFETY: NSObject 的 `init` 没有参数，返回自己
        let h: Retained<Handler> = unsafe { msg_send![super(this), init] };
        KEEP.with_borrow_mut(|k| k.push(h.clone()));
        h
    }

    pub fn on_event(class: &[u8; 4], id: &[u8; 4], f: impl Fn(&AnyObject) + 'static) {
        let h = handler(f);
        // SAFETY: `sharedAppleEventManager` 返回进程级单例；选择子与上面声明的方法一致（两个对象参数），
        // 两个事件码是 FourCharCode
        unsafe {
            let manager: Retained<AnyObject> =
                msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
            let _: () = msg_send![
                &manager,
                setEventHandler: &*h,
                andSelector: sel!(event:reply:),
                forEventClass: u32::from_be_bytes(*class),
                andEventID: u32::from_be_bytes(*id),
            ];
        }
    }

    pub fn on_notice(name: &NSString, f: impl Fn(&AnyObject) + 'static) {
        let h = handler(f);
        // SAFETY: `defaultCenter` 返回进程级单例；选择子与上面声明的方法一致（一个对象参数）
        unsafe {
            let center: Retained<AnyObject> =
                msg_send![class!(NSNotificationCenter), defaultCenter];
            let _: () = msg_send![
                &center,
                addObserver: &*h,
                selector: sel!(notice:),
                name: name,
                object: None::<&AnyObject>,
            ];
        }
    }

    /// 事件的直接参数，当文字读
    pub fn direct_text(event: &AnyObject) -> Option<String> {
        let key = u32::from_be_bytes(*b"----");
        // SAFETY: 事件是 NSAppleEventDescriptor，这两个方法都可能返回 nil
        let text: Option<Retained<NSString>> = unsafe {
            let param: Option<Retained<AnyObject>> =
                msg_send![event, paramDescriptorForKeyword: key];
            msg_send![&*param?, stringValue]
        };
        Some(text?.to_string())
    }
}

/// 应用已在运行时又被打开（双击、点 Dock、`open`）：LaunchServices 不起第二个进程，只给在跑的这个发
/// reopen 事件（6a 设计 §3.3）。
/// 须在事件循环启动后、主线程上调用：AppKit 启动时会装自己的处理器，早了会被它盖掉
#[cfg(target_os = "macos")]
pub fn on_reopen(f: impl Fn() + 'static) {
    events::on_event(b"aevt", b"rapp", move |_| f());
}

#[cfg(not(target_os = "macos"))]
pub fn on_reopen(_f: impl Fn() + 'static) {}

/// 系统要我们打开 `clash://` 之类的链接（第七阶段设计 §3.3）。须在事件循环启动**前**、主线程上调用：
/// 应用没在跑时点链接，这个事件跟着启动一起来，`willFinishLaunching` 里就得装好，晚了会丢
#[cfg(target_os = "macos")]
pub fn on_open_url(f: impl Fn(String) + 'static) {
    let f = std::rc::Rc::new(f);
    // SAFETY: AppKit 导出的常量字符串
    let launching = unsafe { objc2_app_kit::NSApplicationWillFinishLaunchingNotification };
    events::on_notice(launching, move |_| {
        let f = f.clone();
        events::on_event(b"GURL", b"GURL", move |event| {
            if let Some(link) = events::direct_text(event) {
                f(link);
            }
        });
    });
}

#[cfg(not(target_os = "macos"))]
pub fn on_open_url(_f: impl Fn(String) + 'static) {}

/// 可执行文件所在的 `.app`；不在安装包里（直接 `cargo run`）是 None
pub fn bundle_of(exe: &std::path::Path) -> Option<&std::path::Path> {
    let app = exe.parent()?.parent()?.parent()?;
    let inside = exe.strip_prefix(app).ok()?.parent()?;
    (inside == std::path::Path::new("Contents/MacOS") && app.extension()? == "app").then_some(app)
}

#[cfg(target_os = "macos")]
pub fn links_ours(exe: &str, scheme: &str) -> bool {
    use objc2_foundation::{NSString, NSURL};
    let Some(app) = bundle_of(exe.as_ref()) else {
        return false;
    };
    let now = NSURL::URLWithString(&NSString::from_str(&format!("{scheme}://x")))
        .and_then(|u| objc2_app_kit::NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&u))
        .and_then(|app| app.path());
    now.is_some_and(|p| std::path::Path::new(&p.to_string()) == app)
}

#[cfg(target_os = "macos")]
pub fn claim_links(exe: &str, scheme: &str) -> Result<(), String> {
    use objc2_foundation::{NSString, NSURL};
    let app = bundle_of(exe.as_ref()).and_then(std::path::Path::to_str);
    let app = app.ok_or(tr!(
        "只有安装好的 CantaBox 才能设为默认",
        "Only an installed CantaBox can be made the default"
    ))?;
    objc2_app_kit::NSWorkspace::sharedWorkspace()
        .setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
            &NSURL::fileURLWithPath(&NSString::from_str(app)),
            &NSString::from_str(scheme),
            None,
        );
    // 系统是异步改的。不接完成回调：它给的错误也只有一句“没成”，看结果更实在
    let done = (0..30).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        links_ours(exe, scheme)
    });
    done.then_some(()).ok_or(
        tr!(
            "系统还没有换过来。要是弹了确认框，请在里面同意",
            "The system has not switched yet. If it asked you to confirm, please accept"
        )
        .into(),
    )
}

/// 辅助功能里开了“减弱动态效果”
#[cfg(target_os = "macos")]
pub fn reduce_motion() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// 标题栏跟着选的外观走：原生标题栏默认跟系统，会和界面撞色。选了跟随就还给系统，
/// 不还的话系统切换时我们也收不到通知（报来的一直是上次定的那个）。须在事件循环启动后调用。
// ponytail: 只管 macOS（Linux 上 Slint 会自己同步），Windows 标题栏仍跟系统：没有机器验证
#[cfg(target_os = "macos")]
pub fn set_chrome(theme: &str) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    };
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    // SAFETY: AppKit 导出的常量字符串
    let name = unsafe {
        match theme {
            "light" => Some(NSAppearanceNameAqua),
            "system" => None,
            _ => Some(NSAppearanceNameDarkAqua),
        }
    };
    let look = name.and_then(NSAppearance::appearanceNamed);
    NSApplication::sharedApplication(mtm).setAppearance(look.as_deref());
}

#[cfg(not(target_os = "macos"))]
pub fn set_chrome(_theme: &str) {}

// ---- TUN 服务的安装与卸载（设计 §4.1）----
//
// 路径与脚本生成在所有平台都编译（别的平台上只为跑单测，见 `platform/mod.rs`）；
// 真正弹授权框的 `run_privileged` 只有 macOS 有。

/// 服务目录：`bin/` 放 cantabox-gui、mihomo、sing-box，`mihomo/`、`singbox/` 是内核家目录。
/// 内核二进制与家目录分开放，是因为 mihomo 的家目录名与二进制同名
pub const SERVICE_DIR: &str = "/Library/Application Support/CantaBox";
pub const SERVICE_SOCKET: &str = "/var/run/cantabox-gui.sock";
pub const SERVICE_PLIST: &str = "/Library/LaunchDaemons/io.cantabox.gui.service.plist";
pub const SERVICE_LABEL: &str = "io.cantabox.gui.service";
const SERVICE_LOG: &str = "/var/log/cantabox-gui-service.log";

fn install_prompt() -> &'static str {
    tr!(
        "安装 TUN 服务（常驻系统服务，仅用于启动内核）",
        "Install the TUN service (a system service that only starts the core)"
    )
}
fn uninstall_prompt() -> &'static str {
    tr!(
        "卸载 TUN 服务（删除常驻系统服务）",
        "Uninstall the TUN service (remove the system service)"
    )
}

/// AppleScript 字符串字面量转义。换行原样保留：`do shell script` 把它当命令分隔符
/// （`osascript_command_compiles` 与手工验证过多行字面量可用）
pub fn applescript_quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 发系统通知的命令，文字要先压成一行
// ponytail: 署名和开关都算在系统的“脚本编辑器”头上，不是 CantaBox。要用自己的名字得走 `UNUserNotificationCenter`，
// 它只认签过名的应用包，等 6a 说的签名做了再换
pub fn notification(title: &str, body: &str) -> Vec<String> {
    let source = format!(
        "display notification \"{}\" with title \"{}\"",
        applescript_quote(body),
        applescript_quote(title)
    );
    vec!["/usr/bin/osascript".into(), "-e".into(), source]
}

/// 授权弹框的整段 AppleScript。脚本经命令行内联交给 osascript、不落临时文件：
/// 落盘的话，授权到执行之间同用户进程可以替换它（设计 §4.1）
#[cfg(target_os = "macos")]
fn osascript_source(script: &str, prompt: &str) -> String {
    format!(
        "do shell script \"{}\" with prompt \"{}\" with administrator privileges",
        applescript_quote(script),
        applescript_quote(prompt)
    )
}

/// osascript 失败时给托盘看的文字：用户点取消时以 `(-128)` 结尾，其余取 stderr 第一行。
/// 只认结尾：脚本报错的文字里（路径、rsync 输出）可能碰巧有 -128
#[cfg(target_os = "macos")]
fn osascript_error(stderr: &str) -> String {
    if stderr.trim_end().ends_with("(-128)") || stderr.contains("User canceled") {
        return tr!("用户取消了授权", "Authorization was cancelled").into();
    }
    match stderr.lines().next().map(str::trim) {
        Some(l) if !l.is_empty() => l.into(),
        _ => tr!("osascript 失败", "osascript failed").into(),
    }
}

/// 服务的 launchd 配置。路径与标签都是常量，不含需要 XML 转义的字符
pub fn launchd_plist(owner: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{SERVICE_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{SERVICE_DIR}/bin/cantabox-gui</string>
		<string>service</string>
		<string>--owner-uid</string>
		<string>{owner}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>StandardErrorPath</key>
	<string>{SERVICE_LOG}</string>
</dict>
</plist>
"#
    )
}

/// 开机启动的 LaunchAgent 标签（和 TUN 服务的不是一个）
pub const AGENT_LABEL: &str = "io.cantabox.gui";

/// 用户级开机启动项（5b 设计 §1）。`AbandonProcessGroup`：launchd 默认在任务退出时杀掉整个进程组，
/// 托盘一崩内核就跟着没了。`ProcessType=Interactive`：缺省会限制 CPU 和读写，代理内核吃亏
pub fn launch_agent(exe: &str) -> String {
    let exe = xml_escape(exe);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{AGENT_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>AbandonProcessGroup</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// 以 root 执行的安装脚本（POSIX sh）。重复执行 = 升级/重装。
/// 凡是插进脚本的路径与内容都过 `sh_quote`，用户目录里有空格、引号也不会破。
// ponytail: 信任前提是“安装那一刻用户账户是干净的”（3a 设计 §4.1）。复制来源都在用户可写路径上：本程序
// （current_exe）、内核（`CANTABOX_MIHOMO`/`CANTABOX_SINGBOX` 指的——同用户进程用 `launchctl setenv` 就能设——
// 或数据目录的 `bin/`）、用户的 mihomo 家目录。用不着抢时间窗：用户点授权时这些路径上是什么，就以 root 装进去、
// 以 root 运行，每次重装都重新打开这个口子。这与同用户恶意程序自己弹一个一模一样的管理员授权框等价，
// 没有代码签名什么也挡不住（6a 决定暂不签名）；装好之后由 root 所有的 `bin/` 守住边界（服务只运行那里的内核）。
// 同一前提下：家目录本身若是符号链接，rsync 会跟进去，把任意 root 可读的目录复制进服务家目录
// （`--no-links` 只丢掉目录“里面”的符号链接，管不到源目录自己）。
// 升级路径：有了签名后只从签名过的包里复制（6a 起内核随包，但包在用户可写的位置，不签名校验了也没用）。
pub fn install_script(a: &InstallArgs) -> String {
    let p = |s: &str| sh_quote(&format!("{SERVICE_DIR}/{s}"));
    let (dir, bin, mihomo_home, singbox_home) =
        (sh_quote(SERVICE_DIR), p("bin"), p("mihomo"), p("singbox"));
    let plist = sh_quote(SERVICE_PLIST);
    let q = |path: &std::path::Path| sh_quote(&path.to_string_lossy());
    // rsync 源要带尾部斜杠才是“目录里的内容”。注意 `--no-links` 只丢目录内部的符号链接，
    // 家目录自己是链接时仍会被跟进去（见上面的 ponytail）
    let user_home = sh_quote(&format!("{}/", a.user_mihomo_home.to_string_lossy()));
    format!(
        r#"set -e
launchctl bootout system/{SERVICE_LABEL} 2>/dev/null || true
mkdir -p {dir} {bin} {mihomo_home} {singbox_home}
chown root:wheel {dir} {bin} {mihomo_home} {singbox_home}
chmod 755 {dir} {bin}
chmod 700 {mihomo_home} {singbox_home}
install -m 755 -o root -g wheel {exe} {bin_exe}
install -m 755 -o root -g wheel {mihomo} {bin_mihomo}
install -m 755 -o root -g wheel {singbox} {bin_singbox}
if [ -d {user_home} ]; then
  rsync -a --no-owner --no-group --no-perms --no-links --exclude 'candidate.yaml' --exclude 'good.yaml' --exclude '*.log' --exclude 'cache.db' {user_home} {mihomo_dest}
  chown -R root:wheel {mihomo_home}
  chmod -R go-rwx {mihomo_home}
fi
printf %s {plist_body} > {plist}
chown root:wheel {plist}
chmod 644 {plist}
launchctl bootstrap system {plist}
"#,
        exe = q(&a.exe),
        mihomo = q(&a.mihomo),
        singbox = q(&a.singbox),
        bin_exe = p("bin/cantabox-gui"),
        bin_mihomo = p("bin/mihomo"),
        bin_singbox = p("bin/sing-box"),
        mihomo_dest = sh_quote(&format!("{SERVICE_DIR}/mihomo/")),
        plist_body = sh_quote(&launchd_plist(&a.owner)),
    )
}

/// 以 root 执行的卸载脚本：停服务、删 plist、套接字与服务目录。别的东西（用户数据、日志）不碰
pub fn uninstall_script() -> String {
    format!(
        "launchctl bootout system/{SERVICE_LABEL} 2>/dev/null || true\nrm -f {} {}\nrm -rf {}\n",
        sh_quote(SERVICE_PLIST),
        sh_quote(SERVICE_SOCKET),
        sh_quote(SERVICE_DIR)
    )
}

/// 弹系统授权框并以 root 执行脚本；会阻塞到用户操作完，调用方放线程里
#[cfg(target_os = "macos")]
fn run_privileged(script: &str, prompt: &str) -> Result<(), String> {
    let out = std::process::Command::new("osascript")
        .arg("-e")
        .arg(osascript_source(script, prompt))
        .output()
        .map_err(|e| trf!("无法运行 osascript：{e}", "Cannot run osascript: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(osascript_error(&String::from_utf8_lossy(&out.stderr)))
    }
}

#[cfg(not(target_os = "macos"))]
fn run_privileged(_script: &str, _prompt: &str) -> Result<(), String> {
    Err(tr!(
        "macOS 的 TUN 服务只能在 macOS 上安装",
        "The macOS TUN service can only be installed on macOS"
    )
    .into())
}

pub fn install(a: &InstallArgs) -> Result<(), String> {
    run_privileged(&install_script(a), install_prompt())
}

pub fn uninstall() -> Result<(), String> {
    run_privileged(&uninstall_script(), uninstall_prompt())
}

/// 服务改系统 DNS 用（`sysdns`）。写绝对路径：这是 root 进程，不认 PATH
#[cfg(target_os = "macos")]
pub fn dns_tool() -> Option<crate::service::sysdns::Run> {
    Some(std::sync::Arc::new(|args: &[&str]| {
        let o = std::process::Command::new("/usr/sbin/networksetup")
            .args(args)
            .output()
            .map_err(|e| trf!("无法运行 networksetup：{e}", "Cannot run networksetup: {e}"))?;
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        if o.status.success() {
            Ok(out)
        } else {
            // networksetup 把错误写在标准输出
            let err = String::from_utf8_lossy(&o.stderr);
            Err(trf!(
                "networksetup 失败：{}",
                "networksetup failed: {}",
                format!("{out}{err}").trim()
            ))
        }
    }))
}

/// plist 或服务目录在就算注册过（安装失败会留下空目录，见 `platform::registered`）。两处都是 root 建的、人人可读
pub fn registered() -> bool {
    std::path::Path::new(SERVICE_PLIST).exists() || std::path::Path::new(SERVICE_DIR).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_of_cases() {
        use std::path::Path;
        for (exe, app) in [
            (
                "/Applications/CantaBox.app/Contents/MacOS/cantabox-gui",
                Some("/Applications/CantaBox.app"),
            ),
            ("/x/target/release/cantabox-gui", None),
            ("/x/Contents/MacOS/cantabox-gui", None),
            ("/x.app/cantabox-gui", None),
        ] {
            assert_eq!(bundle_of(Path::new(exe)), app.map(Path::new), "{exe}");
        }
    }

    /// 别的客户端也认的只声明能打开，不抢它们已经占着的默认位置：`Alternate` 排在它们的 `Default` 后面。
    /// `cantabox://` 是我们自己的
    #[test]
    fn info_plist_declares_links_without_taking_over() {
        let plist = include_str!("../../packaging/Info.plist");
        let compact: String = plist.split_whitespace().collect();
        for (scheme, rank) in [
            ("clash", "Alternate"),
            ("sing-box", "Alternate"),
            ("singbox", "Alternate"),
            ("cantabox", "Owner"),
        ] {
            let part = format!(
                "<key>CFBundleURLSchemes</key><array><string>{scheme}</string></array><key>LSHandlerRank</key><string>{rank}</string>"
            );
            assert!(compact.contains(&part), "缺: {part}");
        }
        assert_eq!(compact.matches("CFBundleURLSchemes").count(), 4);
    }

    #[test]
    fn launch_agent_fields() {
        let p = launch_agent("/A & B/<x>/cantabox-gui");
        for want in [
            "<string>io.cantabox.gui</string>",
            "<string>/A &amp; B/&lt;x&gt;/cantabox-gui</string>",
            "<key>RunAtLoad</key>",
            // 不写这个键，launchd 会在托盘退出时连内核一起杀掉（§7：托盘崩溃内核留着）
            "<key>AbandonProcessGroup</key>\n\t<true/>",
            "<key>ProcessType</key>\n\t<string>Interactive</string>",
        ] {
            assert!(p.contains(want), "缺 {want}\n{p}");
        }
        assert!(!p.contains("KeepAlive"), "退出后不能被拉起来\n{p}");
        // 让系统解析一遍：语法对，而且路径原样读得回来
        #[cfg(target_os = "macos")]
        {
            let dir = tempfile::tempdir().unwrap();
            let f = dir.path().join("x.plist");
            std::fs::write(&f, p).unwrap();
            let out = std::process::Command::new("plutil")
                .args(["-extract", "ProgramArguments.0", "raw", "-o", "-"])
                .arg(&f)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "/A & B/<x>/cantabox-gui"
            );
        }
    }

    fn args() -> InstallArgs {
        InstallArgs {
            exe: "/tmp/a b'c/cantabox-gui".into(),
            mihomo: "/tmp/m x/mihomo".into(),
            singbox: "/tmp/s'y/sing-box".into(),
            user_mihomo_home: "/Users/u v/Library/Application Support/CantaBox/mihomo".into(),
            owner: "501".into(),
        }
    }

    #[test]
    fn launchd_plist_fields() {
        let p = launchd_plist("501");
        for want in [
            "<string>io.cantabox.gui.service</string>",
            "<string>/Library/Application Support/CantaBox/bin/cantabox-gui</string>",
            "<string>service</string>",
            "<string>--owner-uid</string>",
            "<string>501</string>",
            "RunAtLoad",
            "KeepAlive",
            "<string>/var/log/cantabox-gui-service.log</string>",
        ] {
            assert!(p.contains(want), "缺 {want}\n{p}");
        }
    }

    #[test]
    fn install_script_quotes_and_orders_steps() {
        let s = install_script(&args());
        // 带空格和单引号的路径必须被整体引起来
        assert!(s.contains("'/tmp/a b'\\''c/cantabox-gui'"), "{s}");
        assert!(s.contains("'/tmp/s'\\''y/sing-box'"), "{s}");
        assert!(s.contains("launchctl bootstrap system"), "{s}");
        assert!(s.contains("--exclude 'cache.db'"), "{s}");
        assert!(s.contains("--exclude 'good.yaml'"), "{s}");
        assert!(s.contains("--exclude 'candidate.yaml'"), "{s}");
        assert!(s.contains("--exclude '*.log'"), "{s}");
        // 三个可执行文件落到 bin/，内核叫 sing-box 不是 singbox
        for dst in ["bin/cantabox-gui'", "bin/mihomo'", "bin/sing-box'"] {
            assert!(s.contains(dst), "缺 {dst}\n{s}");
        }
        // 顺序：先 bootout，再装文件，最后 bootstrap
        let pos = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("缺 {needle}\n{s}"));
        assert!(pos("launchctl bootout") < pos("install -m 755"));
        assert!(pos("install -m 755") < pos("rsync"));
        assert!(pos("rsync") < pos("chown -R root:wheel"));
        assert!(pos("chown -R root:wheel") < pos("launchctl bootstrap"));
        assert!(s.contains("set -e"));
    }

    /// 生成的脚本整体能被 sh 解析（-n 只解析不执行）；路径里有引号时最容易破
    #[cfg(unix)]
    #[test]
    fn scripts_parse_as_sh() {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in [
            ("install.sh", install_script(&args())),
            ("uninstall.sh", uninstall_script()),
        ] {
            let f = dir.path().join(name);
            std::fs::write(&f, body).unwrap();
            let out = std::process::Command::new("/bin/sh")
                .arg("-n")
                .arg(&f)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// 以 root 跑 `rm -rf`：整段钉死，任何改动都要在这里显式改
    #[test]
    fn uninstall_script_is_pinned() {
        assert_eq!(
            uninstall_script(),
            "launchctl bootout system/io.cantabox.gui.service 2>/dev/null || true\n\
             rm -f '/Library/LaunchDaemons/io.cantabox.gui.service.plist' '/var/run/cantabox-gui.sock'\n\
             rm -rf '/Library/Application Support/CantaBox'\n"
        );
    }

    #[test]
    fn applescript_quote_cases() {
        assert_eq!(applescript_quote("a\"b\\c"), "a\\\"b\\\\c");
    }

    /// 真交给 osascript：文字原样读得回来，没有跑到引号外面去；整条通知命令只编译、不执行，不会弹出来
    #[cfg(target_os = "macos")]
    #[test]
    fn notification_text_stays_inside_the_quotes() {
        let run = |program: &str, args: &[&str]| {
            let out = std::process::Command::new(program).args(args).output();
            let out = out.unwrap();
            assert!(out.status.success(), "{args:?}\n{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let compiled = dir.path().join("n.scpt");
        for (_, text) in crate::platform::tests::hostile() {
            let source = format!("return \"{}\"", applescript_quote(&text));
            let said = run("/usr/bin/osascript", &["-e", &source]);
            assert_eq!(said.strip_suffix('\n'), Some(&*text));
            let command = notification(&text, &text);
            let to = compiled.to_str().unwrap();
            run("/usr/bin/osacompile", &["-o", to, "-e", &command[2]]);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn osascript_error_cases() {
        assert_eq!(
            osascript_error("0:25: execution error: User canceled. (-128)\n"),
            "用户取消了授权"
        );
        // 本机实测：系统语言为中文时文字是“用户已取消。”，只有 -128 稳定
        assert_eq!(
            osascript_error("0:17: execution error: 用户已取消。 (-128)\n"),
            "用户取消了授权"
        );
        assert_eq!(
            osascript_error("execution error: rsync: boom (1)\nmore\n"),
            "execution error: rsync: boom (1)"
        );
        assert_eq!(osascript_error(""), "osascript 失败");
        // 只认结尾的 `(-128)`：rsync、路径等文字里碰巧带 -128 不是取消
        assert_eq!(
            osascript_error("execution error: install: /tmp/build-128/x: No such file (1)\n"),
            "execution error: install: /tmp/build-128/x: No such file (1)"
        );
    }

    /// 只编译、不执行：证明 `do shell script … with prompt … with administrator privileges`
    /// 语法成立，且带引号/换行的真实安装脚本经 applescript_quote 后仍是合法源码。不弹框、不要 root
    #[cfg(target_os = "macos")]
    #[test]
    fn osascript_command_compiles() {
        let dir = tempfile::tempdir().unwrap();
        for (name, script, prompt) in [
            ("i.scpt", install_script(&args()), install_prompt()),
            ("u.scpt", uninstall_script(), uninstall_prompt()),
        ] {
            let out = std::process::Command::new("osacompile")
                .arg("-o")
                .arg(dir.path().join(name))
                .arg("-e")
                .arg(osascript_source(&script, prompt))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn plist_passes_plutil_lint() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x.plist");
        std::fs::write(&f, launchd_plist("501")).unwrap();
        let out = std::process::Command::new("plutil")
            .arg("-lint")
            .arg(&f)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
