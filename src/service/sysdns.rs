//! TUN 开着时的系统 DNS（macOS）。系统 DNS 是路由器这类局域网地址时，查询按直连路由走物理网卡，
//! 进不了 TUN，`dns-hijack` 收不到，应用拿到的是污染结果。所以开 TUN 时把它换成一个公网地址
//! （查询走 TUN 默认路由、被内核劫持），关掉时还原。由 TUN 服务（root）调用。
use crate::platform::sysproxy::macos_services;
use crate::store::write_private;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

/// 换上去的地址。任何公网地址都行（反正被劫持）；用真实可用的公共 DNS，万一没还原成网络也还能用
pub const HIJACKED: &str = "223.5.5.5";

/// 跑一次 `networksetup`，成功返回标准输出。测试换成假的
pub type Run = Arc<dyn Fn(&[&str]) -> Result<String, String> + Send + Sync>;

/// 服务名 → 原来手动设置的 DNS（空 = 没设置，用路由器下发的）
type Saved = BTreeMap<String, Vec<String>>;

/// 所有启用的网络服务都换上 `HIJACKED`，原值记进 `backup`。一个都没换成才算失败
// ponytail: TUN 开着时新增的网络服务（新插的网卡）不会换，重开一次 TUN 即可；要跟上得监听网络变化
pub fn set(run: &Run, backup: &Path) -> Result<(), String> {
    let mut saved = load(backup);
    let (mut changed, mut failed) = (false, None);
    for svc in services(run)? {
        let r = get(run, &svc).and_then(|cur| {
            // 已经是劫持地址（上次没还原就被杀了）：备份里的原值不能被它盖掉
            if cur == [HIJACKED] {
                return Ok(());
            }
            saved.insert(svc.clone(), cur);
            save(backup, &saved)?; // 先记下再改，中途被杀也还原得回来
            put(run, &svc, &[HIJACKED.into()])
        });
        match r {
            Ok(()) => changed = true,
            Err(e) => failed = Some(e),
        }
    }
    match failed {
        Some(e) if !changed => Err(e),
        _ => Ok(()),
    }
}

/// 按 `backup` 还原。没有备份什么都不做。还原不了的留在备份里，下次再试
pub fn restore(run: &Run, backup: &Path) -> Result<(), String> {
    let saved = load(backup);
    if saved.is_empty() {
        return Ok(());
    }
    let present = services(run)?;
    let (mut left, mut failed) = (Saved::new(), None);
    for (svc, original) in saved {
        // 服务暂时被停用或拔掉：没处可写，留着
        if !present.contains(&svc) {
            left.insert(svc, original);
            continue;
        }
        let r = get(run, &svc).and_then(|cur| {
            // 别人（用户、别的代理软件）改过的不动
            if cur == [HIJACKED] {
                put(run, &svc, &original)
            } else {
                Ok(())
            }
        });
        if let Err(e) = r {
            left.insert(svc, original);
            failed = Some(e);
        }
    }
    if left.is_empty() {
        std::fs::remove_file(backup).map_err(|e| e.to_string())?;
    } else {
        save(backup, &left)?;
    }
    failed.map_or(Ok(()), Err)
}

fn services(run: &Run) -> Result<Vec<String>, String> {
    Ok(macos_services(&run(&["-listallnetworkservices"])?))
}

/// 没设置时输出的是一句话而不是地址，按“能不能当 IP 解析”过滤；IPv6 可能带 `%网卡`
fn get(run: &Run, svc: &str) -> Result<Vec<String>, String> {
    Ok(run(&["-getdnsservers", svc])?
        .lines()
        .map(str::trim)
        .filter(|l| {
            l.split('%')
                .next()
                .is_some_and(|a| a.parse::<IpAddr>().is_ok())
        })
        .map(String::from)
        .collect())
}

fn put(run: &Run, svc: &str, servers: &[String]) -> Result<(), String> {
    let mut args = vec!["-setdnsservers", svc];
    if servers.is_empty() {
        args.push("Empty");
    }
    args.extend(servers.iter().map(String::as_str));
    run(&args).map(drop)
}

