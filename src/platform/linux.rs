//! Linux 的 TUN 服务安装与卸载（3b 设计 §4）：systemd 常驻 + `pkexec` 提权。
//! 服务进程本身与 macOS 共用（`service`，Unix 套接字 + `SO_PEERCRED` 核对），这里只管“怎么装上、怎么卸掉”。
//!
//! **没有在真机上跑过**：开发机是 macOS（3b 设计开头）。脚本与 unit 的生成逻辑有单测、脚本过了 `sh -n`，
//! 但 systemd、polkit 的实际行为一项都没验证，见 3b 报告（`git show baa43c6:docs/superpowers/phase3/report-3b.md`）。
use crate::platform::{InstallArgs, sh_quote, xml_escape};
use std::path::Path;

/// 服务目录：`bin/` 放 cantabox-gui、mihomo、sing-box（与 sing-box 同目录的 libcronet），
/// `mihomo/`、`singbox/` 是内核家目录。布局与 macOS 相同
pub const SERVICE_DIR: &str = "/opt/cantabox";
pub const SERVICE_SOCKET: &str = "/run/cantabox-gui.sock";
pub const SERVICE_UNIT_NAME: &str = "cantabox-gui.service";
pub const SERVICE_UNIT: &str = "/etc/systemd/system/cantabox-gui.service";

/// systemd 的服务单元。默认的 `KillMode=control-group` 让内核随服务一起停（对应 macOS 上 launchd 清子进程）。
// ponytail: 没加 `ProtectSystem=`、`NoNewPrivileges=` 等沙箱选项：内核要建 TUN、改路由与 DNS，没有真机
// 没法确认哪些选项会误伤。升级路径：有 Linux 机器后逐项加并验证（TUN 能起、卸载后无残留）。
pub fn systemd_unit(owner: &str) -> String {
    format!(
        "[Unit]
Description=CantaBox TUN service (starts and stops the proxy kernel for the tray)
After=network.target

[Service]
ExecStart={SERVICE_DIR}/bin/cantabox-gui service --owner-uid {owner}
Restart=always
RestartSec=1

[Install]
WantedBy=multi-user.target
"
    )
}

/// 发系统通知的命令（libnotify 的 `notify-send`，没装就发不了）。图标是 deb 装进图标主题的那个。
/// 正文桌面会当标记解析，所以要转义；`notify-send` 自己又先把正文里的反斜杠当转义（`g_strcompress`），
/// 所以要写两个。标题两样都不认
pub fn notification(title: &str, body: &str) -> Vec<String> {
    let mut command = vec![
        "notify-send",
        "-a",
        "CantaBox",
        "-i",
        "cantabox-gui",
        "--",
        title,
    ];
    let body = xml_escape(body).replace('\\', r"\\");
    if !body.is_empty() {
        command.push(&body);
    }
    command.into_iter().map(String::from).collect()
}

/// 桌面项规范：Exec 的参数先按引号规则转义（`" \` $ \\` 前加反斜杠，`%` 写两个），
/// 整个值再按字符串规则解读一遍，所以反斜杠要再翻一倍
fn exec_quote(exe: &str) -> String {
    let mut quoted = String::new();
    for c in exe.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '%' => quoted.push_str("%%"),
            c => quoted.push(c),
        }
    }
    format!("\"{}\"", quoted.replace('\\', r"\\"))
}

/// XDG 开机启动项（5b 设计 §1）
pub fn desktop_entry(exe: &str) -> String {
    let exec = exec_quote(exe);
    format!("[Desktop Entry]\nType=Application\nName=CantaBox\nExec={exec}\nTerminal=false\n")
}

/// 装在 `/usr` 里（deb）的有自己的 `.desktop`，直接用；AppImage 没有，要写一个指着它的
/// （叫什么, 写什么）。每种链接各写一个：合成一个的话，已经登记过 `clash` 的，升级后内容对不上，变成“没登记”
#[cfg_attr(any(target_os = "macos", windows), allow(dead_code))]
pub fn link_entry(exe: &str, scheme: &str) -> Option<(String, String)> {
    if exe.starts_with("/usr/") {
        return None;
    }
    let exec = exec_quote(exe);
    // `clash` 的名字是只有它一种的时候起的
    let name = match scheme {
        "clash" => "cantabox-gui-url.desktop".into(),
        _ => format!("cantabox-gui-url-{scheme}.desktop"),
    };
    let kind = link_type(scheme);
    Some((
        name,
        format!(
            "[Desktop Entry]\nType=Application\nName=CantaBox\nExec={exec} %u\nMimeType={kind};\nNoDisplay=true\nTerminal=false\n"
        ),
    ))
}

