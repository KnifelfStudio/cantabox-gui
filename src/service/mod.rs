//! TUN 服务（3a 设计 §4.1、§4.2）：root 的 LaunchDaemon，托盘经套接字让它启动、重载、停止内核。
//! 一行一个 JSON，不带令牌：身份靠套接字权限（交给安装者、0600）加每个连接核对对端 euid。
//! 这里是两头共用的协议和托盘这一头；服务那一头在 `server`。
pub(crate) mod gateway;
mod guard;
mod harden;
mod server;
pub(crate) mod sysdns;

#[cfg(unix)]
pub use server::run;
pub(crate) use server::serve_each;
// Unix 上只有测试直接起服务，平时走 `run`
#[cfg(any(test, windows))]
pub use server::serve;

use crate::kernel::Flavor;
use interprocess::local_socket::{GenericFilePath, Stream, prelude::*};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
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
/// 7：TUN 一律接管 IPv6（系统禁用了的除外）；sing-box 出站改成只放行认识的（`bridge` 能改路由表）；
/// 拒绝靠 YAML 别名撑大的配置；写给 mihomo 的配置改成 JSON（重新输出 YAML 会丢引号）。
/// Linux 旁路由（`Start.gateway`、`Started.note`，都带缺省值）也算在这一版：7 发布前加的，不再加一
/// 8：`harden` 放行只听本机的流量隧道
/// 9：`harden` 放行只听本机的节点测速入口
/// 10：`harden` 放行 `config::FORCE_UDP` 这一句
pub const PROTO: u32 = 10;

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
        /// 作为旁路由（只有 Linux）：局域网那块网卡的名字。服务打开转发、挡住没进 TUN 的转发流量，
        /// 局域网入口只开在这块网卡上（见 `gateway`）
        #[serde(default)]
        gateway: Option<String>,
    },
    /// 仅 mihomo：sing-box 没有可用的热重载，托盘改发 `Start`。旁路由沿用在跑的内核的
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
        /// 起来了但有话要说：旁路由时防火墙挡着转发（`gateway::problem`），或停用旁路由时没还原成
        #[serde(default)]
        note: Option<String>,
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
    /// 旁路由要动的系统（`platform::gateway`）；None = 这个平台不能作为旁路由
    pub gateway: Option<gateway::Sys>,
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

impl ServiceState {
    /// 这时开 TUN 要先装（重装）服务。别的用户的服务不能动，开 TUN 直接报错，见 `Engine::set_tun`
    pub fn needs_install(self) -> bool {
        !matches!(self, ServiceState::Ready | ServiceState::OtherUser)
    }
}

/// 协议里的种类名，也是家目录名。托盘侧（`Kernel::spawn_in_service`）也用它，别在别处另写一份
pub(crate) fn name(f: Flavor) -> &'static str {
    match f {
        Flavor::Mihomo => "mihomo",
        Flavor::SingBox => "singbox",
    }
}

fn connect(socket: &Path) -> io::Result<Stream> {
    let conn = Stream::connect(socket.to_fs_name::<GenericFilePath>()?)?;
    // 测试里的临时服务是当前用户起的
    if socket == Path::new(crate::platform::SERVICE_SOCKET) {
        crate::platform::check_pipe_owner(&conn, false)?;
    }
    Ok(conn)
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
    use std::sync::{Arc, Mutex};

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
            gateway: None,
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
                    Req::Start { .. } => ("Start", Resp::Started { pid: 1, note: None }),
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
        start_with(|_| {})
    }

    /// 同 `start`，起服务前再改一下选项（旁路由的测试换上假的系统、换掉内核）
    pub fn start_with(edit: impl FnOnce(&mut Opts)) -> Option<(tempfile::TempDir, Opts)> {
        let m = std::env::var_os("CANTABOX_MIHOMO")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/mihomo")
            });
        match m.parent() {
            Some(dir) if dir.join(Flavor::Mihomo.exe()).is_file() => {
                let (d, mut o) = opts(dir.to_path_buf());
                edit(&mut o);
                serve(o.clone()).unwrap();
                Some((d, o))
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
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    /// 不起内核的测试用：bin_dir 里没有内核
    pub(super) fn bare() -> (tempfile::TempDir, Opts) {
        testing::serve_in(PathBuf::from("/nonexistent"))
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
