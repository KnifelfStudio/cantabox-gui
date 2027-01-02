//! Linux 旁路由的引擎一头：开关、现在该是什么样、换内核时怎么交接。系统开关和阻断规则由 TUN 服务管
//! （`service::gateway`），引擎只决定 `Start` 带不带旁路由、什么时候要重起。
use super::{Engine, Inner};
use crate::service::{self, Req, ServiceState, gateway};
use crate::store::{Settings, SideRun};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// 旁路由要读的本机目录。只有 Linux 给（`platform::router_dirs`），测试换成临时目录
pub(super) struct SideDirs {
    /// `/proc/net`
    pub(super) proc_net: PathBuf,
    /// `/sys/class/net`
    pub(super) nics: PathBuf,
}

/// `/proc/net/route` 里默认路由走哪块网卡：开着的（`RTF_UP`）、目标和掩码都是 0 的里面优先级数最小的。
/// `usable` 挡掉不能当局域网网卡的（隧道、拨号那边是别的网络，接管了就是把代理开给它们）
fn default_dev(routes: &str, usable: impl Fn(&str) -> bool) -> Option<&str> {
    let row = |line| {
        let f: Vec<&str> = str::split_whitespace(line).collect();
        // 网卡 目标 下一跳 标志 引用 次数 优先级 掩码
        let [dev, "00000000", _, flags, _, _, metric, "00000000", ..] = f[..] else {
            return None;
        };
        let up = u32::from_str_radix(flags, 16).is_ok_and(|x| x & 1 != 0);
        (up && usable(dev)).then_some((metric.parse::<u32>().ok()?, dev))
    };
    routes
        .lines()
        .filter_map(row)
        .min_by_key(|r| r.0)
        .map(|r| r.1)
}

/// `/proc/net/ipv6_route` 里 `dev` 有没有默认路由：有 = 主路由在给设备发 IPv6
fn v6_default(routes: &str, dev: &str) -> bool {
    routes.lines().any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        // 目标 前缀长 源 源前缀长 下一跳 优先级 引用 次数 标志 网卡
        let [dest, "00", _, _, _, _, _, _, flags, name] = f[..] else {
            return false;
        };
        // 开着（0x1），不是“到不了”（0x200）
        let up = u32::from_str_radix(flags, 16).is_ok_and(|x| x & 0x201 == 1);
        up && name == dev && dest.bytes().all(|b| b == b'0')
    })
}

/// 默认路由走的那块局域网网卡（`proc_net` 是 `/proc/net`，`lan` 是有局域网地址的网卡）。
/// 窗口也用：还没选过网卡时先显示它
pub fn default_lan_nic(proc_net: &Path, lan: &[(String, Ipv4Addr)]) -> Option<String> {
    let routes = std::fs::read_to_string(proc_net.join("route")).unwrap_or_default();
    let on_lan = |d: &str| lan.iter().any(|(n, _)| n == d);
    default_dev(&routes, on_lan).map(String::from)
}

impl Engine {
    /// 旁路由开关（只有 Linux），会一起打开 TUN；`dev` 空 = 打开时默认路由那块网卡，记下它的名字。关的时候
    /// 不看 `dev`。同 `set_tun`：装服务在引擎锁外，“存设置 → 应用 → 失败改回”在同一把锁里
    pub fn set_gateway(&self, on: bool, dev: &str) -> Result<(), String> {
        if on && self.side.get().is_none() {
            return Err(tr!(
                "只有 Linux 能作为旁路由",
                "Only Linux can act as a side router"
            )
            .into());
        }
        let _t = self.toggle_guard()?;
        // 找不到出口网卡就不打开，也不先去弹授权框
        let nic = match dev {
            _ if !on => None,
            "" => Some(self.default_nic().map_err(|e| self.note_error(e))?),
            dev => Some(dev.to_string()),
        };
        if on {
            self.ready_service()?;
        }
        let mut g = self.g();
        let mut s = self.store.load_settings();
        let was = self.side_on(&s);
        let prev = (s.tun, s.gateway, s.gateway_dev.clone());
        if let Some(nic) = nic {
            s.gateway_dev = nic;
        }
        s.gateway = on;
        s.tun |= on;
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        if s.active.is_none() {
            g.error = None; // 同 set_tun
            self.release_side(&mut g);
            return Ok(());
        }
        if was && !on && !Self::running(&mut g) {
            return self.turn_off_dead(&mut g);
        }
        self.apply_or_revert(&mut g, |s| (s.tun, s.gateway, s.gateway_dev) = prev)
    }

    /// 设置要不要作为旁路由：这个平台能做、TUN 开着
    pub(super) fn side_on(&self, s: &Settings) -> bool {
        s.gateway && s.tun && self.side.get().is_some()
    }

