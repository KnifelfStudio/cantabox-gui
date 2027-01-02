//! 本地、定时、WebDAV 备份与恢复。
use super::nodes::{close_conns, direct_to_cut, leftover_direct};
use super::{CHORE_RETRY, Engine, SB_GOOD, chores, now};
use crate::backup::webdav::{self, Dav};
use crate::backup::{self, Backup};
use crate::kernel;
use crate::store::{BACKUP_EVERY, PortKind, Secret, write_private};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// 填过的 WebDAV。密码不给窗口
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DavInfo {
    pub url: String,
    pub user: Secret,
    pub auto: bool,
}

impl Engine {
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

    fn backups_dir(&self) -> PathBuf {
        self.store.dir().join("backups")
    }

    /// 现在就存一份（MCP 的“新建备份”），和定时的那份一样处理
    pub fn backup_now(&self) -> Result<(), String> {
        self.back_up()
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
        let before = backup::export(&self.store)?;
        let kept = self.store.dir().join("before-restore.json");
        write_private(&kept, &before).map_err(|e| {
            trf!(
                "恢复前保存当前数据失败：{e}",
                "Cannot save the current data before restoring: {e}"
            )
        })?;
        let local = self.store.load_settings();
        if let Err(e) = backup::write(&self.store, &new) {
            return Err(match backup::undo(&self.store, &before) {
                Ok(()) => trf!(
                    "没有恢复，数据还是原来的：{e}",
                    "Not restored; your data is unchanged: {e}"
                ),
                Err(_) => trf!(
                    "恢复到一半失败，原来的数据也没能全部换回：{e}。完整的一份在 {}，解决后可以从它恢复",
                    "The restore failed halfway and your previous data could not be fully put back: {e}. A complete copy is in {}; restore from it once the problem is fixed",
                    kept.display()
                ),
            });
        }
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
            let proxied = self.sysproxy_port().is_some();
            if proxied {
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
        let now = self.store.load_settings().leftover_udp;
        let api = direct_to_cut(&g, &local.leftover_udp, &now);
        drop(g);
        // 同 `set_leftover_udp`：这是防泄漏，断不开不算恢复失败
        if let Some(api) = api {
            let _ = close_conns(&api, leftover_direct);
        }
        taken.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::webdav::testing::{Disk, Server};
    use crate::engine::testing::{
        GOOD, GOOD_BA, NAIVE, T, bare, direct_udp, main_pid, no_service, now_of, open_port,
        restarted, serve, t,
    };
    use crate::kernel::{bind_soon, free_port};
    use crate::store::{Settings, Store};
    use std::net::{TcpListener, UdpSocket};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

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

    /// 恢复出来的备份把“直连”换掉了（老备份没有这一项，读成拦截）：热重载不碰已经建好的会话，
    /// 不断掉的话真实 IP 还在往外走。端口被占、只恢复了别的时也一样
    #[test]
    fn restore_cuts_udp_that_was_going_direct() {
        for port_taken in [false, true] {
            let Some(t) = t() else { return };
            let reaches = direct_udp(&t);
            let file = t.store.dir().join("x.json");
            t.eng.backup(&file).unwrap();
            let mut old: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let settings = old["settings"].as_object_mut().unwrap();
            assert!(settings.remove("leftover_udp").is_some());
            let other = port_taken.then(|| {
                let l = TcpListener::bind("127.0.0.1:0").unwrap();
                settings["mixed_port"] = l.local_addr().unwrap().port().into();
                l
            });
            std::fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
            assert!(reaches(b'1'), "选了直连却没出去");
            let r = t.eng.restore(&file);
            assert_eq!(r.is_err(), other.is_some(), "{r:?}");
            assert!(!reaches(b'2'), "恢复后还在直连，端口被占：{port_taken}");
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

    /// 恢复写到一半失败（磁盘满、文件写不进去）：换回原来的，不能剩一半新一半旧。
    /// 换也换不回去的，告诉用户完整的一份在哪
    #[test]
    fn half_done_restore_is_rolled_back() {
        const NEW: &str = "cccccccc";
        let fill = |store: &Store, id: &str, script: &str| {
            let sub: crate::store::SubMeta = serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "url": "https://h.example/x", "kind": "mihomo", "updated_at": 0
            }))
            .unwrap();
            store.save_sub(&sub, Some(GOOD)).unwrap();
            std::fs::write(store.script_file(script).unwrap(), "// x").unwrap();
            let meta = crate::store::ScriptMeta {
                id: script.into(),
                name: "s".into(),
                on: true,
            };
            let settings = Settings {
                active: Some(id.into()),
                scripts: Some(vec![meta]),
                ..Default::default()
            };
            store.save_settings(&settings).unwrap();
        };
        let (_other, from) = bare(no_service());
        fill(&from.store, "bbbbbbbb", NEW);
        let new = backup::export(&from.store).unwrap();

        for undone in [true, false] {
            let (_d, eng) = bare(no_service());
            let store = &eng.store;
            fill(store, "aaaaaaaa", "dddddddd");
            // 本机写坏的覆写不能挡住换回去
            store.write_override(None, Some("nonsense: 1")).unwrap();
            let before = backup::export(store).unwrap();
            // 用占住位置的目录代替写不进去
            let block = |id: &str| store.script_file(id).unwrap().join("x");
            std::fs::create_dir_all(block(NEW)).unwrap();
            let file = store.dir().join("in.json");
            std::fs::write(&file, &new).unwrap();
            if !undone {
                // 临时文件的位置占住，原来的读得出、写不回
                let old = store.script_file("dddddddd").unwrap();
                std::fs::create_dir_all(old.with_extension("js.tmp")).unwrap();
            }
            let e = eng.restore(&file).unwrap_err();
            let kept = store.dir().join("before-restore.json");
            assert_eq!(e.contains(&kept.display().to_string()), !undone, "{e}");
            assert!(e.contains("写入数据失败"), "{e}");
            assert_eq!(std::fs::read(&kept).unwrap(), before);
            if undone {
                let now = backup::export(store).unwrap();
                assert!(now == before, "{}", String::from_utf8_lossy(&now));
            }
        }
    }

    /// 用户（经 MCP）点了立即备份：和定时的走同一条路，内容没变不多存
    #[test]
    fn backup_now_makes_a_file() {
        let (_d, eng) = bare(no_service());
        assert!(eng.backups().is_empty());
        eng.backup_now().unwrap();
        assert_eq!(eng.backups().len(), 1);
        eng.backup_now().unwrap();
        assert_eq!(eng.backups().len(), 1);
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
