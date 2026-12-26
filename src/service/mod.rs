//! TUN 服务（3a 设计 §4.1、§4.2）：root 的 LaunchDaemon，托盘经套接字让它启动、重载、停止内核。
//! 一行一个 JSON，不带令牌：身份靠套接字权限（交给安装者、0600）加每个连接核对对端 euid。
//!
//! 服务是 root 进程，release 下 panic=abort：请求路径上不 `unwrap`、不下标、不用会 panic 的
//! `thread::spawn`，任何输入只得到应答或被断开。调用方（同用户的托盘）也不可信：配置先经
//! `harden` 强制覆盖（设计 §5）再交给内核，内核只用 `bin_dir` 里的。
mod guard;
mod harden;
pub(crate) mod sysdns;

use crate::config::RunParams;
use crate::kernel::{self, Flavor, Kernel};
use crate::store::write_private;
use guard::Guard;
use harden::{check_control, harden};
use interprocess::local_socket::{GenericFilePath, ListenerOptions, Stream, prelude::*};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// 协议版本：请求/应答的形状变了就加一，托盘发现不符就提示重装服务。
/// `harden` 有任何改动也要加一：在跑的服务是安装时复制的那份程序，不提示重装的话修复永远到不了 root 那边。
/// 应用版本号不同只提示更新，旧服务照样起内核；要让旧服务停用，只能靠这里加一
/// `Status`、`Stop` 的形状永远保持兼容：新托盘读不懂旧服务的 Status 会把它的 TUN 内核当成已退出，再也不去停它
/// 2：控制接口改经过滤代理（4c 设计 §2）
/// 3：开 TUN 时服务改系统 DNS（不升级的话旧服务照样起内核，域名全是污染结果）
/// 4：订阅里会下载的 provider 不许自己定存哪（能盖掉服务已检查过的配置）；起内核前查混合端口
/// 5：禁 easytier 节点、拒绝从 wireguard 端点进来的连接（订阅方能反向连进来）；订阅不能换地理数据
/// 6：过滤代理多放行单节点测速、节点集与规则集（7a）、内核内存（7d）；`harden` 放行局域网开关与单独的 HTTP、SOCKS 端口（7b）。
/// 第七阶段的改动都算在这一版，不再加一
pub const PROTO: u32 = 6;
/// 请求行上限（设计 §4.2）：root 进程不能被同用户程序灌爆内存
const LINE_LIMIT: u64 = 64 << 20;
/// 单份配置上限：`harden` 解析 YAML 时别名展开会放大内存，先挡住大块输入
const CONFIG_LIMIT: usize = 16 << 20;
/// 原系统 DNS 的备份，放服务目录里
const DNS_BACKUP: &str = "dns.json";

#[derive(Serialize, Deserialize, Debug)]
pub enum Req {
    Hello,
    /// `flavor`：`"mihomo"` | `"singbox"`。`port`、`secret` 是对外的控制接口（服务的过滤代理在上面听），
    /// 内核自己用另一套只有服务知道的；配置里写的不算
    Start {
        flavor: String,
        config: String,
        port: u16,
        secret: String,
        /// 报错用英文。服务进程读不到用户的设置，随请求带过来
        #[serde(default)]
        en: bool,
    },
    /// 仅 mihomo：sing-box 没有可用的热重载，托盘改发 `Start`
    Reload {
        config: String,
        #[serde(default)]
        en: bool,
    },
    Stop,
    Status,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum Resp {
    Ok,
    Err(String),
    Hello {
        proto: u32,
        version: String,
    },
    Started {
        pid: u32,
    },
    /// 不含密钥。没在跑时 `pid`、`port` 为 0
    Status {
        running: bool,
        flavor: Option<String>,
        pid: u32,
        port: u16,
    },
}

#[derive(Clone)]
pub struct Opts {
    pub socket: PathBuf,
    /// 内核家目录的上级：`<dir>/mihomo`、`<dir>/singbox`
    pub dir: PathBuf,
    /// 只运行这里的内核
    pub bin_dir: PathBuf,
    /// 安装者：Unix 上是 uid（十进制），Windows 上是 SID。套接字交给它、也只回应它的连接；
    /// Windows 的管道 ACL 只放行它与 SYSTEM。调用方已校验过形状（`platform::valid_owner`），这里 Unix 再按数字解析一遍，解析不了就拒绝启动
    pub owner: String,
    /// 测试用：普通用户建不了 utun，`harden` 之后、自检之前去掉 tun。生产恒为 false
    pub no_tun: bool,
    /// 改系统 DNS 用（`platform::dns_tool`）；None = 这个平台不改
    pub dns: Option<sysdns::Run>,
}

impl std::fmt::Debug for Opts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opts")
            .field("socket", &self.socket)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ServiceState {
    NotInstalled,
    Ready,
    /// 协议版本不符，要重装
    Outdated,
    /// 套接字属于别的用户
    OtherUser,
    /// 文件在但没人应答
    Unavailable,
}

fn flavor_of(s: &str) -> Result<Flavor, String> {
    match s {
        "mihomo" => Ok(Flavor::Mihomo),
        "singbox" => Ok(Flavor::SingBox),
        _ => Err(tr!(
            "未知内核种类，只认 mihomo / singbox",
            "Unknown core type; expected mihomo or singbox"
        )
        .into()),
    }
}

/// 协议里的种类名，也是家目录名。托盘侧（`Kernel::spawn_in_service`）也用它，别在别处另写一份
pub(crate) fn name(f: Flavor) -> &'static str {
    match f {
        Flavor::Mihomo => "mihomo",
        Flavor::SingBox => "singbox",
    }
}

fn file(home: &Path, f: Flavor, stem: &str) -> PathBuf {
    let ext = match f {
        Flavor::Mihomo => "yaml",
        Flavor::SingBox => "json",
    };
    home.join(format!("{stem}.{ext}"))
}

