//! 内核、地理数据、应用自己的更新，和下载进度。
use super::{Engine, Inner, SB_GOOD, chores, now};
use crate::kernel::{self, Flavor, Kernel};
use crate::service::{self, ServiceState};
use crate::store::Settings;
use crate::update::{self, AppCheck, Source, Stop, Watch, geo, upgrade};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

/// 正在下载的（操作反馈设计 §11）
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Download {
    /// 内核的名字、`APP` 或 `GEO`
    pub what: String,
    pub done: u64,
    /// 0 = 还不知道
    pub total: u64,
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

/// 查更新的结果、下载进度里应用自己叫什么
pub const APP: &str = "CantaBox";
/// 下载进度里地理数据叫什么
pub const GEO: &str = "geo";
/// 自动检查更新：每天一次；没查成，多久之后再试
const CHECK_EVERY: u64 = 86400;
const CHECK_RETRY: Duration = Duration::from_secs(3600);

impl Engine {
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
    pub(super) fn updates(&self, s: &Settings) -> Vec<(String, String)> {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::webdav;
    #[cfg(unix)]
    use crate::backup::webdav::testing::Server;
    use crate::engine::ProxyCtl;
    #[cfg(unix)]
    use crate::engine::ServiceCfg;
    #[cfg(unix)]
    use crate::engine::testing::{
        Down, GOOD, SUPERSET, engine_at, main_in_service, main_pid, now_of, port_open, relay_pid,
        svc_engine, svc_status, t_svc, t2, test_singbox, with_svc,
    };
    use crate::engine::testing::{T, bare, mihomo_pid, no_service, restarted, serve, t};
    #[cfg(unix)]
    use crate::kernel::pid_alive;
    use crate::store::Store;
    #[cfg(unix)]
    use crate::update::testing::why;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;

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
}
