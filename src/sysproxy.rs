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
        Err(trf!("{cmd} 失败：{err}", "{cmd} failed: {err}"))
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
    macos_set(&|args| run("networksetup", args), port, on)
}

/// 每个网络服务都试一遍。开：有一个设成就算开了，不然一个设不了代理的服务（如某些 VPN）会让功能整个不能用；
/// 一个都没成就把设到一半的收回来再报错。关：还开着代理却关不掉的才算失败，引擎会记着下次再关。
/// `networksetup` 是参数，测试里换成假的
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_set(
    networksetup: &dyn Fn(&[&str]) -> Result<String, String>,
    port: u16,
    on: bool,
) -> Result<(), String> {
    const KINDS: [&str; 3] = ["webproxy", "securewebproxy", "socksfirewallproxy"];
    let services = macos_services(&networksetup(&["-listallnetworkservices"])?);
    let (p, bypass) = (port.to_string(), bypass_list());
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
            if let Err(e) = networksetup(&[&format!("-set{k}state"), svc, "off"])
                // 不支持代理的服务关的命令也报错，但它本来就没开
                && networksetup(&[&format!("-get{k}"), svc])
                    .is_ok_and(|o| o.contains("Enabled: Yes"))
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
            r.err().map(|e| format!("{svc}: {e}"))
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
    let gs =
        |schema: &str, key: &str, val: &str| run("gsettings", &["set", schema, key, val]).map(drop);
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
                        true => Ok(format!("Enabled: {}\n", if enabled { "Yes" } else { "No" })),
                        // http 那一样能设上，后面的才失败：正好停在一半
                        false if bad.contains(&args[1]) && !args[0].starts_with("-setwebproxy") => {
                            Err("模拟失败".into())
                        }
                        false => Ok(String::new()),
                    }
                };
                let r = macos_set(&fake, 7890, on);
                let what = format!("{bad:?} enabled={enabled} on={on}: {r:?}");
                match want {
                    Ok(()) => assert!(r.is_ok(), "{what}"),
                    Err(w) => assert!(r.unwrap_err().contains(w), "{what}"),
                }
                // 关，或者开失败了要收回：每个服务的三样都要关到
                if !on || want.is_err() {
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
            assert!(macos_set(&broken, 7890, on).is_err(), "列不出服务 on={on}");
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