/// `no_tun`（测试用）：去掉 mihomo 的 `tun` 与 sing-box 的 tun 入站
fn strip_tun(f: Flavor, body: &str) -> Result<String, String> {
    match f {
        Flavor::Mihomo => {
            let mut v: serde_yaml_ng::Value =
                serde_yaml_ng::from_str(body).map_err(|e| e.to_string())?;
            if let Some(m) = v.as_mapping_mut() {
                m.remove("tun");
            }
            serde_yaml_ng::to_string(&v).map_err(|e| e.to_string())
        }
        Flavor::SingBox => {
            let mut v: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
            if let Some(a) = v.get_mut("inbounds").and_then(|i| i.as_array_mut()) {
                a.retain(|i| i.get("type").and_then(|t| t.as_str()) != Some("tun"));
            }
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())
        }
    }
}

struct Server {
    o: Opts,
    /// 服务只管一个内核（设计 §4.2）；这把锁也让请求串行处理
    kernel: Mutex<Option<Running>>,
}

struct Running {
    kernel: Kernel,
    /// 对外的控制端口（过滤代理在听）。内核自己的端口和密钥在 `kernel.api` 里，不出服务
    port: u16,
    /// 丢掉 `Running` 时停止监听
    _guard: Guard,
}

/// 内核用的控制密钥。失败要返回错误而不是 panic
fn private_secret() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| {
        trf!(
            "系统随机数不可用：{e}",
            "System randomness is unavailable: {e}"
        )
    })?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

impl Server {
    /// 内核没了，系统 DNS 还回去（见 `sysdns`）。失败只记日志：备份还在，下次停内核或服务启动时再试
    fn restore_dns(&self) {
        if let Some(run) = &self.o.dns
            && let Err(e) = sysdns::restore(run, &self.o.dir.join(DNS_BACKUP))
        {
            eprintln!("cantabox-gui service: 系统 DNS 没能还原：{e}");
        }
    }

    fn handle(&self, req: Req) -> Resp {
        // Hello 不拿锁：Start 可能要几十秒，托盘查服务状态不该跟着等
        if let Req::Hello = req {
            return Resp::Hello {
                proto: PROTO,
                version: env!("CARGO_PKG_VERSION").into(),
            };
        }
        let mut k = self.kernel.lock().unwrap_or_else(PoisonError::into_inner);
        // 内核自己退出了（崩溃、被杀）就清掉：Status 报真实情况，Reload 不对着死进程。
        // exited() 已经回收了子进程，此时 stop 是安全的空操作（不会再按可能被复用的 pid 发信号）；
        // 仍走 stop 而不是直接丢弃，让内核的收尾只有 Kernel::stop 这一条路
        if k.as_mut().is_some_and(|r| r.kernel.exited())
            && let Some(mut old) = k.take()
        {
            old.kernel.stop();
            self.restore_dns();
        }
        if let Req::Start { en, .. } | Req::Reload { en, .. } = &req {
            crate::i18n::set(if *en { "en" } else { "zh" });
        }
        match req {
            Req::Start {
                flavor,
                config,
                port,
                secret,
                en: _,
            } => {
                let r = self.start(&mut k, &flavor, &config, port, &secret);
                // 停了旧的、新的没起成：没有内核在劫持了
                if k.is_none() {
                    self.restore_dns();
                }
                r.map_or_else(Resp::Err, |pid| Resp::Started { pid })
            }
            Req::Reload { config, en: _ } => self
                .reload(k.as_ref(), &config)
                .map_or_else(Resp::Err, |()| Resp::Ok),
            Req::Stop => {
                if let Some(mut old) = k.take() {
                    old.kernel.stop();
                }
                // 没有内核时也试一次：上回可能没还原成
                self.restore_dns();
                Resp::Ok
            }
            // Hello 上面已返回
            Req::Status | Req::Hello => match k.as_ref() {
                Some(r) => Resp::Status {
                    running: true,
                    flavor: Some(name(r.kernel.flavor).into()),
                    pid: r.kernel.pid(),
                    port: r.port,
                },
                None => Resp::Status {
                    running: false,
                    flavor: None,
                    pid: 0,
                    port: 0,
                },
            },
        }
    }

