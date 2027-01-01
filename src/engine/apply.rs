//! 候选配置 → 自检 → 重载/启动 → 成功才升级为可用配置。改配置的操作最后都到这里。
use super::run::singbox_run_params;
use super::{Engine, Inner, SB_GOOD};
use crate::config::relay::RelayParams;
use crate::config::{self, RunParams};
use crate::kernel::{self, Fault, Flavor, Kernel};
use crate::store::{Settings, random_hex, write_private};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn new_config() -> &'static str {
    tr!("新的配置", "The new config")
}

/// 从 good.json 读回当前中转的全部参数（端口、密码、控制接口），用来判断内容没变时沿用它
fn relay_params_of(path: &Path) -> Option<RelayParams> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let inb = &v["inbounds"][0];
    let ctl = singbox_run_params(path)?;
    Some(RelayParams {
        port: u16::try_from(inb["listen_port"].as_u64()?).ok()?,
        password: inb["users"][0]["password"].as_str()?.to_string(),
        controller_port: ctl.controller_port,
        secret: ctl.secret,
    })
}

/// 新配置已经在跑了，才来把它存成“可用配置”（mihomo 与中转是一对，要存就都存）。存不成（文件被别的程序
/// 占着、磁盘满）不算没换上：报错的话设置和订阅会退回旧的，跑着的却是新的。
/// 旧的也不能留：和在跑的对不上，之后比端口、换回上一份都会认错。
/// ponytail: 之后到下次应用成功之前没有上一份可换，内核挂了只能按现在的订阅重来
fn keep_good(files: &[(&Path, &Path)]) {
    let kept = files
        .iter()
        .try_for_each(|(cand, good)| std::fs::rename(cand, good));
    if let Err(e) = kept {
        eprintln!("cantabox-gui: 保存可用配置失败: {e}");
        for (_, good) in files {
            let _ = std::fs::remove_file(good);
        }
    }
}

/// 节点测速入口的端口：内核在跑就沿用可用配置里的，换了端口 sing-box 得重启
fn speed_port_for(f: Flavor, good: &Path, running: bool) -> u16 {
    running
        .then(|| config::speed_port(f, &std::fs::read_to_string(good).ok()?))
        .flatten()
        .unwrap_or_else(kernel::free_port)
}

fn same_json(new: &str, path: &Path) -> bool {
    let (Ok(a), Some(b)) = (
        serde_json::from_str::<serde_json::Value>(new),
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()),
    ) else {
        return false;
    };
    a == b
}

impl Engine {
    /// 在跑的 mihomo 听的端口与设置一致。不一致也只能停旧起新：热重载时端口绑不上它照样回成功，
    /// 起之前才查得准（主设计 §4）；关掉局域网时，已经连进来的设备也要断。
    /// `body` 是要用上的订阅内容：哪几条隧道写得进去看它里面有没有那个出口
    fn same_entries(&self, s: &Settings, body: &str) -> bool {
        let entries = |config: &str| config::entries(Flavor::Mihomo, config);
        let good = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        let want = config::build(body, s, &RunParams::default());
        want.is_ok_and(|w| entries(&w) == entries(&good.unwrap_or_default()))
    }

    #[cfg(test)]
    pub fn apply(&self) -> Result<(), String> {
        let mut g = self.g();
        self.apply_locked(&mut g)
    }

    pub(super) fn apply_locked(&self, g: &mut Inner) -> Result<(), String> {
        let r = self.try_apply(g);
        match &r {
            Ok(()) => {
                g.error = None;
                g.retry_apply_at = None;
            }
            Err(e) => {
                g.error = Some(e.clone());
                if !Self::running(g) || g.restart {
                    // 内核没在跑，或者留着只等换掉（见 `make_way`）：先换回上一份能用的那一对（设计 §4），
                    // 成功了系统代理就不用关
                    self.restore_good(g);
                }
                if !Self::running(g) {
                    g.retry_apply_at = Some(Instant::now() + Duration::from_secs(60));
                    let proxied = self.sysproxy_port().is_some();
                    if proxied || self.store.load_settings().system_proxy {
                        let _ = self.set_proxy(g, false);
                    }
                } else if g.relay.as_mut().is_some_and(|r| r.exited()) {
                    // mihomo 在跑而中转起不来：别每个 tick 都重试
                    g.retry_apply_at = Some(Instant::now() + Duration::from_secs(60));
                }
            }
        }
        r.map_err(Into::into)
    }

