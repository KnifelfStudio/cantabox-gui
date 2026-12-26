//! 三平台开关系统代理（设计 §9）。HTTP、HTTPS、SOCKS 都指向 mixed-port。
//! 开关只在 macOS 上验证过；Windows 与 Linux 分支没在真机上跑过。
//! `bypass` 是用户加的绕过名单（`store::check_bypass` 校验过），接在缺省的后面。
#[cfg(unix)]
use std::process::Command;
use std::time::{Duration, Instant};

const HOST: &str = "127.0.0.1";

/// 环境变量按哪种命令行的写法给
#[derive(Clone, Copy)]
pub enum Syntax {
    Unix,
    PowerShell,
    Cmd,
}

/// 粘进终端就能用的一行。`all_proxy` 也写 `http://`：混合端口两种都收，而写成 `socks5://` 的话
/// 没装 SOCKS 支持的程序（如 Python 的 httpx）连别的请求也一起报错
pub fn proxy_env(syntax: Syntax, port: u16) -> String {
    let set = ["http_proxy", "https_proxy", "all_proxy"].map(|name| {
        let url = format!("http://{HOST}:{port}");
        match syntax {
            Syntax::Unix => format!("{name}={url}"),
            Syntax::PowerShell => format!("$env:{name}=\"{url}\""),
            Syntax::Cmd => format!("set \"{name}={url}\""),
        }
    });
    match syntax {
        Syntax::Unix => format!("export {}", set.join(" ")),
        Syntax::PowerShell => set.join("; "),
        Syntax::Cmd => set.join(" & "),
    }
}

/// 生效的系统代理
#[derive(Debug, PartialEq)]
pub struct Now {
    /// macOS 的主网络服务：系统代理按网络服务存，换到新插的网卡就没了。别的平台不分，恒为空
    pub primary: String,
    /// 还指着我们
    pub ours: bool,
}

/// 决定要不要把系统代理设回去（7b 设计 §2.1）
#[derive(Default)]
pub struct Watch {
    primary: Option<String>,
    /// 最近一分钟内重设的时刻
    resets: Vec<Instant>,
    /// 别的程序反复改：停手，等用户再拨一次开关
    pub gave_up: bool,
}

impl Watch {
    /// `guard`：防篡改，只要不是我们就重设；没开的话只有换了网络才重设
    pub fn check(&mut self, now: &Now, guard: bool, at: Instant) -> bool {
        let moved = self.primary.as_ref().is_some_and(|p| *p != now.primary);
        self.primary = Some(now.primary.clone());
        if now.ours || self.gave_up || !(guard || moved) {
            return false;
        }
        self.resets
            .retain(|t| at.duration_since(*t) < Duration::from_secs(60));
        self.gave_up = self.resets.len() >= 3;
        if !self.gave_up {
            self.resets.push(at);
        }
        !self.gave_up
    }
}

/// 几项设置是不是都还是我们写的样子：有一项不是就是被改过，有读不出来的说不准（None）
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn all_ours<const N: usize>(items: [Option<bool>; N]) -> Option<bool> {
    if items.contains(&Some(false)) {
        return Some(false);
    }
    (!items.contains(&None)).then_some(true)
}

/// macOS、Windows 用通配写法
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
pub fn bypass_list() -> Vec<String> {
    let mut v: Vec<String> = ["localhost", "127.0.0.1", "10.*", "192.168.*", "*.local"]
        .map(String::from)
        .into();
    v.extend((16..=31).map(|n| format!("172.{n}.*")));
    v
}

#[cfg(unix)]
fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let o = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| trf!("无法运行 {cmd}：{e}", "Cannot run {cmd}: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into())
    } else {
        // `networksetup` 把错误写在标准输出，标准错误是空的
        let err = [&o.stderr, &o.stdout]
            .map(|b| String::from_utf8_lossy(b).trim().to_string())
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| o.status.to_string());
        Err(trf!("{cmd} 失败：{err}", "Running {cmd} failed: {err}"))
    }
}