    /// 强制覆盖 → 写入家目录（0600）→ 用 `bin_dir` 里的内核自检。返回（内核、家目录、候选配置）
    fn prepare(
        &self,
        f: Flavor,
        config: &str,
        port: u16,
        secret: &str,
    ) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        // ponytail: 16 MiB 挡住大块输入，但 harden 解析 YAML 时别名展开仍能把它放大到很多内存。
        // 只是同用户自己打自己（服务被杀后 launchd KeepAlive 会拉起）；要根治就在限内存的子进程里解析
        if config.len() > CONFIG_LIMIT {
            return Err(tr!("配置超过 16 MiB", "The config is larger than 16 MiB").into());
        }
        // 局域网地址自己查，不用调用方给的
        let mut body = harden(f, config, port, secret, &crate::platform::lan_addrs())?;
        if self.o.no_tun {
            body = strip_tun(f, &body)?;
        }
        let bin = self.o.bin_dir.join(f.exe());
        if !bin.is_file() {
            return Err(trf!("找不到内核 {}", "Core not found: {}", bin.display()));
        }
        let home = self.o.dir.join(name(f));
        std::fs::create_dir_all(&home).map_err(|e| {
            trf!(
                "无法创建内核目录：{e}",
                "Cannot create the core directory: {e}"
            )
        })?;
        #[cfg(unix)]
        std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .map_err(|e| {
                trf!(
                    "无法设置内核目录权限：{e}",
                    "Cannot set permissions on the core directory: {e}"
                )
            })?;
        let cand = file(&home, f, "candidate");
        write_private(&cand, body.as_bytes())
            .map_err(|e| trf!("无法写入配置：{e}", "Cannot write the config: {e}"))?;
        kernel::check(f, &bin, &home, &cand)?;
        Ok((bin, home, cand))
    }

    fn start(
        &self,
        k: &mut Option<Running>,
        flavor: &str,
        config: &str,
        port: u16,
        secret: &str,
    ) -> Result<u32, String> {
        let f = flavor_of(flavor)?;
        check_control(port, secret)?;
        let p = RunParams {
            controller_port: kernel::free_port(),
            secret: private_secret()?,
            ..Default::default()
        };
        let (bin, home, cand) = self.prepare(f, config, p.controller_port, &p.secret)?;
        // 自检过了才停旧的：新配置不合格时旧内核照常跑；新的起不来就什么都不跑
        if let Some(mut old) = k.take() {
            old.kernel.stop();
        }
        // 跑着的配置留在家目录里，内核之后崩了还能查
        let run = file(&home, f, "run");
        std::fs::rename(&cand, &run)
            .map_err(|e| trf!("无法写入配置：{e}", "Cannot write the config: {e}"))?;
        let log = home.join("kernel.log");
        // 每次启动清空：启动失败时报错里的日志末尾只属于这一次
        std::fs::write(&log, "")
            .map_err(|e| trf!("无法写内核日志：{e}", "Cannot write the core log: {e}"))?;
        let mut new = Kernel::spawn_service(f, &bin, &home, &run, &p, &log)?;
        let guard = match Guard::start(port, secret, p.controller_port, &p.secret) {
            Ok(g) => g,
            Err(e) => {
                new.stop();
                return Err(trf!(
                    "控制端口 {port} 无法监听：{e}",
                    "Cannot listen on control port {port}: {e}"
                ));
            }
        };
        // 内核起来之后再换：先换的话这一小段查询既没被劫持、也不是原来的服务器
        if let Some(run) = &self.o.dns
            && let Err(e) = sysdns::set(run, &self.o.dir.join(DNS_BACKUP))
        {
            new.stop();
            return Err(trf!(
                "无法修改系统 DNS：{e}",
                "Cannot change the system DNS: {e}"
            ));
        }
        let pid = new.pid();
        *k = Some(Running {
            kernel: new,
            port,
            _guard: guard,
        });
        Ok(pid)
    }

    fn reload(&self, k: Option<&Running>, config: &str) -> Result<(), String> {
        let k = &k
            .ok_or(tr!(
                "没有在运行的内核，先发 Start",
                "No core is running; send Start first"
            ))?
            .kernel;
        if k.flavor != Flavor::Mihomo {
            return Err(tr!(
                "sing-box 没有可用的热重载，要用 Start 重启",
                "sing-box cannot hot reload; restart it with Start"
            )
            .into());
        }
        // 控制接口沿用在跑的内核的，配置里写的不算
        let (_, home, cand) = self.prepare(Flavor::Mihomo, config, k.api.port, &k.api.secret)?;
        // 服务自己对本机控制接口发重载，路径在它自己的家目录里（设计 §4.2）
        k.api.reload(&cand)?;
        // 只为出事后能查，改名失败不影响已生效的重载
        let _ = std::fs::rename(&cand, file(&home, Flavor::Mihomo, "run"));
        Ok(())
    }
}

/// 对端必须是安装者（设计 §4.1）；拿不到凭据、`owner` 不是数字都当作不是。
/// 注意不能写成 `a == b` 两个 `Option` 相比：双方都是 `None` 时会放行
#[cfg(unix)]
fn owner_matches(peer_euid: Option<u32>, owner: &str) -> bool {
    matches!((peer_euid, owner.parse::<u32>()), (Some(p), Ok(o)) if p == o)
}

#[cfg(unix)]
fn peer_ok(conn: &Stream, owner: &str) -> bool {
    owner_matches(conn.peer_creds().ok().and_then(|c| c.euid()), owner)
}

/// Windows：校验在管道的 DACL 上（只有 SYSTEM 与安装者打得开，见 `windows::pipe_security`），
/// 连得上就已经是安装者；管道默认拒绝远程客户端
#[cfg(windows)]
fn peer_ok(_: &Stream, _: &str) -> bool {
    true
}

fn serve_conn(s: &Server, conn: Stream) -> io::Result<()> {
    if !peer_ok(&conn, &s.o.owner) {
        return Ok(()); // 不回应，直接断开
    }
    // 连上却不发的连接 30 秒后断开，别一直占着线程。
    // ponytail: 每次读到一点就重新计时，一个字节一个字节慢慢发的同用户程序仍能占住线程；
    // 读请求不拿锁，挡不住别的请求，只是多一个线程。
    // Windows 的命名管道不支持超时（interprocess 返回 Unsupported），不能因此拒绝服务：那边空闲连接不会被断开，
    // 能连上的只有 SYSTEM 与安装者
    let _ = conn.set_recv_timeout(Some(Duration::from_secs(30)));
    // 先读完整行再拿锁，慢吞吞的客户端挡不住别人；超过上限不再往下读
    let mut line = Vec::new();
    BufReader::new(&conn)
        .take(LINE_LIMIT + 1)
        .read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Ok(()); // 超长或没发完就断开
    }
    let resp = match serde_json::from_slice(&line) {
        Ok(req) => s.handle(req),
        Err(_) => Resp::Err(
            tr!(
                "请求无法解析（托盘与服务版本不一致？）",
                "Cannot parse the request (tray and service versions differ?)"
            )
            .into(),
        ),
    };
    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    (&conn).write_all(&out)
}

/// 套接字交给安装者、0600（设计 §4.1）。chown 失败只打印：套接字仍是 root 的 0600，
/// 用户连不上，是安全的方向。
#[cfg(unix)]
fn secure_socket(path: &Path, owner: u32) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    // 不跟随符号链接：/var/run 只有 root 能写，这里多防一层，别把别的文件交给用户
    let m = std::fs::symlink_metadata(path)?;
    if !m.file_type().is_socket() {
        return Err(io::Error::other("套接字路径上不是套接字"));
    }
    if m.uid() != owner
        && let Err(e) = std::os::unix::fs::lchown(path, Some(owner), None)
    {
        eprintln!("cantabox-gui service: 无法把套接字交给 uid {owner}：{e}");
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// `serve` 的把手：只有 Windows 的 SCM 在收到“停止”时用它先让内核退出（Unix 上服务被 launchd/systemd 终止，
/// 内核随进程组/控制组一起清掉）
pub struct Handle(Arc<Server>);

impl Handle {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn stop_kernel(&self) {
        let old = self
            .0
            .kernel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut r) = old {
            r.kernel.stop();
        }
        self.0.restore_dns();
    }
}

