//! 入口端口、局域网、系统代理，以及后两样的看护。
use super::{Engine, Inner};
use crate::config;
use crate::kernel::{self, Flavor};
use crate::store::{PortKind, check_bypass, check_ports};
use std::time::{Duration, Instant};

impl Engine {
    pub(super) fn set_proxy(&self, g: &mut Inner, on: bool) -> Result<(), String> {
        let s = self.store.load_settings();
        let mut port = s.mixed_port;
        if !on {
            port = g.sysproxy_port.unwrap_or(port);
        }
        let r = (self.proxy.set)(port, on, &s.proxy_bypass);
        if r.is_ok() {
            g.sysproxy_port = on.then_some(port);
        }
        self.persist_run(g);
        r
    }

    /// 系统代理开着就按现在的设置再设一遍。`after_start` 只在开关状态变化时动它，
    /// 混合端口、绕过名单变了要自己来
    pub(super) fn resync_proxy(&self, g: &mut Inner) -> Result<(), String> {
        match g.sysproxy_port {
            Some(_) => self.set_proxy(g, true),
            None => Ok(()),
        }
    }

    /// 换一个入口端口（4c 设计 §3、7b 设计 §2.3），0 = 关。先查占用再动内核，免得白断一次连接；
    /// 应用失败换回原端口
    pub fn set_port(&self, kind: PortKind, port: u16) -> Result<(), String> {
        let mut g = self.g();
        let mut s = self.store.load_settings();
        let prev = s.ports();
        let mut ports = prev;
        ports[kind as usize] = port;
        if ports == prev {
            return Ok(());
        }
        check_ports(ports)?;
        // 按 mihomo 的要求查：sing-box 不要 UDP，但订阅类型随时会换
        let udp = kind != PortKind::Http;
        if port != 0
            && let Some(proto) = kernel::port_taken(port, udp, s.allow_lan)
        {
            let busy = kernel::busy_error(port, proto);
            return Err(trf!(
                "{busy}。换一个端口，或先退出占用它的程序",
                "{busy}. Pick another port, or quit that program first"
            ));
        }
        s.set_ports(ports);
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        if s.active.is_none() {
            return Ok(());
        }
        self.apply_or_revert(&mut g, |s| s.set_ports(prev))?;
        if kind == PortKind::Mixed {
            let _ = self.resync_proxy(&mut g);
        }
        Ok(())
    }

    /// 局域网里的设备能不能用这几个端口（7b 设计 §2.2）。端口在别的地址上被占着的话，停掉自己的内核才查得出来，
    /// 由起内核前的检查报错、换回
    pub fn set_allow_lan(&self, on: bool) -> Result<(), String> {
        let mut g = self.g();
        let mut s = self.store.load_settings();
        let prev = std::mem::replace(&mut s.allow_lan, on);
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        if s.active.is_none() || prev == on {
            return Ok(());
        }
        self.apply_or_revert(&mut g, |s| s.allow_lan = prev)
    }

    /// 内核没在跑时只记设置，内核起来后由 `after_start` 应用。
    pub fn set_system_proxy(&self, on: bool) -> Result<(), String> {
        let mut g = self.g(); // 见 set_mode
        let mut s = self.store.load_settings();
        s.system_proxy = on;
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        Self::forget_fight(&mut g);
        if Self::running(&mut g) {
            self.set_proxy(&mut g, on)
        } else {
            Ok(())
        }
    }