/// `networksetup -listallnetworkservices` 的输出：首行是说明，带 `*` 的是已禁用的服务。
pub fn macos_services(out: &str) -> Vec<String> {
    out.lines()
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('*'))
        .map(String::from)
        .collect()
}

/// `networksetup -get…proxy` 的输出：代理开着并且指向本机的 `port` 吗。认不出格式是 None
fn macos_points_to(out: &str, port: u16) -> Option<bool> {
    let field = |name: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
    };
    let enabled = field("Enabled")? == "Yes";
    Some(enabled && field("Server")? == HOST && field("Port")? == port.to_string())
}

#[cfg(target_os = "macos")]
pub fn set(port: u16, on: bool, bypass: &[String]) -> Result<(), String> {
    macos_set(&|args| run("networksetup", args), port, on, bypass)
}

/// 现在生效的是不是我们。没网、读不出来是 None。
/// 没开防篡改时也要读：换了网络要跟过去。只起一个 `scutil`
#[cfg(target_os = "macos")]
pub fn now(port: u16, _guard: bool) -> Option<Now> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("scutil")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let script = "open\nshow State:/Network/Global/IPv4\nshow State:/Network/Global/IPv6\nshow State:/Network/Global/Proxies\nquit\n";
    let _ = child.stdin.take()?.write_all(script.as_bytes());
    let out = child.wait_with_output().ok()?;
    macos_now(&String::from_utf8_lossy(&out.stdout), port)
}

/// 上面那几条 `show` 的输出。只看每个字典的第一层：`__SCOPED__` 里是各网卡自己的代理，字段名一样
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_now(out: &str, port: u16) -> Option<Now> {
    let mut depth = 0;
    let mut fields = Vec::new();
    for line in out.lines().map(str::trim) {
        if line == "}" {
            depth -= 1;
        } else {
            if depth == 1 {
                fields.extend(line.split_once(" :").map(|(k, v)| (k, v.trim())));
            }
            depth += i32::from(line.ends_with('{'));
        }
    }
    let get = |name: &str| fields.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
    let port = port.to_string();
    let ours = ["HTTP", "HTTPS", "SOCKS"].iter().all(|k| {
        get(&format!("{k}Enable")) == Some("1")
            && get(&format!("{k}Proxy")) == Some(HOST)
            && get(&format!("{k}Port")) == Some(&port)
    });
    let primary = get("PrimaryService")?.into();
    Some(Now { primary, ours })
}

/// 每个网络服务都试一遍。开：有一个设成就算开了，不然一个设不了代理的服务（如某些 VPN）会让功能整个不能用；
/// 一个都没成就把设到一半的收回来再报错。关：只关还指着我们的（别的代理软件后来改过的不动，同 `sysdns::restore`），
/// 读不出来的照样关；指着我们却关不掉的才算失败，引擎会记着下次再关。`port` 在关的时候是当初设上去的那个。
/// `networksetup` 是参数，测试里换成假的
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_set(
    networksetup: &dyn Fn(&[&str]) -> Result<String, String>,
    port: u16,
    on: bool,
    bypass: &[String],
) -> Result<(), String> {
    const KINDS: [&str; 3] = ["webproxy", "securewebproxy", "socksfirewallproxy"];
    let services = macos_services(&networksetup(&["-listallnetworkservices"])?);
    let p = port.to_string();
    let bypass = [&bypass_list(), bypass].concat();
    let turn_on = |svc: &str| {
        for k in KINDS {
            networksetup(&[&format!("-set{k}"), svc, HOST, &p])?;
        }
        let mut args = vec!["-setproxybypassdomains", svc];
        args.extend(bypass.iter().map(String::as_str));
        networksetup(&args).map(drop)
    };
    let turn_off = |svc: &str| {
        let mut r = Ok(());
        for k in KINDS {
            let now = networksetup(&[&format!("-get{k}"), svc]).ok();
            let ours = now.as_deref().and_then(|o| macos_points_to(o, port));
            if ours == Some(false) {
                continue;
            }
            if let Err(e) = networksetup(&[&format!("-set{k}state"), svc, "off"])
                // 状态都读不出来的，多半是不支持代理的服务
                && ours.is_some()
            {
                r = Err(e);
            }
        }
        r
    };
    let failed: Vec<String> = services
        .iter()
        .filter_map(|svc| {
            let r = if on { turn_on(svc) } else { turn_off(svc) };
            r.err()
                .map(|e| trf!("{svc} 没改成：{e}", "{svc} was not changed: {e}"))
        })
        .collect();
    if failed.is_empty() {
        return Ok(());
    }
    if on {
        if failed.len() < services.len() {
            eprintln!(
                "cantabox-gui: 部分网络服务没设上系统代理: {}",
                failed.join("; ")
            );
            return Ok(());
        }
        for svc in &services {
            let _ = turn_off(svc);
        }
    }
    Err(failed.join("; "))
}

