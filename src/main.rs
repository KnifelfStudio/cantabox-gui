slint::include_modules!();

mod config;
mod engine;
mod harden;
mod ipc;
mod kernel;
mod macos;
mod relay;
mod service;
mod store;
mod subscription;
mod sysproxy;
mod tray;
mod ui;

#[derive(Debug)]
enum Mode {
    Tray,
    Ui,
    /// root 常驻的 TUN 服务，只由 launchd 按安装时写的 plist 拉起
    Service {
        owner_uid: u32,
    },
}

fn parse_mode(args: &[String]) -> Result<Mode, String> {
    match args {
        [] => Ok(Mode::Tray),
        [a] if a == "ui" => Ok(Mode::Ui),
        [a, flag, uid] if a == "service" && flag == "--owner-uid" => uid
            .parse()
            .map(|owner_uid| Mode::Service { owner_uid })
            .map_err(|_| format!("--owner-uid 需要用户 ID（数字）: {uid}")),
        [a, ..] if a == "service" => {
            Err("用法: service --owner-uid <uid>（由 launchd 调用）".into())
        }
        _ => Err(format!("未知参数: {}", args.join(" "))),
    }
}

/// 以 root 起 TUN 服务并永久阻塞。
/// 没有 libc 依赖，借 `id -u` 取有效用户；只是防手滑的栏杆，真正的信任边界是套接字权限与 euid 核对
fn run_service(owner_uid: u32) -> Result<(), String> {
    let out = std::process::Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .map_err(|e| format!("无法确认当前用户是否为 root: {e}"))?;
    if String::from_utf8_lossy(&out.stdout).trim() != "0" {
        return Err("service 必须以 root 运行（由安装的 launchd 服务启动，不要手动运行）".into());
    }
    let dir = std::path::PathBuf::from(macos::SERVICE_DIR);
    service::run(service::Opts {
        socket: macos::SERVICE_SOCKET.into(),
        bin_dir: dir.join("bin"),
        dir,
        owner_uid,
        no_tun: false,
    })
    .map_err(|e| e.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match parse_mode(&args) {
        Ok(Mode::Tray) => tray::run().map_err(|e| e.to_string()),
        Ok(Mode::Ui) => ui::run().map_err(|e| e.to_string()),
        Ok(Mode::Service { owner_uid }) => run_service(owner_uid),
        Err(e) => Err(e),
    };
    if let Err(e) = r {
        eprintln!("cantabox-gui: {e}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_mode_cases() {
        assert!(matches!(super::parse_mode(&[]), Ok(super::Mode::Tray)));
        assert!(matches!(
            super::parse_mode(&["ui".into()]),
            Ok(super::Mode::Ui)
        ));
        assert!(
            super::parse_mode(&["service".into()])
                .unwrap_err()
                .contains("service")
        );
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(matches!(
            super::parse_mode(&s(&["service", "--owner-uid", "501"])),
            Ok(super::Mode::Service { owner_uid: 501 })
        ));
        for bad in [
            &["service", "--owner-uid"][..],
            &["service", "--owner-uid", "abc"],
            &["service", "--owner-uid", "-1"],
            &["service", "--owner-uid", "501", "x"],
            &["service", "--uid", "501"],
            &["ui", "x"],
            &["bogus"],
        ] {
            assert!(super::parse_mode(&s(bad)).is_err(), "{bad:?}");
        }
    }
}
