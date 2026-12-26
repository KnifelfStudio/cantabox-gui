//! 内核（设计 §4、§7）：两种内核、文件在哪、版本、自检、端口。进程在 `process`，接口在 `api`。
mod api;
pub(crate) mod follow;
pub(crate) mod groups;
mod process;

pub use api::{Api, TEST_TIMEOUT_MS, test_url};
pub use process::Kernel;
pub(crate) use process::terminate;

use crate::store::Store;
use std::path::{Path, PathBuf};
use std::process::Command;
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

pub(super) fn tail(s: &str, n: usize) -> String {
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
pub(super) fn wait_entry_free(f: Flavor, config: &Path) -> Result<(), String> {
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

    /// 没有真实内核的环境（如 CI）直接跳过，不失败
    pub(super) fn bin() -> Option<PathBuf> {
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

    pub(super) struct Env {
        _d: tempfile::TempDir,
        pub(super) home: PathBuf,
        pub(super) cfg: PathBuf,
        pub(super) params: RunParams,
        pub(super) settings: Settings,
    }

    pub(super) fn env() -> Env {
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
    pub(super) struct Stopped(pub(super) Kernel);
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

    pub(super) fn singbox() -> Option<PathBuf> {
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
}