/// 监听后在后台线程处理连接，立即返回
pub fn serve(o: Opts) -> io::Result<Handle> {
    #[cfg(unix)]
    let owner_uid: u32 = o
        .owner
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "owner 必须是数字 uid"))?;
    let opts = ListenerOptions::new()
        .name(o.socket.as_path().to_fs_name::<GenericFilePath>()?)
        // 服务崩溃或重装留下的套接字文件：interprocess 遇到 EADDRINUSE 就删掉路径重建，不看还有没有活的监听者
        // （活的会被悄悄顶掉）。无害：launchd/systemd 一个服务只跑一个实例，/var/run、/run 下也只有 root 能建。
        // 命名管道没有这回事（Windows 上被忽略）
        .try_overwrite(true);
    // Windows：只有 SYSTEM 与安装者能打开管道，别人在 CreateFile 就被系统拒绝
    #[cfg(windows)]
    let opts = interprocess::os::windows::local_socket::ListenerOptionsExt::security_descriptor(
        opts,
        crate::platform::windows::pipe_security(&o.owner)?,
    );
    let listener = opts.create_sync()?;
    #[cfg(unix)]
    secure_socket(&o.socket, owner_uid)?;
    let s = Arc::new(Server {
        o,
        kernel: Mutex::new(None),
    });
    let handle = Handle(s.clone());
    // 重启、重装、服务被杀时内核没走正常停止，这里补还原
    s.restore_dns();
    std::thread::Builder::new().spawn(move || {
        // ponytail: 每个连接一个线程、没有并发上限，同用户程序开很多连接、各灌 64 MiB 能吃掉不少内存；
        // 只是同用户自己打自己（服务被杀后 launchd 会拉起），要防就加连接数上限
        serve_each(listener.incoming(), move |c| {
            let _ = serve_conn(&s, c);
        });
    })?;
    Ok(handle)
}

