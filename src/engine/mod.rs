//! 托盘进程的核心：订阅库、内核进程、系统代理的唯一所有者（设计 §4 处理流程、§7）。
//! 所有改动配置的操作都走 `apply`：候选配置 → 自检 → 重载/启动 → 成功才升级为“可用配置”。
//! 可用配置只存当前这一种：mihomo 的 good.yaml（兼容模式连同 singbox/good.json），或 singbox/main-good.json。
mod chores;

use crate::backup::webdav::{self, Dav};
use crate::backup::{self, Backup};
use crate::config::mask;
use crate::config::overlay::{self, Match};
use crate::config::relay::RelayParams;
use crate::config::script::Script;
use crate::config::{self, Part, RunParams};
use crate::deeplink::Import;
use crate::hotkey;
use crate::i18n::localize;
use crate::ipc::Secret;
use crate::kernel::groups::{Group, current_node, proxy_groups, set_of, testable};
use crate::kernel::{self, Api, Fault, Flavor, Kernel};
use crate::platform::sysproxy;
use crate::service::{self, Req, Resp, ServiceState};
use crate::store::{
    AUTO_TESTS, BACKUP_EVERY, NODE_SORTS, PortKind, RuleOff, RunInfo, ScriptMeta, Settings, Site,
    Store, SubMeta, THEMES, check_bypass, check_ports, check_sites, random_hex, valid_test_url,
    write_private,
};
use crate::subscription;
use crate::update::geo;
use crate::update::upgrade;
use crate::update::{self, AppCheck, Source, Stop, Watch};
use chores::Chores;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// sing-box 当主内核时的可用配置（在 `singbox_dir` 下）
const SB_GOOD: &str = "main-good.json";

type SetProxy = Box<dyn Fn(u16, bool, &[String]) -> Result<(), String> + Send + Sync>;
type ProxyNow = Box<dyn Fn(u16, bool) -> Option<sysproxy::Now> + Send + Sync>;

/// 系统代理怎么设、现在是什么样（`sysproxy::set`、`sysproxy::now`）。注入，测试换成假的
pub struct ProxyCtl {
    pub set: SetProxy,
    pub now: ProxyNow,
}

impl ProxyCtl {
    fn system() -> ProxyCtl {
        ProxyCtl {
            set: Box::new(sysproxy::set),
            now: Box::new(sysproxy::now),
        }
    }

    /// 测试用：不看绕过名单，读不到现状
    #[cfg(test)]
    pub fn fake(set: impl Fn(u16, bool) -> Result<(), String> + Send + Sync + 'static) -> ProxyCtl {
        ProxyCtl {
            set: Box::new(move |port, on, _| set(port, on)),
            now: Box::new(|_, _| None),
        }
    }
}

/// TUN 服务在哪、怎么装卸（3a 设计 §4.1、§8 建议像 `ProxyCtl` 一样注入，测试指向临时服务）
pub struct ServiceCfg {
    pub socket: PathBuf,
    pub install: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
    pub uninstall: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
}

impl ServiceCfg {
    /// 生产用：系统套接字；安装、卸载弹系统授权框（会阻塞到用户操作完）
    pub fn system(store: &Store) -> ServiceCfg {
        let home = store.mihomo_dir();
        let store = store.clone();
        ServiceCfg {
            socket: crate::platform::SERVICE_SOCKET.into(),
            install: Box::new(move || {
                let a = crate::platform::InstallArgs {
                    exe: std::env::current_exe().map_err(|e| {
                        trf!("找不到本程序：{e}", "Cannot locate this program: {e}")
                    })?,
                    // 装的时候才找：内核可能刚更新过
                    mihomo: kernel::find_binary(Flavor::Mihomo, &store)?,
                    // 安装脚本总是复制两个内核（sing-box 订阅与兼容模式都要它）
                    singbox: kernel::find_binary(Flavor::SingBox, &store).map_err(|e| {
                        trf!(
                            "安装 TUN 服务需要 sing-box：{e}",
                            "Installing the TUN service needs sing-box: {e}"
                        )
                    })?,
                    user_mihomo_home: home.clone(),
                    owner: crate::platform::current_owner()?,
                };
                crate::platform::install_service(&a)?;
                // 在引擎锁外（安装闭包本来就不持锁）
                wait_ready(
                    || service::state(Path::new(crate::platform::SERVICE_SOCKET)),
                    Duration::from_secs(5),
                )
            }),
            uninstall: Box::new(crate::platform::uninstall_service),
        }
    }

    /// 测试用：安装、卸载都是空操作
    #[cfg(test)]
    pub fn noop(socket: PathBuf) -> ServiceCfg {
        ServiceCfg {
            socket,
            install: Box::new(|| Ok(())),
            uninstall: Box::new(|| Ok(())),
        }
    }
}

/// 引擎改整台机器的两条路：系统代理（`proxy`）和 TUN 服务。开发实例两条都断开（7a 设计 §1.1）：
/// 服务的套接字全机共用，托盘启动时会把服务里在跑的内核当孤儿停掉，直接断了正在用的那个 CantaBox 的网。
/// 系统代理的现状也不读：设是空操作，读到真的就会以为被别人改掉
fn host(store: &Store, dev: bool, proxy: ProxyCtl) -> (ProxyCtl, ServiceCfg) {
    if !dev {
        return (proxy, ServiceCfg::system(store));
    }
    let refuse = || {
        Err(tr!(
            "开发实例（CANTABOX_DEV）不能动 TUN 服务",
            "A development instance (CANTABOX_DEV) must not touch the TUN service"
        )
        .to_string())
    };
    let proxy = ProxyCtl {
        set: Box::new(|port, on, _| {
            eprintln!("cantabox-gui: 开发实例，没有改系统代理（端口 {port}，开 = {on}）");
            Ok(())
        }),
        now: Box::new(|_, _| None),
    };
    let svc = ServiceCfg {
        // 没人在听的地址，状态就是“未安装”。Windows 上套接字是命名管道，不在目录里
        socket: if cfg!(windows) {
            r"\\.\pipe\cantabox-gui.no-service".into()
        } else {
            store.dir().join("no-service.sock")
        },
        install: Box::new(refuse),
        uninstall: Box::new(refuse),
    };
    (proxy, svc)
}

