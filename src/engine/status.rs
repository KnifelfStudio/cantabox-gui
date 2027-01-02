//! 给窗口和托盘看的：现在的状态、在用的配置、内核版本。
use super::backups::DavInfo;
use super::{Download, Engine, PendingImport, SB_GOOD, ScriptInfo, said};
use crate::backup::webdav;
use crate::config::mask;
use crate::i18n::localize;
use crate::kernel::Flavor;
use crate::service::{self, ServiceState};
use crate::store::{Site, Tunnel};
use crate::update::geo;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// 流量隧道页要的东西。单独问：名单要解析整份配置，不该每次查状态都做
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct TunnelsView {
    pub list: Vec<Tunnel>,
    /// 出口不在当前订阅里、因而没写进配置的那几条的端口
    pub off: Vec<u16>,
    /// 当前配置里的策略组和节点
    pub outbounds: Vec<String>,
    /// 当前订阅是 sing-box 的：隧道不起作用
    pub singbox: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Status {
    pub running: bool,
    pub error: Option<String>,
    /// `error` 是内核自检没过：配置写错了，不是端口、中转这些
    #[serde(default)]
    pub bad_config: bool,
    pub controller: String,
    pub secret: String,
    pub mode: String,
    pub system_proxy: bool,
    pub active: Option<String>,
    pub mixed_port: u16,
    /// 单独的 HTTP、SOCKS 端口，0 = 关
    pub http_port: u16,
    pub socks_port: u16,
    pub allow_lan: bool,
    pub proxy_guard: bool,
    pub proxy_bypass: Vec<String>,
    /// 系统代理被改掉又设不回去的原因（7b 设计 §2.1）
    pub proxy_error: Option<String>,
    /// 兼容模式的原因（如 `naive ×1`）；没有中转节点时为 None（设计 §6）
    pub compat: Option<String>,
    /// 兼容模式下 sing-box 中转的控制接口（端口, 密钥），窗口读它的日志流（4b 设计 §3）
    pub relay: Option<(u16, String)>,
    /// 规则/全局/直连切换是否有效：sing-box 订阅没写 `clash_mode` 规则时切了没效果（设计 §9）
    pub mode_switch: bool,
    /// TUN 设置值（不是内核此刻的位置；开关失败时已改回）
    pub tun: bool,
    /// 旁路由开关和局域网网卡的设置值（没打开过是空的）
    #[serde(default)]
    pub gateway: bool,
    #[serde(default)]
    pub gateway_dev: String,
    /// 旁路由时要告诉用户的话：防火墙挡着转发、主路由在分发 IPv6、系统开关没还原成
    #[serde(default)]
    pub gateway_note: Option<String>,
    /// 在用的旁路由网卡的地址：别的设备网关和 DNS 填它。没在用是空的
    #[serde(default)]
    pub gateway_addrs: Vec<std::net::Ipv4Addr>,
    pub service: ServiceState,
    /// 全局脚本，按运行顺序
    #[serde(default)]
    pub scripts: Vec<ScriptInfo>,
    /// 配置换过几次。脚本、覆写存了盘会自动应用，窗口靠它知道规则要重读
    #[serde(default)]
    pub applied: u64,
    /// 全局覆写、当前订阅自己的覆写或脚本上次出错原因（第七阶段设计 §3.1）
    pub override_error: Option<String>,
    pub sub_override_error: Option<String>,
    pub import: Option<PendingImport>,
    /// 界面偏好（见 `Settings`），窗口据此显示
    pub theme: String,
    pub lang: String,
    pub test_url: String,
    /// 测试页的网站（5d 设计 §3）
    pub test_sites: Vec<Site>,
    pub silent_start: bool,
    pub close_on_switch: bool,
    pub tray_speed: bool,
    pub tray_inline_modes: bool,
    pub tray_inline_groups: bool,
    pub backup_every_h: u32,
    /// 定时备份没存成的原因，存成了才清掉
    pub backup_error: Option<String>,
    pub webdav: Option<DavInfo>,
    /// 定时备份没传成的原因，传成了才清掉
    pub webdav_error: Option<String>,
    pub auto_check: bool,
    /// 应用能不能自己升级；不能就只给下载页
    pub can_upgrade: bool,
    pub upgrading: bool,
    /// 上次升级没成的原因
    pub upgrade_error: Option<String>,
    /// 自动检查查到的、比现在用的新的版本（名字, 版本）
    pub updates: Vec<(String, String)>,
    #[serde(default)]
    pub download: Option<Download>,
    /// 地理数据是什么时候的，Unix 秒
    pub geo_at: Option<u64>,
    pub node_sort: String,
    /// 节点不收的 UDP 怎么办，见 `store::LEFTOVER_UDP`
    #[serde(default)]
    pub leftover_udp: String,
    pub auto_test_min: u32,
    pub hotkeys: BTreeMap<String, String>,
    /// 动作 → 注册不上的原因
    pub hotkey_errors: BTreeMap<String, String>,
}

/// 给窗口看的当前配置，口令已遮盖
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConfigView {
    /// 主内核："mihomo" | "sing-box"
    pub kernel: String,
    pub main: String,
    /// 兼容模式下的 sing-box 中转配置
    pub relay: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KernelInfo {
    pub name: String,
    /// 空 = 找不到或问不出版本
    pub version: String,
    /// 找不到内核时是原因
    pub path: String,
}

impl Engine {
    pub fn about(&self) -> Vec<KernelInfo> {
        [("mihomo", Flavor::Mihomo), ("sing-box", Flavor::SingBox)]
            .into_iter()
            .map(|(name, f)| KernelInfo {
                name: name.into(),
                version: self.kernel_version(f),
                path: match self.path(f) {
                    Ok(p) => p.display().to_string(),
                    Err(e) => e,
                },
            })
            .collect()
    }

    /// 当前在用的配置（可用配置文件），口令遮盖后给窗口
    pub fn config(&self) -> Result<ConfigView, String> {
        self.config_text(true)
    }

    /// `redact` 关着（MCP 的配置脱敏开关）时口令照给，控制接口和它的密钥还是不给
    pub fn config_text(&self, redact: bool) -> Result<ConfigView, String> {
        // 持锁读：读的过程中不能换配置
        let mut g = self.g();
        Self::running(&mut g);
        let flavor = g
            .kernel
            .as_ref()
            .ok_or(tr!("内核未运行", "The core is not running"))?
            .flavor;
        let read = |p: PathBuf| {
            std::fs::read_to_string(p)
                .map_err(|e| trf!("读取配置失败：{e}", "Cannot read the config: {e}"))
        };
        let sdir = self.store.singbox_dir();
        let shown = |flavor, text: String| match redact {
            true if flavor == Flavor::Mihomo => mask::mihomo(&text),
            true => mask::singbox(&text),
            false => mask::control(flavor, &text),
        };
        Ok(match flavor {
            Flavor::Mihomo => ConfigView {
                kernel: "mihomo".into(),
                main: shown(
                    Flavor::Mihomo,
                    read(self.store.mihomo_dir().join("good.yaml"))?,
                )?,
                relay: match g.relay {
                    Some(_) => Some(shown(Flavor::SingBox, read(sdir.join("good.json"))?)?),
                    None => None,
                },
            },
            Flavor::SingBox => ConfigView {
                kernel: "sing-box".into(),
                main: shown(Flavor::SingBox, read(sdir.join(SB_GOOD))?)?,
                relay: None,
            },
        })
    }

    pub fn status(&self) -> Status {
        // 要连服务（最长 5 秒），在锁外问
        let updates = self.updates(&self.store.load_settings());
        let service = service::state(&self.svc.socket);
        let mut g = self.g();
        let running = Self::running(&mut g);
        // 只取一次：写在下面的结构体里，两把同样的锁会自己等自己
        let (backup_error, webdav_error, upgrading, upgrade_error) = {
            let c = self.chores();
            (
                said(&c.backup_error),
                said(&c.webdav_error),
                c.upgrading,
                said(&c.upgrade_error),
            )
        };
        let s = self.store.load_settings();
        let scripts = self.store.scripts(&s).into_iter().map(|m| {
            let error = g.script_error.as_ref().filter(|(id, _)| *id == m.id);
            ScriptInfo {
                error: said(&error.map(|(_, e)| e.clone())),
                id: m.id,
                name: m.name,
                on: m.on,
            }
        });
        let scripts = scripts.collect();
        let gateway_note = self.side_note(&g);
        let gateway_addrs = self.side_addrs(&g);
        Status {
            running,
            error: g.error.as_ref().map(|e| localize(&e.why)),
            bad_config: g.error.as_ref().is_some_and(|e| e.bad_config),
            controller: g
                .params
                .as_ref()
                .filter(|_| running)
                .map(|p| format!("127.0.0.1:{}", p.controller_port))
                .unwrap_or_default(),
            secret: g
                .params
                .as_ref()
                .filter(|_| running)
                .map(|p| p.secret.clone())
                .unwrap_or_default(),
            mode: s.mode,
            system_proxy: s.system_proxy,
            active: s.active,
            mixed_port: s.mixed_port,
            http_port: s.http_port,
            socks_port: s.socks_port,
            allow_lan: s.allow_lan,
            proxy_guard: s.proxy_guard,
            proxy_bypass: s.proxy_bypass,
            proxy_error: said(&g.proxy_error),
            compat: g.compat.clone().filter(|_| running),
            relay: g
                .relay
                .as_ref()
                .filter(|_| running)
                .map(|r| (r.api.port, r.api.secret.clone())),
            mode_switch: !running || g.mode_switch,
            tun: s.tun,
            gateway: s.gateway,
            gateway_dev: s.gateway_dev,
            gateway_note,
            gateway_addrs,
            service,
            scripts,
            applied: g.applied,
            override_error: said(&g.override_error),
            sub_override_error: said(&g.sub_override_error),
            import: self.pending_import(),
            theme: s.theme,
            lang: s.lang,
            test_url: s.test_url,
            test_sites: s.test_sites,
            silent_start: s.silent_start,
            close_on_switch: s.close_on_switch,
            tray_speed: s.tray_speed,
            tray_inline_modes: s.tray_inline_modes,
            tray_inline_groups: s.tray_inline_groups,
            backup_every_h: s.backup_every_h,
            backup_error,
            webdav: webdav::Config::load(self.store.dir()).map(|c| DavInfo {
                url: c.url,
                user: c.user,
                auto: c.auto,
            }),
            webdav_error,
            auto_check: s.auto_check,
            can_upgrade: self.kind.get().is_some_and(Option::is_some),
            upgrading,
            upgrade_error,
            updates,
            download: self.progress(),
            geo_at: geo::updated_at(&self.store.mihomo_dir()),
            node_sort: s.node_sort,
            leftover_udp: s.leftover_udp,
            auto_test_min: s.auto_test_min,
            hotkeys: s.hotkeys,
            hotkey_errors: self
                .hotkey_errors()
                .iter()
                .map(|(action, e)| (action.clone(), localize(e)))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::engine::ServiceCfg;
    #[cfg(unix)]
    use crate::engine::testing::bare;
    use crate::engine::testing::{SUPERSET, engine_with_sb, idle, relay_creds, serve, t2};
    use crate::store::Store;
    use std::path::Path;

    #[test]
    fn status_has_no_secrets() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (_, pw) = relay_creds(&t);
        let status = t.eng.status();
        let text = serde_json::to_string(&status).unwrap();
        assert!(!text.contains(&pw), "{text}");
        // 日志页要读中转的日志流：控制接口给窗口，节点口令不给
        let (port, secret) = status.relay.expect("兼容模式应带中转控制接口");
        assert!(crate::kernel::Api { port, secret }.alive());
    }

    /// 给窗口看的配置里不能有任何口令：节点的、中转的、控制接口的
    #[test]
    fn config_view_hides_secrets() {
        let Some(t) = t2() else { return };
        assert!(t.eng.config().unwrap_err().contains("未运行"));
        let (url, _) = serve(&SUPERSET.replace("password: p", "password: NODEPASS"));
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (_, pw) = relay_creds(&t);
        let st = t.eng.status();
        let relay_secret = st.relay.clone().unwrap().1;
        let v = t.eng.config().unwrap();
        assert_eq!(v.kernel, "mihomo");
        let relay = v.relay.expect("兼容模式应带中转配置");
        for text in [&v.main, &relay] {
            for secret in ["NODEPASS", &pw, &st.secret, &relay_secret] {
                assert!(!text.contains(secret), "{text}");
            }
        }
        assert!(v.main.contains("PROXY") && relay.contains("naive"));

        let about = t.eng.about();
        assert_eq!(
            about.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(),
            ["mihomo", "sing-box"]
        );
        assert!(
            about
                .iter()
                .all(|k| !k.version.is_empty() && Path::new(&k.path).is_file())
        );
    }

    #[test]
    fn about_reports_a_missing_kernel() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_with_sb(
            &store,
            Path::new("/nonexistent/mihomo"),
            Err("找不到 sing-box".into()),
            &Default::default(),
        );
        let about = eng.about();
        assert_eq!(
            (about[0].version.as_str(), about[1].version.as_str()),
            ("", "")
        );
        assert_eq!(about[1].path, "找不到 sing-box");
    }

    /// 每一处记下来的错误都按现在的语言说（测试里一直是中文）；存在订阅文件里的不改
    #[test]
    fn recorded_errors_follow_the_language() {
        let (_d, store, eng) = idle();
        let zh = tr!("记下来的错误", "a recorded error");
        let old = || Some("a recorded error".to_string());
        {
            let mut g = eng.g();
            g.error = old().map(Into::into);
            g.proxy_error = old();
            g.script_error = Some(("script".into(), old().unwrap()));
            g.override_error = old();
            g.sub_override_error = old();
            let mut c = eng.chores();
            c.backup_error = old();
            c.webdav_error = old();
            c.upgrade_error = old();
        }
        eng.set_hotkey_errors([("tun".into(), old().unwrap())].into());
        eng.import_slot().link = Some(Err(old().unwrap()));
        eng.set_path(Flavor::Mihomo, Err(old().unwrap()));
        store.ensure_script("script").unwrap();
        let meta = serde_json::json!({"id": "a", "name": "x", "url": "x", "error": old()});
        let meta = serde_json::from_value(meta).unwrap();
        store.save_sub(&meta, None).unwrap();

        let st = eng.status();
        for (what, said) in [
            ("内核", st.error),
            ("系统代理", st.proxy_error),
            ("脚本", st.scripts[0].error.clone()),
            ("全局覆写", st.override_error),
            ("订阅覆写", st.sub_override_error),
            ("备份", st.backup_error),
            ("WebDAV", st.webdav_error),
            ("升级", st.upgrade_error),
            ("热键", st.hotkey_errors.get("tun").cloned()),
            ("链接", st.import.unwrap().error),
            ("找不到内核", Some(eng.about().remove(0).path)),
            ("订阅", eng.subs().remove(0).error),
        ] {
            assert_eq!(said.as_deref(), Some(zh), "{what}");
        }
        assert_eq!(store.list_subs()[0].error, old());
    }

    #[cfg(unix)]
    #[test]
    fn status_reports_tun_and_service_state() {
        // 不起内核，用不着真实 mihomo
        let (svc, o) = service::testing::serve_in("/nonexistent".into());
        let (_d, eng) = bare(ServiceCfg::noop(o.socket.clone()));
        let st = eng.status();
        assert_eq!((st.tun, st.service), (false, ServiceState::Ready));
        eng.set_tun(true).unwrap(); // 没有激活的订阅：只存设置
        assert!(eng.status().tun);
        drop(svc); // 删掉服务目录（连同套接字）
        assert_eq!(eng.status().service, ServiceState::NotInstalled);
    }
}