fn link_type(scheme: &str) -> String {
    format!("x-scheme-handler/{scheme}")
}

/// 要自己写的 `.desktop`：（写到哪, 写什么）
#[cfg(all(unix, not(target_os = "macos")))]
type OwnEntry = (std::path::PathBuf, String);

/// 要设成默认的 `.desktop` 叫什么；deb 自带，AppImage 要自己写一个
#[cfg(all(unix, not(target_os = "macos")))]
fn link_app(exe: &str, scheme: &str) -> Result<(String, Option<OwnEntry>), String> {
    let Some((name, text)) = link_entry(exe, scheme) else {
        return Ok(("cantabox-gui.desktop".into(), None));
    };
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))
        .ok_or_else(|| tr!("读不到 HOME", "HOME is not set").to_string())?;
    let path = data.join("applications").join(&name);
    Ok((name, Some((path, text))))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn links_ours(exe: &str, scheme: &str) -> bool {
    let Ok((name, file)) = link_app(exe, scheme) else {
        return false;
    };
    // AppImage 挪了位置，写过的那个就指着旧的
    if file.is_some_and(|(path, text)| !crate::platform::entry_matches(&path, &text)) {
        return false;
    }
    let out = std::process::Command::new("xdg-mime")
        .args(["query", "default", &link_type(scheme)])
        .output();
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == name)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn claim_links(exe: &str, scheme: &str) -> Result<(), String> {
    let fail = |e: String| trf!("设为默认失败：{e}", "Cannot make it the default: {e}");
    let (name, file) = link_app(exe, scheme)?;
    if let Some((path, text)) = file {
        crate::platform::set_entry(&path, Some(&text)).map_err(|e| fail(e.to_string()))?;
        // 有的桌面靠这份缓存认；没有这个命令也不要紧
        if let Some(dir) = path.parent() {
            let _ = std::process::Command::new("update-desktop-database")
                .arg(dir)
                .output();
        }
    }
    let out = std::process::Command::new("xdg-mime")
        .args(["default", &name, &link_type(scheme)])
        .output()
        .map_err(|e| fail(format!("xdg-mime: {e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(fail(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

/// deb 把程序装在这里（`scripts/package-linux.sh`）
pub const PACKAGE_DIR: &str = "/usr/lib/cantabox-gui";
/// dpkg 装过才有。别的发行版可能把同样的目录重新打成自己的包，那就不能用 apt 去换
pub const DPKG_LIST: &str = "/var/lib/dpkg/info/cantabox-gui.list";

/// 把用户 mihomo 家目录里的地理数据与 provider 缓存复制进服务的家目录（参数都已过 `sh_quote`）。
/// 排除清单与 macOS 的 rsync 一致；`find -type f` 只取普通文件，不跟符号链接
fn copy_user_home_cmd(user_home: &str, dest: &str) -> String {
    format!(
        "(cd {user_home} && find . -type f ! -name 'candidate.yaml' ! -name 'good.yaml' ! -name '*.log' ! -name 'cache.db' -print0 | tar -cf - --null -T -) | (cd {dest} && tar -xf -) || true"
    )
}

/// 以 root 执行的安装脚本（POSIX sh）。重复执行 = 升级/重装。
/// 凡是插进脚本的路径与内容都过 `sh_quote`，用户目录里有空格、引号也不会破。
// ponytail: 信任前提同 macOS（3a 设计 §4.1）：复制来源都在用户可写路径上，用户点授权时那里是什么就以 root 装什么，
// 没有签名挡不住（6a 决定暂不签名）；装好后由 root 所有的 `bin/` 守住边界。
// 复制地理数据是尽力而为：管道里前一段失败看不见（POSIX sh 没有 pipefail），空目录会让 tar 报错，所以整条 `|| true`——
// 内核缺了数据会自己下载。只复制普通文件（`find -type f` 不跟符号链接），与 macOS 的 `rsync --no-links` 同一用意。
pub fn install_script(a: &InstallArgs) -> String {
    install_script_in(a, SERVICE_DIR, SERVICE_UNIT)
}

/// `install_script` 的目录可替换版：测试把目录指到临时位置，真的跑一遍脚本
fn install_script_in(a: &InstallArgs, service_dir: &str, unit_path: &str) -> String {
    let p = |s: &str| sh_quote(&format!("{service_dir}/{s}"));
    let (dir, bin, mihomo_home, singbox_home) =
        (sh_quote(service_dir), p("bin"), p("mihomo"), p("singbox"));
    let q = |path: &std::path::Path| sh_quote(&path.to_string_lossy());
    let user_home = q(&a.user_mihomo_home);
    // sing-box 旁边的 libcronet*（naive 要用，设计 §10）一起装进 bin/
    let cronet_glob = a
        .singbox
        .parent()
        .map(|d| sh_quote(&format!("{}/libcronet", d.to_string_lossy())))
        .unwrap_or_else(|| sh_quote("libcronet"));
    format!(
        r#"set -e
systemctl stop {unit_name} 2>/dev/null || true
mkdir -p {dir} {bin} {mihomo_home} {singbox_home}
chown root:root {dir} {bin} {mihomo_home} {singbox_home}
chmod 755 {dir} {bin}
chmod 700 {mihomo_home} {singbox_home}
install -m 755 -o root -g root {exe} {bin_exe}
install -m 755 -o root -g root {mihomo} {bin_mihomo}
install -m 755 -o root -g root {singbox} {bin_singbox}
for f in {cronet_glob}*; do
  if [ -f "$f" ]; then install -m 755 -o root -g root "$f" {bin}/; fi
done
if [ -d {user_home} ]; then
  {copy_geodata}
  chown -R root:root {mihomo_home}
  chmod -R go-rwx {mihomo_home}
fi
printf %s {unit_body} > {unit}
chown root:root {unit}
chmod 644 {unit}
systemctl daemon-reload
systemctl enable {unit_name}
systemctl restart {unit_name}
"#,
        copy_geodata = copy_user_home_cmd(&user_home, &mihomo_home),
        unit_name = SERVICE_UNIT_NAME,
        unit = sh_quote(unit_path),
        unit_body = sh_quote(&systemd_unit(&a.owner)),
        exe = q(&a.exe),
        mihomo = q(&a.mihomo),
        singbox = q(&a.singbox),
        bin_exe = p("bin/cantabox-gui"),
        bin_mihomo = p("bin/mihomo"),
        bin_singbox = p("bin/sing-box"),
    )
}

/// 以 root 执行的卸载脚本：停并停用服务、删单元、套接字与服务目录。别的东西（用户数据、日志）不碰
pub fn uninstall_script() -> String {
    format!(
        "systemctl disable --now {SERVICE_UNIT_NAME} 2>/dev/null || true\n\
         rm -f {} {}\n\
         systemctl daemon-reload\n\
         systemctl reset-failed {SERVICE_UNIT_NAME} 2>/dev/null || true\n\
         rm -rf {}\n",
        sh_quote(SERVICE_UNIT),
        sh_quote(SERVICE_SOCKET),
        sh_quote(SERVICE_DIR)
    )
}

/// `pkexec` 失败时给托盘看的文字。退出码来自 pkexec(1)：126 = 用户关掉了授权框，127 = 没拿到授权
/// （没有认证代理、密码错、不是管理员）；其余是脚本自己的失败，取 stderr 第一行
pub fn pkexec_error(code: Option<i32>, stderr: &str) -> String {
    let first = stderr.lines().map(str::trim).find(|l| !l.is_empty());
    match (code, first) {
        (Some(126), _) => tr!("用户取消了授权", "Authorization was cancelled").into(),
        (Some(127), Some(l)) => {
            trf!(
                "没有获得管理员授权（没有 polkit 认证代理，或密码不对）：{l}",
                "Not authorized (no polkit agent, or wrong password): {l}"
            )
        }
        (Some(127), None) => tr!(
            "没有获得管理员授权（没有 polkit 认证代理，或密码不对）",
            "Not authorized (no polkit agent, or wrong password)"
        )
        .into(),
        (_, Some(l)) => l.into(),
        (Some(c), None) => trf!("pkexec 失败（退出码 {c}）", "pkexec failed (exit code {c})"),
        (None, None) => tr!("pkexec 被信号终止", "pkexec was terminated by a signal").into(),
    }
}

/// 弹 polkit 授权框并以 root 执行 TUN 服务的脚本；会阻塞到用户操作完，调用方放线程里。
/// 脚本经命令行内联、不落临时文件：落盘的话，授权到执行之间同用户进程可以替换它（3a 设计 §4.1）
#[cfg(target_os = "linux")]
fn run_privileged(script: &str) -> Result<(), String> {
    // sd_booted() 的标准判断：只有以 systemd 为 init 启动时这个目录才在
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        return Err(tr!(
            "TUN 服务需要 systemd（没有检测到正在运行的 systemd）",
            "The TUN service needs systemd (no running systemd found)"
        )
        .into());
    }
    pkexec(script)
}

/// 这里不查 systemd：升级 deb 用不着它
fn pkexec(script: &str) -> Result<(), String> {
    let out = std::process::Command::new("pkexec")
        .args(["/bin/sh", "-c", script])
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => tr!(
                "找不到 pkexec（请安装 polkit）",
                "pkexec not found (install polkit)"
            )
            .to_string(),
            _ => trf!("无法运行 pkexec：{e}", "Cannot run pkexec: {e}"),
        })?;
    if out.status.success() {
        Ok(())
    } else {
        Err(pkexec_error(
            out.status.code(),
            &String::from_utf8_lossy(&out.stderr),
        ))
    }
}

#[cfg(not(target_os = "linux"))]
fn run_privileged(_script: &str) -> Result<(), String> {
    Err(tr!(
        "Linux 的 TUN 服务只能在 Linux 上安装",
        "The Linux TUN service can only be installed on Linux"
    )
    .into())
}

/// 以 root 执行的升级脚本：先复制到别人写不了的新目录再核对，装的就是核对过的那份——
/// 授权框开着的时候，用户目录里那份还能被同一个用户的别的程序换掉
pub fn upgrade_script(deb: &Path, sha256: &str, version: &str) -> String {
    let (deb, version) = (sh_quote(&deb.to_string_lossy()), sh_quote(version));
    // 目录是 0755：apt 用另一个用户去读它。只有 root 写得了就够了
    format!(
        r#"set -e
umask 022
d=$(mktemp -d /var/tmp/cantabox-upgrade.XXXXXX)
trap 'rm -rf "$d"' EXIT
chmod 755 "$d"
f="$d/cantabox-gui.deb"
cp -- {deb} "$f"
echo {sha256}"  $f" | sha256sum -c - >/dev/null 2>&1 || {{ echo 'sha256 mismatch' >&2; exit 3; }}
[ "$(dpkg-deb -f "$f" Package)" = cantabox-gui ] || {{ echo 'not a cantabox-gui package' >&2; exit 3; }}
[ "$(dpkg-deb -f "$f" Version)" = {version} ] || {{ echo 'unexpected version' >&2; exit 3; }}
DEBIAN_FRONTEND=noninteractive apt-get install -y "$f" >&2
"#
    )
}

/// 弹 polkit 授权框装下载好的 deb
pub fn upgrade(deb: &Path, sha256: &str, version: &str) -> Result<(), String> {
    pkexec(&upgrade_script(deb, sha256, version))
}

pub fn install(a: &InstallArgs) -> Result<(), String> {
    let appdir = std::env::var_os("APPDIR");
    if !crate::platform::in_appimage(&a.exe, appdir.as_deref()) {
        return run_privileged(&install_script(a));
    }
    // AppImage 里的文件在用户的 FUSE 挂载点上，root 读不到。拷出来的来源同样在用户可写路径上，信任前提不变
    let dir =
        std::env::temp_dir().join(format!("cantabox-install-{}", crate::store::random_hex(8)));
    let result = stage(a, &dir)
        .map_err(|e| {
            trf!(
                "准备安装文件失败：{e}",
                "Cannot prepare the files to install: {e}"
            )
        })
        .and_then(|staged| run_privileged(&install_script(&staged)));
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// 把要装的三个程序与 sing-box 旁的 `libcronet*` 拷进新目录 `dir`（0700；已经存在就失败）
fn stage(a: &InstallArgs, dir: &Path) -> std::io::Result<InstallArgs> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    let copy = |from: &Path, name: &std::ffi::OsStr| {
        let to = dir.join(name);
        std::fs::copy(from, &to).map(|_| to)
    };
    for entry in a
        .singbox
        .parent()
        .into_iter()
        .flat_map(std::fs::read_dir)
        .flatten()
    {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("libcronet") && entry.path().is_file() {
            copy(&entry.path(), &name)?;
        }
    }
    Ok(InstallArgs {
        exe: copy(&a.exe, "cantabox-gui".as_ref())?,
        mihomo: copy(&a.mihomo, "mihomo".as_ref())?,
        singbox: copy(&a.singbox, "sing-box".as_ref())?,
        user_mihomo_home: a.user_mihomo_home.clone(),
        owner: a.owner.clone(),
    })
}

pub fn uninstall() -> Result<(), String> {
    run_privileged(&uninstall_script())
}

/// 服务不改系统 DNS
// ponytail: TUN 下发往局域网 DNS 的查询在 Linux 上是否绕过 TUN 没验证过，有机器时测（macOS 上会，见 `sysdns`）
pub fn dns_tool() -> Option<crate::service::sysdns::Run> {
    None
}

/// 单元文件或服务目录在就算注册过（`platform::registered`）。两处都是 root 建的、人人可读
pub fn registered() -> bool {
    std::path::Path::new(SERVICE_UNIT).exists() || std::path::Path::new(SERVICE_DIR).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 桌面项规范：Exec 里的参数先按引号规则转义，整个值再按字符串规则把反斜杠翻倍，`%` 写两个
    #[test]
    fn desktop_entry_quotes_exec() {
        for (exe, line) in [
            ("/opt/a b/cantabox-gui", r#"Exec="/opt/a b/cantabox-gui""#),
            (
                r#"/x/$d/\e/"q"/`t`/100%"#,
                r#"Exec="/x/\\$d/\\\\e/\\"q\\"/\\`t\\`/100%%""#,
            ),
        ] {
            let d = desktop_entry(exe);
            assert!(d.lines().any(|l| l == line), "{exe:?} 应得 {line}\n{d}");
            assert!(d.starts_with("[Desktop Entry]\n"), "{d}");
            assert!(d.contains("\nType=Application\n"), "{d}");
        }
    }

    fn args() -> InstallArgs {
        InstallArgs {
            exe: "/tmp/a b'c/cantabox-gui".into(),
            mihomo: "/tmp/m x/mihomo".into(),
            singbox: "/tmp/s'y/sing-box".into(),
            user_mihomo_home: "/home/u v/.local/share/cantabox-gui/mihomo".into(),
            owner: "1000".into(),
        }
    }

    #[test]
    fn unit_fields() {
        let u = systemd_unit("1000");
        for want in [
            "[Unit]",
            "[Service]",
            "[Install]",
            "ExecStart=/opt/cantabox/bin/cantabox-gui service --owner-uid 1000\n",
            "Restart=always",
            "WantedBy=multi-user.target",
        ] {
            assert!(u.contains(want), "缺 {want}\n{u}");
        }
        // 不要意外加上会让内核留下来的设置：服务停了内核必须跟着停
        assert!(!u.contains("KillMode"), "{u}");
        // 单元里每个键都是 `Key=value` 或段头，没有多余的空白前缀（systemd 对缩进宽容，但这里没有理由出现）
        for l in u.lines().filter(|l| !l.is_empty()) {
            assert!(l.starts_with('[') || l.contains('='), "{l}");
        }
    }

    #[test]
    fn install_script_quotes_and_orders_steps() {
        let s = install_script(&args());
        // 带空格和单引号的路径必须被整体引起来
        assert!(s.contains("'/tmp/a b'\\''c/cantabox-gui'"), "{s}");
        assert!(s.contains("'/tmp/s'\\''y/sing-box'"), "{s}");
        assert!(
            s.contains("'/home/u v/.local/share/cantabox-gui/mihomo'"),
            "{s}"
        );
        // libcronet 从 sing-box 所在目录找
        assert!(s.contains("'/tmp/s'\\''y/libcronet'*"), "{s}");
        for exclude in ["'candidate.yaml'", "'good.yaml'", "'*.log'", "'cache.db'"] {
            assert!(
                s.contains(&format!("! -name {exclude}")),
                "缺排除 {exclude}\n{s}"
            );
        }
        // 只复制普通文件，不跟符号链接
        assert!(s.contains("find . -type f"), "{s}");
        // 三个可执行文件落到 bin/，内核叫 sing-box 不是 singbox
        for dst in ["bin/cantabox-gui'", "bin/mihomo'", "bin/sing-box'"] {
            assert!(s.contains(dst), "缺 {dst}\n{s}");
        }
        // 顺序：先停旧服务，再装文件，再写单元，最后启用并重启
        let pos = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("缺 {needle}\n{s}"));
        assert!(pos("systemctl stop") < pos("install -m 755"));
        assert!(pos("install -m 755") < pos("tar -cf"));
        assert!(pos("tar -cf") < pos("chown -R root:root"));
        assert!(pos("chown -R root:root") < pos("printf %s"));
        assert!(pos("printf %s") < pos("systemctl daemon-reload"));
        assert!(pos("systemctl daemon-reload") < pos("systemctl enable"));
        assert!(pos("systemctl enable") < pos("systemctl restart"));
        assert!(s.starts_with("set -e\n"));
        // 单元内容整体被引起来（里面有换行与等号）
        assert!(s.contains("printf %s '[Unit]\n"), "{s}");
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
            "systemctl disable --now cantabox-gui.service 2>/dev/null || true\n\
             rm -f '/etc/systemd/system/cantabox-gui.service' '/run/cantabox-gui.sock'\n\
             systemctl daemon-reload\n\
             systemctl reset-failed cantabox-gui.service 2>/dev/null || true\n\
             rm -rf '/opt/cantabox'\n"
        );
    }

    #[test]
    fn pkexec_error_cases() {
        assert_eq!(pkexec_error(Some(126), ""), "用户取消了授权");
        // 取消的判断只看退出码：stderr 里碰巧有别的字不算
        assert_eq!(
            pkexec_error(Some(126), "Error: not authorized\n"),
            "用户取消了授权"
        );
        assert!(pkexec_error(Some(127), "").contains("polkit"));
        let e = pkexec_error(
            Some(127),
            "\nError executing command as another user: Not authorized\n",
        );
        assert!(e.contains("polkit") && e.contains("Not authorized"), "{e}");
        // 脚本自己的失败：取 stderr 第一行非空行
        assert_eq!(
            pkexec_error(
                Some(1),
                "\n  install: cannot stat '/x': No such file or directory\nmore\n"
            ),
            "install: cannot stat '/x': No such file or directory"
        );
        assert_eq!(pkexec_error(Some(2), ""), "pkexec 失败（退出码 2）");
        assert_eq!(pkexec_error(None, ""), "pkexec 被信号终止");
    }

    #[test]
    fn link_entry_cases() {
        assert_eq!(
            link_entry("/usr/lib/cantabox-gui/cantabox-gui", "clash"),
            None
        );
        let exe = "/home/张 三/50% \"$x\"/CantaBox.AppImage";
        // 每种链接各写一个文件：合成一个的话，0.2.1 登记过 `clash` 的，升级后内容对不上，变成“没登记”
        let old = "[Desktop Entry]\nType=Application\nName=CantaBox\nExec=\"/home/张 三/50%% \\\\\"\\\\$x\\\\\"/CantaBox.AppImage\" %u\nMimeType=x-scheme-handler/clash;\nNoDisplay=true\nTerminal=false\n";
        let (name, text) = link_entry(exe, "clash").unwrap();
        assert_eq!(
            (name.as_str(), text.as_str()),
            ("cantabox-gui-url.desktop", old)
        );
        let (name, text) = link_entry(exe, "cantabox").unwrap();
        assert_eq!(name, "cantabox-gui-url-cantabox.desktop");
        assert_eq!(text, old.replace("handler/clash", "handler/cantabox"));
        assert!(!desktop_entry("/x").contains("%u"), "开机启动项不带参数");

        let packaged = include_str!("../../packaging/linux/cantabox-gui.desktop");
        for line in [
            "Exec=cantabox-gui %u",
            "MimeType=x-scheme-handler/clash;x-scheme-handler/sing-box;x-scheme-handler/singbox;x-scheme-handler/cantabox;",
        ] {
            assert!(packaged.lines().any(|l| l == line), "缺: {line}");
        }
    }

    /// 卸载 deb 时跑的是静态脚本，不能和设置页的卸载各说各话
    #[test]
    fn deb_prerm_does_what_uninstall_does() {
        let prerm = include_str!("../../packaging/linux/prerm");
        for line in uninstall_script().lines() {
            assert!(prerm.lines().any(|l| l.trim() == line), "prerm 缺: {line}");
        }
    }

    /// AppImage 里的文件在用户的 FUSE 挂载点上，root 读不到：授权前先拷到只有自己能进的新目录
    #[test]
    fn stage_copies_programs_out_of_the_mount() {
        let d = tempfile::tempdir().unwrap();
        let (mount, out) = (d.path().join("mount"), d.path().join("stage"));
        std::fs::create_dir(&mount).unwrap();
        for f in [
            "cantabox-gui",
            "mihomo",
            "sing-box",
            "libcronet.so",
            "unrelated.so",
        ] {
            std::fs::write(mount.join(f), f).unwrap();
        }
        let a = InstallArgs {
            exe: mount.join("cantabox-gui"),
            mihomo: mount.join("mihomo"),
            singbox: mount.join("sing-box"),
            ..args()
        };
        let s = stage(&a, &out).unwrap();
        for (path, body) in [
            (&s.exe, "cantabox-gui"),
            (&s.mihomo, "mihomo"),
            (&s.singbox, "sing-box"),
            (&out.join("libcronet.so"), "libcronet.so"),
        ] {
            assert_eq!(path.parent(), Some(out.as_path()), "{path:?}");
            assert_eq!(std::fs::read_to_string(path).unwrap(), body);
        }
        assert!(!out.join("unrelated.so").exists(), "只带 libcronet*");
        assert_eq!(
            (&s.user_mihomo_home, &s.owner),
            (&a.user_mihomo_home, &a.owner)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        // 目录已经在（可能是别人抢先建的）就不用它
        assert!(stage(&a, &out).is_err());
    }

    /// 真的把安装脚本跑一遍（普通用户、目录指到临时位置）：`systemctl`、`chown` 换成记录调用的桩，
    /// `install` 去掉 `-o root -g root`（非 root 做不到）再交给真的 install。
    /// 验证 `set -e` 下的整条流程：建目录与权限、复制三个程序与 libcronet、复制地理数据（排除清单）、
    /// 写单元、systemctl 调用顺序；再跑一遍确认重装（升级）同样成功
    #[cfg(unix)]
    #[test]
    fn install_script_runs_end_to_end() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let (stubs, log) = (p.join("stubs"), p.join("calls.log"));
        std::fs::create_dir_all(&stubs).unwrap();
        let stub = |name: &str, body: &str| {
            let f = stubs.join(name);
            std::fs::write(&f, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let record = format!(
            "echo \"$(basename \"$0\") $*\" >> {}",
            sh_quote(&log.to_string_lossy())
        );
        stub("systemctl", &record);
        stub("chown", &record);
        stub(
            "install",
            "n=$#; i=0\nwhile [ $i -lt $n ]; do a=$1; shift; i=$((i+1)); case \"$a\" in -o|-g) shift; i=$((i+1));; *) set -- \"$@\" \"$a\";; esac; done\nexec /usr/bin/install \"$@\"",
        );

        let (kdir, home) = (p.join("kernels"), p.join("home/mihomo"));
        std::fs::create_dir_all(&kdir).unwrap();
        std::fs::create_dir_all(home.join("sub")).unwrap();
        for (f, body) in [
            ("cantabox-gui", "app"),
            ("kernels/mihomo", "m"),
            ("kernels/sing-box", "s"),
            ("kernels/libcronet.so", "c1"),
            ("kernels/libcronet.so.2", "c2"),
            ("kernels/unrelated.so", "u"),
            ("home/mihomo/GeoIP.dat", "g"),
            ("home/mihomo/sub/rules.yaml", "r"),
            ("home/mihomo/good.yaml", "secret"),
            ("home/mihomo/kernel.log", "log"),
        ] {
            std::fs::write(p.join(f), body).unwrap();
        }
        let a = InstallArgs {
            exe: p.join("cantabox-gui"),
            mihomo: kdir.join("mihomo"),
            singbox: kdir.join("sing-box"),
            user_mihomo_home: home,
            owner: "1000".into(),
        };
        let (svc, unit) = (p.join("opt/cantabox"), p.join("cantabox-gui.service"));
        let script = install_script_in(&a, &svc.to_string_lossy(), &unit.to_string_lossy());
        let run = || {
            let path = format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap());
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .env("PATH", path)
                .output()
                .unwrap()
        };
        for round in 1..=2 {
            let out = run();
            assert!(
                out.status.success(),
                "第 {round} 次：{}",
                String::from_utf8_lossy(&out.stderr)
            );
            for f in [
                "cantabox-gui",
                "mihomo",
                "sing-box",
                "libcronet.so",
                "libcronet.so.2",
            ] {
                let m = std::fs::metadata(svc.join("bin").join(f)).unwrap();
                assert_eq!(m.permissions().mode() & 0o777, 0o755, "{f}");
            }
            assert!(!svc.join("bin/unrelated.so").exists(), "只带 libcronet*");
            assert_eq!(
                std::fs::read_to_string(svc.join("mihomo/GeoIP.dat")).unwrap(),
                "g"
            );
            assert!(svc.join("mihomo/sub/rules.yaml").is_file());
            for no in ["good.yaml", "kernel.log"] {
                assert!(!svc.join("mihomo").join(no).exists(), "{no} 不该被复制");
            }
            for h in ["mihomo", "singbox"] {
                let m = std::fs::metadata(svc.join(h)).unwrap();
                assert_eq!(m.permissions().mode() & 0o777, 0o700, "{h} 家目录要 0700");
            }
            let u = std::fs::read_to_string(&unit).unwrap();
            assert_eq!(u, systemd_unit("1000"));
            assert_eq!(
                std::fs::metadata(&unit).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        // systemctl 调用顺序（两轮各一遍）
        let calls = std::fs::read_to_string(&log).unwrap();
        let sysctl: Vec<&str> = calls
            .lines()
            .filter_map(|l| l.strip_prefix("systemctl "))
            .collect();
        let one = [
            "stop cantabox-gui.service",
            "daemon-reload",
            "enable cantabox-gui.service",
            "restart cantabox-gui.service",
        ];
        assert_eq!(sysctl, [one, one].concat(), "{calls}");
    }

    /// 真实 find + tar 管道在一棵临时目录树上的行为：排除清单生效、符号链接不被复制。
    /// 用的就是写进安装脚本的那条命令；bsdtar（macOS）与 GNU tar（Linux）都支持 `--null -T -`
    #[cfg(unix)]
    #[test]
    fn copy_pipeline_skips_excluded_and_symlinks() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src"), d.path().join("dst"));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        for f in [
            "GeoIP.dat",
            "sub/rules.yaml",
            "good.yaml",
            "candidate.yaml",
            "a.log",
            "cache.db",
        ] {
            std::fs::write(src.join(f), "x").unwrap();
        }
        symlink("/etc/passwd", src.join("link.dat")).unwrap();
        let cmd = copy_user_home_cmd(
            &sh_quote(&src.to_string_lossy()),
            &sh_quote(&dst.to_string_lossy()),
        );
        let st = std::process::Command::new("/bin/sh")
            .args(["-c", &cmd])
            .status()
            .unwrap();
        assert!(st.success());
        assert!(dst.join("GeoIP.dat").is_file() && dst.join("sub/rules.yaml").is_file());
        for no in [
            "good.yaml",
            "candidate.yaml",
            "a.log",
            "cache.db",
            "link.dat",
        ] {
            assert!(!dst.join(no).exists(), "{no} 不该被复制");
        }
        // 源目录是空的（或不存在）也不让整个安装脚本失败：命令整体 `|| true`
        let empty = d.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let cmd = copy_user_home_cmd(
            &sh_quote(&empty.to_string_lossy()),
            &sh_quote(&dst.to_string_lossy()),
        );
        let st = std::process::Command::new("/bin/sh")
            .args(["-ec", &cmd])
            .status()
            .unwrap();
        assert!(st.success(), "set -e 下空目录也要过");
    }

    /// 真的用 sh 跑，桩掉 `apt-get`、`dpkg-deb`。核对的必须是 root 自己那份：授权框开着的时候原来那份还能被换
    #[cfg(unix)]
    #[test]
    fn upgrade_script_installs_only_what_was_checked() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let stubs = d.path().join("bin");
        std::fs::create_dir(&stubs).unwrap();
        let log = d.path().join("log");
        let stub = |name: &str, body: &str| {
            let f = stubs.join(name);
            std::fs::write(&f, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&f, PermissionsExt::from_mode(0o755)).unwrap();
        };
        let l = sh_quote(&log.to_string_lossy());
        stub(
            "apt-get",
            &format!(
                r#"for f; do :; done; {{ echo "$f"; ls -ld "$(dirname "$f")"; cat "$f"; }} >> {l}; exit ${{APT:-0}}"#
            ),
        );
        stub(
            "dpkg-deb",
            r#"case "$3" in Package) echo "${PKG:-cantabox-gui}";; Version) echo 2.0.0;; esac"#,
        );
        if cfg!(target_os = "macos") {
            stub("sha256sum", r#"exec shasum -a 256 "$@""#);
        }
        let deb = d.path().join("it's a $(touch x) file.deb");
        std::fs::write(&deb, "package").unwrap();
        let sum = crate::update::sha256(b"package");
        let run = |sum: &str, version: &str, env: &[(&str, &str)]| {
            let _ = std::fs::remove_file(&log);
            let path = format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap());
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(upgrade_script(&deb, sum, version))
                .current_dir(d.path())
                .env("PATH", path)
                .envs(env.iter().copied())
                .output()
                .unwrap();
            (
                out.status.success(),
                std::fs::read_to_string(&log).unwrap_or_default(),
            )
        };
        let (ok, installed) = run(&sum, "2.0.0", &[]);
        assert!(ok && installed.ends_with("package"), "{installed}");
        let used = Path::new(installed.lines().next().unwrap());
        assert_ne!(used.parent(), deb.parent());
        assert!(installed.contains("drwxr-xr-x"), "别人写不了：{installed}");
        assert!(!used.parent().unwrap().exists(), "用完要删");
        assert!(!d.path().join("x").exists());

        for (what, sum, version, env) in [
            ("摘要不对", "0".repeat(64), "2.0.0", &[][..]),
            ("版本不对", sum.clone(), "3.0.0", &[]),
            ("不是我们的包", sum.clone(), "2.0.0", &[("PKG", "evil")]),
        ] {
            let (ok, installed) = run(&sum, version, env);
            assert!(!ok && installed.is_empty(), "{what}");
        }
        assert!(!run(&sum, "2.0.0", &[("APT", "100")]).0, "装不上要报错");
    }
}