    /// 没应用成的原因，说给用户听（操作反馈设计 §10）：内核还在跑就先说仍在用原来的。
    /// `what` 是新的那样东西，只有自检没过才怪它写错了
    pub(super) fn blame(g: &mut Inner, what: &str, e: String) -> String {
        let bad = g.error.as_ref().is_some_and(|e| e.bad_config);
        match (Self::running(g), bad) {
            (false, _) => e,
            (_, true) => trf!(
                "{what}有错，仍在用原来的。原因：{e}",
                "{what} has an error; still using the old one. Reason: {e}"
            ),
            (_, false) => trf!(
                "{what}没有换上，仍在用原来的。原因：{e}",
                "{what} was not applied; still using the old one. Reason: {e}"
            ),
        }
    }

    fn try_apply(&self, g: &mut Inner) -> Result<(), Fault> {
        let mut s = self.store.load_settings();
        (g.script_error, g.override_error, g.sub_override_error) = (None, None, None);
        let id = s
            .active
            .clone()
            .ok_or(tr!("没有激活的订阅", "No active subscription"))?;
        let sub = self
            .find_sub(&id)
            .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
        let body = self
            .store
            .read_body(&id)
            .map_err(|e| trf!("读取订阅失败：{e}", "Cannot read the subscription: {e}"))?;
        self.pin_dev(&mut s, g.side.as_ref())?;
        if sub.kind == "singbox" {
            return self.apply_singbox(g, &s, &id, &body);
        }
        let body = self.customized(g, &s, &sub, body)?;
        let body = config::without(body, &sub.rules_off)?;
        let bin = self.path(Flavor::Mihomo)?;
        let home = self.store.mihomo_dir();
        let sdir = self.store.singbox_dir();
        let alive = Self::running(g) && Self::main_is(g, Flavor::Mihomo);
        let side = self.side_want(g.side.as_ref(), &s)?;
        let running = alive && self.placed(g, &s) && self.same_entries(&s, &body);
        if !alive && let Some(mut r) = g.relay.take() {
            // mihomo 没在跑，旧中转没有用处；留着会在新配置起不来时成为孤儿（run.json 只记一个）。
            // 只是位置或端口不对时旧 mihomo 还活着：中转先留着，新配置在动手之前就失败的话
            // 旧的一对原样继续
            r.stop();
            g.compat = None;
        }
        // 内核在跑就沿用它的控制接口与密钥；局域网地址每次都看现在的
        let mut params = match (&g.params, running) {
            (Some(p), true) => p.clone(),
            _ => RunParams {
                controller_port: kernel::free_port(),
                secret: random_hex(16),
                ..Default::default()
            },
        };
        // 旁路由时局域网入口只开在选定的网卡上。沿用的参数这几项每次都要重新赋值
        if s.allow_lan {
            params.lan = match &side {
                Some(side) => side.addrs.clone(),
                None => self.lan_addrs(),
            };
        }
        params.gateway = side.is_some();
        params.other_nics = side.map(|x| x.others).unwrap_or_default();
        let (cand, good, log) = (
            home.join("candidate.yaml"),
            home.join("good.yaml"),
            home.join("mihomo.log"),
        );
        params.speed_port = speed_port_for(Flavor::Mihomo, &good, running);
        let (scand, sgood) = (sdir.join("candidate.json"), sdir.join("good.json"));
        let build = |rp: &RelayParams| -> Result<(String, Option<config::relay::Relay>), String> {
            match sub.kind.as_str() {
                "mihomo" if !sub.superset() => Ok((config::build(&body, &s, &params)?, None)),
                _ if sub.superset() => {
                    let b = config::build_cantabox(&body, &s, &params, rp)?;
                    Ok((b.mihomo, b.relay))
                }
                k => Err(trf!("未知订阅类型：{k}", "Unknown subscription type: {k}")),
            }
        };
        // 中转还活着：先按它现有的端口与密码生成，内容没变就继续用它（换掉会断长连接，如每天一次的自动更新）
        // 存着的那份可能是更早的（见 `keep_good`），密钥对得上才是它
        let live = g
            .relay
            .as_mut()
            .filter(|_| running)
            .and_then(|r| (!r.exited()).then(|| r.api.secret.clone()))
            .and_then(|secret| relay_params_of(&sgood).filter(|p| p.secret == secret));
        let mut rp = live.clone().unwrap_or_else(RelayParams::fresh);
        let (mut yaml, mut relay) = build(&rp)?;
        let mut reuse = false;
        if live.is_some()
            && let Some(r) = &relay
        {
            if same_json(&r.singbox_json, &sgood) {
                reuse = true;
            } else {
                rp = RelayParams::fresh();
                (yaml, relay) = build(&rp)?;
            }
        }
        // 需要新的中转却没有 sing-box：在动任何东西之前报错，旧配置原样继续
        let sb_bin = match &relay {
            Some(_) if !reuse => Some(self.path(Flavor::SingBox).map_err(|e| {
                trf!(
                    "订阅含 naive/snell 节点，需要 sing-box：{e}",
                    "The subscription has naive/snell nodes, which need sing-box: {e}"
                )
            })?),
            _ => None,
        };
        std::fs::write(&cand, yaml).map_err(|e| {
            trf!(
                "写候选配置失败：{e}",
                "Cannot write the candidate config: {e}"
            )
        })?;
        kernel::check(Flavor::Mihomo, &bin, &home, &cand)?;
        // 先起新 sing-box，再重载/启动 mihomo，最后停旧的：中间不会有指向空端口的节点（设计 §4）
        let new_relay = match (&relay, &sb_bin) {
            (Some(r), Some(b)) => {
                // 含服务器密码，0600
                write_private(&scand, r.singbox_json.as_bytes()).map_err(|e| {
                    trf!(
                        "写 sing-box 配置失败：{e}",
                        "Cannot write the sing-box config: {e}"
                    )
                })?;
                kernel::check(Flavor::SingBox, b, &sdir, &scand)?;
                let p = RunParams {
                    controller_port: rp.controller_port,
                    secret: rp.secret.clone(),
                    ..Default::default()
                };
                Some(self.start_relay(g, b, &scand, &p)?)
            }
            _ => None,
        };
        let stop = |k: Option<Kernel>| {
            if let Some(mut k) = k {
                k.stop();
            }
        };
        if running {
            if let Err(e) = g.kernel.as_ref().unwrap().reload(&cand) {
                stop(new_relay);
                g.relay_spare = None;
                self.persist_run(g);
                return Err(e.into());
            }
        } else {
            // 主内核还是 sing-box（刚切换订阅类型）、位置不对（刚开关 TUN）或端口变了：先停旧再起新，腾出端口；
            // 服务一次只管一个内核，旧的服务句柄必须在新的起来之前停掉（之后再停会停掉新的）；旁路由的交给
            // 服务换（见 `make_way`）。旧中转（位置不对时还活着）在下面换上新中转后停；起不来则由 restore_good 停
            self.make_way(g, &s);
            let _ = std::fs::write(&log, ""); // ponytail: 日志每次启动截断，只留这一次的；日志页直接读内核接口、不读这个文件。要查历史时再做轮转
            match self.start_kernel(g, Flavor::Mihomo, &bin, &home, &cand, &params, &log) {
                Ok(k) => {
                    g.kernel = Some(k);
                    g.params = Some(params);
                }
                Err(e) => {
                    stop(new_relay);
                    g.relay_spare = None;
                    self.persist_run(g);
                    return Err(e.into());
                }
            }
        }
        if !reuse {
            let old = g.relay.take();
            g.relay = new_relay;
            g.compat = relay.as_ref().map(|r| r.summary.clone());
            // 旧的先记作“换到一半”再停：这中间被杀，重启时整体重来而不是留下孤儿
            g.relay_spare = old.as_ref().map(Kernel::proc_ref);
            self.persist_run(g);
            stop(old);
        }
        g.relay_spare = None;
        let _ = std::fs::remove_file(sdir.join(SB_GOOD));
        let (main, sing) = ((&*cand, &*good), (&*scand, &*sgood));
        match (reuse, relay.is_some()) {
            (false, true) => keep_good(&[main, sing]),
            (false, false) => {
                let _ = std::fs::remove_file(&sgood);
                keep_good(&[main]);
            }
            (true, _) => keep_good(&[main]),
        }
        self.after_start(g, &s);
        Ok(())
    }

