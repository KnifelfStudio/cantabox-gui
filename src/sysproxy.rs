//! 三平台开关系统代理（设计 §9）。HTTP、HTTPS、SOCKS 都指向 mixed-port。
//! 只在 macOS 上验证过；Windows 与 Linux 分支未经测试。
#[cfg(unix)]
use std::process::Command;

const HOST: &str = "127.0.0.1";

// Linux 分支不设例外清单（用桌面环境自带的缺省值）
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
pub fn bypass_list() -> Vec<String> {
    let mut v: Vec<String> = ["localhost", "127.0.0.1", "10.*", "192.168.*", "*.local"]
        .map(String::from)
        .into();
    v.extend((16..=31).map(|n| format!("172.{n}.*")));
    v
}

#[cfg(unix)]
fn run(cmd: &str, args: &[&str]) -> Result<(), String> {
    let o = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| trf!("无法运行 {cmd}：{e}", "Cannot run {cmd}: {e}"))?;
    if o.status.success() {
        Ok(())
    } else {
        Err(trf!(
            "{cmd} 失败：{}",
            "{cmd} failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ))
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

#[cfg(target_os = "macos")]
pub fn set(port: u16, on: bool) -> Result<(), String> {
    let o = Command::new("networksetup")
        .arg("-listallnetworkservices")
        .output()
        .map_err(|e| trf!("无法运行 networksetup：{e}", "Cannot run networksetup: {e}"))?;
    let (p, bypass) = (port.to_string(), bypass_list());
    for svc in macos_services(&String::from_utf8_lossy(&o.stdout)) {
        if on {
            for cmd in [
                "-setwebproxy",
                "-setsecurewebproxy",
                "-setsocksfirewallproxy",
            ] {
                run("networksetup", &[cmd, &svc, HOST, &p])?;
            }
            let mut args = vec!["-setproxybypassdomains", svc.as_str()];
            args.extend(bypass.iter().map(String::as_str));
            run("networksetup", &args)?;
        } else {
            for cmd in [
                "-setwebproxystate",
                "-setsecurewebproxystate",
                "-setsocksfirewallproxystate",
            ] {
                run("networksetup", &[cmd, &svc, "off"])?;
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn set(port: u16, on: bool) -> Result<(), String> {
    // ponytail: 不调用 InternetSetOption 通知，部分程序要重开才生效；要立即生效时改用 windows-sys
    use crate::windows::{Reg, reg_set};
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let set = |name: &str, value: Reg| match reg_set(KEY, name, value) {
        0 => Ok(()),
        code => Err(trf!(
            "写系统代理设置失败：错误 {code}",
            "Cannot write the system proxy settings: error {code}"
        )),
    };
    if on {
        set("ProxyServer", Reg::Sz(&format!("{HOST}:{port}")))?;
        let bypass = format!("{};<local>", bypass_list().join(";"));
        set("ProxyOverride", Reg::Sz(&bypass))?;
    }
    set("ProxyEnable", Reg::Dword(on.into()))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn set(port: u16, on: bool) -> Result<(), String> {
    // ponytail: 只支持 GNOME 系（gsettings）；KDE 等以后按桌面环境分支
    let gs = |schema: &str, key: &str, val: &str| run("gsettings", &["set", schema, key, val]);
    if on {
        for s in ["http", "https", "socks"] {
            let schema = format!("org.gnome.system.proxy.{s}");
            gs(&schema, "host", HOST)?;
            gs(&schema, "port", &port.to_string())?;
        }
        let hosts: Vec<String> = [
            "localhost",
            "127.0.0.0/8",
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
        ]
        .iter()
        .map(|h| format!("'{h}'"))
        .collect();
        gs(
            "org.gnome.system.proxy",
            "ignore-hosts",
            &format!("[{}]", hosts.join(", ")),
        )?;
    }
    gs(
        "org.gnome.system.proxy",
        "mode",
        if on { "manual" } else { "none" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
        set(7890, true).unwrap();
        let on = get();
        set(7890, false).unwrap();
        let off = get();
        assert!(
            on.contains("Enabled: Yes") && on.contains("127.0.0.1") && on.contains("7890"),
            "{on}"
        );
        assert!(off.contains("Enabled: No"), "{off}");
    }
}
