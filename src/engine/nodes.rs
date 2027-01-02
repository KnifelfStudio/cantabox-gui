//! 选节点、切模式、断开连接、自动测速。
use super::Engine;
use crate::kernel::groups::{Group, current_node, proxy_groups, set_of, testable};
use crate::kernel::{self, Api, Flavor, Kernel};
use crate::store::SubMeta;
use serde_json::Value;
use std::time::{Duration, Instant};

/// 全局模式走 GLOBAL 组，mihomo 缺省给它选 DIRECT，不管的话切到全局就成了全部直连：用户没给这份订阅手选过、
/// 或选的已经不在了，就让它跟着主策略组。看的是我们存的选择，不是内核现在的：它的缓存按组名记，几份订阅混在一起。
/// 问不到、选不上都算了，首页会说现在走的是直连。sing-box 的 GLOBAL 是合成的或订阅自己写的，缺省都不是直连，不管
pub(super) fn aim_global(k: &Kernel, sub: &SubMeta) {
    if k.flavor != Flavor::Mihomo {
        return;
    }
    let Ok(proxies) = k.api.proxies() else { return };
    let groups = proxy_groups(&proxies);
    // 只有能手动选时才在列表里：订阅可以自己写一个自动的
    let Some(global) = groups.iter().find(|g| g.name == "GLOBAL") else {
        return;
    };
    let picked = sub.selected.get("GLOBAL");
    if picked.is_some_and(|name| global.all.contains(name)) {
        return;
    }
    // mihomo 自带的第一个总是 DIRECT；不是就是订阅自己写的，第一个是它的缺省
    let default = global.all.first().filter(|name| *name != "DIRECT");
    // 主策略组：第一个手动组，一个都没有就第一个自动组
    let main = || {
        let others = groups.iter().filter(|g| g.name != "GLOBAL");
        others.min_by_key(|g| !g.manual).map(|g| &g.name)
    };
    if let Some(name) = default.or_else(main) {
        let _ = k.api.select("GLOBAL", name);
    }
}

/// 断开 `old(连接)` 为真的连接。断不开不算切换失败。要逐条发请求，调用时别拿着引擎锁
pub(super) fn close_conns(api: &kernel::Api, old: impl Fn(&Value) -> bool) -> Result<(), String> {
    let list = api.connections()?;
    for c in list["connections"].as_array().into_iter().flatten() {
        if let Some(id) = c["id"].as_str().filter(|_| old(c)) {
            let _ = api.close_connection(id);
        }
    }
    Ok(())
}

/// 一条连接的 `chains`：从节点到最外层的组
fn chains(c: &Value) -> Vec<&str> {
    let all = c["chains"].as_array().into_iter().flatten();
    all.filter_map(|n| n.as_str()).collect()
}

/// 是不是从兜底的 `MATCH,DIRECT`（`config::end_rules`）直连出去的 UDP。订阅自己的兜底就是直连时也认得上，
/// 断掉只是让它重新建一次
pub(super) fn leftover_direct(c: &Value) -> bool {
    c["metadata"]["network"] == "udp" && c["rule"] == "Match" && chains(c) == ["DIRECT"]
}

/// `chains` 里组的前一项就是建立连接时它选的那个。只看“经过这个组”的话，
/// 切换之后刚建的连接、又点了一次原来那个节点都会误断
fn left_behind(chains: &[&str], group: &str, now: &str) -> bool {
    chains.windows(2).any(|w| w[1] == group && w[0] != now)
}