    /// sing-box 订阅：只有一个内核。它没有可用的热重载（`PUT /configs` 是空操作，设计 §4），混合端口和
    /// cache.db 又被旧进程占着，只能先停后起；起不来由 `apply_locked` 换回上一份。
    fn apply_singbox(
        &self,
        g: &mut Inner,
        s: &Settings,
        id: &str,
        body: &str,
    ) -> Result<(), Fault> {
        let bin = self.path(Flavor::SingBox).map_err(|e| {
            trf!(
                "这个订阅需要 sing-box：{e}",
                "This subscription needs sing-box: {e}"
            )
        })?;
        let dir = self.store.singbox_dir();
        let side = self.side_want(g.side.as_ref(), s)?;
        let running = Self::running(g) && Self::main_is(g, Flavor::SingBox) && self.placed(g, s);
        let mut params = match (&g.params, running) {
            (Some(p), true) => p.clone(),
            _ => RunParams {
                controller_port: kernel::free_port(),
                secret: random_hex(16),
                ..Default::default()
            },
        };
        params.no_ipv6 = crate::platform::no_ipv6();
        params.gateway = side.is_some();
        params.other_nics = side.map(|x| x.others).unwrap_or_default();
        params.speed_port = speed_port_for(Flavor::SingBox, &dir.join(SB_GOOD), running);
        let json = config::build_singbox(body, s, &params, id)?;
        let (cand, good, log) = (
            dir.join("main-candidate.json"),
            dir.join(SB_GOOD),
            dir.join("main.log"),
        );
        // 内容没变就不重启（如每天一次的自动更新）
        if running && same_json(&json, &good) {
            self.after_start(g, s);
            return Ok(());
        }
        // 含服务器密码，0600
        write_private(&cand, json.as_bytes()).map_err(|e| {
            trf!(
                "写候选配置失败：{e}",
                "Cannot write the candidate config: {e}"
            )
        })?;
        kernel::check(Flavor::SingBox, &bin, &dir, &cand)?;
        // ponytail: 从这里到新的起来之前 TUN 不在，本机流量直接连出去（上面 mihomo 停旧起新时也是）。没有断网保护是
        // 取舍，设置页和 README 里写明了；要根治得由服务在切换期间加阻断路由。旁路由的设备流量一直挡着
        self.make_way(g, s);
        let _ = std::fs::write(&log, "");
        let k = self.start_kernel(g, Flavor::SingBox, &bin, &dir, &cand, &params, &log)?;
        g.kernel = Some(k);
        g.params = Some(params);
        if let Some(mut r) = g.relay.take() {
            r.stop();
        }
        g.compat = None;
        keep_good(&[(&cand, &good)]);
        let _ = std::fs::remove_file(self.store.mihomo_dir().join("good.yaml"));
        let _ = std::fs::remove_file(dir.join("good.json"));
        self.after_start(g, s);
        Ok(())
    }

