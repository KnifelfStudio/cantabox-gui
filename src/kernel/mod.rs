//! 内核进程与 Clash API（设计 §4、§7）：mihomo 与 sing-box 都实现了这套 API。
pub(crate) mod follow;
pub(crate) mod groups;

use crate::config::RunParams;
use crate::service::{self, Req, Resp, ServiceState};
use crate::store::{ProcRef, Store};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 内核种类。二者的二进制名、自检与启动参数不同；sing-box 既当 sing-box 订阅的主内核，也做兼容模式的中转。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flavor {
    Mihomo,
    SingBox,
}

impl Flavor {
    pub fn exe(self) -> &'static str {
        match (self, cfg!(windows)) {
            (Flavor::Mihomo, false) => "mihomo",
            (Flavor::Mihomo, true) => "mihomo.exe",
            (Flavor::SingBox, false) => "sing-box",
            (Flavor::SingBox, true) => "sing-box.exe",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Flavor::Mihomo => "mihomo",
            Flavor::SingBox => "sing-box",
        }
    }
    pub fn env_var(self) -> &'static str {
        match self {
            Flavor::Mihomo => "CANTABOX_MIHOMO",
            Flavor::SingBox => "CANTABOX_SINGBOX",
        }
    }
}

/// 除环境变量外的两处：应用内更新装进数据目录的，和随程序附带的
fn candidates(exe_dir: Option<&Path>, data: &Path, exe: &str) -> Vec<PathBuf> {
    [data.join("bin").join(exe)]
        .into_iter()
        .chain(exe_dir.map(|d| d.join(exe)))
        .collect()
}

/// 版本号里的数字段，`-beta.1` 之类的后缀不比（应用内更新只装正式版）
pub(crate) fn version_key(v: &str) -> Vec<u64> {
    let release = v.split('-').next().unwrap_or("");
    release.split('.').map(|n| n.parse().unwrap_or(0)).collect()
}

/// 几处都有内核时用版本高的，免得应用升级后仍被数据目录里的旧内核盖住（6a 设计 §3.1）。
/// 一样高取排在前面的；报不出版本的排在最后
fn pick_newest(f: Flavor, paths: &[PathBuf]) -> Option<PathBuf> {
    let found: Vec<&PathBuf> = paths.iter().filter(|p| p.is_file()).collect();
    if found.len() < 2 {
        return found.first().map(|p| (*p).clone());
    }
    // `max_by_key` 平手时取最后一个，所以倒着走
    found
        .into_iter()
        .rev()
        .max_by_key(|p| version(f, p).ok().map(|v| version_key(&v)))
        .cloned()
}

pub fn find_binary(f: Flavor, store: &Store) -> Result<PathBuf, String> {
    let env = std::env::var_os(f.env_var()).map(PathBuf::from);
    if let Some(p) = env.as_ref().filter(|p| p.is_file()) {
        return Ok(p.clone());
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    let others = candidates(exe_dir.as_deref(), store.dir(), f.exe());
    pick_newest(f, &others).ok_or_else(|| {
        trf!(
            "找不到 {}。已查找：{}（可用环境变量 {} 指定）",
            "{} not found. Looked in: {} (set it with the {} environment variable)",
            f.label(),
            env.iter()
                .chain(&others)
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(tr!("、", ", ")),
            f.env_var()
        )
    })
}

/// 安装包随带的地理数据；直接跑编译产物时没有
pub fn bundled_geo_dir() -> Option<PathBuf> {
    geo_dir_for(&std::env::current_exe().ok()?)
}

/// Linux、Windows 放在程序旁的 `geo/`，macOS 放在 `CantaBox.app/Contents/Resources/geo`
fn geo_dir_for(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    [
        Some(bin.join("geo")),
        bin.parent().map(|p| p.join("Resources/geo")),
    ]
    .into_iter()
    .flatten()
    .find(|d| d.is_dir())
}

/// 把 `from` 里的地理数据放进 mihomo 家目录：缺了，或 `from` 的更新才放（6a 设计 §3.2）。
/// 先复制到临时名再改名：托盘崩溃后留下的内核可能正映射着旧文件，就地覆盖会让它读到半截
pub fn seed_geodata(from: &Path, home: &Path) -> std::io::Result<()> {
    if !from.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.metadata()?;
        if !src.is_file() {
            continue;
        }
        let dest = home.join(entry.file_name());
        let newer = match std::fs::metadata(&dest) {
            Ok(old) => src.modified()? > old.modified()?,
            Err(_) => true,
        };
        if newer {
            let mut tmp = dest.clone().into_os_string();
            tmp.push(".seed");
            std::fs::copy(entry.path(), &tmp)?;
            std::fs::rename(&tmp, &dest)?;
        }
    }
    Ok(())
}

pub(crate) fn quiet(c: &mut Command) -> &mut Command {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(c, 0x0800_0000); // CREATE_NO_WINDOW
    c
}

/// `Mihomo Meta v1.19.35 …` 与 `sing-box version 1.14.10 …` 里第一个形如版本号的词
pub fn parse_version(s: &str) -> Option<String> {
    s.split_whitespace()
        .map(|w| w.strip_prefix('v').unwrap_or(w))
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()) && w.contains('.'))
        .map(str::to_string)
}

pub fn version(f: Flavor, bin: &Path) -> Result<String, String> {
    let out = quiet(&mut Command::new(bin))
        .arg(match f {
            Flavor::Mihomo => "-v",
            Flavor::SingBox => "version",
        })
        .output()
        .map_err(|e| trf!("无法运行 {}：{e}", "Cannot run {}: {e}", f.label()))?;
    parse_version(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
        trf!(
            "无法识别 {} 版本",
            "Cannot read the version of {}",
            f.label()
        )
    })
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// 配置为什么没应用成
#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    pub why: String,
    /// 内核自检说不行，多半是配置写错了；要用的地理数据下不动也会算进来，从退出码分不出。
    /// 端口被占、中转起不来、内核跑不了或中途被杀都不算
    pub bad_config: bool,
}

impl From<String> for Fault {
    fn from(why: String) -> Self {
        Fault {
            why,
            bad_config: false,
        }
    }
}

impl From<&str> for Fault {
    fn from(why: &str) -> Self {
        why.to_string().into()
    }
}

impl From<Fault> for String {
    fn from(f: Fault) -> Self {
        f.why
    }
}

/// `mihomo -t` / `sing-box check`：自检失败返回输出末尾几行。
pub fn check(f: Flavor, bin: &Path, home: &Path, config: &Path) -> Result<(), Fault> {
    let mut cmd = Command::new(bin);
    match f {
        Flavor::Mihomo => cmd.arg("-t").arg("-d").arg(home).arg("-f").arg(config),
        // --disable-color：sing-box 即使输出被管道接走也带 ANSI 颜色码，会混进窗口里的错误文案与日志
        Flavor::SingBox => cmd
            .arg("--disable-color")
            .arg("check")
            .arg("-c")
            .arg(config)
            .arg("-D")
            .arg(home),
    };
    let out = quiet(&mut cmd)
        .output()
        .map_err(|e| trf!("无法运行 {}：{e}", "Cannot run {}: {e}", f.label()))?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Err(Fault {
        why: trf!(
            "{} 配置自检失败：{}",
            "{} config check failed: {}",
            f.label(),
            tail(&text, 3)
        ),
        // 没有退出码就是被信号杀掉的
        bad_config: out.status.code().is_some(),
    })
}

/// 取一个 TCP、UDP 都空闲的本机端口。mihomo 的混合端口两个都要占，UDP 被别的程序占着时整个不监听
/// （macOS 实测约 1/450 的 TCP 空闲端口 UDP 被占）
/// ponytail: 先绑 0 端口再释放，到真正监听之间可能一时绑不上：别的线程这时正好在起子进程，
/// 子进程换成新程序之前拿着我们开着的全部套接字（macOS 实测 1 到 59 毫秒，刚复制出来的程序最久）。
/// 后果只是这次 apply 报错、60 秒后重试。要根治就让内核自己选端口并回读，或失败时换端口重试一次。
fn os_port() -> u16 {
    // 次数给足：Windows 的 UDP 保留端口成段出现，连着几百个都不能用
    (0..1000)
        .find_map(|_| {
            let tcp = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
            let port = tcp.local_addr().ok()?.port();
            std::net::UdpSocket::bind(("127.0.0.1", port)).ok()?;
            Some(port)
        })
        .unwrap_or(19090)
}

#[cfg(not(test))]
pub fn free_port() -> u16 {
    os_port()
}

/// 测试里几十个线程同时在起子进程，`os_port` 说的那种“一时绑不上”隔几遍就碰上一次。
/// 所以按顺序发系统临时端口段（Linux 从 32768、macOS 和 Windows 从 49152 起）之外的号，
/// 一个号只发一次，也不在它上面开套接字：没开过就漏不出去
#[cfg(test)]
pub fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        // 从哪开始看进程号，免得同时跑的两份测试用同一段
        let n = std::process::id()
            .wrapping_mul(1000)
            .wrapping_add(NEXT.fetch_add(1, Relaxed));
        let port = 20000 + (n % 12000) as u16;
        let free = if cfg!(windows) {
            // 有成段的保留端口，得绑了才知道；Windows 上套接字本来就不传给子进程
            port_taken(port, true, false).is_none()
        } else {
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
        };
        if free {
            return port;
        }
    }
}

/// 端口哪一样用不了：`Some("TCP")`、`Some("UDP")`，都空着给 None。
/// mihomo 的混合、SOCKS 端口两样都要，缺一样就整个不监听；别的入口只要 TCP。
/// `lan`：还要对局域网监听。两个内核都只听 IPv4，`::1` 上有没有人不用管
// ponytail: 别的程序只占着局域网地址上的同一个端口时查不出来，mihomo 只记一行日志：本机照常用，局域网连不上。
// 真有人碰到再逐个地址试连
pub(crate) fn port_taken(port: u16, udp: bool, lan: bool) -> Option<&'static str> {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
    let at = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    // 别的程序听着 `0.0.0.0` 时 macOS 照样让我们绑 127.0.0.1（实测），只听本机不冲突，对局域网监听就会抢。
    // 连一下就知道；不去绑 `0.0.0.0` 试：系统防火墙会替托盘弹框
    let answered = || lan && TcpStream::connect_timeout(&at, Duration::from_millis(200)).is_ok();
    if TcpListener::bind(at).is_err() || answered() {
        return Some("TCP");
    }
    (udp && UdpSocket::bind(at).is_err()).then_some("UDP")
}