/// 每个连接开一个线程处理，托盘与 TUN 服务共用。接受持续失败（如描述符耗尽）时歇一下，别空转占满 CPU；
/// 起不了线程就丢掉这个连接，不能像 `thread::spawn` 那样 panic：release 下整个进程会退出
pub(crate) fn serve_each<S: Send + 'static>(
    incoming: impl Iterator<Item = io::Result<S>>,
    serve: impl Fn(S) + Send + Sync + 'static,
) {
    let serve = Arc::new(serve);
    for conn in incoming {
        match conn {
            Ok(conn) => {
                let serve = serve.clone();
                let _ = std::thread::Builder::new().spawn(move || serve(conn));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// `service` 子命令（Unix）：起服务后永久阻塞。服务退出时 launchd/systemd 会连内核一起清掉
#[cfg(unix)]
pub fn run(o: Opts) -> io::Result<()> {
    let _h = serve(o)?;
    loop {
        std::thread::park();
    }
}

fn connect(socket: &Path) -> io::Result<Stream> {
    Stream::connect(socket.to_fs_name::<GenericFilePath>()?)
}

fn exchange(conn: Stream, req: &Req) -> Result<Resp, String> {
    let mut msg = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    msg.push(b'\n');
    (&conn).write_all(&msg).map_err(|e| {
        trf!(
            "TUN 服务断开了连接：{e}",
            "The TUN service closed the connection: {e}"
        )
    })?;
    let mut line = String::new();
    BufReader::new(&conn).read_line(&mut line).map_err(|e| {
        trf!(
            "TUN 服务没有应答：{e}",
            "No reply from the TUN service: {e}"
        )
    })?;
    if line.is_empty() {
        return Err(tr!(
            "TUN 服务断开了连接，没有应答",
            "The TUN service closed the connection without replying"
        )
        .into());
    }
    serde_json::from_str(&line).map_err(|e| {
        trf!(
            "TUN 服务的应答无法解析：{e}",
            "Cannot parse the reply from the TUN service: {e}"
        )
    })
}

/// 托盘用。ponytail: 没有读超时：Start 可能要几十秒（自检、停旧、sing-box 首次下载规则集）。
/// 引擎持着自己的锁调用它（起停、重载，以及 status()/tick 经 `Kernel::exited` 查 Status），
/// 服务卡死时托盘的状态刷新、菜单、窗口 IPC 都会跟着无限期挂住（用户位置起内核最多等 30 秒）。
/// 升级路径：按请求种类给读超时，如 Start、Reload（要自检）60 秒，Status、Stop 5 秒。
/// 加了超时的话，Status 超时不能当成“内核已退出”（否则又回到探一次慢就停掉 TUN 内核）。
/// 服务卡死还会挡住 `uninstall_service`：卡住的那次调用持着引擎锁，卸载要先拿这把锁
pub fn call(socket: &Path, req: &Req) -> Result<Resp, String> {
    let conn = connect(socket).map_err(|e| {
        trf!(
            "连不上 TUN 服务：{e}",
            "Cannot connect to the TUN service: {e}"
        )
    })?;
    exchange(conn, req)
}

fn state_of(hello: &Resp) -> ServiceState {
    match hello {
        // 版本号也要一致：应用升级（或降级）后服务里还是装它时那份程序和内核
        Resp::Hello { proto, version }
            if *proto == PROTO && version == env!("CARGO_PKG_VERSION") =>
        {
            ServiceState::Ready
        }
        Resp::Hello { .. } => ServiceState::Outdated,
        _ => ServiceState::Unavailable,
    }
}

pub fn state(socket: &Path) -> ServiceState {
    probe(socket).0
}

/// （状态，协议号是否一致）。起内核只要求协议一致：版本旧的服务照常用，只在界面上提示更新
pub fn probe(socket: &Path) -> (ServiceState, bool) {
    let other = |s| (s, false);
    // 不先看文件在不在：Windows 的命名管道没有“文件”，三个平台统一按连接错误分类
    let conn = match connect(socket) {
        Ok(c) => c,
        // 套接字 0600 / 管道 ACL 属于别的用户
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return other(ServiceState::OtherUser);
        }
        // 套接字/管道不存在。系统服务注册过却没在听（没起来、刚装失败留了残骸）算“没响应”而不是“未安装”，
        // 托盘才会继续给出“卸载 TUN 服务”（3a 报告里“安装失败后界面清不掉”）。
        // 只对系统那一个套接字问：测试用的临时套接字与注册与否无关
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return other(
                if socket == Path::new(crate::platform::SERVICE_SOCKET)
                    && crate::platform::registered()
                {
                    ServiceState::Unavailable
                } else {
                    ServiceState::NotInstalled
                },
            );
        }
        // 文件在但没人监听：服务没起来或崩了
        Err(_) => return other(ServiceState::Unavailable),
    };
    // Hello 在服务端不排队，几秒没应答就是服务卡住了
    let _ = conn.set_recv_timeout(Some(Duration::from_secs(5)));
    exchange(conn, &Req::Hello).map_or(other(ServiceState::Unavailable), |r| {
        (
            state_of(&r),
            matches!(r, Resp::Hello { proto, .. } if proto == PROTO),
        )
    })
}

#[cfg(all(test, unix))]
pub mod testing {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// 在临时目录起一个服务（普通用户身份、`no_tun`）。`bin_dir` 里没有内核也能起，只是 Start 会报错
    pub fn serve_in(bin_dir: PathBuf) -> (tempfile::TempDir, Opts) {
        let (d, o) = opts(bin_dir);
        serve(o.clone()).unwrap();
        (d, o)
    }

    /// 只备好目录和选项，不起服务
    pub fn opts(bin_dir: PathBuf) -> (tempfile::TempDir, Opts) {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("s.sock");
        // macOS 的 sun_path 只有 104 字节，TMPDIR 太长时在这里报清楚
        assert!(
            socket.as_os_str().len() < 100,
            "套接字路径过长：{}",
            socket.display()
        );
        let o = Opts {
            socket,
            dir: d.path().to_path_buf(),
            bin_dir,
            owner: std::fs::metadata(d.path()).unwrap().uid().to_string(),
            no_tun: true,
            dns: None,
        };
        (d, o)
    }

    /// 假服务：协议号是现在的，版本号随便给；应答照真服务的形状（`Status` 说内核在跑），收到的请求按名字记下
    pub fn fake(socket: &Path, version: &str) -> Arc<Mutex<Vec<&'static str>>> {
        let l = std::os::unix::net::UnixListener::bind(socket).unwrap();
        let seen: Arc<Mutex<Vec<&'static str>>> = Default::default();
        let (s, version) = (seen.clone(), version.to_string());
        std::thread::spawn(move || {
            for c in l.incoming().map_while(Result::ok) {
                let mut line = String::new();
                // `state` 之外的探测可能连上就关
                let _ = BufReader::new(&c).read_line(&mut line);
                let Ok(req) = serde_json::from_str(&line) else {
                    continue;
                };
                let (name, resp) = match req {
                    Req::Hello => (
                        "Hello",
                        Resp::Hello {
                            proto: PROTO,
                            version: version.clone(),
                        },
                    ),
                    Req::Status => (
                        "Status",
                        Resp::Status {
                            running: true,
                            flavor: None,
                            pid: 1,
                            port: 1,
                        },
                    ),
                    Req::Start { .. } => ("Start", Resp::Started { pid: 1 }),
                    Req::Reload { .. } => ("Reload", Resp::Ok),
                    Req::Stop => ("Stop", Resp::Ok),
                };
                s.lock().unwrap().push(name);
                let mut out = serde_json::to_vec(&resp).unwrap();
                out.push(b'\n');
                let _ = (&c).write_all(&out);
            }
        });
        seen
    }

    /// `bin_dir` = 真实 mihomo 所在目录（`CANTABOX_MIHOMO` 或 spikes/relay/bin）；找不到返回 None，
    /// 调用方跳过（同现有测试）。sing-box 要在同一目录，用到它的测试自己检查
    pub fn start() -> Option<(tempfile::TempDir, Opts)> {
        let m = std::env::var_os("CANTABOX_MIHOMO")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/mihomo")
            });
        match m.parent() {
            Some(dir) if dir.join(Flavor::Mihomo.exe()).is_file() => {
                Some(serve_in(dir.to_path_buf()))
            }
            _ => {
                eprintln!("跳过：找不到 mihomo（设置 CANTABOX_MIHOMO，文件名须为 mihomo）");
                None
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::{self, RunParams};
    use crate::kernel::{Api, free_port};
    use crate::service::sysdns::testing::Fake;
    use crate::store::Settings;
    use std::io::{BufRead, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};

    const SECRET: &str = "sek";

    /// 测试中途失败也不留下孤儿内核
    struct StopOnDrop(PathBuf);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = call(&self.0, &Req::Stop);
        }
    }

    fn mihomo_cfg(port: u16, secret: &str, tun: bool) -> String {
        let s = Settings {
            mixed_port: free_port(),
            tun,
            ..Default::default()
        };
        let p = RunParams {
            controller_port: port,
            secret: secret.into(),
            ..Default::default()
        };
        config::build("proxies: []\nrules: []\n", &s, &p).unwrap()
    }

    fn start(socket: &Path, flavor: &str, config: &str, port: u16) -> Resp {
        let req = Req::Start {
            flavor: flavor.into(),
            config: config.into(),
            port,
            secret: SECRET.into(),
            en: false,
        };
        call(socket, &req).unwrap()
    }

    fn status(socket: &Path) -> (bool, Option<String>, u32, u16) {
        match call(socket, &Req::Status).unwrap() {
            Resp::Status {
                running,
                flavor,
                pid,
                port,
            } => (running, flavor, pid, port),
            other => panic!("{other:?}"),
        }
    }

    fn err(r: Resp) -> String {
        match r {
            Resp::Err(e) => e,
            other => panic!("应当失败：{other:?}"),
        }
    }

    fn api(port: u16) -> Api {
        Api {
            port,
            secret: SECRET.into(),
        }
    }

    /// 不起内核的测试用：bin_dir 里没有内核
    fn bare() -> (tempfile::TempDir, Opts) {
        testing::serve_in(PathBuf::from("/nonexistent"))
    }

    /// 上次没还原（重启、重装、服务被杀）就在服务启动时还原
    #[test]
    fn leftover_dns_is_restored_on_start() {
        let (d, mut o) = testing::opts(PathBuf::from("/nonexistent"));
        let net = Fake::new(&[("Wi-Fi", &[sysdns::HIJACKED])]);
        std::fs::write(d.path().join(DNS_BACKUP), r#"{"Wi-Fi":[]}"#).unwrap();
        o.dns = Some(net.run());
        serve(o).unwrap();
        assert!(net.get("Wi-Fi").is_empty());
    }

    /// 系统 DNS 跟着内核走：起来就换，停了、自己退出了、没起成都要还原
    #[test]
    fn system_dns_follows_the_kernel() {
        let Some((_d, mut o)) = testing::start().map(|(_, o)| testing::opts(o.bin_dir)) else {
            return;
        };
        let net = Fake::new(&[("Wi-Fi", &["192.168.1.1"])]);
        o.dns = Some(net.run());
        serve(o.clone()).unwrap();
        let _stop = StopOnDrop(o.socket.clone());
        let run = |port: u16| start(&o.socket, "mihomo", &mihomo_cfg(port, SECRET, true), port);
        let dns = || net.get("Wi-Fi");

        let Resp::Started { .. } = run(free_port()) else {
            panic!("起不来")
        };
        assert_eq!(dns(), [sysdns::HIJACKED], "起来就换");
        call(&o.socket, &Req::Stop).unwrap();
        assert_eq!(dns(), ["192.168.1.1"], "停了还原");

        let Resp::Started { pid } = run(free_port()) else {
            panic!("起不来")
        };
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        let t = std::time::Instant::now();
        while status(&o.socket).0 {
            assert!(t.elapsed() < Duration::from_secs(5), "内核没退出");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(dns(), ["192.168.1.1"], "内核自己退出也还原");

        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        err(run(busy.local_addr().unwrap().port()));
        assert_eq!(dns(), ["192.168.1.1"], "没起成不能留着");
    }

    #[test]
    fn hello_reports_proto() {
        let (_d, o) = bare();
        match call(&o.socket, &Req::Hello).unwrap() {
            Resp::Hello { proto, version } => {
                assert_eq!(proto, PROTO);
                assert_eq!(version, env!("CARGO_PKG_VERSION"));
            }
            other => panic!("{other:?}"),
        }
        let mode = std::fs::metadata(&o.socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // 不认识的请求有应答、服务不倒
        let mut s = UnixStream::connect(&o.socket).unwrap();
        s.write_all(b"{\"Nope\":1}\n").unwrap();
        let mut out = String::new();
        // ponytail: 等 EOF；同时起的子进程若继承了服务端这条连接（macOS 上 accept 与设 CLOEXEC 是两步），
        // EOF 要等它退出，可能偶发变慢或失败（同 serve_overwrites_stale_socket，已接受）。要根治就改成按行读
        s.read_to_string(&mut out).unwrap();
        assert!(
            matches!(serde_json::from_str(&out).unwrap(), Resp::Err(_)),
            "{out}"
        );
        assert!(call(&o.socket, &Req::Hello).is_ok());
    }

    #[test]
    fn start_status_stop_roundtrip() {
        let Some((_d, o)) = testing::start() else {
            return;
        };
        let _g = StopOnDrop(o.socket.clone());
        assert_eq!(status(&o.socket), (false, None, 0, 0));
        let port = free_port();
        // 开 TUN 的配置：no_tun 在起内核前去掉 tun，普通用户建不了 utun
        let Resp::Started { pid } =
            start(&o.socket, "mihomo", &mihomo_cfg(port, SECRET, true), port)
        else {
            panic!()
        };
        assert_eq!(status(&o.socket), (true, Some("mihomo".into()), pid, port));
        assert!(api(port).alive());
        let run = o.dir.join("mihomo/run.yaml");
        let v: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&run).unwrap()).unwrap();
        assert!(v.get("tun").is_none(), "no_tun 应去掉 tun");
        assert_ne!(
            v["external-controller"],
            format!("127.0.0.1:{port}").as_str(),
            "托盘给的端口归过滤代理，内核另用私有端口"
        );
        let mode = std::fs::metadata(&run).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "配置含密钥，只给属主读");
        let home = std::fs::metadata(o.dir.join("mihomo"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(home & 0o777, 0o700);

        assert!(matches!(call(&o.socket, &Req::Stop).unwrap(), Resp::Ok));
        assert_eq!(status(&o.socket), (false, None, 0, 0));
        assert!(!api(port).alive());
        // 再停一次也不报错
        assert!(matches!(call(&o.socket, &Req::Stop).unwrap(), Resp::Ok));

        // 内核被外部杀掉：Status 按进程实际情况报，不是记着的旗标
        let Resp::Started { pid } =
            start(&o.socket, "mihomo", &mihomo_cfg(port, SECRET, false), port)
        else {
            panic!()
        };
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while status(&o.socket).0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(status(&o.socket), (false, None, 0, 0));
    }

    /// 控制接口经过滤代理（4c 设计 §2）：内核用服务自己的端口和密钥，托盘给的那套只能做清单里的事
    #[test]
    fn control_api_is_filtered() {
        let Some((_d, o)) = testing::start() else {
            return;
        };
        let _g = StopOnDrop(o.socket.clone());
        let port = free_port();
        let cfg = mihomo_cfg(port, SECRET, false)
            + "proxy-groups:\n  - {name: 组, type: select, proxies: [DIRECT, REJECT]}\n";
        let started = start(&o.socket, "mihomo", &cfg, port);
        assert!(matches!(started, Resp::Started { .. }), "{started:?}");
        let run = o.dir.join("mihomo/run.yaml");
        let v: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&run).unwrap()).unwrap();
        let inner: u16 = v["external-controller"]
            .as_str()
            .and_then(|a| a.rsplit_once(':'))
            .unwrap()
            .1
            .parse()
            .unwrap();
        assert_ne!(inner, port);
        assert_ne!(v["secret"].as_str(), Some(SECRET));
        assert!(!api(inner).alive(), "托盘的密钥进不了内核");

        let a = api(port);
        let groups = a.proxies().unwrap();
        assert!(groups["proxies"].get("组").is_some());
        a.select("组", "REJECT").unwrap();
        assert_eq!(a.proxies().unwrap()["proxies"]["组"]["now"], "REJECT");
        a.set_mode("global").unwrap();
        assert_eq!(a.configs().unwrap()["mode"], "global");
        a.connections().unwrap();
        a.rules().unwrap();
        a.rule_providers().unwrap();
        let mut line = String::new();
        a.traffic().unwrap().read_line(&mut line).unwrap();
        assert!(line.contains("\"up\""), "{line}");
        // 重载整份配置是 `PUT /configs`：代理不放
        let e = a.reload(&run).unwrap_err();
        assert!(e.contains("403"), "{e}");

        // 特权端口在停旧内核之前就拒掉
        assert!(err(start(&o.socket, "mihomo", &cfg, 80)).contains("1024"));
        assert!(a.alive());
        // 对外端口被别的程序占着：报错，且不能留下一个没人能控制的内核
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bp = busy.local_addr().unwrap().port();
        assert!(err(start(&o.socket, "mihomo", &cfg, bp)).contains("无法监听"));
        assert_eq!(status(&o.socket), (false, None, 0, 0));
        assert!(!a.alive(), "旧的代理也应停了");
    }

    #[test]
    fn start_replaces_running_kernel() {
        let Some((_d, o)) = testing::start() else {
            return;
        };
        let _g = StopOnDrop(o.socket.clone());
        let (p1, p2) = (free_port(), free_port());
        let Resp::Started { pid: pid1 } =
            start(&o.socket, "mihomo", &mihomo_cfg(p1, SECRET, false), p1)
        else {
            panic!()
        };
        let Resp::Started { pid: pid2 } =
            start(&o.socket, "mihomo", &mihomo_cfg(p2, SECRET, false), p2)
        else {
            panic!()
        };
        assert_ne!(pid1, pid2);
        assert!(!api(p1).alive(), "第一个内核应已停掉");
        assert!(api(p2).alive());
        assert_eq!(status(&o.socket).2, pid2);
    }

    #[test]
    fn reload_mihomo_and_refuse_singbox() {
        let Some((_d, o)) = testing::start() else {
            return;
        };
        let _g = StopOnDrop(o.socket.clone());
        let reload = |config: &str| {
            call(
                &o.socket,
                &Req::Reload {
                    config: config.into(),
                    en: false,
                },
            )
            .unwrap()
        };
        assert!(err(reload("proxies: []")).contains("没有在运行"));

        let port = free_port();
        let Resp::Started { .. } =
            start(&o.socket, "mihomo", &mihomo_cfg(port, SECRET, false), port)
        else {
            panic!()
        };
        // 配置里写的控制接口不算：服务按在跑的内核强制覆盖
        let other = mihomo_cfg(free_port(), "other", false)
            + "proxy-groups:\n  - {name: G2, type: select, proxies: [DIRECT]}\n";
        assert!(matches!(reload(&other), Resp::Ok));
        assert!(api(port).alive());
        assert!(api(port).proxies().unwrap()["proxies"].get("G2").is_some());
        assert!(!err(reload("proxies: [")).is_empty());
        assert!(err(reload("proxies:\n  - {name: a, type: naive}\n")).contains("配置自检失败"));
        assert!(api(port).alive(), "重载失败后旧配置继续生效");

        if !o.bin_dir.join("sing-box").is_file() {
            eprintln!("部分跳过：bin_dir 里没有 sing-box");
            return;
        }
        let sp = free_port();
        let sb = config::build_singbox(
            r#"{"outbounds":[{"type":"direct","tag":"d"}]}"#,
            &Settings {
                mixed_port: free_port(),
                ..Default::default()
            },
            &RunParams {
                controller_port: sp,
                secret: SECRET.into(),
                ..Default::default()
            },
            "t",
        )
        .unwrap();
        let Resp::Started { .. } = start(&o.socket, "singbox", &sb, sp) else {
            panic!()
        };
        assert!(!api(port).alive(), "换成 sing-box 后 mihomo 应已停掉");
        assert_eq!(status(&o.socket).1.as_deref(), Some("singbox"));
        assert!(err(reload(&sb)).contains("sing-box"));
        assert!(api(sp).alive());
    }

    #[test]
    fn bad_config_returns_error_and_leaves_nothing() {
        let Some((_d, o)) = testing::start() else {
            return;
        };
        let _g = StopOnDrop(o.socket.clone());
        let e = err(start(
            &o.socket,
            "mihomo",
            "proxies:\n  - {name: a, type: naive}\n",
            free_port(),
        ));
        assert!(e.contains("配置自检失败"), "{e}");
        assert!(!status(&o.socket).0);
    }

    #[test]
    fn start_rejects_unhardenable_config() {
        let (_d, o) = bare();
        let _g = StopOnDrop(o.socket.clone());
        let port = free_port();
        assert!(
            err(start(
                &o.socket,
                "mihomo",
                "mixed-port: 80\nproxies: []\n",
                port
            ))
            .contains("1024")
        );
        assert!(err(start(&o.socket, "mihomo", "proxies: []\n", 80)).contains("1024"));
        assert!(!err(start(&o.socket, "xray", "proxies: []\n", port)).is_empty());
        let e = err(call(
            &o.socket,
            &Req::Start {
                flavor: "mihomo".into(),
                config: "proxies: []\n".into(),
                port,
                secret: String::new(),
                en: false,
            },
        )
        .unwrap());
        assert!(e.contains("密钥"), "{e}");
        let huge = format!("a: '{}'\n", "x".repeat(16 << 20));
        assert!(err(start(&o.socket, "mihomo", &huge, port)).contains("16 MiB"));
        // bin_dir 里没有内核：报出找的是哪个文件
        assert!(
            err(start(&o.socket, "mihomo", "proxies: []\n", port)).contains("/nonexistent/mihomo")
        );
        assert!(!status(&o.socket).0);
        assert!(!o.dir.join("mihomo/run.yaml").exists());
    }

    #[test]
    fn non_owner_gets_nothing() {
        let (d, o) = bare();
        let other = Opts {
            socket: d.path().join("n.sock"),
            owner: o.owner.parse::<u32>().unwrap().wrapping_add(1).to_string(),
            ..o.clone()
        };
        serve(other.clone()).unwrap();
        // 普通用户 chown 不出去，套接字仍归自己，连得上；服务按对端 euid 不回应直接断开
        let e = call(&other.socket, &Req::Hello).unwrap_err();
        // 服务端没读就关：macOS 上对端拿到 EOF，Linux 上是 ECONNRESET
        assert!(e.contains("断开") || e.contains("reset"), "{e}");
        assert!(call(&o.socket, &Req::Hello).is_ok());
    }

    /// 拿不到对端凭据与 owner 解析不了不能“都是 None 所以相等”
    #[test]
    fn owner_matching_fails_closed() {
        assert!(owner_matches(Some(501), "501"));
        for (peer, owner) in [
            (None, "501"),
            (None, "abc"),
            (None, ""),
            (Some(501), "502"),
            (Some(501), "abc"),
            (Some(501), ""),
            (Some(501), "-1"),
            (Some(0), "S-1-5-18"),
        ] {
            assert!(!owner_matches(peer, owner), "{peer:?} {owner:?}");
        }
    }

    #[test]
    fn serve_refuses_non_numeric_owner() {
        let (d, o) = bare();
        for bad in ["", "abc", "-1", "S-1-5-18"] {
            let e = serve(Opts {
                socket: d.path().join("bad.sock"),
                owner: bad.into(),
                ..o.clone()
            })
            .err()
            .unwrap_or_else(|| panic!("{bad:?} 应当拒绝启动"));
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        assert!(!d.path().join("bad.sock").exists(), "没有留下套接字");
    }

    #[test]
    fn oversize_request_is_dropped() {
        let (_d, o) = bare();
        let mut s = UnixStream::connect(&o.socket).unwrap();
        // 服务读到上限就该立即断开，而不是等 30 秒空闲超时。
        // 要赶在写之前设：macOS 上对端断开后再设会报 EINVAL
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let chunk = vec![b'a'; 1 << 20];
        for _ in 0..64 {
            if s.write_all(&chunk).is_err() {
                break;
            }
        }
        let _ = s.write_all(b"a");
        let mut out = Vec::new();
        // ponytail: 等 EOF，同 hello_reports_proto：继承了这条连接的子进程会让它等到超时，可能偶发失败（已接受）
        let r = s.read_to_end(&mut out);
        assert!(
            !r.as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock),
            "服务没有在上限处断开"
        );
        assert!(out.is_empty(), "超长请求不应得到应答");
        assert!(matches!(
            call(&o.socket, &Req::Hello).unwrap(),
            Resp::Hello { .. }
        ));
    }

    #[test]
    fn serve_overwrites_stale_socket() {
        let (d, o) = bare();
        let p = d.path().join("stale.sock");
        // std 的监听关掉不删文件：模拟服务崩溃留下的。不断言“此时没人监听”：macOS 上设 CLOEXEC 是另一步，
        // 别的测试恰好在这之间起的子进程会继承这个监听，连接就能成功（曾因此偶发失败）
        drop(UnixListener::bind(&p).unwrap());
        serve(Opts {
            socket: p.clone(),
            ..o
        })
        .unwrap();
        assert!(matches!(call(&p, &Req::Hello).unwrap(), Resp::Hello { .. }));
    }

    #[test]
    fn state_cases() {
        let (d, o) = bare();
        assert_eq!(
            state(&d.path().join("nope.sock")),
            ServiceState::NotInstalled
        );
        let stale = d.path().join("stale.sock");
        drop(UnixListener::bind(&stale).unwrap());
        assert_eq!(state(&stale), ServiceState::Unavailable);
        let locked = d.path().join("locked.sock");
        drop(UnixListener::bind(&locked).unwrap());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(state(&locked), ServiceState::OtherUser);
        assert_eq!(state(&o.socket), ServiceState::Ready);

        let mine = env!("CARGO_PKG_VERSION");
        for (proto, version, want) in [
            (PROTO, mine, ServiceState::Ready),
            // 应用升级或降级后，服务里还是装它时那份程序（6c 设计 §2）
            (PROTO, "0.0.0", ServiceState::Outdated),
            (PROTO, "999.0.0", ServiceState::Outdated),
            (PROTO + 1, mine, ServiceState::Outdated),
        ] {
            let hello = Resp::Hello {
                proto,
                version: version.into(),
            };
            assert_eq!(state_of(&hello), want, "{proto} {version}");
        }
        assert_eq!(state_of(&Resp::Ok), ServiceState::Unavailable);
    }
}
