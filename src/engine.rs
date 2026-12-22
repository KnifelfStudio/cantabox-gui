//! 托盘进程的核心：订阅库、内核进程、系统代理的唯一所有者（设计 §4 处理流程、§7）。
//! 所有改动配置的操作都走 `apply`：候选配置 → 自检 → 重载/启动 → 成功才升级为 good.yaml。
use crate::config::{self, RunParams};
use crate::kernel::{self, Flavor, Kernel};
use crate::store::{RunInfo, Settings, Store, SubMeta, random_hex};
use crate::subscription;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub type ProxyFn = Box<dyn Fn(u16, bool) -> Result<(), String> + Send + Sync>;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Status {
    pub running: bool,
    pub error: Option<String>,
    pub controller: String,
    pub secret: String,
    pub mode: String,
    pub system_proxy: bool,
    pub active: Option<String>,
    pub mixed_port: u16,
}

struct Inner {
    kernel: Option<Kernel>,
    params: Option<RunParams>,
    error: Option<String>,
    /// 我们是否已设置系统代理（同时落盘在 run.json，托盘崩溃后下次启动据此恢复）
    proxy_applied: bool,
    tick_at: (Instant, SystemTime),
    retry_update_at: Option<Instant>,
    retry_apply_at: Option<Instant>,
}