    /// 防篡改（7b 设计 §2.1）。拨一次就重新计数
    pub fn set_proxy_guard(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.proxy_guard = on)?;
        Self::forget_fight(&mut self.g());
        Ok(())
    }

    fn forget_fight(g: &mut Inner) {
        g.watch = Default::default();
        g.proxy_error = None;
    }

    pub fn set_proxy_bypass(&self, list: Vec<String>) -> Result<(), String> {
        check_bypass(&list)?;
        self.set_pref(|s| s.proxy_bypass = list)?;
        self.resync_proxy(&mut self.g())
    }

    /// 系统代理被改掉就按需要设回去（7b 设计 §2.1）。托盘每 10 秒在单独的线程里调一次：
    /// 读现状要等外部命令，不能耽误看护内核，也不能拿着引擎锁读
    pub fn watch_proxy(&self) {
        let port = {
            let g = self.g();
            g.sysproxy_port.filter(|_| !g.watch.gave_up)
        };
        let Some(port) = port else { return };
        let guard = self.store.load_settings().proxy_guard;
        let Some(now) = (self.proxy.now)(port, guard) else {
            return;
        };
        let mut g = self.g();
        if g.sysproxy_port != Some(port) {
            return; // 读的时候刚关掉或换了端口
        }
        let again = g.watch.check(&now, guard, Instant::now());
        if again || now.ours {
            g.proxy_error = None;
        }
        if again && let Err(e) = self.set_proxy(&mut g, true) {
            g.proxy_error = Some(e);
        }
        if g.watch.gave_up {
            let e = tr!(
                "系统代理被别的程序反复改掉，已停手；再拨一次开关重试",
                "Another program keeps changing the system proxy; toggle it again to retry"
            );
            g.proxy_error = Some(e.into());
        }
    }

    pub(super) fn lan_addrs(&self) -> Vec<std::net::Ipv4Addr> {
        self.lan.get().map_or(vec![], |f| f())
    }

    /// 换了网络，局域网地址跟着变，而 mihomo 是逐个地址监听的（见 `config::set_listen`）：热重载一遍，
    /// 本机的连接不断。sing-box 听 `0.0.0.0`，不用管。托盘每 10 秒调一次
    pub fn watch_lan(&self) {
        let mut g = self.g();
        let skip = !self.store.load_settings().allow_lan
            || g.retry_lan_at.is_some_and(|t| Instant::now() < t)
            || !Self::running(&mut g)
            || !Self::main_is(&g, Flavor::Mihomo);
        if skip {
            return;
        }
        let good = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        let now = self.lan_addrs().into_iter().collect();
        if config::lan_listens(&good.unwrap_or_default()) != now {
            let failed = self.apply_locked(&mut g).is_err();
            g.retry_lan_at = failed.then(|| Instant::now() + Duration::from_secs(60));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testing::{
        Down, GOOD, NAIVE, SB, T, engine_on, main_pid, open_port, serve, t, t2,
    };
    use crate::engine::{ProxyCtl, ServiceCfg};
    use crate::kernel::{bind_soon, free_port};
    use crate::platform::sysproxy;
    use crate::store::RunInfo;
    use std::net::{TcpListener, UdpSocket};
    use std::sync::{Arc, Mutex};

    /// 换混合端口：占用的端口在动内核前就拒掉，应用失败换回去，系统代理跟着走
    #[test]
    fn mixed_port_change() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        let old = t.store.load_settings().mixed_port;
        assert!(crate::kernel::wait_port(old));

        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let bp = busy.local_addr().unwrap().port();
        assert!(
            t.eng
                .set_port(PortKind::Mixed, bp)
                .unwrap_err()
                .contains("占用")
        );
        // mihomo 连 UDP 一起要：只有 UDP 被占也不行
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let up = udp.local_addr().unwrap().port();
        assert!(
            t.eng
                .set_port(PortKind::Mixed, up)
                .unwrap_err()
                .contains("占用")
        );
        assert!(t.eng.set_port(PortKind::Mixed, 80).is_err());
        assert_eq!(t.store.load_settings().mixed_port, old);
        assert!(listening(old));

        let new = free_port();
        t.eng.set_port(PortKind::Mixed, new).unwrap();
        assert_eq!(t.eng.status().mixed_port, new);
        assert!(listening(new) && !listening(old));
        assert_eq!(t.calls.lock().unwrap().last(), Some(&(new, true)));

        // 应用失败（订阅内容被改坏）：端口换回原来的
        let m = t.store.list_subs().remove(0);
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        assert!(t.eng.set_port(PortKind::Mixed, free_port()).is_err());
        assert_eq!(t.store.load_settings().mixed_port, new);
        assert!(listening(new));
        assert_eq!(t.calls.lock().unwrap().last(), Some(&(new, true)));
    }

    fn listening(port: u16) -> bool {
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
    }

    /// 单独的 HTTP、SOCKS 端口：开、换、关。系统代理只指混合端口，不跟着动
    #[test]
    fn extra_ports_open_move_and_close() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        let calls = t.calls.lock().unwrap().len();
        let mixed = t.store.load_settings().mixed_port;
        for kind in [PortKind::Http, PortKind::Socks] {
            let a = open_port(&t, kind);
            assert!(crate::kernel::wait_port(a));
            let b = open_port(&t, kind);
            assert!(crate::kernel::wait_port(b) && !listening(a), "{kind:?}");
            let e = t.eng.set_port(kind, mixed).unwrap_err();
            assert!(e.contains("相同"), "{e}");
            assert!(listening(b), "{kind:?}");
        }
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let taken = udp.local_addr().unwrap().port();
        let e = t.eng.set_port(PortKind::Socks, taken).unwrap_err();
        // 人已经在填端口的地方了，不用再叫他去设置页
        let want = "（UDP）用不了：被别的程序占用，或被系统保留。换一个端口，或先退出占用它的程序";
        assert_eq!(e, format!("端口 {taken}{want}"));
        let st = t.eng.status();
        assert!(listening(st.http_port) && listening(st.socks_port));
        t.eng.set_port(PortKind::Http, 0).unwrap();
        assert!(!listening(st.http_port) && crate::kernel::wait_port(st.socks_port));
        assert_eq!(t.calls.lock().unwrap().len(), calls);
    }

    /// 开关局域网要停旧起新：热重载时端口绑不上 mihomo 也回成功，关掉后已经连进来的设备也不会断。
    /// 测试里没有局域网地址（见 `Engine.lan`），不会真的对外监听
    #[test]
    fn allow_lan_restarts_the_kernel() {
        let Some(t) = t() else { return };
        let lan = |t: &T| {
            let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
            (t.eng.status().allow_lan, good.contains("allow-lan: true"))
        };
        // 没有订阅时只记设置
        t.eng.set_allow_lan(true).unwrap();
        t.eng.set_allow_lan(false).unwrap();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert_eq!(lan(&t), (false, false));

        let before = main_pid(&t.eng);
        t.eng.set_allow_lan(true).unwrap();
        assert_eq!(lan(&t), (true, true));
        let opened = main_pid(&t.eng);
        assert_ne!(opened, before);
        // 和监听无关的改动照旧热重载
        t.eng.apply().unwrap();
        assert_eq!(main_pid(&t.eng), opened);

        // 应用失败：设置、内核都回原样
        let m = t.store.list_subs().remove(0);
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        assert!(t.eng.set_allow_lan(false).is_err());
        assert_eq!(lan(&t), (true, true));
        assert_eq!(main_pid(&t.eng), opened);
        t.store.save_sub(&m, Some(GOOD)).unwrap();
        t.eng.set_allow_lan(false).unwrap();
        assert_eq!(lan(&t), (false, false));
        assert_ne!(main_pid(&t.eng), opened);
    }

    /// 旧内核已经停了、新的起不来：换回只听本机的
    #[cfg(unix)]
    #[test]
    fn allow_lan_falls_back_when_the_kernel_cannot_start() {
        use std::os::unix::fs::PermissionsExt;
        let Some(mut t) = t() else { return };
        let bin = t.store.dir().join("no-lan-mihomo");
        let real = crate::platform::sh_quote(&t.bin.to_string_lossy());
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = -d ] && grep -q '^allow-lan: true$' \"$4\" && exit 1\nexec {real} \"$@\"\n"
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        t.eng = engine_on(&t.store, &bin, &t.calls);
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let e = t.eng.set_allow_lan(true).unwrap_err();
        assert!(e.contains("启动失败"), "{e}");
        let st = t.eng.status();
        assert!(st.running && !st.allow_lan);
        assert!(crate::kernel::wait_port(st.mixed_port));
    }

    /// 换了网络，局域网监听跟着换，内核不重启。地址用 127.0.0.2：macOS 上绑不上，内核只记日志，
    /// Linux、Windows 上真的能连
    #[test]
    fn lan_addresses_are_followed() {
        let Some(t) = t() else { return };
        let now = Arc::new(Mutex::new(Vec::new()));
        let n = now.clone();
        let read = move || n.lock().unwrap().clone();
        assert!(t.eng.lan.set(Box::new(read)).is_ok());
        let ip = std::net::Ipv4Addr::new(127, 0, 0, 2);
        let bindable = TcpListener::bind((ip, 0)).is_ok();
        let listens = |on: bool| {
            let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
            assert_eq!(config::lan_listens(&good).contains(&ip), on);
            let port = t.eng.status().mixed_port;
            let deadline = Instant::now() + Duration::from_secs(3);
            while bindable && std::net::TcpStream::connect((ip, port)).is_ok() != on {
                assert!(Instant::now() < deadline, "监听没跟上：{on}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        *now.lock().unwrap() = vec![ip];
        t.eng.watch_lan(); // 局域网没开，不管
        listens(false);
        t.eng.set_allow_lan(true).unwrap();
        listens(true);
        let pid = main_pid(&t.eng);

        now.lock().unwrap().clear(); // 断网
        t.eng.watch_lan();
        listens(false);

        // 跟不上（订阅内容被改坏）就过一会再试，别每 10 秒来一遍；修好后自己跟上
        let m = t.store.list_subs().remove(0);
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        *now.lock().unwrap() = vec![ip];
        t.eng.watch_lan();
        listens(false);
        t.store.save_sub(&m, Some(GOOD)).unwrap();
        t.eng.watch_lan();
        listens(false);
        t.eng.inner.lock().unwrap().retry_lan_at = Some(Instant::now());
        t.eng.watch_lan();
        listens(true);
        assert_eq!(main_pid(&t.eng), pid);
        assert_eq!(t.eng.status().error, None);
    }

    /// 入口端口被别的程序占着：mihomo 只记一行日志照常跑，不能当成启动成功（主设计 §4）
    #[test]
    fn busy_ports_are_errors_for_both_kernels() {
        let Some(t) = t2() else { return };
        let mut s = t.store.load_settings();
        s.system_proxy = true;
        s.http_port = free_port();
        t.store.save_settings(&s).unwrap();
        let (mu, _a) = serve(GOOD);
        let (su, _b) = serve(SB);
        let (mixed, http) = (("127.0.0.1", s.mixed_port), ("127.0.0.1", s.http_port));
        let tcp = bind_soon(|| TcpListener::bind(mixed)).unwrap();
        for (url, kind) in [(&mu, "mihomo"), (&su, "singbox")] {
            let e = t.eng.add_sub(kind, url, kind, None).unwrap_err();
            let port = format!("端口 {}（TCP）用不了", s.mixed_port);
            assert!(e.contains(&port), "{kind}: {e}");
            assert!(e.contains("到“设置 → 网络”换一个端口"), "{kind}: {e}");
            // 订阅已经存下了，要说明白，免得用户再加一遍
            assert!(e.contains("已保存"), "{kind}: {e}");
            assert!(!t.eng.status().running, "{kind}");
        }
        assert!(
            !t.calls.lock().unwrap().iter().any(|c| c.1),
            "没有内核就不能开系统代理"
        );
        drop(tcp);
        let id = |kind: &str| {
            let subs = t.store.list_subs();
            subs.into_iter().find(|m| m.kind == kind).unwrap().id
        };

        // mihomo 的混合端口连 UDP 一起要，sing-box 不要
        let udp = bind_soon(|| UdpSocket::bind(mixed)).unwrap();
        let e = t.eng.activate(&id("mihomo")).unwrap_err();
        assert!(e.contains("UDP"), "{e}");
        t.eng.activate(&id("singbox")).unwrap();
        drop(udp);
        t.eng.activate(&id("mihomo")).unwrap();
        assert!(crate::kernel::wait_port(s.mixed_port));
        assert!(crate::kernel::wait_port(s.http_port));
        t.eng.shutdown();

        // 单独的 HTTP 端口同样要查，只要 TCP
        let udp = bind_soon(|| UdpSocket::bind(http)).unwrap();
        t.eng.activate(&id("mihomo")).unwrap();
        t.eng.shutdown();
        drop(udp);
        let _tcp = bind_soon(|| TcpListener::bind(http)).unwrap();
        for kind in ["mihomo", "singbox"] {
            let e = t.eng.activate(&id(kind)).unwrap_err();
            assert!(e.contains(&s.http_port.to_string()), "{kind}: {e}");
        }
    }

    #[test]
    fn proxy_off_when_kernel_cannot_start() {
        let Some(t) = t() else { return };
        let mut s = t.store.load_settings();
        s.system_proxy = true;
        s.active = Some("bad1".into());
        t.store.save_settings(&s).unwrap();
        let m: crate::store::SubMeta =
            serde_json::from_str(r#"{"id":"bad1","name":"bad","url":"http://127.0.0.1:1/"}"#)
                .unwrap();
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        assert!(t.eng.start().is_err());
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(false));
        assert!(!t.eng.status().running);
    }

    /// 关的是当初设上去的那个端口：期间设置里的端口可能改了，按新端口去关会当成别人的代理、不动它。
    /// 旧版本写的记录没有端口，用设置里的
    #[test]
    fn stale_proxy_marker_cleared_on_start() {
        let Some(t) = t() else { return };
        let current = t.store.load_settings().mixed_port;
        for (proxy_port, want) in [(Some(4321), 4321), (None, current)] {
            t.store
                .save_run(&RunInfo {
                    pid: 0,
                    port: 0,
                    secret: String::new(),
                    proxy_applied: true,
                    proxy_port,
                    relay: None,
                    compat: None,
                    relay_spare: None,
                    starting: None,
                    singbox: false,
                    service: false,
                })
                .unwrap();
            t.eng.start().unwrap();
            assert_eq!(t.calls.lock().unwrap().last(), Some(&(want, false)));
            assert!(t.store.load_run().is_none());
        }
    }

    #[test]
    fn proxy_follows_setting_and_shutdown_turns_it_off() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(true));
        t.eng.shutdown();
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(false));
        assert!(!t.eng.status().running);
    }

    /// 注销、关机时系统只给几秒，所以先关代理再停内核；没关成就留着记录，下次启动再关
    #[test]
    fn shutdown_turns_proxy_off_first_and_remembers_failure() {
        let Some(mut t) = t() else { return };
        let off_with_kernel_up = Arc::new(Mutex::new(None));
        let seen = off_with_kernel_up.clone();
        t.eng = Engine::with(
            t.store.clone(),
            Ok(t.bin.clone()),
            Err("测试里不用 sing-box".into()),
            ProxyCtl::fake(move |port, on| {
                if on {
                    return Ok(());
                }
                let up = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
                seen.lock().unwrap().get_or_insert(up);
                Err("模拟关代理失败".into())
            }),
            ServiceCfg::noop(t.store.dir().join("no-service.sock")),
        );
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        assert!(crate::kernel::wait_port(t.store.load_settings().mixed_port));
        t.eng.shutdown();
        let up = *off_with_kernel_up.lock().unwrap();
        assert_eq!(up, Some(true));
        let left = t.store.load_run().expect("代理没关成，记录要留着");
        assert!(left.proxy_applied && left.pid == 0);

        let e2 = Down(engine_on(&t.store, &t.bin, &t.calls));
        e2.start().unwrap();
        assert!(!t.calls.lock().unwrap()[0].1, "先把上次没关成的关掉");
    }

    /// 看护系统代理（7b 设计 §2.1）。假的系统代理记下每次设的（端口, 名单），读的次数单独数
    #[test]
    fn watch_proxy_resets_and_gives_up() {
        type State = (Vec<(u16, Vec<String>)>, usize, Option<sysproxy::Now>);
        let Some(mut t) = t() else { return };
        let state: Arc<Mutex<State>> = Default::default();
        let (a, b) = (state.clone(), state.clone());
        t.eng = Engine::with(
            t.store.clone(),
            Ok(t.bin.clone()),
            Err("测试里不用 sing-box".into()),
            ProxyCtl {
                set: Box::new(move |port, on, bypass| {
                    if on {
                        a.lock().unwrap().0.push((port, bypass.to_vec()));
                    }
                    Ok(())
                }),
                now: Box::new(move |_, _| {
                    let mut s = b.lock().unwrap();
                    s.1 += 1;
                    s.2.take()
                }),
            },
            ServiceCfg::noop(t.store.dir().join("no-service.sock")),
        );
        // 读到这个现状时，设了几次、读了几次
        let watch = |primary: &str, ours: bool| {
            let primary = primary.into();
            let (sets, reads) = {
                let mut s = state.lock().unwrap();
                s.2 = Some(sysproxy::Now { primary, ours });
                (s.0.len(), s.1)
            };
            t.eng.watch_proxy();
            let s = state.lock().unwrap();
            (s.0.len() - sets, s.1 - reads)
        };
        let error = || t.eng.status().proxy_error.unwrap_or_default();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert_eq!(watch("a", false), (0, 0), "系统代理关着时不读");

        t.eng.set_system_proxy(true).unwrap();
        assert_eq!(watch("a", false), (0, 1), "没开防篡改，网络没换");
        assert_eq!(watch("b", false), (1, 1), "换了网络");
        state.lock().unwrap().2 = None;
        t.eng.watch_proxy(); // 没网：什么都不做

        t.eng.set_proxy_guard(true).unwrap();
        for _ in 0..3 {
            assert_eq!(watch("b", false), (1, 1));
        }
        assert_eq!(error(), "");
        assert_eq!(watch("b", false), (0, 1));
        assert!(error().contains("反复"), "{}", error());
        assert_eq!(watch("b", false), (0, 0), "停手后不再读");

        // 用户再拨一次开关：重新计数
        t.eng.set_system_proxy(false).unwrap();
        assert_eq!(error(), "");
        t.eng.set_system_proxy(true).unwrap();
        assert_eq!(watch("b", false), (1, 1));

        // 开着时改名单立即生效，坏的不落盘
        let list = vec!["*.corp.example".to_string()];
        t.eng.set_proxy_bypass(list.clone()).unwrap();
        let port = t.store.load_settings().mixed_port;
        let last = state.lock().unwrap().0.last().cloned();
        assert_eq!(last, Some((port, list.clone())));
        assert!(t.eng.set_proxy_bypass(vec!["a;b".into()]).is_err());
        assert_eq!(t.store.load_settings().proxy_bypass, list);
    }
}
