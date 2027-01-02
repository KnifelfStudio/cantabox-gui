//! 引擎各模块的单测共用的：假订阅服务、起真内核的引擎、读内核状态。
#[cfg(unix)]
use super::SideDirs;
use super::{Added, Engine, ProxyCtl, ServiceCfg};
use crate::kernel::{Flavor, free_port};
#[cfg(unix)]
use crate::service::{self, gateway};
use crate::store::{PortKind, Settings, Store};
use std::io::{Read, Write};
#[cfg(unix)]
use std::net::Ipv4Addr;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const GOOD: &str = "proxies:\n  - {name: a, type: direct}\n  - {name: b, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a, b]}\nrules:\n  - MATCH,PROXY\n";
pub(super) const GOOD_BA: &str = "proxies:\n  - {name: a, type: direct}\n  - {name: b, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [b, a]}\nrules:\n  - MATCH,PROXY\n";
pub(super) const NAIVE: &str = "proxies:\n  - {name: n, type: naive}\n";

fn test_bin() -> Option<PathBuf> {
    let p = std::env::var_os("CANTABOX_MIHOMO")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/mihomo")
        });
    if p.exists() {
        Some(p)
    } else {
        eprintln!("跳过：找不到 mihomo");
        None
    }
}

impl Added {
    /// 加成了的那份的编号
    pub(super) fn id(self) -> String {
        match self {
            Added::New(id) => id,
            exists => panic!("{exists:?}"),
        }
    }
}

/// 本地假订阅服务：内容可随时替换
pub(crate) fn serve(body: &str) -> (String, Arc<Mutex<String>>) {
    serve_hooked(body, || {})
}

/// 每个请求收到之后、应答之前调一次 `hook`
pub(super) fn serve_hooked(
    body: &str,
    hook: impl Fn() + Clone + Send + 'static,
) -> (String, Arc<Mutex<String>>) {
    let body = Arc::new(Mutex::new(body.to_string()));
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/sub", l.local_addr().unwrap().port());
    let b = body.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let (mut c, b, hook) = (c.unwrap(), b.clone(), hook.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf);
                hook();
                let body = b.lock().unwrap().clone();
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (url, body)
}

pub(super) type Calls = Arc<Mutex<Vec<(u16, bool)>>>;

pub(crate) struct T {
    _d: tempfile::TempDir,
    pub(crate) store: Store,
    pub(crate) eng: Arc<Engine>,
    pub(super) calls: Calls,
    pub(super) bin: PathBuf,
}
impl Drop for T {
    fn drop(&mut self) {
        self.eng.shutdown();
    }
}

pub(super) fn test_singbox() -> Option<PathBuf> {
    let p = std::env::var_os("CANTABOX_SINGBOX")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/sing-box")
        });
    p.exists().then_some(p)
}

pub(super) fn engine_on(store: &Store, bin: &Path, calls: &Calls) -> Arc<Engine> {
    engine_with_sb(
        store,
        bin,
        test_singbox().ok_or_else(|| "测试里没有 sing-box".to_string()),
        calls,
    )
}

/// 不开 TUN 的测试：套接字指向不存在的文件（= 服务未安装）
pub(super) fn engine_with_sb(
    store: &Store,
    bin: &Path,
    sb: Result<PathBuf, String>,
    calls: &Calls,
) -> Arc<Engine> {
    let socket = store.dir().join("no-service.sock");
    engine_at(store, bin, sb, calls, ServiceCfg::noop(socket))
}

pub(super) fn engine_at(
    store: &Store,
    bin: &Path,
    sb: Result<PathBuf, String>,
    calls: &Calls,
    svc: ServiceCfg,
) -> Arc<Engine> {
    let c = calls.clone();
    Engine::with(
        store.clone(),
        Ok(bin.to_path_buf()),
        sb,
        ProxyCtl::fake(move |p, on| {
            c.lock().unwrap().push((p, on));
            Ok(())
        }),
        svc,
    )
}

pub(crate) fn t() -> Option<T> {
    let bin = test_bin()?;
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path().to_path_buf()).unwrap();
    store
        .save_settings(&Settings {
            mixed_port: free_port(),
            ..Default::default()
        })
        .unwrap();
    let calls: Calls = Default::default();
    let eng = engine_on(&store, &bin, &calls);
    Some(T {
        _d: d,
        store,
        eng,
        calls,
        bin,
    })
}

