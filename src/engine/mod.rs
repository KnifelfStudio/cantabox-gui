//! 托盘进程的核心：订阅库、内核进程、系统代理的唯一所有者（设计 §4 处理流程、§7）。
//! 所有改动配置的操作都走 `apply`：候选配置 → 自检 → 重载/启动 → 成功才升级为“可用配置”。
//! 可用配置只存当前这一种：mihomo 的 good.yaml（兼容模式连同 singbox/good.json），或 singbox/main-good.json。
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

use crate::config::relay::RelayParams;
use crate::config::{self, RunParams};
use crate::i18n::localize;
use crate::kernel::{self, Fault, Flavor, Kernel};
use crate::platform::sysproxy;
use crate::store::{Settings, Store, SubMeta, random_hex, write_private};
use crate::update::{Watch, upgrade};
use chores::Chores;
use custom::Custom;
use host::host;
use rules::Undo;
use run::singbox_run_params;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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

fn new_config() -> &'static str {
    tr!("新的配置", "The new config")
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

    /// 在跑的 mihomo 听的端口与设置一致。不一致也只能停旧起新：热重载时端口绑不上它照样回成功，
    /// 起之前才查得准（主设计 §4）；关掉局域网时，已经连进来的设备也要断
    fn same_entries(&self, s: &Settings) -> bool {
        let entries = |config: &str| config::entries(Flavor::Mihomo, config);
        let good = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        let want = config::build("{}", s, &RunParams::default());
        want.is_ok_and(|w| entries(&w) == entries(&good.unwrap_or_default()))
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

    /// 内核用不着的偏好，只落盘
    fn set_pref(&self, f: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let _g = self.g(); // 见 set_mode
        let mut s = self.store.load_settings();
        f(&mut s);
        self.store.save_settings(&s).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testing::{
        GOOD, NAIVE, SB, SUPERSET, engine_with_sb, main_of, mihomo_pid, now_of, port_open,
        relay_creds, relay_pid, sb_unstartable, serve, socks_auth, t, t2,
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