pub struct Engine {
    store: Store,
    bin: Result<PathBuf, String>,
    proxy: ProxyFn,
    version: OnceLock<String>,
    inner: Mutex<Inner>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Engine {
    pub fn new(store: Store) -> Arc<Engine> {
        let bin = kernel::find_binary(Flavor::Mihomo, &store);
        Self::with(store, bin, Box::new(crate::sysproxy::set))
    }

    pub fn with(store: Store, bin: Result<PathBuf, String>, proxy: ProxyFn) -> Arc<Engine> {
        let inner = Inner {
            kernel: None,
            params: None,
            error: None,
            proxy_applied: false,
            tick_at: (Instant::now(), SystemTime::now()),
            retry_update_at: None,
            retry_apply_at: None,
        };
        Arc::new(Engine {
            store,
            bin,
            proxy,
            version: OnceLock::new(),
            inner: Mutex::new(inner),
        })
    }

    fn g(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bin(&self) -> Result<&Path, String> {
        self.bin.as_deref().map_err(|e| e.clone())
    }

    fn ua(&self, sub: &SubMeta) -> String {
        sub.ua.clone().unwrap_or_else(|| {
            let v = self.version.get_or_init(|| {
                self.bin()
                    .ok()
                    .and_then(|b| kernel::version(b).ok())
                    .unwrap_or_else(|| "0.0.0".into())
            });
            subscription::default_ua(v)
        })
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

    fn persist_run(&self, g: &Inner) {
        let r = match (&g.kernel, &g.params) {
            (Some(k), Some(p)) => RunInfo {
                pid: k.pid(),
                port: p.controller_port,
                secret: p.secret.clone(),
                proxy_applied: g.proxy_applied,
                relay: None,
                compat: None,
            },
            _ if g.proxy_applied => RunInfo {
                pid: 0,
                port: 0,
                secret: String::new(),
                proxy_applied: true,
                relay: None,
                compat: None,
            },
            _ => return self.store.clear_run(),
        };
        let _ = self.store.save_run(&r);
    }

    fn set_proxy(&self, g: &mut Inner, on: bool) -> Result<(), String> {
        let r = (self.proxy)(self.store.load_settings().mixed_port, on);
        if r.is_ok() {
            g.proxy_applied = on;
        }
        self.persist_run(g);
        r
    }

    /// 内核起来（或接管）后的收尾：落盘运行信息、恢复各组选择、让系统代理与设置一致。
    fn after_start(&self, g: &mut Inner, s: &Settings) {
        self.persist_run(g);
        if let (Some(k), Some(m)) = (
            &g.kernel,
            s.active.as_deref().and_then(|id| self.find_sub(id)),
        ) {
            for (group, name) in &m.selected {
                let _ = k.api.select(group, name); // 组或节点已不存在是正常的
            }
        }
        if s.system_proxy != g.proxy_applied
            && let Err(e) = self.set_proxy(g, s.system_proxy)
        {
            eprintln!("cantabox-gui: 设置系统代理失败: {e}");
        }
    }

    pub fn start(&self) -> Result<(), String> {
        let mut g = self.g();
        let s = self.store.load_settings();
        if let Some(info) = self.store.load_run() {
            g.proxy_applied = info.proxy_applied;
            if let Some(k) = Kernel::adopt(&crate::store::ProcRef {
                pid: info.pid,
                port: info.port,
                secret: info.secret.clone(),
            }) {
                g.params = Some(RunParams {
                    controller_port: info.port,
                    secret: info.secret,
                });
                g.kernel = Some(k);
                self.after_start(&mut g, &s);
                return Ok(());
            }
            if info.proxy_applied {
                let _ = self.set_proxy(&mut g, false); // 内核已不在，别让系统代理指向空端口
            }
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
                    g.retry_apply_at = Some(Instant::now() + Duration::from_secs(60));
                    if self.store.load_settings().system_proxy || g.proxy_applied {
                        let _ = self.set_proxy(g, false);
                    }
                }
            }
        }
        r
    }

    fn try_apply(&self, g: &mut Inner) -> Result<(), String> {
        let s = self.store.load_settings();
        let id = s.active.clone().ok_or("没有激活的订阅")?;
        let body = self
            .store
            .read_body(&id)
            .map_err(|e| format!("读取订阅失败：{e}"))?;
        let bin = self.bin()?.to_path_buf();
        let home = self.store.mihomo_dir();
        let running = Self::running(g);
        // 内核在跑就沿用它的控制接口与密钥，重载时不改监听
        let params = match (&g.params, running) {
            (Some(p), true) => p.clone(),
            _ => RunParams {
                controller_port: kernel::free_port(),
                secret: random_hex(16),
            },
        };
        let (cand, good, log) = (
            home.join("candidate.yaml"),
            home.join("good.yaml"),
            home.join("mihomo.log"),
        );
        std::fs::write(&cand, config::build(&body, &s, &params)?)
            .map_err(|e| format!("写候选配置失败：{e}"))?;
        kernel::check(Flavor::Mihomo, &bin, &home, &cand)?;
        if running {
            g.kernel.as_ref().unwrap().api.reload(&cand)?;
        } else {
            let _ = std::fs::write(&log, ""); // ponytail: 日志每次启动截断；日志页（第四阶段）再做轮转
            match Kernel::spawn(Flavor::Mihomo, &bin, &home, &cand, &params, &log) {
                Ok(k) => {
                    g.kernel = Some(k);
                    g.params = Some(params);
                }
                Err(e) => {
                    // 新配置起不来：换回上一份能用的
                    if good.exists()
                        && let Ok(k) =
                            Kernel::spawn(Flavor::Mihomo, &bin, &home, &good, &params, &log)
                    {
                        g.kernel = Some(k);
                        g.params = Some(params);
                        self.after_start(g, &s);
                    }
                    return Err(e);
                }
            }
        }
        std::fs::rename(&cand, &good).map_err(|e| format!("保存可用配置失败：{e}"))?;
        self.after_start(g, &s);
        Ok(())
    }

    fn proxy_port(&self) -> Option<u16> {
        Self::running(&mut self.g()).then(|| self.store.load_settings().mixed_port)
    }

    pub fn add_sub(&self, name: &str, url: &str, ua: Option<String>) -> Result<String, String> {
        let mut m = SubMeta {
            id: random_hex(4),
            name: name.trim().to_string(),
            url: url.trim().to_string(),
            kind: "mihomo".into(),
            ua,
            updated_at: now(),
            interval_h: 24,
            used: None,
            total: None,
            expire: None,
            selected: Default::default(),
        };
        let f = subscription::fetch(&m.url, &self.ua(&m), self.proxy_port())?;
        subscription::check_clash(&f.body)?;
        if m.name.is_empty() {
            m.name = f
                .title
                .clone()
                .unwrap_or_else(|| subscription::host_of(&m.url));
        }
        m.interval_h = f.interval_h.unwrap_or(24);
        (m.used, m.total, m.expire) = (f.used, f.total, f.expire);
        self.store
            .save_sub(&m, Some(&f.body))
            .map_err(|e| format!("保存订阅失败：{e}"))?;
        if self.store.load_settings().active.is_none() {
            self.activate(&m.id)?;
        }
        Ok(m.id)
    }

    /// 拉取在锁外进行；任何一步失败都保持本地原样。
    pub fn update_sub(&self, id: &str) -> Result<(), String> {
        let old = self.find_sub(id).ok_or("订阅不存在")?;
        let old_body = self.store.read_body(id).ok();
        let f = subscription::fetch(&old.url, &self.ua(&old), self.proxy_port())?;
        subscription::check_clash(&f.body)?;
        let mut m = old.clone();
        m.updated_at = now();
        m.interval_h = f.interval_h.unwrap_or(m.interval_h);
        (m.used, m.total, m.expire) = (
            f.used.or(m.used),
            f.total.or(m.total),
            f.expire.or(m.expire),
        );
        self.store
            .save_sub(&m, Some(&f.body))
            .map_err(|e| format!("保存订阅失败：{e}"))?;
        if self.store.load_settings().active.as_deref() == Some(id) {
            let mut g = self.g();
            if let Err(e) = self.apply_locked(&mut g) {
                // 新内容内核不接受：换回更新前的订阅
                let _ = self.store.save_sub(&old, old_body.as_deref());
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn activate(&self, id: &str) -> Result<(), String> {
        self.find_sub(id).ok_or("订阅不存在")?;
        let mut g = self.g();
        let mut s = self.store.load_settings();
        let prev = s.active.replace(id.to_string());
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        let r = self.apply_locked(&mut g);
        if r.is_err() {
            s.active = prev;
            let _ = self.store.save_settings(&s);
        }
        r
    }

    pub fn remove_sub(&self, id: &str) -> Result<(), String> {
        if self.store.load_settings().active.as_deref() == Some(id) {
            return Err("正在使用的订阅不能删除，请先切换到别的订阅".into());
        }
        self.store.remove_sub(id);
        Ok(())
    }

    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        if !["rule", "global", "direct"].contains(&mode) {
            return Err(format!("未知模式：{mode}"));
        }
        let mut s = self.store.load_settings();
        s.mode = mode.to_string();
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        match &self.g().kernel {
            Some(k) => k.api.set_mode(mode),
            None => Ok(()),
        }
    }

    /// 内核没在跑时只记设置，内核起来后由 `after_start` 应用。
    pub fn set_system_proxy(&self, on: bool) -> Result<(), String> {
        let mut s = self.store.load_settings();
        s.system_proxy = on;
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        let mut g = self.g();
        if Self::running(&mut g) {
            self.set_proxy(&mut g, on)
        } else {
            Ok(())
        }
    }

    /// 切换节点必须经托盘：mihomo 缓存按组名区分，多订阅会互相覆盖（设计 §7）。
    pub fn select(&self, group: &str, name: &str) -> Result<(), String> {
        let g = self.g();
        g.kernel
            .as_ref()
            .ok_or("内核未运行")?
            .api
            .select(group, name)?;
        if let Some(mut m) = self
            .store
            .load_settings()
            .active
            .as_deref()
            .and_then(|id| self.find_sub(id))
        {
            m.selected.insert(group.to_string(), name.to_string());
            self.store.save_sub(&m, None).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn status(&self) -> Status {
        let mut g = self.g();
        let running = Self::running(&mut g);
        let s = self.store.load_settings();
        Status {
            running,
            error: g.error.clone(),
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
        }
    }

    pub fn subs(&self) -> Vec<SubMeta> {
        self.store.list_subs()
    }

    /// 托盘每 10 秒调用：看护内核、按间隔更新订阅（设计 §6 内核看护、§4）。
    pub fn tick(&self) {
        let due = {
            let mut g = self.g();
            let (mono, wall) = g.tick_at;
            g.tick_at = (Instant::now(), SystemTime::now());
            // 刚唤醒：挂钟走了而单调时钟没走（macOS/Linux 的单调时钟睡眠时暂停）
            let slept = g.tick_at.1.duration_since(wall).unwrap_or_default()
                > mono.elapsed() + Duration::from_secs(5);
            let s = self.store.load_settings();
            if s.active.is_some() && self.bin.is_ok() {
                let healthy = Self::running(&mut g)
                    && (!slept || g.kernel.as_ref().is_some_and(|k| k.api.alive()));
                let may_retry = g.retry_apply_at.is_none_or(|t| Instant::now() >= t);
                if !healthy && may_retry {
                    if let Some(mut k) = g.kernel.take() {
                        k.stop();
                    }
                    let _ = self.apply_locked(&mut g); // ponytail: 内核没起来时 60 秒重试一次；要指数退避再改这里
                }
            }
            let retry_ok = g.retry_update_at.is_none_or(|t| Instant::now() >= t);
            s.active
                .as_deref()
                .and_then(|id| self.find_sub(id))
                .filter(|m| retry_ok && m.updated_at + m.interval_h * 3600 < now())
                .map(|m| m.id)
        };
        if let Some(id) = due
            && let Err(e) = self.update_sub(&id)
        {
            eprintln!("cantabox-gui: 自动更新订阅失败: {e}");
            self.g().retry_update_at = Some(Instant::now() + Duration::from_secs(600));
        }
    }

    pub fn shutdown(&self) {
        let mut g = self.g();
        if let Some(mut k) = g.kernel.take() {
            k.stop();
        }
        if g.proxy_applied {
            let _ = self.set_proxy(&mut g, false);
        }
        g.params = None;
        self.store.clear_run();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::free_port;
    use crate::store::{RunInfo, Settings, Store};
    use std::io::{Read, Write};
    use std::net::TcpListener;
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

    /// 本地假订阅服务：内容可随时替换
    fn serve(body: &str) -> (String, Arc<Mutex<String>>) {
        let body = Arc::new(Mutex::new(body.to_string()));
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/sub", l.local_addr().unwrap().port());
        let b = body.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let mut c = c.unwrap();
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf);
                let body = b.lock().unwrap().clone();
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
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

    fn engine_on(store: &Store, bin: &Path, calls: &Calls) -> Arc<Engine> {
        let c = calls.clone();
        Engine::with(
            store.clone(),
            Ok(bin.to_path_buf()),
            Box::new(move |p, on| {
                c.lock().unwrap().push((p, on));
                Ok(())
            }),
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

    #[test]
    fn first_sub_activates_and_runs() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("机场", &url, None).unwrap();
        let s = t.eng.status();
        assert!(s.running, "{:?}", s.error);
        assert_eq!(s.active, Some(id));
        assert_eq!(t.eng.subs()[0].name, "机场");
    }

    #[test]
    fn wrong_type_does_not_overwrite() {
        let Some(t) = t() else { return };
        let (url, body) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, None).unwrap();
        *body.lock().unwrap() = "{\"outbounds\":[]}".into();
        assert!(t.eng.update_sub(&id).unwrap_err().contains("换订阅类型"));
        assert_eq!(t.store.read_body(&id).unwrap(), GOOD);
        assert!(
            t.eng.add_sub("y", &url, None).is_err(),
            "类型不对时不应保存新订阅"
        );
        assert_eq!(t.eng.subs().len(), 1);
    }

    #[test]
    fn bad_candidate_keeps_old_config() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, None).unwrap();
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
        let id = t.eng.add_sub("x", &url, None).unwrap();
        // 合法 Clash 但内核自检不过：策略组引用了不存在的节点
        *body.lock().unwrap() =
            "proxies: []\nproxy-groups:\n  - {name: P, type: select, proxies: [nope]}\n".into();
        assert!(t.eng.update_sub(&id).is_err());
        assert_eq!(t.store.read_body(&id).unwrap(), GOOD);
        assert!(t.eng.status().running);
    }

    #[test]
    fn same_group_selection_isolated() {
        let Some(t) = t() else { return };
        let (u1, _) = serve(GOOD);
        let (u2, _) = serve(GOOD_BA);
        let s1 = t.eng.add_sub("one", &u1, None).unwrap();
        t.eng.select("PROXY", "b").unwrap();
        let s2 = t.eng.add_sub("two", &u2, None).unwrap();
        t.eng.activate(&s2).unwrap();
        assert_eq!(now_of(&t, "PROXY"), "b", "订阅二默认第一项是 b");
        t.eng.select("PROXY", "a").unwrap();
        t.eng.activate(&s1).unwrap();
        assert_eq!(now_of(&t, "PROXY"), "b");
        t.eng.activate(&s2).unwrap();
        assert_eq!(now_of(&t, "PROXY"), "a");
    }

    #[test]
    fn adopts_running_kernel_after_tray_killed() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, None).unwrap();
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
        t.eng.add_sub("x", &url, None).unwrap();
        let pid = t.eng.inner.lock().unwrap().kernel.as_ref().unwrap().pid();
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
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

    #[test]
    fn stale_proxy_marker_cleared_on_start() {
        let Some(t) = t() else { return };
        t.store
            .save_run(&RunInfo {
                pid: 0,
                port: 0,
                secret: String::new(),
                proxy_applied: true,
                relay: None,
                compat: None,
            })
            .unwrap();
        t.eng.start().unwrap();
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(false));
        assert!(t.store.load_run().is_none());
    }

    #[test]
    fn proxy_follows_setting_and_shutdown_turns_it_off() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, None).unwrap();
        t.eng.set_system_proxy(true).unwrap();
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(true));
        t.eng.shutdown();
        assert_eq!(t.calls.lock().unwrap().last().map(|c| c.1), Some(false));
        assert!(!t.eng.status().running);
    }
}
