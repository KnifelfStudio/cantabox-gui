//! 开关 TUN，装、卸、更新服务。授权框可能一直开着，都在引擎锁外等。
use super::Engine;
use crate::service::{self, Req, ServiceState};
use std::sync::MutexGuard;

impl Engine {
    /// 用户触发的开关在动内核之前就失败（取消授权、装不上、服务属于别人）：这些路径不经 `apply_locked`，
    /// 不记下来的话状态头看不到，只剩 stderr（从 Finder/launchd 启动时看不见）。
    /// 设计 §4.3/§4.5 要求“错误可见，不算悄悄退回”。取锁只为这一次赋值，调用时不能还持着引擎锁
    fn note_error(&self, e: String) -> String {
        self.g().error = Some(e.clone().into());
        e
    }

    pub(super) fn toggle_guard(&self) -> Result<MutexGuard<'_, ()>, String> {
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
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;
    use crate::engine::ServiceCfg;
    use crate::engine::testing::{
        Down, GOOD, SUPERSET, bare, engine_changing_mode_on_proxy_off, engine_with_sb,
        main_in_service, mihomo_pid, port_open, proxy_on, relay_pid, serve, t, t2, with_svc,
    };
    #[cfg(unix)]
    use crate::engine::testing::{StopSvc, svc_status, t_svc, tun_setting};
    #[cfg(unix)]
    use crate::kernel::free_port;
    #[cfg(unix)]
    use crate::service::Resp;
    #[cfg(unix)]
    use crate::store::Settings;
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // ---- set_tun / uninstall_service（3a 设计 §4.3 失败规则、§4.5）----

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
}
