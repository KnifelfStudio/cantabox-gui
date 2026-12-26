//! 内核进程：起、停、接管。TUN 开着时内核跑在服务里，同一个 `Kernel` 两种都管。
use super::{Api, Flavor, quiet, tail, wait_entry_free};
use crate::config::RunParams;
use crate::service::{self, Req, Resp, ServiceState};
use crate::store::ProcRef;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::build;
    use crate::kernel::tests::{Stopped, bin, env, singbox};
    use crate::kernel::{check, free_port};

    thread_local! {
        /// `terminate` 收到过的 pid。stop 都在测试自己的线程里跑，按线程记录就不会和别的测试串；
        /// 不能靠替换 PATH 里的 `kill`：多线程下改环境变量会互相干扰
        pub(super) static SIGNALLED: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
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