#[cfg(windows)]
const WINDOWS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[cfg(windows)]
pub fn set(port: u16, on: bool, bypass: &[String]) -> Result<(), String> {
    use crate::platform::windows::{Reg, proxy_changed, reg_get_sz, reg_set};
    let set = |name: &str, value: Reg| match reg_set(WINDOWS_KEY, name, value) {
        0 => Ok(()),
        code => Err(trf!(
            "写系统代理设置失败：错误 {code}",
            "Cannot write the system proxy settings: error {code}"
        )),
    };
    let ours = format!("{HOST}:{port}");
    if !on && reg_get_sz(WINDOWS_KEY, "ProxyServer").is_some_and(|now| now != ours) {
        return Ok(()); // 别的代理软件后来改过的不动（同 `macos_set`）
    }
    if on {
        set("ProxyServer", Reg::Sz(&ours))?;
        let list = [&bypass_list(), bypass].concat().join(";");
        set("ProxyOverride", Reg::Sz(&format!("{list};<local>")))?;
    }
    set("ProxyEnable", Reg::Dword(on.into()))?;
    proxy_changed();
    Ok(())
}

/// 没开防篡改就不用看：系统代理不分网卡，换网络不会丢
#[cfg(windows)]
pub fn now(port: u16, guard: bool) -> Option<Now> {
    use crate::platform::windows::{reg_get_dword, reg_get_sz};
    if !guard {
        return None;
    }
    let ours = all_ours([
        reg_get_dword(WINDOWS_KEY, "ProxyEnable").map(|n| n == 1),
        reg_get_sz(WINDOWS_KEY, "ProxyServer").map(|now| now == format!("{HOST}:{port}")),
    ])?;
    let primary = String::new();
    Some(Now { primary, ours })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn is_kde() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|d| d == "KDE"))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn set(port: u16, on: bool, bypass: &[String]) -> Result<(), String> {
    if is_kde() {
        return kde_set(&run, port, on, bypass);
    }
    gnome_set(&|args| run("gsettings", args), port, on, bypass)
}

/// 没开防篡改就不用看：系统代理不分网卡，换网络不会丢
#[cfg(all(unix, not(target_os = "macos")))]
pub fn now(port: u16, guard: bool) -> Option<Now> {
    if !guard {
        return None;
    }
    let ours = if is_kde() {
        kde_ours(&run, port)
    } else {
        gnome_ours(&|args| run("gsettings", args), port)
    }?;
    let primary = String::new();
    Some(Now { primary, ours })
}

/// Linux 的缺省绕过名单，两种桌面都认网段写法
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
const LINUX_BYPASS: [&str; 5] = [
    "localhost",
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
];

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
const GNOME_ROOT: &str = "org.gnome.system.proxy";

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn gnome_ours(gsettings: &dyn Fn(&[&str]) -> Result<String, String>, port: u16) -> Option<bool> {
    let is = |schema: &str, key: &str, ours: &str| {
        let now = gsettings(&["get", schema, key]).ok()?;
        Some(now.trim().trim_matches('\'') == ours)
    };
    let http = format!("{GNOME_ROOT}.http");
    all_ours([
        is(GNOME_ROOT, "mode", "manual"),
        is(&http, "host", HOST),
        is(&http, "port", &port.to_string()),
    ])
}

