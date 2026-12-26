//! 托盘进程的核心：订阅库、内核进程、系统代理的唯一所有者（设计 §4 处理流程、§7）。
//! 所有改动配置的操作都走 `apply`：候选配置 → 自检 → 重载/启动 → 成功才升级为“可用配置”。
//! 可用配置只存当前这一种：mihomo 的 good.yaml（兼容模式连同 singbox/good.json），或 singbox/main-good.json。
mod apply;
mod backups;
mod chores;
mod custom;
mod host;
mod net;
mod nodes;
mod prefs;
mod rules;
mod run;
mod status;
mod subs;
#[cfg(test)]
mod testing;
mod tun;
mod updates;

use crate::config::RunParams;
use crate::i18n::localize;
use crate::kernel::{self, Fault, Flavor, Kernel};
use crate::platform::sysproxy;
use crate::store::{Settings, Store, SubMeta};
use crate::update::{Watch, upgrade};
use chores::Chores;
use custom::Custom;
use host::host;
use rules::Undo;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use subs::ImportSlot;
use updates::Releases;

pub use custom::ScriptInfo;
pub use host::{ProxyCtl, ServiceCfg};
pub use rules::{NewRule, RuleBook};
pub use status::{ConfigView, KernelInfo, Status};
pub use subs::{Added, PendingImport, SubEdit};
pub use updates::{APP, Download, GEO, UpdateCheck};

/// sing-box 当主内核时的可用配置（在 `singbox_dir` 下）
const SB_GOOD: &str = "main-good.json";

/// 记下来的错误按现在的语言说
fn said(e: &Option<String>) -> Option<String> {
    e.as_deref().map(localize)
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

    fn chores(&self) -> MutexGuard<'_, ChoreState> {
        self.chores.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 写不了也照常继续：记在内存里了，最坏是重启后多做一次
    fn save_chores(&self, c: &ChoreState) {
        if let Err(e) = c.saved.save(self.store.dir()) {
            eprintln!("cantabox-gui: 写 chores.json 失败: {e}");
        }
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

    fn proxy_port(&self) -> Option<u16> {
        Self::running(&mut self.g()).then(|| self.store.load_settings().mixed_port)
    }

    /// 用户操作失败时改回一项设置。重新读一遍再改，不写回操作开头读到的那份：只改回这一项，
    /// 别的设置以磁盘上的为准（失败路径上的应用可能要几十秒；写设置的路径现在都在引擎锁里，这里是多一层保险）
    fn revert_setting(&self, f: impl FnOnce(&mut Settings)) -> Settings {
        let mut s = self.store.load_settings();
        f(&mut s);
        let _ = self.store.save_settings(&s);
        s
    }

    /// 内核用不着的偏好，只落盘
    fn set_pref(&self, f: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let _g = self.g(); // 见 set_mode
        let mut s = self.store.load_settings();
        f(&mut s);
        self.store.save_settings(&s).map_err(|e| e.to_string())
    }
}