/// 全局模式走 GLOBAL 组，mihomo 缺省给它选 DIRECT，不管的话切到全局就成了全部直连：用户没给这份订阅手选过、
/// 或选的已经不在了，就让它跟着主策略组。看的是我们存的选择，不是内核现在的：它的缓存按组名记，几份订阅混在一起。
/// 问不到、选不上都算了，首页会说现在走的是直连。sing-box 的 GLOBAL 是合成的或订阅自己写的，缺省都不是直连，不管
fn aim_global(k: &Kernel, sub: &SubMeta) {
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

/// 断开 `old(chains)` 为真的连接，免得换了节点还走旧的（7a 设计 §1.3）。断不开不算切换失败。
/// 要逐条发请求，调用时别拿着引擎锁
fn close_conns(api: &kernel::Api, old: impl Fn(&[&str]) -> bool) -> Result<(), String> {
    let list = api.connections()?;
    for c in list["connections"].as_array().into_iter().flatten() {
        let chains = c["chains"].as_array().into_iter().flatten();
        let chains: Vec<&str> = chains.filter_map(|n| n.as_str()).collect();
        if let Some(id) = c["id"].as_str().filter(|_| old(&chains)) {
            let _ = api.close_connection(id);
        }
    }
    Ok(())
}

/// `chains` 从节点到最外层的组，组的前一项就是建立连接时它选的那个。只看“经过这个组”的话，
/// 切换之后刚建的连接、又点了一次原来那个节点都会误断
fn left_behind(chains: &[&str], group: &str, now: &str) -> bool {
    chains.windows(2).any(|w| w[1] == group && w[0] != now)
}

/// `launchctl bootstrap`、`systemctl restart`、`sc start` 返回时服务可能还没绑好套接字/管道：装完每 100 毫秒问一次，等它应答再开 TUN，
/// 否则装完紧接着的第一次开 TUN 会失败
fn wait_ready(mut state: impl FnMut() -> ServiceState, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let now = state();
        if now == ServiceState::Ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            // 刚装的服务版本不对，只会是磁盘上的程序比正在跑的托盘新（运行时被覆盖升级）
            return Err(if now == ServiceState::Outdated {
                tr!(
                    "装好的 TUN 服务和正在运行的 CantaBox 版本不一致，请从托盘菜单退出 CantaBox 再打开",
                    "The installed TUN service does not match the running CantaBox. Quit CantaBox from the tray menu and open it again"
                )
            } else {
                tr!(
                    "TUN 服务已安装但没有应答，请稍后再试",
                    "The TUN service is installed but not responding; try again shortly"
                )
            }
            .into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Status {
    pub running: bool,
    pub error: Option<String>,
    /// `error` 是内核自检没过：配置写错了，不是端口、中转这些
    #[serde(default)]
    pub bad_config: bool,
    pub controller: String,
    pub secret: String,
    pub mode: String,
    pub system_proxy: bool,
    pub active: Option<String>,
    pub mixed_port: u16,
    /// 单独的 HTTP、SOCKS 端口，0 = 关
    pub http_port: u16,
    pub socks_port: u16,
    pub allow_lan: bool,
    pub proxy_guard: bool,
    pub proxy_bypass: Vec<String>,
    /// 系统代理被改掉又设不回去的原因（7b 设计 §2.1）
    pub proxy_error: Option<String>,
    /// 兼容模式的原因（如 `naive ×1`）；没有中转节点时为 None（设计 §6）
    pub compat: Option<String>,
    /// 兼容模式下 sing-box 中转的控制接口（端口, 密钥），窗口读它的日志流（4b 设计 §3）
    pub relay: Option<(u16, String)>,
    /// 规则/全局/直连切换是否有效：sing-box 订阅没写 `clash_mode` 规则时切了没效果（设计 §9）
    pub mode_switch: bool,
    /// TUN 设置值（不是内核此刻的位置；开关失败时已改回）
    pub tun: bool,
    pub service: ServiceState,
    /// 全局脚本，按运行顺序
    #[serde(default)]
    pub scripts: Vec<ScriptInfo>,
    /// 配置换过几次。脚本、覆写存了盘会自动应用，窗口靠它知道规则要重读
    #[serde(default)]
    pub applied: u64,
    /// 全局覆写、当前订阅自己的覆写上次出错原因（第七阶段设计 §3.1）
    pub override_error: Option<String>,
    pub sub_override_error: Option<String>,
    pub import: Option<PendingImport>,
    /// 界面偏好（见 `Settings`），窗口据此显示
    pub theme: String,
    pub lang: String,
    pub test_url: String,
    /// 测试页的网站（5d 设计 §3）
    pub test_sites: Vec<Site>,
    pub silent_start: bool,
    pub close_on_switch: bool,
    pub tray_speed: bool,
    pub backup_every_h: u32,
    /// 定时备份没存成的原因，存成了才清掉
    pub backup_error: Option<String>,
    pub webdav: Option<DavInfo>,
    /// 定时备份没传成的原因，传成了才清掉
    pub webdav_error: Option<String>,
    pub auto_check: bool,
    /// 应用能不能自己升级；不能就只给下载页
    pub can_upgrade: bool,
    pub upgrading: bool,
    /// 上次升级没成的原因
    pub upgrade_error: Option<String>,
    /// 自动检查查到的、比现在用的新的版本（名字, 版本）
    pub updates: Vec<(String, String)>,
    #[serde(default)]
    pub download: Option<Download>,
    /// 地理数据是什么时候的，Unix 秒
    pub geo_at: Option<u64>,
    pub node_sort: String,
    pub auto_test_min: u32,
    pub hotkeys: BTreeMap<String, String>,
    /// 动作 → 注册不上的原因
    pub hotkey_errors: BTreeMap<String, String>,
}

/// 正在下载的（操作反馈设计 §11）
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Download {
    /// 内核的名字、`APP` 或 `GEO`
    pub what: String,
    pub done: u64,
    /// 0 = 还不知道
    pub total: u64,
}

/// 填过的 WebDAV。密码不给窗口
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DavInfo {
    pub url: String,
    pub user: Secret,
    pub auto: bool,
}

/// 给一条连接加的规则
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NewRule {
    /// 打开表单时用着的订阅：中途换了就不能写进别的订阅
    pub sub: String,
    pub kind: Match,
    pub value: String,
    pub target: String,
    /// 加好后断开的那条连接，让它按新规则重连；已经关了的是 None
    pub conn: Option<String>,
}

/// 等用户确认的 `clash://` 链接。完整地址不发给窗口：它等同密码，确认时按编号说是哪一个
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PendingImport {
    pub id: u64,
    pub host: String,
    pub name: String,
    /// 按链接的协议先选好的订阅类型。旧托盘不发
    #[serde(default)]
    pub kind: String,
    /// 链接用不了的原因；这时上面几样是空的
    pub error: Option<String>,
}

/// 给窗口看的当前配置，口令已遮盖
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConfigView {
    /// 主内核："mihomo" | "sing-box"
    pub kernel: String,
    pub main: String,
    /// 兼容模式下的 sing-box 中转配置
    pub relay: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KernelInfo {
    pub name: String,
    /// 空 = 找不到或问不出版本
    pub version: String,
    /// 找不到内核时是原因
    pub path: String,
}

/// 记下来的错误按现在的语言说
fn said(e: &Option<String>) -> Option<String> {
    e.as_deref().map(localize)
}

fn new_config() -> &'static str {
    tr!("新的配置", "The new config")
}

fn override_failed(e: impl std::fmt::Display) -> String {
    trf!(
        "没能改这份订阅的覆写：{e}",
        "Cannot change this subscription's override: {e}"
    )
}

/// None = 没有这个文件；读不了的是原因
type Text = Option<Result<String, String>>;

/// 设置页上的一个全局脚本
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ScriptInfo {
    pub id: String,
    pub name: String,
    pub on: bool,
    /// 上次应用时它出的错；只有开着的会有
    pub error: Option<String>,
}

/// 用户自己的改动：两份覆写和开着的全局脚本现在的内容
#[derive(Default, Clone, PartialEq)]
struct Custom {
    global: Text,
    own: Text,
    scripts: Vec<(ScriptMeta, Result<String, String>)>,
}

struct Inner {
    kernel: Option<Kernel>,
    /// 兼容模式下 sing-box 中转进程（设计 §6）
    relay: Option<Kernel>,
    /// 换 sing-box 的过程中另一个（新起的或待停的）；见 `RunInfo.relay_spare`
    relay_spare: Option<crate::store::ProcRef>,
    /// 正在启动的主内核；见 `RunInfo.starting`
    starting: Option<crate::store::ProcRef>,
    compat: Option<String>,
    mode_switch: bool,
    /// 上次应用时出错的全局脚本：编号和原因
    script_error: Option<(String, String)>,
    override_error: Option<String>,
    sub_override_error: Option<String>,
    /// 见 `Status.applied`
    applied: u64,
    /// 上次应用时读到的覆写和脚本；`poll_custom` 发现不一样才重新应用
    custom_seen: Custom,
    params: Option<RunParams>,
    error: Option<Fault>,
    /// 我们把系统代理设到了哪个端口，None = 没设（同时落盘在 run.json，托盘崩溃后下次启动据此恢复）。
    /// 关的时候要按它关：设置里的混合端口可能已经改了
    sysproxy_port: Option<u16>,
    watch: sysproxy::Watch,
    /// 看护系统代理时设不回去的原因
    proxy_error: Option<String>,
    tick_at: (Instant, SystemTime),
    /// 上次自动测速
    tested_at: Option<Instant>,
    /// 订阅 → 自动更新失败后，什么时候可以再试
    retry_update_at: BTreeMap<String, Instant>,
    retry_apply_at: Option<Instant>,
    /// 局域网监听没跟上换了的网络，什么时候可以再试
    retry_lan_at: Option<Instant>,
    /// 最近一次加的规则
    undo: Option<Undo>,
}

/// 撤销一次“加规则”要用的（操作反馈设计 §9）：那份覆写加之前、加之后的样子
struct Undo {
    sub: String,
    /// 加的那条
    line: String,
    /// None = 原来没有文件
    before: Option<String>,
    after: String,
    /// 加的时候顺带打开了的停用记录
    off: Vec<RuleOff>,
}

/// 一份订阅里用户自己改的：覆写全文（None = 没有文件）和停用的规则
#[derive(Clone, PartialEq)]
struct Own {
    text: Option<String>,
    off: Vec<RuleOff>,
}

/// 规则页要的，都是当前订阅的。sing-box 订阅什么都没有
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct RuleBook {
    /// 覆写里自己加的
    pub own: Vec<String>,
    pub off: Vec<RuleOff>,
    /// 在用的配置里的每一条，内核给的规则和它一一对应
    pub lines: Vec<String>,
}

/// 内核从哪下载。测试换成本机的假下载源
pub struct Releases {
    pub source: Source,
    /// 由环境变量指定的内核（按 `Flavor` 排）：装进数据目录也用不上，不给更新
    pub pinned: [bool; 2],
}

/// 一个内核的检查结果
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UpdateCheck {
    pub name: String,
    /// 和本地版本不同的最新版；None = 已是最新或没查成
    pub newer: Option<String>,
    pub error: Option<String>,
}

impl Releases {
    fn github() -> Releases {
        Releases {
            source: Source::github(),
            pinned: [Flavor::Mihomo, Flavor::SingBox]
                .map(|f| std::env::var_os(f.env_var()).is_some()),
        }
    }
}

#[derive(Default)]
struct ImportSlot {
    /// 编号只增不减：窗口确认的必须就是它显示的那个
    last_id: u64,
    link: Option<Result<Import, String>>,
    /// 正在添加：连点两下不能加出两份
    adding: bool,
}

/// 定时杂事的状态。拿着这把锁时不联网、不去等引擎锁
#[derive(Default)]
struct ChoreState {
    saved: Chores,
    backup_error: Option<String>,
    /// 没做成的，什么时候可以再试
    retry_backup_at: Option<Instant>,
    webdav_error: Option<String>,
    retry_upload_at: Option<Instant>,
    retry_check_at: Option<Instant>,
    /// 正在升级应用。备好之后也不改回来：托盘马上就退出
    upgrading: bool,
    upgrade_error: Option<String>,
}

/// 查更新的结果、下载进度里应用自己叫什么
pub const APP: &str = "CantaBox";
/// 下载进度里地理数据叫什么
pub const GEO: &str = "geo";
/// 自动检查更新：每天一次；没查成，多久之后再试
const CHECK_EVERY: u64 = 86400;
const CHECK_RETRY: Duration = Duration::from_secs(3600);
/// 定时杂事没做成，隔多久再试
const CHORE_RETRY: Duration = Duration::from_secs(600);

type LanAddrs = Box<dyn Fn() -> Vec<std::net::Ipv4Addr> + Send + Sync>;

pub struct Engine {
    releases: OnceLock<Releases>,
    /// 本机现在的局域网地址。没设就是没有：测试漏了设，也不会真的对外监听
    lan: OnceLock<LanAddrs>,
    /// 应用是怎么装的，None = 不能自己升级。没设也是不能：测试漏了设，也不会真的去换
    kind: OnceLock<Option<upgrade::Kind>>,
    /// 测试里假的 WebDAV 在哪；正式代码只收 https，造不出明文的
    #[cfg(test)]
    dav_base: OnceLock<ureq::http::Uri>,
    /// 一次只更新一个内核
    updating: Mutex<()>,
    /// 正在下的东西叫什么、下到哪了。单独一把锁：随时要能看、能取消，不能去等引擎锁
    download: Mutex<Option<(String, Arc<Watch>)>>,
    store: Store,
    /// 两个内核的位置与版本（按 `Flavor` 排）：更新内核后会变
    bins: Mutex<[Result<PathBuf, String>; 2]>,
    versions: Mutex<[Option<String>; 2]>,
    proxy: ProxyCtl,
    svc: ServiceCfg,
    /// 开关 TUN、卸载服务一次只做一个：托盘菜单与窗口 IPC 可能同时来，不能弹两个授权框
    toggling: Mutex<()>,
    /// 托盘注册热键时回报的错误。单独一把锁：UI 线程写它，不能去等引擎锁
    hotkey_errors: Mutex<BTreeMap<String, String>>,
    /// 等用户确认的链接，只留最后一个。单独一把锁：UI 线程写它，不能去等引擎锁
    import: Mutex<ImportSlot>,
    chores: Mutex<ChoreState>,
    inner: Mutex<Inner>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 从 sing-box 的可用配置读回控制接口，回退时按原样重起
fn singbox_run_params(path: &Path) -> Option<RunParams> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let api = &v["experimental"]["clash_api"];
    Some(RunParams {
        controller_port: api["external_controller"]
            .as_str()?
            .rsplit(':')
            .next()?
            .parse()
            .ok()?,
        secret: api["secret"].as_str()?.to_string(),
        ..Default::default()
    })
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

/// 从 good.yaml 读回 mihomo 的控制接口与密钥
fn mihomo_run_params(path: &Path) -> Option<RunParams> {
    let v: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some(RunParams {
        controller_port: v
            .get("external-controller")?
            .as_str()?
            .rsplit(':')
            .next()?
            .parse()
            .ok()?,
        secret: v.get("secret")?.as_str()?.to_string(),
        ..Default::default()
    })
}

/// 切模式只改内核接口、不重写可用配置，按它重起（换内核、回退）前把模式补进去。
/// 不能等起来后再 PATCH：mihomo 先开控制接口、后读完配置，启动中的 PATCH 会被配置里的旧模式盖掉
/// （实测 400 次丢 3 次），它还会按当时的监听端口重建监听
fn sync_mode(good: &Path, mode: &str) -> Option<()> {
    let mut v: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&std::fs::read(good).ok()?).ok()?;
    if v.get("mode")?.as_str()? != mode {
        v["mode"] = mode.into();
        write_private(good, serde_yaml_ng::to_string(&v).ok()?.as_bytes()).ok()?;
    }
    Some(())
}

/// 回退后还原“兼容模式”文案：sing-box 出站类型就是 relay 汇总里用的名字。
/// 按入站用户数，不按出站数：一个用户是一个节点，而一个节点可能还有 UDP 用的出站和 urltest 组
fn relay_summary(path: &Path) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let outs = v["outbounds"].as_array()?;
    let mut counts: Vec<(String, usize)> = vec![];
    for u in v["inbounds"][0]["users"].as_array()? {
        let o = outs.iter().find(|o| o["tag"] == u["username"])?;
        let t = o["type"].as_str()?.to_string();
        match counts.iter_mut().find(|c| c.0 == t) {
            Some(c) => c.1 += 1,
            None => counts.push((t, 1)),
        }
    }
    Some(
        counts
            .iter()
            .map(|(l, c)| format!("{l} ×{c}"))
            .collect::<Vec<_>>()
            .join(tr!("、", ", ")),
    )
}

/// 回退只接受位置与设置一致的好配置（3a 设计 §4.3 失败规则）：开着 TUN 时退回用户位置 = 流量悄悄直连；
/// 关着 TUN 时含 TUN 的配置只能交给服务，又违背设置。不一致就什么都不起，报错、关系统代理、60 秒后重试
fn placement_ok(f: Flavor, good: &Path, s: &Settings) -> bool {
    std::fs::read_to_string(good).is_ok_and(|c| config::wants_tun(f, &c) == s.tun)
}

/// 编辑订阅时用户给的值（4c 设计 §4）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SubEdit {
    /// 空 = 不改
    pub name: String,
    /// None 或空 = 不改：没点小眼睛时编辑框是空的
    pub url: Option<String>,
    pub kind: String,
    /// None 或空 = 缺省 UA
    pub ua: Option<String>,
    /// None = 跟随订阅下发值，0 = 不自动更新
    pub interval: Option<u64>,
}

/// 到期该自动更新了：用户填的间隔优先，0 = 不自动更新
fn due(m: &SubMeta, now: u64) -> bool {
    let hours = m.interval_set.unwrap_or(m.interval_h);
    hours > 0 && m.updated_at.saturating_add(hours.saturating_mul(3600)) < now
}

fn check_kind(kind: &str) -> Result<(), String> {
    if ["mihomo", "singbox", "cantabox"].contains(&kind) {
        Ok(())
    } else {
        Err(trf!(
            "未知订阅类型：{kind}",
            "Unknown subscription type: {kind}"
        ))
    }
}

fn check_body(kind: &str, body: &str) -> Result<(), String> {
    match kind {
        "cantabox" => subscription::check_superset(body),
        "singbox" => subscription::check_singbox(body),
        _ => subscription::check_clash(body),
    }
}

/// `name` 没人用就是它，有就在后面加编号
fn unused_name(name: &str, taken: &[String]) -> String {
    let numbered = (2..).map(|n| format!("{name} {n}"));
    let mut all = std::iter::once(name.to_string()).chain(numbered);
    all.find(|name| !taken.contains(name)).unwrap()
}

/// 加订阅的结果。已经有的只给编号和名称：地址等同密码，窗口不该拿到
#[derive(Debug, PartialEq)]
pub enum Added {
    New(String),
    /// 同一个地址、同一个类型的已经有了，没有再加
    Exists {
        id: String,
        name: String,
    },
}

impl Engine {
    pub fn new(store: Store) -> Arc<Engine> {
        let bin = kernel::find_binary(Flavor::Mihomo, &store);
        // 找不到 sing-box 不算错：只有订阅里真有中转节点时才需要它
        let singbox = kernel::find_binary(Flavor::SingBox, &store);
        let dev = crate::platform::dev_instance();
        let (proxy, svc) = host(&store, dev, ProxyCtl::system());
        let e = Self::with(store, bin, singbox, proxy, svc);
        let _ = e.lan.set(Box::new(crate::platform::lan_addrs));
        let _ = e.kind.set(upgrade::Kind::current());
        e
    }

    pub fn with(
        store: Store,
        bin: Result<PathBuf, String>,
        singbox: Result<PathBuf, String>,
        proxy: ProxyCtl,
        svc: ServiceCfg,
    ) -> Arc<Engine> {
        let inner = Inner {
            kernel: None,
            relay: None,
            relay_spare: None,
            starting: None,
            compat: None,
            mode_switch: true,
            script_error: None,
            applied: 0,
            override_error: None,
            sub_override_error: None,
            custom_seen: Custom::default(),
            params: None,
            error: None,
            sysproxy_port: None,
            watch: Default::default(),
            proxy_error: None,
            tick_at: (Instant::now(), SystemTime::now()),
            tested_at: None,
            retry_update_at: BTreeMap::new(),
            retry_apply_at: None,
            retry_lan_at: None,
            undo: None,
        };
        let chores = ChoreState {
            saved: Chores::load(store.dir()),
            ..Default::default()
        };
        Arc::new(Engine {
            releases: OnceLock::new(),
            kind: OnceLock::new(),
            lan: OnceLock::new(),
            #[cfg(test)]
            dav_base: OnceLock::new(),
            updating: Mutex::new(()),
            download: Mutex::default(),
            store,
            bins: Mutex::new([bin, singbox]),
            versions: Mutex::default(),
            proxy,
            svc,
            toggling: Mutex::new(()),
            hotkey_errors: Mutex::default(),
            import: Mutex::default(),
            chores: Mutex::new(chores),
            inner: Mutex::new(inner),
        })
    }

    fn g(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn path(&self, f: Flavor) -> Result<PathBuf, String> {
        let path = self.bins.lock().unwrap_or_else(|e| e.into_inner())[f as usize].clone();
        path.map_err(|e| localize(&e))
    }

    fn set_path(&self, f: Flavor, p: Result<PathBuf, String>) {
        self.bins.lock().unwrap_or_else(|e| e.into_inner())[f as usize] = p;
        self.versions.lock().unwrap_or_else(|e| e.into_inner())[f as usize] = None;
    }

    /// 内核版本，只问一次；空 = 找不到或问不出
    fn kernel_version(&self, f: Flavor) -> String {
        let mut v = self.versions.lock().unwrap_or_else(|e| e.into_inner());
        v[f as usize]
            .get_or_insert_with(|| {
                self.path(f)
                    .ok()
                    .and_then(|b| kernel::version(f, &b).ok())
                    .unwrap_or_default()
            })
            .clone()
    }

    fn ua(&self, sub: &SubMeta) -> String {
        if let Some(ua) = &sub.ua {
            return ua.clone();
        }
        let version = |f| {
            let v = self.kernel_version(f);
            if v.is_empty() { "0.0.0".into() } else { v }
        };
        match sub.kind.as_str() {
            "cantabox" => subscription::cantabox_ua(),
            "singbox" => subscription::singbox_ua(&version(Flavor::SingBox)),
            _ => subscription::default_ua(&version(Flavor::Mihomo)),
        }
    }

    fn latest_release(&self, f: Flavor) -> Result<update::Release, String> {
        let r = self.releases.get_or_init(Releases::github);
        if r.pinned[f as usize] {
            return Err(trf!(
                "{} 由环境变量 {} 指定，不在这里更新",
                "{} is set by the {} environment variable; it is not updated here",
                f.label(),
                f.env_var()
            ));
        }
        update::latest(&r.source, f, self.proxy_port())
    }

    pub fn check_updates(&self) -> Vec<UpdateCheck> {
        [Flavor::Mihomo, Flavor::SingBox]
            .map(|f| {
                let (newer, error) = match self.latest_release(f) {
                    Ok(r) => (
                        (r.version != self.kernel_version(f)).then_some(r.version),
                        None,
                    ),
                    Err(e) => (None, Some(e)),
                };
                UpdateCheck {
                    name: f.label().into(),
                    newer,
                    error,
                }
            })
            .into()
    }

    /// 应用自己有没有新版本（6c 设计 §1）。用户点“检查更新”时调，开了自动检查的每天调一次
    pub fn check_app_update(&self) -> Result<AppCheck, String> {
        let r = self.releases.get_or_init(Releases::github);
        update::latest_app(&r.source, env!("CARGO_PKG_VERSION"), self.proxy_port())
    }

    /// 下载新版、换上、起收尾进程（7e 设计 §5.5）。返回 Ok 之后托盘要马上退出。
    /// 全程不拿引擎锁：下载可能要几分钟，授权框可能一直开着
    pub fn upgrade(&self) -> Result<(), Stop> {
        let busy = || {
            tr!(
                "正在更新内核或应用",
                "A core or app update is already running"
            )
        };
        let _u = self.updating.try_lock().map_err(|_| busy())?;
        if std::mem::replace(&mut self.chores().upgrading, true) {
            return Err(busy().into());
        }
        let r = self.fetch_and_swap();
        if r.is_err() {
            upgrade::discard(self.store.dir());
        }
        let mut c = self.chores();
        c.upgrading = r.is_ok();
        c.upgrade_error = match &r {
            Err(Stop::Failed(e)) => Some(e.clone()),
            Ok(()) | Err(Stop::Cancelled) => None,
        };
        r
    }

    /// `get` 下载的时候，窗口看得到进度、能取消。它一回来就看不到了：之后的自检、替换不能取消
    fn transfer<T>(
        &self,
        what: &str,
        get: impl FnOnce(&Arc<Watch>) -> Result<T, Stop>,
    ) -> Result<T, Stop> {
        struct Done<'a>(&'a Engine);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                *self.0.download() = None;
            }
        }
        let watch = Arc::new(Watch::default());
        *self.download() = Some((what.into(), watch.clone()));
        let done = Done(self);
        let r = get(&watch);
        drop(done);
        // 下完最后一块之后才点的取消也算：已经跟用户说了会停
        if watch.cancel.load(Relaxed) {
            return Err(Stop::Cancelled);
        }
        r
    }

    fn download(&self) -> MutexGuard<'_, Option<(String, Arc<Watch>)>> {
        self.download.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 正在下的东西下到哪了
    pub fn progress(&self) -> Option<Download> {
        self.download().as_ref().map(|(what, watch)| Download {
            what: what.clone(),
            done: watch.done.load(Relaxed),
            total: watch.total.load(Relaxed),
        })
    }

    /// 取消正在下的
    pub fn cancel_download(&self) -> Result<(), String> {
        // 锁着设：`transfer` 收走之后就不会再设，说了会停的一定会停
        let download = self.download();
        let (_, watch) = download.as_ref().ok_or(tr!(
            "已经下载完，不能取消了",
            "The download has finished and can no longer be cancelled"
        ))?;
        watch.cancel.store(true, Relaxed);
        Ok(())
    }

    fn fetch_and_swap(&self) -> Result<(), Stop> {
        let Some(Some(kind)) = self.kind.get() else {
            return Err(tr!(
                "这样装的不能自己升级，请从下载页安装",
                "This installation cannot update itself; please install from the download page"
            )
            .into());
        };
        let src = &self.releases.get_or_init(Releases::github).source;
        let asset = |v: &str| kind.asset(std::env::consts::ARCH, v);
        let proxy = self.proxy_port();
        let rel = update::app_release(src, env!("CARGO_PKG_VERSION"), asset, proxy)?;
        let file = self.transfer(APP, |watch| {
            upgrade::fetch(kind, &rel, self.store.dir(), proxy, watch)
        })?;
        // 与开关 TUN、更新服务不能交叠：都可能弹授权框
        let _t = self.toggle_guard()?;
        let job = upgrade::install(kind, &file, &rel, self.store.dir())?;
        Ok(upgrade::hand_over(&job)?)
    }

    /// 上次升级没成、退回来了：显示在设置页
    pub fn note_failed_upgrade(&self, why: String) {
        self.chores().upgrade_error = Some(why);
    }

    pub fn set_auto_check(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.auto_check = on)
    }

    /// 每天查一次有没有新版本，托盘定时调（7e 设计 §5.4）。只记下来，不下载。
    /// 没查成的 1 小时后再试，不报错：没有网的时候天天如此，报了只是添乱，手动查时看得到原因
    pub fn check_due(&self) {
        if !self.store.load_settings().auto_check {
            return;
        }
        {
            let c = self.chores();
            if !chores::due(c.saved.checked_at, CHECK_EVERY, now())
                || c.retry_check_at.is_some_and(|t| Instant::now() < t)
            {
                return;
            }
        }
        let app = self.check_app_update().map(|c| match c {
            AppCheck::Newer(v) => Some(v),
            AppCheck::Latest | AppCheck::NoRelease => None,
        });
        let mut results = vec![(APP, app)];
        let pinned = self.releases.get_or_init(Releases::github).pinned;
        for f in [Flavor::Mihomo, Flavor::SingBox] {
            if !pinned[f as usize] {
                let latest = self.latest_release(f).map(|r| Some(r.version));
                results.push((f.label(), latest));
            }
        }
        let mut c = self.chores();
        let failed = results.iter().any(|(_, r)| r.is_err());
        c.retry_check_at = failed.then(|| Instant::now() + CHECK_RETRY);
        if !failed {
            c.saved.checked_at = now();
        }
        for (name, r) in results {
            match r {
                Ok(Some(v)) => _ = c.saved.found.insert(name.into(), v),
                Ok(None) => _ = c.saved.found.remove(name),
                Err(_) => {} // 留着上次查到的
            }
        }
        self.save_chores(&c);
    }

    /// 自动检查查到的里面，比现在用的新的。可能要起内核问版本，不能拿着锁调
    fn updates(&self, s: &Settings) -> Vec<(String, String)> {
        if !s.auto_check {
            return Vec::new();
        }
        let found = self.chores().saved.found.clone();
        let app = (APP, env!("CARGO_PKG_VERSION").to_string());
        let cores = [Flavor::Mihomo, Flavor::SingBox].map(|f| (f.label(), self.kernel_version(f)));
        [app]
            .into_iter()
            .chain(cores)
            .filter_map(|(name, now)| {
                let v = found.get(name)?;
                let newer = kernel::version_key(v) > kernel::version_key(&now);
                (newer && !now.is_empty()).then(|| (name.into(), v.clone()))
            })
            .collect()
    }

    /// 下载并换上最新版（5c 设计 §1）。下载、解包在各种锁外
    pub fn update_kernel(&self, name: &str) -> Result<(), Stop> {
        let f = [Flavor::Mihomo, Flavor::SingBox]
            .into_iter()
            .find(|f| f.label() == name)
            .ok_or_else(|| trf!("未知内核：{name}", "Unknown core: {name}"))?;
        let _u = self
            .updating
            .try_lock()
            .map_err(|_| tr!("正在更新内核", "A core update is already running"))?;
        let rel = self.latest_release(f)?;
        if rel.version == self.kernel_version(f) {
            return Ok(());
        }
        let bin = self.store.dir().join("bin");
        let staging = bin.join(".staging");
        let fetched = self.transfer(name, |watch| {
            update::fetch(&rel, f, &staging, self.proxy_port(), watch)
        });
        let r = fetched.and_then(|files| {
            let exe = staging.join(f.exe());
            let got = kernel::version(f, &exe)?;
            if got != rel.version {
                return Err(trf!(
                    "下载的内核自报版本是 {got}，不是 {}",
                    "The downloaded core reports version {got}, not {}",
                    rel.version
                )
                .into());
            }
            // 换内核与开关 TUN、卸载服务不能交叠：都可能弹授权框
            let _t = self.toggle_guard()?;
            Ok(self.install_kernel(f, &exe, &bin, &staging, &files)?)
        });
        let _ = std::fs::remove_dir_all(&staging);
        r
    }

    /// 用新内核自检现在的可用配置：不认的话什么都不动
    fn check_with(&self, f: Flavor, exe: &Path) -> Result<(), String> {
        let (home, configs): (PathBuf, &[&str]) = match f {
            Flavor::Mihomo => (self.store.mihomo_dir(), &["good.yaml"]),
            Flavor::SingBox => (self.store.singbox_dir(), &[SB_GOOD, "good.json"]),
        };
        for config in configs.iter().map(|c| home.join(c)) {
            if config.is_file() {
                kernel::check(f, exe, &home, &config)?;
            }
        }
        Ok(())
    }

    /// 更新地理数据（7e 设计 §5.6）。false = 已是最新，什么都没动。查、下、试都在各种锁外
    pub fn update_geo(&self) -> Result<bool, Stop> {
        let _u = self.updating.try_lock().map_err(|_| {
            tr!(
                "正在更新内核或地理数据",
                "A core or geo data update is already running"
            )
        })?;
        let exe = self.path(Flavor::Mihomo)?;
        let src = &self.releases.get_or_init(Releases::github).source;
        let proxy = self.proxy_port();
        // 不放在 mihomo 的目录里：装服务时整个目录会复制过去
        let staging = self.store.dir().join("geo-staging");
        let update = || {
            let rels = geo::latest(src, proxy)?;
            let changed = self.transfer(GEO, |watch| {
                geo::fetch(&rels, &self.store.mihomo_dir(), &staging, proxy, watch)
            })?;
            if changed.is_empty() {
                return Ok(false);
            }
            geo::check(&exe, &staging)?;
            // 与开关 TUN、更新服务不能交叠：都可能弹授权框
            let _t = self.toggle_guard()?;
            self.install_geo(&exe, &staging, &changed)?;
            Ok(true)
        };
        let r = update();
        let _ = std::fs::remove_dir_all(&staging);
        r
    }

    /// 换上去并重启内核：热重载不会重读这几个文件（实测）。装了 TUN 服务的，服务里那份也要换，
    /// 换不成就全部换回来：两边不一样的话，开不开 TUN 分流结果会不同
    fn install_geo(&self, exe: &Path, staging: &Path, files: &[String]) -> Result<(), String> {
        let home = self.store.mihomo_dir();
        let reinstall = !matches!(
            service::state(&self.svc.socket),
            ServiceState::NotInstalled | ServiceState::OtherUser
        );
        let keep = staging.join("old");
        std::fs::create_dir_all(&keep).map_err(update::io_err)?;
        // 自己这边的内核停了再换：Windows 上正开着的文件换不掉。服务里的读的是它自己那份，不用停
        let replace = |g: &mut Inner, swap: &mut dyn FnMut() -> Result<(), String>| {
            let ours = Self::main_is(g, Flavor::Mihomo)
                && g.kernel.as_ref().is_some_and(|k| !k.in_service());
            let relay = g.relay.is_some();
            if ours {
                Self::stop_kernels(g);
            }
            let swapped = swap();
            let started = if ours {
                self.restart_good(g, relay)
            } else {
                Ok(())
            };
            swapped.and(started)
        };
        let mut swapped = None;
        let failed = |e| trf!("地理数据没有更新：{e}", "The geo data was not updated: {e}");
        let mut r = {
            let mut g = self.g();
            // 新数据里可能没有正在用的分类
            let good = home.join("good.yaml");
            if good.is_file() {
                kernel::check(Flavor::Mihomo, exe, staging, &good).map_err(|e| failed(e.why))?;
            }
            replace(&mut g, &mut || {
                swapped = Some(update::swap(staging, &home, files, Some(&keep))?);
                Ok(())
            })
        };
        // 授权框可能一直开着，在引擎锁外装
        let mut installed = false;
        if r.is_ok() && reinstall {
            r = (self.svc.install)();
            installed = r.is_ok();
        }
        let mut g = self.g();
        // 重装服务时，服务里的内核跟着没了
        if installed && g.kernel.as_ref().is_some_and(|k| k.in_service()) {
            let relay = g.relay.is_some();
            r = self.restart_good(&mut g, relay);
        }
        let Err(e) = r else { return Ok(()) };
        if let Some(swapped) = swapped {
            let mut undo = Some(swapped);
            let _ = replace(&mut g, &mut || {
                if let Some(swapped) = undo.take() {
                    swapped.undo();
                }
                Ok(())
            });
        }
        drop(g);
        if installed {
            // 服务里的也要换回去，要再授权一次
            let _ = (self.svc.install)();
            let mut g = self.g();
            let relay = g.relay.is_some();
            let _ = self.restart_good(&mut g, relay);
        }
        Err(failed(e))
    }

    fn pids(g: &Inner) -> (Option<u32>, Option<u32>) {
        (
            g.kernel.as_ref().map(Kernel::pid),
            g.relay.as_ref().map(Kernel::pid),
        )
    }

    /// 换过内核文件后停掉内核、按上一份可用配置重起。原来有中转的，中转也得起来
    fn restart_good(&self, g: &mut Inner, relay: bool) -> Result<(), String> {
        Self::stop_kernels(g);
        self.restore_good(g);
        if Self::running(g) && (!relay || g.relay.is_some()) {
            g.error = None;
            g.retry_apply_at = None;
            Ok(())
        } else {
            Err(tr!("内核起不来", "The core did not start").into())
        }
    }

    /// 自检 → 就位 → 重装服务 → 重起；后两步失败都撤回原来的文件
    fn install_kernel(
        &self,
        f: Flavor,
        exe: &Path,
        bin: &Path,
        staging: &Path,
        files: &[String],
    ) -> Result<(), String> {
        // TUN 服务运行的是它自己目录里的内核（主设计 §8），要一起换
        let reinstall = !matches!(
            service::state(&self.svc.socket),
            ServiceState::NotInstalled | ServiceState::OtherUser
        );
        let old = self.path(f);
        let (swapped, before, used) = {
            let g = self.g(); // 自检读的可用配置不能中途换掉
            self.check_with(f, exe)?;
            let swapped = update::swap(staging, bin, files, None)?;
            self.set_path(f, Ok(bin.join(f.exe())));
            let used = Self::main_is(&g, f) || f == Flavor::SingBox && g.relay.is_some();
            (swapped, Self::pids(&g), used)
        };
        let relay = before.1.is_some();
        // 授权框可能一直开着，在引擎锁外装
        if reinstall && let Err(e) = (self.svc.install)() {
            swapped.undo();
            self.set_path(f, old);
            // 等授权的时候看护可能已经用新内核重起过
            let mut g = self.g();
            if used && Self::pids(&g) != before {
                let _ = self.restart_good(&mut g, relay);
            }
            return Err(trf!("内核没有更新：{e}", "The core was not updated: {e}"));
        }
        let e = {
            let mut g = self.g();
            if !used {
                // 本来就没在用；之前因为缺内核没起来的话现在应用一次
                if !Self::running(&mut g) && self.store.load_settings().active.is_some() {
                    let _ = self.apply_locked(&mut g);
                }
                return Ok(());
            }
            match self.restart_good(&mut g, relay) {
                Ok(()) => return Ok(()),
                Err(e) => e,
            }
        };
        swapped.undo();
        self.set_path(f, old);
        if reinstall {
            // 服务里的也要换回去，要再授权一次
            let _ = (self.svc.install)();
        }
        let mut g = self.g();
        if self.restart_good(&mut g, relay).is_err() {
            let _ = self.apply_locked(&mut g);
        }
        Err(trf!(
            "新内核起不来，已换回原来的：{e}",
            "The new core did not start; the old one is back: {e}"
        ))
    }

    pub fn lang(&self) -> String {
        self.store.load_settings().lang
    }

    /// 导出到 `path`（5c 设计 §2）
    pub fn backup(&self, path: &Path) -> Result<(), String> {
        let (bytes, _) = self.export()?;
        write_private(path, &bytes)
            .map_err(|e| trf!("写备份失败：{e}", "Cannot write the backup: {e}"))
    }

    fn export(&self) -> Result<(Vec<u8>, Backup), String> {
        let bytes = {
            let _g = self.g(); // 设置与订阅的改动在这把锁里
            backup::export(&self.store)?
        };
        // 覆写是手写的，可能正坏着：恢复时整份都会被拒绝，那时才发现就晚了
        let b = backup::check(&bytes).map_err(|e| {
            trf!(
                "没有备份，现在的内容存下来也恢复不了：{e}",
                "Not backed up, the current data could not be restored: {e}"
            )
        })?;
        Ok((bytes, b))
    }

    fn chores(&self) -> MutexGuard<'_, ChoreState> {
        self.chores.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn backups_dir(&self) -> PathBuf {
        self.store.dir().join("backups")
    }

    /// 定时存下来的备份，新的在前
    pub fn backups(&self) -> Vec<backup::File> {
        backup::list(&self.backups_dir())
    }

    /// 小时，0 = 关。用户在场时改的：之前没存成的马上再试
    pub fn set_backup_every(&self, hours: u32) -> Result<(), String> {
        if !BACKUP_EVERY.contains(&hours) {
            return Err(trf!(
                "不能每 {hours} 小时备份一次",
                "Cannot back up every {hours} hours"
            ));
        }
        self.set_pref(|s| s.backup_every_h = hours)?;
        let mut c = self.chores();
        (c.backup_error, c.retry_backup_at) = (None, None);
        Ok(())
    }

    /// 名字从窗口来：只认我们自己的写法，而且要真的在那个目录里
    fn backup_path(&self, name: &str) -> Result<PathBuf, String> {
        let path = self.backups_dir().join(name);
        if backup::time_of(name).is_some() && path.is_file() {
            Ok(path)
        } else {
            Err(tr!("这份备份已经不在了", "This backup is gone").into())
        }
    }

    pub fn restore_backup(&self, name: &str) -> Result<(), String> {
        self.restore(&self.backup_path(name)?)
    }

    pub fn remove_backup(&self, name: &str) -> Result<(), String> {
        std::fs::remove_file(self.backup_path(name)?)
            .map_err(|e| trf!("删除备份失败：{e}", "Cannot delete the backup: {e}"))
    }

    /// 到点了就存一份，托盘定时调（7e 设计 §5.1）。没存成的原因一直留在状态里，存成了才清掉
    pub fn backup_due(&self) {
        let every = u64::from(self.store.load_settings().backup_every_h) * 3600;
        {
            let c = self.chores();
            if !chores::due(c.saved.backup_at, every, now())
                || c.retry_backup_at.is_some_and(|t| Instant::now() < t)
            {
                return;
            }
        }
        let r = self.back_up();
        let mut c = self.chores();
        c.retry_backup_at = r.is_err().then(|| Instant::now() + CHORE_RETRY);
        c.backup_error = r.err();
    }

    fn back_up(&self) -> Result<(), String> {
        let (bytes, b) = self.export()?;
        let print = b.fingerprint();
        let at = now();
        let fail = |e| trf!("写备份失败：{e}", "Cannot write the backup: {e}");
        let last = self.chores().saved.clone();
        let same = last.backup_print == print && self.backup_path(&last.backup_file).is_ok();
        let file = if same {
            last.backup_file
        } else {
            backup::save(&self.backups_dir(), at, &bytes).map_err(fail)?
        };
        // 先记在内存里再落盘：这个文件写不了的话，也不能每 10 秒多存一份
        let upload = !same && webdav::Config::load(self.store.dir()).is_some_and(|c| c.auto);
        let mut c = self.chores();
        if upload {
            c.saved.upload = Some(file.clone());
            c.retry_upload_at = None; // 新的一份不用等上一份的重试时间
        }
        (c.saved.backup_at, c.saved.backup_file, c.saved.backup_print) = (at, file, print);
        c.saved.save(self.store.dir()).map_err(fail)
    }

    /// 填过的 WebDAV。会取引擎锁，拿着锁时不能调
    fn dav(&self, c: &webdav::Config) -> Result<Dav, String> {
        let dav = Dav::new(c, self.proxy_port())?;
        #[cfg(test)]
        let dav = dav.at(self.dav_base.get());
        Ok(dav)
    }

    fn saved_dav(&self) -> Result<Dav, String> {
        let c = webdav::Config::load(self.store.dir());
        self.dav(&c.ok_or(tr!("还没有填 WebDAV", "WebDAV is not set up"))?)
    }

    /// 先试过能用才保存。`new.pass` 空 = 沿用原来的，只在地址和用户名都没换时行：
    /// 不然把地址改成别人的，原来的密码就送过去了
    pub fn set_webdav(&self, mut new: webdav::Config) -> Result<(), String> {
        new.url = webdav::check_url(&new.url)?;
        let old = webdav::Config::load(self.store.dir());
        let old = old.filter(|o| o.url == new.url && o.user == new.user);
        if new.pass.0.is_empty() {
            let Some(old) = &old else {
                return Err(tr!("要填密码", "Enter the password").into());
            };
            new.pass = old.pass.clone();
        }
        // 只拨“同时上传”时不用再试：那台服务器这会儿可能正好连不上
        if old.as_ref().is_none_or(|o| o.pass != new.pass) {
            self.dav(&new)?.connect()?;
        }
        new.save(self.store.dir())
            .map_err(|e| trf!("保存失败：{e}", "Cannot save: {e}"))?;
        let mut c = self.chores();
        (c.webdav_error, c.retry_upload_at) = (None, None);
        // 手头最新的那份也传：内容一直不变的话，等不到下一份
        let latest = Some(c.saved.backup_file.clone());
        c.saved.upload = latest.filter(|f| new.auto && !f.is_empty());
        self.save_chores(&c);
        Ok(())
    }

    pub fn remove_webdav(&self) -> Result<(), String> {
        webdav::Config::remove(self.store.dir())
            .map_err(|e| trf!("删除失败：{e}", "Cannot delete: {e}"))?;
        let mut c = self.chores();
        (c.webdav_error, c.retry_upload_at, c.saved.upload) = (None, None, None);
        self.save_chores(&c);
        Ok(())
    }

    /// 写不了也照常继续：记在内存里了，最坏是重启后多做一次
    fn save_chores(&self, c: &ChoreState) {
        if let Err(e) = c.saved.save(self.store.dir()) {
            eprintln!("cantabox-gui: 写 chores.json 失败: {e}");
        }
    }

    /// 现在就传一份。不占本地那 10 份
    pub fn upload_backup(&self) -> Result<(), String> {
        let dav = self.saved_dav()?;
        let (bytes, _) = self.export()?;
        dav.put(&backup::file_name(now()), &bytes)?;
        // 比等着传的那份新，那份不用传了
        let mut c = self.chores();
        (c.webdav_error, c.retry_upload_at, c.saved.upload) = (None, None, None);
        self.save_chores(&c);
        Ok(())
    }

    /// 把定时备份新存的那一份传上去，托盘定时调。只记着最新的一份：没传成的那几天的不补
    pub fn upload_due(&self) {
        let Some(config) = webdav::Config::load(self.store.dir()).filter(|c| c.auto) else {
            return;
        };
        let name = {
            let c = self.chores();
            if c.retry_upload_at.is_some_and(|t| Instant::now() < t) {
                return;
            }
            let Some(name) = c.saved.upload.clone() else {
                return;
            };
            name
        };
        // 本地那份读不出来（被删了）就算了，没有可传的
        let bytes = self
            .backup_path(&name)
            .ok()
            .and_then(|p| std::fs::read(p).ok());
        let r = match bytes {
            Some(bytes) => self.dav(&config).and_then(|dav| dav.put(&name, &bytes)),
            None => Ok(()),
        };
        // 传的这几分钟里换了服务器或者删掉了：结果不算数
        if webdav::Config::load(self.store.dir()) != Some(config) {
            return;
        }
        let mut c = self.chores();
        c.retry_upload_at = r.is_err().then(|| Instant::now() + CHORE_RETRY);
        if r.is_ok() && c.saved.upload.as_ref() == Some(&name) {
            c.saved.upload = None;
            self.save_chores(&c);
        }
        c.webdav_error = r.err();
    }

    pub fn remote_backups(&self) -> Result<Vec<backup::File>, String> {
        self.saved_dav()?.list()
    }

    /// 和从别人那里拿来的备份一样不可信，走同一个 `backup::parse`
    pub fn restore_remote(&self, name: &str) -> Result<(), String> {
        let bytes = self.saved_dav()?.get(name)?;
        self.restore_from(backup::parse(&bytes)?)
    }

    pub fn remove_remote(&self, name: &str) -> Result<(), String> {
        self.saved_dav()?.delete(name)
    }

    /// 整个覆盖本机数据后按恢复出来的当前订阅应用。应用失败时数据仍是恢复出来的
    pub fn restore(&self, path: &Path) -> Result<(), String> {
        let read_err = |e: std::io::Error| trf!("读备份失败：{e}", "Cannot read the backup: {e}");
        // 先看大小，免得把大文件整个读进内存
        if std::fs::metadata(path).map_err(read_err)?.len() > backup::LIMIT {
            return Err(tr!("备份文件超过 64 MiB", "The backup is larger than 64 MiB").into());
        }
        // 先读完再动手：选的可能正是下面要覆盖的 before-restore.json
        self.restore_from(backup::parse(&std::fs::read(path).map_err(read_err)?)?)
    }

    fn restore_from(&self, new: Backup) -> Result<(), String> {
        let mut g = self.g();
        write_private(
            &self.store.dir().join("before-restore.json"),
            &backup::export(&self.store)?,
        )
        .map_err(|e| {
            trf!(
                "恢复前保存当前数据失败：{e}",
                "Cannot save the current data before restoring: {e}"
            )
        })?;
        let local = self.store.load_settings();
        backup::write(&self.store, &new)?;
        g.retry_update_at.clear();
        // 同 `set_port`：绑不上就不换。三个一起换或一起不换，混着用可能撞在一起；
        // 本机正用着的不算被占，换的时候先停旧内核再起新的
        let wanted = self.store.load_settings().ports();
        let keep_ports = || self.revert_setting(|s| s.set_ports(local.ports()));
        let busy = wanted.into_iter().enumerate().find(|(i, p)| {
            let udp = *i != PortKind::Http as usize;
            *p != 0
                && !local.ports().contains(p)
                && kernel::port_taken(*p, udp, local.allow_lan).is_some()
        });
        let taken = busy.map(|(_, p)| {
            keep_ports();
            trf!(
                "已恢复，但端口 {p} 被别的程序占用，本机端口保持原样",
                "Restored, but port {p} is used by another program; the local ports stay as they were"
            )
        });
        if self.store.load_settings().active.is_none() {
            // 没有可跑的订阅：停掉，可用配置也删掉，免得重启时又拉起来
            Self::stop_kernels(&mut g);
            g.params = None;
            g.error = None;
            g.retry_apply_at = None;
            let (home, sdir) = (self.store.mihomo_dir(), self.store.singbox_dir());
            for good in [
                home.join("good.yaml"),
                sdir.join("good.json"),
                sdir.join(SB_GOOD),
            ] {
                let _ = std::fs::remove_file(good);
            }
            if g.sysproxy_port.is_some() {
                let _ = self.set_proxy(&mut g, false);
            }
            self.persist_run(&g);
            return taken.map_or(Ok(()), Err);
        }
        if let Err(e) = self.apply_locked(&mut g) {
            keep_ports(); // 还在跑的是原来的内核，系统代理也还指着它
            return Err(e);
        }
        let _ = self.resync_proxy(&mut g);
        taken.map_or(Ok(()), Err)
    }

    pub fn about(&self) -> Vec<KernelInfo> {
        [("mihomo", Flavor::Mihomo), ("sing-box", Flavor::SingBox)]
            .into_iter()
            .map(|(name, f)| KernelInfo {
                name: name.into(),
                version: self.kernel_version(f),
                path: match self.path(f) {
                    Ok(p) => p.display().to_string(),
                    Err(e) => e,
                },
            })
            .collect()
    }

    /// 当前在用的配置（可用配置文件），口令遮盖后给窗口
    pub fn config(&self) -> Result<ConfigView, String> {
        // 持锁读：读的过程中不能换配置
        let mut g = self.g();
        Self::running(&mut g);
        let flavor = g
            .kernel
            .as_ref()
            .ok_or(tr!("内核未运行", "The core is not running"))?
            .flavor;
        let read = |p: PathBuf| {
            std::fs::read_to_string(p)
                .map_err(|e| trf!("读取配置失败：{e}", "Cannot read the config: {e}"))
        };
        let sdir = self.store.singbox_dir();
        Ok(match flavor {
            Flavor::Mihomo => ConfigView {
                kernel: "mihomo".into(),
                main: mask::mihomo(&read(self.store.mihomo_dir().join("good.yaml"))?)?,
                relay: match g.relay {
                    Some(_) => Some(mask::singbox(&read(sdir.join("good.json"))?)?),
                    None => None,
                },
            },
            Flavor::SingBox => ConfigView {
                kernel: "sing-box".into(),
                main: mask::singbox(&read(sdir.join(SB_GOOD))?)?,
                relay: None,
            },
        })
    }

    /// 完整的订阅地址，等同密码
    pub fn sub_url(&self, id: &str) -> Result<String, String> {
        let gone = tr!("订阅不存在", "The subscription no longer exists");
        Ok(self.find_sub(id).ok_or(gone)?.url)
    }

    fn find_sub(&self, id: &str) -> Option<SubMeta> {
        self.store.list_subs().into_iter().find(|m| m.id == id)
    }

    /// 内核是否在跑；已退出的顺手清掉。
    fn running(g: &mut Inner) -> bool {
        if g.kernel.as_mut().is_some_and(|k| k.exited())
            && let Some(mut k) = g.kernel.take()
        {
            k.stop();
        }
        g.kernel.is_some()
    }

    fn main_is(g: &Inner, f: Flavor) -> bool {
        g.kernel.as_ref().is_some_and(|k| k.flavor == f)
    }

    /// 在跑的主内核位置与设置一致（开 TUN = 在服务里）。不一致只能停旧起新：
    /// root 与非 root 不能热切换（3a 设计 §4.3）
    fn placed(g: &Inner, s: &Settings) -> bool {
        g.kernel.as_ref().is_some_and(|k| k.in_service() == s.tun)
    }

    /// 在跑的 mihomo 听的端口与设置一致。不一致也只能停旧起新：热重载时端口绑不上它照样回成功，
    /// 起之前才查得准（主设计 §4）；关掉局域网时，已经连进来的设备也要断
    fn same_entries(&self, s: &Settings) -> bool {
        let entries = |config: &str| config::entries(Flavor::Mihomo, config);
        let good = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        let want = config::build("{}", s, &RunParams::default());
        want.is_ok_and(|w| entries(&w) == entries(&good.unwrap_or_default()))
    }

    /// 主内核放在哪由配置内容决定（3a 设计 §4.3）：要 TUN 就交给服务（root）起，否则自己起。
    /// `cfg` 只会是引擎自己写的候选/好配置（合并键已展开，`wants_tun` 才看得准）。中转不走这里，永远在用户位置。
    /// 等它应答要好几秒，进程一起来就先落盘：这期间托盘没了，下次启动才找得到它。
    /// 服务里的不用记：下次启动时按孤儿经服务停掉
    #[allow(clippy::too_many_arguments)]
    fn start_kernel(
        &self,
        g: &mut Inner,
        f: Flavor,
        bin: &Path,
        home: &Path,
        cfg: &Path,
        p: &RunParams,
        log: &Path,
    ) -> Result<Kernel, String> {
        let content = std::fs::read_to_string(cfg)
            .map_err(|e| trf!("读取配置失败：{e}", "Cannot read the config: {e}"))?;
        if config::wants_tun(f, &content) {
            Kernel::spawn_in_service(f, &self.svc.socket, &content, p)
        } else {
            let r = Kernel::spawn(f, bin, home, cfg, p, log, |r| {
                g.starting = Some(r);
                self.persist_run(g);
            });
            g.starting = None;
            if r.is_err() {
                self.persist_run(g); // 成功的由 `after_start` 落盘
            }
            r
        }
    }

    /// 起中转。同 `start_kernel`，进程一起来就记作“换到一半”，由调用方换好后清掉
    fn start_relay(
        &self,
        g: &mut Inner,
        bin: &Path,
        cfg: &Path,
        p: &RunParams,
    ) -> Result<Kernel, String> {
        let dir = self.store.singbox_dir();
        let log = dir.join("singbox.log");
        let _ = std::fs::write(&log, "");
        let r = Kernel::spawn(Flavor::SingBox, bin, &dir, cfg, p, &log, |r| {
            g.relay_spare = Some(r);
            self.persist_run(g);
        });
        if r.is_err() {
            g.relay_spare = None;
            self.persist_run(g);
        }
        r
    }

    fn stop_kernels(g: &mut Inner) {
        for mut k in g.kernel.take().into_iter().chain(g.relay.take()) {
            k.stop();
        }
        g.compat = None;
    }

    fn persist_run(&self, g: &Inner) {
        let r = match (&g.kernel, &g.params) {
            (Some(k), Some(p)) => RunInfo {
                pid: k.pid(),
                port: p.controller_port,
                secret: p.secret.clone(),
                proxy_applied: g.sysproxy_port.is_some(),
                proxy_port: g.sysproxy_port,
                relay: g.relay.as_ref().map(Kernel::proc_ref),
                compat: g.compat.clone(),
                relay_spare: g.relay_spare.clone(),
                starting: g.starting.clone(),
                singbox: k.flavor == Flavor::SingBox,
                service: k.in_service(),
            },
            _ if g.sysproxy_port.is_some() || g.relay_spare.is_some() || g.starting.is_some() => {
                RunInfo {
                    pid: 0,
                    port: 0,
                    secret: String::new(),
                    proxy_applied: g.sysproxy_port.is_some(),
                    proxy_port: g.sysproxy_port,
                    // 换主内核的半路上旧中转还活着，也要记着
                    relay: g.relay.as_ref().map(Kernel::proc_ref),
                    compat: None,
                    relay_spare: g.relay_spare.clone(),
                    starting: g.starting.clone(),
                    singbox: false,
                    service: false,
                }
            }
            _ => return self.store.clear_run(),
        };
        let _ = self.store.save_run(&r);
    }

    fn set_proxy(&self, g: &mut Inner, on: bool) -> Result<(), String> {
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

    /// 内核起来（或接管）后的收尾：落盘运行信息、恢复各组选择、让系统代理与设置一致。
    fn after_start(&self, g: &mut Inner, s: &Settings) {
        self.persist_run(g);
        g.applied += 1;
        if let Some(k) = &g.kernel {
            g.mode_switch = match k.flavor {
                Flavor::Mihomo => true, // 模式写在配置里
                Flavor::SingBox => {
                    // cache.db 里记着上次的模式，启动后以设置为准
                    let _ = k.api.set_mode(&s.mode);
                    k.api
                        .configs()
                        .is_ok_and(|c| c["mode-list"].as_array().is_some_and(|l| l.len() > 1))
                }
            };
        }
        if let (Some(k), Some(m)) = (
            &g.kernel,
            s.active.as_deref().and_then(|id| self.find_sub(id)),
        ) {
            for (group, name) in &m.selected {
                let _ = k.api.select(group, name); // 组或节点已不存在是正常的
            }
            if s.mode == "global" {
                aim_global(k, &m);
            }
        }
        if s.system_proxy != g.sysproxy_port.is_some()
            && let Err(e) = self.set_proxy(g, s.system_proxy)
        {
            eprintln!("cantabox-gui: 设置系统代理失败: {e}");
        }
    }

    pub fn start(&self) -> Result<(), String> {
        let mut g = self.g();
        let s = self.store.load_settings();
        if self.store.settings_broken() {
            let e = tr!(
                "设置文件损坏，已按缺省设置启动；下次改设置时原文件另存为 settings.bad.json",
                "The settings file is damaged; using defaults. The old file is kept as settings.bad.json at the next change"
            );
            g.error = Some(e.into());
        }
        if let Some(info) = self.store.load_run() {
            g.sysproxy_port = info
                .proxy_applied
                .then(|| info.proxy_port.unwrap_or(s.mixed_port));
            // 上次在换 sing-box 的过程中被杀：无法判断 mihomo 指向哪个，停掉换到一半的，整体重来
            let in_flight = info.relay_spare.is_some();
            let adopt = |r: &crate::store::ProcRef| Kernel::adopt(Flavor::SingBox, r, None);
            if let Some(mut sp) = info.relay_spare.as_ref().and_then(adopt) {
                sp.stop();
            }
            // 上次没等到它应答：凭密钥确认是它才能停（pid 可能已被别的进程用了），所以给它几秒。
            // ponytail: 过了 3 秒仍不应答（sing-box 首次启动在下规则集）就不管了，它可能晚些占住混合端口，
            // 那时启动会报端口被占；真有人碰到再放到后台多等一会儿
            if let Some(r) = &info.starting {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    if let Some(mut k) = adopt(r) {
                        k.stop();
                        break;
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            let flavor = if info.singbox {
                Flavor::SingBox
            } else {
                Flavor::Mihomo
            };
            let main = crate::store::ProcRef {
                pid: info.pid,
                port: info.port,
                secret: info.secret.clone(),
            };
            let svc = info.service.then_some(self.svc.socket.as_path());
            if let Some(mut k) = Kernel::adopt(flavor, &main, svc) {
                let relay = info.relay.as_ref().map(adopt);
                // 中转已死：接管来的 mihomo 配置指向空端口，不接管，整体重来。
                // 位置与设置不符（托盘在开关 TUN 的半路被杀）同样整体重来：接管了就成了开着 TUN 跑非 TUN 内核
                // （或反过来），之后的应用若失败也不会再纠正（3a 设计 §4.3 失败规则）
                let misplaced = k.in_service() != s.tun;
                if in_flight || misplaced || matches!(relay, Some(None)) {
                    k.stop();
                } else {
                    g.params = Some(RunParams {
                        controller_port: info.port,
                        secret: info.secret,
                        ..Default::default()
                    });
                    g.kernel = Some(k);
                    g.relay = relay.flatten();
                    g.compat = info.compat;
                    self.after_start(&mut g, &s);
                    return Ok(());
                }
            }
            // mihomo 没接管上而 sing-box 还活着：别留着孤儿进程
            if let Some(mut r) = info.relay.as_ref().and_then(adopt) {
                r.stop();
            }
            if info.proxy_applied {
                let _ = self.set_proxy(&mut g, false); // 内核已不在，别让系统代理指向空端口
            }
        }
        // 走到这里手上没有主内核：服务里若还有一个（run.json 丢了、接管不上），就是孤儿，
        // 可能还占着 TUN；用户态杀不了 root 进程，经服务停（3a 设计 §4.3）
        let sock = &self.svc.socket;
        // 过期的服务也能应答 `Status`、`Stop`（这两个的形状永远兼容）
        if matches!(
            service::state(sock),
            ServiceState::Ready | ServiceState::Outdated
        ) && matches!(
            service::call(sock, &Req::Status),
            Ok(Resp::Status { running: true, .. })
        ) {
            let _ = service::call(sock, &Req::Stop);
        }
        if s.active.is_none() {
            return Ok(());
        }
        self.apply_locked(&mut g)
    }

    #[cfg(test)]
    pub fn apply(&self) -> Result<(), String> {
        let mut g = self.g();
        self.apply_locked(&mut g)
    }

    fn apply_locked(&self, g: &mut Inner) -> Result<(), String> {
        let r = self.try_apply(g);
        match &r {
            Ok(()) => {
                g.error = None;
                g.retry_apply_at = None;
            }
            Err(e) => {
                g.error = Some(e.clone());
                if !Self::running(g) {
                    // 内核没在跑：先换回上一份能用的那一对（设计 §4），成功了系统代理就不用关
                    self.restore_good(g);
                }
                if !Self::running(g) {
                    g.retry_apply_at = Some(Instant::now() + Duration::from_secs(60));
                    if self.store.load_settings().system_proxy || g.sysproxy_port.is_some() {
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
    fn blame(g: &mut Inner, what: &str, e: String) -> String {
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
        let s = self.store.load_settings();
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
        if sub.kind == "singbox" {
            return self.apply_singbox(g, &s, &id, &body);
        }
        let body = self.customized(g, &s, &sub, body)?;
        let body = config::without(body, &sub.rules_off)?;
        let bin = self.path(Flavor::Mihomo)?;
        let home = self.store.mihomo_dir();
        let sdir = self.store.singbox_dir();
        let alive = Self::running(g) && Self::main_is(g, Flavor::Mihomo);
        let running = alive && Self::placed(g, &s) && self.same_entries(&s);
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
        if s.allow_lan {
            params.lan = self.lan_addrs();
        }
        let (cand, good, log) = (
            home.join("candidate.yaml"),
            home.join("good.yaml"),
            home.join("mihomo.log"),
        );
        let (scand, sgood) = (sdir.join("candidate.json"), sdir.join("good.json"));
        let build = |rp: &RelayParams| -> Result<(String, Option<config::relay::Relay>), String> {
            match sub.kind.as_str() {
                "mihomo" => Ok((config::build(&body, &s, &params)?, None)),
                "cantabox" => {
                    let b = config::build_cantabox(&body, &s, &params, rp)?;
                    Ok((b.mihomo, b.relay))
                }
                k => Err(trf!("未知订阅类型：{k}", "Unknown subscription type: {k}")),
            }
        };
        // 中转还活着：先按它现有的端口与密码生成，内容没变就继续用它（换掉会断长连接，如每天一次的自动更新）
        let live = if running && g.relay.as_mut().is_some_and(|r| !r.exited()) {
            relay_params_of(&sgood)
        } else {
            None
        };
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
            // 服务一次只管一个内核，旧的服务句柄必须在新的起来之前停掉（之后再停会停掉新的）。
            // 旧中转（位置不对时还活着）在下面换上新中转后停；起不来则由 restore_good 停
            if let Some(mut k) = g.kernel.take() {
                k.stop();
            }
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
        std::fs::rename(&cand, &good).map_err(|e| {
            trf!(
                "保存可用配置失败：{e}",
                "Cannot save the working config: {e}"
            )
        })?;
        // 可用配置是一对：good.yaml 与 good.json，回退时要一起恢复
        let _ = std::fs::remove_file(sdir.join(SB_GOOD));
        if !reuse {
            if relay.is_some() {
                std::fs::rename(&scand, &sgood).map_err(|e| {
                    trf!(
                        "保存可用配置失败：{e}",
                        "Cannot save the working config: {e}"
                    )
                })?;
            } else {
                let _ = std::fs::remove_file(&sgood);
            }
        }
        self.after_start(g, &s);
        Ok(())
    }

    fn read_custom(&self, s: &Settings, sub: &SubMeta) -> Custom {
        let read = |own| {
            let text = self.store.read_override(own).transpose()?;
            Some(text.map_err(|e| trf!("读不了：{e}", "cannot read it: {e}")))
        };
        Custom {
            global: read(None),
            own: read(Some(&sub.id)),
            scripts: self
                .store
                .scripts(s)
                .into_iter()
                .filter(|m| m.on)
                .map(|m| {
                    let path = self.store.script_file(&m.id).expect("scripts() 只给认得的");
                    let text = std::fs::read_to_string(path)
                        .map_err(|e| trf!("读不了：{e}", "cannot read it: {e}"));
                    (m, text)
                })
                .collect(),
        }
    }

    /// 把覆写和全局脚本用在订阅上（第七阶段设计 §3.1、5a 设计 §3）；都没有就原样返回
    fn customized(
        &self,
        g: &mut Inner,
        s: &Settings,
        sub: &SubMeta,
        body: String,
    ) -> Result<String, String> {
        g.custom_seen = self.read_custom(s, sub);
        let c = &g.custom_seen;
        if *c == Custom::default() {
            return Ok(body);
        }
        let text = |part, t: &Text| match t {
            Some(Err(e)) => Err((part, e.clone())),
            Some(Ok(text)) => Ok(Some(text.clone())),
            None => Ok(None),
        };
        let r = text(Part::Global, &c.global).and_then(|global| {
            let own = text(Part::Own, &c.own)?;
            let scripts = c.scripts.iter().enumerate().map(|(i, (_, source))| {
                Ok(Script {
                    source: source.clone().map_err(|e| (Part::Script(i), e))?,
                    profile: sub.name.clone(),
                })
            });
            let scripts = scripts.collect::<Result<Vec<_>, (Part, String)>>()?;
            let cantabox = sub.kind == "cantabox";
            config::customize(&body, global.as_deref(), own.as_deref(), &scripts, cantabox)
        });
        r.map_err(|(part, e)| {
            let (slot, e) = match part {
                Part::Sub => return e,
                Part::Global => (
                    &mut g.override_error,
                    trf!("全局覆写出错：{e}", "Global override failed: {e}"),
                ),
                Part::Own => (
                    &mut g.sub_override_error,
                    trf!("订阅覆写出错：{e}", "Subscription override failed: {e}"),
                ),
                Part::Script(i) => {
                    let m = &c.scripts[i].0;
                    let name = &m.name;
                    g.script_error = Some((m.id.clone(), e.clone()));
                    return trf!(
                        "全局脚本“{name}”出错：{e}",
                        "Global script “{name}” failed: {e}"
                    );
                }
            };
            *slot = Some(e.clone());
            e
        })
    }

    /// 当前订阅，要是它过覆写和全局脚本的话：sing-box 订阅的配置结构不同，不过（设计 §4）
    fn customizable(&self, s: &Settings) -> Option<SubMeta> {
        let sub = self.find_sub(s.active.as_deref()?)?;
        (sub.kind != "singbox").then_some(sub)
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
        let running = Self::running(g) && Self::main_is(g, Flavor::SingBox) && Self::placed(g, s);
        let params = match (&g.params, running) {
            (Some(p), true) => p.clone(),
            _ => RunParams {
                controller_port: kernel::free_port(),
                secret: random_hex(16),
                ..Default::default()
            },
        };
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
        Self::stop_kernels(g);
        let _ = std::fs::write(&log, "");
        g.kernel = Some(self.start_kernel(g, Flavor::SingBox, &bin, &dir, &cand, &params, &log)?);
        g.params = Some(params);
        std::fs::rename(&cand, &good).map_err(|e| {
            trf!(
                "保存可用配置失败：{e}",
                "Cannot save the working config: {e}"
            )
        })?;
        let _ = std::fs::remove_file(self.store.mihomo_dir().join("good.yaml"));
        let _ = std::fs::remove_file(dir.join("good.json"));
        self.after_start(g, s);
        Ok(())
    }

    fn restore_singbox(&self, g: &mut Inner, good: &Path) {
        let s = self.store.load_settings();
        let (Ok(bin), Some(params)) = (&self.path(Flavor::SingBox), singbox_run_params(good))
        else {
            return;
        };
        if !placement_ok(Flavor::SingBox, good, &s) {
            return;
        }
        let dir = self.store.singbox_dir();
        Self::stop_kernels(g);
        if let Ok(k) = self.start_kernel(
            g,
            Flavor::SingBox,
            bin,
            &dir,
            good,
            &params,
            &dir.join("main.log"),
        ) {
            g.kernel = Some(k);
            g.params = Some(params);
            self.after_start(g, &s);
        }
    }

    /// 内核没在跑、新配置又起不来：换回上一份能用的（good.yaml + singbox/good.json，或 main-good.json）。
    /// good.yaml 里写死的是当时的控制接口与密钥，所以要从它读回来，不能用新生成的。
    /// 好配置的位置与设置不一致就什么都不起（见 `placement_ok`）。
    fn restore_good(&self, g: &mut Inner) {
        // 只在主内核没在跑时调用：旧中转无论恢复成不成都没用了，留着会成孤儿
        if let Some(mut r) = g.relay.take() {
            r.stop();
        }
        g.compat = None;
        let sb_good = self.store.singbox_dir().join(SB_GOOD);
        if sb_good.exists() {
            return self.restore_singbox(g, &sb_good);
        }
        let Ok(bin) = &self.path(Flavor::Mihomo) else {
            return;
        };
        let s = self.store.load_settings();
        let (home, sdir) = (self.store.mihomo_dir(), self.store.singbox_dir());
        let (good, sgood) = (home.join("good.yaml"), sdir.join("good.json"));
        let Some(params) = mihomo_run_params(&good) else {
            return;
        };
        if !placement_ok(Flavor::Mihomo, &good, &s) {
            return;
        }
        let _ = sync_mode(&good, &s.mode);
        let mut relay = None;
        if sgood.exists() {
            let (Ok(sb), Some(p)) = (&self.path(Flavor::SingBox), singbox_run_params(&sgood))
            else {
                return;
            };
            match self.start_relay(g, sb, &sgood, &p) {
                Ok(k) => relay = Some(k),
                Err(_) => return,
            }
        }
        let started = self.start_kernel(
            g,
            Flavor::Mihomo,
            bin,
            &home,
            &good,
            &params,
            &home.join("mihomo.log"),
        );
        g.relay_spare = None;
        match started {
            Ok(k) => {
                g.kernel = Some(k);
                g.params = Some(params);
                g.compat = relay.as_ref().and_then(|_| relay_summary(&sgood));
                g.relay = relay;
                self.after_start(g, &s);
            }
            Err(_) => {
                if let Some(mut r) = relay {
                    r.stop();
                }
                self.persist_run(g);
            }
        }
    }

    fn proxy_port(&self) -> Option<u16> {
        Self::running(&mut self.g()).then(|| self.store.load_settings().mixed_port)
    }

    pub fn add_sub(
        &self,
        name: &str,
        url: &str,
        kind: &str,
        ua: Option<String>,
    ) -> Result<Added, String> {
        let added = self.save_new_sub(name, true, url, kind, ua)?;
        if let Added::New(id) = &added {
            self.start_first(id)?;
        }
        Ok(added)
    }

    /// 已经有的那份：地址、类型都一样
    fn same_sub(&self, url: &str, kind: &str) -> Option<Added> {
        let mut subs = self.store.list_subs().into_iter();
        let m = subs.find(|m| m.url.trim() == url && m.kind == kind)?;
        Some(Added::Exists {
            id: m.id,
            name: m.name,
        })
    }

    /// 还没有当前订阅就用刚加的这个
    fn start_first(&self, id: &str) -> Result<(), String> {
        if self.store.load_settings().active.is_some() {
            return Ok(());
        }
        self.activate(id).map_err(|e| {
            trf!(
                "订阅已保存，但没能启动：{e}",
                "The subscription is saved, but it could not start: {e}"
            )
        })
    }

    /// 拉取、检查、存下，不应用。已经有的不拉。`typed`：名称是用户自己取的，和别的重了也照用；
    /// 不是他取的（链接、标题、域名）就加编号，免得列表和菜单里分不出谁是谁
    fn save_new_sub(
        &self,
        name: &str,
        typed: bool,
        url: &str,
        kind: &str,
        ua: Option<String>,
    ) -> Result<Added, String> {
        check_kind(kind)?;
        subscription::check_url(url)?;
        let url = url.trim();
        if let Some(exists) = self.same_sub(url, kind) {
            return Ok(exists);
        }
        let mut m = SubMeta {
            id: random_hex(4),
            name: name.trim().to_string(),
            url: url.to_string(),
            kind: kind.into(),
            ua,
            added_at: now(),
            updated_at: now(),
            interval_h: 24,
            interval_set: None,
            error: None,
            used: None,
            total: None,
            expire: None,
            selected: Default::default(),
            rules_off: vec![],
        };
        let f = subscription::fetch(&m.url, &self.ua(&m), self.proxy_port())?;
        check_body(&m.kind, &f.body)?;
        let typed = typed && !m.name.is_empty();
        if m.name.is_empty() {
            m.name = f
                .title
                .clone()
                .unwrap_or_else(|| subscription::host_of(&m.url));
        }
        m.interval_h = f.interval_h.unwrap_or(24);
        (m.used, m.total, m.expire) = (f.used, f.total, f.expire);
        // 拉取期间同一个地址可能已经由另一个请求存下了
        let _g = self.g();
        if let Some(exists) = self.same_sub(url, kind) {
            return Ok(exists);
        }
        // 也要在锁里：两个请求一起到，都以为没人用
        if !typed {
            let taken: Vec<String> = self.store.list_subs().into_iter().map(|m| m.name).collect();
            m.name = unused_name(&m.name, &taken);
        }
        self.store
            .save_sub(&m, Some(&f.body))
            .map_err(|e| trf!("保存订阅失败：{e}", "Cannot save the subscription: {e}"))?;
        Ok(Added::New(m.id))
    }

    fn import_slot(&self) -> MutexGuard<'_, ImportSlot> {
        self.import.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 收到一个 `clash://` 链接：只记下来等用户在窗口里确认，不联网
    pub fn open_link(&self, link: &str) {
        let link = crate::deeplink::parse(link);
        let mut slot = self.import_slot();
        *slot = ImportSlot {
            last_id: slot.last_id + 1,
            link: Some(link),
            adding: false,
        };
    }

    fn pending_import(&self) -> Option<PendingImport> {
        let slot = self.import_slot();
        let id = slot.last_id;
        Some(match slot.link.as_ref()? {
            Ok(i) => PendingImport {
                id,
                host: subscription::host_of(&i.url),
                name: i.name.clone(),
                kind: i.kind.into(),
                error: None,
            },
            Err(e) => PendingImport {
                id,
                host: String::new(),
                name: String::new(),
                kind: String::new(),
                error: Some(localize(e)),
            },
        })
    }

    /// 用户在窗口里确认了。名称、类型用窗口里改过的，地址用链接里的。返回新订阅的编号
    pub fn add_import(&self, id: u64, name: &str, kind: &str) -> Result<String, String> {
        let (url, typed) = {
            let mut slot = self.import_slot();
            let current = slot.last_id == id && !slot.adding;
            let found = match &slot.link {
                // 卡片里填好的是链接带的名称，改过才算用户取的
                Some(Ok(i)) if current => (i.url.clone(), name.trim() != i.name),
                _ => {
                    return Err(tr!(
                        "这个链接已经处理过，或者被新的换掉了",
                        "This link was already handled or replaced by a newer one"
                    )
                    .into());
                }
            };
            slot.adding = true;
            found
        };
        let saved = match self.save_new_sub(name, typed, &url, kind, None) {
            Ok(Added::New(id)) => Ok(id),
            // 算没加成：链接留着，换个类型还能再加
            Ok(Added::Exists { name, .. }) => Err(trf!(
                "已经有这份订阅了：{name}，到列表里更新它就行",
                "You already have this subscription: {name}. Update it in the list instead"
            )),
            Err(e) => Err(e),
        };
        let mut slot = self.import_slot();
        // 拉取期间可能又来了新的
        if slot.last_id == id {
            slot.adding = false;
            if saved.is_ok() {
                slot.link = None;
            }
        }
        drop(slot);
        let saved = saved?;
        self.start_first(&saved)?;
        Ok(saved)
    }

    pub fn drop_import(&self, id: u64) {
        let mut slot = self.import_slot();
        if slot.last_id == id {
            slot.link = None;
        }
    }

    /// 拉取在锁外进行；任何一步失败都保持本地原样，只把原因记在订阅上
    pub fn update_sub(&self, id: &str) -> Result<(), String> {
        let r = self.try_update(id);
        if let Err(e) = &r {
            let _g = self.g();
            if let Some(mut m) = self.find_sub(id) {
                m.error = Some(e.clone());
                let _ = self.store.save_sub(&m, None);
            }
        }
        r
    }

    fn try_update(&self, id: &str) -> Result<(), String> {
        let old = self
            .find_sub(id)
            .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
        let f = subscription::fetch(&old.url, &self.ua(&old), self.proxy_port())?;
        check_body(&old.kind, &f.body)?;
        let mut g = self.g();
        // 拉取期间可能被改过或删掉：以现在的为准
        let cur = self
            .find_sub(id)
            .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
        if (&cur.url, &cur.kind, &cur.ua) != (&old.url, &old.kind, &old.ua) {
            return Err(tr!(
                "订阅在更新期间被改过，请重新更新",
                "The subscription changed while updating; update it again"
            )
            .into());
        }
        let mut m = cur.clone();
        m.updated_at = now();
        m.interval_h = f.interval_h.unwrap_or(m.interval_h);
        m.error = None;
        (m.used, m.total, m.expire) = (
            f.used.or(m.used),
            f.total.or(m.total),
            f.expire.or(m.expire),
        );
        self.save_and_apply(&mut g, &cur, &m, &f.body)
    }

    /// 存下新的元数据和正文；是当前订阅就应用，内核不接受则换回原来的
    fn save_and_apply(
        &self,
        g: &mut Inner,
        old: &SubMeta,
        new: &SubMeta,
        body: &str,
    ) -> Result<(), String> {
        let old_body = self.store.read_body(&old.id).ok();
        self.store
            .save_sub(new, Some(body))
            .map_err(|e| trf!("保存订阅失败：{e}", "Cannot save the subscription: {e}"))?;
        if self.store.load_settings().active.as_deref() == Some(&new.id)
            && let Err(e) = self.apply_locked(g)
        {
            let _ = self.store.save_sub(old, old_body.as_deref());
            return Err(Self::blame(g, tr!("更新的内容", "The update"), e));
        }
        Ok(())
    }

    /// 改订阅。只改名称和间隔时不联网；地址、类型、UA 有改动就按新值拉取并检查，任何一步失败什么都不改
    pub fn edit_sub(&self, id: &str, edit: SubEdit) -> Result<(), String> {
        check_kind(&edit.kind)?;
        let filled = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let old = self
            .find_sub(id)
            .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
        let (url, ua) = (filled(edit.url), filled(edit.ua));
        if let Some(url) = &url {
            subscription::check_url(url)?;
        }
        let apply_meta = |m: &mut SubMeta| {
            if let Some(name) = filled(Some(edit.name.clone())) {
                m.name = name;
            }
            m.interval_set = edit.interval;
        };
        let mut wanted = old.clone();
        if let Some(url) = url {
            wanted.url = url;
        }
        (wanted.kind, wanted.ua) = (edit.kind.clone(), ua);
        if (&wanted.url, &wanted.kind, &wanted.ua) == (&old.url, &old.kind, &old.ua) {
            let _g = self.g();
            let mut m = self
                .find_sub(id)
                .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
            apply_meta(&mut m);
            return self
                .store
                .save_sub(&m, None)
                .map_err(|e| trf!("保存订阅失败：{e}", "Cannot save the subscription: {e}"));
        }
        let f = subscription::fetch(&wanted.url, &self.ua(&wanted), self.proxy_port())?;
        check_body(&wanted.kind, &f.body)?;
        let mut g = self.g();
        // 节点选择等以现在的为准
        let cur = self
            .find_sub(id)
            .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
        let mut m = cur.clone();
        (m.url, m.kind, m.ua) = (wanted.url, wanted.kind, wanted.ua);
        apply_meta(&mut m);
        m.updated_at = now();
        m.error = None;
        // 换了来源，下发值和用量重新算
        m.interval_h = f.interval_h.unwrap_or(24);
        (m.used, m.total, m.expire) = (f.used, f.total, f.expire);
        self.save_and_apply(&mut g, &cur, &m, &f.body)
    }

    /// 用户操作失败时改回一项设置。重新读一遍再改，不写回操作开头读到的那份：只改回这一项，
    /// 别的设置以磁盘上的为准（失败路径上的应用可能要几十秒；写设置的路径现在都在引擎锁里，这里是多一层保险）
    fn revert_setting(&self, f: impl FnOnce(&mut Settings)) -> Settings {
        let mut s = self.store.load_settings();
        f(&mut s);
        let _ = self.store.save_settings(&s);
        s
    }

    pub fn activate(&self, id: &str) -> Result<(), String> {
        self.find_sub(id)
            .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
        let mut g = self.g();
        let mut s = self.store.load_settings();
        let prev = s.active.replace(id.to_string());
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        let seen = g.custom_seen.clone();
        let Err(e) = self.apply_locked(&mut g) else {
            return Ok(());
        };
        // 首页的“重试”也走这里，那不是切换
        let switching = prev.as_deref().is_some_and(|prev| prev != id);
        // 换回原订阅：不还原的话 `poll_custom` 会当作它的覆写变了，重新应用一次，把错误冲掉
        g.custom_seen = seen;
        g.sub_override_error = None;
        let s = self.revert_setting(|s| s.active = prev);
        if !Self::running(&mut g) {
            return Err(e);
        }
        // 回退时按新订阅的 id 写过节点选择，换回原订阅后重写一次
        self.after_start(&mut g, &s);
        Err(if switching {
            trf!(
                "没有切换，仍在用原来的订阅。原因：{e}",
                "Not switched; still using the previous subscription. Reason: {e}"
            )
        } else {
            Self::blame(&mut g, new_config(), e)
        })
    }

    pub fn remove_sub(&self, id: &str) -> Result<(), String> {
        let _g = self.g(); // 更新和编辑在锁里落盘：删掉的不能又被写回来
        if self.store.load_settings().active.as_deref() == Some(id) {
            return Err(tr!(
                "正在使用的订阅不能删除，请先切换到别的订阅",
                "The active subscription cannot be deleted; switch to another one first"
            )
            .into());
        }
        self.store.remove_sub(id);
        Ok(())
    }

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

    /// 应用用户刚改、已存下的设置。失败就改回去，内核按原设置恢复
    fn apply_or_revert(
        &self,
        g: &mut Inner,
        revert: impl FnOnce(&mut Settings),
    ) -> Result<(), String> {
        let r = self.apply_locked(g);
        if r.is_err() {
            let s = self.revert_setting(revert);
            if Self::running(g) {
                // 在动手之前就失败，旧内核还在
                self.after_start(g, &s);
            } else {
                self.restore_good(g);
            }
        }
        r
    }

    /// 系统代理开着就按现在的设置再设一遍。`after_start` 只在开关状态变化时动它，
    /// 混合端口、绕过名单变了要自己来
    fn resync_proxy(&self, g: &mut Inner) -> Result<(), String> {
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

    /// 内核用不着的偏好，只落盘
    fn set_pref(&self, f: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let _g = self.g(); // 见 set_mode
        let mut s = self.store.load_settings();
        f(&mut s);
        self.store.save_settings(&s).map_err(|e| e.to_string())
    }

    pub fn set_tray_speed(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.tray_speed = on)
    }

    pub fn set_close_on_switch(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.close_on_switch = on)
    }

    pub fn set_node_sort(&self, sort: &str) -> Result<(), String> {
        if !NODE_SORTS.contains(&sort) {
            return Err(trf!("未知排序：{sort}", "Unknown sort order: {sort}"));
        }
        self.set_pref(|s| s.node_sort = sort.into())
    }

    pub fn set_auto_test(&self, minutes: u32) -> Result<(), String> {
        if !AUTO_TESTS.contains(&minutes) {
            return Err(trf!(
                "不能每 {minutes} 分钟测速一次",
                "Cannot test every {minutes} minutes"
            ));
        }
        self.set_pref(|s| s.auto_test_min = minutes)
    }

    pub fn set_theme(&self, theme: &str) -> Result<(), String> {
        if !THEMES.contains(&theme) {
            return Err(trf!("未知外观：{theme}", "Unknown appearance: {theme}"));
        }
        self.set_pref(|s| s.theme = theme.into())
    }

    pub fn set_lang(&self, lang: &str) -> Result<(), String> {
        if !["zh", "en"].contains(&lang) {
            return Err(trf!("未知语言：{lang}", "Unknown language: {lang}"));
        }
        self.set_pref(|s| s.lang = lang.into())
    }

    fn hotkey_errors(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.hotkey_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_hotkey_errors(&self, errors: BTreeMap<String, String>) {
        *self.hotkey_errors() = errors;
    }

    pub fn hotkeys(&self) -> BTreeMap<String, String> {
        self.store.load_settings().hotkeys
    }

    /// 绑定或清除（`keys` 为 None）一个动作的热键；注册是托盘的事
    pub fn set_hotkey(&self, action: &str, keys: Option<&str>) -> Result<(), String> {
        if !hotkey::ACTIONS.contains(&action) {
            return Err(trf!("未知动作：{action}", "Unknown action: {action}"));
        }
        let parsed = keys.map(hotkey::parse).transpose()?;
        let _g = self.g(); // 见 set_mode
        let mut s = self.store.load_settings();
        match parsed {
            Some(k) => {
                let used = s
                    .hotkeys
                    .iter()
                    .any(|(a, v)| a != action && hotkey::parse(v).is_ok_and(|o| o.id() == k.id()));
                if used {
                    return Err(
                        tr!("和别的动作用了同一组按键", "Another action uses these keys").into(),
                    );
                }
                s.hotkeys.insert(action.into(), k.into_string());
            }
            None => {
                s.hotkeys.remove(action);
            }
        }
        self.store.save_settings(&s).map_err(|e| e.to_string())
    }

    pub fn set_silent_start(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.silent_start = on)
    }

    pub fn set_test_url(&self, url: &str) -> Result<(), String> {
        let url = url.trim();
        if !valid_test_url(url) {
            return Err(tr!(
                "测速地址要以 http:// 或 https:// 开头",
                "The test URL must start with http:// or https://"
            )
            .into());
        }
        self.set_pref(|s| s.test_url = url.into())
    }

    pub fn add_test_site(&self, name: &str, url: &str) -> Result<(), String> {
        let _g = self.g(); // 读、校验、写在同一把锁里
        let mut s = self.store.load_settings();
        s.test_sites.push(Site {
            name: name.trim().into(),
            url: url.trim().into(),
        });
        check_sites(&s.test_sites)?;
        self.store.save_settings(&s).map_err(|e| e.to_string())
    }

    pub fn remove_test_site(&self, name: &str) -> Result<(), String> {
        self.set_pref(|s| s.test_sites.retain(|t| t.name != name))
    }

    /// 新建一个全局脚本：写好模板、打开着，返回编号。模板不改任何东西，不用在这里应用，
    /// 几秒内 `poll_custom` 会看到它
    pub fn add_script(&self, name: &str) -> Result<String, String> {
        let _g = self.g(); // 读、校验、写在同一把锁里
        let mut s = self.store.load_settings();
        let mut list = self.store.scripts(&s);
        let name = crate::deeplink::clean(name, usize::MAX);
        if name.is_empty() || name.chars().count() > 40 {
            return Err(tr!(
                "脚本名称要填，最长 40 个字符",
                "A script needs a name of at most 40 characters"
            )
            .into());
        }
        if list.iter().any(|m| m.name == name) {
            return Err(trf!(
                "已经有叫 {name} 的脚本了",
                "There is already a script named {name}"
            ));
        }
        let id = random_hex(4);
        let failed = |e| trf!("写全局脚本失败：{e}", "Cannot write the global script: {e}");
        self.store.ensure_script(&id).map_err(failed)?;
        list.push(ScriptMeta {
            id: id.clone(),
            name,
            on: true,
        });
        s.set_scripts(list);
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// 开关一个全局脚本。应用失败开关保持打开：改好脚本保存就自动重试
    pub fn set_script(&self, id: &str, on: bool) -> Result<(), String> {
        self.change_scripts(&mut self.g(), id, |list, at| list[at].on = on)
    }

    pub fn remove_script(&self, id: &str) -> Result<(), String> {
        // 锁拿到删完文件：放开的话，正好在恢复备份，会删掉刚恢复出来的同一个
        let mut g = self.g();
        let r = self.change_scripts(&mut g, id, |list, at| drop(list.remove(at)));
        // 配置没换上（另一个脚本是坏的）也要删：清单里没有它了，留着的文件谁也看不见，里面可能有口令
        let list = self.store.scripts(&self.store.load_settings());
        if let Some(path) = self.store.script_file(id)
            && list.iter().all(|m| m.id != id)
        {
            let _ = std::fs::remove_file(path);
        }
        r
    }

    /// `change` 的第二个参数是 `id` 在清单里的位置
    fn change_scripts(
        &self,
        g: &mut Inner,
        id: &str,
        change: impl FnOnce(&mut Vec<ScriptMeta>, usize),
    ) -> Result<(), String> {
        let mut s = self.store.load_settings();
        let mut list = self.store.scripts(&s);
        let at = list.iter().position(|m| m.id == id);
        let at = at.ok_or(tr!("脚本不存在", "The script no longer exists"))?;
        change(&mut list, at);
        s.set_scripts(list);
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        g.script_error = None;
        if self.customizable(&s).is_none() {
            return Ok(());
        }
        let r = self.apply_locked(g);
        r.map_err(|e| Self::blame(g, new_config(), e))
    }

    /// 覆写、脚本的内容和上次应用时不一样就重新应用（5a 设计 §3）。应用过返回 true
    pub fn poll_custom(&self) -> bool {
        // 锁内读：等锁期间别的应用可能刚读过更新的内容
        let mut g = self.g();
        let s = self.store.load_settings();
        let Some(sub) = self.customizable(&s) else {
            return false;
        };
        let now = self.read_custom(&s, &sub);
        if now == g.custom_seen {
            return false;
        }
        // 先记下：应用要是在读它们之前就失败，也不能每 2 秒重来一次
        g.custom_seen = now;
        let _ = self.apply_locked(&mut g);
        true
    }

    /// 连接页的“加规则”（第七阶段设计 §3.2）
    pub fn add_rule(&self, new: &NewRule) -> Result<(), String> {
        let line = overlay::rule_line(new.kind, &new.value, &new.target)?;
        let api = {
            let mut g = self.g();
            let old = self.own(&new.sub)?;
            if new.kind == Match::Ip && new.value.parse().is_ok_and(|ip| self.is_fake_ip(ip)) {
                return Err(tr!(
                    "这是内核临时分配的地址（fake-ip），不能用来写规则",
                    "This address was made up by the core (fake-ip) and cannot be used in a rule"
                )
                .into());
            }
            let text = overlay::add_rule(old.text.as_deref().unwrap_or_default(), &line)
                .map_err(override_failed)?;
            // 停用着一条一样的：要它生效才会来加
            let (same, off) = old
                .off
                .iter()
                .cloned()
                .partition(|r| config::same_rule(&r.line, &line));
            let new_own = Own {
                text: Some(text.clone()),
                off,
            };
            self.change_own(&mut g, &new.sub, &old, &new_own)?;
            // 已经在最前面的再加一次，覆写没变：能撤销的还是原来加上它的那次
            if old.text.as_ref() != Some(&text) {
                g.undo = Some(Undo {
                    sub: new.sub.clone(),
                    line,
                    before: old.text,
                    after: text,
                    off: same,
                });
            }
            g.kernel.as_ref().map(|k| k.api.clone())
        };
        if let (Some(api), Some(id)) = (api, &new.conn) {
            // 断不开多半是已经自己断了，规则照样加好了
            let _ = api.close_connection(id);
        }
        Ok(())
    }

    /// 撤销最近一次加的规则：覆写恢复成加之前的样子。得就是 `line` 那条：
    /// 两次加的提示叠在一起时，点到的可能是前一次的“撤销”
    pub fn undo_rule(&self, line: &str) -> Result<(), String> {
        let mut g = self.g();
        let undo = g.undo.take().ok_or(tr!(
            "没有能撤销的了；要删规则到规则页删",
            "Nothing left to undo; delete the rule on the Rules page"
        ))?;
        let r = self.own(&undo.sub).and_then(|now| {
            if undo.line != line || now.text.as_ref() != Some(&undo.after) {
                return Err(tr!(
                    "覆写后来又改过，不能撤销；到规则页删",
                    "The override has been edited since, so this cannot be undone; delete the rule on the Rules page"
                )
                .into());
            }
            let mut before = Own {
                text: undo.before.clone(),
                off: now.off.clone(),
            };
            before.off.extend(undo.off.iter().cloned());
            self.change_own(&mut g, &undo.sub, &now, &before)
        });
        if r.is_err() {
            g.undo = Some(undo);
        }
        r
    }

    /// 规则页的“删除”：从这份订阅的覆写里去掉内容就是 `line` 的那条
    pub fn remove_rule(&self, sub: &str, line: &str) -> Result<(), String> {
        let mut g = self.g();
        let old = self.own(sub)?;
        let text = old.text.as_deref().unwrap_or_default();
        let mut new = Own {
            text: Some(overlay::remove_rule(text, line).map_err(override_failed)?),
            off: old.off.clone(),
        };
        // 停用着的也能删，记录跟着走
        new.off.retain(|r| !config::same_rule(&r.line, line));
        self.change_own(&mut g, sub, &old, &new)
    }

    /// 规则页的开关：停用、启用配置里写法是 `line` 的规则。`at` 是它在规则页第几行（从 0 起），停用时记下
    pub fn set_rule(&self, sub: &str, line: &str, on: bool, at: usize) -> Result<(), String> {
        let mut g = self.g();
        let old = self.own(sub)?;
        if !on && !config::can_turn_off(line) {
            return Err(tr!("这条规则不能停用", "This rule cannot be turned off").into());
        }
        if !on && !config::has_fallback(self.good_rules().iter().map(String::as_str)) {
            return Err(tr!(
                "这份配置没有兜底的 MATCH 规则，停用别的规则可能会让流量直连",
                "This config has no MATCH rule at the end, so turning off another rule could send traffic out directly"
            )
            .into());
        }
        let is = |r: &RuleOff| config::same_rule(&r.line, line);
        if old.off.iter().any(is) != on {
            return Ok(());
        }
        let mut new = old.clone();
        if on {
            new.off.retain(|r| !is(r));
        } else {
            let line = line.into();
            new.off.push(RuleOff { line, at });
        }
        self.change_own(&mut g, sub, &old, &new)
    }

    /// 不等引擎锁：正在应用别的东西时规则页也要能读
    pub fn rule_book(&self) -> RuleBook {
        let Some(sub) = self.customizable(&self.store.load_settings()) else {
            return RuleBook::default();
        };
        let own = self.store.read_override(Some(&sub.id)).ok().flatten();
        RuleBook {
            own: own.map_or_else(Vec::new, |text| overlay::own_rules(&text)),
            off: sub.rules_off,
            // 读不出就都不给开关，规则照样看
            lines: self.good_rules(),
        }
    }

    /// 可用配置里的规则，读不出是空的
    fn good_rules(&self) -> Vec<String> {
        /// 别的不留，几万行的配置也不占多少内存
        #[derive(Deserialize)]
        struct Good {
            rules: Vec<String>,
        }
        let text = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        let good = text.map(|text| serde_yaml_ng::from_str::<Good>(&text));
        good.map_or_else(|_| vec![], |g| g.map_or_else(|_| vec![], |g| g.rules))
    }

    /// 这份订阅里用户自己改的。它得正用着
    fn own(&self, sub: &str) -> Result<Own, String> {
        let sub = self
            .customizable(&self.store.load_settings())
            .filter(|m| m.id == sub)
            .ok_or(tr!(
                "用着的订阅已经换了，规则没有改",
                "The active subscription has changed; no rule was changed"
            ))?;
        let text = self.store.read_override(Some(&sub.id));
        Ok(Own {
            text: text.map_err(override_failed)?,
            off: sub.rules_off,
        })
    }

    /// 只写和 `from` 不一样的
    fn write_own(&self, sub: &str, from: &Own, to: &Own) -> Result<(), String> {
        if from.off != to.off {
            let mut m = self
                .find_sub(sub)
                .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
            m.rules_off = to.off.clone();
            self.store
                .save_sub(&m, None)
                .map_err(|e| trf!("保存订阅失败：{e}", "Cannot save the subscription: {e}"))?;
        }
        if from.text != to.text {
            self.store
                .write_override(Some(sub), to.text.as_deref())
                .map_err(override_failed)?;
        }
        Ok(())
    }

    /// 把用户自己改的从 `old` 换成 `new`，马上应用；不成就当没动过
    fn change_own(&self, g: &mut Inner, sub: &str, old: &Own, new: &Own) -> Result<(), String> {
        let seen = g.custom_seen.clone();
        let errors = (
            g.error.clone(),
            g.script_error.clone(),
            g.override_error.clone(),
            g.sub_override_error.clone(),
        );
        let mut r = match self.write_own(sub, old, new) {
            Ok(()) => self.apply_locked(g),
            Err(e) => {
                // 可能只写了一半
                let _ = self.write_own(sub, new, old);
                return Err(e);
            }
        };
        if let Err(e) = &mut r {
            *e = Self::blame(g, new_config(), std::mem::take(e));
            // 文件要是放不回去，`poll_custom` 会发现它和 `seen` 不一样，再应用一次把错误显示出来
            let _ = self.write_own(sub, new, old);
            g.custom_seen = seen;
            (
                g.error,
                g.script_error,
                g.override_error,
                g.sub_override_error,
            ) = errors;
        }
        r
    }

    fn is_fake_ip(&self, ip: std::net::IpAddr) -> bool {
        let good = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        config::is_fake_ip(&good.unwrap_or_default(), ip)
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

    fn lan_addrs(&self) -> Vec<std::net::Ipv4Addr> {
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
            let _ = close_conns(&api, |chains| left_behind(chains, group, name));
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

    /// 能手动选节点的组和现在走的节点，托盘的菜单与悬停提示用（5b 设计 §3、7d 设计 §4）。内核没跑返回空
    pub fn groups(&self, mode: &str) -> (Vec<Group>, Option<String>) {
        // 请求在锁外发
        let Some(proxies) = self.api().and_then(|a| a.proxies().ok()) else {
            return (vec![], None);
        };
        let groups = proxy_groups(&proxies).into_iter().filter(|g| g.manual);
        let node = current_node(&proxies, mode).map(|(_, node)| node);
        (groups.collect(), node)
    }

    pub fn status(&self) -> Status {
        // 要连服务（最长 5 秒），在锁外问
        let updates = self.updates(&self.store.load_settings());
        let service = service::state(&self.svc.socket);
        let mut g = self.g();
        let running = Self::running(&mut g);
        // 只取一次：写在下面的结构体里，两把同样的锁会自己等自己
        let (backup_error, webdav_error, upgrading, upgrade_error) = {
            let c = self.chores();
            (
                said(&c.backup_error),
                said(&c.webdav_error),
                c.upgrading,
                said(&c.upgrade_error),
            )
        };
        let s = self.store.load_settings();
        let scripts = self.store.scripts(&s).into_iter().map(|m| {
            let error = g.script_error.as_ref().filter(|(id, _)| *id == m.id);
            ScriptInfo {
                error: said(&error.map(|(_, e)| e.clone())),
                id: m.id,
                name: m.name,
                on: m.on,
            }
        });
        let scripts = scripts.collect();
        Status {
            running,
            error: g.error.as_ref().map(|e| localize(&e.why)),
            bad_config: g.error.as_ref().is_some_and(|e| e.bad_config),
            controller: g
                .params
                .as_ref()
                .filter(|_| running)
                .map(|p| format!("127.0.0.1:{}", p.controller_port))
                .unwrap_or_default(),
            secret: g
                .params
                .as_ref()
                .filter(|_| running)
                .map(|p| p.secret.clone())
                .unwrap_or_default(),
            mode: s.mode,
            system_proxy: s.system_proxy,
            active: s.active,
            mixed_port: s.mixed_port,
            http_port: s.http_port,
            socks_port: s.socks_port,
            allow_lan: s.allow_lan,
            proxy_guard: s.proxy_guard,
            proxy_bypass: s.proxy_bypass,
            proxy_error: said(&g.proxy_error),
            compat: g.compat.clone().filter(|_| running),
            relay: g
                .relay
                .as_ref()
                .filter(|_| running)
                .map(|r| (r.api.port, r.api.secret.clone())),
            mode_switch: !running || g.mode_switch,
            tun: s.tun,
            service,
            scripts,
            applied: g.applied,
            override_error: said(&g.override_error),
            sub_override_error: said(&g.sub_override_error),
            import: self.pending_import(),
            theme: s.theme,
            lang: s.lang,
            test_url: s.test_url,
            test_sites: s.test_sites,
            silent_start: s.silent_start,
            close_on_switch: s.close_on_switch,
            tray_speed: s.tray_speed,
            backup_every_h: s.backup_every_h,
            backup_error,
            webdav: webdav::Config::load(self.store.dir()).map(|c| DavInfo {
                url: c.url,
                user: c.user,
                auto: c.auto,
            }),
            webdav_error,
            auto_check: s.auto_check,
            can_upgrade: self.kind.get().is_some_and(Option::is_some),
            upgrading,
            upgrade_error,
            updates,
            download: self.progress(),
            geo_at: geo::updated_at(&self.store.mihomo_dir()),
            node_sort: s.node_sort,
            auto_test_min: s.auto_test_min,
            hotkeys: s.hotkeys,
            hotkey_errors: self
                .hotkey_errors()
                .iter()
                .map(|(action, e)| (action.clone(), localize(e)))
                .collect(),
        }
    }

    /// 用户触发的开关在动内核之前就失败（取消授权、装不上、服务属于别人）：这些路径不经 `apply_locked`，
    /// 不记下来的话状态头看不到，只剩 stderr（从 Finder/launchd 启动时看不见）。
    /// 设计 §4.3/§4.5 要求“错误可见，不算悄悄退回”。取锁只为这一次赋值，调用时不能还持着引擎锁
    fn note_error(&self, e: String) -> String {
        self.g().error = Some(e.clone().into());
        e
    }

    fn toggle_guard(&self) -> Result<MutexGuard<'_, ()>, String> {
        match self.toggling.try_lock() {
            Ok(t) => Ok(t),
            Err(std::sync::TryLockError::Poisoned(e)) => Ok(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => Err(tr!(
                "正在处理上一次 TUN 操作或内核更新",
                "A TUN operation or a core update is still running"
            )
            .into()),
        }
    }

    /// 用户开关 TUN（3a 设计 §4.3、§4.5）。开时服务不可用就先装：授权框可能一直开着，所以在引擎锁外装。
    /// 之后“存设置 → 应用 → 失败改回设置并恢复”在同一把锁里（同 `activate`），
    /// status()/tick 看不到设置与内核位置不一致的中间态。关 TUN 用不着服务
    pub fn set_tun(&self, on: bool) -> Result<(), String> {
        let _t = self.toggle_guard()?;
        if on {
            match service::state(&self.svc.socket) {
                ServiceState::Ready => {}
                ServiceState::OtherUser => {
                    return Err(
                        self.note_error(tr!("TUN 服务属于其他用户，不能使用，也不能重装", "The TUN service belongs to another user; it can be neither used nor reinstalled").into())
                    );
                }
                // 取消或失败原样返回，设置不变；错误记进状态头
                _ => (self.svc.install)().map_err(|e| self.note_error(e))?,
            }
        }
        let mut g = self.g();
        let mut s = self.store.load_settings();
        let prev = std::mem::replace(&mut s.tun, on);
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        if s.active.is_none() {
            // 有订阅时由 apply_locked 清；没有时也别让之前记下的错误（如取消授权）一直挂在状态头
            g.error = None;
            return Ok(());
        }
        // 开失败 → 非 TUN 的旧内核；关失败 → 旧的 TUN 配置
        self.apply_or_revert(&mut g, |s| s.tun = prev)
    }

    /// 先关 TUN（内核回到用户位置）再卸：应用失败也照卸，服务已死也要能卸（3a 设计 §4.5）。
    /// 卸载同样弹授权框，在引擎锁外调
    pub fn uninstall_service(&self) -> Result<(), String> {
        let _t = self.toggle_guard()?;
        // 菜单对别人的服务不显示卸载项，但窗口 IPC 直接到这里；在引擎锁外探测（最长 5 秒）
        if service::state(&self.svc.socket) == ServiceState::OtherUser {
            return Err(self.note_error(
                tr!(
                    "TUN 服务属于其他用户，不能卸载",
                    "The TUN service belongs to another user and cannot be uninstalled"
                )
                .into(),
            ));
        }
        {
            let mut g = self.g();
            let mut s = self.store.load_settings();
            s.tun = false;
            self.store.save_settings(&s).map_err(|e| e.to_string())?;
            if s.active.is_some() {
                // 应用失败记下的错误要留着（照卸），不在卸载成功后清掉
                let _ = self.apply_locked(&mut g);
            } else {
                g.error = None; // 同 set_tun
            }
        }
        // 上面应用失败时 root 内核可能还在跑。卸载会直接杀掉服务、删掉原系统 DNS 的备份，
        // 所以先让它正常停一次（还原 DNS）。服务已死就算了
        let _ = service::call(&self.svc.socket, &Req::Stop);
        (self.svc.uninstall)().map_err(|e| self.note_error(e))
    }

    /// 用现在的程序和内核重装 TUN 服务（6c 设计 §2）。授权框可能一直开着，所以在引擎锁外装。
    /// 重装会连旧服务里的内核一起停掉：TUN 开着就再应用一次，用新服务起；关着不顺带打开
    pub fn update_service(&self) -> Result<(), String> {
        let _t = self.toggle_guard()?;
        match service::state(&self.svc.socket) {
            ServiceState::NotInstalled => {
                return Err(tr!("TUN 服务未安装", "The TUN service is not installed").into());
            }
            ServiceState::OtherUser => {
                return Err(tr!(
                    "TUN 服务属于其他用户，不能使用，也不能重装",
                    "The TUN service belongs to another user; it can be neither used nor reinstalled"
                )
                .into());
            }
            _ => {}
        }
        (self.svc.install)()?;
        let mut g = self.g();
        let s = self.store.load_settings();
        if !s.tun || s.active.is_none() {
            return Ok(());
        }
        self.apply_locked(&mut g)
    }

    pub fn subs(&self) -> Vec<SubMeta> {
        let mut subs = self.store.list_subs();
        for m in &mut subs {
            m.error = said(&m.error);
        }
        subs
    }

    /// 托盘每 10 秒调用：看护内核（设计 §6）。
    pub fn tick(&self) {
        let mut g = self.g();
        let (mono, wall) = g.tick_at;
        g.tick_at = (Instant::now(), SystemTime::now());
        // 刚唤醒：挂钟走了而单调时钟没走（macOS/Linux 的单调时钟睡眠时暂停）
        let slept = g.tick_at.1.duration_since(wall).unwrap_or_default()
            > mono.elapsed() + Duration::from_secs(5);
        let s = self.store.load_settings();
        let has_bin = s
            .active
            .as_deref()
            .and_then(|id| self.find_sub(id))
            .is_some_and(|m| match m.kind.as_str() {
                "singbox" => self.path(Flavor::SingBox).is_ok(),
                _ => self.path(Flavor::Mihomo).is_ok(),
            });
        if has_bin {
            // 位置与设置不符也算不健康：一个 tick 内停旧起新；重试仍受 retry_apply_at 节制，
            // 回退仍受 placement_ok 限制（不会退回另一位置）
            let healthy = Self::running(&mut g)
                && Self::placed(&g, &s)
                && (!slept || g.kernel.as_ref().is_some_and(|k| k.api.alive()));
            let may_retry = g.retry_apply_at.is_none_or(|t| Instant::now() >= t);
            if !healthy && may_retry {
                if let Some(mut k) = g.kernel.take() {
                    k.stop();
                }
                // ponytail: mihomo 与 sing-box 没起来时都是 60 秒重试一次；设计 §6 写“按退避重启”，要指数退避就改这里
                let _ = self.apply_locked(&mut g);
            } else if healthy && may_retry && g.relay.as_mut().is_some_and(|r| r.exited()) {
                // 只有中转挂了：走重载路径（新 sing-box → 重载 mihomo → 停旧），mihomo 进程不重启
                let _ = self.apply_locked(&mut g);
            }
        }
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

    /// 到期的订阅逐个更新，不是当前的只存盘（见 `save_and_apply`）。拉取可能很久，
    /// 托盘在单独的线程里定时调，不占看护内核的那个；只有它调，所以同时最多一个
    pub fn update_due(&self) {
        for SubMeta { id, .. } in self.subs() {
            let retry_ok = {
                let g = self.g();
                let at = g.retry_update_at.get(&id);
                at.is_none_or(|t| Instant::now() >= *t)
            };
            // 前面的可能拉了很久，这期间它也许已经手动更新过或删了，以现在的为准
            if !retry_ok || !self.find_sub(&id).is_some_and(|m| due(&m, now())) {
                continue;
            }
            let r = self.update_sub(&id);
            let mut g = self.g();
            if let Err(e) = r {
                let e = subscription::hide_urls(&e);
                eprintln!("cantabox-gui: 自动更新订阅失败: {e}");
                let again = Instant::now() + Duration::from_secs(600);
                g.retry_update_at.insert(id, again);
            } else {
                g.retry_update_at.remove(&id);
            }
        }
    }

    /// 托盘退出（含注销、关机，见 `platform::on_exit`）。可能被调用两次
    pub fn shutdown(&self) {
        let mut g = self.g();
        // 先关代理：注销、关机时系统只给几秒，停内核可能要等
        if g.sysproxy_port.is_some() {
            let _ = self.set_proxy(&mut g, false);
        }
        Self::stop_kernels(&mut g);
        g.params = None;
        self.persist_run(&g); // 代理没关成就留着记录，下次启动再关
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::webdav::testing::{Disk, Server};
    use crate::kernel::{bind_soon, free_port, kill9, pid_alive};
    use crate::store::{RunInfo, Settings, Store};
    #[cfg(unix)]
    use crate::update::testing::why;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::sync::{Arc, Mutex};

    const GOOD: &str = "proxies:\n  - {name: a, type: direct}\n  - {name: b, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a, b]}\nrules:\n  - MATCH,PROXY\n";
    const GOOD_BA: &str = "proxies:\n  - {name: a, type: direct}\n  - {name: b, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [b, a]}\nrules:\n  - MATCH,PROXY\n";
    const NAIVE: &str = "proxies:\n  - {name: n, type: naive}\n";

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
        fn id(self) -> String {
            match self {
                Added::New(id) => id,
                exists => panic!("{exists:?}"),
            }
        }
    }

    /// 本地假订阅服务：内容可随时替换
    fn serve(body: &str) -> (String, Arc<Mutex<String>>) {
        serve_hooked(body, || {})
    }

    /// 每个请求收到之后、应答之前调一次 `hook`
    fn serve_hooked(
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

    type Calls = Arc<Mutex<Vec<(u16, bool)>>>;

    struct T {
        _d: tempfile::TempDir,
        store: Store,
        eng: Arc<Engine>,
        calls: Calls,
        bin: PathBuf,
    }
    impl Drop for T {
        fn drop(&mut self) {
            self.eng.shutdown();
        }
    }

    fn test_singbox() -> Option<PathBuf> {
        let p = std::env::var_os("CANTABOX_SINGBOX")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/sing-box")
            });
        p.exists().then_some(p)
    }

    fn engine_on(store: &Store, bin: &Path, calls: &Calls) -> Arc<Engine> {
        engine_with_sb(
            store,
            bin,
            test_singbox().ok_or_else(|| "测试里没有 sing-box".to_string()),
            calls,
        )
    }

    /// 不开 TUN 的测试：套接字指向不存在的文件（= 服务未安装）
    fn engine_with_sb(
        store: &Store,
        bin: &Path,
        sb: Result<PathBuf, String>,
        calls: &Calls,
    ) -> Arc<Engine> {
        let socket = store.dir().join("no-service.sock");
        engine_at(store, bin, sb, calls, ServiceCfg::noop(socket))
    }

    fn engine_at(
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

    fn t() -> Option<T> {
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

    fn now_of(t: &T, group: &str) -> String {
        let g = t.eng.inner.lock().unwrap();
        g.kernel.as_ref().unwrap().api.proxies().unwrap()["proxies"][group]["now"]
            .as_str()
            .unwrap()
            .to_string()
    }

    const SUPERSET: &str = "cantabox: 1\nproxies:\n  - {name: 香港 naive, type: naive, server: 127.0.0.1, port: 1, username: u, password: p}\n  - {name: d, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [香港 naive, d]}\nrules:\n  - MATCH,PROXY\n";

    /// 需要两个内核的测试：任一找不到就跳过
    fn t2() -> Option<T> {
        test_singbox()?;
        t()
    }

    /// 手写 SOCKS5 用户名密码握手：只验证鉴权，不发起连接
    fn socks_auth(port: u16, user: &str, pass: &str) -> bool {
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

    /// 只提供“无认证”方法：中转必须回 05 FF（无可接受的方法）
    fn socks_no_auth_refused(port: u16) -> bool {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(&[5, 1, 0]).unwrap();
        let mut b = [0u8; 2];
        s.read_exact(&mut b).is_ok() && b == [5, 0xff]
    }

    /// 从 good.json 读出中转的端口与密码
    fn relay_creds(t: &T) -> (u16, String) {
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

    fn relay_pid(t: &T) -> Option<u32> {
        t.eng.inner.lock().unwrap().relay.as_ref().map(|k| k.pid())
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

    fn has_proxy(e: &Engine, name: &str) -> bool {
        let g = e.inner.lock().unwrap();
        let all = g.kernel.as_ref().unwrap().api.proxies().unwrap();
        all["proxies"][name].is_object()
    }

    /// 新建一个脚本，写上内容；返回编号
    fn add_script(t: &T, name: &str, source: &str) -> String {
        let id = t.eng.add_script(name).unwrap();
        std::fs::write(t.store.script_file(&id).unwrap(), source).unwrap();
        id
    }

    #[test]
    fn script_rewrites_and_reloads_on_change() {
        let Some(t) = t() else { return };
        let (url, _) = serve("proxies: []\nrules: []\n");
        t.eng.add_sub("sub", &url, "mihomo", None).unwrap();
        let add = "function main(c, name) { c.proxies.push({ name: 'by ' + name, type: 'direct' }); return c }";
        let id = add_script(&t, "加节点", add);
        let write = |s: &str| std::fs::write(t.store.script_file(&id).unwrap(), s).unwrap();
        assert!(t.eng.poll_custom());
        assert!(has_proxy(&t.eng, "by sub"));
        assert!(!t.eng.poll_custom(), "内容没变不重新应用");

        write("function main(c) { oops() }");
        assert!(t.eng.poll_custom());
        let st = t.eng.status();
        assert!(st.running && st.scripts[0].on, "开关保持打开");
        let e = st.scripts[0].error.as_ref().expect("要有原因");
        assert!(e.contains("oops"), "{e}");
        assert!(has_proxy(&t.eng, "by sub"), "仍是上一份配置");
        assert!(!t.eng.poll_custom(), "坏脚本不反复应用");

        let before = t.eng.status().applied;
        write(&add.replace("by ", "again "));
        assert!(t.eng.poll_custom());
        assert!(t.eng.status().applied > before, "窗口靠它重读规则");
        assert!(has_proxy(&t.eng, "again sub") && !has_proxy(&t.eng, "by sub"));
        assert_eq!(t.eng.status().scripts[0].error, None);

        // 托盘启动时脚本是坏的：用上一份配置起来
        t.eng.shutdown();
        write("nonsense(");
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        assert!(e2.start().is_err());
        assert!(e2.status().running);
        assert!(has_proxy(&e2, "again sub"));

        let e = e2.set_script(&id, true).unwrap_err();
        let want = "新的配置没有换上，仍在用原来的。原因：全局脚本“加节点”出错：";
        assert!(e.starts_with(want), "{e}");
        e2.set_script(&id, false).unwrap();
        assert!(!has_proxy(&e2, "again sub"));
        assert_eq!(e2.status().scripts[0].error, None);
        e2.shutdown();
    }

    /// 按列表的顺序跑，关着的不跑；哪个坏了就说哪个；删掉的不留文件
    #[test]
    fn several_scripts_run_in_list_order() {
        let Some(t) = t() else { return };
        // 0.2.1 留下的那个，本来开着
        let rule = |r: &str| {
            format!("function main(c) {{ c.rules.unshift('DOMAIN,{r},DIRECT'); return c }}")
        };
        std::fs::write(t.store.script_path(), rule("old")).unwrap();
        let mut s = t.store.load_settings();
        s.script = true;
        t.store.save_settings(&s).unwrap();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert_eq!(rules_of(&t.eng), ["old>DIRECT", ">PROXY"]);

        let a = add_script(&t, "甲", &rule("a"));
        let b = add_script(&t, "乙", &rule("b"));
        t.eng.poll_custom();
        assert_eq!(
            rules_of(&t.eng),
            ["b>DIRECT", "a>DIRECT", "old>DIRECT", ">PROXY"]
        );
        let list = || {
            let all = t.eng.status().scripts;
            all.into_iter()
                .map(|s| (s.name, s.on, s.error.is_some()))
                .collect::<Vec<_>>()
        };
        let row = |name: &str, on, bad| (name.to_string(), on, bad);
        assert_eq!(
            list(),
            [
                row("全局脚本", true, false),
                row("甲", true, false),
                row("乙", true, false)
            ]
        );

        t.eng.set_script("script", false).unwrap();
        assert_eq!(rules_of(&t.eng), ["b>DIRECT", "a>DIRECT", ">PROXY"]);
        assert!(!t.store.load_settings().script, "退回旧版时要认得出它关着");
        std::fs::write(t.store.script_file(&a).unwrap(), "nonsense(").unwrap();
        t.eng.poll_custom();
        assert_eq!(
            list(),
            [
                row("全局脚本", false, false),
                row("甲", true, true),
                row("乙", true, false)
            ]
        );
        // 关着的坏了不碍事
        t.eng.set_script(&a, false).unwrap();
        assert_eq!((rules_of(&t.eng).len(), list()[1].2), (2, false));

        // 还有一个坏的：配置换不上，但要删的照样删干净
        t.eng.set_script(&a, true).unwrap_err();
        t.eng.remove_script(&b).unwrap_err();
        assert!(!t.store.script_file(&b).unwrap().exists());
        assert_eq!(list().len(), 2);
        t.eng.set_script(&a, false).unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        t.eng.remove_script("script").unwrap();
        assert!(!t.store.script_path().exists());
        assert_eq!(list(), [row("甲", false, false)]);

        for (what, r) in [
            ("开关", t.eng.set_script(&b, true)),
            ("删除", t.eng.remove_script(&b)),
            ("路径", t.eng.remove_script("../x")),
            ("没填名称", t.eng.add_script(" \n").map(drop)),
            ("重名", t.eng.add_script(" 甲 ").map(drop)),
            ("太长", t.eng.add_script(&"长".repeat(41)).map(drop)),
        ] {
            assert!(r.is_err(), "{what}");
        }
        assert_eq!(list().len(), 1);
    }

    #[test]
    fn singbox_ignores_the_script() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SB);
        t.eng.add_sub("x", &url, "singbox", None).unwrap();
        let id = add_script(&t, "坏的", "nonsense(");
        t.eng.set_script(&id, true).unwrap();
        assert!(!t.eng.poll_custom());
        t.eng.apply().unwrap();
        let st = t.eng.status();
        assert!(st.running && st.scripts[0].on);
        assert_eq!((st.error, st.scripts[0].error.clone()), (None, None));
    }

    /// 内核里现在的规则，一条一个 `条件>去向`
    fn rules_of(e: &Engine) -> Vec<String> {
        let g = e.inner.lock().unwrap();
        let v = g.kernel.as_ref().unwrap().api.rules().unwrap();
        let text = |v: &serde_json::Value| v.as_str().unwrap().to_string();
        let rules = v["rules"].as_array().unwrap().iter();
        rules
            .map(|r| format!("{}>{}", text(&r["payload"]), text(&r["proxy"])))
            .collect()
    }

    #[test]
    fn overrides_apply_and_reload_on_change() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("sub", &url, "mihomo", None).unwrap().id();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        assert!(!t.eng.poll_custom(), "两份都没有就没事可做");

        // 没开脚本也要看
        let write =
            |own: Option<&str>, text: Option<&str>| t.store.write_override(own, text).unwrap();
        write(None, Some("prepend-rules: ['DOMAIN,g.example,a']\n"));
        assert!(t.eng.poll_custom());
        assert_eq!(rules_of(&t.eng), ["g.example>a", ">PROXY"]);
        write(Some(&id), Some("prepend-rules: ['DOMAIN,o.example,b']\n"));
        assert!(t.eng.poll_custom());
        let both = ["o.example>b", "g.example>a", ">PROXY"];
        assert_eq!(rules_of(&t.eng), both, "订阅自己的排前面");
        assert!(!t.eng.poll_custom(), "内容没变不重新应用");

        // 坏了：留着上一份配置，说清是哪一份，不反复应用
        for (own, text, hint) in [
            (Some(id.as_str()), "rules: []", "rules"),
            (None, "dns: {", "YAML"),
        ] {
            let good = t.store.read_override(own).unwrap();
            write(own, Some(text));
            assert!(t.eng.poll_custom());
            let st = t.eng.status();
            let (mine, other) = match own {
                Some(_) => (st.sub_override_error, st.override_error),
                None => (st.override_error, st.sub_override_error),
            };
            assert!(mine.unwrap().contains(hint));
            assert!(other.is_none() && st.running && st.error.is_some());
            assert_eq!(rules_of(&t.eng), both, "仍是上一份配置");
            assert!(!t.eng.poll_custom(), "坏的不反复应用");
            write(own, good.as_deref());
            assert!(t.eng.poll_custom(), "改好自动恢复");
            let st = t.eng.status();
            assert_eq!(
                (st.error, st.override_error, st.sub_override_error),
                (None, None, None)
            );
        }

        // 去向不存在：不能悄悄跳过那条规则
        write(
            None,
            Some("prepend-rules: ['DOMAIN,x.example,没有这个组']\n"),
        );
        assert!(t.eng.poll_custom());
        assert!(t.eng.status().error.unwrap().contains("没有这个组"));
        assert_eq!(rules_of(&t.eng), both);

        write(None, None);
        write(Some(&id), None);
        assert!(t.eng.poll_custom());
        assert_eq!(rules_of(&t.eng), [">PROXY"], "文件没了就是没有覆写");
    }

    /// 每个订阅的覆写各管各的；切换失败时错误不能算到原来的订阅头上，也不能被 2 秒一次的检查冲掉
    #[test]
    fn overrides_follow_their_subscription() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let a = t.eng.add_sub("a", &url, "mihomo", None).unwrap().id();
        let url_b = format!("{url}?b");
        let b = t.eng.add_sub("b", &url_b, "mihomo", None).unwrap().id();
        let write = |id: &str, text| t.store.write_override(Some(id), Some(text)).unwrap();
        write(&a, "prepend-rules: ['DOMAIN,a.example,a']\n");
        write(&b, "prepend-rules: ['DOMAIN,b.example,b']\n");
        t.eng.activate(&b).unwrap();
        assert_eq!(rules_of(&t.eng), ["b.example>b", ">PROXY"]);
        write(&a, "nonsense: 1");
        assert!(!t.eng.poll_custom(), "没在用的那份改了不管");
        let e = t.eng.activate(&a).unwrap_err();
        assert!(e.contains("nonsense"), "{e}");
        assert!(!t.eng.poll_custom());
        let st = t.eng.status();
        assert_eq!(st.active.as_deref(), Some(b.as_str()));
        assert!(st.error.is_some() && st.sub_override_error.is_none());
        assert_eq!(rules_of(&t.eng), ["b.example>b", ">PROXY"]);

        // 托盘启动时覆写是坏的：用上一份配置起来
        write(&b, "nonsense: 1");
        t.eng.shutdown();
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        assert!(e2.start().is_err());
        assert!(e2.status().running);
        assert_eq!(rules_of(&e2), ["b.example>b", ">PROXY"]);
        e2.shutdown();
    }

    #[test]
    fn singbox_ignores_overrides() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SB);
        let id = t.eng.add_sub("x", &url, "singbox", None).unwrap().id();
        for own in [None, Some(id.as_str())] {
            t.store.write_override(own, Some("nonsense: 1")).unwrap();
        }
        assert!(!t.eng.poll_custom());
        let rule = NewRule {
            sub: id.clone(),
            kind: Match::Domain,
            value: "a.example".into(),
            target: "DIRECT".into(),
            conn: None,
        };
        t.store.write_override(Some(&id), None).unwrap();
        assert!(t.eng.add_rule(&rule).is_err());
        assert_eq!(t.store.read_override(Some(&id)).unwrap(), None);
        // 是 mihomo 时留下的覆写：现在不生效，不列也不改
        let line = "DOMAIN,a.example,DIRECT";
        let old = format!("prepend-rules: \n  - {line}\n");
        t.store.write_override(Some(&id), Some(&old)).unwrap();
        assert_eq!(t.eng.rule_book().own, [""; 0]);
        assert!(t.eng.remove_rule(&id, line).is_err());
        assert_eq!(t.store.read_override(Some(&id)).unwrap(), Some(old));
        t.store
            .write_override(Some(&id), Some("nonsense: 1"))
            .unwrap();
        t.eng.apply().unwrap();
        let st = t.eng.status();
        assert!(st.running);
        assert_eq!((st.override_error, st.sub_override_error), (None, None));
    }

    fn mihomo_pid(e: &Engine) -> u32 {
        e.inner.lock().unwrap().kernel.as_ref().unwrap().pid()
    }

    #[test]
    fn adopts_both_kernels_after_tray_killed() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (mh, sb) = (mihomo_pid(&t.eng), relay_pid(&t).unwrap());
        // 模拟托盘被杀：Engine 没有机会清理
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        e2.start().unwrap();
        assert_eq!(mihomo_pid(&e2), mh);
        assert_eq!(
            e2.inner.lock().unwrap().relay.as_ref().unwrap().pid(),
            sb,
            "不能再起第二个 sing-box"
        );
        assert_eq!(e2.status().compat.as_deref(), Some("naive ×1"));
    }

    #[test]
    fn relay_dead_at_start_is_not_adopted() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (mh, sb) = (mihomo_pid(&t.eng), relay_pid(&t).unwrap());
        let old_mh_ref = t
            .eng
            .inner
            .lock()
            .unwrap()
            .kernel
            .as_ref()
            .unwrap()
            .proc_ref();
        kill9(sb);
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        e2.start().unwrap();
        assert!(
            Kernel::adopt(Flavor::Mihomo, &old_mh_ref, None).is_none(),
            "配置指向空端口的旧 mihomo 应已停"
        );
        assert_ne!(mihomo_pid(&e2), mh);
        let new_sb = e2.inner.lock().unwrap().relay.as_ref().unwrap().pid();
        assert_ne!(new_sb, sb);
        assert!(e2.status().running);
        e2.shutdown();
    }

    #[test]
    fn tick_restarts_dead_relay_only() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (mh, sb) = (mihomo_pid(&t.eng), relay_pid(&t).unwrap());
        kill9(sb);
        t.eng.tick();
        assert_eq!(mihomo_pid(&t.eng), mh, "mihomo 不重启");
        assert_ne!(relay_pid(&t).unwrap(), sb);
        let (port, pw) = relay_creds(&t);
        assert!(socks_auth(port, "n0", &pw));
    }

    #[test]
    fn tick_backs_off_after_relay_restart_failure() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        let id = t.eng.add_sub("x", &url, "cantabox", None).unwrap().id();
        let sb = relay_pid(&t).unwrap();
        let meta = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
        let bad = SUPERSET.replace(
            "password: p}",
            "password: p, quic: true, congestion-controller: nonsense}",
        );
        t.store.save_sub(&meta, Some(&bad)).unwrap();
        kill9(sb);
        t.eng.tick();
        assert!(t.eng.status().error.is_some());
        assert!(t.eng.status().running, "mihomo 仍在跑");
        // 内容恢复正常，但 60 秒退避内不重试
        t.store.save_sub(&meta, Some(SUPERSET)).unwrap();
        t.eng.tick();
        assert!(
            t.eng.inner.lock().unwrap().relay.as_mut().unwrap().exited(),
            "退避期内不应重起"
        );
    }

    #[test]
    fn shutdown_stops_both_and_clears_run() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (mh_ref, sb_ref) = {
            let g = t.eng.inner.lock().unwrap();
            (
                g.kernel.as_ref().unwrap().proc_ref(),
                g.relay.as_ref().unwrap().proc_ref(),
            )
        };
        assert!(t.store.load_run().unwrap().relay.is_some());
        t.eng.shutdown();
        assert!(Kernel::adopt(Flavor::Mihomo, &mh_ref, None).is_none());
        assert!(Kernel::adopt(Flavor::SingBox, &sb_ref, None).is_none());
        assert!(t.store.load_run().is_none());
    }

    /// 内核（mihomo）被杀、新配置又起不来时，换回上一份能用的：good.yaml 里写死的是当时的控制接口，不能用新生成的
    #[test]
    fn falls_back_to_last_good_when_candidate_cannot_start() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let meta = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
        t.store
            .save_sub(&meta, Some("proxies:\n  - {name: n, type: naive}\n"))
            .unwrap();
        kill9(mihomo_pid(&t.eng));
        t.eng.tick();
        assert!(t.eng.status().running, "应换回上一份能用的配置");
        assert!(t.eng.status().error.is_some(), "失败原因仍要报告");
    }

    #[test]
    fn falls_back_to_last_good_pair_in_compat_mode() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        let id = t.eng.add_sub("x", &url, "cantabox", None).unwrap().id();
        let meta = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
        let bad = SUPERSET.replace(
            "password: p}",
            "password: p, quic: true, congestion-controller: nonsense}",
        );
        t.store.save_sub(&meta, Some(&bad)).unwrap();
        kill9(mihomo_pid(&t.eng));
        t.eng.tick();
        assert!(t.eng.status().running);
        assert_eq!(t.eng.status().compat.as_deref(), Some("naive ×1"));
        let (port, pw) = relay_creds(&t);
        assert!(socks_auth(port, "n0", &pw), "回退后中转也要在");
        assert!(relay_pid(&t).is_some());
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

    #[test]
    fn restart_during_swap_cleans_everything() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (mh, sb) = (mihomo_pid(&t.eng), relay_pid(&t).unwrap());
        // 模拟托盘在“新 sing-box 已起、mihomo 还没切过去”时被杀：run.json 里记着换到一半的那个
        let r = crate::config::relay::RelayParams::fresh();
        let mut root = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(SUPERSET).unwrap();
        let relay = crate::config::relay::split(root.as_mapping_mut().unwrap(), &r)
            .unwrap()
            .unwrap();
        let dir = t.store.singbox_dir();
        let cfg = dir.join("spare.json");
        std::fs::write(&cfg, relay.singbox_json).unwrap();
        let spare = Kernel::spawn(
            Flavor::SingBox,
            &test_singbox().unwrap(),
            &dir,
            &cfg,
            &RunParams {
                controller_port: r.controller_port,
                secret: r.secret.clone(),
                ..Default::default()
            },
            &dir.join("spare.log"),
            |_| {},
        )
        .unwrap();
        let mut info = t.store.load_run().unwrap();
        info.relay_spare = Some(spare.proc_ref());
        t.store.save_run(&info).unwrap();
        let spare_ref = spare.proc_ref();
        std::mem::forget(spare);
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        e2.start().unwrap();
        assert!(
            Kernel::adopt(Flavor::SingBox, &spare_ref, None).is_none(),
            "换到一半的 sing-box 应被停掉"
        );
        assert_ne!(mihomo_pid(&e2), mh, "状态不明时不接管，整体重来");
        assert_ne!(e2.inner.lock().unwrap().relay.as_ref().unwrap().pid(), sb);
        assert!(e2.status().running);
        e2.shutdown();
    }

    /// 托盘在等内核应答时没了：下次启动要停掉那个内核，不然它一直占着混合端口
    #[test]
    fn kernel_left_mid_start_is_stopped_next_time() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert!(crate::kernel::wait_port(t.store.load_settings().mixed_port));
        let left = t.eng.inner.lock().unwrap().kernel.take().unwrap();
        let old = left.proc_ref();
        std::mem::forget(left);
        t.store
            .save_run(&RunInfo {
                pid: 0,
                port: 0,
                secret: String::new(),
                proxy_applied: false,
                proxy_port: None,
                relay: None,
                compat: None,
                relay_spare: None,
                starting: Some(old.clone()),
                singbox: false,
                service: false,
            })
            .unwrap();
        let e2 = Down(engine_on(&t.store, &t.bin, &t.calls));
        let r = e2.start();
        let alive = Kernel::adopt(Flavor::Mihomo, &old, None);
        let gone = alive.is_none();
        if let Some(mut k) = alive {
            k.stop();
        }
        assert!(gone, "启动到一半的内核应被停掉");
        r.unwrap();
        assert_ne!(mihomo_pid(&e2), old.pid);
        assert!(t.store.load_run().unwrap().starting.is_none());
    }

    /// 内核进程一起来就要落盘：等它应答的这几秒里托盘没了，下次启动才找得到它
    #[cfg(unix)]
    #[test]
    fn starting_kernel_is_recorded_before_it_answers() {
        use std::os::unix::fs::PermissionsExt;
        for (kind, body) in [("mihomo", GOOD), ("singbox", SB), ("cantabox", SUPERSET)] {
            let d = tempfile::tempdir().unwrap();
            let store = Store::new(d.path().join("data")).unwrap();
            store
                .save_settings(&Settings {
                    mixed_port: free_port(),
                    ..Default::default()
                })
                .unwrap();
            // 自检通过、起来后从不应答的内核
            let fake = d.path().join("fake");
            std::fs::write(
                &fake,
                "#!/bin/sh\ncase \"$1 $2\" in \"-d \"*|*\" run\") exec sleep 60;; esac\n",
            )
            .unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let eng = engine_with_sb(&store, &fake, Ok(fake.clone()), &Default::default());
            let (url, _) = serve(body);
            let adding = std::thread::spawn(move || eng.add_sub("x", &url, kind, None));
            let deadline = Instant::now() + Duration::from_secs(5);
            let pid = loop {
                let run = store.load_run();
                if let Some(r) = run.and_then(|i| i.starting.or(i.relay_spare)) {
                    break r.pid;
                }
                assert!(Instant::now() < deadline, "{kind}：启动期间没有落盘");
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(pid_alive(pid), "{kind}");
            kill9(pid);
            assert!(adding.join().unwrap().is_err(), "{kind}");
            assert!(store.load_run().is_none(), "{kind}：没起来就不该再记着");
        }
    }

    #[test]
    fn wrong_superset_version_does_not_overwrite() {
        let Some(t) = t() else { return };
        let (url, body) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "cantabox", None).unwrap().id();
        *body.lock().unwrap() = "cantabox: 2\nproxies: []\n".into();
        let e = t.eng.update_sub(&id).unwrap_err();
        assert!(e.contains("请升级客户端"), "{e}");
        assert_eq!(t.store.read_body(&id).unwrap(), GOOD);
    }

    #[test]
    fn unknown_kind_rejected() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let e = t.eng.add_sub("x", &url, "v2ray", None).unwrap_err();
        assert!(e.contains("未知订阅类型"), "{e}");
        assert!(t.eng.subs().is_empty());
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

    #[test]
    fn status_has_no_secrets() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (_, pw) = relay_creds(&t);
        let status = t.eng.status();
        let text = serde_json::to_string(&status).unwrap();
        assert!(!text.contains(&pw), "{text}");
        // 日志页要读中转的日志流：控制接口给窗口，节点口令不给
        let (port, secret) = status.relay.expect("兼容模式应带中转控制接口");
        assert!(crate::kernel::Api { port, secret }.alive());
    }

    /// 外观、语言、测速地址内核用不着，只落盘；非法值拒掉
    #[test]
    fn prefs_validate_and_persist() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_on(&store, Path::new("/nonexistent"), &Default::default());
        let prefs = || {
            let s = eng.status();
            (s.theme, s.lang, s.test_url)
        };
        assert_eq!(prefs(), ("dark".into(), "zh".into(), String::new()));
        for theme in ["system", "dark", "light"] {
            eng.set_theme(theme).unwrap();
            assert_eq!(eng.status().theme, theme);
        }
        eng.set_lang("en").unwrap();
        eng.set_test_url(" http://x.example/204 ").unwrap();
        let want = ("light".into(), "en".into(), "http://x.example/204".into());
        assert_eq!(prefs(), want);
        for bad in ["ftp://x", "x.example", "http://", "https://a b"] {
            assert!(eng.set_test_url(bad).is_err(), "{bad}");
        }
        eng.set_node_sort("delay").unwrap();
        assert!(eng.set_node_sort("x").is_err());
        assert_eq!(eng.status().node_sort, "delay");
        eng.set_auto_test(5).unwrap();
        assert!(eng.set_auto_test(1).is_err());
        assert_eq!(eng.status().auto_test_min, 5);
        assert!(eng.set_theme("blue").is_err());
        assert!(eng.set_lang("fr").is_err());
        assert_eq!(prefs(), want);
        eng.set_test_url("").unwrap();
        assert_eq!(store.load_settings().test_url, "");
    }

    #[test]
    fn test_sites_are_edited_and_validated() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_on(&store, Path::new("/nonexistent"), &Default::default());
        let names = || {
            let sites = eng.status().test_sites;
            sites.into_iter().map(|t| t.name).collect::<Vec<_>>()
        };
        eng.remove_test_site("Apple").unwrap();
        eng.add_test_site(" 百度 ", " https://www.baidu.com ")
            .unwrap();
        let want = ["GitHub", "Google", "YouTube", "百度"];
        assert_eq!(names(), want);
        assert_eq!(eng.status().test_sites[3].url, "https://www.baidu.com");
        for (name, url) in [("百度", "https://x.example.com"), ("x", "ftp://x")] {
            assert!(eng.add_test_site(name, url).is_err(), "{name} {url}");
        }
        assert_eq!(names(), want);
        assert_eq!(store.load_settings().test_sites.len(), 4);
    }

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

    /// 设置读不出来时按缺省值启动，要让用户知道，而不是像刚装好一样
    #[test]
    fn unreadable_settings_show_an_error() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        std::fs::write(d.path().join("settings.json"), "{\"active\": \"a").unwrap();
        let eng = engine_on(&store, Path::new("/nonexistent"), &Default::default());
        eng.start().unwrap();
        let e = eng.status().error.unwrap_or_default();
        assert!(e.contains("settings.bad.json"), "{e}");
    }

    /// 给窗口看的配置里不能有任何口令：节点的、中转的、控制接口的
    #[test]
    fn config_view_hides_secrets() {
        let Some(t) = t2() else { return };
        assert!(t.eng.config().unwrap_err().contains("未运行"));
        let (url, _) = serve(&SUPERSET.replace("password: p", "password: NODEPASS"));
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (_, pw) = relay_creds(&t);
        let st = t.eng.status();
        let relay_secret = st.relay.clone().unwrap().1;
        let v = t.eng.config().unwrap();
        assert_eq!(v.kernel, "mihomo");
        let relay = v.relay.expect("兼容模式应带中转配置");
        for text in [&v.main, &relay] {
            for secret in ["NODEPASS", &pw, &st.secret, &relay_secret] {
                assert!(!text.contains(secret), "{text}");
            }
        }
        assert!(v.main.contains("PROXY") && relay.contains("naive"));

        let about = t.eng.about();
        assert_eq!(
            about.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(),
            ["mihomo", "sing-box"]
        );
        assert!(
            about
                .iter()
                .all(|k| !k.version.is_empty() && Path::new(&k.path).is_file())
        );
    }

    #[test]
    fn about_reports_a_missing_kernel() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_with_sb(
            &store,
            Path::new("/nonexistent/mihomo"),
            Err("找不到 sing-box".into()),
            &Default::default(),
        );
        let about = eng.about();
        assert_eq!(
            (about[0].version.as_str(), about[1].version.as_str()),
            ("", "")
        );
        assert_eq!(about[1].path, "找不到 sing-box");
    }

    #[test]
    fn set_hotkey_cases() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_with_sb(
            &store,
            Path::new("/nonexistent/mihomo"),
            Err("找不到 sing-box".into()),
            &Default::default(),
        );
        let saved = || store.load_settings().hotkeys;
        eng.set_hotkey("window", Some("control+alt+KeyP")).unwrap();
        // 同一动作重设不算和自己撞，存成统一写法
        eng.set_hotkey("window", Some("alt+control+KeyP")).unwrap();
        assert_eq!(saved()["window"], "control+alt+KeyP");
        for (action, keys) in [
            ("tun", "alt+control+KeyP"),
            ("tun", "KeyA"),
            ("没有这个动作", "control+KeyB"),
        ] {
            assert!(
                eng.set_hotkey(action, Some(keys)).is_err(),
                "{action} {keys}"
            );
        }
        assert_eq!(saved().len(), 1);
        eng.set_hotkey("window", None).unwrap();
        assert!(saved().is_empty());
        // 注册失败由托盘回报，随状态带给窗口
        eng.set_hotkey_errors([("tun".to_string(), "被占用".to_string())].into());
        assert_eq!(eng.status().hotkey_errors["tun"], "被占用");
    }

    #[test]
    fn due_cases() {
        let m = |updated_at, interval_h, interval_set| {
            let mut m: SubMeta =
                serde_json::from_str(r#"{"id":"a","name":"n","url":"u"}"#).unwrap();
            (m.updated_at, m.interval_h, m.interval_set) = (updated_at, interval_h, interval_set);
            m
        };
        let now = 100 * 3600;
        for (sub, want) in [
            (m(now - 3600, 1, None), false),
            (m(now - 3601, 1, None), true),
            // 0 = 不自动更新，不管是下发的还是用户填的
            (m(0, 0, None), false),
            (m(0, 24, Some(0)), false),
            // 用户填的优先于下发的
            (m(now - 7200, 1, Some(24)), false),
            (m(now - 7200, 24, Some(1)), true),
            (m(1, 24, Some(u64::MAX)), false),
        ] {
            assert_eq!(due(&sub, now), want, "{sub:?}");
        }
    }

    /// 不起内核的引擎：已经有当前订阅（不存在的那份），加了新的也不用启动
    fn idle() -> (tempfile::TempDir, Store, Arc<Engine>) {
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

    #[test]
    fn unused_name_cases() {
        for (taken, want) in [
            (&[][..], "机场"),
            (&["别的"], "机场"),
            (&["机场"], "机场 2"),
            (&["机场", "机场 2", "机场 4"], "机场 3"),
            // 删过前面的
            (&["机场 2"], "机场"),
        ] {
            let taken: Vec<String> = taken.iter().map(|s| s.to_string()).collect();
            assert_eq!(unused_name("机场", &taken), want, "{taken:?}");
        }
    }

    /// 不是用户取的名字不能和已有的一样：列表和菜单里分不出谁是谁
    #[test]
    fn names_nobody_typed_are_numbered() {
        let (_d, store, eng) = idle();
        let (url, _) = serve(GOOD);
        let mut n = 0;
        let mut url = || {
            n += 1;
            format!("{url}?{n}")
        };
        let last = |id: &str| store.list_subs().into_iter().find(|m| m.id == id).unwrap();
        // 第二列：手填的
        for (name, want) in [
            ("", "127.0.0.1"),
            ("", "127.0.0.1 2"),
            ("自己取的", "自己取的"),
            ("自己取的", "自己取的"),
            ("127.0.0.1", "127.0.0.1"),
            ("", "127.0.0.1 3"),
        ] {
            let id = eng.add_sub(name, &url(), "mihomo", None).unwrap().id();
            assert_eq!(last(&id).name, want, "{name:?}");
        }
        // 链接里带的名称；卡片里改过的算自己取的
        for (link, typed, want) in [
            ("自己取的", None, "自己取的 2"),
            ("链接里的", None, "链接里的"),
            ("链接里的", None, "链接里的 2"),
            ("链接里的", Some("自己取的"), "自己取的"),
            ("链接里的", Some(""), "127.0.0.1 4"),
            ("", None, "127.0.0.1 5"),
        ] {
            eng.open_link(&format!("clash://install-config?name={link}&url={}", url()));
            let import = eng.pending_import().unwrap();
            assert_eq!(import.name, link);
            let name = typed.unwrap_or(link);
            let id = eng.add_import(import.id, name, "mihomo").unwrap();
            assert_eq!(last(&id).name, want, "{link:?} {typed:?}");
        }
    }

    /// 两个请求一起到：都拉完了才存，也不能撞名
    #[test]
    fn names_do_not_clash_when_added_together() {
        let (_d, store, eng) = idle();
        // 等到两个都在拉了再应答。最多等 2 秒：并行的测试可能误连到这个端口上，不能一直等下去
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (url, _) = serve_hooked(GOOD, move || {
            asked.fetch_add(1, Relaxed);
            let deadline = Instant::now() + Duration::from_secs(2);
            while asked.load(Relaxed) < 2 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        std::thread::scope(|s| {
            for n in 0..2 {
                let (eng, url) = (&eng, format!("{url}?{n}"));
                s.spawn(move || eng.add_sub("", &url, "mihomo", None).unwrap());
            }
        });
        let mut names: Vec<_> = store.list_subs().into_iter().map(|m| m.name).collect();
        names.sort();
        assert_eq!(names, ["127.0.0.1", "127.0.0.1 2"]);
    }

    /// 不是地址的当场说，不去拉
    #[test]
    fn bad_addresses_are_refused() {
        let (_d, store, eng) = idle();
        let e = eng.add_sub("", " ", "mihomo", None).unwrap_err();
        assert!(e.contains("填订阅地址"), "{e}");
        let e = eng.add_sub("", "a.example.com", "mihomo", None);
        assert!(e.unwrap_err().contains("开头"));
        assert!(store.list_subs().is_empty());

        let (url, _) = serve(GOOD);
        let id = eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let edit = |url: &str| SubEdit {
            name: "y".into(),
            url: Some(url.into()),
            kind: "mihomo".into(),
            ua: None,
            interval: None,
        };
        let e = eng.edit_sub(&id, edit("a.example.com")).unwrap_err();
        assert!(e.contains("开头"), "{e}");
        assert_eq!(store.list_subs()[0].name, "x");
        // 不填 = 不改
        eng.edit_sub(&id, edit(" ")).unwrap();
        assert_eq!(store.list_subs()[0].url, url);
    }

    /// 同一个地址、同一个类型不再加一份，也不再去拉
    #[test]
    fn the_same_address_is_added_once() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (_d, store, eng) = idle();
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let (url, _) = serve_hooked(GOOD, move || {
            count.fetch_add(1, SeqCst);
        });
        let id = eng.add_sub("甲", &url, "mihomo", None).unwrap().id();
        let spaced = format!(" {url}\n");
        for again in [&url, &spaced] {
            let got = eng.add_sub("乙", again, "mihomo", None).unwrap();
            let name = "甲".into();
            assert_eq!(
                got,
                Added::Exists {
                    id: id.clone(),
                    name
                },
                "{again:?}"
            );
        }
        assert_eq!((hits.load(SeqCst), store.list_subs().len()), (1, 1));
        // 类型不同、地址不同的都算另一份
        eng.add_sub("", &url, "cantabox", None).unwrap().id();
        let other = format!("{url}?2");
        eng.add_sub("", &other, "mihomo", None).unwrap().id();
        assert_eq!((hits.load(SeqCst), store.list_subs().len()), (3, 3));
    }

    /// 两个请求同时在路上（窗口里点了添加，又从链接导入）：都拉回来了也只存一份
    #[test]
    fn two_adds_at_once_save_one() {
        let (_d, store, eng) = idle();
        // 两个请求都到了才应答：谁都来不及看到对方存下的
        let both = Arc::new(std::sync::Barrier::new(2));
        let (url, _) = serve_hooked(GOOD, move || {
            both.wait();
        });
        let add = || {
            let (eng, url) = (eng.clone(), url.clone());
            std::thread::spawn(move || eng.add_sub("x", &url, "mihomo", None).unwrap())
        };
        let got = [add(), add()].map(|t| t.join().unwrap());
        let new = got.iter().filter(|a| matches!(a, Added::New(_))).count();
        assert_eq!((new, store.list_subs().len()), (1, 1), "{got:?}");
    }

    /// 列表按添加的时间排：编辑和更新不能让它换位置
    #[test]
    fn only_adding_sets_the_added_time() {
        let (_d, store, eng) = idle();
        let (url, _) = serve(GOOD);
        let before = now();
        let id = eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let mut m = store.list_subs().remove(0);
        assert!((before..=now()).contains(&m.added_at), "{}", m.added_at);
        m.added_at = 5;
        store.save_sub(&m, None).unwrap();
        let edit = |url: &str| SubEdit {
            name: "y".into(),
            url: Some(url.into()),
            kind: "mihomo".into(),
            ua: None,
            interval: None,
        };
        let added_at = || store.list_subs()[0].added_at;
        eng.edit_sub(&id, edit("")).unwrap();
        assert_eq!(added_at(), 5, "只改名称");
        eng.edit_sub(&id, edit(&format!("{url}?2"))).unwrap();
        assert_eq!(added_at(), 5, "换地址");
        eng.update_sub(&id).unwrap();
        assert_eq!(added_at(), 5, "更新");
    }

    /// 改成早就过期，下次检查时该更新
    fn expire(t: &T, id: &str) {
        let mut m = t.eng.find_sub(id).unwrap();
        m.updated_at = 1;
        t.store.save_sub(&m, None).unwrap();
    }

    /// 不只当前订阅：到期的都更新。一个失败不影响别的，也只有它自己等十分钟（7a 设计 §1.4）
    #[test]
    fn every_due_sub_is_updated() {
        let Some(t) = t() else { return };
        let (urls, bodies): (Vec<_>, Vec<_>) = (0..3).map(|_| serve(GOOD)).unzip();
        let ids: Vec<String> = urls
            .iter()
            .map(|u| t.eng.add_sub(u, u, "mihomo", None).unwrap().id())
            .collect();
        let saved = |i: usize| t.store.read_body(&ids[i]).unwrap();
        let serve_now = |i: usize, body: &str| *bodies[i].lock().unwrap() = body.into();
        let error = |i: usize| t.eng.find_sub(&ids[i]).unwrap().error;
        let good = || std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();

        // 没到期的不拉
        (0..3).for_each(|i| serve_now(i, GOOD_BA));
        t.eng.update_due();
        assert!((0..3).all(|i| saved(i) == GOOD));

        serve_now(1, r#"{"outbounds":[]}"#);
        ids.iter().for_each(|id| expire(&t, id));
        t.eng.update_due();
        assert_eq!((saved(0), saved(2)), (GOOD_BA.into(), GOOD_BA.into()));
        assert_eq!((error(0), error(2)), (None, None));
        assert_eq!(saved(1), GOOD, "拉回来的不对，留着旧的");
        assert!(error(1).unwrap().contains("换订阅类型"));
        assert_eq!(now_of(&t, "PROXY"), "b", "当前订阅的新内容已应用");

        // 不是当前订阅：只存盘，内核能不能接受要到切过去才知道，在用的配置不动
        let before = good();
        let bad = "proxies: []\nproxy-groups:\n  - {name: G, type: select, proxies: [没有]}\n";
        serve_now(1, GOOD_BA);
        serve_now(2, bad);
        expire(&t, &ids[2]);
        t.eng.update_due();
        assert_eq!(saved(2), bad);
        assert_eq!(good(), before);
        assert_eq!(saved(1), GOOD, "刚失败过，十分钟内不再拉");
    }

    /// 拉取可能要等几十秒：看护内核的线程不能被它占住
    #[test]
    fn tick_does_not_wait_for_updates() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        // 收下连接，不回话
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut m = t.eng.find_sub(&id).unwrap();
        m.url = format!("http://{}/", silent.local_addr().unwrap());
        t.store.save_sub(&m, None).unwrap();
        expire(&t, &id);
        let start = Instant::now();
        t.eng.tick();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(t.eng.find_sub(&id).unwrap().error, None);
    }

    #[test]
    fn update_failure_is_recorded_and_cleared() {
        let Some(t) = t() else { return };
        let (url, body) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let error = || t.eng.subs()[0].error.clone();
        // 拉回来的类型不对、内核不接受，两种失败都记
        for (bad, want) in [
            ("{\"outbounds\":[]}", "换订阅类型"),
            ("proxies:\n  - {name: n, type: naive}\n", "naive"),
        ] {
            *body.lock().unwrap() = bad.into();
            assert!(t.eng.update_sub(&id).is_err());
            assert!(error().is_some_and(|e| e.contains(want)), "{:?}", error());
        }
        *body.lock().unwrap() = GOOD.into();
        t.eng.update_sub(&id).unwrap();
        assert_eq!(error(), None);
    }

    /// 只改名称和间隔不拉取：订阅服务连不上也能改
    #[test]
    fn edit_name_and_interval_without_fetching() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let mut m = t.eng.subs().remove(0);
        m.url = "http://127.0.0.1:1/sub".into();
        t.store.save_sub(&m, None).unwrap();
        let edit = SubEdit {
            name: " 新名字 ".into(),
            url: None,
            kind: "mihomo".into(),
            ua: Some("  ".into()),
            interval: Some(0),
        };
        t.eng.edit_sub(&id, edit).unwrap();
        let got = t.eng.subs().remove(0);
        assert_eq!(
            (got.name.as_str(), got.ua, got.interval_set, got.url),
            ("新名字", None, Some(0), m.url)
        );
        // 名称留空 = 不改
        let edit = SubEdit {
            name: "".into(),
            url: Some("".into()),
            kind: "mihomo".into(),
            ua: None,
            interval: None,
        };
        t.eng.edit_sub(&id, edit).unwrap();
        assert_eq!(t.eng.subs()[0].name, "新名字");
    }

    #[test]
    fn edit_url_applies_or_changes_nothing() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let edit = |url: &str, kind: &str| SubEdit {
            name: "y".into(),
            url: Some(url.into()),
            kind: kind.into(),
            ua: None,
            interval: None,
        };
        let snapshot = || {
            let m = t.eng.subs().remove(0);
            (m.name, m.url, m.kind, t.store.read_body(&id).unwrap())
        };
        let before = snapshot();
        // 连不上、类型不对、内核自检不过：什么都不改
        let (broken, _) =
            serve("proxies: []\nproxy-groups:\n  - {name: P, type: select, proxies: [nope]}\n");
        for e in [
            edit("http://127.0.0.1:1/x", "mihomo"),
            edit(&url, "singbox"),
            edit(&broken, "mihomo"),
            edit(&url, "v2ray"),
        ] {
            assert!(t.eng.edit_sub(&id, e).is_err());
            assert_eq!(snapshot(), before);
            assert_eq!(t.eng.subs()[0].error, None, "编辑失败不算更新失败");
            assert!(t.eng.status().running);
        }
        let (url2, _) = serve(&GOOD.replace("PROXY", "NEWGROUP"));
        t.eng.edit_sub(&id, edit(&url2, "mihomo")).unwrap();
        assert_eq!(snapshot().1, url2);
        let g = t.eng.inner.lock().unwrap();
        let proxies = g.kernel.as_ref().unwrap().api.proxies().unwrap();
        assert!(
            proxies["proxies"].get("NEWGROUP").is_some(),
            "应已应用到内核"
        );
    }

    #[test]
    fn first_sub_activates_and_runs() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("机场", &url, "mihomo", None).unwrap().id();
        let s = t.eng.status();
        assert!(s.running, "{:?}", s.error);
        assert_eq!(s.active, Some(id));
        assert_eq!(s.relay, None);
        assert_eq!(t.eng.subs()[0].name, "机场");
    }

    #[test]
    fn wrong_type_does_not_overwrite() {
        let Some(t) = t() else { return };
        let (url, body) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        *body.lock().unwrap() = "{\"outbounds\":[]}".into();
        assert!(t.eng.update_sub(&id).unwrap_err().contains("换订阅类型"));
        assert_eq!(t.store.read_body(&id).unwrap(), GOOD);
        assert!(
            t.eng
                .add_sub("y", &format!("{url}?y"), "mihomo", None)
                .is_err(),
            "类型不对时不应保存新订阅"
        );
        assert_eq!(t.eng.subs().len(), 1);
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
    fn update_failure_restores_old_body() {
        let Some(t) = t() else { return };
        let (url, body) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        // 合法 Clash 但内核自检不过：策略组引用了不存在的节点
        *body.lock().unwrap() =
            "proxies: []\nproxy-groups:\n  - {name: P, type: select, proxies: [nope]}\n".into();
        let e = t.eng.update_sub(&id).unwrap_err();
        let kept = "更新的内容有错，仍在用原来的。原因：mihomo 配置自检失败：";
        assert!(e.starts_with(kept), "{e}");
        assert_eq!(t.store.read_body(&id).unwrap(), GOOD);
        let st = t.eng.status();
        assert!(st.running && st.bad_config);
        assert_eq!(t.eng.subs()[0].error, Some(e.clone()));

        // 记下来的错误跟着换语言，内核的原文不动
        let log = e.strip_prefix(kept).unwrap();
        assert!(log.contains("nope"), "{log}");
        let checked = format!("mihomo config check failed: {log}");
        let en = |s: &str| crate::i18n::translate(s, true);
        assert_eq!(en(&st.error.unwrap()), checked);
        let kept = "The update has an error; still using the old one. Reason: ";
        assert_eq!(en(&e), format!("{kept}{checked}"));
        assert_eq!(crate::i18n::translate(&en(&e), false), e);

        // 拉取失败的本来就说得清；重试（再“启用”一次当前的）不是没切换
        *body.lock().unwrap() = "<html>".into();
        let e = t.eng.update_sub(&id).unwrap_err();
        assert!(!e.contains("仍在用"), "{e}");
        let m = t.eng.subs().remove(0);
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        let e = t.eng.activate(&id).unwrap_err();
        assert!(e.starts_with("新的配置有错，仍在用原来的。原因："), "{e}");
    }

    /// 没换上、原来的也没起来：什么都没在用，不能说“仍在用原来的”
    #[test]
    fn a_failed_update_with_nothing_running_says_only_why() {
        let Some(t) = t() else { return };
        let (url, body) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        kill9(mihomo_pid(&t.eng));
        std::fs::remove_file(t.store.mihomo_dir().join("good.yaml")).unwrap();
        *body.lock().unwrap() =
            "proxies: []\nproxy-groups:\n  - {name: P, type: select, proxies: [nope]}\n".into();
        let e = t.eng.update_sub(&id).unwrap_err();
        assert!(e.starts_with("mihomo 配置自检失败："), "{e}");
        assert!(!t.eng.status().running);
    }

    /// 每一处记下来的错误都按现在的语言说（测试里一直是中文）；存在订阅文件里的不改
    #[test]
    fn recorded_errors_follow_the_language() {
        let (_d, store, eng) = idle();
        let zh = tr!("记下来的错误", "a recorded error");
        let old = || Some("a recorded error".to_string());
        {
            let mut g = eng.g();
            g.error = old().map(Into::into);
            g.proxy_error = old();
            g.script_error = Some(("script".into(), old().unwrap()));
            g.override_error = old();
            g.sub_override_error = old();
            let mut c = eng.chores();
            c.backup_error = old();
            c.webdav_error = old();
            c.upgrade_error = old();
        }
        eng.set_hotkey_errors([("tun".into(), old().unwrap())].into());
        eng.import_slot().link = Some(Err(old().unwrap()));
        eng.set_path(Flavor::Mihomo, Err(old().unwrap()));
        store.ensure_script("script").unwrap();
        let meta = serde_json::json!({"id": "a", "name": "x", "url": "x", "error": old()});
        let meta = serde_json::from_value(meta).unwrap();
        store.save_sub(&meta, None).unwrap();

        let st = eng.status();
        for (what, said) in [
            ("内核", st.error),
            ("系统代理", st.proxy_error),
            ("脚本", st.scripts[0].error.clone()),
            ("全局覆写", st.override_error),
            ("订阅覆写", st.sub_override_error),
            ("备份", st.backup_error),
            ("WebDAV", st.webdav_error),
            ("升级", st.upgrade_error),
            ("热键", st.hotkey_errors.get("tun").cloned()),
            ("链接", st.import.unwrap().error),
            ("找不到内核", Some(eng.about().remove(0).path)),
            ("订阅", eng.subs().remove(0).error),
        ] {
            assert_eq!(said.as_deref(), Some(zh), "{what}");
        }
        assert_eq!(store.list_subs()[0].error, old());
    }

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

    /// 经混合端口开一条 TCP、一条 UDP，都挂着。返回的东西丢掉连接就断
    fn hold_both(mixed: u16, to: u16) -> (TcpStream, TcpStream, UdpSocket) {
        assert!(crate::kernel::wait_port(mixed));
        let open = |cmd: u8| {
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
        };
        let (tcp, _) = open(1);
        let (assoc, port) = open(3);
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let [hi, lo] = to.to_be_bytes();
        let packet = [0, 0, 0, 1, 127, 0, 0, 1, hi, lo, b'x'];
        udp.send_to(&packet, ("127.0.0.1", port)).unwrap();
        (tcp, assoc, udp)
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

    /// 规则写进当前订阅的覆写、马上生效，那条连接断开重连；不成就当没点过
    #[test]
    fn add_rule_applies_and_closes_the_connection() {
        use std::io::{Read, Write};
        let Some(t) = t() else { return };
        let web = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = web.local_addr().unwrap().port();
        std::thread::spawn(move || web.incoming().collect::<Vec<_>>());
        let (url, _) = serve(
            "dns: {enable: true, enhanced-mode: fake-ip, fake-ip-range: 10.9.0.1/16, nameserver: [127.0.0.1]}\n\
             proxies:\n  - {name: a, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a]}\n\
             \x20 - {name: OTHER, type: select, proxies: [a]}\nrules: ['MATCH,PROXY']\n",
        );
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let mixed = t.store.load_settings().mixed_port;
        assert!(crate::kernel::wait_port(mixed));
        let api = t.eng.g().kernel.as_ref().unwrap().api.clone();
        let list = || {
            let v = api.connections().unwrap();
            let conns = v["connections"].as_array().cloned().unwrap_or_default();
            let text = |v: &serde_json::Value| v.as_str().unwrap().to_string();
            conns
                .iter()
                .map(|c| (text(&c["id"]), text(&c["chains"][1])))
                .collect::<Vec<_>>()
        };
        let mut held = vec![];
        let mut open = || {
            let before = list();
            let mut c = std::net::TcpStream::connect(("127.0.0.1", mixed)).unwrap();
            write!(c, "CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").unwrap();
            assert!(c.read(&mut [0; 256]).unwrap() > 0);
            held.push(c);
            let new = (0..100).find_map(|_| {
                std::thread::sleep(Duration::from_millis(20));
                list().into_iter().find(|c| !before.contains(c))
            });
            new.expect("连接没建起来")
        };
        let (one, group) = open();
        let (two, _) = open();
        assert_eq!(group, "PROXY");

        let rule = |value: &str, target: &str| NewRule {
            sub: id.clone(),
            kind: Match::Ip,
            value: value.into(),
            target: target.into(),
            conn: Some(one.clone()),
        };
        let file = || t.store.read_override(Some(&id)).unwrap();
        // 去向不存在，内核自检不过：不留文件、不留错误，也不会 2 秒后又来一次
        let e = t.eng.add_rule(&rule("127.0.0.1", "没有")).unwrap_err();
        assert!(e.contains("没有"), "{e}");
        assert_eq!((file(), t.eng.status().error), (None, None));
        assert!(!t.eng.poll_custom());
        // 自定义网段里的 fake-ip
        assert!(t.eng.add_rule(&rule("10.9.3.4", "OTHER")).is_err());
        let gone = NewRule {
            sub: "zz".into(),
            ..rule("127.0.0.1", "OTHER")
        };
        assert!(t.eng.add_rule(&gone).is_err());
        assert_eq!((file(), list().len()), (None, 2));

        t.eng.add_rule(&rule("127.0.0.1", "OTHER")).unwrap();
        assert_eq!(rules_of(&t.eng), ["127.0.0.1/32>OTHER", ">PROXY"]);
        assert!(!t.eng.poll_custom(), "已经应用过了");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = t.store.override_path(Some(&id)).metadata().unwrap();
            assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        }
        let ids: Vec<String> = list().into_iter().map(|c| c.0).collect();
        assert_eq!(ids, [two], "只断开点的那条");
        assert_eq!(open().1, "OTHER");

        // 手写的内容不能丢；换不成时原样放回
        let mine = file().unwrap() + "# 我的注释\n";
        t.store.write_override(Some(&id), Some(&mine)).unwrap();
        t.eng.poll_custom();
        assert!(t.eng.add_rule(&rule("127.0.0.1", "没有")).is_err());
        assert_eq!(file().unwrap(), mine);
        // 连接早就没了不算错
        t.eng.add_rule(&rule("127.0.0.1", "DIRECT")).unwrap();
        assert_eq!(file().unwrap(), mine.replace("OTHER", "DIRECT"));

        // 覆写本来就坏着：说原来的错，原来的提示也要留着
        t.store
            .write_override(Some(&id), Some("nonsense: 1"))
            .unwrap();
        t.eng.poll_custom();
        assert!(t.eng.add_rule(&rule("127.0.0.1", "OTHER")).is_err());
        assert_eq!(file().unwrap(), "nonsense: 1");
        t.store.write_override(Some(&id), None).unwrap();
        t.store.write_override(None, Some("nonsense: 1")).unwrap();
        t.eng.poll_custom();
        assert!(t.eng.add_rule(&rule("127.0.0.1", "OTHER")).is_err());
        assert_eq!(file(), None);
        let st = t.eng.status();
        assert!(st.error.is_some() && st.override_error.is_some());
        assert!(!t.eng.poll_custom());
    }

    /// 给当前订阅加一条域名规则
    fn add_domain(t: &T, sub: &str, value: &str, target: &str) -> Result<(), String> {
        t.eng.add_rule(&NewRule {
            sub: sub.into(),
            kind: Match::Domain,
            value: value.into(),
            target: target.into(),
            conn: None,
        })
    }

    /// 撤销：文件回到加之前，一字不差，内核里的规则也跟着回去；只能撤销最近一次
    #[test]
    fn undo_puts_the_override_back() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let file = || t.store.read_override(Some(&id)).unwrap();
        let (a, b) = ("DOMAIN,a.example,PROXY", "DOMAIN,b.example,PROXY");
        assert!(t.eng.undo_rule(a).is_err(), "还没加过");
        let mine = "# 我的\r\nprepend-rules: # c\r\n    - 'DOMAIN,b.example,DIRECT'  # 记一笔\r\n\r\n    - DOMAIN,a.example,DIRECT";
        for (what, before, added, undone) in [
            (
                "原来没有文件",
                None,
                &["a.example>PROXY", ">PROXY"][..],
                &[">PROXY"][..],
            ),
            (
                "换掉了旧去向",
                Some(mine),
                &["a.example>PROXY", "b.example>DIRECT", ">PROXY"],
                &["b.example>DIRECT", "a.example>DIRECT", ">PROXY"],
            ),
        ] {
            t.store.write_override(Some(&id), before).unwrap();
            t.eng.poll_custom();
            add_domain(&t, &id, "a.example", "PROXY").unwrap();
            assert_eq!(rules_of(&t.eng), added, "{what}");
            t.eng.undo_rule(a).unwrap();
            assert_eq!(file().as_deref(), before, "{what}");
            assert_eq!(rules_of(&t.eng), undone, "{what}");
            assert!(!t.eng.poll_custom(), "{what}：已经应用过了");
            assert!(t.eng.undo_rule(a).is_err(), "{what}：撤销过了");
            assert_eq!(file().as_deref(), before, "{what}");
        }

        // 又加了一条：只撤销后一条，要撤的是前一条就不动
        t.store.write_override(Some(&id), None).unwrap();
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        let one = file();
        add_domain(&t, &id, "b.example", "PROXY").unwrap();
        let two = file();
        let e = t.eng.undo_rule(a).unwrap_err();
        assert!(e.contains("后来又改过"), "{e}");
        assert_eq!(file(), two);
        t.eng.undo_rule(b).unwrap();
        assert_eq!(file(), one);
        assert!(t.eng.undo_rule(b).is_err());
        assert_eq!(file(), one);

        // 没加成的不算“最近一次”；再加一遍已经在最前面的，什么都没变，撤销的还是加上它的那次
        t.store.write_override(Some(&id), None).unwrap();
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        let e = add_domain(&t, &id, "b.example", "没有").unwrap_err();
        assert!(e.starts_with("新的配置有错，仍在用原来的。原因："), "{e}");
        assert_eq!(t.eng.status().error, None);
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        t.eng.undo_rule(a).unwrap();
        assert_eq!(file(), None);
    }

    /// 加完之后文件又被改过、订阅换了：不能撤销，文件不动
    #[test]
    fn undo_refuses_what_has_changed_since() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let file = || t.store.read_override(Some(&id)).unwrap();
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        let added = file().unwrap();
        let line = "DOMAIN,a.example,PROXY";
        for edited in [Some(added.clone() + "# 又写了点\n"), None] {
            t.store
                .write_override(Some(&id), edited.as_deref())
                .unwrap();
            let e = t.eng.undo_rule(line).unwrap_err();
            assert!(e.contains("后来又改过"), "{e}");
            assert_eq!(file(), edited);
        }

        t.store.write_override(Some(&id), Some(&added)).unwrap();
        let (url, _) = serve(GOOD);
        let other = t.eng.add_sub("y", &url, "mihomo", None).unwrap().id();
        t.eng.activate(&other).unwrap();
        for (what, r) in [
            ("撤销", t.eng.undo_rule(line)),
            ("删除", t.eng.remove_rule(&id, line)),
        ] {
            let e = r.unwrap_err();
            assert!(e.contains("订阅已经换了"), "{what}：{e}");
        }
        assert_eq!(file().as_ref(), Some(&added));
        assert_eq!(t.eng.rule_book().own, [""; 0], "是另一份的");
        t.eng.activate(&id).unwrap();
        assert_eq!(t.eng.rule_book().own, [line]);
    }

    /// 停用的规则不进配置，换订阅内容、重启都还记着；兜底的不能停，停了流量会直连
    #[test]
    fn a_rule_can_be_turned_off() {
        let Some(t) = t() else { return };
        let with = |rules: &str| GOOD.replace("rules:\n", &format!("rules:\n{rules}"));
        let more = "  - DOMAIN,a.example,DIRECT\n  - 'DOMAIN-SUFFIX, b.example, a'\n";
        let (url, body) = serve(&with(more));
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let off = || t.eng.rule_book().off;
        let is_off = |line: &str, at| {
            let line = line.into();
            vec![RuleOff { line, at }]
        };
        let lines = t.eng.rule_book().lines;
        let b_line = "DOMAIN-SUFFIX, b.example, a";
        assert_eq!(lines, ["DOMAIN,a.example,DIRECT", b_line, "MATCH,PROXY"]);

        t.eng.set_rule(&id, b_line, false, 1).unwrap();
        assert_eq!(rules_of(&t.eng), ["a.example>DIRECT", ">PROXY"]);
        assert_eq!(off(), is_off(b_line, 1));
        // 又关一次：什么都不变
        t.eng.set_rule(&id, b_line, false, 0).unwrap();
        assert_eq!(off(), is_off(b_line, 1));

        for line in ["MATCH,PROXY", " match , PROXY", &config::relay_rule()] {
            let e = t.eng.set_rule(&id, line, false, 2).unwrap_err();
            assert!(e.contains("不能停用"), "{line}：{e}");
        }
        // 没有 `MATCH` 的，不知道哪条在兜底：都不给停用
        let bare = GOOD.replace("MATCH,PROXY", "NETWORK,TCP,PROXY");
        let old = std::mem::replace(&mut *body.lock().unwrap(), bare);
        t.eng.update_sub(&id).unwrap();
        let e = t.eng.set_rule(&id, "NETWORK,TCP,PROXY", false, 0);
        assert!(e.as_ref().unwrap_err().contains("MATCH"), "{e:?}");
        assert_eq!(off(), is_off(b_line, 1));
        *body.lock().unwrap() = old;
        t.eng.update_sub(&id).unwrap();

        let e = t.eng.set_rule("zz", b_line, true, 0).unwrap_err();
        assert!(e.contains("订阅已经换了"), "{e}");
        // 设置文件被手改出来的也不算数
        let mut m = t.store.list_subs().remove(0);
        m.rules_off.push(RuleOff {
            line: "MATCH,PROXY".into(),
            at: 0,
        });
        t.store.save_sub(&m, None).unwrap();
        t.eng.apply().unwrap();
        assert_eq!(rules_of(&t.eng), ["a.example>DIRECT", ">PROXY"]);
        m.rules_off.pop();
        t.store.save_sub(&m, None).unwrap();

        // 订阅更新，那条的策略组没了：停用着就不碍事，打开不成就还是关着，不留错误
        *body.lock().unwrap() = with("  - 'DOMAIN-SUFFIX, b.example, 没有'\n");
        t.eng.update_sub(&id).unwrap_err();
        let gone = "DOMAIN-SUFFIX, b.example, 没有";
        m.rules_off = is_off(gone, 1);
        t.store.save_sub(&m, None).unwrap();
        t.eng.update_sub(&id).unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        assert_eq!(off(), is_off(gone, 1), "更新订阅不丢");
        let e = t.eng.set_rule(&id, gone, true, 0).unwrap_err();
        assert!(e.contains("没有"), "{e}");
        assert_eq!((off(), t.eng.status().error), (is_off(gone, 1), None));
        assert_eq!(rules_of(&t.eng), [">PROXY"]);

        *body.lock().unwrap() = with(more);
        t.eng.update_sub(&id).unwrap();
        t.eng.set_rule(&id, gone, true, 0).unwrap();
        assert_eq!(off(), []);
        let all = ["a.example>DIRECT", "b.example>a", ">PROXY"];
        assert_eq!(rules_of(&t.eng), all);
    }

    /// 加一条和停用的一样的，就是要它生效；撤销、删除都不留下对不上的停用记录
    #[test]
    fn adding_a_rule_turns_it_back_on() {
        let Some(t) = t() else { return };
        let line = "DOMAIN,a.example,DIRECT";
        let body = GOOD.replace("rules:\n", "rules:\n  - 'DOMAIN, a.example, DIRECT'\n");
        let (url, _) = serve(&body);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let off = || t.eng.rule_book().off.len();
        t.eng
            .set_rule(&id, "DOMAIN, a.example, DIRECT", false, 0)
            .unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        add_domain(&t, &id, "a.example", "DIRECT").unwrap();
        let both = ["a.example>DIRECT", "a.example>DIRECT", ">PROXY"];
        assert_eq!(
            (rules_of(&t.eng), off()),
            (both.map(String::from).into(), 0)
        );
        t.eng.undo_rule(line).unwrap();
        assert_eq!((rules_of(&t.eng), off()), (vec![">PROXY".into()], 1));

        // 自己加的停用了，再删掉
        t.eng
            .set_rule(&id, "DOMAIN, a.example, DIRECT", true, 0)
            .unwrap();
        add_domain(&t, &id, "b.example", "DIRECT").unwrap();
        let line = "DOMAIN,b.example,DIRECT";
        t.eng.set_rule(&id, line, false, 0).unwrap();
        assert_eq!((t.eng.rule_book().own, off()), (vec![line.into()], 1));
        // 已经在覆写里、只是停用着：再加一次也要生效
        add_domain(&t, &id, "b.example", "DIRECT").unwrap();
        assert_eq!((rules_of(&t.eng).len(), off()), (3, 0));
        t.eng.set_rule(&id, line, false, 0).unwrap();
        t.eng.remove_rule(&id, line).unwrap();
        assert_eq!((t.eng.rule_book().own.len(), off()), (0, 0));
    }

    /// 正在应用别的东西（拿着引擎锁）时，规则页也读得到自己加的规则
    #[test]
    fn own_rules_do_not_wait_for_the_engine() {
        let (_d, eng) = bare(ServiceCfg::noop("/nonexistent/cantabox-test.sock".into()));
        let m = serde_json::json!({"id": "a1", "name": "n", "url": "https://h.example/"});
        let m = serde_json::from_value(m).unwrap();
        eng.store.save_sub(&m, Some("proxies: []")).unwrap();
        let mut s = eng.store.load_settings();
        s.active = Some("a1".into());
        eng.store.save_settings(&s).unwrap();
        let text = "prepend-rules:\n  - DOMAIN,a.example,DIRECT\n";
        eng.store.write_override(Some("a1"), Some(text)).unwrap();
        let _busy = eng.inner.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let e = eng.clone();
        std::thread::spawn(move || tx.send(e.rule_book()));
        let got = rx.recv_timeout(Duration::from_secs(10));
        assert_eq!(got.expect("在等锁").own, ["DOMAIN,a.example,DIRECT"]);
    }

    /// 删自己加的规则：只少那一行，马上生效；不成就当没点过
    #[test]
    fn remove_rule_applies_or_leaves_no_trace() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let file = || t.store.read_override(Some(&id)).unwrap().unwrap();
        let mine = "# 我的\nprepend-rules:\n  - DOMAIN,a.example,DIRECT # 甲\n  - DOMAIN,b.example,DIRECT # 乙\n";
        t.store.write_override(Some(&id), Some(mine)).unwrap();
        t.eng.poll_custom();
        let line = "DOMAIN,a.example,DIRECT";
        assert_eq!(t.eng.rule_book().own, [line, "DOMAIN,b.example,DIRECT"]);

        // 不是已经有的那条，删不了，更写不进别的
        for line in ["MATCH,PROXY", "DOMAIN,a.example,DIRECT\n  - MATCH,DIRECT"] {
            let e = t.eng.remove_rule(&id, line).unwrap_err();
            assert!(e.contains("没有这条规则"), "{e}");
            assert_eq!(file(), mine);
        }

        // 全局覆写刚改坏，还没轮到看：应用不成。文件放回去，错误照原来的样子，过会儿照样发现它坏了
        t.store.write_override(None, Some("nonsense: 1")).unwrap();
        assert!(t.eng.remove_rule(&id, line).is_err());
        assert_eq!(file(), mine);
        let st = t.eng.status();
        assert_eq!((st.error, st.override_error), (None, None));
        assert!(t.eng.poll_custom());
        assert!(t.eng.status().override_error.is_some());
        t.store.write_override(None, None).unwrap();
        t.eng.poll_custom();

        t.eng.remove_rule(&id, line).unwrap();
        let left = mine.replace("  - DOMAIN,a.example,DIRECT # 甲\n", "");
        assert_eq!(file(), left);
        assert_eq!(rules_of(&t.eng), ["b.example>DIRECT", ">PROXY"]);
        assert!(!t.eng.poll_custom(), "已经应用过了");
        // 删空
        t.eng.remove_rule(&id, "DOMAIN,b.example,DIRECT").unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        assert_eq!(file(), "# 我的\nprepend-rules:\n");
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

    /// 托盘节点菜单的数据：只有能手动选的组，内核没起就没有
    #[test]
    fn groups_lists_manual_groups_only() {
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
        assert_eq!(now("AUTO"), None);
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

    #[test]
    fn adopts_running_kernel_after_tray_killed() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let pid = t.eng.inner.lock().unwrap().kernel.as_ref().unwrap().pid();
        // 模拟托盘被杀：Engine 不会有机会清理
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        e2.start().unwrap();
        assert_eq!(e2.inner.lock().unwrap().kernel.as_ref().unwrap().pid(), pid);
        assert!(e2.status().running);
    }

    #[test]
    fn tick_restarts_dead_kernel() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let pid = t.eng.inner.lock().unwrap().kernel.as_ref().unwrap().pid();
        kill9(pid);
        t.eng.tick();
        assert!(t.eng.status().running);
        assert_ne!(
            t.eng.inner.lock().unwrap().kernel.as_ref().unwrap().pid(),
            pid
        );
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

    const SB: &str = r#"{"outbounds":[
        {"type":"selector","tag":"PROXY","outbounds":["a","b"]},
        {"type":"direct","tag":"a"},{"type":"direct","tag":"b"}],
        "route":{"final":"PROXY"}}"#;

    fn main_of(e: &Engine) -> (u32, Flavor) {
        let g = e.inner.lock().unwrap();
        let k = g.kernel.as_ref().unwrap();
        (k.pid(), k.flavor)
    }

    fn port_open(t: &T) -> bool {
        crate::kernel::wait_port(t.store.load_settings().mixed_port)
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

    /// check 通过但启动失败（规则集下载不到）：换回上一份
    fn sb_unstartable() -> String {
        SB.replace(
            r#""route":{"#,
            r#""route":{"rule_set":[{"type":"remote","tag":"r","format":"binary","url":"http://127.0.0.1:1/r.srs"}],"rules":[{"rule_set":"r","outbound":"a"}],"#,
        )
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

    #[test]
    fn singbox_adopted_after_tray_killed_and_restarted_when_dead() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SB);
        t.eng.add_sub("x", &url, "singbox", None).unwrap();
        let (pid, _) = main_of(&t.eng);
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        e2.start().unwrap();
        assert_eq!(main_of(&e2), (pid, Flavor::SingBox));
        kill9(pid);
        t.eng.tick();
        assert!(t.eng.status().running);
        assert_ne!(main_of(&t.eng).0, pid);
        assert_eq!(main_of(&t.eng).1, Flavor::SingBox);
    }

    // ---- TUN：内核按配置内容放在服务或用户位置（3a 设计 §4.3）----

    /// 测试中途失败也不留下服务里的孤儿内核
    #[cfg(unix)]
    struct StopSvc(PathBuf);
    #[cfg(unix)]
    impl Drop for StopSvc {
        fn drop(&mut self) {
            let _ = service::call(&self.0, &service::Req::Stop);
        }
    }

    /// 引擎指向临时 TUN 服务（普通用户身份、`no_tun`）。字段按声明顺序析构：
    /// 先 `T` 的 shutdown，再兜底 Stop，最后删服务目录
    #[cfg(unix)]
    struct TS {
        t: T,
        socket: PathBuf,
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
    struct Down(Arc<Engine>);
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
    fn svc_engine(t: &T, socket: &Path) -> Arc<Engine> {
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
    fn t_svc() -> Option<TS> {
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

    fn tun_setting(t: &T, on: bool) {
        let mut s = t.store.load_settings();
        s.tun = on;
        t.store.save_settings(&s).unwrap();
    }

    /// 服务报告的（在跑与否，pid）
    #[cfg(unix)]
    fn svc_status(socket: &Path) -> (bool, u32) {
        match service::call(socket, &service::Req::Status).unwrap() {
            service::Resp::Status { running, pid, .. } => (running, pid),
            other => panic!("{other:?}"),
        }
    }

    fn main_in_service(e: &Engine) -> bool {
        e.inner
            .lock()
            .unwrap()
            .kernel
            .as_ref()
            .unwrap()
            .in_service()
    }

    /// 服务里起的内核同样先查端口（`busy_mixed_port_is_an_error_for_both_kernels` 只走用户态）
    #[cfg(unix)]
    #[test]
    fn busy_mixed_port_is_an_error_in_the_service() {
        let Some(t) = t_svc() else { return };
        tun_setting(&t, true);
        let port = t.store.load_settings().mixed_port;
        let busy = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let (url, _) = serve(GOOD);
        let e = t.eng.add_sub("x", &url, "mihomo", None).unwrap_err();
        assert!(e.contains("占用"), "{e}");
        assert!(!svc_status(&t.socket).0);
        drop(busy);
        let id = t.store.list_subs().remove(0).id;
        t.eng.activate(&id).unwrap();
        assert!(main_in_service(&t.eng));
    }

    #[cfg(unix)]
    #[test]
    fn tun_kernel_runs_in_service_and_toggle_moves_it() {
        let Some(t) = t_svc() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let user_pid = mihomo_pid(&t.eng);
        assert!(!main_in_service(&t.eng));
        tun_setting(&t, true);
        t.eng.apply().unwrap();
        assert!(main_in_service(&t.eng));
        assert_eq!(svc_status(&t.socket), (true, mihomo_pid(&t.eng)));
        assert!(!pid_alive(user_pid), "位置变了要停旧起新");
        assert!(t.store.load_run().unwrap().service, "接管时要知道经服务停");
        tun_setting(&t, false);
        t.eng.apply().unwrap();
        assert!(!main_in_service(&t.eng));
        assert!(!svc_status(&t.socket).0, "服务里的内核应已停");
        assert!(port_open(&t));
        assert!(!t.store.load_run().unwrap().service);
    }

    #[cfg(unix)]
    #[test]
    fn reload_in_service_keeps_pid() {
        let Some(t) = t_svc() else { return };
        tun_setting(&t, true);
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let pid = mihomo_pid(&t.eng);
        assert!(main_in_service(&t.eng));
        assert_eq!(now_of(&t, "PROXY"), "a");
        let meta = t.eng.subs().into_iter().find(|m| m.id == id).unwrap();
        t.store.save_sub(&meta, Some(GOOD_BA)).unwrap();
        t.eng.apply().unwrap();
        assert_eq!(mihomo_pid(&t.eng), pid, "同一位置只重载，不重启");
        assert_eq!(now_of(&t, "PROXY"), "b");
    }

    #[cfg(unix)]
    #[test]
    fn adopt_service_kernel_after_tray_killed() {
        let Some(t) = t_svc() else { return };
        tun_setting(&t, true);
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let pid = mihomo_pid(&t.eng);
        // 模拟托盘被杀：旧 Engine 没有机会清理，此后也不能再碰它（它手里的是同一个内核）
        let e2 = Down(svc_engine(&t, &t.socket));
        e2.start().unwrap();
        assert!(main_in_service(&e2));
        assert_eq!(mihomo_pid(&e2), pid);
        e2.shutdown();
        assert!(!svc_status(&t.socket).0, "接管来的内核要经服务停");
    }

    #[cfg(unix)]
    #[test]
    fn orphan_service_kernel_is_stopped_when_run_json_missing() {
        let Some(t) = t_svc() else { return };
        tun_setting(&t, true);
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let api_of = |e: &Engine| e.inner.lock().unwrap().kernel.as_ref().unwrap().api.clone();
        let old = api_of(&t.eng);
        t.store.clear_run();
        let e2 = Down(svc_engine(&t, &t.socket));
        e2.start().unwrap();
        assert!(!old.alive(), "旧 pid 的控制接口不该再应答");
        assert_eq!(svc_status(&t.socket), (true, mihomo_pid(&e2)), "只有一个");
        // TUN 也关了（新内核不经服务，Start 不会顺手替掉旧的）：孤儿只能靠启动时的清理
        let old = api_of(&e2);
        t.store.clear_run();
        tun_setting(&t, false);
        let e3 = Down(svc_engine(&t, &t.socket));
        e3.start().unwrap();
        assert!(!old.alive());
        assert!(!svc_status(&t.socket).0, "服务里不该再有内核");
        assert!(!main_in_service(&e3));
    }

    /// 应用升级后服务算过期，但里面的孤儿内核还是要停（6c 设计 §2）
    #[cfg(unix)]
    #[test]
    fn orphan_kernel_in_outdated_service_is_stopped() {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("s.sock");
        let seen = service::testing::fake(&socket, "0.0.0");
        let (_d, eng) = bare(ServiceCfg::noop(socket));
        eng.start().unwrap();
        assert!(seen.lock().unwrap().contains(&"Stop"), "{seen:?}");
    }

    /// 托盘在开关 TUN 的半路被杀（设置已存、内核还没换）：重启时不能接管位置不对的内核就算完，
    /// 要停掉它按设置重起（3a 设计 §4.3 失败规则：开着 TUN 不能跑非 TUN 内核）
    #[cfg(unix)]
    #[test]
    fn misplaced_kernel_is_not_adopted() {
        let Some(t) = t_svc() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        // 旧内核是本测试进程的子进程，被 e2 停掉后在回收前仍是僵尸，kill -0 判断不了；看控制接口
        let old = t
            .eng
            .inner
            .lock()
            .unwrap()
            .kernel
            .as_ref()
            .unwrap()
            .api
            .clone();
        tun_setting(&t, true);
        let e2 = Down(svc_engine(&t, &t.socket));
        e2.start().unwrap();
        assert!(main_in_service(&e2));
        assert!(!old.alive(), "位置不对的旧内核应已停");
        assert_eq!(svc_status(&t.socket), (true, mihomo_pid(&e2)));
        // 反过来：服务里的内核，设置已关 TUN
        tun_setting(&t, false);
        let e3 = Down(svc_engine(&t, &t.socket));
        e3.start().unwrap();
        assert!(!main_in_service(&e3));
        assert!(!svc_status(&t.socket).0);
        assert!(port_open(&t));
    }

    #[test]
    fn service_down_with_tun_does_not_fall_back() {
        // 套接字指向不存在的文件
        let Some(t) = t() else { return };
        let mut s = t.store.load_settings();
        s.system_proxy = true;
        t.store.save_settings(&s).unwrap();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert!(port_open(&t), "先在用户位置跑，留下一份非 TUN 的好配置");
        tun_setting(&t, true);
        let e = t.eng.apply().unwrap_err();
        assert!(e.contains("TUN 服务"), "{e}");
        assert!(!t.eng.status().running);
        assert!(!port_open(&t), "不能退回用户位置的内核");
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn tick_restarts_service_kernel() {
        let Some(t) = t_svc() else { return };
        tun_setting(&t, true);
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let pid = mihomo_pid(&t.eng);
        kill9(pid); // 测试里的服务是普通用户身份，杀得掉它的内核
        t.eng.tick();
        assert!(main_in_service(&t.eng));
        assert_ne!(mihomo_pid(&t.eng), pid);
        assert!(
            t.eng
                .inner
                .lock()
                .unwrap()
                .kernel
                .as_ref()
                .unwrap()
                .api
                .alive()
        );
        assert_eq!(svc_status(&t.socket), (true, mihomo_pid(&t.eng)));
    }

    /// 看护也核对位置：内核在跑但位置与设置不符（如卸载前关 TUN 的应用在动手前就失败，旧 TUN 内核还在服务里；
    /// 或开关失败改回设置时，在跑的内核其实已在新位置），一个 tick 内按设置停旧起新
    #[cfg(unix)]
    #[test]
    fn tick_moves_misplaced_kernel() {
        let Some(t) = t_svc() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert!(!main_in_service(&t.eng));
        tun_setting(&t, true);
        t.eng.tick();
        assert!(main_in_service(&t.eng), "开着 TUN 不能留在用户位置");
        assert_eq!(svc_status(&t.socket), (true, mihomo_pid(&t.eng)));
        // 反过来：服务里的内核，设置已关 TUN
        tun_setting(&t, false);
        t.eng.tick();
        assert!(!main_in_service(&t.eng));
        assert!(!svc_status(&t.socket).0, "服务里的内核应已停");
        assert!(port_open(&t));
    }

    /// 兼容模式开 TUN：主内核进服务，中转仍由我们以用户身份起（3a 报告实测不回环），
    /// 旧中转随旧内核一起停
    #[cfg(unix)]
    #[test]
    fn tun_with_relay_keeps_relay_in_user_space() {
        let Some(t) = t_svc() else { return };
        if test_singbox().is_none() {
            return;
        }
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let old_relay = relay_pid(&t).unwrap();
        tun_setting(&t, true);
        t.eng.apply().unwrap();
        assert!(main_in_service(&t.eng));
        let relay_in_service =
            |e: &Engine| e.inner.lock().unwrap().relay.as_ref().unwrap().in_service();
        assert!(!relay_in_service(&t.eng));
        assert!(!pid_alive(old_relay), "旧中转应随旧内核停掉");
        let (port, pw) = relay_creds(&t);
        assert!(socks_auth(port, "n0", &pw));
        assert_eq!(t.eng.status().compat.as_deref(), Some("naive ×1"));
    }

    /// 开 TUN 在动任何东西之前就失败（这里：要换新中转却找不到 sing-box）：旧 mihomo 与它的中转原样继续，
    /// 不能只剩一个指向空端口的 mihomo
    #[test]
    fn failed_tun_toggle_keeps_old_pair() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (mh, sb) = (mihomo_pid(&t.eng), relay_pid(&t).unwrap());
        let e2 = Down(engine_with_sb(
            &t.store,
            &t.bin,
            Err("没有 sing-box".into()),
            &t.calls,
        ));
        e2.start().unwrap(); // 接管这一对
        tun_setting(&t, true);
        let e = e2.apply().unwrap_err();
        assert!(e.contains("sing-box"), "{e}");
        assert_eq!(mihomo_pid(&e2), mh);
        assert_eq!(e2.inner.lock().unwrap().relay.as_ref().unwrap().pid(), sb);
        let (port, pw) = relay_creds(&t);
        assert!(socks_auth(port, "n0", &pw), "中转要还在");
    }

    #[cfg(unix)]
    #[test]
    fn restore_good_requires_matching_placement() {
        let Some(t) = t_svc() else { return };
        tun_setting(&t, true);
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
        assert!(config::wants_tun(Flavor::Mihomo, &good));
        let restore_after = |tun| {
            Engine::stop_kernels(&mut t.eng.g());
            tun_setting(&t, tun);
            t.eng.restore_good(&mut t.eng.g());
        };
        // 含 TUN 的好配置，设置不开 TUN：既不能交给用户位置，也不能回到服务里
        restore_after(false);
        assert!(!t.eng.status().running);
        assert!(!svc_status(&t.socket).0);
        // 反过来：非 TUN 的好配置，设置开着 TUN：也不起
        t.eng.apply().unwrap();
        assert!(!main_in_service(&t.eng));
        restore_after(true);
        assert!(!t.eng.status().running);
        assert!(!port_open(&t));
    }

    // ---- set_tun / uninstall_service（3a 设计 §4.3 失败规则、§4.5）----

    fn with_svc(t: &mut T, svc: ServiceCfg) {
        t.eng = engine_at(
            &t.store,
            &t.bin,
            Err("测试里不用 sing-box".into()),
            &t.calls,
            svc,
        );
    }

    /// 不需要内核的引擎：只测设置、服务状态与串行化
    fn bare(svc: ServiceCfg) -> (tempfile::TempDir, Arc<Engine>) {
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

    #[test]
    fn set_tun_install_cancelled_changes_nothing() {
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
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let pid = mihomo_pid(&t.eng);
        assert!(t.eng.status().error.is_none());
        assert_eq!(t.eng.set_tun(true).unwrap_err(), "用户取消", "原样返回");
        assert!(!t.store.load_settings().tun);
        assert_eq!(mihomo_pid(&t.eng), pid);
        // 取消也要报错（设计 §4.5）：状态头靠 Status.error 显示，内核照常在跑
        let st = t.eng.status();
        assert_eq!(st.error.as_deref(), Some("用户取消"));
        assert!(st.running && !st.tun);
        assert_eq!(mihomo_pid(&t.eng), pid);
    }

    /// 装了（空操作）却连不上服务：停过旧内核才失败，设置改回后按非 TUN 的好配置重起，系统代理跟着回来
    #[test]
    fn set_tun_failure_reverts_and_restores_previous() {
        let Some(t) = t() else { return };
        let mut s = t.store.load_settings();
        s.system_proxy = true;
        t.store.save_settings(&s).unwrap();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let e = t.eng.set_tun(true).unwrap_err();
        assert!(e.contains("TUN 服务"), "{e}");
        assert!(!t.store.load_settings().tun);
        let st = t.eng.status();
        assert!(st.running && !st.tun, "{:?}", st.error);
        assert!(!main_in_service(&t.eng));
        assert!(port_open(&t));
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(true));
    }

    /// 开 TUN 在动任何东西之前就失败（要换新中转却找不到 sing-box）：旧的一对还在跑，
    /// 设置必须改回，否则设置是 TUN 而内核在用户位置（`failed_tun_toggle_keeps_old_pair` 是改回之前的样子）
    #[test]
    fn set_tun_early_failure_reverts_setting() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let (mh, sb) = (mihomo_pid(&t.eng), relay_pid(&t).unwrap());
        let e2 = Down(engine_with_sb(
            &t.store,
            &t.bin,
            Err("没有 sing-box".into()),
            &t.calls,
        ));
        e2.start().unwrap(); // 接管这一对
        let e = e2.set_tun(true).unwrap_err();
        assert!(e.contains("sing-box"), "{e}");
        assert!(!t.store.load_settings().tun, "设置要改回");
        assert!(!e2.status().tun);
        assert_eq!(mihomo_pid(&e2), mh);
        assert_eq!(e2.inner.lock().unwrap().relay.as_ref().unwrap().pid(), sb);
        // 设置与位置一致：再应用只重载（沿用中转，用不着 sing-box）
        e2.apply().unwrap();
        assert_eq!(mihomo_pid(&e2), mh);
    }

    /// 0 权限的套接字 = 属于别的用户的服务（`ServiceState::OtherUser`）。root 不受 0000 限制，测不出，返回 None
    #[cfg(unix)]
    fn other_users_socket() -> Option<(tempfile::TempDir, PathBuf, std::os::unix::net::UnixListener)>
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let sd = tempfile::tempdir().unwrap();
        if std::fs::metadata(sd.path()).unwrap().uid() == 0 {
            return None;
        }
        let socket = sd.path().join("s.sock");
        let l = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o000)).unwrap();
        Some((sd, socket, l))
    }

    #[cfg(unix)]
    #[test]
    fn set_tun_other_user_refuses_without_installing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let Some((_sd, socket, _l)) = other_users_socket() else {
            return;
        };
        let (_d, eng) = bare(ServiceCfg {
            socket,
            install: Box::new(move || {
                n2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            uninstall: Box::new(|| Ok(())),
        });
        let e = eng.set_tun(true).unwrap_err();
        assert!(e.contains("其他用户"), "{e}");
        assert_eq!(n.load(Ordering::SeqCst), 0, "不能重装抢走别人的服务");
        let st = eng.status();
        assert!(!st.tun);
        assert!(st.error.is_some_and(|e| e.contains("其他用户")));
    }

    /// 卸载脚本会杀掉服务并删掉目录（连同原系统 DNS 的备份），所以卸之前服务里的内核必须已经正常停掉。
    /// 这里直接让服务起一个引擎不知道的内核，模拟关 TUN 时应用失败留下的那个
    #[cfg(unix)]
    #[test]
    fn uninstall_stops_the_service_kernel_first() {
        let Some((_sd, o)) = service::testing::start() else {
            return;
        };
        let _stop = StopSvc(o.socket.clone());
        let started = service::call(
            &o.socket,
            &Req::Start {
                flavor: "mihomo".into(),
                config: crate::config::build(
                    "proxies: []\nrules: []\n",
                    &Settings {
                        mixed_port: free_port(),
                        tun: true,
                        ..Default::default()
                    },
                    &crate::config::RunParams {
                        controller_port: free_port(),
                        secret: "s".into(),
                        ..Default::default()
                    },
                )
                .unwrap(),
                port: free_port(),
                secret: "s".into(),
                en: false,
            },
        );
        assert!(matches!(started, Ok(Resp::Started { .. })), "{started:?}");
        let running = |socket: &Path| {
            matches!(
                service::call(socket, &Req::Status),
                Ok(Resp::Status { running: true, .. })
            )
        };
        let socket = o.socket.clone();
        let (_d, eng) = bare(ServiceCfg {
            socket: o.socket.clone(),
            install: Box::new(|| Ok(())),
            uninstall: Box::new(move || {
                if running(&socket) {
                    Err("卸载时内核还在跑".into())
                } else {
                    Ok(())
                }
            }),
        });
        eng.uninstall_service().unwrap();
    }

    /// 菜单对别人的服务藏起了卸载项，但窗口 IPC 的 UninstallService 直接到引擎：引擎自己也要拒绝，且什么都不动
    #[cfg(unix)]
    #[test]
    fn uninstall_refuses_other_users_service() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let Some((_sd, socket, _l)) = other_users_socket() else {
            return;
        };
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let (_d, eng) = bare(ServiceCfg {
            socket,
            install: Box::new(|| Ok(())),
            uninstall: Box::new(move || {
                n2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        });
        let mut s = eng.store.load_settings();
        s.tun = true;
        eng.store.save_settings(&s).unwrap();
        let e = eng.uninstall_service().unwrap_err();
        assert!(e.contains("其他用户"), "{e}");
        assert_eq!(n.load(Ordering::SeqCst), 0, "不能卸掉别人的服务");
        assert!(eng.store.load_settings().tun, "设置不动");
        assert!(eng.status().error.is_some_and(|e| e.contains("其他用户")));
    }

    /// 没有激活订阅时，之前记下的错误（如取消授权）也要被后来的成功清掉，否则状态头一直挂着旧错误
    #[test]
    fn later_success_clears_error_without_active_sub() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fail = Arc::new(AtomicBool::new(true));
        let (f1, f2) = (fail.clone(), fail.clone());
        let result = |f: &AtomicBool, e: &str| match f.load(Ordering::SeqCst) {
            true => Err(e.to_string()),
            false => Ok(()),
        };
        let (_d, eng) = bare(ServiceCfg {
            socket: PathBuf::from("/nonexistent/cantabox-test.sock"),
            install: Box::new(move || result(&f1, "用户取消")),
            uninstall: Box::new(move || result(&f2, "用户取消了授权")),
        });
        eng.set_tun(true).unwrap_err();
        assert!(eng.status().error.is_some());
        fail.store(false, Ordering::SeqCst);
        eng.set_tun(true).unwrap();
        assert_eq!(eng.status().error, None, "开关成功要清掉旧错误");
        fail.store(true, Ordering::SeqCst);
        eng.uninstall_service().unwrap_err();
        assert!(eng.status().error.is_some());
        fail.store(false, Ordering::SeqCst);
        eng.uninstall_service().unwrap();
        assert_eq!(eng.status().error, None, "卸载成功要清掉旧错误");
    }

    /// 开发实例和用户正在用的那个共用一台机器的系统代理与 TUN 服务，两样都不能碰。
    /// 真正改系统代理的函数由参数给，这个测试写坏了也改不到本机；安装放最后断言，前面不过就走不到
    #[test]
    fn dev_instance_never_touches_the_machine() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        for dev in [true, false] {
            let calls: Calls = Default::default();
            let seen = calls.clone();
            let read = calls.clone();
            let real = ProxyCtl {
                set: Box::new(move |port, on, _| {
                    seen.lock().unwrap().push((port, on));
                    Ok(())
                }),
                now: Box::new(move |port, guard| {
                    read.lock().unwrap().push((port, guard));
                    None
                }),
            };
            let (proxy, svc) = host(&store, dev, real);
            (proxy.set)(7890, true, &[]).unwrap();
            (proxy.set)(7890, false, &[]).unwrap();
            assert_eq!((proxy.now)(7890, true), None);
            if !dev {
                assert_eq!(calls.lock().unwrap().len(), 3);
                assert_eq!(svc.socket, Path::new(crate::platform::SERVICE_SOCKET));
                continue;
            }
            assert!(calls.lock().unwrap().is_empty());
            assert_ne!(svc.socket, Path::new(crate::platform::SERVICE_SOCKET));
            assert_eq!(service::state(&svc.socket), ServiceState::NotInstalled);
            assert!((svc.install)().is_err() && (svc.uninstall)().is_err());
        }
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

    #[test]
    fn wait_ready_polls_until_ready_or_times_out() {
        let mut n = 0;
        let r = wait_ready(
            || {
                n += 1;
                match n {
                    1 | 2 => ServiceState::NotInstalled,
                    _ => ServiceState::Ready,
                }
            },
            Duration::from_secs(5),
        );
        assert_eq!((r, n), (Ok(()), 3));
        let t0 = Instant::now();
        let e = wait_ready(|| ServiceState::Unavailable, Duration::from_millis(300)).unwrap_err();
        assert!(e.contains("没有应答"), "{e}");
        assert!(t0.elapsed() >= Duration::from_millis(300));
        // 程序在托盘运行时被换掉：装上去的是新服务，旧托盘对不上版本。不是“没应答”，要说怎么办
        let e = wait_ready(|| ServiceState::Outdated, Duration::ZERO).unwrap_err();
        assert!(e.contains("版本不一致") && e.contains("退出"), "{e}");
    }

    /// 卸载失败（或取消授权）：错误要进状态头，而不是只在 stderr
    #[test]
    fn uninstall_failure_is_visible_in_status() {
        let (_d, eng) = bare(ServiceCfg {
            socket: PathBuf::from("/nonexistent/cantabox-test.sock"),
            install: Box::new(|| Ok(())),
            uninstall: Box::new(|| Err("用户取消了授权".into())),
        });
        assert!(eng.status().error.is_none());
        assert_eq!(eng.uninstall_service().unwrap_err(), "用户取消了授权");
        assert_eq!(eng.status().error.as_deref(), Some("用户取消了授权"));
    }

    #[cfg(unix)]
    #[test]
    fn set_tun_on_off_roundtrip() {
        let Some(t) = t_svc() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.set_tun(true).unwrap();
        assert!(main_in_service(&t.eng));
        assert!(t.eng.status().tun);
        assert_eq!(svc_status(&t.socket), (true, mihomo_pid(&t.eng)));
        t.eng.set_tun(false).unwrap();
        assert!(!main_in_service(&t.eng));
        assert!(!t.eng.status().tun);
        assert!(!svc_status(&t.socket).0);
        assert!(port_open(&t));
    }

    #[cfg(unix)]
    #[test]
    fn status_reports_tun_and_service_state() {
        // 不起内核，用不着真实 mihomo
        let (svc, o) = service::testing::serve_in("/nonexistent".into());
        let (_d, eng) = bare(ServiceCfg::noop(o.socket.clone()));
        let st = eng.status();
        assert_eq!((st.tun, st.service), (false, ServiceState::Ready));
        eng.set_tun(true).unwrap(); // 没有激活的订阅：只存设置
        assert!(eng.status().tun);
        drop(svc); // 删掉服务目录（连同套接字）
        assert_eq!(eng.status().service, ServiceState::NotInstalled);
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_turns_tun_off_first() {
        let Some(mut ts) = t_svc() else { return };
        let seen: Arc<Mutex<Vec<bool>>> = Default::default();
        let (s2, sock) = (seen.clone(), ts.socket.clone());
        with_svc(
            &mut ts.t,
            ServiceCfg {
                socket: ts.socket.clone(),
                install: Box::new(|| Ok(())),
                // 记下卸载那一刻服务里还有没有内核：要先把内核挪回用户位置再卸
                uninstall: Box::new(move || {
                    s2.lock().unwrap().push(svc_status(&sock).0);
                    Ok(())
                }),
            },
        );
        tun_setting(&ts, true);
        let (url, _) = serve(GOOD);
        ts.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert!(main_in_service(&ts.eng));
        ts.eng.uninstall_service().unwrap();
        assert!(!ts.store.load_settings().tun);
        assert!(!main_in_service(&ts.eng));
        assert!(port_open(&ts));
        assert_eq!(*seen.lock().unwrap(), [false], "只调一次，且在关 TUN 之后");
    }

    /// “更新服务”只对本用户装着的服务做，装的结果原样返回（6c 设计 §2）
    #[cfg(unix)]
    #[test]
    fn update_service_installs_only_when_there_is_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let d = tempfile::tempdir().unwrap();
        let old = d.path().join("old.sock");
        service::testing::fake(&old, "0.0.0");
        let other = other_users_socket();
        let mut cases = vec![
            (old.clone(), Ok(()), 1, None),
            (old, Err("用户取消".to_string()), 1, Some("用户取消")),
            (d.path().join("none.sock"), Ok(()), 0, Some("未安装")),
        ];
        if let Some((_, socket, _)) = &other {
            cases.push((socket.clone(), Ok(()), 0, Some("其他用户")));
        }
        for (socket, install, installs, error) in cases {
            let n = Arc::new(AtomicUsize::new(0));
            let n2 = n.clone();
            let (_d, eng) = bare(ServiceCfg {
                socket,
                install: Box::new(move || {
                    n2.fetch_add(1, Ordering::SeqCst);
                    install.clone()
                }),
                uninstall: Box::new(|| Ok(())),
            });
            let r = eng.update_service();
            assert_eq!(n.load(Ordering::SeqCst), installs, "{error:?}");
            match error {
                None => r.unwrap(),
                Some(want) => assert!(r.unwrap_err().contains(want), "{want}"),
            }
        }
    }

    /// TUN 开着：装完用新服务重起内核；关着不顺带打开；装不上什么都不动
    #[cfg(unix)]
    #[test]
    fn update_service_restarts_the_tun_kernel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let Some(mut ts) = t_svc() else { return };
        let cancel: Arc<AtomicBool> = Default::default();
        let (c2, sock) = (cancel.clone(), ts.socket.clone());
        with_svc(
            &mut ts.t,
            ServiceCfg {
                socket: ts.socket.clone(),
                // 真的安装脚本会停掉旧服务，内核跟着没
                install: Box::new(move || {
                    if c2.load(Ordering::SeqCst) {
                        return Err("用户取消".into());
                    }
                    service::call(&sock, &service::Req::Stop).map(|_| ())
                }),
                uninstall: Box::new(|| Ok(())),
            },
        );
        let (url, _) = serve(GOOD);
        ts.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let pid = mihomo_pid(&ts.eng);
        ts.eng.update_service().unwrap();
        assert_eq!(mihomo_pid(&ts.eng), pid, "TUN 关着：内核不在服务里，不动它");
        assert!(!ts.store.load_settings().tun);

        ts.eng.set_tun(true).unwrap();
        let pid = mihomo_pid(&ts.eng);
        ts.eng.update_service().unwrap();
        assert_ne!(mihomo_pid(&ts.eng), pid);
        assert_eq!(svc_status(&ts.socket), (true, mihomo_pid(&ts.eng)));

        let pid = mihomo_pid(&ts.eng);
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(ts.eng.update_service().unwrap_err(), "用户取消");
        assert_eq!(svc_status(&ts.socket), (true, pid));
        assert!(ts.store.load_settings().tun);
    }

    /// 授权框可能一直开着：第二次开关直接拒绝（不弹第二个框），引擎锁也不能被占着
    #[test]
    fn concurrent_tun_toggles_are_refused() {
        use std::sync::mpsc::channel;
        let wait = Duration::from_secs(10); // 出错时失败而不是挂住
        let (entered, entered_rx) = channel();
        let (release, release_rx) = channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let (_d, eng) = bare(ServiceCfg {
            socket: PathBuf::from("/nonexistent/cantabox-test.sock"),
            install: Box::new(move || {
                let _ = entered.send(()); // 进了授权框
                let _ = release_rx.lock().unwrap().recv_timeout(wait); // 等用户点取消
                Err("用户取消".into())
            }),
            uninstall: Box::new(|| Ok(())),
        });
        let e2 = eng.clone();
        let first = std::thread::spawn(move || e2.set_tun(true));
        entered_rx.recv_timeout(wait).expect("第一次开关应进入安装");
        assert!(eng.inner.try_lock().is_ok(), "授权框期间不能持引擎锁");
        assert_eq!(
            eng.set_tun(true).unwrap_err(),
            "正在处理上一次 TUN 操作或内核更新"
        );
        assert_eq!(
            eng.uninstall_service().unwrap_err(),
            "正在处理上一次 TUN 操作或内核更新"
        );
        assert_eq!(
            eng.update_service().unwrap_err(),
            "正在处理上一次 TUN 操作或内核更新"
        );
        // 第一次还在进行：拒绝第二次不能往状态头写错误
        assert!(eng.status().error.is_none());
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap().unwrap_err(), "用户取消");
        assert_eq!(eng.status().error.as_deref(), Some("用户取消"));
        eng.set_tun(false).unwrap(); // 上一次结束后可以再来
    }

    /// 存设置的读-改-写都在引擎锁里：锁外读到的旧副本会冲掉并发的 set_tun 写的 `tun`（开着 TUN 跑用户位置内核，
    /// 看护也不纠正），两个并发的 `write_private` 还共用 settings.json.tmp，可能写出坏 JSON → 读回默认值
    #[test]
    fn settings_writes_wait_for_engine_lock() {
        let (_d, eng) = bare(ServiceCfg::noop("/nonexistent/cantabox-test.sock".into()));
        let g = eng.g();
        let (e1, e2) = (eng.clone(), eng.clone());
        let a = std::thread::spawn(move || e1.set_mode("global"));
        let b = std::thread::spawn(move || e2.set_system_proxy(true));
        std::thread::sleep(Duration::from_millis(300));
        let s = eng.store.load_settings();
        assert_eq!(
            (s.mode.as_str(), s.system_proxy),
            ("rule", false),
            "持锁期间不能写设置"
        );
        drop(g);
        a.join().unwrap().unwrap();
        b.join().unwrap().unwrap();
        let s = eng.store.load_settings();
        assert_eq!((s.mode.as_str(), s.system_proxy), ("global", true));
    }

    /// 失败路径上关系统代理时改一项别的设置：模拟应用失败的那几十秒里别处写了设置。
    /// 改回时必须重新读，不能写回开头读到的旧副本
    fn engine_changing_mode_on_proxy_off(t: &T, sb: Result<PathBuf, String>) -> Arc<Engine> {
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

    fn proxy_on(t: &T) {
        let mut s = t.store.load_settings();
        s.system_proxy = true;
        t.store.save_settings(&s).unwrap();
    }

    #[test]
    fn set_tun_revert_keeps_other_settings() {
        let Some(mut t) = t() else { return };
        t.eng = engine_changing_mode_on_proxy_off(&t, Err("测试里不用 sing-box".into()));
        proxy_on(&t);
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.set_tun(true).unwrap_err(); // 服务不在：停过旧内核才失败，途中关过系统代理
        let s = t.store.load_settings();
        assert!(!s.tun);
        assert_eq!(s.mode, "global", "期间别处改的设置不能被冲掉");
    }

    #[test]
    fn activate_revert_keeps_other_settings() {
        let Some(mut t) = t2() else { return };
        t.eng = engine_changing_mode_on_proxy_off(&t, Ok(test_singbox().unwrap()));
        proxy_on(&t);
        let (url, _) = serve(&sb_unstartable());
        // 第一个订阅自动激活；起不来又没有上一份可用配置，途中关系统代理
        t.eng.add_sub("s", &url, "singbox", None).unwrap_err();
        let s = t.store.load_settings();
        assert_eq!(s.active, None);
        assert_eq!(s.mode, "global", "期间别处改的设置不能被冲掉");
    }

    /// 扮演新版内核的脚本。`version_arg` 是问版本时的第一个参数，`rest` 处理别的调用
    #[cfg(unix)]
    fn fake_kernel(version_arg: &str, banner: &str, rest: &str) -> String {
        format!("#!/bin/sh\n[ \"$1\" = {version_arg} ] && {{ echo '{banner}'; exit 0; }}\n{rest}\n")
    }

    #[cfg(unix)]
    fn publish(e: &Engine, f: Flavor, script: &str) {
        use crate::update::testing;
        let archive = match f {
            Flavor::Mihomo => testing::gz(script.as_bytes()),
            Flavor::SingBox => testing::tar_gz("sing-box-9.9.9-x", &[("sing-box", script)]),
        };
        let source = testing::serve(testing::release(f, "9.9.9", archive, None));
        let pinned = [false; 2];
        assert!(e.releases.set(Releases { source, pinned }).is_ok());
    }

    #[cfg(unix)]
    fn new_mihomo(t: &T, rest: &str) -> String {
        let real = format!(
            "exec {} \"$@\"",
            crate::platform::sh_quote(&t.bin.to_string_lossy())
        );
        fake_kernel("-v", "Mihomo Meta v9.9.9", &rest.replace("REAL", &real))
    }

    fn main_pid(e: &Engine) -> Option<u32> {
        e.inner.lock().unwrap().kernel.as_ref().map(|k| k.pid())
    }

    #[cfg(unix)]
    fn version_of(e: &Engine, i: usize) -> String {
        e.about()[i].version.clone()
    }

    #[cfg(unix)]
    #[test]
    fn update_installs_and_restarts() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.select("PROXY", "b").unwrap();
        // 切模式只改内核接口、不重写可用配置：按可用配置重起后仍要是 global
        t.eng.set_mode("global").unwrap();
        publish(&t.eng, Flavor::Mihomo, &new_mihomo(&t, "REAL"));
        let before = main_pid(&t.eng);
        let checks = t.eng.check_updates();
        assert_eq!(checks[0].newer.as_deref(), Some("9.9.9"), "{checks:?}");
        // 下载源里没有 sing-box：一个查不成不挡另一个
        assert!(checks[1].error.is_some(), "{checks:?}");

        t.eng.update_kernel("mihomo").unwrap();
        let installed = t.store.dir().join("bin").join("mihomo");
        assert_eq!(t.eng.about()[0].path, installed.display().to_string());
        assert_eq!(version_of(&t.eng, 0), "9.9.9");
        assert!(t.eng.status().running);
        assert_ne!(main_pid(&t.eng), before);
        assert_eq!(now_of(&t, "PROXY"), "b");
        let mode = t
            .eng
            .inner
            .lock()
            .unwrap()
            .kernel
            .as_ref()
            .unwrap()
            .api
            .configs();
        assert_eq!(mode.unwrap()["mode"], "global");
        // 模式是起之前写进可用配置的，不靠起来后再改
        let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
        assert!(good.contains("mode: global"), "{good}");
        assert_eq!(t.eng.check_updates()[0].newer, None);
    }

    #[cfg(unix)]
    #[test]
    fn update_rolls_back_a_broken_kernel() {
        for (case, rest, want, untouched) in [
            ("自检不过", "exit 1", "自检", true),
            ("起不来", "[ \"$1\" = -t ] && exit 0\nexit 1", "换回", false),
        ] {
            let Some(t) = t() else { return };
            let (url, _) = serve(GOOD);
            t.eng.add_sub("x", &url, "mihomo", None).unwrap();
            publish(&t.eng, Flavor::Mihomo, &new_mihomo(&t, rest));
            let (before, old) = (main_pid(&t.eng), version_of(&t.eng, 0));
            let e = why(t.eng.update_kernel("mihomo"));
            assert!(e.contains(want), "{case}: {e}");
            assert!(t.eng.status().running, "{case}");
            assert_eq!(version_of(&t.eng, 0), old, "{case}");
            assert_eq!(t.eng.about()[0].path, t.bin.display().to_string(), "{case}");
            assert!(!t.store.dir().join("bin").join("mihomo").exists(), "{case}");
            assert_eq!(main_pid(&t.eng) == before, untouched, "{case}");
        }
    }

    /// 等到下载进度是 `want` 的样子，取消，给出多久之后停下来
    fn cancel_when(e: &Engine, want: impl Fn(&Download) -> bool) -> Instant {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !e.status().download.as_ref().is_some_and(&want) {
            assert!(Instant::now() < deadline, "{:?}", e.progress());
            std::thread::sleep(Duration::from_millis(5));
        }
        e.cancel_download().unwrap();
        Instant::now()
    }

    /// 内核下到一半、还没连上时取消：原来的照跑，什么都没留下；马上再更新就能成
    #[cfg(unix)]
    #[test]
    fn a_cancelled_kernel_update_changes_nothing() {
        use crate::update::testing::{gz, hang, head, release, serve_with};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let archive = gz(new_mihomo(&t, "REAL").as_bytes());
        let size = archive.len();
        // 给到第几个字节就不动了；0 是连头都不给
        let given = Arc::new(AtomicUsize::new(0));
        let g = given.clone();
        let routes = release(Flavor::Mihomo, "9.9.9", archive, None);
        let source = serve_with(routes, move |c, body| {
            let given = g.load(SeqCst);
            if given > 0 {
                write!(c, "{}", head(Some(body.len())))?;
                c.write_all(&body[..given])?;
            }
            if given < body.len() {
                hang(c)?;
            }
            Ok(())
        });
        let pinned = [false; 2];
        assert!(t.eng.releases.set(Releases { source, pinned }).is_ok());
        let now = || (main_pid(&t.eng), version_of(&t.eng, 0));
        let before = now();
        for (what, half, total) in [("没连上", 0, 0), ("下到一半", size / 2, size)] {
            given.store(half, SeqCst);
            let want = Download {
                what: "mihomo".into(),
                done: half as u64,
                total: total as u64,
            };
            std::thread::scope(|s| {
                let job = s.spawn(|| t.eng.update_kernel("mihomo"));
                let start = cancel_when(&t.eng, |d| *d == want);
                assert_eq!(job.join().unwrap(), Err(Stop::Cancelled), "{what}");
                assert!(start.elapsed() < Duration::from_secs(1), "{what}");
            });
            assert_eq!(now(), before, "{what}");
            assert!(!t.store.dir().join("bin/.staging").exists(), "{what}");
            let s = t.eng.status();
            assert_eq!((s.download, s.error, s.running), (None, None, true));
        }
        given.store(size, SeqCst);
        t.eng.update_kernel("mihomo").unwrap();
        assert_eq!(version_of(&t.eng, 0), "9.9.9");
    }

    /// 装了 TUN 服务的要重装服务；取消授权则整个更新撤销
    #[cfg(unix)]
    #[test]
    fn update_reinstalls_the_service_or_does_nothing() {
        for allow in [false, true] {
            let Some(mut t) = t() else { return };
            // 有文件但没人听：装过服务、服务没起来
            let socket = t.store.dir().join("stale.sock");
            std::fs::write(&socket, "").unwrap();
            let asked = Arc::new(Mutex::new(0));
            let n = asked.clone();
            let mut svc = ServiceCfg::noop(socket);
            svc.install = Box::new(move || {
                *n.lock().unwrap() += 1;
                if allow {
                    Ok(())
                } else {
                    Err("用户取消了授权".into())
                }
            });
            let sb = Err("测试里不用 sing-box".into());
            t.eng = engine_at(&t.store, &t.bin, sb, &t.calls, svc);
            let (url, _) = serve(GOOD);
            t.eng.add_sub("x", &url, "mihomo", None).unwrap();
            publish(&t.eng, Flavor::Mihomo, &new_mihomo(&t, "REAL"));
            let before = main_pid(&t.eng);
            let r = t.eng.update_kernel("mihomo");
            assert_eq!(*asked.lock().unwrap(), 1, "allow={allow}");
            assert_eq!(r.is_ok(), allow, "{r:?}");
            assert_eq!(main_pid(&t.eng) == before, !allow);
            assert_eq!(t.store.dir().join("bin").join("mihomo").exists(), allow);
            if r.is_err() {
                let e = why(r);
                assert!(e.contains("授权"), "{e}");
            }
        }
    }

    /// 第一次下载：之前因为没有内核起不来，装完就起
    #[cfg(unix)]
    #[test]
    fn update_downloads_a_missing_kernel() {
        let Some(mut t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.shutdown();
        let socket = t.store.dir().join("no-service.sock");
        t.eng = Engine::with(
            t.store.clone(),
            Err("找不到 mihomo".into()),
            Err("找不到 sing-box".into()),
            ProxyCtl::fake(|_, _| Ok(())),
            ServiceCfg::noop(socket),
        );
        assert!(t.eng.start().is_err());
        publish(&t.eng, Flavor::Mihomo, &new_mihomo(&t, "REAL"));
        t.eng.update_kernel("mihomo").unwrap();
        let st = t.eng.status();
        assert!(st.running && st.error.is_none(), "{:?}", st.error);
    }

    #[cfg(unix)]
    #[test]
    fn update_swaps_the_relay_singbox() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SUPERSET);
        t.eng.add_sub("x", &url, "cantabox", None).unwrap();
        let real = test_singbox().unwrap();
        let rest = format!(
            "exec {} \"$@\"",
            crate::platform::sh_quote(&real.to_string_lossy())
        );
        publish(
            &t.eng,
            Flavor::SingBox,
            &fake_kernel("version", "sing-box version 9.9.9", &rest),
        );
        let before = relay_pid(&t);
        t.eng.update_kernel("sing-box").unwrap();
        assert!(t.eng.status().running);
        assert!(relay_pid(&t).is_some() && relay_pid(&t) != before);
        assert_eq!(version_of(&t.eng, 1), "9.9.9");
    }

    /// 应用自己的新版本从同一个下载源查（6c 设计 §1）
    #[cfg(unix)]
    #[test]
    fn app_update_is_checked_from_the_release_source() {
        let source = crate::update::testing::serve(std::collections::HashMap::from([(
            "/repos/KnifelfStudio/cantabox-gui/releases/latest".to_string(),
            br#"{"tag_name":"v999.0.0"}"#.to_vec(),
        )]));
        let (_d, eng) = bare(ServiceCfg::noop("/nonexistent/cantabox-test.sock".into()));
        let pinned = [false; 2];
        assert!(eng.releases.set(Releases { source, pinned }).is_ok());
        assert_eq!(
            eng.check_app_update(),
            Ok(AppCheck::Newer("999.0.0".into()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_kernel_is_not_updated() {
        let Some(t) = t() else { return };
        let source = crate::update::testing::serve(Default::default());
        let pinned = [true, false];
        assert!(t.eng.releases.set(Releases { source, pinned }).is_ok());
        let e = why(t.eng.update_kernel("mihomo"));
        assert!(e.contains("CANTABOX_MIHOMO"), "{e}");
        let c = t.eng.check_updates();
        assert!(c[0].error.as_deref().unwrap().contains("CANTABOX_MIHOMO"));
        assert!(t.eng.update_kernel("clash").is_err(), "未知内核名");
    }

    /// 换到一个空闲端口。`free_port` 刚给出的端口偶尔还被瞬时占着（多半是别的测试正在起子进程时
    /// 带走了那个套接字；实测失败后立刻又能绑上），换一个再试
    fn open_port(t: &T, kind: PortKind) -> u16 {
        (0..5)
            .map(|_| free_port())
            .find(|p| t.eng.set_port(kind, *p).is_ok())
            .expect("换不到空闲端口")
    }

    fn move_port(t: &T) -> u16 {
        open_port(t, PortKind::Mixed)
    }

    #[test]
    fn restore_replaces_data_and_applies_it() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let a = t.eng.add_sub("a", &url, "mihomo", None).unwrap().id();
        t.eng.select("PROXY", "b").unwrap();
        let port = t.store.load_settings().mixed_port;
        let file = t.store.dir().join("x.json");
        t.eng.backup(&file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "备份里有节点口令");
        }

        let (url_b, _) = serve(GOOD_BA);
        let b = t.eng.add_sub("b", &url_b, "mihomo", None).unwrap().id();
        t.eng.activate(&b).unwrap();
        move_port(&t);
        t.eng.set_system_proxy(true).unwrap();

        t.eng.restore(&file).unwrap();
        let ids: Vec<String> = t.eng.subs().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, std::slice::from_ref(&a));
        let st = t.eng.status();
        assert!(st.running && st.system_proxy, "系统代理开关保持本机现状");
        assert_eq!((st.active, st.mixed_port), (Some(a), port));
        assert_eq!(now_of(&t, "PROXY"), "b");
        assert_eq!(
            t.calls.lock().unwrap().last(),
            Some(&(port, true)),
            "端口变了要重指"
        );
        // 弄错了能换回：覆盖前的数据里还有订阅 b
        let before = std::fs::read_to_string(t.store.dir().join("before-restore.json")).unwrap();
        assert!(before.contains(&format!("\"id\": \"{b}\"")), "{before}");
    }

    /// 备份里的端口在这台机器上被占着：别的照恢复，端口保持原样，免得系统代理指向别人
    #[test]
    fn restore_keeps_the_port_when_the_backup_port_is_taken() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("a", &url, "mihomo", None).unwrap();
        let taken = t.store.load_settings().mixed_port;
        let file = t.store.dir().join("x.json");
        t.eng.backup(&file).unwrap();
        let mine = move_port(&t);
        t.eng.set_mode("global").unwrap();
        let _other = bind_soon(|| TcpListener::bind(("127.0.0.1", taken))).unwrap();
        let e = t.eng.restore(&file).unwrap_err();
        assert!(e.contains(&taken.to_string()), "{e}");
        let st = t.eng.status();
        assert!(st.running);
        assert_eq!((st.mixed_port, st.mode.as_str()), (mine, "rule"));
    }

    /// 三个端口不能一半新一半旧：混着用可能撞在一起
    #[test]
    fn restore_keeps_all_ports_when_one_is_taken() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("a", &url, "mihomo", None).unwrap();
        let taken = open_port(&t, PortKind::Socks);
        let file = t.store.dir().join("x.json");
        t.eng.backup(&file).unwrap();
        t.eng.set_port(PortKind::Socks, 0).unwrap();
        let mine = move_port(&t);
        let _other = bind_soon(|| UdpSocket::bind(("127.0.0.1", taken))).unwrap();
        let e = t.eng.restore(&file).unwrap_err();
        assert!(e.contains(&taken.to_string()), "{e}");
        assert_eq!(t.store.load_settings().ports(), [mine, 0, 0]);
        assert!(crate::kernel::wait_port(mine));
    }

    /// 备份里的端口和本机的正好对调：都是自己占着的，不算被占；热重载换不过来（mihomo 照样回成功）
    #[test]
    fn restore_can_swap_ports() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("a", &url, "mihomo", None).unwrap();
        let a = t.store.load_settings().mixed_port;
        let b = open_port(&t, PortKind::Http);
        let file = t.store.dir().join("x.json");
        t.eng.backup(&file).unwrap();
        t.eng.set_port(PortKind::Http, 0).unwrap();
        t.eng.set_port(PortKind::Mixed, b).unwrap();
        t.eng.set_port(PortKind::Http, a).unwrap();

        t.eng.restore(&file).unwrap();
        assert_eq!(t.store.load_settings().ports(), [a, b, 0]);
        assert!(crate::kernel::wait_port(a) && crate::kernel::wait_port(b));
        let api = t.eng.g().kernel.as_ref().unwrap().api.clone();
        let c = api.configs().unwrap();
        assert_eq!((&c["mixed-port"], &c["port"]), (&a.into(), &b.into()));
    }

    /// 恢复出来的订阅起不来：在跑的还是原来的内核，端口与系统代理都要还指着它
    #[test]
    fn failed_restore_keeps_the_running_ports() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("a", &url, "mihomo", None).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        let m = t.store.list_subs().remove(0);
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        let file = t.store.dir().join("x.json");
        t.eng.backup(&file).unwrap();
        t.store.save_sub(&m, Some(GOOD)).unwrap();
        let mine = move_port(&t);

        assert!(t.eng.restore(&file).is_err());
        assert!(t.eng.status().running);
        assert_eq!(t.store.load_settings().ports(), [mine, 0, 0]);
        assert_eq!(t.calls.lock().unwrap().last(), Some(&(mine, true)));
    }

    #[test]
    fn restore_of_a_bad_file_changes_nothing() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("a", &url, "mihomo", None).unwrap();
        let before = main_pid(&t.eng);
        let file = t.store.dir().join("x.json");
        std::fs::write(&file, "junk").unwrap();
        let e = t.eng.restore(&file).unwrap_err();
        assert!(e.contains("备份"), "{e}");
        assert!(t.eng.restore(&t.store.dir().join("missing.json")).is_err());
        assert_eq!(t.eng.subs().len(), 1);
        assert_eq!(main_pid(&t.eng), before);
        assert!(!t.store.dir().join("before-restore.json").exists());

        // 覆写写到一半时导出：这样的备份恢复不了，当场就要说
        let id = t.eng.subs()[0].id.clone();
        t.store
            .write_override(Some(&id), Some("nonsense: 1"))
            .unwrap();
        let out = t.store.dir().join("broken.json");
        let e = t.eng.backup(&out).unwrap_err();
        assert!(e.contains("nonsense") && !out.exists(), "{e}");
    }

    /// 备份里没有订阅：内核没有可跑的配置，停掉并关系统代理，重启托盘也不能把旧配置拉回来
    #[test]
    fn restore_of_an_empty_backup_stops_the_kernel() {
        let Some(t) = t() else { return };
        let d = tempfile::tempdir().unwrap();
        let empty = Store::new(d.path().to_path_buf()).unwrap();
        // 备份里是另一个端口（不用缺省端口：恢复时会探测它，本机开着客户端就占着）
        let port = t.store.load_settings().mixed_port;
        empty
            .save_settings(&Settings {
                mixed_port: free_port(),
                ..Default::default()
            })
            .unwrap();
        let file = d.path().join("empty.json");
        std::fs::write(&file, crate::backup::export(&empty).unwrap()).unwrap();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("a", &url, "mihomo", None).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        t.eng.restore(&file).unwrap();
        assert!(!t.eng.status().running);
        // 关的是当初设上去的端口，不是备份里的
        assert_eq!(t.calls.lock().unwrap().last(), Some(&(port, false)));
        assert!(!t.store.mihomo_dir().join("good.yaml").exists());
        assert!(t.store.load_run().is_none());
    }

    // ---- 地理数据（7e 设计 §5.6）----

    /// 能查地理数据的引擎，本机这份里 `localhost` 是被拦的
    fn geo_engine(t: &T, source: Source) -> std::net::SocketAddr {
        use crate::update::geo::testing::{files, install};
        install(&t.store.mihomo_dir(), &files("localhost"));
        let pinned = [true; 2];
        assert!(t.eng.releases.set(Releases { source, pinned }).is_ok());
        let (url, _) = serve("proxies: []\nrules:\n  - GEOSITE,cn,REJECT\n  - MATCH,DIRECT\n");
        t.eng.add_sub("g", &url, "mihomo", None).unwrap();
        let site = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = site.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut c in site.incoming().flatten() {
                let _ = c.read(&mut [0; 1024]);
                let _ = c.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi",
                );
            }
        });
        addr
    }

    /// `localhost` 经内核走不走得通
    fn reaches(t: &T, site: std::net::SocketAddr) -> bool {
        let port = t.store.load_settings().mixed_port;
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let host = format!("localhost:{}", site.port());
        write!(
            c,
            "GET http://{host}/ HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut got = String::new();
        let _ = c.read_to_string(&mut got);
        got.ends_with("hi")
    }

    fn geo_now(t: &T) -> Vec<Vec<u8>> {
        let home = t.store.mihomo_dir();
        let names = crate::update::geo::testing::files("x").into_keys();
        names
            .map(|n| std::fs::read(home.join(n)).unwrap())
            .collect()
    }

    /// 热重载不会重读（实测），得真的重启过才算更新了
    #[test]
    fn geo_update_changes_routing() {
        use crate::update::geo::testing::{files, publish};
        let Some(t) = t() else { return };
        let (server, source, _) = publish(files("other.test"), |_| {});
        let site = geo_engine(&t, source);
        let pid = mihomo_pid(&t.eng);
        assert!(!reaches(&t, site));

        assert!(t.eng.update_geo().unwrap());
        assert!(reaches(&t, site));
        let want: Vec<_> = files("other.test").into_values().collect();
        assert_eq!(geo_now(&t), want);
        let updated = mihomo_pid(&t.eng);
        assert_ne!(updated, pid);
        // 装 TUN 服务时整个目录会复制过去，别留下多余的
        let left = |ext: &str| {
            let names = std::fs::read_dir(t.store.mihomo_dir()).unwrap().flatten();
            names
                .filter(|e| e.file_name().to_string_lossy().ends_with(ext))
                .count()
        };
        assert_eq!(left(".old"), 0);
        assert!(!t.store.dir().join("geo-staging").exists());

        // 已是最新：不下、不重启
        server.take();
        assert!(!t.eng.update_geo().unwrap());
        assert_eq!(server.take().len(), 1);
        assert_eq!(mihomo_pid(&t.eng), updated);
        t.eng.shutdown();
    }

    #[test]
    fn bad_geo_data_changes_nothing() {
        use crate::update::geo::testing::{files, geosite, publish};
        let Some(t) = t() else { return };
        let (_server, source, published) = publish(files("other.test"), |_| {});
        let site = geo_engine(&t, source);
        let (pid, before) = (mihomo_pid(&t.eng), geo_now(&t));
        let put = |name: &'static str, body: Vec<u8>| {
            let mut p = published.lock().unwrap();
            *p = files("other.test");
            p.insert(name, body);
        };
        let same = |what: &str| {
            assert!(t.eng.update_geo().is_err(), "{what}");
            assert_eq!(geo_now(&t), before, "{what}");
            assert_eq!(mihomo_pid(&t.eng), pid, "{what}");
        };
        for name in files("x").into_keys() {
            put(name, b"junk".to_vec());
            same(name);
        }
        published.lock().unwrap().remove("ASN.mmdb");
        same("少一个文件");

        // 新数据里没有正在用的分类：换上去内核就起不来了
        put("GeoSite.dat", geosite("CN", "other.test"));
        let mut both = geosite("CN", "localhost");
        both.extend(geosite("ADS", "ads.test"));
        std::fs::write(t.store.mihomo_dir().join("GeoSite.dat"), both).unwrap();
        let (url, _) = serve("proxies: []\nrules:\n  - GEOSITE,ads,REJECT\n  - MATCH,DIRECT\n");
        let id = t.eng.add_sub("ads", &url, "mihomo", None).unwrap().id();
        t.eng.activate(&id).unwrap();
        let (pid, before) = (mihomo_pid(&t.eng), geo_now(&t));
        assert!(t.eng.update_geo().is_err());
        assert_eq!((geo_now(&t), mihomo_pid(&t.eng)), (before, pid));
        assert!(reaches(&t, site));
        t.eng.shutdown();
    }

    /// 服务里有自己的一份，要重装服务才换得到。取消授权时两边都得是旧的，不然开不开 TUN 分流不一样
    #[cfg(unix)]
    #[test]
    fn geo_update_covers_the_tun_service() {
        use crate::update::geo::testing::{files, publish};
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        let Some(mut ts) = t_svc() else { return };
        let (cancel, asked): (Arc<AtomicBool>, Arc<AtomicU32>) = Default::default();
        let (c2, a2, sock) = (cancel.clone(), asked.clone(), ts.socket.clone());
        with_svc(
            &mut ts.t,
            ServiceCfg {
                socket: ts.socket.clone(),
                install: Box::new(move || {
                    a2.fetch_add(1, Ordering::SeqCst);
                    if c2.load(Ordering::SeqCst) {
                        return Err("用户取消".into());
                    }
                    service::call(&sock, &service::Req::Stop).map(|_| ())
                }),
                uninstall: Box::new(|| Ok(())),
            },
        );
        let (_server, source, _) = publish(files("other.test"), |_| {});
        let site = geo_engine(&ts.t, source);
        let before = geo_now(&ts.t);
        cancel.store(true, Ordering::SeqCst);
        // TUN 关着，内核在自己这边：先换上重启过，取消之后要换回来
        let e = why(ts.eng.update_geo());
        assert!(e.contains("用户取消"), "{e}");
        assert_eq!(geo_now(&ts.t), before);
        assert!(!reaches(&ts.t, site), "内核也得是读着旧数据的");

        // TUN 开着，内核在服务里：取消就完全没动过
        ts.eng.set_tun(true).unwrap();
        let pid = mihomo_pid(&ts.eng);
        assert!(ts.eng.update_geo().is_err());
        assert_eq!((geo_now(&ts.t), mihomo_pid(&ts.eng)), (before, pid));

        cancel.store(false, Ordering::SeqCst);
        asked.store(0, Ordering::SeqCst);
        assert!(ts.eng.update_geo().unwrap());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_ne!(mihomo_pid(&ts.eng), pid);
        assert_eq!(svc_status(&ts.socket), (true, mihomo_pid(&ts.eng)));
        assert!(!ts.eng.update_geo().unwrap());
        assert_eq!(asked.load(Ordering::SeqCst), 1, "没有新的就不要密码");
        ts.eng.shutdown();
    }

    // ---- 应用内升级（7e 设计 §5.5）----

    /// 装着的“AppImage”是个脚本：既当旧版应用，又当它自己的收尾进程
    #[cfg(unix)]
    struct Up {
        d: tempfile::TempDir,
        eng: Arc<Engine>,
        server: Server,
        target: PathBuf,
    }

    #[cfg(unix)]
    fn up(helper: &str, digest_of: &[u8], kind: bool) -> Up {
        use std::os::unix::fs::PermissionsExt;
        let (d, eng) = bare(no_service());
        let target = d.path().join("My App.AppImage");
        std::fs::write(&target, format!("#!/bin/sh\n{helper}\n")).unwrap();
        std::fs::set_permissions(&target, PermissionsExt::from_mode(0o755)).unwrap();
        let kind = kind.then(|| upgrade::Kind::AppImage(target.clone()));
        let name = upgrade::Kind::AppImage(target.clone())
            .asset(std::env::consts::ARCH, "99.0.0")
            .unwrap();
        eng.kind.set(kind).unwrap();
        let digest = format!("sha256:{}", update::sha256(digest_of));
        let json = serde_json::json!({"tag_name": "v99.0.0",
            "assets": [{"name": name, "digest": digest}]});
        let server = webdav::testing::serve(move |r| {
            let body = if r.path.ends_with("/releases/latest") {
                json.to_string().into_bytes()
            } else if r.path.ends_with(&name) {
                b"new".to_vec()
            } else {
                return 404.into();
            };
            webdav::testing::Answer(200, vec![], body)
        });
        let base = format!("http://127.0.0.1:{}", server.port);
        let source = Source {
            api: base.clone(),
            web: base,
        };
        let pinned = [true; 2];
        assert!(eng.releases.set(Releases { source, pinned }).is_ok());
        Up {
            d,
            eng,
            server,
            target,
        }
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_hands_over_to_the_old_app() {
        // `$0` 是 `<目录>/.CantaBox-upgrade/old`
        let helper = r#"[ "$1" = finish-upgrade ] || exit 1
cd "$(dirname "$0")/.."
cat > job.json
echo "$$ $(ps -o pgid= -p $$)" > group
echo ready
sleep 1"#;
        let u = up(helper, b"new", true);
        assert!(u.eng.status().can_upgrade);
        u.eng.upgrade().unwrap();
        assert_eq!(std::fs::read_to_string(&u.target).unwrap(), "new");
        let job = std::fs::read_to_string(u.d.path().join("job.json")).unwrap();
        assert!(job.contains(r#""version":"99.0.0""#), "{job}");
        // 自己一个进程组，托盘那组被整个收掉时它还在
        let group = std::fs::read_to_string(u.d.path().join("group")).unwrap();
        let ids: Vec<&str> = group.split_whitespace().collect();
        assert_eq!(ids[0], ids[1]);
        // 托盘退出之前再点一次：不能把刚换好的又换一遍
        assert_eq!(u.server.take().len(), 2);
        assert!(u.eng.status().upgrading);
        assert!(u.eng.upgrade().is_err());
        assert!(u.server.take().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn failed_upgrade_leaves_the_app_alone() {
        for (what, helper, digest, kind, asked) in [
            ("收尾进程说不行", "echo error nope", &b"new"[..], true, 2),
            ("收尾进程起来就没了", "exit 0", b"new", true, 2),
            ("下载的对不上摘要", "echo ready", b"other", true, 2),
            // 开发实例、自己编的：一个请求都不发
            ("不能自己升级", "echo ready", b"new", false, 0),
        ] {
            let u = up(helper, digest, kind);
            let e = why(u.eng.upgrade());
            assert!(!e.is_empty(), "{what}");
            let now = std::fs::read_to_string(&u.target).unwrap();
            assert!(now.contains(helper), "{what}");
            let s = u.eng.status();
            assert_eq!((s.upgrading, s.can_upgrade), (false, kind), "{what}");
            assert_eq!(s.upgrade_error, Some(e), "{what}");
            assert_eq!(u.server.take().len(), asked, "{what}");
            for left in [".CantaBox-upgrade", "upgrade"] {
                assert!(!u.d.path().join(left).exists(), "{what}: {left}");
            }
        }
    }

    /// 应用和地理数据下载时取消：不算出错，下到一半的清掉，应用没动过
    #[test]
    fn a_cancelled_download_is_not_an_error() {
        use crate::update::testing::{hang, serve_with};
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        let eng = Engine::with(
            store,
            Ok("用不到".into()),
            Err("测试里没有 sing-box".into()),
            ProxyCtl::fake(|_, _| Ok(())),
            no_service(),
        );
        let target = d.path().join("My App.AppImage");
        std::fs::write(&target, "old").unwrap();
        let kind = upgrade::Kind::AppImage(target.clone());
        let app = kind.asset(std::env::consts::ARCH, "99.0.0").unwrap();
        eng.kind.set(Some(kind)).unwrap();
        let info = |tag: &str, names: &[&str]| {
            let digest = format!("sha256:{}", "a".repeat(64));
            let assets = names
                .iter()
                .map(|n| serde_json::json!({"name": n, "digest": digest}));
            let v = serde_json::json!({"tag_name": tag, "assets": assets.collect::<Vec<_>>()});
            v.to_string().into_bytes()
        };
        let data = [
            "geoip.metadb",
            "geosite.dat",
            "geoip.dat",
            "GeoLite2-ASN.mmdb",
        ];
        let (ours, geo) = ("KnifelfStudio/cantabox-gui", "MetaCubeX/meta-rules-dat");
        let routes = [
            (
                format!("/repos/{ours}/releases/latest"),
                info("v99.0.0", &[&app]),
            ),
            (format!("/{ours}/releases/download/v99.0.0/{app}"), vec![]),
            (
                format!("/repos/{geo}/releases/tags/latest"),
                info("latest", &data),
            ),
            (
                format!("/{geo}/releases/download/latest/{}", data[0]),
                vec![],
            ),
        ];
        let source = serve_with(routes.into(), |c, _| hang(c));
        let pinned = [true; 2];
        assert!(eng.releases.set(Releases { source, pinned }).is_ok());
        eng.note_failed_upgrade("上一次的".into());
        type Run<'a> = &'a (dyn Fn() -> Result<(), Stop> + Sync);
        let update: [(&str, &str, Run<'_>); 2] = [
            (APP, "upgrade", &|| eng.upgrade()),
            (GEO, "geo-staging", &|| eng.update_geo().map(|_| ())),
        ];
        for (what, work, run) in update {
            std::thread::scope(|s| {
                let job = s.spawn(run);
                cancel_when(&eng, |p| p.what == what && d.path().join(work).exists());
                assert_eq!(job.join().unwrap(), Err(Stop::Cancelled), "{what}");
            });
            assert!(!d.path().join(work).exists(), "{what}");
            let s = eng.status();
            assert_eq!((s.upgrading, s.upgrade_error), (false, None), "{what}");
            assert_eq!((s.download, s.error), (None, None), "{what}");
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }

    /// 说了能取消就一定停：下完最后一块之后才点的也算。收走之后再点就说已经下载完
    #[test]
    fn a_late_cancel_still_counts() {
        let (_d, eng) = bare(no_service());
        let r = eng.transfer("x", |_| {
            eng.cancel_download().unwrap();
            Ok(())
        });
        assert_eq!(r, Err(Stop::Cancelled));
        assert_eq!(
            eng.transfer("x", |_| Err::<(), _>("坏了".into())),
            Err("坏了".into())
        );
        assert_eq!(eng.progress(), None);
        assert!(eng.cancel_download().unwrap_err().contains("已经下载完"));
    }

    /// 升级是“退出、换、再打开”：系统代理和 TUN 都要按原来的设置自己回来，旧内核一个不留
    #[cfg(unix)]
    #[test]
    fn upgrade_restores_tun_and_proxy() {
        let Some(t) = t_svc() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        t.eng.set_tun(true).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        let old = mihomo_pid(&t.eng);
        t.eng.shutdown();
        assert!(!pid_alive(old) && !svc_status(&t.socket).0);
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(false));
        let new = Down(svc_engine(&t, &t.socket));
        new.start().unwrap();
        assert!(main_in_service(&new));
        assert!(svc_status(&t.socket).0 && port_open(&t));
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(true));
        let s = new.status();
        assert!(s.tun && s.system_proxy && s.running && s.error.is_none());
    }

    // ---- 自动检查更新（7e 设计 §5.4）----

    #[test]
    fn auto_check_is_quiet_unless_asked() {
        const LATEST: &str = "/repos/KnifelfStudio/cantabox-gui/releases/latest";
        let (_d, eng) = bare(no_service());
        let ok = Arc::new(Mutex::new(true));
        let up = ok.clone();
        let server = webdav::testing::serve(move |r| {
            if !*up.lock().unwrap() {
                return 500.into();
            }
            let body = match r.path.as_str() {
                LATEST => r#"{"tag_name":"v99.0.0"}"#.to_string(),
                p => {
                    // 内核的发布信息里要有本平台的文件和摘要
                    let f = if p.contains("mihomo") {
                        Flavor::Mihomo
                    } else {
                        Flavor::SingBox
                    };
                    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
                    let name = update::asset_name(f, os, arch, "0.0.1").unwrap();
                    let digest = format!("sha256:{}", "a".repeat(64));
                    serde_json::json!({"tag_name": "v0.0.1",
                        "assets": [{"name": name, "digest": digest}]})
                    .to_string()
                }
            };
            webdav::testing::Answer(200, vec![], body.into_bytes())
        });
        let base = format!("http://127.0.0.1:{}", server.port);
        let use_fake = |e: &Engine| {
            let source = Source {
                api: base.clone(),
                web: base.clone(),
            };
            let pinned = [false; 2];
            assert!(e.releases.set(Releases { source, pinned }).is_ok());
            e.set_path(Flavor::Mihomo, Err("没有".into()));
        };
        let later = |e: &Engine, secs: u64| {
            let mut c = e.chores();
            c.saved.checked_at -= secs;
            c.saved.save(e.store.dir()).unwrap();
        };
        use_fake(&eng);

        // 缺省关着：怎么调都不联网，换个新进程也一样
        for _ in 0..50 {
            eng.check_due();
        }
        let e2 = restarted(&eng);
        use_fake(&e2);
        e2.check_due();
        assert!(!e2.status().auto_check);
        assert!(server.take().is_empty());

        // 开了：应用和两个内核各查一次，之后一天内都不查，重启也不查
        e2.set_auto_check(true).unwrap();
        e2.check_due();
        assert_eq!(server.take().len(), 3);
        // 内核没有比现在新的（测试里没有内核，版本是空的，不算有新版本可提示）
        let newer = [("CantaBox".to_string(), "99.0.0".to_string())];
        assert_eq!(e2.status().updates, newer);
        e2.check_due();
        let e3 = restarted(&e2);
        use_fake(&e3);
        e3.check_due();
        assert!(server.take().is_empty());
        assert_eq!(e3.status().updates, newer, "重启后提示还在");

        // 一天之后再查；没查成的不算查过，但也不是马上又试
        later(&e3, 86400);
        *ok.lock().unwrap() = false;
        e3.check_due();
        assert_eq!(server.take().len(), 3);
        for _ in 0..10 {
            e3.check_due();
        }
        assert!(server.take().is_empty());
        assert_eq!(e3.status().updates, newer, "没查成时留着上次查到的");
        *ok.lock().unwrap() = true;
        e3.chores().retry_check_at = Some(Instant::now());
        e3.check_due();
        assert_eq!(server.take().len(), 3);

        // 已经升到那个版本了就不再提示；关掉也不提示
        let mut c = e3.chores();
        let this = env!("CARGO_PKG_VERSION").to_string();
        c.saved.found.insert("CantaBox".into(), this);
        drop(c);
        assert_eq!(e3.status().updates, []);
        e3.chores()
            .saved
            .found
            .insert("CantaBox".into(), "99".into());
        assert_eq!(e3.status().updates.len(), 1);
        e3.set_auto_check(false).unwrap();
        assert_eq!(e3.status().updates, []);
        for r in server.take() {
            assert!(!r.head.contains("authorization"), "{}", r.head);
        }
    }

    // ---- WebDAV（7e 设计 §5.2）----

    fn dav_config(url: &str, pass: &str, auto: bool) -> webdav::Config {
        webdav::Config {
            url: url.into(),
            user: Secret("someone".into()),
            pass: Secret(pass.into()),
            auto,
        }
    }

    const DAV: &str = "https://dav.example/files/someone";

    /// 填好了 WebDAV 的引擎，请求实际发到本机的假服务器
    fn with_dav(auto: bool) -> (tempfile::TempDir, Arc<Engine>, Server, Arc<Disk>) {
        let (d, eng) = bare(no_service());
        let (server, disk) = webdav::testing::disk();
        eng.dav_base.set(server.base()).unwrap();
        eng.set_webdav(dav_config(DAV, "hunter2", auto)).unwrap();
        (d, eng, server, disk)
    }

    #[test]
    fn webdav_password_never_leaves_its_file() {
        let (_d, eng, server, disk) = with_dav(false);
        assert!(*disk.folder.lock().unwrap(), "填好就试过能不能用");
        let file = eng.store.dir().join("webdav.json");
        assert!(std::fs::read_to_string(&file).unwrap().contains("hunter2"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        eng.set_theme("light").unwrap();
        let settings = std::fs::read_to_string(eng.store.dir().join("settings.json")).unwrap();
        let exported = String::from_utf8(eng.export().unwrap().0).unwrap();
        let status = serde_json::to_string(&eng.status()).unwrap();
        for text in [&settings, &exported] {
            assert!(!text.contains("dav.example"), "{text}");
        }
        for text in [
            &settings,
            &exported,
            &status,
            &format!("{:?}", eng.status()),
        ] {
            assert!(!text.contains("hunter2"), "{text}");
        }
        assert!(!format!("{:?}", eng.status()).contains("Secret(\"someone"));
        let info = eng.status().webdav.unwrap();
        assert_eq!(
            (info.url.as_str(), info.auto),
            ("https://dav.example/files/someone/", false)
        );

        // 地址、用户名没换可以不重填密码；换了就必须，不然原来的密码会送到新地址去
        eng.set_webdav(dav_config(DAV, "", true)).unwrap();
        assert!(eng.status().webdav.unwrap().auto);
        assert!(std::fs::read_to_string(&file).unwrap().contains("hunter2"));
        server.take();
        let mut other = dav_config(DAV, "", true);
        other.user = Secret("other".into());
        for c in [dav_config("https://evil.example/", "", true), other] {
            assert!(eng.set_webdav(c).is_err());
        }
        assert!(server.take().is_empty(), "没问密码就一个请求都不发");
        assert!(
            eng.set_webdav(dav_config("http://dav.example/", "x", true))
                .is_err()
        );
        // 用不了的不保存
        *disk.broken.lock().unwrap() = 401;
        assert!(eng.set_webdav(dav_config(DAV, "wrong", true)).is_err());
        assert!(!std::fs::read_to_string(&file).unwrap().contains("wrong"));

        eng.remove_webdav().unwrap();
        assert!(!file.exists() && eng.status().webdav.is_none());
        eng.remove_webdav().unwrap();
        assert!(eng.remote_backups().is_err() && eng.upload_backup().is_err());
    }

    #[test]
    fn scheduled_backup_uploads_the_new_file() {
        let (_d, eng, server, disk) = with_dav(true);
        let tick = || {
            eng.backup_due();
            eng.upload_due();
        };
        let remote = || {
            disk.files
                .lock()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        let names = || {
            eng.backups()
                .into_iter()
                .map(|f| f.name)
                .rev()
                .collect::<Vec<_>>()
        };
        tick();
        assert!(remote().is_empty(), "没开定时备份");
        eng.set_backup_every(24).unwrap();
        tick();
        assert_eq!(remote(), names());
        assert_eq!(remote().len(), 1);

        // 没变就不传
        server.take();
        age_backup(&eng, 24);
        tick();
        assert!(server.take().is_empty());

        // 服务器坏着：本地照样有，原因看得见，不每 10 秒试一次，重启也不忘
        *disk.broken.lock().unwrap() = 507;
        eng.set_theme("light").unwrap();
        age_backup(&eng, 24);
        tick();
        tick();
        assert_eq!(server.take().len(), 1);
        assert_eq!((eng.backups().len(), remote().len()), (2, 1));
        let st = eng.status();
        assert!(st.webdav_error.is_some() && st.backup_error.is_none());

        // 期间又存了一份：只传最新的
        eng.set_theme("dark").unwrap();
        eng.set_lang("en").unwrap();
        age_backup(&eng, 25);
        eng.backup_due();
        assert_eq!(eng.backups().len(), 3);
        *disk.broken.lock().unwrap() = 0;
        let e2 = restarted(&eng);
        e2.dav_base.set(server.base()).unwrap();
        e2.upload_due();
        assert_eq!(server.take().len(), 1);
        let newest = names().pop().unwrap();
        let local = std::fs::read(eng.backups_dir().join(&newest)).unwrap();
        assert_eq!(disk.files.lock().unwrap()[&newest], local);
        e2.upload_due();
        assert!(server.take().is_empty(), "传过了就不再传");

        eng.chores().retry_upload_at = None;
        eng.upload_due();
        assert_eq!(eng.status().webdav_error, None);
    }

    /// 先开的定时备份、后填的 WebDAV：内容一直没变的话，那边会一份都没有
    #[test]
    fn turning_auto_upload_on_sends_the_latest_one() {
        let (_d, eng, _server, disk) = with_dav(false);
        eng.set_backup_every(24).unwrap();
        eng.backup_due();
        eng.upload_due();
        assert!(disk.files.lock().unwrap().is_empty());
        eng.set_webdav(dav_config(DAV, "", true)).unwrap();
        eng.upload_due();
        assert_eq!(disk.files.lock().unwrap().len(), 1);
    }

    #[test]
    fn remote_backup_restores_through_the_same_check() {
        let (_d, eng, _server, disk) = with_dav(false);
        eng.set_theme("light").unwrap();
        eng.upload_backup().unwrap();
        eng.set_theme("dark").unwrap();
        let list = eng.remote_backups().unwrap();
        assert_eq!(list.len(), 1);
        assert!(eng.backups().is_empty(), "立即上传不占本地的 10 份");
        eng.restore_remote(&list[0].name).unwrap();
        assert_eq!(eng.status().theme, "light");
        assert!(eng.status().webdav.is_some(), "恢复不动 WebDAV 的设置");

        eng.set_theme("dark").unwrap();
        for junk in ["", "<html>", r#"{"cantabox_backup":2}"#] {
            let mut files = disk.files.lock().unwrap();
            files.insert(list[0].name.clone(), junk.into());
            drop(files);
            assert!(eng.restore_remote(&list[0].name).is_err(), "{junk}");
        }
        assert!(eng.restore_remote("../settings.json").is_err());
        assert_eq!(eng.status().theme, "dark");
        eng.remove_remote(&list[0].name).unwrap();
        assert_eq!(eng.remote_backups().unwrap(), vec![]);
    }

    /// 服务器收了请求不应答：界面和看护内核照常
    #[test]
    fn slow_server_does_not_hold_the_engine() {
        let (_d, eng) = bare(no_service());
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let server = webdav::testing::serve(move |r| {
            if r.method == "PUT" {
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(20));
            }
            207.into()
        });
        eng.dav_base.set(server.base()).unwrap();
        eng.set_webdav(dav_config(DAV, "hunter2", true)).unwrap();
        eng.set_backup_every(24).unwrap();
        eng.backup_due();
        let e2 = eng.clone();
        let upload = std::thread::spawn(move || e2.upload_due());
        std::thread::sleep(Duration::from_millis(200));
        let t = Instant::now();
        eng.status();
        eng.tick();
        eng.set_theme("light").unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(!upload.is_finished());
        // 传到一半把 WebDAV 删了：结果作废，不留下一条没有主人的错误
        eng.remove_webdav().unwrap();
        release.send(()).unwrap();
        upload.join().unwrap();
        assert_eq!(eng.status().webdav_error, None);
        assert_eq!(eng.chores().saved.upload, None);
    }

    // ---- 定时备份（7e 设计 §5.1）----

    fn no_service() -> ServiceCfg {
        ServiceCfg::noop("/nonexistent/no-service.sock".into())
    }

    /// 同一份数据上的新引擎：托盘重启过
    fn restarted(eng: &Engine) -> Arc<Engine> {
        Engine::with(
            eng.store.clone(),
            Err("测试里没有内核".into()),
            Err("测试里没有 sing-box".into()),
            ProxyCtl::fake(|_, _| Ok(())),
            no_service(),
        )
    }

    /// 当作上次备份是 `hours` 小时之前做的
    fn age_backup(eng: &Engine, hours: u64) {
        let mut c = eng.chores();
        let at = c.saved.backup_at - hours * 3600;
        let name = backup::file_name(at);
        let dir = eng.backups_dir();
        let _ = std::fs::rename(dir.join(&c.saved.backup_file), dir.join(&name));
        (c.saved.backup_at, c.saved.backup_file) = (at, name);
        c.saved.save(eng.store.dir()).unwrap();
    }

    #[test]
    fn scheduled_backup_runs_once_per_period() {
        let (_d, eng) = bare(no_service());
        let count = |e: &Engine| {
            e.backup_due();
            e.backups().len()
        };
        assert_eq!(count(&eng), 0, "缺省是关的");
        assert!(eng.set_backup_every(5).is_err());
        eng.set_backup_every(24).unwrap();
        assert_eq!(eng.status().backup_every_h, 24);
        assert_eq!(count(&eng), 1);

        // 没到点；托盘重启也不多存
        eng.set_theme("light").unwrap();
        assert_eq!(count(&eng), 1);
        assert_eq!(count(&restarted(&eng)), 1);

        // 睡了三天，内容变了：补一份，不是三份
        age_backup(&eng, 72);
        let e2 = restarted(&eng);
        assert_eq!(count(&e2), 2);
        assert_eq!(count(&e2), 2);

        // 到点了但和上一份一样：不存，也不能每 10 秒重新算一遍
        age_backup(&e2, 24);
        assert_eq!(count(&e2), 2);
        assert!(now() - e2.chores().saved.backup_at < 60);

        // 上一份被删掉了：没变也重新存
        age_backup(&e2, 24);
        for f in e2.backups() {
            e2.remove_backup(&f.name).unwrap();
        }
        assert_eq!(count(&e2), 1);
        let file = e2.backups_dir().join(&e2.backups()[0].name);
        assert!(crate::backup::parse(&std::fs::read(file).unwrap()).is_ok());
    }

    /// 覆写坏着时存的备份恢复不了。不能悄悄不备份，也不能每 10 秒试一次
    #[test]
    fn broken_override_is_reported_not_skipped() {
        let (_d, eng) = bare(no_service());
        eng.store.write_override(None, Some("nonsense: 1")).unwrap();
        eng.backup_due();
        assert_eq!(eng.status().backup_error, None, "关着就没有错可报");
        eng.set_backup_every(6).unwrap();
        eng.backup_due();
        assert!(eng.backups().is_empty());
        let e = eng.status().backup_error.expect("要看得见");
        // 这时还没有什么备份文件，说它有问题会让人去找文件
        assert!(e.contains("没有备份") && !e.contains("备份文件"), "{e}");
        assert!(e.contains("nonsense"), "{e}");

        eng.store.write_override(None, Some("dns: {}")).unwrap();
        eng.backup_due();
        assert!(eng.backups().is_empty(), "10 分钟后才再试");
        assert!(eng.status().backup_error.is_some());
        eng.chores().retry_backup_at = Some(Instant::now());
        eng.backup_due();
        assert_eq!(eng.backups().len(), 1);
        assert_eq!(eng.status().backup_error, None);

        // 改设置是用户在场的操作：马上重试；关掉就不再报
        age_backup(&eng, 6);
        eng.store.write_override(None, Some("nonsense: 1")).unwrap();
        eng.backup_due();
        assert!(eng.status().backup_error.is_some());
        eng.store.write_override(None, Some("rules: {}")).unwrap();
        eng.set_backup_every(12).unwrap();
        assert!(eng.chores().retry_backup_at.is_none());
        eng.set_backup_every(0).unwrap();
        assert_eq!(eng.status().backup_error, None);
    }

    /// 名字从窗口来，会拼进路径
    #[test]
    fn backups_are_picked_by_name_only() {
        let (_d, eng) = bare(no_service());
        eng.set_backup_every(24).unwrap();
        eng.backup_due();
        let good = eng.backups()[0].name.clone();
        eng.set_theme("light").unwrap();
        let settings = eng.store.dir().join("settings.json");
        // 内容是好的备份、只是不在那个目录里
        let outside = eng.store.dir().join("x.json");
        eng.backup(&outside).unwrap();
        for name in [
            "../settings.json",
            "../x.json",
            outside.to_str().unwrap(),
            "",
            ".",
            &format!("../backups/{good}"),
            &format!("./{good}"),
            "cantabox-19700101T000000Z.json",
        ] {
            assert!(eng.restore_backup(name).is_err(), "{name}");
            assert!(eng.remove_backup(name).is_err(), "{name}");
        }
        assert!(settings.exists() && outside.exists());
        assert_eq!(eng.status().theme, "light");
        eng.restore_backup(&good).unwrap();
        assert_eq!(eng.status().theme, "dark");
        eng.remove_backup(&good).unwrap();
        assert!(eng.backups().is_empty());
    }
}
