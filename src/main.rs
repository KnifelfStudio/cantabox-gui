// 打包出来的程序不带控制台窗口（否则开应用会多一个黑框，关掉它托盘跟着退出）。调试构建保留，好看输出
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

// 要排在前面：`tr!`、`trf!` 靠声明顺序对后面的模块可见
#[macro_use]
mod i18n;
mod backup;
mod chores;
mod config;
mod deeplink;
mod engine;
mod follow;
mod geo;
mod guard;
mod harden;
mod hotkey;
mod ipc;
mod kernel;
mod mask;
mod meter;
mod overlay;
mod platform;
mod probe;
mod relay;
mod script;
mod service;
mod store;
mod subscription;
mod sysdns;
mod sysproxy;
mod tray;
mod ui;
mod update;
mod upgrade;
mod webdav;

// 三个平台的服务安装模块在所有平台都编译（纯函数带单测，在一台机器上就能测三个平台的脚本），
// 当前平台以外的那两个在正式构建里用不到，不为它们报 dead_code
#[allow(dead_code)]
mod linux;
#[allow(dead_code)]
mod macos;
#[allow(dead_code)]
mod windows;

#[derive(Debug)]
enum Mode {
    /// 可以带一个 `clash://` 之类的链接（`deeplink::SCHEMES`）：浏览器就是这样起它的（Windows、Linux）
    Tray(Option<String>),
    Ui,
    /// 应用内升级的收尾进程，由托盘起，任务从标准输入来（7e 设计 §5.5）
    FinishUpgrade,
    /// root/SYSTEM 常驻的 TUN 服务，只由系统的服务管理器（launchd、systemd、SCM）按安装时写的配置拉起。
    /// `owner`：Unix 上是 uid（`--owner-uid`），Windows 上是 SID（`--owner-sid`）
    Service {
        owner: String,
    },
}

fn parse_mode(args: &[String]) -> Result<Mode, String> {
    match args {
        [] => Ok(Mode::Tray(None)),
        [a] if a == "ui" => Ok(Mode::Ui),
        [a] if a == "finish-upgrade" => Ok(Mode::FinishUpgrade),
        [a] if deeplink::is_link(a) => Ok(Mode::Tray(Some(a.clone()))),
        [a, flag, uid] if a == "service" && flag == "--owner-uid" => {
            if platform::is_uid(uid) {
                Ok(Mode::Service { owner: uid.clone() })
            } else {
                Err(format!("--owner-uid 需要用户 ID（数字）: {uid}"))
            }
        }
        [a, flag, sid] if a == "service" && flag == "--owner-sid" => {
            if platform::is_sid(sid) {
                Ok(Mode::Service { owner: sid.clone() })
            } else {
                Err(format!("--owner-sid 需要形如 S-1-5-… 的用户标识: {sid}"))
            }
        }
        [a, ..] if a == "service" => Err(
            "用法: service --owner-uid <uid>（macOS、Linux）或 --owner-sid <sid>（Windows），由系统服务管理器调用"
                .into(),
        ),
        _ => {
            // 链接里的订阅地址等同密码，不能进报错
            let shown = args.iter().map(|a| match deeplink::is_link(a) {
                true => "<链接>",
                false => a,
            });
            Err(format!(
                "未知参数: {}",
                shown.collect::<Vec<_>>().join(" ")
            ))
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match parse_mode(&args) {
        Ok(Mode::Tray(link)) => tray::run(link).map_err(|e| e.to_string()),
        Ok(Mode::Ui) => ui::run().map_err(|e| e.to_string()),
        Ok(Mode::FinishUpgrade) => upgrade::run_helper(),
        Ok(Mode::Service { owner }) => platform::run_service(owner),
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
        assert!(matches!(
            super::parse_mode(&[]),
            Ok(super::Mode::Tray(None))
        ));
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
            Ok(super::Mode::Service { owner }) if owner == "501"
        ));
        assert!(matches!(
            super::parse_mode(&s(&["service", "--owner-sid", "S-1-5-21-1-2-3-1000"])),
            Ok(super::Mode::Service { owner }) if owner == "S-1-5-21-1-2-3-1000"
        ));
        assert!(matches!(
            super::parse_mode(&s(&["finish-upgrade"])),
            Ok(super::Mode::FinishUpgrade)
        ));
        for bad in [
            &["finish-upgrade", "x"][..],
            &["service", "--owner-uid"],
            &["service", "--owner-uid", "abc"],
            &["service", "--owner-uid", "-1"],
            &["service", "--owner-uid", "S-1-5-18"],
            &["service", "--owner-sid", "501"],
            &["service", "--owner-sid", "S-1-5-18; calc"],
            &["service", "--owner-sid"],
            &["service", "--owner-uid", "501", "x"],
            &["service", "--uid", "501"],
            &["ui", "x"],
            &["bogus"],
            &["clash:x"],
            &["http://a.example"],
            &["clash://secret", "x"],
            &["x", "CLASH://secret"],
            &["ui", "clash://secret"],
            &["cantabox://secret", "x"],
            &["sing-box://secret", "x"],
        ] {
            let e = super::parse_mode(&s(bad)).unwrap_err();
            // 订阅地址等同密码，不能进报错
            assert!(!e.contains("secret"), "{e}");
        }
        assert!(matches!(
            super::parse_mode(&s(&["clash://install-config?url=x"])),
            Ok(super::Mode::Tray(Some(link))) if link == "clash://install-config?url=x"
        ));
        assert!(matches!(
            super::parse_mode(&s(&["cantabox://install-config?url=x"])),
            Ok(super::Mode::Tray(Some(_)))
        ));
    }
}
