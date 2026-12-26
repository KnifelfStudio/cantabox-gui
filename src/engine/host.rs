//! 引擎改整台机器的两条路：系统代理和 TUN 服务。做成能换的，开发实例和测试不碰本机。
use crate::kernel::{self, Flavor};
use crate::platform::sysproxy;
use crate::service::{self, ServiceState};
use crate::store::Store;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type SetProxy = Box<dyn Fn(u16, bool, &[String]) -> Result<(), String> + Send + Sync>;
type ProxyNow = Box<dyn Fn(u16, bool) -> Option<sysproxy::Now> + Send + Sync>;

/// 系统代理怎么设、现在是什么样（`sysproxy::set`、`sysproxy::now`）。注入，测试换成假的
pub struct ProxyCtl {
    pub set: SetProxy,
    pub now: ProxyNow,
}

impl ProxyCtl {
    pub(super) fn system() -> ProxyCtl {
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
pub(super) fn host(store: &Store, dev: bool, proxy: ProxyCtl) -> (ProxyCtl, ServiceCfg) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testing::Calls;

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
}
