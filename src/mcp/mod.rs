//! MCP 服务（issue 7）：让 AI 工具经本机端口看和操作 CantaBox。
//! 开关防的是误操作和无意泄漏，不是隔离：同一个系统账号下的程序本来就能读数据目录。

pub mod log;
pub mod rpc;
pub mod tools;

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

pub const DEFAULT_PORT: u16 = 9528;

const FILE: &str = "mcp.json";

/// 一个权限开关。序列化出来的名字存在 `mcp.json` 里
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Perm {
    Read,
    Diagnose,
    Node,
    Manage,
    Logs,
    Script,
    Override,
    Mode,
    Tun,
    Network,
    Backup,
    Update,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Group {
    /// 功能
    Basic,
    Sensitive,
    Risky,
}

impl Perm {
    pub const ALL: [Perm; 12] = [
        Perm::Read,
        Perm::Diagnose,
        Perm::Node,
        Perm::Manage,
        Perm::Logs,
        Perm::Script,
        Perm::Override,
        Perm::Mode,
        Perm::Tun,
        Perm::Network,
        Perm::Backup,
        Perm::Update,
    ];

    pub fn group(self) -> Group {
        match self {
            Perm::Read | Perm::Diagnose | Perm::Node | Perm::Manage => Group::Basic,
            Perm::Logs | Perm::Script | Perm::Override => Group::Sensitive,
            Perm::Mode | Perm::Tun | Perm::Network | Perm::Backup | Perm::Update => Group::Risky,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Perm::Read => tr!("读取配置", "Read configuration"),
            Perm::Diagnose => tr!("网络诊断", "Network diagnostics"),
            Perm::Node => tr!("切换节点", "Switch nodes"),
            Perm::Manage => tr!("配置管理", "Manage subscriptions"),
            Perm::Logs => tr!("日志分析", "Read logs"),
            Perm::Script => tr!("脚本管理", "Manage scripts"),
            Perm::Override => tr!("覆写管理", "Manage overrides"),
            Perm::Mode => tr!("代理模式", "Proxy mode"),
            Perm::Tun => tr!("TUN 服务", "TUN service"),
            Perm::Network => tr!("网络设置", "Network settings"),
            Perm::Backup => tr!("备份", "Backups"),
            Perm::Update => tr!("更新", "Updates"),
        }
    }

    /// 设置页每行的说明
    pub fn note(self) -> &'static str {
        match self {
            Perm::Read => tr!(
                "状态、订阅列表、节点、规则、最终配置",
                "Status, subscriptions, nodes, rules and the final configuration"
            ),
            Perm::Diagnose => tr!(
                "节点延迟、网站延迟、出口 IP",
                "Node latency, website latency and exit IP"
            ),
            Perm::Node => tr!("选节点", "Choose nodes"),
            Perm::Manage => tr!(
                "订阅的更新、切换、添加、编辑、删除",
                "Update, switch, add, edit and remove subscriptions"
            ),
            Perm::Logs => tr!("内核日志、当前连接", "Core logs and current connections"),
            Perm::Script => tr!(
                "读写、启停、增删",
                "Read, write, turn on or off, add and remove"
            ),
            Perm::Override => tr!(
                "读写覆写；加、删、停用规则",
                "Read and write overrides; add, remove and disable rules"
            ),
            Perm::Mode => tr!(
                "规则/全局/直连、系统代理",
                "Rule, global or direct mode, and the system proxy"
            ),
            Perm::Tun => tr!(
                "开关、旁路由、重装、卸载",
                "On or off, gateway mode, reinstall, uninstall"
            ),
            Perm::Network => tr!(
                "端口、局域网、绕过名单、流量隧道",
                "Ports, LAN access, bypass list and tunnels"
            ),
            Perm::Backup => tr!(
                "新建、恢复、删除、上传",
                "Create, restore, delete and upload"
            ),
            Perm::Update => tr!(
                "内核、地理数据、应用升级",
                "Cores, geo data and app upgrades"
            ),
        }
    }
}

/// 存在数据目录的 `mcp.json`。不放进 `settings.json`：那份会进备份，令牌和权限不该跟着走。
/// 里面有令牌，所以不派生 `Debug`
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Config {
    pub on: bool,
    pub port: u16,
    /// 第一次打开服务时生成
    pub token: String,
    /// 配置脱敏
    pub redact: bool,
    pub perms: BTreeSet<Perm>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            on: false,
            port: DEFAULT_PORT,
            token: String::new(),
            redact: true,
            perms: BTreeSet::from([Perm::Read]),
        }
    }
}

impl Config {
    /// 没有文件、读不了、解析不了（含不认识的权限）都当作缺省：关着
    pub fn load(dir: &Path) -> Config {
        std::fs::read(dir.join(FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::store::write_private(&dir.join(FILE), &text).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults() {
        let d = tempfile::tempdir().unwrap();
        let c = Config::load(d.path());
        assert!(!c.on && c.redact && c.token.is_empty());
        assert_eq!(c.port, 9528);
        assert_eq!(c.perms, BTreeSet::from([Perm::Read]));
        // 读一下不写盘
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn broken_config_is_off() {
        let d = tempfile::tempdir().unwrap();
        for bad in [
            "{",
            r#"{"on":true,"perms":["read","root"]}"#,
            r#"{"on":"yes"}"#,
        ] {
            std::fs::write(d.path().join("mcp.json"), bad).unwrap();
            assert!(Config::load(d.path()) == Config::default(), "{bad}");
        }
    }

    #[test]
    fn config_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let c = Config {
            on: true,
            port: 19528,
            token: "t".into(),
            redact: false,
            perms: BTreeSet::from(Perm::ALL),
        };
        c.save(d.path()).unwrap();
        assert!(Config::load(d.path()) == c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(d.path().join("mcp.json")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn perms_are_grouped_and_named() {
        let of = |g| Perm::ALL.iter().filter(|p| p.group() == g).count();
        assert_eq!(
            (of(Group::Basic), of(Group::Sensitive), of(Group::Risky)),
            (4, 3, 5)
        );
        // 文件里存的编号，改名会让用户已经开的权限失效
        let ids = serde_json::to_string(&Perm::ALL).unwrap();
        assert_eq!(
            ids,
            r#"["read","diagnose","node","manage","logs","script","override","mode","tun","network","backup","update"]"#
        );
        for p in Perm::ALL {
            assert!(!p.title().is_empty() && !p.note().is_empty(), "{p:?}");
        }
    }
}