/// 怎么办由调用处接在后面：正在设置页换端口的人，和点了启动的人，要做的不一样
pub(crate) fn busy_error(port: u16, proto: &str) -> String {
    trf!(
        "端口 {port}（{proto}）用不了：被别的程序占用，或被系统保留",
        "Port {port} ({proto}) is unavailable: another program uses it, or the system reserves it"
    )
}

/// 端口被占时 mihomo 只记一行日志、照常运行，看起来像启动成功，所以起之前先查。
/// 刚停掉的内核可能晚一点才放开端口，等它 1 秒
fn wait_entry_free(f: Flavor, config: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(config)
        .map_err(|e| trf!("读取配置失败：{e}", "Cannot read the config: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(1);
    for e in crate::config::entries(f, &text) {
        while let Some(proto) = port_taken(e.port, e.udp, e.lan) {
            if Instant::now() >= deadline {
                let busy = busy_error(e.port, proto);
                return Err(trf!(
                    "{busy}。退出占用它的程序，或到“设置 → 网络”换一个端口",
                    "{busy}. Quit that program, or pick another port in “Settings → Network”"
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

/// 等上一次重载下载完节点集、规则集：mihomo 一次下载最多等 20 秒
const RELOAD_WAIT: Duration = Duration::from_secs(25);
/// mihomo 自带的节点。以后多出别的只是认不出、多等一会
const BUILTIN: [&str; 7] = [
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "COMPATIBLE",
    "PASS",
    "PASS-RULE",
    "GLOBAL",
];

/// Clash API 客户端。只连 127.0.0.1，不走任何代理（含环境变量里的）。
#[derive(Clone)]
pub struct Api {
    pub port: u16,
    pub secret: String,
}

/// 测速的缺省地址与超时（4a 设计 §4）
const TEST_URL: &str = "https://www.gstatic.com/generate_204";
pub const TEST_TIMEOUT_MS: u32 = 5000;

/// 测速访问哪里：设置里填的，空 = 缺省
pub fn test_url(set: &str) -> String {
    if set.is_empty() { TEST_URL } else { set }.into()
}

pub struct Nodes {
    /// 形状同 `/proxies`；节点集里的节点带 `provider-name`
    pub proxies: serde_json::Value,
    /// 集名 → 内核给的那一项，只有真的节点集
    pub sets: serde_json::Value,
}

/// 挑出真的节点集。mihomo 给每个写了 `proxies` 的组和 `default` 也各列一份完整的节点（`Compatible`），
/// 组多时有好几兆，先看一眼类型，不是就不解析
fn real_sets(text: &str) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    use serde_json::value::RawValue;
    #[derive(serde::Deserialize)]
    struct All<'a> {
        #[serde(borrow)]
        providers: std::collections::BTreeMap<String, &'a RawValue>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Kind {
        #[serde(default)]
        vehicle_type: String,
    }
    let parse = || -> serde_json::Result<_> {
        let mut sets = serde_json::Map::new();
        for (name, raw) in serde_json::from_str::<All>(text)?.providers {
            if serde_json::from_str::<Kind>(raw.get())?.vehicle_type != "Compatible" {
                sets.insert(name, serde_json::from_str(raw.get())?);
            }
        }
        Ok(sets)
    };
    parse().map_err(|e| e.to_string())
}

impl Api {
    fn agent(&self) -> ureq::Agent {
        self.agent_with(Some(Duration::from_secs(3)))
    }
    /// `total` 为 None 时只限连接时间（流量接口是不结束的流）
    fn agent_with(&self, total: Option<Duration>) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(total)
            .proxy(None)
            .build()
            .into()
    }
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    fn auth(&self) -> String {
        format!("Bearer {}", self.secret)
    }

    pub fn alive(&self) -> bool {
        self.agent()
            .get(&self.url("/version"))
            .header("Authorization", self.auth())
            .call()
            .is_ok()
    }

    fn send(
        &self,
        req: ureq::RequestBuilder<ureq::typestate::WithBody>,
        body: &str,
    ) -> Result<(), String> {
        req.header("Authorization", self.auth())
            .header("Content-Type", "application/json")
            .send(body)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// `PUT /configs?force=true`。失败时旧配置继续生效。
    ///
    /// 应答要等节点集、规则集第一次下载完（实测：连不上的 3 秒多，不应答的 20 秒），配置却一开始就换上了；
    /// 上一次还没下载完时这一次要排队。所以等不到应答不算失败，改看内核里是不是这一份
    pub fn reload(&self, path: &Path) -> Result<(), String> {
        // 不能 canonicalize：mihomo 按 -d 原样的路径比对“是否在家目录下”，macOS 的 /var 会被解析成 /private/var 而被拒
        let abs = std::path::absolute(path)
            .map_err(|e| trf!("配置路径无效：{e}", "Invalid config path: {e}"))?;
        let body = serde_json::json!({ "path": abs.to_string_lossy() }).to_string();
        let failed = |e: String| trf!("重载失败：{e}", "Reload failed: {e}");
        let req = self.agent().put(&self.url("/configs?force=true"));
        let req = req.header("Authorization", self.auth());
        match req.header("Content-Type", "application/json").send(&body) {
            Ok(_) => return Ok(()),
            Err(ureq::Error::Timeout(_)) => {}
            Err(e) => return Err(failed(e.to_string())),
        }
        let want = std::fs::read_to_string(path).map_err(|e| failed(e.to_string()))?;
        let deadline = Instant::now() + RELOAD_WAIT;
        while !self.holds(&want) {
            if Instant::now() >= deadline {
                return Err(failed(tr!("内核没有应答", "the core did not reply").into()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    /// 内核里现在是不是这份配置：节点和策略组的名字全对得上。
    /// ponytail: 名字一样、只是规则不同的两份分不出来。那时后一份也已经在内核里排着队，早几秒说成了不碍事
    fn holds(&self, config: &str) -> bool {
        let Ok(config) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(config) else {
            return false;
        };
        let Ok(now) = self.proxies() else {
            return false;
        };
        let mut now: HashSet<&str> = match now["proxies"].as_object() {
            Some(all) => all.keys().map(String::as_str).collect(),
            None => return false,
        };
        let names: Vec<String> = ["proxies", "proxy-groups"]
            .iter()
            .filter_map(|key| config[*key].as_sequence())
            .flatten()
            .filter_map(|p| match &p["name"] {
                serde_yaml_ng::Value::String(s) => Some(s.clone()),
                serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect();
        names
            .iter()
            .all(|n| now.remove(n.as_str()) || BUILTIN.contains(&n.as_str()))
            && now.iter().all(|n| BUILTIN.contains(n))
    }

    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        self.send(
            self.agent().patch(&self.url("/configs")),
            &serde_json::json!({ "mode": mode }).to_string(),
        )
    }

    fn get_text(&self, path: &str) -> Result<String, String> {
        let mut r = self
            .agent()
            .get(&self.url(path))
            .header("Authorization", self.auth())
            .call()
            .map_err(|e| e.to_string())?;
        // 缺省只读 10 MiB，几万条规则就超了。应答来自自己起的内核
        // ponytail: 上限 64 MiB（约三十万条规则）；再大要改成边读边解析
        r.body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_string()
            .map_err(|e| e.to_string())
    }

    fn get_json(&self, path: &str) -> Result<serde_json::Value, String> {
        serde_json::from_str(&self.get_text(path)?).map_err(|e| e.to_string())
    }

    pub fn proxies(&self) -> Result<serde_json::Value, String> {
        self.get_json("/proxies")
    }

    /// 全部节点：`/proxies` 并进节点集里的节点（mihomo 只在 `/providers/proxies` 里给它们，延迟历史也在那里）
    /// ponytail: 窗口每 5 秒读一次。30 个组各 400 个节点时后一份有 2.6 MB，内核约占 2% CPU；嫌多就只在代理页读
    pub fn nodes(&self) -> Result<Nodes, String> {
        let mut proxies = self.proxies()?;
        // 拿不到节点集不该让整页空掉
        let sets = self
            .get_text("/providers/proxies")
            .and_then(|t| real_sets(&t))
            .unwrap_or_default();
        if let Some(all) = proxies["proxies"].as_object_mut() {
            for node in sets
                .values()
                .filter_map(|s| s["proxies"].as_array())
                .flatten()
            {
                if let Some(name) = node["name"].as_str()
                    && !all.contains_key(name)
                {
                    all.insert(name.into(), node.clone());
                }
            }
        }
        Ok(Nodes {
            proxies,
            sets: sets.into(),
        })
    }

    pub fn configs(&self) -> Result<serde_json::Value, String> {
        self.get_json("/configs")
    }

    /// 让内核测速。None = 没测通
    fn delay(
        &self,
        path: &str,
        url: &str,
        timeout_ms: u32,
    ) -> Result<Option<serde_json::Value>, String> {
        let wait = Duration::from_millis(timeout_ms.into()) + Duration::from_secs(3);
        let path = format!("{path}?url={}&timeout={timeout_ms}", escape(url));
        let req = self
            .agent_with(Some(wait))
            .get(&self.url(&path))
            .header("Authorization", self.auth());
        match req.call() {
            Ok(mut r) => {
                let body = r.body_mut().read_to_string().map_err(|e| e.to_string())?;
                serde_json::from_str(&body).map_err(|e| e.to_string())
            }
            // 503 = 连不上，504 = 超时
            Err(ureq::Error::StatusCode(503 | 504)) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// 整组测速：返回测通的节点和毫秒数，没出现的成员就是超时。
    /// 整组超时时 mihomo 回 504、sing-box 回 200 `{}`，这里都给空表（4a 设计 §4 实测）
    pub fn group_delay(
        &self,
        group: &str,
        url: &str,
        timeout_ms: u32,
    ) -> Result<HashMap<String, u32>, String> {
        let path = format!("/group/{}/delay", escape(group));
        let v = self.delay(&path, url, timeout_ms)?;
        v.map_or_else(
            || Ok(HashMap::new()),
            |v| serde_json::from_value(v).map_err(|e| e.to_string()),
        )
    }

    /// 测一个节点，结果同时进内核的延迟历史。`set` 是它所在的节点集：那里的节点 `/proxies/{名}/delay` 回 404
    pub fn node_delay(
        &self,
        set: Option<&str>,
        name: &str,
        url: &str,
        timeout_ms: u32,
    ) -> Result<Option<u32>, String> {
        let path = match set {
            Some(set) => format!(
                "/providers/proxies/{}/{}/healthcheck",
                escape(set),
                escape(name)
            ),
            None => format!("/proxies/{}/delay", escape(name)),
        };
        let v = self.delay(&path, url, timeout_ms)?;
        Ok(v.and_then(|v| v["delay"].as_u64()?.try_into().ok()))
    }

    /// 让内核重新下载一个节点集（`kind` = `proxies`）或规则集（`rules`），等它下完。失败时旧内容继续用
    pub fn update_provider(&self, kind: &str, name: &str) -> Result<(), String> {
        // 内核自己的下载时限是 20 秒，等够它，才拿得到它给的原因
        let mut r = self
            .agent_with(Some(Duration::from_secs(30)))
            .put(&self.url(&format!("/providers/{kind}/{}", escape(name))))
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", self.auth())
            .send_empty()
            .map_err(|e| e.to_string())?;
        if r.status().is_success() {
            return Ok(());
        }
        let body = r.body_mut().read_to_string().unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        Err(v["message"]
            .as_str()
            .map_or_else(|| r.status().to_string(), str::to_string))
    }

    /// 当前连接的快照。没有连接时 mihomo 给 `null`、sing-box 给 `[]`
    pub fn connections(&self) -> Result<serde_json::Value, String> {
        self.get_json("/connections")
    }

    pub fn close_connection(&self, id: &str) -> Result<(), String> {
        self.agent()
            .delete(&self.url(&format!("/connections/{}", escape(id))))
            .header("Authorization", self.auth())
            .call()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn rules(&self) -> Result<serde_json::Value, String> {
        self.get_json("/rules")
    }

    /// 规则集的条数在这里（`/rules` 里 mihomo 给 -1）。sing-box 回空表
    pub fn rule_providers(&self) -> Result<serde_json::Value, String> {
        self.get_json("/providers/rules")
    }

    /// 不结束的逐行应答，内核停掉时读到结束
    fn stream(&self, path: &str) -> Result<impl std::io::BufRead + use<>, String> {
        let r = self
            .agent_with(None)
            .get(&self.url(path))
            .header("Authorization", self.auth())
            .call()
            .map_err(|e| e.to_string())?;
        Ok(std::io::BufReader::new(r.into_body().into_reader()))
    }

    /// `/traffic`：内核每秒写一行 `{"up":..,"down":..}`
    pub fn traffic(&self) -> Result<impl std::io::BufRead + use<>, String> {
        self.stream("/traffic")
    }

    /// `/memory`：内核每秒写一行 `{"inuse":字节,..}`，第一行恒为 0。
    /// `/connections` 里也有个 `memory`，mihomo 给的恒为 0，用不了
    pub fn memory(&self) -> Result<impl std::io::BufRead + use<>, String> {
        self.stream("/memory")
    }

    /// `/logs`：每行 `{"type":级别,"payload":正文}`。级别只决定这条流给多细，不改内核配置。
    /// mihomo 要到有第一行可给时才回响应头，这个调用可能一直阻塞，只在后台线程里用
    pub fn logs(&self, level: &str) -> Result<impl std::io::BufRead + use<>, String> {
        self.stream(&format!("/logs?level={level}"))
    }

    pub fn select(&self, group: &str, name: &str) -> Result<(), String> {
        self.send(
            self.agent()
                .put(&self.url(&format!("/proxies/{}", escape(group)))),
            &serde_json::json!({ "name": name }).to_string(),
        )
    }
}

/// 路径段与查询值的百分号编码
fn escape(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub struct Kernel {
    pub flavor: Flavor,
    pub api: Api,
    pid: u32,
    child: Option<Child>,
    /// 内核跑在 TUN 服务（root）里时的套接字。服务位置的内核不是我们的子进程，
    /// 也不能由用户 kill，停止与重载都要经服务（3a 设计 §4.2）
    svc: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
const LINUX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// 起内核的命令。`clean_env`：服务（root）用，不继承服务自己的环境，只给 `HOME`（3a 设计 §4.2）；
/// 环境变量能改内核行为，例如 mihomo 的 `SAFE_PATHS` 会放宽“只能读写家目录”的限制（设计 §6 的报错原文）。
pub(crate) fn kernel_command(
    f: Flavor,
    bin: &Path,
    home: &Path,
    config: &Path,
    clean_env: bool,
) -> Command {
    let mut cmd = Command::new(bin);
    if clean_env {
        cmd.env_clear().env("HOME", home);
        // Linux：Go 的 exec.LookPath 在 PATH 为空时找不到 `ip`、`resolvectl` 等外部命令，TUN 配路由与 DNS 可能悄悄失败。
        // 给固定的系统目录（都是 root 所有，不来自调用方；没有在真机上验证过是否必需，3b 报告）
        #[cfg(target_os = "linux")]
        cmd.env("PATH", LINUX_PATH);
        // Windows 上 Go 程序没有 SystemRoot 找不到系统库（winsock 等），清环境时必须留着它
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
    }
    match f {
        Flavor::Mihomo => cmd.arg("-d").arg(home).arg("-f").arg(config),
        Flavor::SingBox => cmd
            .arg("--disable-color")
            .arg("run")
            .arg("-c")
            .arg(config)
            .arg("-D")
            .arg(home),
    };
    quiet(&mut cmd);
    cmd
}

impl Kernel {
    /// `started` 在进程一起来、还没应答时调用：调用方先记下它，等应答的这几秒里自己没了才不会留下孤儿
    pub fn spawn(
        f: Flavor,
        bin: &Path,
        home: &Path,
        config: &Path,
        p: &RunParams,
        log: &Path,
        started: impl FnOnce(ProcRef),
    ) -> Result<Kernel, String> {
        wait_entry_free(f, config)?;
        let cmd = kernel_command(f, bin, home, config, false);
        Self::spawn_with(cmd, f, p, log, false, started)
    }

    /// 服务（root）起内核：同 `spawn`，只是环境清空、只留 `HOME`
    pub fn spawn_service(
        f: Flavor,
        bin: &Path,
        home: &Path,
        config: &Path,
        p: &RunParams,
        log: &Path,
    ) -> Result<Kernel, String> {
        wait_entry_free(f, config)?;
        let cmd = kernel_command(f, bin, home, config, true);
        Self::spawn_with(cmd, f, p, log, true, |_| {})
    }

    /// `in_service`：这是服务（root/SYSTEM）起的内核，要把它的生命期绑在服务进程上（Windows 的 Job Object）
    fn spawn_with(
        mut cmd: Command,
        f: Flavor,
        p: &RunParams,
        log: &Path,
        in_service: bool,
        started: impl FnOnce(ProcRef),
    ) -> Result<Kernel, String> {
        let logf = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .map_err(|e| trf!("无法写内核日志：{e}", "Cannot write the core log: {e}"))
        };
        cmd.stdin(Stdio::null()).stdout(logf()?).stderr(logf()?);
        let mut child = cmd
            .spawn()
            .map_err(|e| trf!("无法启动 {}：{e}", "Cannot start {}: {e}", f.label()))?;
        // 绑不上就不留着：没人管的 SYSTEM 内核比 TUN 起不来更糟
        if in_service && let Err(e) = crate::platform::bind_to_service(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(trf!(
                "无法把 {} 绑在服务上：{e}",
                "Cannot tie {} to the service: {e}",
                f.label()
            ));
        }
        let mut k = Kernel {
            flavor: f,
            api: Api {
                port: p.controller_port,
                secret: p.secret.clone(),
            },
            pid: child.id(),
            child: Some(child),
            svc: None,
        };
        started(k.proc_ref());
        // sing-box 首次启动要先下载远程规则集才应答，给久一点
        let secs = match f {
            Flavor::Mihomo => 15,
            Flavor::SingBox => 30,
        };
        let deadline = Instant::now() + Duration::from_secs(secs);
        // ponytail: 只等控制接口。mihomo 这时代理端口可能还没听（macOS 实测 60 次里 58 次，中位 0.7 毫秒、
        // 最长 115 毫秒；sing-box 不会），系统代理早开这一下会有连接被拒。要补就把代理端口传进来一起等
        while Instant::now() < deadline {
            if k.api.alive() {
                return Ok(k);
            }
            if k.exited() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        k.stop();
        let text = std::fs::read_to_string(log).unwrap_or_default();
        Err(trf!(
            "{} 启动失败（控制接口无响应）：{}",
            "{} failed to start (its control API did not respond): {}",
            f.label(),
            tail(&text, 3)
        ))
    }

    /// 让 TUN 服务起内核。服务自己等控制接口应答，这里不再等一遍。
    /// 用不了时按状态报错，文案都以“TUN 服务”开头，界面可以直接显示。
    pub fn spawn_in_service(
        f: Flavor,
        socket: &Path,
        config: &str,
        p: &RunParams,
    ) -> Result<Kernel, String> {
        let (state, same_proto) = service::probe(socket);
        match state {
            ServiceState::Ready => {}
            // 只是版本旧（应用升级过）的服务照常起内核，设置页另外提示更新（6c 设计 §2）
            ServiceState::Outdated if same_proto => {}
            ServiceState::NotInstalled => {
                return Err(tr!("TUN 服务未安装", "The TUN service is not installed").into());
            }
            ServiceState::Unavailable => {
                return Err(tr!("TUN 服务没有响应", "The TUN service is not responding").into());
            }
            ServiceState::Outdated => {
                return Err(tr!(
                    "TUN 服务版本过旧，请重新开启 TUN 以重装",
                    "The TUN service is outdated; turn TUN on again to reinstall it"
                )
                .into());
            }
            ServiceState::OtherUser => {
                return Err(tr!(
                    "TUN 服务属于其他用户",
                    "The TUN service belongs to another user"
                )
                .into());
            }
        }
        let req = Req::Start {
            flavor: service::name(f).into(),
            config: config.to_string(),
            port: p.controller_port,
            secret: p.secret.clone(),
            en: crate::i18n::en(),
        };
        match service::call(socket, &req)? {
            Resp::Started { pid } => Ok(Kernel {
                flavor: f,
                api: Api {
                    port: p.controller_port,
                    secret: p.secret.clone(),
                },
                pid,
                child: None,
                svc: Some(socket.to_path_buf()),
            }),
            Resp::Err(e) => Err(e),
            _ => Err(tr!(
                "TUN 服务的应答不符合预期",
                "Unexpected reply from the TUN service"
            )
            .into()),
        }
    }

    /// 接管上一个托盘留下的内核。密钥是随机的，API 用它应答就说明确实是我们起的那个，不必再比对路径。
    /// `svc`：内核在 TUN 服务里（`run.json` 记着），此后的停止与重载仍经服务。
    pub fn adopt(flavor: Flavor, r: &ProcRef, svc: Option<&Path>) -> Option<Kernel> {
        let api = Api {
            port: r.port,
            secret: r.secret.clone(),
        };
        api.alive().then_some(Kernel {
            flavor,
            api,
            pid: r.pid,
            child: None,
            svc: svc.map(Path::to_path_buf),
        })
    }

    pub fn in_service(&self) -> bool {
        self.svc.is_some()
    }

    /// 热重载候选配置。服务位置的内核看不到用户目录里的文件（也不该信路径），把内容发给服务，
    /// 由服务强制覆盖后写进自己的家目录再重载
    pub fn reload(&self, cand: &Path) -> Result<(), String> {
        let Some(socket) = &self.svc else {
            return self.api.reload(cand);
        };
        let config = std::fs::read_to_string(cand)
            .map_err(|e| trf!("无法读取配置：{e}", "Cannot read the config: {e}"))?;
        match service::call(
            socket,
            &Req::Reload {
                config,
                en: crate::i18n::en(),
            },
        )? {
            Resp::Ok => Ok(()),
            Resp::Err(e) => Err(e),
            _ => Err(tr!(
                "TUN 服务的应答不符合预期",
                "Unexpected reply from the TUN service"
            )
            .into()),
        }
    }

    pub fn proc_ref(&self) -> ProcRef {
        ProcRef {
            pid: self.pid,
            port: self.api.port,
            secret: self.api.secret.clone(),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 服务位置：服务说它在跑、且跑的正是这个 pid。服务的 Status 自己 try_wait 过子进程，是准的；
    /// 本机控制接口一次没应答（负载高、换页）不代表内核死了，不能拿它判断，否则会停掉好好的 TUN 内核。
    /// 服务连不上也算不在跑：服务退出时 launchd 会连内核一起清掉
    fn service_runs_me(&self, socket: &Path) -> bool {
        matches!(
            service::call(socket, &Req::Status),
            Ok(Resp::Status { running: true, pid, .. }) if pid == self.pid
        )
    }

    pub fn exited(&mut self) -> bool {
        if let Some(socket) = &self.svc {
            return !self.service_runs_me(socket);
        }
        match &mut self.child {
            Some(c) => !matches!(c.try_wait(), Ok(None)),
            None => !self.api.alive(),
        }
    }

    pub fn stop(&mut self) {
        if let Some(socket) = &self.svc {
            // 内核是 root 的，用户 kill 不了；让服务停（它自己先 SIGTERM）。服务没了就当内核也没了。
            // 服务里跑的已不是这个 pid：这是过时句柄（新内核替了它），发 Stop 会停掉新的，什么都不做
            if self.service_runs_me(socket) {
                let _ = service::call(socket, &Req::Stop);
                self.wait_api_gone();
            }
            return;
        }
        if let Some(mut c) = self.child.take() {
            // 先请它自己退出：TUN 内核被 SIGKILL 可能留下路由和 DNS 设置。Windows 没有等价物，直接杀
            #[cfg(unix)]
            {
                // 已被 exited() 回收：pid 可能已被别的进程复用，不能再发信号（设计 §7）。
                // try_wait 对回收过的子进程返回缓存的退出状态；出错也按已退出处理，同 exited()
                if !matches!(c.try_wait(), Ok(None)) {
                    return;
                }
                terminate(c.id());
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if !matches!(c.try_wait(), Ok(None)) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let _ = c.kill();
            let _ = c.wait();
            return;
        }
        // 接管来的进程不是我们的子进程，按 pid 终止。控制接口（带随机密钥）不应答就说明它已经死了，
        // pid 可能已被别的进程复用（Windows 回收很快），这时不能再发信号（设计 §7：防止误杀别的进程）
        if !self.api.alive() {
            return;
        }
        terminate(self.pid);
        self.wait_api_gone();
    }

    fn wait_api_gone(&self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.api.alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// 请进程退出：Unix 发 SIGTERM，Windows 只有 `taskkill /F`
pub(crate) fn terminate(pid: u32) {
    #[cfg(test)]
    tests::SIGNALLED.with(|s| s.borrow_mut().push(pid));
    #[cfg(windows)]
    let _ = quiet(&mut Command::new("taskkill"))
        .args(["/PID", &pid.to_string(), "/F"])
        .output();
    // 0 和负数指的是一整组进程，不能发
    #[cfg(unix)]
    if let Ok(pid @ 1..) = i32::try_from(pid) {
        // SAFETY: 只传整数；进程已经没了就返回错误，不用管
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

/// 测试用。mihomo 的控制接口先通、代理端口后开（见 `spawn_with`），刚起内核就连代理端口要先等它
#[cfg(test)]
pub(crate) fn wait_port(port: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 测试用，占住一个刚有人用过的端口：并行的测试在起子进程时，刚关掉的套接字在 fork 到 exec 之间还活着，
/// 一时绑不上（见 `os_port`），过一会再试。绑好的直接给出去：先绑了试试、放开再绑，中间又可能碰上一次。
/// 真被别的程序占着的，等 1 秒后给出错误
#[cfg(test)]
pub(crate) fn bind_soon<T>(bind: impl Fn() -> std::io::Result<T>) -> std::io::Result<T> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match bind() {
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            done => return done,
        }
    }
}

/// 测试用。Windows 上不能用 `kill`：runner 上那个是 Git 自带的，不认 Windows 进程号，静默失败
#[cfg(test)]
pub(crate) fn kill9(pid: u32) {
    let pid = pid.to_string();
    let out = if cfg!(windows) {
        Command::new("taskkill").args(["/F", "/PID", &pid]).output()
    } else {
        Command::new("kill").args(["-9", &pid]).output()
    }
    .unwrap();
    assert!(out.status.success(), "没杀掉 {pid}");
    std::thread::sleep(Duration::from_millis(300));
}

#[cfg(test)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    let pid = pid.to_string();
    if cfg!(windows) {
        let filter = format!("PID eq {pid}");
        let out = Command::new("tasklist")
            .args(["/FI", &filter, "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|word| word == pid)
    } else {
        let out = Command::new("kill").args(["-0", &pid]).output().unwrap();
        out.status.success()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{RunParams, build};
    use crate::store::Settings;

    thread_local! {
        /// `terminate` 收到过的 pid。stop 都在测试自己的线程里跑，按线程记录就不会和别的测试串；
        /// 不能靠替换 PATH 里的 `kill`：多线程下改环境变量会互相干扰
        pub(super) static SIGNALLED: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// 没有真实内核的环境（如 CI）直接跳过，不失败
    fn bin() -> Option<PathBuf> {
        let p = std::env::var_os("CANTABOX_MIHOMO")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/mihomo")
            });
        if p.exists() {
            Some(p)
        } else {
            eprintln!("跳过：找不到 mihomo（设置 CANTABOX_MIHOMO）");
            None
        }
    }

    struct Env {
        _d: tempfile::TempDir,
        home: PathBuf,
        cfg: PathBuf,
        params: RunParams,
        settings: Settings,
    }

    fn env() -> Env {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().to_path_buf();
        let params = RunParams {
            controller_port: free_port(),
            secret: "sek".into(),
            ..Default::default()
        };
        let settings = Settings {
            mixed_port: free_port(),
            ..Default::default()
        };
        let cfg = home.join("c.yaml");
        std::fs::write(
            &cfg,
            build("proxies: []\nrules: []\n", &settings, &params).unwrap(),
        )
        .unwrap();
        Env {
            _d: d,
            home,
            cfg,
            params,
            settings,
        }
    }

    /// 更新装在数据目录里，要盖过随程序附带的那份
    #[test]
    fn updated_kernel_wins_over_bundled() {
        let got = candidates(Some(Path::new("/app")), Path::new("/data"), "mihomo");
        assert_eq!(
            got,
            [Path::new("/data/bin/mihomo"), Path::new("/app/mihomo")]
        );
    }

    #[test]
    fn version_parses() {
        assert_eq!(
            parse_version("Mihomo Meta v1.19.35 darwin arm64 with go1.22.12 Sat Dec 12"),
            Some("1.19.35".into())
        );
        assert_eq!(parse_version("garbage"), None);
    }

    #[test]
    fn check_rejects_bad_config() {
        let Some(b) = bin() else { return };
        let e = env();
        let bad = e.home.join("bad.yaml");
        std::fs::write(&bad, "proxies:\n  - {name: a, type: naive}\n").unwrap();
        assert!(check(Flavor::Mihomo, &b, &e.home, &bad).is_err());
        assert!(check(Flavor::Mihomo, &b, &e.home, &e.cfg).is_ok());
        assert!(version(Flavor::Mihomo, &b).unwrap().starts_with("1."));
    }

    /// 开 TUN 生成的配置（含缺省 fake-ip DNS）要能过内核自检；`-t` 在非 root 下也通过（3a 设计 §6）
    #[test]
    fn check_accepts_tun_config() {
        let Some(b) = bin() else { return };
        let e = env();
        let s = Settings {
            tun: true,
            ..e.settings.clone()
        };
        let cfg = e.home.join("tun.yaml");
        std::fs::write(
            &cfg,
            build("proxies: []\nrules: []\n", &s, &e.params).unwrap(),
        )
        .unwrap();
        check(Flavor::Mihomo, &b, &e.home, &cfg).unwrap();
    }

    /// 断言失败也停掉内核：留下的会一直占着端口，Windows 的 CI 上还会拖住输出管道、让整步卡死
    struct Stopped(Kernel);
    impl Drop for Stopped {
        fn drop(&mut self) {
            self.0.stop();
        }
    }
    impl std::ops::Deref for Stopped {
        type Target = Kernel;
        fn deref(&self) -> &Kernel {
            &self.0
        }
    }
    impl std::ops::DerefMut for Stopped {
        fn deref_mut(&mut self) -> &mut Kernel {
            &mut self.0
        }
    }

    /// 节点集、规则集第一次下载完之前重载不应答（连不上的 3 秒多，不应答的 20 秒），配置却一开始就换上了：
    /// 当成失败的话，界面说还是旧订阅，内核跑着新的。前一次还没完时后一次要排队，更不能说成了
    #[test]
    fn reload_with_unreachable_providers_succeeds() {
        let Some(b) = bin() else { return };
        let e = env();
        let log = e.home.join("k.log");
        let k = Kernel::spawn(Flavor::Mihomo, &b, &e.home, &e.cfg, &e.params, &log, |_| {});
        let k = Stopped(k.unwrap());
        let nowhere = free_port();
        let cfg = |group: &str, provider: bool| {
            let mut sub = format!(
                "proxies: [{{name: a, type: direct}}]\n\
                 proxy-groups: [{{name: {group}, type: select, proxies: [a]}}]\nrules: ['MATCH,{group}']\n"
            );
            if provider {
                sub += &format!(
                    "rule-providers: {{r{group}: {{type: http, behavior: domain, interval: 86400, url: 'http://127.0.0.1:{nowhere}/'}}}}\n"
                );
            }
            let path = e.home.join(format!("{group}.yaml"));
            std::fs::write(&path, build(&sub, &e.settings, &e.params).unwrap()).unwrap();
            path
        };
        let has = |group: &str| k.api.proxies().unwrap()["proxies"][group].is_object();
        k.api.reload(&cfg("G1", true)).unwrap();
        assert!(has("G1"));

        let (api, slow) = (k.api.clone(), cfg("G2", true));
        let first = std::thread::spawn(move || {
            let body = serde_json::json!({ "path": slow.to_string_lossy() }).to_string();
            let put = api.agent_with(None).put(&api.url("/configs?force=true"));
            api.send(put, &body)
        });
        assert!((0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            has("G2")
        }));
        k.api.reload(&cfg("G3", false)).unwrap();
        assert!(has("G3") && !has("G2"));
        first.join().unwrap().unwrap();
        assert!(has("G3") && !has("G2"));
    }

    #[test]
    fn spawn_reload_stop() {
        let Some(b) = bin() else { return };
        let e = env();
        let k = Kernel::spawn(
            Flavor::Mihomo,
            &b,
            &e.home,
            &e.cfg,
            &e.params,
            &e.home.join("k.log"),
            |_| {},
        );
        let mut k = Stopped(k.unwrap());
        assert!(k.api.alive());
        assert!(!k.exited());
        let cfg2 = e.home.join("c2.yaml");
        std::fs::write(
            &cfg2,
            build("proxies: []\nrules: []\n", &e.settings, &e.params).unwrap(),
        )
        .unwrap();
        k.api.reload(&cfg2).unwrap();
        assert!(k.api.reload(&e.home.join("nope.yaml")).is_err());
        assert!(k.api.alive(), "重载失败后旧配置应继续生效");
        k.api.set_mode("global").unwrap();
        assert!(k.api.proxies().unwrap().get("proxies").is_some());
        k.stop();
        assert!(!k.api.alive());
    }

    #[test]
    fn adopt_after_owner_dropped() {
        let Some(b) = bin() else { return };
        let e = env();
        let k = Kernel::spawn(
            Flavor::Mihomo,
            &b,
            &e.home,
            &e.cfg,
            &e.params,
            &e.home.join("k.log"),
            |_| {},
        )
        .unwrap();
        let info = k.proc_ref();
        assert_eq!(info.port, e.params.controller_port);
        std::mem::forget(k); // 模拟托盘被杀：内核仍在跑
        let wrong = crate::store::ProcRef {
            secret: "bad".into(),
            ..info.clone()
        };
        assert!(Kernel::adopt(Flavor::Mihomo, &wrong, None).is_none());
        let mut k2 = Kernel::adopt(Flavor::Mihomo, &info, None).expect("应接管仍在运行的内核");
        assert!(!k2.exited());
        k2.stop();
        assert!(!k2.api.alive());
        assert!(k2.exited());
    }

    fn singbox() -> Option<PathBuf> {
        let p = std::env::var_os("CANTABOX_SINGBOX")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/sing-box")
            });
        if p.exists() {
            Some(p)
        } else {
            eprintln!("跳过：找不到 sing-box（设置 CANTABOX_SINGBOX）");
            None
        }
    }

    #[test]
    fn singbox_check_and_spawn() {
        let Some(b) = singbox() else { return };
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        let params = RunParams {
            controller_port: free_port(),
            secret: "sek".into(),
            ..Default::default()
        };
        let cfg = home.join("sb.json");
        let good = format!(
            r#"{{"log":{{"level":"warn"}},"outbounds":[{{"type":"direct","tag":"d"}}],"experimental":{{"clash_api":{{"external_controller":"127.0.0.1:{}","secret":"sek"}}}}}}"#,
            params.controller_port
        );
        std::fs::write(&cfg, good).unwrap();
        check(Flavor::SingBox, &b, home, &cfg).unwrap();
        let k = Kernel::spawn(
            Flavor::SingBox,
            &b,
            home,
            &cfg,
            &params,
            &home.join("sb.log"),
            |_| {},
        );
        let mut k = Stopped(k.unwrap());
        assert!(k.api.alive());
        k.stop();
        assert!(!k.api.alive());
        let bad = home.join("bad.json");
        std::fs::write(&bad, r#"{"outbounds":[{"type":"nope"}]}"#).unwrap();
        let e = check(Flavor::SingBox, &b, home, &bad).unwrap_err().why;
        assert!(!e.contains('\x1b'), "报错里不能带 ANSI 颜色码：{e:?}");
    }

    /// 自检被杀掉（内存不够、注销）说明不了配置对不对
    #[cfg(unix)]
    #[test]
    fn a_killed_check_does_not_blame_the_config() {
        let d = tempfile::tempdir().unwrap();
        for (i, (line, bad)) in [("exit 1", true), ("kill -9 $$", false)]
            .into_iter()
            .enumerate()
        {
            let sh = d.path().join(i.to_string());
            // 让子进程去写：自己开着写的话，别的测试这时起的子进程会带走一份，Linux 上就执行不了（ETXTBSY）
            let write = r#"printf '#!/bin/sh\n%s\n' "$1" >"$0" && chmod +x "$0""#;
            let mut cmd = Command::new("/bin/sh");
            let wrote = cmd.args(["-c", write]).arg(&sh).arg(line).status();
            assert!(wrote.unwrap().success());
            let e = check(Flavor::Mihomo, &sh, d.path(), &sh).unwrap_err();
            assert_eq!(e.bad_config, bad, "{line}：{e:?}");
        }
    }

    /// 服务（root）起内核时不继承自己的环境，只给 HOME（3a 设计 §4.2）；Linux 另给固定的 PATH（3b）
    #[cfg(unix)]
    #[test]
    fn clean_env_leaves_only_home() {
        use std::os::unix::fs::PermissionsExt;
        // `/usr/bin/env` 不认内核参数（`-d` 是非法选项），用一个忽略参数的脚本转一手；
        // sh 自己会补 PWD、SHLVL，过滤掉
        let d = tempfile::tempdir().unwrap();
        let sh = d.path().join("env.sh");
        std::fs::write(&sh, "#!/bin/sh\nexec /usr/bin/env\n").unwrap();
        std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = d.path().join("home");
        let cfg = home.join("c");
        let vars = |clean| {
            let out = kernel_command(Flavor::Mihomo, &sh, &home, &cfg, clean)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .filter(|l| !["PWD=", "SHLVL=", "_="].iter().any(|p| l.starts_with(p)))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let mut want = vec![format!("HOME={}", home.display())];
        if cfg!(target_os = "linux") {
            want.push("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
        }
        let mut got = vars(true);
        got.sort();
        want.sort();
        assert_eq!(got, want);
        // 对照：不清环境时父进程的变量都在，上面的断言不是因为脚本本来就看不到环境
        assert!(vars(false).iter().any(|l| l.starts_with("PATH=")));
    }

    /// 几处都有内核：版本高的赢，一样高或都报不出版本时用排在前面的（数据目录）
    #[cfg(unix)]
    #[test]
    fn newest_kernel_wins() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        // 假内核：打印版本号的脚本；"" = 跑得起但报不出版本；None = 没有这个文件
        let fake = |name: String, version: Option<&str>| {
            let p = d.path().join(name);
            if let Some(v) = version {
                let line = match v {
                    "" => "exit 1".to_string(),
                    v => format!("echo 'Mihomo Meta v{v} darwin'"),
                };
                std::fs::write(&p, format!("#!/bin/sh\n{line}\n")).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        };
        // （数据目录的，随包的，选中第几个）
        for (i, (data, bundled, want)) in [
            (Some("1.19.34"), Some("1.19.35"), Some(1)),
            (Some("1.19.36"), Some("1.19.35"), Some(0)),
            (Some("1.19.35"), Some("1.19.35"), Some(0)),
            (Some("1.14.9"), Some("1.14.11"), Some(1)),
            (Some(""), Some("1.0.0"), Some(1)),
            (Some("1.0.0"), Some(""), Some(0)),
            (Some(""), Some(""), Some(0)),
            (None, Some("1.0.0"), Some(1)),
            (Some("1.0.0"), None, Some(0)),
            (None, None, None),
        ]
        .into_iter()
        .enumerate()
        {
            let paths = [
                fake(format!("data{i}"), data),
                fake(format!("bundled{i}"), bundled),
            ];
            let want = want.map(|n: usize| paths[n].clone());
            assert_eq!(
                pick_newest(Flavor::Mihomo, &paths),
                want,
                "{data:?} {bundled:?}"
            );
        }
    }

    /// Linux、Windows 包里地理数据就在程序旁边，macOS 在 `Contents/Resources`
    #[test]
    fn geo_dir_beside_exe() {
        for (dirs, want) in [
            (&["app/bin/geo"][..], Some("app/bin/geo")),
            (&["app/Resources/geo"], Some("app/Resources/geo")),
            (&["app/bin/geo", "app/Resources/geo"], Some("app/bin/geo")),
            (&[], None),
        ] {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("app/bin")).unwrap();
            for dir in dirs {
                std::fs::create_dir_all(d.path().join(dir)).unwrap();
            }
            let got = geo_dir_for(&d.path().join("app/bin/cantabox-gui"));
            assert_eq!(got, want.map(|w| d.path().join(w)), "{dirs:?}");
        }
    }

    /// 缺的、比随包旧的换成随包的；比随包新的（mihomo 自己更新过的）不动
    #[test]
    fn geodata_is_seeded_but_never_downgraded() {
        let d = tempfile::tempdir().unwrap();
        let (from, home) = (d.path().join("geo"), d.path().join("mihomo"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        // 没有随包数据（开发时直接跑）：什么都不做
        seed_geodata(&d.path().join("absent"), &home).unwrap();
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);

        let at = |p: std::path::PathBuf, body: &str, secs: u64| {
            std::fs::write(&p, body).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        for name in ["missing", "older", "newer"] {
            at(from.join(name), "bundled", 2000);
        }
        at(home.join("older"), "mine", 1000);
        at(home.join("newer"), "mine", 3000);
        // 还在跑的内核开着旧文件：换文件不能就地改它
        let mut held = std::fs::File::open(home.join("older")).unwrap();
        seed_geodata(&from, &home).unwrap();

        let read = |n: &str| std::fs::read_to_string(home.join(n)).unwrap();
        assert_eq!(
            [read("missing"), read("older"), read("newer")],
            ["bundled", "bundled", "mine"]
        );
        let mut old = String::new();
        std::io::Read::read_to_string(&mut held, &mut old).unwrap();
        assert_eq!(old, "mine");
        // 不留临时文件
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 3);
    }

    #[test]
    fn find_binary_reports_label() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        // 仅在没有任何真实 sing-box 可找时才有意义；env 指向不存在的路径，其余位置默认也没有
        let e = find_binary(Flavor::SingBox, &store);
        if let Err(msg) = e {
            assert!(
                msg.contains("sing-box") && msg.contains("CANTABOX_SINGBOX"),
                "{msg}"
            );
        }
    }

    /// 假内核接口：按顺序回固定应答，把请求行发回给测试
    pub(crate) fn fake_api(
        replies: Vec<(u16, &'static str)>,
    ) -> (Api, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in replies {
                let (mut c, _) = l.accept().unwrap();
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap();
                // 读完整个请求再关，否则对端可能收到 RST
                let (mut h, mut body_len) = (String::new(), 0);
                while r.read_line(&mut h).unwrap() > 2 {
                    if let Some(n) = h.to_lowercase().strip_prefix("content-length:") {
                        body_len = n.trim().parse().unwrap();
                    }
                    h.clear();
                }
                r.read_exact(&mut vec![0; body_len]).unwrap();
                tx.send(first).unwrap();
                write!(
                    c,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let api = Api {
            port,
            secret: "sek".into(),
        };
        (api, rx)
    }

    #[test]
    fn group_delay_cases() {
        let (api, rx) = fake_api(vec![
            (200, r#"{"a":12,"组 b":0}"#),
            (200, "{}"),
            (504, r#"{"message":"get delay: all proxies timeout"}"#),
            (404, r#"{"message":"Resource not found"}"#),
        ]);
        let d = api.group_delay("香港/组", "http://x/204", 5000).unwrap();
        assert_eq!((d.get("a"), d.get("组 b")), (Some(&12), Some(&0)));
        let line = rx.recv().unwrap();
        assert!(
            line.starts_with(
                "GET /group/%E9%A6%99%E6%B8%AF%2F%E7%BB%84/delay?url=http%3A%2F%2Fx%2F204&timeout=5000 "
            ),
            "{line}"
        );
        // 整组超时：sing-box 回 200 {}，mihomo 回 504
        assert!(api.group_delay("g", "u", 1).unwrap().is_empty());
        assert!(api.group_delay("g", "u", 1).unwrap().is_empty());
        assert!(api.group_delay("g", "u", 1).is_err());
    }

    #[test]
    fn node_delay_cases() {
        let (api, rx) = fake_api(vec![
            (200, r#"{"delay":12}"#),
            (200, r#"{"delay":34}"#),
            (503, r#"{"message":"An error occurred in the delay test"}"#),
            (504, r#"{"message":"Timeout"}"#),
            (404, r#"{"message":"Resource not found"}"#),
        ]);
        let test = |set, name| api.node_delay(set, name, "http://x/204", 5000);
        assert_eq!(test(None, "港/1"), Ok(Some(12)));
        assert_eq!(test(Some("集 a"), "港/1"), Ok(Some(34)));
        for path in [
            "/proxies/%E6%B8%AF%2F1/delay",
            "/providers/proxies/%E9%9B%86%20a/%E6%B8%AF%2F1/healthcheck",
        ] {
            let line = rx.recv().unwrap();
            let want = format!("GET {path}?url=http%3A%2F%2Fx%2F204&timeout=5000 ");
            assert!(line.starts_with(&want), "{line}");
        }
        // 连不上 503、超时 504，都是“没测通”；别的是真出错
        assert_eq!(test(None, "a"), Ok(None));
        assert_eq!(test(None, "a"), Ok(None));
        assert!(test(None, "a").is_err());
    }

    /// 更新失败时内核把原因写在正文里，要能给用户看到
    #[test]
    fn update_provider_cases() {
        let (api, rx) = fake_api(vec![
            (204, ""),
            (503, r#"{"message":"404 File not found"}"#),
            (404, "x"),
        ]);
        let update = |kind| api.update_provider(kind, "集/a");
        assert_eq!(update("rules"), Ok(()));
        assert!(
            rx.recv()
                .unwrap()
                .starts_with("PUT /providers/rules/%E9%9B%86%2Fa ")
        );
        assert_eq!(update("proxies"), Err("404 File not found".into()));
        assert!(update("proxies").unwrap_err().contains("404"));
    }

    /// 节点集里的节点不在 `/proxies` 里，要从 `/providers/proxies` 并进来；
    /// 那里还混着每个策略组各一份的 `Compatible`，不是真的集（7a 计划的实测）
    #[test]
    fn set_nodes_are_merged_from_real_mihomo() {
        let Some(bin) = bin() else { return };
        let (_d, mut k, _) = real_mihomo(
            &bin,
            "proxies: [{name: a, type: direct}]\n\
             proxy-providers: {S: {type: inline, payload: [{name: 集内, type: direct}]}}\n\
             proxy-groups: [{name: G, type: select, proxies: [a], use: [S]}]\n\
             rules: ['MATCH,G']\n",
        );
        let nodes = k.api.nodes().unwrap();
        let of = |v: &serde_json::Value, name: &str| v["proxies"][name].clone();
        assert_eq!(of(&nodes.proxies, "集内")["provider-name"], "S");
        assert_eq!(of(&nodes.proxies, "a")["type"], "Direct");
        assert_eq!(of(&nodes.proxies, "G")["now"], "a", "原来的不能被盖掉");
        let sets: Vec<&String> = nodes.sets.as_object().unwrap().keys().collect();
        assert_eq!(sets, ["S"]);

        let url = no_content();
        assert!(matches!(
            k.api.node_delay(Some("S"), "集内", &url, 2000),
            Ok(Some(_))
        ));
        let history = of(&k.api.nodes().unwrap().proxies, "集内")["history"].clone();
        assert_eq!(history.as_array().unwrap().len(), 1, "{history}");
        assert_eq!(k.api.update_provider("proxies", "S"), Ok(()));
        assert!(k.api.update_provider("proxies", "没有").is_err());
        k.stop();
    }

    #[test]
    fn traffic_streams_lines() {
        use std::io::BufRead;
        let (api, rx) = fake_api(vec![(
            200,
            "{\"up\":1,\"down\":2}\n{\"up\":3,\"down\":4}\n",
        )]);
        let lines: Vec<String> = api.traffic().unwrap().lines().map(Result::unwrap).collect();
        assert_eq!(lines.len(), 2);
        assert!(rx.recv().unwrap().starts_with("GET /traffic "));
    }

    /// 起一个真内核，配置由 `text` 给
    fn real_with(
        flavor: Flavor,
        bin: &Path,
        text: impl FnOnce(&Settings, &RunParams) -> String,
    ) -> (tempfile::TempDir, Stopped, u16) {
        let d = tempfile::tempdir().unwrap();
        let params = RunParams {
            controller_port: free_port(),
            secret: "sek".into(),
            ..Default::default()
        };
        let settings = Settings {
            mixed_port: free_port(),
            ..Default::default()
        };
        let cfg = d.path().join("c.conf");
        std::fs::write(&cfg, text(&settings, &params)).unwrap();
        let log = d.path().join("k.log");
        let k = Stopped(Kernel::spawn(flavor, bin, d.path(), &cfg, &params, &log, |_| {}).unwrap());
        assert!(
            wait_port(settings.mixed_port),
            "{flavor:?} 混合端口没开：{}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        (d, k, settings.mixed_port)
    }

    fn real_mihomo(bin: &Path, sub: &str) -> (tempfile::TempDir, Stopped, u16) {
        real_with(Flavor::Mihomo, bin, |s, p| build(sub, s, p).unwrap())
    }

    /// 组 `G` 里是直连和一个连不上的 socks5，规则兜底走 `G`
    fn real(flavor: Flavor, bin: &Path) -> (tempfile::TempDir, Stopped, u16) {
        if flavor == Flavor::Mihomo {
            return real_mihomo(
                bin,
                "proxies: [{name: dead, type: socks5, server: 127.0.0.1, port: 1}]\n\
                 proxy-groups: [{name: G, type: select, proxies: [DIRECT, dead]}]\n\
                 rule-providers: {p: {type: inline, behavior: domain, payload: [a.invalid]}}\n\
                 rules: ['RULE-SET,p,DIRECT', 'MATCH,G']\n",
            );
        }
        real_with(flavor, bin, |settings, params| {
            serde_json::json!({
                "log": {"level": "warn"},
                "experimental": {"clash_api": {
                    "external_controller": format!("127.0.0.1:{}", params.controller_port),
                    "secret": "sek",
                }},
                "inbounds": [{"type": "mixed", "tag": "in", "listen": "127.0.0.1",
                    "listen_port": settings.mixed_port}],
                "outbounds": [
                    {"type": "selector", "tag": "G", "outbounds": ["direct", "dead"]},
                    {"type": "direct", "tag": "direct"},
                    {"type": "socks", "tag": "dead", "server": "127.0.0.1", "server_port": 1},
                ],
                "route": {"rules": [{"domain": ["a.invalid"], "outbound": "G"}]},
            })
            .to_string()
        })
    }

    /// 只回 204 的本机网站，当测速目标，不访问外网
    fn no_content() -> String {
        use std::io::{Read, Write};
        let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/", web.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for mut c in web.incoming().flatten() {
                let _ = c.read(&mut [0u8; 1024]);
                let _ = c.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            }
        });
        url
    }

    fn real_kernels() -> impl Iterator<Item = (Flavor, PathBuf, &'static str)> {
        [
            (Flavor::Mihomo, bin(), "DIRECT"),
            (Flavor::SingBox, singbox(), "direct"),
        ]
        .into_iter()
        .filter_map(|(f, b, direct)| Some((f, b?, direct)))
    }

    /// 两个内核测速和“流量”的应答形状（4a 设计 §4）
    #[test]
    fn delays_and_traffic_against_real_kernels() {
        use std::io::BufRead;
        let url = no_content();
        for (flavor, bin, direct) in real_kernels() {
            let (_d, mut k, _) = real(flavor, &bin);
            // 平时几毫秒；CI 的机器偶尔会卡上几秒
            const LIMIT: u32 = 10_000;
            let delays = k.api.group_delay("G", &url, LIMIT).unwrap();
            assert!(delays.contains_key(direct), "{delays:?}");
            assert!(!delays.contains_key("dead"), "{delays:?}");
            let one = |name| k.api.node_delay(None, name, &url, LIMIT);
            assert!(matches!(one(direct), Ok(Some(_))), "{flavor:?}");
            assert_eq!(one("dead"), Ok(None), "{flavor:?}");
            assert!(one("没有").is_err(), "{flavor:?}");
            let nodes = k.api.nodes().unwrap();
            assert!(nodes.proxies["proxies"][direct].is_object());
            assert_eq!(nodes.sets, serde_json::json!({}), "{flavor:?}");
            let line = k.api.traffic().unwrap().lines().next().unwrap().unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(v["up"].is_u64() && v["down"].is_u64(), "{line}");
            // 第一行恒为 0
            let mut lines = k.api.memory().unwrap().lines();
            let used = lines.nth(1).unwrap().unwrap();
            assert!(
                crate::ui::live::memory(&used).is_some(),
                "{flavor:?} {used}"
            );
            k.stop();
        }
    }

    /// 订阅带几万条规则时 `/rules` 应答超过 10 MiB（HTTP 库的缺省上限），规则页整页读不出来
    #[test]
    fn large_responses_are_read_whole() {
        use std::io::{Read, Write};
        const LEN: usize = 11 << 20;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 1024]);
            let body = format!(r#"{{"payload":"{}"}}"#, "a".repeat(LEN));
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body.as_bytes());
        });
        let api = Api {
            port,
            secret: "s".into(),
        };
        let v = api.rules().unwrap();
        assert_eq!(v["payload"].as_str().unwrap().len(), LEN);
    }

    #[test]
    fn connection_rule_and_log_requests() {
        use std::io::BufRead;
        let (api, rx) = fake_api(vec![
            (200, r#"{"connections":null}"#),
            (204, ""),
            (200, r#"{"rules":[]}"#),
            (200, "{\"type\":\"info\"}\n{\"type\":\"error\"}\n"),
            (401, r#"{"message":"Unauthorized"}"#),
        ]);
        let first = || rx.recv().unwrap();
        assert!(api.connections().unwrap()["connections"].is_null());
        assert!(first().starts_with("GET /connections "));
        api.close_connection("a b/c").unwrap();
        assert!(first().starts_with("DELETE /connections/a%20b%2Fc "));
        assert!(api.rules().unwrap()["rules"].is_array());
        assert!(first().starts_with("GET /rules "));
        assert_eq!(api.logs("debug").unwrap().lines().count(), 2);
        assert!(first().starts_with("GET /logs?level=debug "));
        assert!(api.logs("info").is_err());
    }

    /// 收到什么就原样发回，记下都收到过什么。只能听 `::1`：内核往外发 UDP 用的是同时管两族的通配套接字，
    /// 系统随机给它的端口号不避开 IPv4 上已经有人占着的（macOS 实测）。应答方在 127.0.0.1 的话，
    /// 回包会被别的测试占着的同一个号收走，等多久都等不到
    fn udp_echo() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let s = std::net::UdpSocket::bind("[::1]:0").unwrap();
        let port = s.local_addr().unwrap().port();
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = got.clone();
        std::thread::spawn(move || {
            let mut b = [0; 1024];
            while let Ok((n, from)) = s.recv_from(&mut b) {
                let text = String::from_utf8_lossy(&b[..n]).into_owned();
                seen.lock().unwrap().push(text);
                let _ = s.send_to(&b[..n], from);
            }
        });
        (port, got)
    }

    /// 从 `host` 直接往 SOCKS 端口发一个 UDP 包（不经 UDP ASSOCIATE），要它转给 `[::1]:to`。返回 `wait` 之内有没有回包
    fn socks_udp(host: &str, port: u16, to: u16, text: &str, wait: Duration) -> bool {
        let Ok(s) = std::net::UdpSocket::bind((host, 0)) else {
            return false; // 这台机器没有这个地址
        };
        s.set_read_timeout(Some(wait)).unwrap();
        let mut m = vec![0, 0, 0, 4];
        m.extend(std::net::Ipv6Addr::LOCALHOST.octets());
        m.extend(to.to_be_bytes());
        m.extend(text.as_bytes());
        let _ = s.send_to(&m, (host, port));
        let mut b = [0; 1024];
        s.recv(&mut b)
            .is_ok_and(|n| b[..n].ends_with(text.as_bytes()))
    }

    /// 代理端口有没有理会这个 TCP 连接
    fn answers(host: &str, port: u16, hello: &[u8]) -> bool {
        use std::io::{Read, Write};
        let Ok(mut s) = std::net::TcpStream::connect((host, port)) else {
            return false;
        };
        // 平时不到半秒；CI 的机器偶尔会卡上几秒
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(hello).is_ok() && s.read(&mut [0; 64]).is_ok_and(|n| n > 0)
    }

    /// 对局域网开着时，公网 IPv6 来源的 TCP、UDP 都不转发，本机和局域网的 IPv4 照常。全局、直连模式不看规则，
    /// 三种模式都要试。`::1` 扮演公网来源；万一又监听通配地址，换成只听 `::1` 并且不放行它，测试也不会真的
    /// 对外开代理。127.0.0.2 扮演局域网地址，macOS 上绑不上，只看它不连累别的
    #[test]
    fn lan_forwards_nothing_from_ipv6() {
        let Some(bin) = bin() else { return };
        const SOCKS: &[u8] = &[5, 1, 0];
        const HTTP: &[u8] = b"GET http://127.0.0.1:1/ HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut inside = vec!["127.0.0.1"];
        if std::net::TcpListener::bind("127.0.0.2:0").is_ok() {
            inside.push("127.0.0.2");
        }
        let (to, got) = udp_echo();
        for mode in ["rule", "global", "direct"] {
            let mut e = env();
            e.params.lan = vec!["127.0.0.2".parse().unwrap()];
            let s = Settings {
                allow_lan: true,
                mode: mode.into(),
                http_port: free_port(),
                socks_port: free_port(),
                ..e.settings
            };
            let text = build("proxies: []\nrules: ['MATCH,DIRECT']\n", &s, &e.params)
                .unwrap()
                .replace("bind-address: '*'", "bind-address: '[::1]'")
                .replace("::1/128", "::2/128");
            std::fs::write(&e.cfg, text).unwrap();
            let log = e.home.join("k.log");
            let k = Kernel::spawn(
                Flavor::Mihomo,
                &bin,
                &e.home,
                &e.cfg,
                &e.params,
                &log,
                |_| {},
            );
            let _k = Stopped(k.unwrap());
            for port in s.ports() {
                wait_port(port); // 没开的话由下面的断言说清是哪一样
            }
            for port in [s.mixed_port, s.socks_port] {
                assert!(!answers("::1", port, SOCKS), "{mode} TCP");
                socks_udp("::1", port, to, "outside", Duration::from_millis(500));
                assert!(
                    !got.lock().unwrap().contains(&"outside".into()),
                    "{mode} {port}：公网来源的 UDP 被转发了"
                );
                for ip in &inside {
                    assert!(answers(ip, port, SOCKS), "{mode} {ip} TCP");
                    let long = Duration::from_secs(5);
                    assert!(socks_udp(ip, port, to, "inside", long), "{mode} {ip} UDP");
                }
            }
            assert!(!answers("::1", s.http_port, HTTP), "{mode} HTTP");
            for ip in &inside {
                assert!(answers(ip, s.http_port, HTTP), "{mode} {ip} HTTP");
            }
        }
    }

    #[test]
    fn os_port_is_free_for_udp_too() {
        // 先占一批 UDP 端口把撞上的机会抬高：只查 TCP 的话五千次里约二十次撞上
        let _busy: Vec<_> = (0..64)
            .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
            .collect();
        // 一时绑不上的等一下就好（见 `bind_soon`）；仍不要求一个都没有：并行的测试可能正好把它占住了
        let taken = |port| {
            let at = ("127.0.0.1", port);
            bind_soon(|| std::net::TcpListener::bind(at)).is_err()
                || bind_soon(|| std::net::UdpSocket::bind(at)).is_err()
        };
        let bad = (0..5000).filter(|_| taken(os_port())).count();
        assert!(bad < 5, "{bad}");
    }

    /// 两个内核“连接、规则、日志”的应答形状（4b 设计 §3）：界面按这些字段解析
    #[test]
    fn connections_rules_and_logs_against_real_kernels() {
        use std::io::{BufRead, Read, Write};
        // 收下请求但不回应，连接就一直挂在内核的列表里
        let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let web_port = web.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for mut c in web.incoming().flatten() {
                let _ = c.read(&mut [0u8; 1024]);
                held.push(c);
            }
        });
        for (flavor, bin, _) in real_kernels() {
            let (_d, mut k, mixed) = real(flavor, &bin);
            let request = || {
                let mut c = std::net::TcpStream::connect(("127.0.0.1", mixed)).unwrap();
                write!(
                    c,
                    "GET http://127.0.0.1:{web_port}/ HTTP/1.1\r\nHost: 127.0.0.1:{web_port}\r\n\r\n"
                )
                .unwrap();
                c
            };
            // mihomo 要到第一行日志才回响应头，读流得先在别的线程里挂着
            let (tx, rx) = std::sync::mpsc::channel();
            let api = k.api.clone();
            std::thread::spawn(move || {
                let line = api.logs("info").unwrap().lines().next().unwrap().unwrap();
                let _ = tx.send(line);
            });
            let mut held = Vec::new();
            let line = (0..25)
                .find_map(|_| {
                    held.push(request());
                    rx.recv_timeout(Duration::from_millis(200)).ok()
                })
                .expect("应当读到一行日志");
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(v["type"].is_string() && v["payload"].is_string(), "{line}");

            let list = || {
                k.api.connections().unwrap()["connections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            };
            // 第一行日志可能是加载时打的：mihomo 加载完规则集、节点集之前，进来的请求一律回 502，
            // 不会挂着（实测）。所以不够就接着发，要两个：断开一个时看得出另一个没跟着断
            for _ in 0..50 {
                if list().len() >= 2 {
                    break;
                }
                held.push(request());
                std::thread::sleep(Duration::from_millis(100));
            }
            let c = list()
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("应当有活动连接（{flavor:?}，首行日志 {line}）"));
            for key in ["id", "rule", "start"] {
                assert!(c[key].is_string(), "{key}: {c}");
            }
            assert!(c["upload"].is_u64() && c["download"].is_u64(), "{c}");
            assert!(c["chains"].is_array(), "{c}");
            assert_eq!(
                c["metadata"]["destinationPort"],
                web_port.to_string(),
                "{c}"
            );
            let ids = || -> Vec<_> { list().iter().map(|c| c["id"].clone()).collect() };
            let mut rest = ids();
            rest.retain(|id| *id != c["id"]);
            assert!(!rest.is_empty());
            k.api.close_connection(c["id"].as_str().unwrap()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            // 按编号比，不比个数：刚发的请求可能这时才登记上
            let now = ids();
            assert!(!now.contains(&c["id"]), "没断开");
            assert!(rest.iter().all(|id| now.contains(id)), "别的也断了");

            let rules = k.api.rules().unwrap();
            let r = &rules["rules"][0];
            for key in ["type", "payload", "proxy"] {
                assert!(r[key].is_string(), "{key}: {rules}");
            }
            let providers = k.api.rule_providers().unwrap();
            if flavor == Flavor::Mihomo {
                assert_eq!(r["type"], "RuleSet", "{rules}");
                assert_eq!(providers["providers"]["p"]["ruleCount"], 1, "{providers}");
            }
            k.stop();
        }
    }

    #[test]
    fn stop_does_not_signal_a_dead_adopted_pid() {
        // 接管来的内核死了以后 pid 可能已被别的进程复用：控制接口不应答就不能再按 pid 终止
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        let mut k = Kernel {
            flavor: Flavor::Mihomo,
            api: Api {
                port: free_port(),
                secret: "sek".into(),
            },
            pid: other.id(),
            child: None,
            svc: None,
        };
        k.stop();
        std::thread::sleep(Duration::from_millis(200));
        assert!(other.try_wait().unwrap().is_none(), "无关进程被误杀");
        let _ = other.kill();
        let _ = other.wait();
    }

    /// 子进程已被 `exited()` 回收：pid 可能已被别的进程复用，`stop` 不能再按 pid 发信号（设计 §7）
    #[cfg(unix)]
    #[test]
    fn stop_does_not_signal_a_reaped_owned_child() {
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut k = Kernel {
            flavor: Flavor::Mihomo,
            api: Api {
                port: free_port(),
                secret: "sek".into(),
            },
            pid,
            child: Some(child),
            svc: None,
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !k.exited() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(k.exited(), "子进程应已退出并被回收");
        k.stop();
        SIGNALLED.with(|s| assert!(!s.borrow().contains(&pid), "对已回收的 pid 发了信号"));
    }

    /// 测试中途失败也不留下孤儿内核（服务那头的）
    #[cfg(unix)]
    struct StopSvc(PathBuf);
    #[cfg(unix)]
    impl Drop for StopSvc {
        fn drop(&mut self) {
            let _ = crate::service::call(&self.0, &crate::service::Req::Stop);
        }
    }

    #[cfg(unix)]
    fn svc_running(socket: &Path) -> bool {
        match crate::service::call(socket, &crate::service::Req::Status).unwrap() {
            crate::service::Resp::Status { running, .. } => running,
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn service_kernel_spawn_reload_stop() {
        let Some((_d, o)) = crate::service::testing::start() else {
            return;
        };
        let _g = StopSvc(o.socket.clone());
        let e = env();
        let cfg = std::fs::read_to_string(&e.cfg).unwrap();
        let mut k = Kernel::spawn_in_service(Flavor::Mihomo, &o.socket, &cfg, &e.params).unwrap();
        assert!(k.in_service());
        assert!(k.api.alive());
        assert!(!k.exited());
        assert!(svc_running(&o.socket));
        // 服务位置的重载：读文件发给服务；坏的路径只报错，旧配置继续生效
        let cfg2 = e.home.join("c2.yaml");
        std::fs::write(
            &cfg2,
            build("proxies: []\nrules: []\n", &e.settings, &e.params).unwrap(),
        )
        .unwrap();
        k.reload(&cfg2).unwrap();
        assert!(k.reload(&e.home.join("nope.yaml")).is_err());
        assert!(k.api.alive());
        k.stop();
        assert!(!k.api.alive());
        assert!(k.exited());
        assert!(!svc_running(&o.socket));
    }

    #[cfg(unix)]
    #[test]
    fn adopt_service_kernel_and_stop_via_service() {
        let Some((_d, o)) = crate::service::testing::start() else {
            return;
        };
        let _g = StopSvc(o.socket.clone());
        let e = env();
        let cfg = std::fs::read_to_string(&e.cfg).unwrap();
        let k = Kernel::spawn_in_service(Flavor::Mihomo, &o.socket, &cfg, &e.params).unwrap();
        let info = k.proc_ref();
        std::mem::forget(k); // 模拟托盘被杀：服务和内核仍在
        let mut k2 =
            Kernel::adopt(Flavor::Mihomo, &info, Some(&o.socket)).expect("应接管服务里的内核");
        assert!(k2.in_service());
        k2.stop();
        assert!(!k2.api.alive());
        assert!(
            !svc_running(&o.socket),
            "应经服务停止，而不是 kill root 的进程"
        );
    }

    /// 服务位置的内核在不在跑以服务的 Status 为准：本机控制接口一次没应答（负载高、换页）不能当成死了，
    /// 否则引擎会把好好的 root TUN 内核停掉
    #[cfg(unix)]
    #[test]
    fn service_kernel_liveness_follows_service_status() {
        let Some((_d, o)) = crate::service::testing::start() else {
            return;
        };
        let _g = StopSvc(o.socket.clone());
        let e = env();
        let cfg = std::fs::read_to_string(&e.cfg).unwrap();
        let mut k = Kernel::spawn_in_service(Flavor::Mihomo, &o.socket, &cfg, &e.params).unwrap();
        k.api.port = free_port(); // 控制接口“没应答”
        assert!(!k.exited(), "服务说它在跑，就没退出");
        Command::new("kill")
            .args(["-9", &k.pid().to_string()])
            .status()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !k.exited() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(k.exited());
    }

    /// 服务一次只管一个内核：新内核起来后，旧句柄的 stop 不能把新的停掉
    #[cfg(unix)]
    #[test]
    fn stale_service_handle_does_not_stop_newer_kernel() {
        let Some((_d, o)) = crate::service::testing::start() else {
            return;
        };
        let _g = StopSvc(o.socket.clone());
        let e = env();
        let cfg = std::fs::read_to_string(&e.cfg).unwrap();
        let mut old = Kernel::spawn_in_service(Flavor::Mihomo, &o.socket, &cfg, &e.params).unwrap();
        let p2 = RunParams {
            controller_port: free_port(),
            secret: "sek2".into(),
            ..Default::default()
        };
        let cfg2 = build("proxies: []\nrules: []\n", &e.settings, &p2).unwrap();
        let new = Kernel::spawn_in_service(Flavor::Mihomo, &o.socket, &cfg2, &p2).unwrap();
        old.stop();
        assert!(new.api.alive(), "过时句柄停掉了新内核");
        assert!(svc_running(&o.socket));
    }

    #[cfg(unix)]
    #[test]
    fn spawn_in_service_without_service_reports_it() {
        let d = tempfile::tempdir().unwrap();
        let e = env();
        let spawn = |socket: &Path| {
            Kernel::spawn_in_service(Flavor::Mihomo, socket, "", &e.params)
                .err()
                .expect("没有服务应当失败")
        };
        let missing = spawn(&d.path().join("none.sock"));
        // 残留的套接字文件：绑定后丢弃监听者，文件还在但没人应答
        let stale = d.path().join("stale.sock");
        drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
        let stale = spawn(&stale);
        assert!(
            missing.starts_with("TUN 服务") && missing.contains("未安装"),
            "{missing}"
        );
        assert!(
            stale.starts_with("TUN 服务") && stale.contains("没有响应"),
            "{stale}"
        );
        assert_ne!(missing, stale);
    }

    /// 协议版本不符、套接字属于别人这两种状态的文案（用假服务和 0 权限的套接字造出来）
    #[cfg(unix)]
    #[test]
    fn spawn_in_service_reports_outdated_and_other_user() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let e = env();
        let spawn = |socket: &Path| {
            Kernel::spawn_in_service(Flavor::Mihomo, socket, "", &e.params)
                .err()
                .expect("服务不可用应当失败")
        };
        let old = d.path().join("old.sock");
        let l = UnixListener::bind(&old).unwrap();
        let t = std::thread::spawn(move || {
            let (c, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&c).read_line(&mut line).unwrap();
            (&c).write_all(b"{\"Hello\":{\"proto\":9999,\"version\":\"x\"}}\n")
                .unwrap();
        });
        let outdated = spawn(&old);
        t.join().unwrap();
        assert!(
            outdated.starts_with("TUN 服务") && outdated.contains("版本过旧"),
            "{outdated}"
        );

        let other = d.path().join("other.sock");
        let _l = UnixListener::bind(&other).unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000)).unwrap();
        let other = spawn(&other);
        assert!(
            other.starts_with("TUN 服务") && other.contains("其他用户"),
            "{other}"
        );
    }

    /// 应用升级后服务里还是旧程序：协议号相同就照常起内核，界面另外提示更新（6c 设计 §2）
    #[cfg(unix)]
    #[test]
    fn old_version_service_still_starts_kernels() {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("s.sock");
        let seen = crate::service::testing::fake(&socket, "0.0.0");
        let k = Kernel::spawn_in_service(Flavor::Mihomo, &socket, "", &env().params);
        assert!(k.is_ok(), "{:?}", k.err());
        assert!(seen.lock().unwrap().contains(&"Start"));
    }

    /// 先 SIGTERM 再 SIGKILL：TUN 内核被 SIGKILL 可能留下路由/DNS（3a 设计 §4.2）
    #[cfg(unix)]
    #[test]
    fn owned_kernel_gets_sigterm_first() {
        let d = tempfile::tempdir().unwrap();
        let (marker, ready) = (d.path().join("term"), d.path().join("ready"));
        let script = format!(
            r#"trap "echo term > {}; exit 0" TERM; : > {}; while :; do sleep 0.1; done"#,
            marker.display(),
            ready.display()
        );
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut k = Kernel {
            flavor: Flavor::Mihomo,
            api: Api {
                port: free_port(),
                secret: "sek".into(),
            },
            pid,
            child: Some(child),
            svc: None,
        };
        // 等 trap 装好再停，不然 SIGTERM 落在装 trap 之前会直接杀死 sh
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ready.exists(), "脚本没起来");
        k.stop();
        assert!(marker.exists(), "应先收到 SIGTERM（trap 里写标记）");
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .unwrap();
        assert!(!alive.status.success(), "进程应已退出");
    }
}
