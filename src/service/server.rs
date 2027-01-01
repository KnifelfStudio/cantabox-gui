//! 服务那一头：root 进程，听套接字、管内核。release 下 panic=abort：请求路径上不 `unwrap`、不下标、
//! 不用会 panic 的 `thread::spawn`，任何输入只得到应答或被断开。调用方（同用户的托盘）也不可信：配置先经
//! `harden` 强制覆盖（设计 §5）再交给内核，内核只用 `bin_dir` 里的。
use super::guard::Guard;
use super::harden::{check_control, harden};
use super::{Opts, PROTO, Req, Resp, gateway, name, sysdns};
use crate::config::RunParams;
use crate::kernel::{self, Flavor, Kernel};
use crate::platform;
use crate::store::write_private;
use interprocess::local_socket::{GenericFilePath, ListenerOptions, Stream, prelude::*};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// 请求行上限（设计 §4.2）：root 进程不能被同用户程序灌爆内存
const LINE_LIMIT: u64 = 64 << 20;
/// 单份配置上限：解析成树后比原文大得多，先挡住大块输入
const CONFIG_LIMIT: usize = 16 << 20;
/// 原系统 DNS 的备份，放服务目录里
const DNS_BACKUP: &str = "dns.json";
/// 旁路由改过的系统开关的原值，放服务目录里
const GATEWAY_BACKUP: &str = "gateway.json";

/// 局域网入口听哪些地址。旁路由时只听选定那块网卡的：别的网卡多半接着外网，开出去就是没有密码的代理。
/// 都是服务自己查的，不信调用方
fn lan_addrs(devs: &[(String, Ipv4Addr)], gateway: Option<&str>) -> Vec<Ipv4Addr> {
    devs.iter()
        .filter(|(n, _)| gateway.is_none_or(|g| n == g))
        .map(|(_, ip)| *ip)
        .collect()
}

/// 旁路由：选定的网卡，和内核不接管的别的网卡（起内核时按当时的网卡算，见 `gateway::others`）
#[derive(Clone)]
struct Side {
    dev: String,
    others: Vec<String>,
}

/// 起内核、重载用的参数：控制接口是服务自己的，其余是服务查到的
fn params(port: u16, secret: String, gateway: Option<&Side>) -> RunParams {
    RunParams {
        controller_port: port,
        secret,
        lan: lan_addrs(&platform::lan_devs(), gateway.map(|g| g.dev.as_str())),
        no_ipv6: platform::no_ipv6(),
        gateway: gateway.is_some(),
        other_nics: gateway.map(|g| g.others.clone()).unwrap_or_default(),
        // 测速端口跟着配置走（见 `harden`）
        speed_port: 0,
    }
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
            crate::config::to_mihomo(&v)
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
    /// 改旁路由的系统开关时拿着。要两把锁时先拿内核那把
    gateway: Mutex<GwState>,
}

#[derive(Default)]
struct GwState {
    /// 服务在退出：之后不再打开旁路由、不再起内核、不再核对阻断规则
    closing: bool,
}

struct Running {
    kernel: Kernel,
    /// 对外的控制端口（过滤代理在听）。内核自己的端口和密钥在 `kernel.api` 里，不出服务
    port: u16,
    /// 旁路由。重载时沿用：配置要按同样的样子清洗，不然 `auto-redirect` 被去掉；排除的网卡也不重算，
    /// 变了的话 mihomo 重载时会重建 TUN
    gateway: Option<Side>,
    /// 丢掉 `Running` 时停止监听
    _guard: Guard,
}

fn no_gateway() -> String {
    tr!(
        "只有 Linux 能作为旁路由",
        "Only Linux can act as a side router"
    )
    .into()
}