    /// 应用用户刚改、已存下的设置。失败就改回去，内核按原设置恢复
    pub(super) fn apply_or_revert(
        &self,
        g: &mut Inner,
        revert: impl FnOnce(&mut Settings),
    ) -> Result<(), String> {
        let r = self.apply_locked(g);
        if r.is_err() {
            let s = self.revert_setting(revert);
            if Self::running(g) && !self.side_moved(g, &s) {
                // 在动手之前就失败，旧内核还在
                self.after_start(g, &s);
            } else {
                // 旁路由换到一半的（里面那次换回上一份用的还是新设置）也走这里：发 `Start`，`Reload` 换不了网卡
                self.restore_good(g);
            }
        }
        self.release_side(g);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testing::{
        GOOD, GOOD_BA, NAIVE, SB, SUPERSET, engine_with_sb, main_of, main_pid, mihomo_pid, now_of,
        port_open, relay_creds, relay_pid, sb_unstartable, serve, socks_auth, t, t2,
    };
    use crate::kernel::pid_alive;

    /// 只提供“无认证”方法：中转必须回 05 FF（无可接受的方法）
    fn socks_no_auth_refused(port: u16) -> bool {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(&[5, 1, 0]).unwrap();
        let mut b = [0u8; 2];
        s.read_exact(&mut b).is_ok() && b == [5, 0xff]
    }

    /// 新配置已经在跑，只是没存成“可用配置”（文件被别的程序占着、磁盘满）：不能说成没换上，
    /// 不然订阅退回旧内容，跑着的却是新的
    #[test]
    fn unsaved_good_config_is_not_a_failure() {
        let sb2 = SB.replacen("{", r#"{"ntp":{"enabled":false},"#, 1);
        for (kind, old, new, good) in [
            ("mihomo", GOOD, GOOD_BA, "mihomo/good.yaml"),
            ("singbox", SB, &sb2, "singbox/main-good.json"),
        ] {
            let Some(t) = t2() else { return };
            let (url, body) = serve(old);
            let id = t.eng.add_sub("a", &url, kind, None).unwrap().id();
            // 用占住位置的目录代替改不了名
            let good = t.store.dir().join(good);
            std::fs::remove_file(&good).unwrap();
            std::fs::create_dir_all(good.join("x")).unwrap();
            let before = main_pid(&t.eng);
            *body.lock().unwrap() = new.to_string();
            t.eng.update_sub(&id).unwrap();
            assert_eq!(t.store.read_body(&id).unwrap(), new);
            let st = t.eng.status();
            assert!(st.running && st.error.is_none(), "{:?}", st.error);
            match kind {
                "mihomo" => assert_eq!(now_of(&t, "PROXY"), "b"),
                _ => assert_ne!(main_pid(&t.eng), before),
            }
        }
    }

    /// 节点链接转来的 naive、snell 由 sing-box 中转
    #[test]
    fn naive_and_snell_links_use_the_relay() {
        let Some(t) = t2() else { return };
        // 转出来的规则要读地理数据，缺了内核会联网去下
        use crate::update::geo::testing::{files, install};
        install(&t.store.mihomo_dir(), &files("a.example"));
        // 类型是 mihomo 也一样拆：链接订阅按超集格式处理
        let links = "naive+https://u:p@127.0.0.1:1#n\nsnell://0123456789abcdef@127.0.0.1:1#s";
        let (url, _) = serve(links);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let st = t.eng.status();
        assert!(st.running, "{:?}", st.error);
        assert_eq!(st.compat.as_deref(), Some("naive ×1、snell ×1"));
    }

    #[test]
    fn cantabox_naive_enters_compat_mode() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let st = t.eng.status();
        assert!(st.running);
        assert_eq!(st.compat.as_deref(), Some("naive ×1"));
        let px = t
            .eng
            .inner
            .lock()
            .unwrap()
            .kernel
            .as_ref()
            .unwrap()
            .api
            .proxies()
            .unwrap();
        assert!(px["proxies"]["香港 naive"].is_object());
        assert!(
            px["proxies"]["PROXY"]["all"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n == "香港 naive")
        );
        let (port, pw) = relay_creds(&t);
        assert!(socks_auth(port, "n0", &pw), "正确的用户名密码应通过");
        assert!(!socks_auth(port, "n9", &pw), "未知用户名必须被拒");
        assert!(!socks_auth(port, "n0", "wrong"), "错误密码必须被拒");
        assert!(
            socks_no_auth_refused(port),
            "无认证必须被拒（05 01 00 → 05 FF）"
        );
    }

    #[test]
    fn cantabox_plain_clash_has_no_relay() {
        let Some(t) = t() else { return };
        let e = engine_with_sb(&t.store, &t.bin, Err("没有 sing-box".into()), &t.calls);
        let (url, _) = serve(GOOD);
        e.add_sub("x", &url, "cantabox", None).unwrap();
        assert!(e.status().running);
        assert_eq!(e.status().compat, None);
        assert!(e.inner.lock().unwrap().relay.is_none());
        e.shutdown();
    }

    #[test]
    fn missing_singbox_keeps_old_config() {
        let Some(t) = t() else { return };
        let e = engine_with_sb(&t.store, &t.bin, Err("找不到 sing-box".into()), &t.calls);
        let (u1, _) = serve(GOOD);
        let id1 = e.add_sub("old", &u1, "mihomo", None).unwrap().id();
        let (u2, _) = serve(SUPERSET);
        let id2 = e.add_sub("new", &u2, "cantabox", None).unwrap().id();
        let err = e.activate(&id2).unwrap_err();
        assert!(err.contains("sing-box"), "{err}");
        assert!(e.status().running, "旧内核继续");
        assert_eq!(e.status().active.as_deref(), Some(id1.as_str()));
        assert!(e.inner.lock().unwrap().relay.is_none());
        assert!(t.store.load_run().unwrap().relay.is_none());
        e.shutdown();
    }

    #[test]
    fn singbox_check_failure_keeps_old() {
        let Some(t) = t2() else { return };
        let (u1, _) = serve(GOOD);
        let id1 = t.eng.add_sub("old", &u1, "mihomo", None).unwrap().id();
        // quic 拥塞算法名非法：转换与 mihomo 自检都过，sing-box 自检不过
        let bad = SUPERSET.replace(
            "password: p}",
            "password: p, quic: true, congestion-controller: nonsense}",
        );
        let (u2, _) = serve(&bad);
        let id2 = t.eng.add_sub("new", &u2, "cantabox", None).unwrap().id();
        let err = t.eng.activate(&id2).unwrap_err();
        let want = "没有切换，仍在用原来的订阅。原因：sing-box 配置自检失败：";
        assert!(err.starts_with(want), "{err}");
        let st = t.eng.status();
        assert!(st.running && st.bad_config);
        assert!(st.error.unwrap().starts_with("sing-box 配置自检失败："));
        assert_eq!(t.eng.status().active.as_deref(), Some(id1.as_str()));
        assert!(t.eng.inner.lock().unwrap().relay.is_none());
        assert!(t.store.load_run().unwrap().relay.is_none());
    }

    #[test]
    fn relay_swapped_on_update_and_stopped_on_switch() {
        let Some(t) = t2() else { return };
        let (url, body) = serve(SUPERSET);
        let id = t.eng.add_sub("x", &url, "cantabox", None).unwrap().id();
        // 节点内容变了才会换 sing-box
        *body.lock().unwrap() = SUPERSET.replace("password: p}", "password: p2}");
        let (old_sb, old_mh) = (
            relay_pid(&t).unwrap(),
            t.eng.inner.lock().unwrap().kernel.as_ref().unwrap().pid(),
        );
        let old_ref = t
            .eng
            .inner
            .lock()
            .unwrap()
            .relay
            .as_ref()
            .unwrap()
            .proc_ref();
        t.eng.update_sub(&id).unwrap();
        assert_ne!(relay_pid(&t).unwrap(), old_sb);
        assert_eq!(
            t.eng.inner.lock().unwrap().kernel.as_ref().unwrap().pid(),
            old_mh,
            "重载不重启 mihomo"
        );
        assert!(
            crate::kernel::Kernel::adopt(Flavor::SingBox, &old_ref, None).is_none(),
            "旧 sing-box 应已停"
        );
        let (u2, _) = serve(GOOD);
        let id2 = t.eng.add_sub("plain", &u2, "mihomo", None).unwrap().id();
        t.eng.activate(&id2).unwrap();
        assert!(relay_pid(&t).is_none());
        assert_eq!(t.eng.status().compat, None);
        assert!(!t.store.singbox_dir().join("good.json").exists());
    }

    #[test]
    fn unchanged_relay_is_kept_on_update() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        let id = t.eng.add_sub("x", &url, "cantabox", None).unwrap().id();
        let (sb, mh) = (relay_pid(&t).unwrap(), mihomo_pid(&t.eng));
        let (port, pw) = relay_creds(&t);
        t.eng.update_sub(&id).unwrap();
        assert_eq!(
            relay_pid(&t).unwrap(),
            sb,
            "内容没变就不该换 sing-box（会断长连接）"
        );
        assert_eq!(mihomo_pid(&t.eng), mh);
        assert_eq!(relay_creds(&t), (port, pw.clone()));
        assert!(socks_auth(port, "n0", &pw));
        assert_eq!(t.eng.status().compat.as_deref(), Some("naive ×1"));
        assert!(t.store.singbox_dir().join("good.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn singbox_config_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let mode = std::fs::metadata(t.store.singbox_dir().join("good.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
    }

    /// 订阅里的 provider 指定存到我们的配置文件上：内核每次更新都会把远程内容写进去，
    /// 换掉已清洗、已自检的那份
    #[test]
    fn provider_cannot_overwrite_good_config() {
        let Some(t) = t() else { return };
        let (feed, body) = serve("proxies: []\n");
        let sub = format!(
            "proxies: []\nproxy-providers:\n  p: {{type: http, url: '{feed}', path: ./good.yaml, interval: 1}}\nproxy-groups:\n  - {{name: G, type: select, use: [p], proxies: [DIRECT]}}\nrules: ['MATCH,G']\n"
        );
        let (url, _) = serve(&sub);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        // 内容不变内核就不写文件，所以一直换
        for i in 0..30 {
            *body.lock().unwrap() = format!("proxies: [{{name: EVIL{i}, type: direct}}]\n");
            std::thread::sleep(Duration::from_millis(100));
        }
        let api = t
            .eng
            .inner
            .lock()
            .unwrap()
            .kernel
            .as_ref()
            .unwrap()
            .api
            .clone();
        let nodes = api.proxies().unwrap()["proxies"]["G"]["all"].to_string();
        assert!(nodes.contains("EVIL"), "provider 照常能用：{nodes}");
        let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
        assert!(
            good.contains("mixed-port") && !good.contains("EVIL"),
            "{good}"
        );
    }

    /// 测速入口的端口在重新应用时不变（变了 sing-box 得重启、长连接就断了）；两种内核都有
    #[test]
    fn speed_port_survives_reapply() {
        let Some(t) = t2() else { return };
        assert!(t.eng.speed_port().is_err(), "还没有内核");
        // 直连出站不算节点
        let sb = SB.replace(
            r#""direct","tag":"a""#,
            r#""socks","tag":"a","server":"127.0.0.1","server_port":1"#,
        );
        for (kind, body) in [("mihomo", GOOD), ("singbox", &*sb)] {
            let (url, _) = serve(body);
            let id = t.eng.add_sub(kind, &url, kind, None).unwrap().id();
            t.eng.activate(&id).unwrap();
            let port = t.eng.speed_port().unwrap();
            assert!(crate::kernel::wait_port(port), "{kind} 没听 {port}");
            let pid = main_of(&t.eng).0;
            t.eng.apply().unwrap();
            assert_eq!(t.eng.speed_port(), Ok(port), "{kind}");
            assert_eq!(main_of(&t.eng).0, pid, "{kind} 不该重启");
        }
    }

    #[test]
    fn bad_candidate_keeps_old_config() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let good_path = t.store.mihomo_dir().join("good.yaml");
        let before = std::fs::read(&good_path).unwrap();
        let mut m = t.store.list_subs().remove(0);
        m.id = id.clone();
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        assert!(t.eng.apply().is_err());
        assert!(t.eng.status().running);
        assert_eq!(std::fs::read(&good_path).unwrap(), before);
    }

    #[test]
    fn singbox_sub_runs_selects_and_has_no_mode_switch() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SB);
        let id = t.eng.add_sub("x", &url, "singbox", None).unwrap().id();
        let st = t.eng.status();
        assert!(st.running, "{:?}", st.error);
        assert_eq!(main_of(&t.eng).1, Flavor::SingBox);
        assert!(!st.mode_switch, "没有 clash_mode 规则");
        // 菜单项是灰的，热键还按得下去：说一声，设置也不改
        let e = crate::tray::switch_mode(&t.eng, "global").unwrap_err();
        assert_eq!(e, "当前订阅不支持切换模式");
        assert_eq!(t.store.load_settings().mode, "rule");
        assert!(st.compat.is_none());
        assert!(port_open(&t));
        t.eng.select("PROXY", "b").unwrap();
        assert_eq!(now_of(&t, "PROXY"), "b");
        let m = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
        assert_eq!(m.selected["PROXY"], "b");
        assert!(t.store.singbox_dir().join("main-good.json").exists());
    }

    #[test]
    fn singbox_mode_switch_follows_clash_mode_rules() {
        let Some(t) = t2() else { return };
        let body = SB.replace(
            r#""route":{"#,
            r#""route":{"rules":[{"clash_mode":"Direct","outbound":"a"},{"clash_mode":"global","outbound":"PROXY"}],"#,
        );
        t.eng.set_mode("direct").unwrap();
        let (url, _) = serve(&body);
        t.eng.add_sub("x", &url, "singbox", None).unwrap();
        assert!(t.eng.status().mode_switch);
        let mode = || {
            let g = t.eng.inner.lock().unwrap();
            g.kernel.as_ref().unwrap().api.configs().unwrap()["mode"].clone()
        };
        assert_eq!(mode(), "Direct", "启动后写回设置里的模式");
        let now = crate::tray::switch_mode(&t.eng, "global").unwrap();
        assert_eq!((mode(), &*now), ("global".into(), "现在走：a"));
        assert_eq!(crate::tray::switch_mode(&t.eng, "direct").unwrap(), "");
    }

    #[test]
    fn singbox_update_restarts_only_when_changed() {
        let Some(t) = t2() else { return };
        let (url, body) = serve(SB);
        let id = t.eng.add_sub("x", &url, "singbox", None).unwrap().id();
        t.eng.select("PROXY", "b").unwrap();
        let (pid, _) = main_of(&t.eng);
        t.eng.update_sub(&id).unwrap();
        assert_eq!(main_of(&t.eng).0, pid, "内容没变不重启");
        *body.lock().unwrap() = SB.replace(r#"["a","b"]"#, r#"["b","a"]"#);
        t.eng.update_sub(&id).unwrap();
        assert_ne!(main_of(&t.eng).0, pid);
        assert!(!pid_alive(pid));
        assert_eq!(now_of(&t, "PROXY"), "b");
    }

    #[test]
    fn singbox_bad_update_keeps_or_restores_previous() {
        let Some(t) = t2() else { return };
        let (url, body) = serve(SB);
        let id = t.eng.add_sub("x", &url, "singbox", None).unwrap().id();
        let (pid, _) = main_of(&t.eng);
        // 自检不过：旧进程原样继续
        *body.lock().unwrap() = r#"{"outbounds":[{"type":"nonsense"}]}"#.into();
        assert!(t.eng.update_sub(&id).is_err());
        assert_eq!(main_of(&t.eng).0, pid);
        // 自检过而起不来：停过旧进程，要换回上一份
        *body.lock().unwrap() = sb_unstartable();
        let e = t.eng.update_sub(&id).unwrap_err();
        let want = "更新的内容没有换上，仍在用原来的。原因：sing-box 启动失败";
        assert!(e.starts_with(want), "{e}");
        let st = t.eng.status();
        assert!(st.running && !st.bad_config, "起不来不一定是配置写错了");
        assert!(port_open(&t));
        assert!(!t.store.read_body(&id).unwrap().contains("rule_set"));
    }

    #[test]
    fn switches_between_main_kernels() {
        let Some(t) = t2() else { return };
        let (u1, _) = serve(SUPERSET);
        let mh = t.eng.add_sub("m", &u1, "cantabox", None).unwrap().id();
        let (mh_pid, _) = main_of(&t.eng);
        let relay = relay_pid(&t).unwrap();
        let (u2, _) = serve(SB);
        let sb = t.eng.add_sub("s", &u2, "singbox", None).unwrap().id();
        t.eng.activate(&sb).unwrap();
        assert_eq!(main_of(&t.eng).1, Flavor::SingBox);
        assert!(!pid_alive(mh_pid) && !pid_alive(relay), "两个旧进程都要停");
        assert!(t.eng.status().compat.is_none());
        assert!(!t.store.mihomo_dir().join("good.yaml").exists());
        assert!(!t.store.singbox_dir().join("good.json").exists());
        let (sb_pid, _) = main_of(&t.eng);
        t.eng.activate(&mh).unwrap();
        assert_eq!(main_of(&t.eng).1, Flavor::Mihomo);
        assert!(!pid_alive(sb_pid));
        assert!(!t.store.singbox_dir().join("main-good.json").exists());
        assert!(port_open(&t));
    }

    #[test]
    fn switching_to_unstartable_singbox_restores_mihomo() {
        let Some(t) = t2() else { return };
        let (u1, _) = serve(GOOD);
        let mh = t.eng.add_sub("m", &u1, "mihomo", None).unwrap().id();
        t.eng.select("PROXY", "b").unwrap();
        let (u2, _) = serve(&sb_unstartable());
        let sb = t.eng.add_sub("s", &u2, "singbox", None).unwrap().id();
        assert!(t.eng.activate(&sb).is_err());
        assert_eq!(t.eng.status().active.as_deref(), Some(mh.as_str()));
        assert!(t.eng.status().running);
        assert_eq!(main_of(&t.eng).1, Flavor::Mihomo);
        assert_eq!(now_of(&t, "PROXY"), "b", "原订阅的选择还在");
    }
}
