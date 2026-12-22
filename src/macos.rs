use std::path::PathBuf;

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

// ---- TUN 服务的安装与卸载（设计 §4.1）----
//
// 路径常量不分平台定义，让 main 的 `service` 分支在别的平台也能编译；
// 真正的安装只有 macOS 有，其他平台直接报错。

/// 服务目录：`bin/` 放 cantabox-gui、mihomo、sing-box，`mihomo/`、`singbox/` 是内核家目录。
/// 内核二进制与家目录分开放，是因为 mihomo 的家目录名与二进制同名
pub const SERVICE_DIR: &str = "/Library/Application Support/CantaBox";
pub const SERVICE_SOCKET: &str = "/var/run/cantabox-gui.sock";
pub const SERVICE_PLIST: &str = "/Library/LaunchDaemons/io.cantabox.gui.service.plist";
pub const SERVICE_LABEL: &str = "io.cantabox.gui.service";
const SERVICE_LOG: &str = "/var/log/cantabox-gui-service.log";

const INSTALL_PROMPT: &str = "安装 TUN 服务（常驻系统服务，仅用于启动内核）";
const UNINSTALL_PROMPT: &str = "卸载 TUN 服务（删除常驻系统服务）";

/// 安装要复制进服务目录的东西，都由托盘（用户态）找好再传进来
pub struct InstallArgs {
    pub exe: PathBuf,
    pub mihomo: PathBuf,
    pub singbox: PathBuf,
    /// 用户态 mihomo 的家目录：里面的地理数据与 provider 缓存复制给 root 内核，免得它首次启动要联网下载
    pub user_mihomo_home: PathBuf,
    /// 安装者，写进 plist，服务只认这个用户
    pub uid: u32,
}

/// POSIX sh 单引号转义：整串包在 `'…'` 里，内部的 `'` 写成 `'\''`
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// AppleScript 字符串字面量转义。换行原样保留：`do shell script` 把它当命令分隔符
/// （`osascript_command_compiles` 与手工验证过多行字面量可用）
#[cfg(target_os = "macos")]
pub fn applescript_quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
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
        return "用户取消了授权".into();
    }
    match stderr.lines().next().map(str::trim) {
        Some(l) if !l.is_empty() => l.into(),
        _ => "osascript 失败".into(),
    }
}

/// 服务的 launchd 配置。路径与标签都是常量，不含需要 XML 转义的字符
pub fn launchd_plist(uid: u32) -> String {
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
		<string>{uid}</string>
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

/// 以 root 执行的安装脚本（POSIX sh）。重复执行 = 升级/重装。
/// 凡是插进脚本的路径与内容都过 `sh_quote`，用户目录里有空格、引号也不会破。
// ponytail: 信任前提是“安装那一刻用户账户是干净的”（3a 设计 §4.1）。复制来源都在用户可写路径上：本程序
// （current_exe）、内核（`CANTABOX_MIHOMO`/`CANTABOX_SINGBOX` 指的——同用户进程用 `launchctl setenv` 就能设——
// 或数据目录的 `bin/`）、用户的 mihomo 家目录。用不着抢时间窗：用户点授权时这些路径上是什么，就以 root 装进去、
// 以 root 运行，每次重装都重新打开这个口子。这与同用户恶意程序自己弹一个一模一样的管理员授权框等价，
// 第六阶段代码签名之前什么也挡不住；装好之后由 root 所有的 `bin/` 守住边界（服务只运行那里的内核）。
// 同一前提下：家目录本身若是符号链接，rsync 会跟进去，把任意 root 可读的目录复制进服务家目录
// （`--no-links` 只丢掉目录“里面”的符号链接，管不到源目录自己）。
// 升级路径：第六阶段随包附带并签名后，只从签名过的包里复制（或安装前校验摘要）。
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
        plist_body = sh_quote(&launchd_plist(a.uid)),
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
        .map_err(|e| format!("无法运行 osascript：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(osascript_error(&String::from_utf8_lossy(&out.stderr)))
    }
}

#[cfg(not(target_os = "macos"))]
fn run_privileged(_script: &str, _prompt: &str) -> Result<(), String> {
    Err("TUN 服务暂只支持 macOS".into())
}

/// 用户 mihomo 家目录必须是绝对路径且不是 `/`：脚本以 root 把它的内容 rsync 进服务目录
fn check_user_home(p: &std::path::Path) -> Result<(), String> {
    if p.is_absolute() && p.parent().is_some() {
        Ok(())
    } else {
        Err(format!("用户 mihomo 目录不合法：{}", p.display()))
    }
}

pub fn install_service(a: &InstallArgs) -> Result<(), String> {
    check_user_home(&a.user_mihomo_home)?;
    run_privileged(&install_script(a), INSTALL_PROMPT)
}

pub fn uninstall_service() -> Result<(), String> {
    run_privileged(&uninstall_script(), UNINSTALL_PROMPT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> InstallArgs {
        InstallArgs {
            exe: "/tmp/a b'c/cantabox-gui".into(),
            mihomo: "/tmp/m x/mihomo".into(),
            singbox: "/tmp/s'y/sing-box".into(),
            user_mihomo_home: "/Users/u v/Library/Application Support/CantaBox/mihomo".into(),
            uid: 501,
        }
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
    fn launchd_plist_fields() {
        let p = launchd_plist(501);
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

    /// 家目录是空串或 `/` 时 rsync 源成了 `/`，会把整个根目录以 root 复制进服务目录
    #[test]
    fn install_refuses_bad_user_home() {
        for bad in ["", "/", "relative/mihomo"] {
            let e = check_user_home(std::path::Path::new(bad)).unwrap_err();
            assert!(e.contains("mihomo 目录"), "{bad:?}: {e}");
        }
        assert!(check_user_home(&args().user_mihomo_home).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn applescript_quote_cases() {
        assert_eq!(applescript_quote("a\"b\\c"), "a\\\"b\\\\c");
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
            ("i.scpt", install_script(&args()), INSTALL_PROMPT),
            ("u.scpt", uninstall_script(), UNINSTALL_PROMPT),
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
        std::fs::write(&f, launchd_plist(501)).unwrap();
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