/// 读不出（没有、写坏了）当作没有备份
fn load(backup: &Path) -> Saved {
    std::fs::read(backup)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save(backup: &Path, saved: &Saved) -> Result<(), String> {
    let b = serde_json::to_vec(saved).map_err(|e| e.to_string())?;
    write_private(backup, &b).map_err(|e| {
        trf!(
            "无法保存原来的 DNS 设置：{e}",
            "Cannot save the previous DNS settings: {e}"
        )
    })
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    /// 内存里的 `networksetup`
    #[derive(Default)]
    pub struct Fake {
        /// 服务名 → DNS（空 = 没手动设置）
        pub dns: Mutex<BTreeMap<String, Vec<String>>>,
        /// 改这些服务会失败
        pub broken: Mutex<BTreeSet<String>>,
    }

    impl Fake {
        pub fn new(services: &[(&str, &[&str])]) -> Arc<Fake> {
            let f = Fake::default();
            for (name, dns) in services {
                f.put(name, dns);
            }
            Arc::new(f)
        }

        pub fn put(&self, name: &str, dns: &[&str]) {
            let v = dns.iter().map(|s| s.to_string()).collect();
            self.dns.lock().unwrap().insert(name.into(), v);
        }

        pub fn get(&self, name: &str) -> Vec<String> {
            self.dns.lock().unwrap()[name].clone()
        }

        pub fn run(self: &Arc<Fake>) -> Run {
            let f = self.clone();
            Arc::new(move |args: &[&str]| {
                let mut dns = f.dns.lock().unwrap();
                match args {
                    ["-listallnetworkservices"] => Ok(dns.keys().fold(
                        "An asterisk (*) denotes that a network service is disabled.\n*Off\n"
                            .into(),
                        |out: String, k| out + k + "\n",
                    )),
                    ["-getdnsservers", s] => match dns.get(*s) {
                        None => Err(format!("{s} is not a recognized network service.")),
                        Some(v) if v.is_empty() => {
                            Ok(format!("There aren't any DNS Servers set on {s}.\n"))
                        }
                        Some(v) => Ok(v.join("\n") + "\n"),
                    },
                    ["-setdnsservers", s, rest @ ..] => {
                        if f.broken.lock().unwrap().contains(*s) {
                            return Err(format!("cannot change {s}"));
                        }
                        let v = match rest {
                            ["Empty"] => vec![],
                            v => v.iter().map(|x| x.to_string()).collect(),
                        };
                        dns.insert((*s).into(), v);
                        Ok(String::new())
                    }
                    other => panic!("没料到的命令：{other:?}"),
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Fake;
    use super::*;

    const DHCP: &[&str] = &[];
    const MANUAL: &[&str] = &["1.1.1.1", "fe80::1%en0"];

    fn fake() -> (tempfile::TempDir, std::path::PathBuf, Arc<Fake>) {
        let d = tempfile::tempdir().unwrap();
        let backup = d.path().join("dns.json");
        (d, backup, Fake::new(&[("Wi-Fi", DHCP), ("LAN", MANUAL)]))
    }

    /// 开 TUN → 全部指向劫持地址；关掉 → 各自回原样。连开两次（崩溃后残留）不能把原值记成劫持地址
    #[test]
    fn set_then_restore_gets_originals_back() {
        for times in [1, 2] {
            let (_d, backup, f) = fake();
            for _ in 0..times {
                set(&f.run(), &backup).unwrap();
            }
            assert_eq!(f.get("Wi-Fi"), [HIJACKED], "开 {times} 次");
            assert_eq!(f.get("LAN"), [HIJACKED], "开 {times} 次");
            restore(&f.run(), &backup).unwrap();
            assert_eq!(f.get("Wi-Fi"), DHCP, "开 {times} 次");
            assert_eq!(f.get("LAN"), MANUAL, "开 {times} 次");
            assert!(!backup.exists(), "还原完删掉备份");
        }
    }

    /// 开着 TUN 时用户或别的软件改过的，不覆盖回去
    #[test]
    fn restore_leaves_changes_made_by_others() {
        let (_d, backup, f) = fake();
        set(&f.run(), &backup).unwrap();
        f.put("Wi-Fi", &["9.9.9.9"]);
        restore(&f.run(), &backup).unwrap();
        assert_eq!(f.get("Wi-Fi"), ["9.9.9.9"]);
        assert_eq!(f.get("LAN"), MANUAL);
    }

    #[test]
    fn restore_without_backup_touches_nothing() {
        let (_d, backup, f) = fake();
        f.put("Wi-Fi", &[HIJACKED]); // 用户自己就设的这个地址
        restore(&f.run(), &backup).unwrap();
        assert_eq!(f.get("Wi-Fi"), [HIJACKED]);
    }

    /// 个别服务改不动不耽误别的；一个都改不动才报错（否则 TUN 看着开了、域名全错）
    #[test]
    fn set_fails_only_when_nothing_changes() {
        for (broken, ok) in [(&["LAN"][..], true), (&["LAN", "Wi-Fi"][..], false)] {
            let (_d, backup, f) = fake();
            f.broken
                .lock()
                .unwrap()
                .extend(broken.iter().map(|s| s.to_string()));
            assert_eq!(set(&f.run(), &backup).is_ok(), ok, "{broken:?}");
        }
    }

    #[test]
    fn failed_restore_is_retried() {
        let (_d, backup, f) = fake();
        set(&f.run(), &backup).unwrap();
        f.broken.lock().unwrap().insert("LAN".into());
        restore(&f.run(), &backup).unwrap_err();
        assert_eq!(f.get("Wi-Fi"), DHCP, "别的服务照样还原");
        f.broken.lock().unwrap().clear();
        restore(&f.run(), &backup).unwrap();
        assert_eq!(f.get("LAN"), MANUAL);
    }
}