impl Engine {
    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        if !["rule", "global", "direct"].contains(&mode) {
            return Err(trf!("未知模式：{mode}", "Unknown mode: {mode}"));
        }
        // 读-改-写设置都在引擎锁里（同 set_tun/activate）：锁外读到的旧副本会冲掉并发写的 `tun`，
        // 两个并发的 write_private 还共用 settings.json.tmp
        let api = {
            let g = self.g();
            let mut s = self.store.load_settings();
            let changed = s.mode != mode;
            s.mode = mode.to_string();
            self.store.save_settings(&s).map_err(|e| e.to_string())?;
            let Some(k) = &g.kernel else { return Ok(()) };
            // 先选好再切，反过来中间有一段是直连
            if mode == "global"
                && let Some(m) = s.active.as_deref().and_then(|id| self.find_sub(id))
            {
                aim_global(k, &m);
            }
            k.api.set_mode(mode)?;
            // 不认模式的 sing-box 订阅切了没效果，连接还走原来的路
            (changed && g.mode_switch && s.close_on_switch).then(|| k.api.clone())
        };
        if let Some(api) = api {
            let _ = close_conns(&api, |_| true);
        }
        Ok(())
    }

    /// 切换节点必须经托盘：mihomo 缓存按组名区分，多订阅会互相覆盖（设计 §7）。
    pub fn select(&self, group: &str, name: &str) -> Result<(), String> {
        let api = {
            let g = self.g();
            let kernel = g.kernel.as_ref();
            let api = kernel.ok_or(tr!("内核未运行", "The core is not running"))?;
            let api = api.api.clone();
            api.select(group, name)?;
            let s = self.store.load_settings();
            if let Some(mut m) = s.active.as_deref().and_then(|id| self.find_sub(id)) {
                m.selected.insert(group.to_string(), name.to_string());
                self.store.save_sub(&m, None).map_err(|e| e.to_string())?;
            }
            s.close_on_switch.then_some(api)
        };
        if let Some(api) = api {
            // 换了节点还走旧的要断（7a 设计 §1.3）
            let _ = close_conns(&api, |c| left_behind(&chains(c), group, name));
        }
        Ok(())
    }

    /// 断开全部连接，兼容模式下连中转的一起：主内核断开后，中转到服务器那一段要等对方先关，
    /// 对方不关就一直挂着（实测 90 秒还在）。先断主内核的，免得中转断了它又拨一次
    pub fn close_all(&self) -> Result<(), String> {
        let api = self
            .api()
            .ok_or(tr!("内核未运行", "The core is not running"))?;
        let relay = self.g().relay.as_ref().map(|r| r.api.clone());
        close_conns(&api, |_| true)?;
        relay.map_or(Ok(()), |relay| close_conns(&relay, |_| true))
    }

    /// 正在跑的主内核的控制接口。每次重启端口和密钥都会变，别存着
    pub fn api(&self) -> Option<Api> {
        let mut g = self.g();
        let running = Self::running(&mut g);
        g.kernel.as_ref().filter(|_| running).map(|k| k.api.clone())
    }

    /// 全部策略组和现在走的节点，托盘的菜单与悬停提示用（5b 设计 §3、7d 设计 §4）。内核没跑返回空
    pub fn groups(&self, mode: &str) -> (Vec<Group>, Option<String>) {
        // 请求在锁外发
        let Some(proxies) = self.api().and_then(|a| a.proxies().ok()) else {
            return (vec![], None);
        };
        let node = current_node(&proxies, mode).map(|(_, node)| node);
        (proxy_groups(&proxies), node)
    }

    /// 设置了间隔就定时给正在用的节点测一次速，结果进内核历史，窗口从那里读（7a 设计 §1.5）。
    /// 托盘在 `update_due` 的那个线程里调，最多等一次测速超时
    pub fn auto_test(&self) {
        let s = self.store.load_settings();
        let every = Duration::from_secs(60 * u64::from(s.auto_test_min));
        let (api, mode_switch) = {
            let mut g = self.g();
            if every.is_zero()
                || g.tested_at.is_some_and(|t| t.elapsed() < every)
                || !Self::running(&mut g)
            {
                return;
            }
            g.tested_at = Some(Instant::now());
            let Some(k) = &g.kernel else { return };
            (k.api.clone(), g.mode_switch)
        };
        let Ok(nodes) = api.nodes() else { return };
        let mode = if mode_switch { &s.mode } else { "rule" };
        let Some((_, node)) = current_node(&nodes.proxies, mode) else {
            return;
        };
        let proxy = &nodes.proxies["proxies"][node.as_str()];
        if testable(proxy) {
            let url = kernel::test_url(&s.test_url);
            let _ = api.node_delay(set_of(proxy), &node, &url, kernel::TEST_TIMEOUT_MS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testing::{GOOD, GOOD_BA, SB, mihomo_pid, now_of, serve, t, t2};
    #[cfg(unix)]
    use crate::engine::testing::{main_in_service, t_svc, tun_setting};
    use crate::kernel::{free_port, kill9};
    use crate::store::PortKind;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream, UdpSocket};

    #[test]
    fn same_group_selection_isolated() {
        let Some(t) = t() else { return };
        let (u1, _) = serve(GOOD);
        let (u2, _) = serve(GOOD_BA);
        let s1 = t.eng.add_sub("one", &u1, "mihomo", None).unwrap().id();
        t.eng.select("PROXY", "b").unwrap();
        let s2 = t.eng.add_sub("two", &u2, "mihomo", None).unwrap().id();
        t.eng.activate(&s2).unwrap();
        assert_eq!(now_of(&t, "PROXY"), "b", "订阅二默认第一项是 b");
        t.eng.select("PROXY", "a").unwrap();
        t.eng.activate(&s1).unwrap();
        assert_eq!(now_of(&t, "PROXY"), "b");
        t.eng.activate(&s2).unwrap();
        assert_eq!(now_of(&t, "PROXY"), "a");
    }

    /// 切换之后，还走着旧节点的连接要断；没受影响的不能动（7a 设计 §1.3）
    #[test]
    fn switching_closes_connections_left_behind() {
        use std::io::{Read, Write};
        let Some(t) = t() else { return };
        // 收下连接就挂着
        let web = TcpListener::bind("127.0.0.1:0").unwrap();
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let [p, o] = [&web, &other].map(|l| l.local_addr().unwrap().port());
        for l in [web, other] {
            std::thread::spawn(move || l.incoming().collect::<Vec<_>>());
        }
        let (url, _) = serve(&format!(
            "proxies:\n  - {{name: a, type: direct}}\n  - {{name: b, type: direct}}\n\
             proxy-groups:\n  - {{name: PROXY, type: select, proxies: [a, b]}}\n\
             \x20 - {{name: OTHER, type: select, proxies: [a, b]}}\n\
             rules: ['DST-PORT,{o},OTHER', 'MATCH,PROXY']\n"
        ));
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let mixed = t.store.load_settings().mixed_port;
        assert!(crate::kernel::wait_port(mixed));
        let api = t.eng.g().kernel.as_ref().unwrap().api.clone();
        // 连接表里每条最外层的组
        let alive = || {
            let v = api.connections().unwrap();
            let conns = v["connections"].as_array().cloned().unwrap_or_default();
            let group = |c: &serde_json::Value| c["chains"][1].as_str().unwrap().to_string();
            let mut all: Vec<String> = conns.iter().map(group).collect();
            all.sort();
            all
        };
        let mut held = vec![];
        let mut open = |port: u16| {
            let before = alive().len();
            let mut c = std::net::TcpStream::connect(("127.0.0.1", mixed)).unwrap();
            write!(c, "CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").unwrap();
            assert!(c.read(&mut [0; 256]).unwrap() > 0);
            held.push(c);
            // 内核先回 200 再去连，等它进连接表
            assert!(
                (0..100).any(|_| {
                    std::thread::sleep(Duration::from_millis(20));
                    alive().len() > before
                }),
                "连接没建起来"
            );
        };

        open(p);
        open(o);
        t.eng.set_close_on_switch(false).unwrap();
        t.eng.select("PROXY", "b").unwrap();
        t.eng.set_mode("global").unwrap();
        t.eng.set_mode("rule").unwrap();
        assert_eq!(alive(), ["OTHER", "PROXY"], "设置关着就都留着");

        t.eng.set_close_on_switch(true).unwrap();
        t.eng.select("PROXY", "b").unwrap();
        assert_eq!(alive(), ["OTHER"], "走 a 的那条断开，别的组不动");
        open(p);
        t.eng.select("PROXY", "b").unwrap();
        assert_eq!(alive(), ["OTHER", "PROXY"], "已经走 b 的不断");

        t.eng.set_mode("rule").unwrap();
        assert_eq!(alive().len(), 2, "模式没变");
        t.eng.set_mode("global").unwrap();
        assert!(alive().is_empty(), "{:?}", alive());
    }

    /// 改掉“直连”时要断的只有从兜底直连出去的 UDP
    #[test]
    fn only_udp_from_the_last_rule_counts_as_left_direct() {
        for (network, rule, chains, cut) in [
            ("udp", "Match", &["DIRECT"][..], true),
            ("tcp", "Match", &["DIRECT"], false),
            // 用户自己的规则要直连的
            ("udp", "IPCIDR", &["DIRECT"], false),
            ("udp", "Match", &["a", "PROXY"], false),
            // 兜底指向的组里手选了直连
            ("udp", "Match", &["DIRECT", "PROXY"], false),
        ] {
            let c = serde_json::json!(
                {"metadata": {"network": network}, "rule": rule, "chains": chains}
            );
            assert_eq!(leftover_direct(&c), cut, "{c}");
        }
    }

    /// mihomo 的 GLOBAL 缺省选 DIRECT，切到全局就成了全部直连：没手选过的跟着第一个手动组
    #[test]
    fn global_mode_follows_the_main_group_unless_picked() {
        let Some(t) = t() else { return };
        let full = GOOD.replace(
            "rules:",
            "  - {name: 二组, type: select, proxies: [b]}\nrules:",
        );
        let (url, body) = serve(&full);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let global = || now_of(&t, "GLOBAL");
        t.eng.set_mode("rule").unwrap();
        assert_eq!(global(), "DIRECT", "用不着就不动它");
        t.eng.set_mode("global").unwrap();
        assert_eq!(global(), "PROXY");
        assert!(
            t.eng.find_sub(&id).unwrap().selected.is_empty(),
            "不是用户选的，不能记成用户选的"
        );

        t.eng.select("GLOBAL", "DIRECT").unwrap();
        t.eng.set_mode("rule").unwrap();
        t.eng.set_mode("global").unwrap();
        assert_eq!(global(), "DIRECT", "手选的直连照用户的");

        t.eng.select("GLOBAL", "b").unwrap();
        t.eng.set_mode("rule").unwrap();
        *body.lock().unwrap() = GOOD
            .replace("  - {name: b, type: direct}\n", "")
            .replace("[a, b]", "[a]");
        t.eng.update_sub(&id).unwrap();
        t.eng.set_mode("global").unwrap();
        assert_eq!(global(), "PROXY", "手选的节点没了");
    }

    /// 内核刚起来、换订阅、更新订阅之后也一样。mihomo 自己的缓存按组名记，几份订阅混在一起，不能靠它
    #[test]
    fn global_mode_follows_the_main_group_after_a_start() {
        let Some(t) = t() else { return };
        t.eng.set_mode("global").unwrap();
        let (url, body) = serve(GOOD);
        let a = t.eng.add_sub("a", &url, "mihomo", None).unwrap().id();
        assert_eq!(now_of(&t, "GLOBAL"), "PROXY", "头一次起来");

        t.eng.select("GLOBAL", "DIRECT").unwrap();
        let (url, _) = serve(&GOOD.replace("PROXY", "节点"));
        let b = t.eng.add_sub("b", &url, "mihomo", None).unwrap().id();
        t.eng.activate(&b).unwrap();
        assert_eq!(now_of(&t, "GLOBAL"), "节点", "上一份手选的直连不带过来");
        t.eng.activate(&a).unwrap();
        assert_eq!(now_of(&t, "GLOBAL"), "DIRECT", "换回来还是手选的");

        t.eng.select("GLOBAL", "b").unwrap();
        *body.lock().unwrap() = GOOD
            .replace("  - {name: b, type: direct}\n", "")
            .replace("[a, b]", "[a]");
        t.eng.update_sub(&a).unwrap();
        assert_eq!(now_of(&t, "GLOBAL"), "PROXY", "手选的节点没了");

        t.eng.shutdown();
        let cache = t.store.mihomo_dir().join("cache.db");
        std::fs::remove_file(cache).unwrap();
        t.eng.start().unwrap();
        assert_eq!(now_of(&t, "GLOBAL"), "PROXY", "停了再起");
    }

    /// 订阅自己写了 `GLOBAL` 组的照它的缺省；一个手动组都没有的跟第一个自动组
    #[test]
    fn global_mode_default_depends_on_the_groups() {
        let Some(t) = t() else { return };
        t.eng.set_mode("global").unwrap();
        let (url, body) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let auto = |name: &str| {
            format!(
                "  - {{name: {name}, type: url-test, proxies: [a], url: \"http://127.0.0.1:9/\", interval: 3600}}\n"
            )
        };
        let two = auto("AUTO") + "  - {name: P, type: select, proxies: [a]}\n";
        let own =
            |list: &str| format!("{two}  - {{name: GLOBAL, type: select, proxies: [{list}]}}\n");
        for (groups, want) in [
            (two.clone(), "P"),
            (own("AUTO, P, a"), "AUTO"),
            (own("a, P"), "a"),
            // 自己写的缺省也是直连：和没写一样
            (own("DIRECT, AUTO, P"), "P"),
            (auto("AUTO") + &auto("B"), "AUTO"),
        ] {
            *body.lock().unwrap() = format!(
                "proxies:\n  - {{name: a, type: direct}}\nproxy-groups:\n{groups}rules: ['MATCH,a']\n"
            );
            t.eng.update_sub(&id).unwrap();
            assert_eq!(now_of(&t, "GLOBAL"), want, "{groups}");
        }
    }

    /// sing-box 订阅自己写的 `GLOBAL` 不归我们管：它没有缺省直连这回事
    #[test]
    fn global_mode_leaves_a_singbox_global_alone() {
        let Some(t) = t2() else { return };
        let body = SB
            .replace(
                r#"{"outbounds":["#,
                r#"{"outbounds":[
                {"type":"selector","tag":"GLOBAL","outbounds":["a","PROXY","b"],"default":"b"},"#,
            )
            .replace(
                r#""route":{"#,
                r#""route":{"rules":[{"clash_mode":"global","outbound":"GLOBAL"}],"#,
            );
        let (url, _) = serve(&body);
        t.eng.add_sub("x", &url, "singbox", None).unwrap();
        t.eng.set_mode("global").unwrap();
        assert_eq!(now_of(&t, "GLOBAL"), "b", "切模式");
        t.eng.shutdown();
        t.eng.start().unwrap();
        assert_eq!(now_of(&t, "GLOBAL"), "b", "重新起来");
    }

    /// 先选好再切，反过来中间有一段是直连；问不到、选不上也不耽误切模式
    #[test]
    fn set_mode_aims_global_first() {
        const PROXIES: &str = r#"{"proxies":{"P":{"type":"Selector","now":"a","all":["a"]},
            "GLOBAL":{"type":"Selector","now":"DIRECT","all":["DIRECT","a","P"]}}}"#;
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let (get, put, patch) = ("GET /proxies ", "PUT /proxies/GLOBAL ", "PATCH /configs ");
        for (mode, replies, want) in [
            (
                "global",
                vec![(200, PROXIES), (204, ""), (204, "")],
                vec![get, put, patch],
            ),
            (
                "global",
                vec![(200, PROXIES), (400, ""), (204, "")],
                vec![get, put, patch],
            ),
            ("global", vec![(500, ""), (204, "")], vec![get, patch]),
            ("rule", vec![(204, "")], vec![patch]),
        ] {
            let (api, seen) = crate::kernel::tests::fake_api(replies);
            t.eng.g().kernel.as_mut().unwrap().api = api;
            t.eng.set_mode(mode).unwrap();
            let seen: Vec<String> = seen.try_iter().collect();
            assert_eq!(seen.len(), want.len(), "{seen:?}");
            for (line, want) in seen.iter().zip(want) {
                assert!(line.starts_with(want), "{seen:?}");
            }
        }
    }

    /// 经混合端口发一个去本机 `to` 端口的 SOCKS5 请求（1 是 CONNECT，3 是 UDP ASSOCIATE），
    /// 返回控制连接和应答里的端口
    fn socks(mixed: u16, cmd: u8, to: u16) -> (TcpStream, u16) {
        assert!(crate::kernel::wait_port(mixed));
        let mut c = TcpStream::connect(("127.0.0.1", mixed)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let [hi, lo] = to.to_be_bytes();
        c.write_all(&[5, 1, 0]).unwrap();
        c.read_exact(&mut [0; 2]).unwrap();
        c.write_all(&[5, cmd, 0, 1, 127, 0, 0, 1, hi, lo]).unwrap();
        let mut r = [0; 10];
        c.read_exact(&mut r).unwrap();
        assert_eq!(r[1], 0, "{r:?}");
        (c, u16::from_be_bytes([r[8], r[9]]))
    }

    /// 交给 UDP ASSOCIATE 那个端口的包：去本机 `to` 端口，内容一个字节
    fn datagram(to: u16, body: u8) -> [u8; 11] {
        let [hi, lo] = to.to_be_bytes();
        [0, 0, 0, 1, 127, 0, 0, 1, hi, lo, body]
    }

    /// 经混合端口开一条 TCP、一条 UDP，都挂着。返回的东西丢掉连接就断
    fn hold_both(mixed: u16, to: u16) -> (TcpStream, TcpStream, UdpSocket) {
        let (tcp, _) = socks(mixed, 1, to);
        let (assoc, port) = socks(mixed, 3, to);
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.send_to(&datagram(to, b'x'), ("127.0.0.1", port))
            .unwrap();
        (tcp, assoc, udp)
    }

    /// 从“直连”改回别的：热重载不碰已经建好的会话，不断掉的话真实 IP 还在往外走
    #[test]
    fn udp_already_going_direct_is_cut_when_the_choice_changes() {
        let Some(t) = t() else { return };
        let target = UdpSocket::bind("127.0.0.1:0").unwrap();
        let wait = Some(Duration::from_millis(100));
        target.set_read_timeout(wait).unwrap();
        let to = target.local_addr().unwrap().port();
        // http 节点不收 UDP：这类流量落到末尾那条兜底上
        let (url, _) = serve(
            "proxies:\n  - {name: h, type: http, server: 127.0.0.1, port: 1}\n\
             proxy-groups:\n  - {name: PROXY, type: select, proxies: [h]}\nrules: ['MATCH,PROXY']\n",
        );
        t.eng.set_leftover_udp("direct").unwrap();
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        // 和切节点时断不断旧连接没关系：那是偏好，这里是防泄漏
        t.eng.set_close_on_switch(false).unwrap();
        let (_assoc, port) = socks(t.store.load_settings().mixed_port, 3, to);
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        // 一直从同一个本机端口发，看目标收不收得到这一轮的包
        let reaches = |body: u8| {
            (0..10).any(|_| {
                udp.send_to(&datagram(to, body), ("127.0.0.1", port))
                    .unwrap();
                let mut got = [0; 16];
                std::iter::from_fn(|| target.recv(&mut got).ok().map(|n| got[..n].to_vec()))
                    .any(|p| p == [body])
            })
        };
        assert!(reaches(b'1'), "选了直连却没出去");
        t.eng.set_leftover_udp("reject").unwrap();
        assert!(!reaches(b'2'), "改成拦截后还在直连");
    }

    /// 连接表里每条是 tcp 还是 udp，等到和 `want` 一样
    fn expect_conns(api: &Api, want: &[&str], what: &str) {
        let mut now = Vec::new();
        for _ in 0..150 {
            let v = api.connections().unwrap();
            let all = v["connections"].as_array().cloned().unwrap_or_default();
            now = all
                .iter()
                .map(|c| c["metadata"]["network"].as_str().unwrap().to_string())
                .collect();
            now.sort();
            if now == want {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("{what}：{now:?}，应为 {want:?}");
    }

    /// 断开全部：两个内核、TCP 与 UDP，兼容模式下中转里的也要断
    #[test]
    fn close_all_closes_every_connection() {
        let Some(t) = t2() else { return };
        assert!(t.eng.close_all().is_err(), "内核没跑");
        // 收下就挂着；既当目标网站，又当中转节点的服务器
        let web = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = web.local_addr().unwrap().port();
        std::thread::spawn(move || web.incoming().collect::<Vec<_>>());
        let snell = format!(
            "cantabox: 1\nproxies: [{{name: s, type: snell, server: 127.0.0.1, port: {port}, psk: p, userkey: u, version: 4, udp: true}}]\n\
             proxy-groups: [{{name: PROXY, type: select, proxies: [s]}}]\nrules: ['MATCH,PROXY']\n"
        );
        for (kind, body) in [("mihomo", GOOD), ("singbox", SB), ("cantabox", &snell)] {
            let (url, _) = serve(body);
            let id = t.eng.add_sub(kind, &url, kind, None).unwrap().id();
            t.eng.activate(&id).unwrap();
            let _held = hold_both(t.store.load_settings().mixed_port, port);
            let api = t.eng.api().unwrap();
            let relay = t.eng.g().relay.as_ref().map(|r| r.api.clone());
            assert_eq!(relay.is_some(), kind == "cantabox");
            for api in [Some(&api), relay.as_ref()].into_iter().flatten() {
                expect_conns(api, &["tcp", "udp"], kind);
            }
            t.eng.close_all().unwrap();
            for api in [Some(&api), relay.as_ref()].into_iter().flatten() {
                expect_conns(api, &[], kind);
            }
        }
    }

    /// 开着 TUN 时控制接口经过滤代理：断开全部、网速、内核内存都得在放行清单里
    #[cfg(unix)]
    #[test]
    fn tray_requests_pass_the_guard() {
        use std::io::BufRead;
        let Some(t) = t_svc() else { return };
        tun_setting(&t, true);
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert!(main_in_service(&t.eng));
        let web = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = web.local_addr().unwrap().port();
        std::thread::spawn(move || web.incoming().collect::<Vec<_>>());
        let _held = hold_both(t.store.load_settings().mixed_port, port);
        let api = t.eng.api().unwrap();
        expect_conns(&api, &["tcp", "udp"], "服务里的");
        t.eng.close_all().unwrap();
        expect_conns(&api, &[], "服务里的");
        let line = api.traffic().unwrap().lines().next().unwrap().unwrap();
        assert!(crate::ui::traffic::parse(&line).is_some(), "{line}");
        let line = api.memory().unwrap().lines().nth(1).unwrap().unwrap();
        assert!(crate::ui::live::memory(&line).is_some(), "{line}");
        assert!(!t.eng.groups("rule").0.is_empty());
    }

    /// 定时测的是正在用的那个节点，结果进内核历史，窗口从那里读（7a 设计 §1.5）
    #[test]
    fn auto_test_tests_the_node_in_use() {
        let Some(t) = t() else { return };
        // 节点集里的节点走另一个接口；连不上也会在历史里记一笔，正好数测了几次
        let (url, _) = serve(
            "proxy-providers:\n  S: {type: inline, payload: [{name: a, type: socks5, server: 127.0.0.1, port: 1}, {name: b, type: socks5, server: 127.0.0.1, port: 1}]}\n\
             proxy-groups:\n  - {name: PROXY, type: select, use: [S]}\nrules: ['MATCH,PROXY']\n",
        );
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.select("PROXY", "b").unwrap();
        let api = t.eng.g().kernel.as_ref().unwrap().api.clone();
        let tests = || {
            let nodes = api.nodes().unwrap().proxies;
            ["a", "b"].map(|n| nodes["proxies"][n]["history"].as_array().unwrap().len())
        };
        t.eng.auto_test();
        assert_eq!(tests(), [0, 0], "缺省是关的");
        t.eng.set_auto_test(5).unwrap();
        t.eng.auto_test();
        assert_eq!(tests(), [0, 1]);
        t.eng.auto_test();
        assert_eq!(tests(), [0, 1], "没到五分钟");
        let again = || {
            t.eng.g().tested_at = None;
            t.eng.auto_test();
        };
        again();
        assert_eq!(tests(), [0, 2]);
        t.eng.set_mode("direct").unwrap();
        again();
        assert_eq!(tests(), [0, 2], "直连没有节点可测");
    }

    /// 托盘节点菜单的数据：自动组也列出来（issue 5），内核没起就没有
    #[test]
    fn groups_lists_auto_groups_too() {
        let Some(t) = t() else { return };
        assert_eq!(t.eng.groups("rule"), (vec![], None));
        let (url, _) = serve(
            "proxies:\n  - {name: a, type: direct}\n  - {name: b, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a, b]}\n  - {name: AUTO, type: url-test, proxies: [a], url: \"http://127.0.0.1:9/\", interval: 3600}\nrules:\n  - MATCH,PROXY\n",
        );
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let now = |name: &str| {
            let (groups, _) = t.eng.groups("rule");
            groups.into_iter().find(|g| g.name == name).map(|g| g.now)
        };
        let node = |mode: &str| t.eng.groups(mode).1;
        assert_eq!(now("PROXY").as_deref(), Some("a"));
        assert_eq!(now("AUTO").as_deref(), Some("a"));
        t.eng.select("PROXY", "b").unwrap();
        assert_eq!(now("PROXY").as_deref(), Some("b"));
        // 悬停提示里的当前节点
        assert_eq!(node("rule").as_deref(), Some("b"));
        assert_eq!(node("direct").as_deref(), Some("直连"));
    }

    /// 网速靠它接上新起来的内核：端口和密钥每次都变
    #[test]
    fn api_follows_the_kernel() {
        let Some(t) = t() else { return };
        assert!(t.eng.api().is_none(), "没起");
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let first = t.eng.api().unwrap();
        assert!(first.alive());
        t.eng.set_port(PortKind::Mixed, free_port()).unwrap();
        let second = t.eng.api().unwrap();
        assert!(second.alive() && !first.alive());
        kill9(mihomo_pid(&t.eng));
        assert!(
            (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(20));
                t.eng.api().is_none()
            }),
            "内核没了还给旧接口"
        );
    }
}