    /// 默认路由走的那块局域网网卡
    fn default_nic(&self) -> Result<String, String> {
        self.side
            .get()
            .and_then(|d| default_lan_nic(&d.proc_net, &self.lan_devs()))
            .ok_or_else(|| {
                tr!(
                    "没有出口网卡：默认路由不在任何一块局域网网卡上。请指定局域网网卡",
                    "No outgoing network interface: the default route is not on any LAN interface. Pick the LAN interface"
                )
                .into()
            })
    }

    /// 设置里开着旁路由而网卡名空着（手改的）：同打开时一样定下来、存下。定下后不跟着默认路由走——挪了就换网卡
    /// 的话，旧网卡那边的设备会直连出去。`now`：在跑的内核起的时候的样子，有就记它用的那块
    pub(super) fn pin_dev(&self, s: &mut Settings, now: Option<&SideRun>) -> Result<(), String> {
        if !self.side_on(s) || !s.gateway_dev.is_empty() {
            return Ok(());
        }
        s.gateway_dev = match now {
            Some(n) => n.dev.clone(),
            None => self.default_nic()?,
        };
        self.store.save_settings(s).map_err(|e| e.to_string())
    }

    /// 现在该按什么样子作为旁路由，None = 不开。`now`：在跑的内核起的时候的样子
    pub(super) fn side_want(
        &self,
        now: Option<&SideRun>,
        s: &Settings,
    ) -> Result<Option<SideRun>, String> {
        let Some(dirs) = self.side.get().filter(|_| self.side_on(s)) else {
            return Ok(None);
        };
        let dev = match (s.gateway_dev.as_str(), now) {
            // 名字还没定下来（见 `pin_dev`）
            ("", Some(n)) => n.dev.clone(),
            ("", None) => self.default_nic()?,
            (dev, _) => dev.into(),
        };
        let mut addrs: Vec<Ipv4Addr> = self
            .lan_devs()
            .into_iter()
            .filter(|(n, _)| *n == dev)
            .map(|(_, ip)| ip)
            .collect();
        addrs.sort();
        let others = gateway::others_in(&dirs.nics, &dev)
            .unwrap_or_else(|_| now.map(|n| n.others.clone()).unwrap_or_default());
        Ok(Some(SideRun {
            dev,
            addrs,
            others,
            note: None,
        }))
    }

    /// 在跑的内核和现在该有的样子不一样，要重起
    pub(super) fn side_moved(&self, g: &Inner, s: &Settings) -> bool {
        let now = g.side.as_ref();
        // 出错 = 要开而连出口网卡都找不到：让应用去报
        let Ok(want) = self.side_want(now, s) else {
            return true;
        };
        match (want, now) {
            // 地址一个都没有（拔了网线）不算变：没有可服务的地址，回来时不一样了再重起
            (Some(w), Some(n)) => {
                w.dev != n.dev || w.others != n.others || !w.addrs.is_empty() && w.addrs != n.addrs
            }
            (w, n) => w.is_some() != n.is_some(),
        }
    }

    /// 换主内核前腾位置。旁路由交接时旧内核留给服务去换：它先挂阻断规则再停旧的；先发 `Stop` 会把规则和转发
    /// 撤掉，本来就开着转发的机器上设备这一段就直连出去了
    pub(super) fn make_way(&self, g: &mut Inner, s: &Settings) {
        let handover = g.kernel.as_ref().is_some_and(|k| k.in_service())
            && s.tun
            && (g.side.is_some() || self.side_on(s));
        if !handover && let Some(mut k) = g.kernel.take() {
            k.stop();
        }
    }

    /// 用户关掉旁路由（直接关，或关 TUN）而内核本来就没在跑：改回去也没有可恢复的，起得来起不来都照用户的
    /// 意思还原系统
    pub(super) fn turn_off_dead(&self, g: &mut Inner) -> Result<(), String> {
        let r = self.apply_locked(g);
        self.release_side(g);
        r
    }

    /// 设置里已经不作为旁路由、服务里又没有内核在跑：服务可能还留着转发开关和阻断规则（起到一半失败、
    /// 内核崩过之后才关），让它还原
    pub(super) fn release_side(&self, g: &mut Inner) {
        let s = self.store.load_settings();
        let in_service = Self::running(g) && g.kernel.as_ref().is_some_and(|k| k.in_service());
        if !self.side_on(&s) && !in_service {
            self.stop_router();
        }
    }

    /// 让服务停掉它的内核、还原旁路由改过的系统开关（`Stop` 没有内核时也还原）。不能作为旁路由的平台什么都不做
    pub(super) fn stop_router(&self) {
        let sock = &self.svc.socket;
        if self.side.get().is_some()
            && matches!(
                service::state(sock),
                ServiceState::Ready | ServiceState::Outdated
            )
        {
            let _ = service::call(sock, &Req::Stop);
        }
    }