pub(super) fn now_of(t: &T, group: &str) -> String {
    let g = t.eng.inner.lock().unwrap();
    g.kernel.as_ref().unwrap().api.proxies().unwrap()["proxies"][group]["now"]
        .as_str()
        .unwrap()
        .to_string()
}

pub(super) const SUPERSET: &str = "cantabox: 1\nproxies:\n  - {name: 香港 naive, type: naive, server: 127.0.0.1, port: 1, username: u, password: p}\n  - {name: d, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [香港 naive, d]}\nrules:\n  - MATCH,PROXY\n";

/// 需要两个内核的测试：任一找不到就跳过
pub(super) fn t2() -> Option<T> {
    test_singbox()?;
    t()
}

/// 手写 SOCKS5 用户名密码握手：只验证鉴权，不发起连接
pub(super) fn socks_auth(port: u16, user: &str, pass: &str) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s.write_all(&[5, 1, 2]).unwrap();
    let mut b = [0u8; 2];
    if s.read_exact(&mut b).is_err() || b != [5, 2] {
        return false;
    }
    let mut m = vec![1, user.len() as u8];
    m.extend(user.as_bytes());
    m.push(pass.len() as u8);
    m.extend(pass.as_bytes());
    s.write_all(&m).unwrap();
    let mut r = [0u8; 2];
    s.read_exact(&mut r).is_ok() && r == [1, 0]
}

/// 从 good.json 读出中转的端口与密码
pub(super) fn relay_creds(t: &T) -> (u16, String) {
    let v: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(t.store.singbox_dir().join("good.json")).unwrap(),
    )
    .unwrap();
    (
        v["inbounds"][0]["listen_port"].as_u64().unwrap() as u16,
        v["inbounds"][0]["users"][0]["password"]
            .as_str()
            .unwrap()
            .to_string(),
    )
}

pub(super) fn relay_pid(t: &T) -> Option<u32> {
    t.eng.inner.lock().unwrap().relay.as_ref().map(|k| k.pid())
}

/// 内核里现在的规则，一条一个 `条件>去向`。我们自己接在最后的那条拒绝（`config::end_rules`）不算
pub(super) fn rules_of(e: &Engine) -> Vec<String> {
    let g = e.inner.lock().unwrap();
    let v = g.kernel.as_ref().unwrap().api.rules().unwrap();
    let text = |v: &serde_json::Value| v.as_str().unwrap().to_string();
    let rules = v["rules"].as_array().unwrap().iter();
    let mut rules: Vec<String> = rules
        .map(|r| format!("{}>{}", text(&r["payload"]), text(&r["proxy"])))
        .collect();
    assert_eq!(rules.pop().as_deref(), Some(">REJECT"));
    rules
}

/// 取走要发的通知，标题和正文拼成一句
pub(super) fn told(e: &Engine) -> Vec<String> {
    let alerts = e.take_alerts().into_iter();
    alerts.map(|(t, b)| format!("{t}：{b}")).collect()
}

pub(super) fn mihomo_pid(e: &Engine) -> u32 {
    e.inner.lock().unwrap().kernel.as_ref().unwrap().pid()
}

/// 不起内核的引擎：已经有当前订阅（不存在的那份），加了新的也不用启动
pub(super) fn idle() -> (tempfile::TempDir, Store, Arc<Engine>) {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path().to_path_buf()).unwrap();
    let settings = Settings {
        active: Some("other".into()),
        ..Default::default()
    };
    store.save_settings(&settings).unwrap();
    let eng = engine_on(&store, Path::new("/nonexistent"), &Default::default());
    (d, store, eng)
}

pub(super) const SB: &str = r#"{"outbounds":[
    {"type":"selector","tag":"PROXY","outbounds":["a","b"]},
    {"type":"direct","tag":"a"},{"type":"direct","tag":"b"}],
    "route":{"final":"PROXY"}}"#;

pub(super) fn main_of(e: &Engine) -> (u32, Flavor) {
    let g = e.inner.lock().unwrap();
    let k = g.kernel.as_ref().unwrap();
    (k.pid(), k.flavor)
}

pub(super) fn port_open(t: &T) -> bool {
    crate::kernel::wait_port(t.store.load_settings().mixed_port)
}