/// `gsettings` 是参数，理由同 `macos_set`
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn gnome_set(
    gsettings: &dyn Fn(&[&str]) -> Result<String, String>,
    port: u16,
    on: bool,
    bypass: &[String],
) -> Result<(), String> {
    let set = |schema: &str, key: &str, val: &str| gsettings(&["set", schema, key, val]).map(drop);
    if on {
        for s in ["http", "https", "socks"] {
            let schema = format!("{GNOME_ROOT}.{s}");
            set(&schema, "host", HOST)?;
            set(&schema, "port", &port.to_string())?;
        }
        let hosts: Vec<String> = LINUX_BYPASS
            .into_iter()
            .chain(bypass.iter().map(String::as_str))
            .map(|h| format!("'{h}'"))
            .collect();
        set(
            GNOME_ROOT,
            "ignore-hosts",
            &format!("[{}]", hosts.join(", ")),
        )?;
    } else if gnome_ours(gsettings, port) == Some(false) {
        return Ok(()); // 别的代理软件后来改过，不动（同 `macos_set`）
    }
    set(GNOME_ROOT, "mode", if on { "manual" } else { "none" })
}

/// 跑一条命令：名字、参数 → 标准输出
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
type KdeCmd<'a> = &'a dyn Fn(&str, &[&str]) -> Result<String, String>;

/// KDE 的代理存在 `kioslaverc` 里。`tool` 是 `kwriteconfig` 或 `kreadconfig`：先用 Plasma 6 的，没有再用 5 的
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn kde_config(cmd: KdeCmd, tool: &str, key_value: &[&str]) -> Result<String, String> {
    let file = ["--file", "kioslaverc", "--group", "Proxy Settings", "--key"];
    let args = [&file, key_value].concat();
    cmd(&format!("{tool}6"), &args).or_else(|e| cmd(&format!("{tool}5"), &args).map_err(|_| e))
}