    /// 在用的旁路由网卡的地址
    pub(super) fn side_addrs(&self, g: &Inner) -> Vec<Ipv4Addr> {
        let used = g.kernel.as_ref().is_some_and(|k| k.in_service());
        let side = g.side.as_ref().filter(|_| used);
        side.map(|x| x.addrs.clone()).unwrap_or_default()
    }

    /// 旁路由要告诉用户的话：服务起内核时的提示（防火墙），主路由在不在给选定网卡那边发 IPv6
    pub(super) fn side_note(&self, g: &Inner) -> Option<String> {
        let k = g.kernel.as_ref()?;
        let mut notes: Vec<String> = k.note.clone().into_iter().collect();
        if let (Some(side), Some(dirs)) = (&g.side, self.side.get())
            && std::fs::read_to_string(dirs.proc_net.join("ipv6_route"))
                .is_ok_and(|t| v6_default(&t, &side.dev))
        {
            notes.push(
                tr!(
                    "主路由在分发 IPv6，其他设备的 IPv6 不走代理；请在主路由上关掉 IPv6",
                    "The main router hands out IPv6, so other devices' IPv6 skips the proxy; turn it off there"
                )
                .into(),
            );
        }
        (!notes.is_empty()).then(|| notes.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::config;
    use crate::engine::ServiceCfg;
    #[cfg(unix)]
    use crate::engine::testing::{
        Down, GOOD_BA, Gw, NAIVE, SB, executable, main_in_service, main_pid, open_port, routes,
        sb_unstartable, svc_status, t_gw, t_gw_with, t_svc, test_singbox,
    };
    use crate::engine::testing::{GOOD, serve, t, with_svc};
    #[cfg(unix)]
    use crate::kernel::kill9;
    #[cfg(unix)]
    use crate::service::gateway::testing::add_nic;
    #[cfg(unix)]
    use crate::store::PortKind;
    #[cfg(unix)]
    use crate::store::ProcRef;
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::sync::atomic::Ordering::Relaxed;
    #[cfg(unix)]
    use std::time::Duration;

    #[test]
    fn default_route_is_taken_from_a_lan_nic() {
        let table =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
ppp0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0
eth1\t00000000\t0101A8C0\t0002\t0\t0\t0\t00000000\t0\t0\t0
tun0\t00000000\t00000000\t0001\t0\t0\t0\t00000080\t0\t0\t0
eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
";
        // 没开着的（eth1）、不是默认路由的、不能当局域网网卡的（拨号的 ppp0）都不算
        let lan = |d: &str| d != "ppp0";
        assert_eq!(default_dev(table, lan), Some("eth0"), "优先级数小的那条");
        assert_eq!(default_dev(table, |d| d == "wlan0"), Some("wlan0"));
        assert_eq!(default_dev(table, |d| d == "eth1" || d == "tun0"), None);
        assert_eq!(default_dev("", lan), None);
        assert_eq!(default_dev("Iface\tDestination\n", lan), None);
    }

    #[test]
    fn ipv6_default_route_on_the_nic() {
        let zero = "0".repeat(32);
        let line = |dest: &str, len: &str, flags: &str, dev: &str| {
            format!(
                "{dest} {len} {zero} 00 fe800000000000000000000000000001 00000400 00000001 00000000 {flags} {dev}\n"
            )
        };
        let ra = line(&zero, "00", "00450003", "eth0");
        let link = line("fe800000000000000000000000000000", "40", "00000001", "eth0");
        // 内核自己放在 `lo` 上的“到不了”
        let none = line(&zero, "00", "00200200", "lo");
        assert!(v6_default(&format!("{link}{ra}{none}"), "eth0"));
        assert!(!v6_default(&format!("{link}{none}"), "eth0"));
        assert!(!v6_default(&ra, "wlan0"));
        assert!(!v6_default(&line(&zero, "00", "00200200", "eth0"), "eth0"));
        assert!(!v6_default("", "eth0"));
    }

    #[test]
    fn gateway_install_cancelled_changes_nothing() {
        let Some(mut t) = t() else { return };
        let socket = t.store.dir().join("no-service.sock");
        with_svc(
            &mut t,
            ServiceCfg {
                socket,
                install: Box::new(|| Err("用户取消".into())),
                uninstall: Box::new(|| Ok(())),
            },
        );
        let dirs = SideDirs {
            proc_net: PathBuf::from("/nonexistent"),
            nics: PathBuf::from("/nonexistent"),
        };
        assert!(t.eng.side.set(dirs).is_ok());
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert_eq!(t.eng.set_gateway(true, "eth0").unwrap_err(), "用户取消");
        let s = t.store.load_settings();
        assert!(!s.tun && !s.gateway && s.gateway_dev.is_empty());
        assert_eq!(t.eng.status().error.as_deref(), Some("用户取消"));
    }

    /// 别的平台不能作为旁路由；设置里留着的开关（如手改的）不生效，也不碍着启动
    #[cfg(unix)]
    #[test]
    fn gateway_needs_linux() {
        let Some(t) = t_svc() else { return };
        let e = t.eng.set_gateway(true, "").unwrap_err();
        assert!(e.contains("Linux"), "{e}");
        assert!(!t.store.load_settings().gateway);
        let mut s = t.store.load_settings();
        (s.gateway, s.tun) = (true, true);
        t.store.save_settings(&s).unwrap();
        let (url, _) = serve(GOOD);
        // 这个服务也不能作为旁路由：引擎要是发了旁路由的 `Start` 会被拒
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert!(main_in_service(&t.eng));
        let st = t.eng.status();
        assert!(st.running && st.error.is_none(), "{:?}", st.error);
        assert_eq!(st.gateway_note, None);
    }

    #[cfg(unix)]
    fn add(t: &Gw, body: &str, kind: &str) -> String {
        let (url, _) = serve(body);
        t.eng.add_sub(kind, &url, kind, None).unwrap().id()
    }

    #[cfg(unix)]
    #[test]
    fn gateway_turns_tun_on_in_one_step() {
        let Some(t) = t_gw() else { return };
        add(&t, GOOD, "mihomo");
        assert!(!main_in_service(&t.eng));
        t.eng.set_gateway(true, "").unwrap();
        let st = t.eng.status();
        assert!(st.running && st.tun && st.gateway);
        assert!(main_in_service(&t.eng));
        // 留空 = 打开时默认路由那块，记下名字
        assert_eq!(st.gateway_dev, "eth0");
        assert_eq!(st.gateway_addrs, [Ipv4Addr::new(192, 0, 2, 5)]);
        assert_eq!(t.blocking().as_deref(), Some("eth0"));
        assert_eq!(t.fake.rules().len(), 4);
        assert_eq!(t.sys()["net/ipv4/ip_forward"], "1\n");
        let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
        assert!(good.contains("\"auto-redirect\": true"), "{good}");
        assert_eq!(t.store.load_run().unwrap().gateway.unwrap().dev, "eth0");
    }

    /// 开关、换网卡走 `Start`（新进程），订阅更新仍是 `Reload`；换内核的时候阻断规则一直在
    #[cfg(unix)]
    #[test]
    fn switching_restarts_the_core_and_keeps_the_block() {
        let Some(t) = t_gw() else { return };
        t.already_forwarding();
        let id = add(&t, GOOD, "mihomo");
        t.eng.set_tun(true).unwrap();
        let plain = main_pid(&t.eng);

        t.eng.set_gateway(true, "").unwrap();
        let pid = main_pid(&t.eng);
        assert_ne!(pid, plain);
        assert_eq!(t.blocking().as_deref(), Some("eth0"));

        let meta = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
        t.store.save_sub(&meta, Some(GOOD_BA)).unwrap();
        t.eng.apply().unwrap();
        assert_eq!(main_pid(&t.eng), pid, "旁路由没变只重载");

        // 换端口要停旧起新：交给服务换，它不撤阻断规则
        let mark = t.fake.log().len();
        open_port(&t, PortKind::Mixed);
        assert_ne!(main_pid(&t.eng), pid);
        assert!(!t.unblocked_since(mark), "{:?}", &t.fake.log()[mark..]);
        assert_eq!(t.fake.rules().len(), 4);
        let pid = main_pid(&t.eng);
        assert_eq!(svc_status(&t.socket), (true, pid.unwrap()));

        t.eng.set_gateway(true, "wlan0").unwrap();
        assert_ne!(main_pid(&t.eng), pid);
        assert_eq!(t.blocking().as_deref(), Some("wlan0"));
        assert_eq!(t.eng.status().gateway_dev, "wlan0");
        let pid = main_pid(&t.eng);

        t.eng.set_gateway(false, "eth0").unwrap();
        assert_ne!(main_pid(&t.eng), pid);
        assert!(main_in_service(&t.eng), "TUN 还开着");
        assert_eq!(t.blocking(), None);
        let st = t.eng.status();
        assert_eq!(st.gateway_dev, "wlan0", "关的时候不改网卡");
        assert!(st.gateway_addrs.is_empty());
        assert!(t.fake.rules().is_empty());
        let s = t.store.load_settings();
        assert!(s.tun && !s.gateway);
    }

    /// mihomo 和 sing-box 之间换也一样
    #[cfg(unix)]
    #[test]
    fn switching_cores_keeps_the_block() {
        let Some(mut t) = t_gw() else { return };
        let Some(real) = test_singbox() else { return };
        // 别的系统上的 sing-box 不认 `auto_redirect`，托盘自检前去掉；Linux 上原样自检
        let bin = if cfg!(target_os = "linux") {
            real
        } else {
            let bin = t.dir().join("bin/sing-box");
            let real = crate::platform::sh_quote(&real.to_string_lossy());
            executable(
                &bin,
                &format!(
                    "#!/bin/sh\nif [ \"$2\" = check ]; then\n  sed '/\"auto_redirect\": true,/d' \"$4\" > \"$4.plain\"\n  exec {real} \"$1\" check -c \"$4.plain\" -D \"$6\"\nfi\nexec {real} \"$@\"\n"
                ),
            );
            bin
        };
        t.set_engine(Ok(bin));
        t.already_forwarding();
        let mh = add(&t, GOOD, "mihomo");
        t.eng.set_gateway(true, "").unwrap();
        let mark = t.fake.log().len();
        let sb = add(&t, SB, "singbox");
        t.eng.activate(&sb).unwrap();
        assert!(main_in_service(&t.eng));
        assert_eq!(t.eng.status().error, None);
        let good = std::fs::read_to_string(t.store.singbox_dir().join("main-good.json")).unwrap();
        assert!(good.contains("\"auto_redirect\": true"), "{good}");
        // 更新后起不来，换回上一份
        t.eng.activate(&sb).unwrap();
        let meta = t.eng.subs().into_iter().find(|m| m.id == sb).unwrap();
        t.store.save_sub(&meta, Some(&sb_unstartable())).unwrap();
        t.eng.apply().unwrap_err();
        assert!(t.eng.status().running);
        assert_eq!(svc_status(&t.socket).1, main_pid(&t.eng).unwrap());
        t.eng.activate(&mh).unwrap();
        assert!(main_in_service(&t.eng));
        assert!(!t.unblocked_since(mark), "{:?}", &t.fake.log()[mark..]);
        assert_eq!(t.blocking().as_deref(), Some("eth0"));
    }

    /// 起不来：开关都改回去，服务起到一半打开的转发和阻断规则不留下
    #[cfg(unix)]
    #[test]
    fn a_gateway_core_that_cannot_start_leaves_nothing_behind() {
        for tun in [false, true] {
            let fail = r#"grep -q '"auto-redirect": true' "$2/hardened.yaml""#;
            let Some(t) = t_gw_with(Some(fail)) else {
                return;
            };
            add(&t, GOOD, "mihomo");
            if tun {
                t.eng.set_tun(true).unwrap();
            }
            let before = t.sys();
            let e = t.eng.set_gateway(true, "").unwrap_err();
            assert!(e.contains("启动失败"), "{tun}: {e}");
            let s = t.store.load_settings();
            assert_eq!((s.tun, s.gateway), (tun, false), "{tun}");
            assert!(t.eng.status().running, "{tun}");
            assert_eq!(main_in_service(&t.eng), tun);
            assert!(t.fake.rules().is_empty(), "{tun}: {:?}", t.fake.rules());
            assert_eq!(t.blocking(), None, "{tun}");
            assert_eq!(t.sys(), before, "{tun}");
        }
    }

    /// 没有这块网卡：同样两个开关都改回去
    #[cfg(unix)]
    #[test]
    fn a_missing_nic_reverts_both_switches() {
        let Some(t) = t_gw() else { return };
        add(&t, GOOD, "mihomo");
        let e = t.eng.set_gateway(true, "nope").unwrap_err();
        assert!(e.contains("nope"), "{e}");
        let s = t.store.load_settings();
        assert!(!s.tun && !s.gateway && s.gateway_dev.is_empty());
        assert!(t.eng.status().running && !main_in_service(&t.eng));
        assert!(t.fake.rules().is_empty());
    }

    /// 换网卡做到一半（里面那次换回上一份用的还是新设置，起得来）：改回设置后要让服务按旧网卡重起
    #[cfg(unix)]
    #[test]
    fn a_failed_nic_switch_goes_back_to_the_old_one() {
        let once = r#"[ -e "$2/../fail-once" ] && rm "$2/../fail-once""#;
        let Some(t) = t_gw_with(Some(once)) else {
            return;
        };
        add(&t, GOOD, "mihomo");
        t.eng.set_gateway(true, "").unwrap();
        std::fs::write(t.dir().join("fail-once"), "").unwrap();
        t.eng.set_gateway(true, "wlan0").unwrap_err();
        assert_eq!(t.store.load_settings().gateway_dev, "eth0");
        assert!(t.eng.status().running && main_in_service(&t.eng));
        assert_eq!(t.blocking().as_deref(), Some("eth0"));
        assert_eq!(t.store.load_run().unwrap().gateway.unwrap().dev, "eth0");
    }

    /// 关 TUN：服务撤掉旁路由，设置里的开关留着；再开 TUN 跟着恢复。内核崩过之后关也一样要还原
    #[cfg(unix)]
    #[test]
    fn tun_off_releases_the_gateway_and_tun_on_brings_it_back() {
        for crashed in [false, true] {
            let Some(t) = t_gw() else { return };
            add(&t, GOOD, "mihomo");
            let before = t.sys();
            t.eng.set_gateway(true, "").unwrap();
            if crashed {
                kill9(svc_status(&t.socket).1);
                assert!(!t.eng.status().running);
                assert_eq!(t.fake.rules().len(), 4, "内核崩了照样挡着");
            }
            t.eng.set_tun(false).unwrap();
            assert!(t.fake.rules().is_empty(), "{crashed}");
            assert_eq!(t.sys(), before, "{crashed}");
            assert!(t.store.load_settings().gateway);
            assert!(t.eng.status().running && !main_in_service(&t.eng));
            t.eng.set_tun(true).unwrap();
            assert_eq!(t.blocking().as_deref(), Some("eth0"), "{crashed}");
            assert_eq!(t.fake.rules().len(), 4, "{crashed}");
        }
    }

    /// 内核没在跑时退出应用、关旁路由、关 TUN、卸载服务：系统照样还原
    #[cfg(unix)]
    #[test]
    fn a_dead_core_does_not_keep_the_gateway() {
        for off in ["gateway", "tun", "uninstall"] {
            let Some(t) = t_gw() else { return };
            let id = add(&t, GOOD, "mihomo");
            let before = t.sys();
            t.eng.set_gateway(true, "").unwrap();
            kill9(svc_status(&t.socket).1);
            t.eng.shutdown();
            assert!(t.fake.rules().is_empty(), "{:?}", t.fake.rules());
            assert_eq!(t.sys(), before);

            t.eng.start().unwrap();
            assert_eq!(t.fake.rules().len(), 4);
            // 订阅坏了、也没有上一份可换，内核起不来：照样关得掉
            let meta = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
            t.store.save_sub(&meta, Some(NAIVE)).unwrap();
            std::fs::remove_file(t.store.mihomo_dir().join("good.yaml")).unwrap();
            kill9(svc_status(&t.socket).1);
            t.eng.tick();
            assert!(!t.eng.status().running);
            assert_eq!(t.fake.rules().len(), 4, "起不来照样挡着");
            match off {
                "gateway" => drop(t.eng.set_gateway(false, "").unwrap_err()),
                "tun" => drop(t.eng.set_tun(false).unwrap_err()),
                // 卸载服务：还原靠它发的 `Stop`，测试里的卸载什么都不做
                _ => t.eng.uninstall_service().unwrap(),
            }
            let s = t.store.load_settings();
            assert_eq!((s.gateway, s.tun), (off != "gateway", off == "gateway"));
            assert!(t.fake.rules().is_empty(), "{off}: {:?}", t.fake.rules());
            assert_eq!(t.sys(), before, "{off}");
        }
    }

    /// `restart_good`（换内核文件后靠它重起）、托盘重启后要重来的内核（换中转到一半被杀、run.json 丢了）：引擎都
    /// 交给服务换，这几步不撤阻断规则。更新时重装服务那一段不在这里（见服务的 `closing_…`）
    #[cfg(unix)]
    #[test]
    fn replacing_the_core_never_unblocks() {
        let Some(t) = t_gw() else { return };
        t.already_forwarding();
        add(&t, GOOD, "mihomo");
        t.eng.set_gateway(true, "").unwrap();
        let mark = t.fake.log().len();
        let check = |e: &Engine, old: u32| {
            let (running, pid) = svc_status(&t.socket);
            assert!(running && pid != old, "{pid}");
            assert_eq!(main_pid(e), Some(pid));
            assert!(!t.unblocked_since(mark), "{:?}", &t.fake.log()[mark..]);
            assert_eq!(t.blocking().as_deref(), Some("eth0"));
            pid
        };
        let pid = svc_status(&t.socket).1;
        t.eng.restart_good(&mut t.eng.g(), false).unwrap();
        let pid = check(&t.eng, pid);

        let mut info = t.store.load_run().unwrap();
        info.relay_spare = Some(ProcRef {
            pid: 0,
            port: 0,
            secret: String::new(),
        });
        t.store.save_run(&info).unwrap();
        let e2 = Down(t.engine(Err("测试里不用 sing-box".into())));
        e2.start().unwrap();
        let pid = check(&e2, pid);

        t.store.clear_run();
        let e3 = Down(t.engine(Err("测试里不用 sing-box".into())));
        e3.start().unwrap();
        check(&e3, pid);
    }

    /// 新版还在下载时就退出了（菜单、注销）：和平常退出一样恢复原样，没有新版来接管
    #[cfg(unix)]
    #[test]
    fn quitting_while_downloading_restores_the_system() {
        let Some(t) = t_gw() else { return };
        add(&t, GOOD, "mihomo");
        t.eng.set_gateway(true, "").unwrap();
        t.eng.chores().upgrading = true;
        t.eng.shutdown();
        assert!(t.blocking().is_none());
        assert!(!svc_status(&t.socket).0);
    }

    /// 应用内升级时托盘退出：旁路由不能断，内核和阻断规则留给新版接管。停内核、发 `Stop` 都会撤规则，本来就开着
    /// 转发的机器上设备就直连了
    #[cfg(unix)]
    #[test]
    fn quitting_to_upgrade_keeps_the_side_router() {
        let Some(t) = t_gw() else { return };
        t.already_forwarding();
        add(&t, GOOD, "mihomo");
        t.eng.set_gateway(true, "").unwrap();
        let mark = t.fake.log().len();
        let pid = svc_status(&t.socket).1;
        t.eng.handed_over.store(true, Relaxed);
        t.eng.shutdown();
        t.eng.shutdown(); // 可能被调用两次
        assert_eq!(svc_status(&t.socket), (true, pid));
        assert!(!t.unblocked_since(mark), "{:?}", &t.fake.log()[mark..]);
        assert_eq!(t.blocking().as_deref(), Some("eth0"));
        // 新版起来接管，不重启内核
        let e2 = Down(t.engine(Err("测试里不用 sing-box".into())));
        e2.start().unwrap();
        assert_eq!(main_pid(&e2), Some(pid));
    }

    /// 托盘重启接管内核：旁路由没变就不重启它；托盘不在时网卡变了的，接管后看得出来
    #[cfg(unix)]
    #[test]
    fn restarting_the_tray_keeps_the_gateway_core() {
        let Some(t) = t_gw() else { return };
        add(&t, GOOD, "mihomo");
        t.eng.set_gateway(true, "").unwrap();
        let pid = main_pid(&t.eng);
        let e2 = Down(t.engine(Err("测试里不用 sing-box".into())));
        e2.start().unwrap();
        assert_eq!(main_pid(&e2), pid);
        e2.tick();
        assert_eq!(main_pid(&e2), pid);
        assert_eq!(t.store.load_run().unwrap().gateway.unwrap().dev, "eth0");

        add_nic(&t.dir().join("sys"), "eth1", true);
        let e3 = Down(t.engine(Err("测试里不用 sing-box".into())));
        e3.start().unwrap();
        assert_eq!(main_pid(&e3), pid);
        e3.tick();
        assert_ne!(main_pid(&e3), pid);
    }

    /// 网卡、地址变了就重起内核（上游不更新本机地址表，排除清单是起内核时算的）。默认路由挪了不跟
    #[cfg(unix)]
    #[test]
    fn the_watcher_restarts_the_core_when_the_network_changes() {
        let Some(t) = t_gw() else { return };
        t.already_forwarding();
        add(&t, GOOD, "mihomo");
        t.eng.set_gateway(true, "").unwrap();
        t.eng.set_allow_lan(true).unwrap();
        let tick = || {
            t.eng.tick();
            main_pid(&t.eng).unwrap()
        };
        let pid = tick();
        assert_eq!(tick(), pid, "没变化不重起");
        // 局域网入口只开在选定的网卡上，热重载的看护也按这个比：不能每次都重载
        let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
        let listens: Vec<_> = config::lan_listens(&good).into_iter().collect();
        assert_eq!(listens, [std::net::Ipv4Addr::new(192, 0, 2, 5)]);
        let applied = t.eng.status().applied;
        t.eng.watch_lan();
        assert_eq!(t.eng.status().applied, applied);

        let mark = t.fake.log().len();
        add_nic(&t.dir().join("sys"), "eth1", true);
        let new = tick();
        assert_ne!(new, pid, "多了一块网卡");
        assert_eq!(tick(), new);
        t.lan.lock().unwrap()[0].1 = std::net::Ipv4Addr::new(192, 0, 2, 6);
        let pid = tick();
        assert_ne!(pid, new, "地址变了");
        assert_eq!(tick(), pid);
        // 拔了网线：没有地址可服务，等回来再说
        let eth0 = t.lan.lock().unwrap().remove(0);
        assert_eq!(tick(), pid);
        t.lan.lock().unwrap().insert(0, eth0);
        assert_eq!(tick(), pid);
        assert!(!t.unblocked_since(mark), "{:?}", &t.fake.log()[mark..]);

        // 跟着换的话旧网卡那边的设备就直连出去了
        std::fs::write(t.dir().join("procnet/route"), routes("wlan0")).unwrap();
        assert_eq!(tick(), pid);
        assert_eq!(t.blocking().as_deref(), Some("eth0"));
    }

    #[cfg(unix)]
    #[test]
    fn gateway_needs_a_default_route_when_no_nic_is_given() {
        let Some(t) = t_gw() else { return };
        add(&t, GOOD, "mihomo");
        std::fs::write(t.dir().join("procnet/route"), "Iface\tDestination\n").unwrap();
        let e = t.eng.set_gateway(true, "").unwrap_err();
        assert!(e.contains("出口网卡"), "{e}");
        let s = t.store.load_settings();
        assert!(!s.tun && !s.gateway && s.gateway_dev.is_empty());
        assert_eq!(t.eng.status().error, Some(e));
        assert!(t.eng.status().running && !main_in_service(&t.eng));
    }

    /// 手改的设置开着旁路由、网卡名空着：同打开时一样，取默认路由那块记下来，之后不跟着挪
    #[cfg(unix)]
    #[test]
    fn an_empty_nic_in_the_settings_is_pinned() {
        let Some(t) = t_gw() else { return };
        add(&t, GOOD, "mihomo");
        let clear = || {
            let mut s = t.store.load_settings();
            (s.gateway, s.tun, s.gateway_dev) = (true, true, String::new());
            t.store.save_settings(&s).unwrap();
        };
        let saved = || t.store.load_settings().gateway_dev;
        clear();
        t.eng.apply().unwrap();
        assert_eq!(
            (saved(), t.blocking()),
            ("eth0".into(), Some("eth0".into()))
        );

        // 托盘开着时改的：记下在用的那块，不换
        std::fs::write(t.dir().join("procnet/route"), routes("wlan0")).unwrap();
        let pid = main_pid(&t.eng);
        clear();
        t.eng.tick();
        assert_eq!(
            (saved(), t.blocking()),
            ("eth0".into(), Some("eth0".into()))
        );
        assert_eq!(main_pid(&t.eng), pid);
    }

    /// 睡醒后内核卡住（进程还在、控制接口不答）：旁路由的也要重起，只发 `Reload` 救不回来。订阅这时坏了也一样，
    /// 按上一份可用配置重起
    #[cfg(unix)]
    #[test]
    fn a_hung_gateway_core_is_restarted_after_sleep() {
        for broken in [false, true] {
            let Some(t) = t_gw() else { return };
            t.already_forwarding();
            let id = add(&t, GOOD, "mihomo");
            t.eng.set_gateway(true, "").unwrap();
            if broken {
                let meta = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
                t.store.save_sub(&meta, Some(NAIVE)).unwrap();
            }
            let pid = svc_status(&t.socket).1;
            let stopped = std::process::Command::new("kill")
                .args(["-STOP", &pid.to_string()])
                .status();
            assert!(stopped.unwrap().success());
            t.eng.g().tick_at.1 -= Duration::from_secs(3600);
            let mark = t.fake.log().len();
            t.eng.tick();
            assert_ne!(svc_status(&t.socket), (true, pid), "{broken}");
            assert!(t.eng.status().running, "{broken}");
            assert!(!t.unblocked_since(mark), "{:?}", &t.fake.log()[mark..]);
        }
    }

    /// 提示取自服务的应答（防火墙），加上主路由在不在分发 IPv6
    #[cfg(unix)]
    #[test]
    fn gateway_note_reports_the_firewall_and_ipv6() {
        let Some(t) = t_gw() else { return };
        *t.fake.iptables.lock().unwrap() = Some("-P FORWARD DROP\n".into());
        let zero = "0".repeat(32);
        let ra = format!("{zero} 00 {zero} 00 {zero} 00000400 00000001 00000000 00000003 eth0\n");
        std::fs::write(t.dir().join("procnet/ipv6_route"), ra).unwrap();
        add(&t, GOOD, "mihomo");
        assert_eq!(t.eng.status().gateway_note, None);
        t.eng.set_gateway(true, "").unwrap();
        let note = t.eng.status().gateway_note.unwrap();
        assert!(note.contains("iptables") && note.contains("IPv6"), "{note}");
        std::fs::remove_file(t.dir().join("procnet/ipv6_route")).unwrap();
        let note = t.eng.status().gateway_note.unwrap();
        assert!(
            note.contains("iptables") && !note.contains("IPv6"),
            "{note}"
        );
        // 托盘重启接管内核后还在
        let e2 = Down(t.engine(Err("测试里不用 sing-box".into())));
        e2.start().unwrap();
        assert_eq!(main_pid(&e2), main_pid(&t.eng));
        assert_eq!(e2.status().gateway_note, Some(note));
        t.eng.set_tun(false).unwrap();
        assert_eq!(t.eng.status().gateway_note, None);
    }
}