/// check 通过但启动失败（规则集下载不到）：换回上一份
pub(super) fn sb_unstartable() -> String {
    SB.replace(
        r#""route":{"#,
        r#""route":{"rule_set":[{"type":"remote","tag":"r","format":"binary","url":"http://127.0.0.1:1/r.srs"}],"rules":[{"rule_set":"r","outbound":"a"}],"#,
    )
}

/// 测试中途失败也不留下服务里的孤儿内核
#[cfg(unix)]
pub(super) struct StopSvc(pub(super) PathBuf);
#[cfg(unix)]
impl Drop for StopSvc {
    fn drop(&mut self) {
        let _ = service::call(&self.0, &service::Req::Stop);
    }
}

/// 引擎指向临时 TUN 服务（普通用户身份、`no_tun`）。字段按声明顺序析构：
/// 先 `T` 的 shutdown，再兜底 Stop，最后删服务目录
#[cfg(unix)]
pub(super) struct TS {
    pub(super) t: T,
    pub(super) socket: PathBuf,
    _stop: StopSvc,
    _svc: tempfile::TempDir,
}
#[cfg(unix)]
impl std::ops::Deref for TS {
    type Target = T;
    fn deref(&self) -> &T {
        &self.t
    }
}

/// 第二个引擎（模拟托盘重启）：测试中途失败也停掉它起的内核
pub(super) struct Down(pub(super) Arc<Engine>);
impl Drop for Down {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}
impl std::ops::Deref for Down {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        &self.0
    }
}

#[cfg(unix)]
pub(super) fn svc_engine(t: &T, socket: &Path) -> Arc<Engine> {
    let sb = test_singbox().ok_or_else(|| "测试里没有 sing-box".to_string());
    engine_at(
        &t.store,
        &t.bin,
        sb,
        &t.calls,
        ServiceCfg::noop(socket.to_path_buf()),
    )
}

#[cfg(unix)]
pub(super) fn t_svc() -> Option<TS> {
    let (svc, o) = service::testing::start()?;
    let mut t = t()?;
    t.eng = svc_engine(&t, &o.socket);
    Some(TS {
        t,
        _stop: StopSvc(o.socket.clone()),
        socket: o.socket,
        _svc: svc,
    })
}

/// 引擎看到的局域网网卡和地址
#[cfg(unix)]
pub(super) type Lan = Arc<Mutex<Vec<(String, Ipv4Addr)>>>;

/// 引擎和服务都能作为旁路由：服务用假的系统（`gateway::testing`），引擎读同一个临时目录里的网卡名和路由表。
/// 网卡是 `eth0`（默认路由在它上面）和 `wlan0`
#[cfg(unix)]
pub(super) struct Gw {
    ts: TS,
    pub(super) fake: Arc<gateway::testing::Fake>,
    pub(super) lan: Lan,
}
#[cfg(unix)]
impl std::ops::Deref for Gw {
    type Target = TS;
    fn deref(&self) -> &TS {
        &self.ts
    }
}

/// `/proc/net/route`：默认路由在 `dev` 上
#[cfg(unix)]
pub(super) fn routes(dev: &str) -> String {
    format!(
        "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
         {dev}\t00000000\t010200C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n"
    )
}

#[cfg(unix)]
impl Gw {
    /// 服务的目录，里面是假的 `/proc/sys`（`sys`）、引擎读的 `/proc/net`（`procnet`）
    pub(super) fn dir(&self) -> &Path {
        self.ts._svc.path()
    }

    /// 同一份数据上能作为旁路由的引擎（换掉原来的 sing-box、模拟托盘重启）
    pub(super) fn engine(&self, sb: Result<PathBuf, String>) -> Arc<Engine> {
        let e = engine_at(
            &self.store,
            &self.bin,
            sb,
            &self.calls,
            ServiceCfg::noop(self.socket.clone()),
        );
        let lan = self.lan.clone();
        let read = move || lan.lock().unwrap().clone();
        assert!(e.lan.set(Box::new(read)).is_ok());
        let dirs = SideDirs {
            proc_net: self.dir().join("procnet"),
            nics: gateway::testing::nics_dir(&self.dir().join("sys")),
        };
        assert!(e.side.set(dirs).is_ok());
        e
    }

    pub(super) fn set_engine(&mut self, sb: Result<PathBuf, String>) {
        self.ts.t.eng = self.engine(sb);
    }