/// 地址和端口之间是空格，KDE 自己就这么存
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn kde_address(scheme: &str, port: u16) -> String {
    format!("{scheme}://{HOST} {port}")
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn kde_ours(cmd: KdeCmd, port: u16) -> Option<bool> {
    let is = |key: &str, ours: &str| {
        let now = kde_config(cmd, "kreadconfig", &[key]).ok()?;
        Some(now.trim() == ours)
    };
    all_ours([
        is("ProxyType", "1"),
        is("httpProxy", &kde_address("http", port)),
    ])
}

/// `cmd` 是参数，理由同 `macos_set`。键名与格式对过 KDE 与 Chromium 的源码，没在真机上跑过
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn kde_set(cmd: KdeCmd, port: u16, on: bool, bypass: &[String]) -> Result<(), String> {
    let set = |key: &str, val: &str| kde_config(cmd, "kwriteconfig", &[key, val]).map(drop);
    if on {
        set("httpProxy", &kde_address("http", port))?;
        set("httpsProxy", &kde_address("http", port))?;
        set("socksProxy", &kde_address("socks", port))?;
        // KDE 按后缀比，不认开头的 `*`
        let hosts: Vec<&str> = LINUX_BYPASS
            .into_iter()
            .chain(bypass.iter().map(|h| h.trim_start_matches('*')))
            .collect();
        set("NoProxyFor", &hosts.join(","))?;
        // 为真时上面那项的意思反过来：只有名单里的才走代理
        set("ReversedException", "false")?;
    } else if kde_ours(cmd, port) == Some(false) {
        return Ok(()); // 别的代理软件后来改过，不动（同 `macos_set`）
    }
    set("ProxyType", if on { "1" } else { "0" })?;
    // 让在跑的 KDE 程序重读；通知不到的要重开才生效，不算失败
    let _ = cmd(
        "dbus-send",
        &[
            "--type=signal",
            "/KIO/Scheduler",
            "org.kde.KIO.Scheduler.reparseSlaveConfiguration",
            "string:",
        ],
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_env_cases() {
        for (syntax, port, want) in [
            (
                Syntax::Unix,
                7890,
                "export http_proxy=http://127.0.0.1:7890 https_proxy=http://127.0.0.1:7890 all_proxy=http://127.0.0.1:7890",
            ),
            (
                Syntax::PowerShell,
                17890,
                "$env:http_proxy=\"http://127.0.0.1:17890\"; $env:https_proxy=\"http://127.0.0.1:17890\"; $env:all_proxy=\"http://127.0.0.1:17890\"",
            ),
            // 不加引号的话，`&` 前面的空格会算进值里
            (
                Syntax::Cmd,
                1,
                "set \"http_proxy=http://127.0.0.1:1\" & set \"https_proxy=http://127.0.0.1:1\" & set \"all_proxy=http://127.0.0.1:1\"",
            ),
        ] {
            assert_eq!(proxy_env(syntax, port), want);
        }
    }

    #[test]
    fn macos_services_skips_header_and_disabled() {
        let out = "An asterisk (*) denotes that a network service is disabled.\nWi-Fi\n*Thunderbolt Bridge\nUSB 10/100 LAN\n\n";
        assert_eq!(macos_services(out), vec!["Wi-Fi", "USB 10/100 LAN"]);
    }

    #[test]
    fn bypass_covers_loopback_and_private_ranges() {
        let b = bypass_list();
        for want in [
            "localhost",
            "127.0.0.1",
            "10.*",
            "192.168.*",
            "172.16.*",
            "172.31.*",
            "*.local",
        ] {
            assert!(b.contains(&want.to_string()), "缺 {want}");
        }
        assert!(!b.contains(&"172.32.*".to_string()));
    }

    /// 一个服务出错不能连累别的：开的时候有一个设成就算开了，关的时候全都要试到
    #[test]
    fn every_macos_service_is_tried() {
        const ALL: [&str; 3] = ["Wi-Fi", "USB LAN", "Bridge"];
        // 会失败的服务、它们的代理现在开着吗；开的结果、关的结果（Err 里要有的字）
        for (bad, enabled, on_want, off_want) in [
            (&[][..], true, Ok(()), Ok(())),
            (&["USB LAN"], true, Ok(()), Err("USB LAN")),
            // 不支持代理的服务：关的命令报错，但本来就没开
            (&["USB LAN"], false, Ok(()), Ok(())),
            (&ALL, true, Err("Wi-Fi"), Err("Bridge")),
        ] {
            for (on, want) in [(true, on_want), (false, off_want)] {
                let calls = std::cell::RefCell::new(Vec::new());
                let fake = |args: &[&str]| {
                    if args == ["-listallnetworkservices"] {
                        return Ok(format!("说明\n{}\n*Off\n", ALL.join("\n")));
                    }
                    calls.borrow_mut().push(args[..2].join(" "));
                    match args[0].starts_with("-get") {
                        true => Ok(format!(
                            "Enabled: {}\nServer: 127.0.0.1\nPort: 7890\n",
                            if enabled { "Yes" } else { "No" }
                        )),
                        // http 那一样能设上，后面的才失败：正好停在一半
                        false if bad.contains(&args[1]) && !args[0].starts_with("-setwebproxy") => {
                            Err("模拟失败".into())
                        }
                        false => Ok(String::new()),
                    }
                };
                let r = macos_set(&fake, 7890, on, &[]);
                let what = format!("{bad:?} enabled={enabled} on={on}: {r:?}");
                match want {
                    Ok(()) => assert!(r.is_ok(), "{what}"),
                    Err(w) => assert!(r.unwrap_err().contains(w), "{what}"),
                }
                // 关，或者开失败了要收回：开着的每个服务三样都要关到
                if !enabled && !on {
                    assert!(
                        calls.borrow().iter().all(|c| !c.contains("state")),
                        "{what}"
                    );
                } else if !on || want.is_err() {
                    for svc in ALL {
                        for k in ["webproxy", "securewebproxy", "socksfirewallproxy"] {
                            let c = format!("-set{k}state {svc}");
                            assert!(calls.borrow().contains(&c), "{what}：没有 {c}");
                        }
                    }
                } else {
                    let c = "-setproxybypassdomains Bridge".to_string();
                    assert!(calls.borrow().contains(&c), "{what}：没有 {c}");
                }
            }
        }
        let broken = |_: &[&str]| Err("列不出服务".to_string());
        for on in [true, false] {
            assert!(
                macos_set(&broken, 7890, on, &[]).is_err(),
                "列不出服务 on={on}"
            );
        }
    }

    /// 别的代理软件后来改过的不动，不然退出时会把它的代理关掉、流量悄悄直连。读不出来的照样关：
    /// 留着一个指向空端口的代理，整台机器都上不了网
    #[test]
    fn turning_off_leaves_foreign_proxies_alone() {
        // （现在的地址, 端口, 开着吗）；None = 读不出来
        for (now, off) in [
            (Some(("127.0.0.1", "7890", true)), true),
            (Some(("127.0.0.1", "7897", true)), false),
            (Some(("127.0.0.1", "78901", true)), false),
            (Some(("10.0.0.1", "7890", true)), false),
            (Some(("127.0.0.1", "7890", false)), false),
            (None, true),
        ] {
            let calls = std::cell::RefCell::new(Vec::new());
            let macos = |args: &[&str]| {
                if args[0] == "-listallnetworkservices" {
                    return Ok("说明\nWi-Fi\n".to_string());
                }
                if !args[0].starts_with("-get") {
                    calls.borrow_mut().push(args[0].to_string());
                    return Ok(String::new());
                }
                let (host, port, on) = now.ok_or("模拟读不出来")?;
                let on = if on { "Yes" } else { "No" };
                Ok(format!(
                    "Enabled: {on}\nServer: {host}\nPort: {port}\nAuthenticated Proxy Enabled: 0\n"
                ))
            };
            macos_set(&macos, 7890, false, &[]).unwrap();
            let want = if off { 3 } else { 0 };
            assert_eq!(calls.borrow().len(), want, "macOS {now:?}: {calls:?}");

            calls.borrow_mut().clear();
            let gnome = |args: &[&str]| {
                if args[0] == "set" {
                    calls.borrow_mut().push(args[1..].join(" "));
                    return Ok(String::new());
                }
                let (host, port, on) = now.ok_or("模拟读不出来")?;
                Ok(match args[2] {
                    "mode" => format!("'{}'\n", if on { "manual" } else { "none" }),
                    "host" => format!("'{host}'\n"),
                    _ => format!("{port}\n"),
                })
            };
            gnome_set(&gnome, 7890, false, &[]).unwrap();
            let want: &[&str] = if off {
                &["org.gnome.system.proxy mode none"]
            } else {
                &[]
            };
            assert_eq!(*calls.borrow(), want, "GNOME {now:?}");
            // 看护用的是同一个判断：读不出来的不算被改掉
            let ours = now.map(|_| off);
            assert_eq!(gnome_ours(&gnome, 7890), ours, "GNOME {now:?}");

            calls.borrow_mut().clear();
            let kde = |cmd: &str, args: &[&str]| {
                if !cmd.starts_with("kreadconfig") {
                    calls.borrow_mut().push(cmd.to_string());
                    return Ok(String::new());
                }
                let (host, port, on) = now.ok_or("模拟读不出来")?;
                Ok(match args[5] {
                    "ProxyType" => format!("{}\n", i32::from(on)),
                    _ => format!("http://{host} {port}\n"),
                })
            };
            assert_eq!(kde_ours(&kde, 7890), ours, "KDE {now:?}");
            calls.borrow_mut().clear();
            kde_set(&kde, 7890, false, &[]).unwrap();
            assert_eq!(calls.borrow().is_empty(), !off, "KDE {now:?}: {calls:?}");
        }
    }

    /// 用户加的绕过名单接在缺省的后面，缺省的一直在：访问路由器、本机服务不能因此走代理
    #[test]
    fn extra_bypass_entries_follow_the_defaults() {
        let extra = ["*.corp.example".to_string(), "10.8.0.0/16".to_string()];
        let seen = std::cell::RefCell::new(String::new());
        let macos = |args: &[&str]| match args[0] {
            "-listallnetworkservices" => Ok("说明\nWi-Fi\n".to_string()),
            "-setproxybypassdomains" => {
                *seen.borrow_mut() = args[2..].join(",");
                Ok(String::new())
            }
            _ => Ok(String::new()),
        };
        macos_set(&macos, 7890, true, &extra).unwrap();
        let want = format!("{},*.corp.example,10.8.0.0/16", bypass_list().join(","));
        assert_eq!(*seen.borrow(), want);

        let gnome = |args: &[&str]| {
            if args[2] == "ignore-hosts" {
                *seen.borrow_mut() = args[3].to_string();
            }
            Ok(String::new())
        };
        gnome_set(&gnome, 7890, true, &extra).unwrap();
        assert_eq!(
            *seen.borrow(),
            "['localhost', '127.0.0.0/8', '10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16', '*.corp.example', '10.8.0.0/16']"
        );
    }

    #[test]
    fn kde_turns_on_with_the_tool_it_has() {
        let extra = ["*.corp.example".to_string()];
        for (missing, tool) in [("", "kwriteconfig6"), ("6", "kwriteconfig5")] {
            let calls = std::cell::RefCell::new(Vec::new());
            let kde = |cmd: &str, args: &[&str]| {
                if !missing.is_empty() && cmd.ends_with(missing) {
                    return Err(format!("没有 {cmd}"));
                }
                calls.borrow_mut().push(format!("{cmd} {}", args.join(" ")));
                // 通知不到也只是在跑的程序要重开，不算没设上
                (cmd != "dbus-send")
                    .then(String::new)
                    .ok_or("没有总线".into())
            };
            kde_set(&kde, 7890, true, &extra).unwrap();
            let write =
                |kv: &str| format!("{tool} --file kioslaverc --group Proxy Settings --key {kv}");
            assert_eq!(
                *calls.borrow(),
                [
                    write("httpProxy http://127.0.0.1 7890"),
                    write("httpsProxy http://127.0.0.1 7890"),
                    write("socksProxy socks://127.0.0.1 7890"),
                    // KDE 按后缀比，不认开头的星号
                    write("NoProxyFor localhost,127.0.0.0/8,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,.corp.example"),
                    write("ReversedException false"),
                    // 地址都写好了才打开
                    write("ProxyType 1"),
                    "dbus-send --type=signal /KIO/Scheduler org.kde.KIO.Scheduler.reparseSlaveConfiguration string:".into(),
                ]
            );
        }
        let none = |cmd: &str, _: &[&str]| Err(format!("没有 {cmd}"));
        let e = kde_set(&none, 7890, true, &[]).unwrap_err();
        assert!(e.contains("kwriteconfig6"), "{e}");
    }

    /// 样本来自真的 `scutil`（macOS 27）：`__SCOPED__` 里是各网卡自己的，不能当成生效的那份
    #[test]
    fn macos_state_cases() {
        let ip = "<dictionary> {\n  PrimaryInterface : en1\n  PrimaryService : AAAA-1\n  Router : 192.168.1.1\n}\n";
        let none = "  No such key\n";
        let kinds = |indent: &str, port: u16, on: bool| {
            let (on, host) = if on { (1, "127.0.0.1") } else { (0, "") };
            ["HTTP", "HTTPS", "SOCKS"]
                .map(|k| {
                    format!(
                        "{indent}{k}Enable : {on}\n{indent}{k}Port : {port}\n{indent}{k}Proxy : {host}\n"
                    )
                })
                .concat()
        };
        let proxies = |global: String, scoped: String| {
            format!(
                "<dictionary> {{\n  ExceptionsList : <array> {{\n    0 : HTTPEnable : 1\n  }}\n{global}  __SCOPED__ : <dictionary> {{\n    en1 : <dictionary> {{\n{scoped}    }}\n  }}\n}}\n"
            )
        };
        let (at2, at6) = ("  ", "      ");
        let on = proxies(kinds(at2, 7890, true), kinds(at6, 7890, true));
        let off = proxies(kinds(at2, 0, false), kinds(at6, 7890, true));
        let other = proxies(kinds(at2, 7897, true), kinds(at6, 7890, true));
        let half = on.replacen("SOCKSEnable : 1", "SOCKSEnable : 0", 1);
        let now = |primary: &str, ours| {
            let primary = primary.into();
            Some(Now { primary, ours })
        };
        for (out, want) in [
            (format!("{ip}{none}{on}"), now("AAAA-1", true)),
            (format!("{ip}{ip}{off}"), now("AAAA-1", false)),
            (format!("{ip}{none}{other}"), now("AAAA-1", false)),
            (format!("{ip}{none}{half}"), now("AAAA-1", false)),
            // 没设过代理时第一层可能根本没有这些字段
            (
                format!(
                    "{ip}{none}{}",
                    proxies(String::new(), kinds(at6, 7890, true))
                ),
                now("AAAA-1", false),
            ),
            // 只有 IPv6 的网络
            (format!("{none}{ip}{on}"), now("AAAA-1", true)),
            (format!("{ip}{none}{none}"), now("AAAA-1", false)),
            // 没网：谁都没生效，不能当成被改掉
            (format!("{none}{none}{off}"), None),
            (String::new(), None),
        ] {
            assert_eq!(macos_now(&out, 7890), want, "{out}");
        }
    }

    #[test]
    fn watch_cases() {
        let at = |p: &str, ours| Now {
            primary: p.into(),
            ours,
        };
        // （第几秒, 现状）一串，每步要不要重设
        for (what, guard, steps) in [
            (
                "没开防篡改：只有换了网络才重设",
                false,
                vec![
                    (0, at("a", false), false),
                    (10, at("a", false), false),
                    (20, at("b", false), true),
                    (30, at("b", false), false),
                    (40, at("a", true), false),
                    (50, at("b", false), true),
                ],
            ),
            (
                "防篡改：1 分钟内重设三次还被改掉就停手",
                true,
                vec![
                    (0, at("a", true), false),
                    (10, at("a", false), true),
                    (20, at("a", false), true),
                    (30, at("a", false), true),
                    (40, at("a", false), false),
                    (500, at("a", false), false),
                ],
            ),
            (
                "隔得久的不算",
                true,
                vec![
                    (0, at("a", false), true),
                    (10, at("a", false), true),
                    (20, at("a", true), false),
                    (61, at("a", false), true),
                    (71, at("a", false), true),
                    (81, at("a", false), true),
                    (91, at("a", false), false),
                ],
            ),
        ] {
            let (mut w, start) = (Watch::default(), Instant::now());
            for (sec, now, want) in steps {
                let got = w.check(&now, guard, start + Duration::from_secs(sec));
                assert_eq!(got, want, "{what}：第 {sec} 秒");
            }
            assert_eq!(w.gave_up, guard, "{what}");
        }
    }

    /// 实测 `networksetup` 把错误写在标准输出，标准错误是空的
    #[cfg(unix)]
    #[test]
    fn error_text_falls_back_to_stdout() {
        for script in ["echo why; exit 4", "echo no; echo why >&2; exit 4"] {
            let e = run("sh", &["-c", script]).unwrap_err();
            assert!(e.contains("why") && !e.contains("no"), "{script}: {e}");
        }
    }

    /// 会真的改系统设置，手动跑：cargo test sysproxy -- --ignored
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn macos_roundtrip() {
        let get = || {
            String::from_utf8(
                Command::new("networksetup")
                    .args(["-getwebproxy", "Wi-Fi"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
        };
        set(7890, true, &[]).unwrap();
        let on = get();
        set(7890, false, &[]).unwrap();
        let off = get();
        assert!(
            on.contains("Enabled: Yes") && on.contains("127.0.0.1") && on.contains("7890"),
            "{on}"
        );
        assert!(off.contains("Enabled: No"), "{off}");
    }
}