fn status_of(k: Option<&Running>) -> Resp {
    match k {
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
    }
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

    /// 服务在退出就报错（见 `Handle::close_gateway`）
    fn not_closing(g: &GwState) -> Result<(), String> {
        if g.closing {
            return Err(tr!("TUN 服务正在退出", "The TUN service is shutting down").into());
        }
        Ok(())
    }

    fn set_gateway(&self, dev: &str) -> Result<(), String> {
        let Some(sys) = &self.o.gateway else {
            return Err(no_gateway());
        };
        let g = self.gateway.lock().unwrap_or_else(PoisonError::into_inner);
        Self::not_closing(&g)?;
        gateway::set(sys, &self.o.dir.join(GATEWAY_BACKUP), dev)
    }

    /// 停用旁路由。没还原成的留着记录和阻断规则，下次停内核时再试
    fn restore_gateway(&self) -> Result<(), String> {
        let Some(sys) = &self.o.gateway else {
            return Ok(());
        };
        let _g = self.gateway.lock().unwrap_or_else(PoisonError::into_inner);
        gateway::restore(sys, &self.o.dir.join(GATEWAY_BACKUP))
    }

    /// 同 `restore_gateway`，失败只记日志
    fn restore_gateway_logged(&self) {
        if let Err(e) = self.restore_gateway() {
            eprintln!("cantabox-gui service: 旁路由的系统开关没能还原：{e}");
        }
    }

    /// 定时补上被别人删掉的阻断规则（见 `gateway::ensure`），没有记录时什么都不做；服务要退出了就返回。
    /// 不靠托盘的请求来触发：托盘没在跑时内核照样在服务里跑着。失败只记日志
    fn watch_gateway(&self, sys: &gateway::Sys) {
        loop {
            std::thread::sleep(sys.every);
            let g = self.gateway.lock().unwrap_or_else(PoisonError::into_inner);
            if g.closing {
                return;
            }
            if let Err(e) = gateway::ensure(sys, &self.o.dir.join(GATEWAY_BACKUP)) {
                eprintln!("cantabox-gui service: 旁路由的阻断规则没能补上：{e}");
            }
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
        // 仍走 stop 而不是直接丢弃，让内核的收尾只有 Kernel::stop 这一条路。
        // 旁路由不还原：内核没在跑，转发来的流量就该被挡着（计划取舍 8）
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
                gateway,
            } => {
                let r = self.start(&mut k, &flavor, &config, port, &secret, gateway.as_deref());
                // 停了旧的、新的没起成：没有内核在劫持了。旁路由留着：没有内核就该挡着
                if k.is_none() {
                    self.restore_dns();
                }
                r.map_or_else(Resp::Err, |(pid, note)| Resp::Started { pid, note })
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
                self.restore_gateway_logged();
                Resp::Ok
            }
            // Hello 上面已返回
            Req::Status | Req::Hello => status_of(k.as_ref()),
        }
    }

    /// 强制覆盖 → 写入家目录（0600）→ 用 `bin_dir` 里的内核自检。返回（内核、家目录、候选配置）
    fn prepare(
        &self,
        f: Flavor,
        config: &str,
        p: &RunParams,
    ) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        // ponytail: 别名展开由 harden 自己挡（`config::check_size`），但 16 MiB 没有别名的小节点照样能占掉 1 GB 左右。
        // 只是同用户自己打自己（服务被杀后 launchd KeepAlive 会拉起）；要根治就在限内存的子进程里解析
        if config.len() > CONFIG_LIMIT {
            return Err(tr!("配置超过 16 MiB", "The config is larger than 16 MiB").into());
        }
        let mut body = harden(f, config, p)?;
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
        if self.o.no_tun {
            // 去掉 tun 之前的那份留给测试看（旁路由的 `auto-redirect`、排除的网卡都在 tun 里）
            let _ = write_private(&file(&home, f, "hardened"), body.as_bytes());
            body = strip_tun(f, &body)?;
        }
        let cand = file(&home, f, "candidate");
        write_private(&cand, body.as_bytes())
            .map_err(|e| trf!("无法写入配置：{e}", "Cannot write the config: {e}"))?;
        kernel::check(f, &bin, &home, &cand)?;
        Ok((bin, home, cand))
    }

    /// 返回（pid，要告诉用户的话）
    fn start(
        &self,
        k: &mut Option<Running>,
        flavor: &str,
        config: &str,
        port: u16,
        secret: &str,
        gateway: Option<&str>,
    ) -> Result<(u32, Option<String>), String> {
        // 服务要退出了不再起内核：退出时停掉在跑的那个（旁路由的阻断规则留着），之后起的没人停
        Self::not_closing(&self.gateway.lock().unwrap_or_else(PoisonError::into_inner))?;
        let f = flavor_of(flavor)?;
        check_control(port, secret)?;
        let side = match gateway {
            Some(dev) => {
                let sys = self.o.gateway.as_ref().ok_or_else(no_gateway)?;
                gateway::check_dev(&sys.root, dev)?;
                // ponytail: 起来以后新插的网卡不在排除清单里，由托盘的看护在网卡变了时重启内核（任务 17）
                Some(Side {
                    dev: dev.into(),
                    others: gateway::others(sys, dev)?,
                })
            }
            None => None,
        };
        let p = params(kernel::free_port(), private_secret()?, side.as_ref());
        let (bin, home, cand) = self.prepare(f, config, &p)?;
        // 自检过了、停旧的之前打开：先挡后开转发，换内核的这一段转发来的流量落在阻断规则上
        if let Some(dev) = gateway {
            self.set_gateway(dev)?;
        }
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
            gateway: side,
            _guard: guard,
        });
        let note = match gateway {
            Some(_) => self
                .o
                .gateway
                .as_ref()
                .and_then(|s| gateway::problem(&s.run)),
            // 新的起来了再还原：这之前旧的内核（或者没有内核）时转发来的流量仍被挡着
            None => self.restore_gateway().err().map(|e| {
                trf!(
                    "旁路由改过的系统开关没能还原：{e}",
                    "Cannot restore the system settings changed for the side router: {e}"
                )
            }),
        };
        Ok((pid, note))
    }

    fn reload(&self, k: Option<&Running>, config: &str) -> Result<(), String> {
        let r = k.ok_or(tr!(
            "没有在运行的内核，先发 Start",
            "No core is running; send Start first"
        ))?;
        let k = &r.kernel;
        if k.flavor != Flavor::Mihomo {
            return Err(tr!(
                "sing-box 没有可用的热重载，要用 Start 重启",
                "sing-box cannot hot reload; restart it with Start"
            )
            .into());
        }
        // 控制接口、旁路由沿用在跑的内核的，配置里写的不算
        let p = params(k.api.port, k.api.secret.clone(), r.gateway.as_ref());
        let (_, home, cand) = self.prepare(Flavor::Mihomo, config, &p)?;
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
        self.0.restore_gateway_logged();
    }

    /// 服务要退出了（SIGTERM：`systemctl stop`、重装、卸载）：停掉内核、等它退出，之后不再起内核。**不还原**旁路由：
    /// 重装的这一会儿没有内核，阻断规则撤了、转发开关写回原值的话，本来就开着转发的机器上设备直连出去。记录和
    /// 规则留给下一个服务；要还原的走 `Stop`（托盘）和卸载脚本。
    /// 锁的次序同别处，先内核后旁路由：在旁路由那把锁下记下“在退出”就放开，再等内核那把（正在做的 Start
    /// 做完；还没打开旁路由的看到“在退出”就不打开），停内核。可以调不止一次
    #[cfg(unix)]
    pub fn close_gateway(&self) {
        let s = &self.0;
        if s.o.gateway.is_none() {
            return;
        }
        s.gateway
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closing = true;
        let mut k = s.kernel.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut old) = k.take() {
            old.kernel.stop();
        }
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
        gateway: Mutex::default(),
    });
    let handle = Handle(s.clone());
    // 重启、重装、服务被杀时内核没走正常停止，这里补还原
    s.restore_dns();
    // 旁路由只丢掉上次开机的记录。同一次开机的不还原：服务崩溃被拉起的这一会儿不能放行，托盘接着会发 Start 或 Stop
    if let Some(sys) = &s.o.gateway {
        gateway::forget_stale(sys, &s.o.dir.join(GATEWAY_BACKUP));
        let (s, sys) = (s.clone(), sys.clone());
        std::thread::Builder::new().spawn(move || s.watch_gateway(&sys))?;
    }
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
    let h = serve(o)?;
    // 能作为旁路由的平台（Linux）：被 SIGTERM（`systemctl stop`、重装、`apt remove`）时停掉内核再退出，阻断规则
    // 留着（见 `Handle::close_gateway`）
    if h.0.o.gateway.is_some() {
        platform::on_exit(move || h.close_gateway());
    }
    loop {
        std::thread::park();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config;
    use crate::kernel::{Api, free_port};
    use crate::service::sysdns::testing::Fake;
    use crate::service::tests::bare;
    use crate::service::{call, testing};
    use crate::store::Settings;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    const SECRET: &str = "sek";

    /// 测试中途失败也不留下孤儿内核
    struct StopOnDrop(PathBuf);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = call(&self.0, &Req::Stop);
        }
    }

    fn mihomo_cfg(port: u16, secret: &str, tun: bool) -> String {
        mihomo_sub("proxies: []\nrules: []\n", port, secret, tun)
    }

    fn mihomo_sub(sub: &str, port: u16, secret: &str, tun: bool) -> String {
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
        config::build(sub, &s, &p).unwrap()
    }

    fn start(socket: &Path, flavor: &str, config: &str, port: u16) -> Resp {
        let req = Req::Start {
            flavor: flavor.into(),
            config: config.into(),
            port,
            secret: SECRET.into(),
            en: false,
            gateway: None,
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

        let Resp::Started { pid, .. } = run(free_port()) else {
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

    fn start_gw(socket: &Path, config: &str, port: u16, gateway: Option<&str>) -> Resp {
        let req = Req::Start {
            flavor: "mihomo".into(),
            config: config.into(),
            port,
            secret: SECRET.into(),
            en: false,
            gateway: gateway.map(String::from),
        };
        call(socket, &req).unwrap()
    }

    /// 假的 `/proc/sys` 和命令。`seen` 记下每条命令和它执行时 `port` 上的内核（经过滤代理）有没有应答
    struct Lab {
        fake: Arc<gateway::testing::Fake>,
        seen: Arc<Mutex<Vec<(String, bool)>>>,
        port: Arc<std::sync::atomic::AtomicU16>,
    }

    fn gateway_lab(o: &mut Opts) -> Lab {
        let root = o.dir.join("sys");
        gateway::testing::lab(&root, &["eth0", "wlan0"], true);
        let fake = gateway::testing::Fake::new(&root);
        let seen: Arc<Mutex<Vec<(String, bool)>>> = Default::default();
        let port = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let (inner, s, p) = (fake.run(), seen.clone(), port.clone());
        o.gateway = Some(gateway::Sys {
            run: Arc::new(move |args: &[String]| {
                let p = p.load(std::sync::atomic::Ordering::SeqCst);
                let up = p != 0 && api(p).alive();
                s.lock().unwrap().push((args.join(" "), up));
                inner(args)
            }),
            nics: gateway::testing::nics_dir(&root),
            root,
            every: Duration::from_secs(10),
        });
        Lab { fake, seen, port }
    }

    /// 旁路由跟着内核走：起之前先挡好、开转发；内核自己退出不还原（该断网）；再起不重记原值；
    /// 不带旁路由的新内核起来以后才还原；Stop 还原；自检不过、网卡不对什么都不动
    #[test]
    fn gateway_follows_the_core() {
        let Some((_d, mut o)) = testing::start().map(|(_, o)| testing::opts(o.bin_dir)) else {
            return;
        };
        let Lab {
            fake,
            seen,
            port: now,
        } = gateway_lab(&mut o);
        let root = fake.root.clone();
        let backup = o.dir.join(GATEWAY_BACKUP);
        serve(o.clone()).unwrap();
        let _stop = StopOnDrop(o.socket.clone());
        let before = gateway::testing::tree(&root);
        let fwd = || gateway::testing::get(&root, "net/ipv4/ip_forward");
        let run = |gw: Option<&str>| {
            let port = free_port();
            now.store(port, std::sync::atomic::Ordering::SeqCst);
            (
                start_gw(&o.socket, &mihomo_cfg(port, SECRET, true), port, gw),
                port,
            )
        };
        // 改了东西的 `ip` 命令（`rule show` 只是查）
        let ip = |seen: &[(String, bool)]| -> Vec<(String, bool)> {
            seen.iter()
                .filter(|(c, _)| c.starts_with("ip ") && !c.ends_with(" rule show"))
                .cloned()
                .collect()
        };

        *fake.nft.lock().unwrap() = Some("table ip filter {\n\tchain FORWARD {\n\t\ttype filter hook forward priority filter; policy drop;\n\t\tjump DOCKER-USER\n\t}\n}\n".into());
        let (Resp::Started { pid, note }, _) = run(Some("eth0")) else {
            panic!("起不来")
        };
        assert!(
            note.is_some_and(|n| n.contains("Docker")),
            "防火墙的提示随应答回去"
        );
        *fake.nft.lock().unwrap() = None;
        let adds = ip(&seen.lock().unwrap());
        assert_eq!(adds.len(), 4, "{adds:?}");
        assert!(adds.iter().all(|(_, up)| !up), "先挡好再起内核：{adds:?}");
        assert_eq!(fwd(), "1");
        assert!(backup.exists());

        // 内核开着时改了开关（sing-box 会），之后被杀：不还原，设备该断网
        gateway::testing::like_singbox(&root);
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        let t = std::time::Instant::now();
        while status(&o.socket).0 {
            assert!(t.elapsed() < Duration::from_secs(5), "内核没退出");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fwd(), "1", "内核自己退出不还原");
        assert_eq!(fake.rules().len(), 4);
        assert!(backup.exists());

        // 再起：原值还是最早那份
        let (Resp::Started { .. }, _) = run(Some("eth0")) else {
            panic!("起不来")
        };
        assert_eq!(fake.rules().len(), 4, "规则不重复");
        // 不带旁路由：新的起来以后才还原
        seen.lock().unwrap().clear();
        let (Resp::Started { note, .. }, _) = run(None) else {
            panic!("起不来")
        };
        assert_eq!(note, None);
        let dels = ip(&seen.lock().unwrap());
        assert!(
            !dels.is_empty() && dels.iter().all(|(_, up)| *up),
            "{dels:?}"
        );
        assert_eq!(gateway::testing::tree(&root), before, "还原成最早的原值");
        assert!(fake.rules().is_empty() && !backup.exists());

        // Stop 还原
        let (Resp::Started { .. }, _) = run(Some("eth0")) else {
            panic!("起不来")
        };
        assert_eq!(fwd(), "1");
        assert!(matches!(call(&o.socket, &Req::Stop).unwrap(), Resp::Ok));
        assert_eq!(gateway::testing::tree(&root), before);
        assert!(fake.rules().is_empty() && !backup.exists());

        // 自检不过、网卡不对：什么都不动，在跑的内核照常
        let (Resp::Started { .. }, port) = run(None) else {
            panic!("起不来")
        };
        seen.lock().unwrap().clear();
        let bad = "proxies:\n  - {name: a, type: naive}\n";
        assert!(err(start_gw(&o.socket, bad, free_port(), Some("eth0"))).contains("配置自检失败"));
        for dev in ["../eth0", "nope", "lo"] {
            let cfg = mihomo_cfg(free_port(), SECRET, true);
            assert!(!err(start_gw(&o.socket, &cfg, free_port(), Some(dev))).is_empty());
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "{:?}",
            seen.lock().unwrap()
        );
        // 列不出网卡就算不出排除清单，不能当成“什么都不用排除”：同样什么都不动
        std::fs::remove_dir_all(gateway::testing::nics_dir(&root)).unwrap();
        let cfg = mihomo_cfg(free_port(), SECRET, true);
        let e = err(start_gw(&o.socket, &cfg, free_port(), Some("eth0")));
        assert!(e.contains("网卡清单"), "{e}");
        assert!(seen.lock().unwrap().is_empty() && !backup.exists());
        assert_eq!(gateway::testing::tree(&root), before);
        assert!(api(port).alive(), "旧内核还在");
    }

    /// 只有 Linux 能作为旁路由（别的平台 `Opts.gateway` 是 None）
    #[test]
    fn gateway_needs_linux() {
        let (_d, o) = bare();
        let e = err(start_gw(
            &o.socket,
            "proxies: []\n",
            free_port(),
            Some("eth0"),
        ));
        assert!(e.contains("Linux"), "{e}");
    }

    /// 服务启动时：上次开机的记录丢掉、什么都不写；同一次开机的留着、也不还原（服务崩溃重启的那一会儿不能放行）
    #[test]
    fn gateway_record_on_service_start() {
        let (d, mut o) = testing::opts(PathBuf::from("/nonexistent"));
        let fake = gateway_lab(&mut o).fake;
        let backup = o.dir.join(GATEWAY_BACKUP);
        let sys = o.gateway.clone().unwrap();
        gateway::set(&sys, &backup, "eth0").unwrap();
        serve(o.clone()).unwrap();
        assert!(backup.exists());
        assert_eq!(
            gateway::testing::get(&fake.root, "net/ipv4/ip_forward"),
            "1"
        );
        assert_eq!(fake.rules().len(), 4);

        let stale = r#"{"boot":"another","dev":"eth0","saved":{"ipv4/ip_forward":"0"}}"#;
        std::fs::write(&backup, stale).unwrap();
        let before = gateway::testing::tree(&fake.root);
        serve(Opts {
            socket: d.path().join("t.sock"),
            ..o
        })
        .unwrap();
        assert!(!backup.exists());
        assert_eq!(gateway::testing::tree(&fake.root), before);
    }

    /// 服务被 SIGTERM（`systemctl stop`、重装、卸载）：停内核就退出，不还原——重装的这一会儿设备不能直连出去。
    /// 阻断规则和记录留着，新服务接着用；之后不再打开、不再起内核。还原只走 `Stop` 和卸载脚本
    #[test]
    fn closing_the_service_keeps_the_block() {
        let Some((d, mut o)) = testing::start().map(|(_, o)| testing::opts(o.bin_dir)) else {
            return;
        };
        let fake = gateway_lab(&mut o).fake;
        let sys = o.gateway.clone().unwrap();
        let backup = o.dir.join(GATEWAY_BACKUP);
        gateway::set(&sys, &backup, "eth0").unwrap();
        let on = gateway::testing::tree(&fake.root);
        let rules = fake.rules();
        let h = serve(o.clone()).unwrap();
        h.close_gateway();
        h.close_gateway();
        assert_eq!(gateway::testing::tree(&fake.root), on);
        assert_eq!(fake.rules(), rules);
        assert!(backup.exists());
        let _stop = StopOnDrop(o.socket.clone());
        let port = free_port();
        let cfg = mihomo_cfg(port, SECRET, true);
        let e = err(start_gw(&o.socket, &cfg, port, Some("eth0")));
        assert!(e.contains("退出"), "{e}");
        // 不带旁路由的也不起：服务要退出了
        let e = err(start(&o.socket, "mihomo", &cfg, port));
        assert!(e.contains("退出"), "{e}");
        assert!(!status(&o.socket).0);
        // 重装后的新服务
        serve(Opts {
            socket: d.path().join("new.sock"),
            ..o
        })
        .unwrap();
        assert_eq!(gateway::testing::tree(&fake.root), on);
        assert_eq!(fake.rules(), rules);
    }

    /// SIGTERM 来时还有一次 Start 没做完：等它做完、停掉内核、等内核退出才返回（返回后进程就没了），阻断规则一直在
    #[test]
    fn closing_stops_the_core_and_keeps_the_block() {
        let Some((_d, mut o)) = testing::start().map(|(_, o)| testing::opts(o.bin_dir)) else {
            return;
        };
        let Lab {
            fake,
            seen,
            port: now,
        } = gateway_lab(&mut o);
        let root = fake.root.clone();
        let backup = o.dir.join(GATEWAY_BACKUP);
        let h = serve(o.clone()).unwrap();
        let _stop = StopOnDrop(o.socket.clone());
        let s = h.0.clone();

        // 一次还在做的 Start：拿着内核那把锁
        let mut k = s.kernel.lock().unwrap();
        let port = free_port();
        now.store(port, std::sync::atomic::Ordering::SeqCst);
        let cfg = mihomo_cfg(port, SECRET, true);
        s.start(&mut k, "mihomo", &cfg, port, SECRET, Some("eth0"))
            .unwrap();
        let closer = std::thread::spawn(move || h.close_gateway());
        std::thread::sleep(Duration::from_millis(300));
        assert!(!closer.is_finished(), "Start 没做完不返回");
        // 这时 Start 才走到打开旁路由：不再打开
        let e = s
            .start(&mut k, "mihomo", &cfg, port, SECRET, Some("eth0"))
            .unwrap_err();
        assert!(e.contains("退出"), "{e}");
        seen.lock().unwrap().clear();
        drop(k);
        closer.join().unwrap();

        assert!(!api(port).alive(), "内核停了");
        assert!(!status(&o.socket).0);
        assert_eq!(gateway::testing::get(&root, "net/ipv4/ip_forward"), "1");
        assert_eq!(fake.rules().len(), 4);
        assert!(backup.exists());
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().all(|(c, _)| !c.contains(" rule del ")),
            "{seen:?}"
        );
    }

    /// Reload 沿用起内核时的旁路由：`auto-redirect` 和排除的网卡都在，不重算（新插的网卡由托盘重启内核时算），
    /// 配置里写的不算
    #[test]
    fn reload_keeps_the_gateway() {
        let Some((_d, mut o)) = testing::start().map(|(_, o)| testing::opts(o.bin_dir)) else {
            return;
        };
        let Lab {
            fake, port: now, ..
        } = gateway_lab(&mut o);
        serve(o.clone()).unwrap();
        let _stop = StopOnDrop(o.socket.clone());
        let port = free_port();
        now.store(port, std::sync::atomic::Ordering::SeqCst);
        let started = start_gw(
            &o.socket,
            &mihomo_cfg(port, SECRET, true),
            port,
            Some("eth0"),
        );
        assert!(matches!(started, Resp::Started { .. }), "{started:?}");
        let hardened = o.dir.join("mihomo/hardened.yaml");
        let tun = || -> serde_yaml_ng::Value {
            let text = std::fs::read_to_string(&hardened).unwrap();
            serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&text).unwrap()["tun"].clone()
        };
        let want: serde_yaml_ng::Value = serde_yaml_ng::from_str("[wlan0]").unwrap();
        assert_eq!(tun()["auto-redirect"], true);
        assert_eq!(tun()["exclude-interface"], want);

        gateway::testing::add_nic(&fake.root, "eth1", true);
        std::fs::remove_file(&hardened).unwrap();
        let sub =
            "tun: {enable: true, auto-redirect: false, include-interface: [eth0]}\nproxies: []\n";
        let r = call(
            &o.socket,
            &Req::Reload {
                config: sub.into(),
                en: false,
            },
        )
        .unwrap();
        assert!(matches!(r, Resp::Ok), "{r:?}");
        assert_eq!(tun()["auto-redirect"], true);
        assert_eq!(tun()["exclude-interface"], want);
        assert!(tun().get("include-interface").is_none());
        assert!(api(port).alive());
    }

    /// 托盘没在跑时没人发请求：服务自己定时核对，被别人删掉的阻断规则照样补上；服务要退出了就停手
    #[test]
    fn the_service_puts_back_rules_by_itself() {
        let (_d, mut o) = testing::opts(PathBuf::from("/nonexistent"));
        let fake = gateway_lab(&mut o).fake;
        o.gateway.as_mut().unwrap().every = Duration::from_millis(20);
        let sys = o.gateway.clone().unwrap();
        let backup = o.dir.join(GATEWAY_BACKUP);
        gateway::set(&sys, &backup, "eth0").unwrap();
        let full = fake.rules();
        // 起服务之前删，不跟定时核对抢
        fake.rules.lock().unwrap().clear();
        let h = serve(o.clone()).unwrap();
        let t = std::time::Instant::now();
        while fake.rules() != full {
            assert!(t.elapsed() < Duration::from_secs(5), "{:?}", fake.rules());
            std::thread::sleep(Duration::from_millis(10));
        }

        // 要退出了：记录还在也不再加规则
        h.close_gateway();
        gateway::set(&sys, &backup, "eth0").unwrap();
        fake.rules.lock().unwrap().clear();
        std::thread::sleep(Duration::from_millis(200));
        assert!(fake.rules().is_empty(), "{:?}", fake.rules());
    }

    /// 旁路由时局域网入口只开在选定的网卡上
    #[test]
    fn lan_addrs_follow_the_chosen_nic() {
        let ip = |s: &str| s.parse::<std::net::Ipv4Addr>().unwrap();
        let devs: Vec<(String, std::net::Ipv4Addr)> = [
            ("eth0", "192.168.1.5"),
            ("eth0", "192.168.1.6"),
            ("wlan0", "10.0.0.2"),
        ]
        .map(|(n, a)| (n.to_string(), ip(a)))
        .into();
        assert_eq!(
            lan_addrs(&devs, None),
            devs.iter().map(|d| d.1).collect::<Vec<_>>()
        );
        assert_eq!(
            lan_addrs(&devs, Some("eth0")),
            [ip("192.168.1.5"), ip("192.168.1.6")]
        );
        assert!(lan_addrs(&devs, Some("eth1")).is_empty());
        assert!(lan_addrs(&[], None).is_empty());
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
        let Resp::Started { pid, .. } =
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
        let Resp::Started { pid, .. } =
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
        let sub = "proxy-groups:\n  - {name: 组, type: select, proxies: [DIRECT, REJECT]}\n";
        let cfg = mihomo_sub(sub, port, SECRET, false);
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
        let Resp::Started { pid: pid1, .. } =
            start(&o.socket, "mihomo", &mihomo_cfg(p1, SECRET, false), p1)
        else {
            panic!()
        };
        let Resp::Started { pid: pid2, .. } =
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
        let sub = "proxy-groups:\n  - {name: G2, type: select, proxies: [DIRECT]}\n";
        let other = mihomo_sub(sub, free_port(), "other", false);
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
                gateway: None,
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
}