    /// 服务记着正挡着哪块网卡；None = 没开旁路由
    pub(super) fn blocking(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.dir().join("gateway.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        Some(v["dev"].as_str().unwrap().to_string())
    }

    /// 假的 `/proc/sys`
    pub(super) fn sys(&self) -> std::collections::BTreeMap<String, String> {
        gateway::testing::tree(&self.dir().join("sys"))
    }

    /// 本来就开着转发的机器（装了 Docker 的主机）：这时撤掉阻断规则，设备就直连出去了
    pub(super) fn already_forwarding(&self) {
        gateway::testing::put(&self.dir().join("sys"), "net/ipv4/ip_forward", "1");
    }

    /// 从现在起服务撤过阻断规则没有
    pub(super) fn unblocked_since(&self, mark: usize) -> bool {
        self.fake.log()[mark..]
            .iter()
            .any(|l| l.contains(" rule del "))
    }
}

#[cfg(unix)]
pub(super) fn t_gw() -> Option<Gw> {
    t_gw_with(None)
}

/// `fail_if`：服务里的 mihomo 在这个 shell 条件成立时起不来（自检照过）。`$2` 是内核目录
#[cfg(unix)]
pub(super) fn t_gw_with(fail_if: Option<&str>) -> Option<Gw> {
    let mut t = t()?;
    let mut fake = None;
    let (svc, o) = service::testing::start_with(|o| {
        let root = o.dir.join("sys");
        gateway::testing::lab(&root, &["eth0", "wlan0"], true);
        let f = gateway::testing::Fake::new(&root);
        o.gateway = Some(f.sys());
        fake = Some(f);
        if let Some(fail_if) = fail_if {
            let bin = o.dir.join("bin");
            let real = crate::platform::sh_quote(&t.bin.to_string_lossy());
            let script = format!(
                "#!/bin/sh\nif [ \"$1\" = -d ] && {fail_if}; then exit 1; fi\nexec {real} \"$@\"\n"
            );
            executable(&bin.join("mihomo"), &script);
            o.bin_dir = bin;
        }
    })?;
    std::fs::create_dir_all(o.dir.join("procnet")).unwrap();
    std::fs::write(o.dir.join("procnet/route"), routes("eth0")).unwrap();
    let lan = [("eth0", [192, 0, 2, 5]), ("wlan0", [192, 0, 2, 69])];
    let lan = lan.map(|(n, a)| (n.to_string(), Ipv4Addr::from(a)));
    t.eng = svc_engine(&t, &o.socket);
    let mut g = Gw {
        ts: TS {
            t,
            _stop: StopSvc(o.socket.clone()),
            socket: o.socket,
            _svc: svc,
        },
        fake: fake?,
        lan: Arc::new(Mutex::new(lan.into())),
    };
    g.set_engine(test_singbox().ok_or_else(|| "测试里没有 sing-box".to_string()));
    Some(g)
}

#[cfg(unix)]
pub(super) fn executable(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

pub(super) fn tun_setting(t: &T, on: bool) {
    let mut s = t.store.load_settings();
    s.tun = on;
    t.store.save_settings(&s).unwrap();
}

/// 服务报告的（在跑与否，pid）
#[cfg(unix)]
pub(super) fn svc_status(socket: &Path) -> (bool, u32) {
    match service::call(socket, &service::Req::Status).unwrap() {
        service::Resp::Status { running, pid, .. } => (running, pid),
        other => panic!("{other:?}"),
    }
}

pub(super) fn main_in_service(e: &Engine) -> bool {
    e.inner
        .lock()
        .unwrap()
        .kernel
        .as_ref()
        .unwrap()
        .in_service()
}

pub(super) fn with_svc(t: &mut T, svc: ServiceCfg) {
    t.eng = engine_at(
        &t.store,
        &t.bin,
        Err("测试里不用 sing-box".into()),
        &t.calls,
        svc,
    );
}

/// 不需要内核的引擎：只测设置、服务状态与串行化
pub(super) fn bare(svc: ServiceCfg) -> (tempfile::TempDir, Arc<Engine>) {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path().to_path_buf()).unwrap();
    store.save_settings(&Settings::default()).unwrap();
    let e = Engine::with(
        store,
        Err("测试里没有内核".into()),
        Err("测试里没有 sing-box".into()),
        ProxyCtl::fake(|_, _| Ok(())),
        svc,
    );
    (d, e)
}

/// 失败路径上关系统代理时改一项别的设置：模拟应用失败的那几十秒里别处写了设置。
/// 改回时必须重新读，不能写回开头读到的旧副本
pub(super) fn engine_changing_mode_on_proxy_off(t: &T, sb: Result<PathBuf, String>) -> Arc<Engine> {
    let st = t.store.clone();
    Engine::with(
        t.store.clone(),
        Ok(t.bin.clone()),
        sb,
        ProxyCtl::fake(move |_, on| {
            if !on {
                let mut s = st.load_settings();
                s.mode = "global".into();
                st.save_settings(&s).unwrap();
            }
            Ok(())
        }),
        ServiceCfg::noop(t.store.dir().join("no-service.sock")),
    )
}

pub(super) fn proxy_on(t: &T) {
    let mut s = t.store.load_settings();
    s.system_proxy = true;
    t.store.save_settings(&s).unwrap();
}

pub(super) fn main_pid(e: &Engine) -> Option<u32> {
    e.inner.lock().unwrap().kernel.as_ref().map(|k| k.pid())
}

/// 换到一个空闲端口。`free_port` 刚给出的端口偶尔还被瞬时占着（多半是别的测试正在起子进程时
/// 带走了那个套接字；实测失败后立刻又能绑上），换一个再试
pub(super) fn open_port(t: &T, kind: PortKind) -> u16 {
    (0..5)
        .map(|_| free_port())
        .find(|p| t.eng.set_port(kind, *p).is_ok())
        .expect("换不到空闲端口")
}

pub(super) fn no_service() -> ServiceCfg {
    ServiceCfg::noop("/nonexistent/no-service.sock".into())
}

/// 同一份数据上的新引擎：托盘重启过
pub(super) fn restarted(eng: &Engine) -> Arc<Engine> {
    Engine::with(
        eng.store.clone(),
        Err("测试里没有内核".into()),
        Err("测试里没有 sing-box".into()),
        ProxyCtl::fake(|_, _| Ok(())),
        no_service(),
    )
}

/// 经混合端口发一个去本机 `to` 端口的 SOCKS5 请求（1 是 CONNECT，3 是 UDP ASSOCIATE），
/// 返回控制连接和应答里的端口
pub(super) fn socks(mixed: u16, cmd: u8, to: u16) -> (TcpStream, u16) {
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
pub(super) fn datagram(to: u16, body: u8) -> [u8; 11] {
    let [hi, lo] = to.to_be_bytes();
    [0, 0, 0, 1, 127, 0, 0, 1, hi, lo, body]
}

/// 一条正从兜底直连出去的 UDP：选着“直连”，节点是不收 UDP 的 http，目标在本机。
/// 返回的闭包一直从同一个本机端口发一个字节，看目标收不收得到这一轮的包
pub(super) fn direct_udp(t: &T) -> impl Fn(u8) -> bool + use<> {
    let target = UdpSocket::bind("127.0.0.1:0").unwrap();
    let wait = Some(Duration::from_millis(100));
    target.set_read_timeout(wait).unwrap();
    let to = target.local_addr().unwrap().port();
    let (url, _) = serve(
        "proxies:\n  - {name: h, type: http, server: 127.0.0.1, port: 1}\n\
         proxy-groups:\n  - {name: PROXY, type: select, proxies: [h]}\nrules: ['MATCH,PROXY']\n",
    );
    t.eng.set_leftover_udp("direct").unwrap();
    t.eng.add_sub("udp", &url, "mihomo", None).unwrap();
    // 和切节点时断不断旧连接没关系：那是偏好，这里是防泄漏
    t.eng.set_close_on_switch(false).unwrap();
    let (assoc, port) = socks(t.store.load_settings().mixed_port, 3, to);
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    move |body| {
        let _held = &assoc; // 控制连接一断，内核就收掉这条会话
        (0..10).any(|_| {
            udp.send_to(&datagram(to, body), ("127.0.0.1", port))
                .unwrap();
            let mut got = [0; 16];
            std::iter::from_fn(|| target.recv(&mut got).ok().map(|n| got[..n].to_vec()))
                .any(|p| p == [body])
        })
    }
}
