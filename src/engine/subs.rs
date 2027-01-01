//! 订阅的增删改、更新、激活，和等用户确认的导入链接。
use super::apply::new_config;
use super::{Engine, Inner, now, said};
use crate::deeplink::Import;
use crate::i18n::localize;
use crate::kernel::Flavor;
use crate::links;
use crate::store::{SubMeta, random_hex};
use crate::subscription;
use crate::ui::model::usage;
use serde::{Deserialize, Serialize};
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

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

#[derive(Default)]
pub(super) struct ImportSlot {
    /// 编号只增不减：窗口确认的必须就是它显示的那个
    last_id: u64,
    pub(super) link: Option<Result<Import, String>>,
    /// 正在添加：连点两下不能加出两份
    adding: bool,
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

/// 拉来的正文能不能用；是节点链接就转成配置。返回要存的正文和 `SubMeta.links`
fn accept(kind: &str, body: String) -> Result<(String, Option<u32>), String> {
    // sing-box 订阅不转：转出来的是 Clash 配置，让 `check_singbox` 说换类型
    if kind != "singbox"
        && let Some(text) = links::text(&body)
    {
        let c = links::convert(&text)?;
        return Ok((c.yaml, Some(c.skipped)));
    }
    check_body(kind, &body)?;
    Ok((body, None))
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

    /// 完整的订阅地址，等同密码
    pub fn sub_url(&self, id: &str) -> Result<String, String> {
        let gone = tr!("订阅不存在", "The subscription no longer exists");
        Ok(self.find_sub(id).ok_or(gone)?.url)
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
        let url = &subscription::portable_form(url.trim());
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
            links: None,
        };
        let f = subscription::fetch(&m.url, &self.ua(&m), self.proxy_port())?;
        let (body, links) = accept(&m.kind, f.body)?;
        m.links = links;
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
            .save_sub(&m, Some(&body))
            .map_err(|e| trf!("保存订阅失败：{e}", "Cannot save the subscription: {e}"))?;
        Ok(Added::New(m.id))
    }

    pub(super) fn import_slot(&self) -> MutexGuard<'_, ImportSlot> {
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

    pub(super) fn pending_import(&self) -> Option<PendingImport> {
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
        let (body, links) = accept(&old.kind, f.body)?;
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
        m.links = links;
        (m.used, m.total, m.expire) = (
            f.used.or(m.used),
            f.total.or(m.total),
            f.expire.or(m.expire),
        );
        self.save_and_apply(&mut g, &cur, &m, &body)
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
            wanted.url = subscription::portable_form(&url);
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
        let (body, links) = accept(&wanted.kind, f.body)?;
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
        m.links = links;
        (m.used, m.total, m.expire) = (f.used, f.total, f.expire);
        self.save_and_apply(&mut g, &cur, &m, &body)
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

    pub fn subs(&self) -> Vec<SubMeta> {
        let mut subs = self.store.list_subs();
        for m in &mut subs {
            m.error = said(&m.error);
        }
        subs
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
            let Some(m) = self.find_sub(&id) else {
                continue;
            };
            let told = format!("{id}/update");
            if m.error.is_none() {
                self.got_worse(told.clone(), 0); // 更新成过，手动的、编辑时拉的也算：再没成又要说
            }
            if !retry_ok || !due(&m, now()) {
                continue;
            }
            let Err(e) = self.update_sub(&id) else {
                self.g().retry_update_at.remove(&id);
                continue;
            };
            let e = subscription::hide_urls(&e);
            eprintln!("cantabox-gui: 自动更新订阅失败: {e}");
            let mut g = self.g(); // 见 `usage_due`
            // 拉的时候用户把它删了、改了、自己更新过，就不再到期：没成是因为这个，不用说
            let still = self.find_sub(&id).filter(|m| due(m, now()));
            if let Some(m) = still
                && self.got_worse(told, 1)
            {
                let title = trf!(
                    "订阅“{}”没能自动更新",
                    "Subscription “{}” could not be updated automatically",
                    m.name
                );
                self.alert(&title, &e);
            }
            let again = Instant::now() + Duration::from_secs(600);
            g.retry_update_at.insert(id, again);
        }
    }

    /// 流量快用完、快到期，每变重一级说一次，和订阅页用同一套标准。托盘接在 `update_due` 后面调
    pub fn usage_due(&self) {
        let now = now();
        // 删订阅、恢复备份都拿着这把锁：不会给列出来之后刚删掉的发通知、留下记录
        let _g = self.g();
        let subs = self.store.list_subs();
        {
            let mut c = self.chores();
            let all = c.saved.told.len();
            // 看文件在不在，不看列表：这一次读不出来的也还在
            let dir = self.store.dir().join("subs");
            let kept = |key: &str| {
                let id = key.split('/').next().unwrap_or_default();
                let file = dir.join(id).with_extension("json");
                file.try_exists().unwrap_or(true)
            };
            c.saved.told.retain(|key, _| kept(key));
            if c.saved.told.len() != all {
                self.save_chores(&c);
            }
        }
        for m in subs {
            for (what, u) in [
                ("traffic", usage(m.used, m.total, None, now)),
                ("expire", usage(None, None, m.expire, now)),
            ] {
                if self.got_worse(format!("{}/{what}", m.id), u.level) {
                    self.alert(&trf!("订阅“{}”", "Subscription “{}”", m.name), &u.text);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::chores::Chores;
    use crate::engine::testing::{
        GOOD, GOOD_BA, NAIVE, bare, engine_changing_mode_on_proxy_off, idle, mihomo_pid,
        no_service, now_of, proxy_on, restarted, sb_unstartable, serve, serve_hooked, t, t2,
        test_singbox, told,
    };
    use crate::kernel::kill9;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    /// 绿色版里程序目录下的文件存相对路径，整个文件夹挪走照样更新；目录外的还是绝对路径
    #[test]
    fn portable_keeps_files_beside_the_program_relative() {
        let Some(t) = t() else { return };
        let root = tempfile::tempdir().unwrap();
        let app = root.path().join("app");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("a.yaml"), GOOD).unwrap();
        crate::portable::APP_DIR.set(Some(app.clone()));
        let full = app.join("a.yaml").to_string_lossy().into_owned();
        let id = t.eng.add_sub("x", &full, "mihomo", None).unwrap().id();
        assert_eq!(t.eng.sub_url(&id).as_deref(), Ok("a.yaml"));
        // 同一个文件再按绝对路径加：认得出已经有了
        let again = t.eng.add_sub("y", &full, "mihomo", None).unwrap();
        assert!(matches!(again, Added::Exists { .. }), "{again:?}");

        let moved = root.path().join("moved");
        std::fs::rename(&app, &moved).unwrap();
        crate::portable::APP_DIR.set(Some(moved));
        t.eng.update_sub(&id).unwrap();

        let outside = root.path().join("b.yaml");
        std::fs::write(&outside, GOOD_BA).unwrap();
        let outside = outside.to_string_lossy().into_owned();
        let other = t.eng.add_sub("z", &outside, "mihomo", None).unwrap().id();
        assert_eq!(t.eng.sub_url(&other).as_deref(), Ok(&*outside));
        // 编辑页改地址也一样
        std::fs::write(root.path().join("moved/c.yaml"), GOOD_BA).unwrap();
        let edit = SubEdit {
            name: "z".into(),
            url: Some(
                root.path()
                    .join("moved/c.yaml")
                    .to_string_lossy()
                    .into_owned(),
            ),
            kind: "mihomo".into(),
            ua: None,
            interval: None,
        };
        t.eng.edit_sub(&other, edit).unwrap();
        assert_eq!(t.eng.sub_url(&other).as_deref(), Ok("c.yaml"));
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

    /// 节点链接（拉来的列表、直接粘贴的、本地文件里的）转成 Clash 配置存下，订阅类型不变
    #[test]
    fn link_lists_and_single_links() {
        let Some(t) = t() else { return };
        // 转出来的规则要读地理数据，缺了内核会联网去下
        use crate::update::geo::testing::{files, install};
        install(&t.store.mihomo_dir(), &files("a.example"));
        let node = |name: &str| format!("trojan://SECRET@a.example:443#{name}");
        let b64 = |s: String| crate::platform::windows::b64(s.as_bytes());
        let meta = |id: &str| t.eng.find_sub(id).unwrap();
        let group = |id: &str| {
            let body = t.store.read_body(id).unwrap();
            let v: serde_yaml_ng::Value = serde_yaml_ng::from_str(&body).unwrap();
            let names = v["proxy-groups"][0]["proxies"].as_sequence().unwrap();
            assert_eq!(v["proxy-groups"][0]["name"], "PROXY");
            names
                .iter()
                .map(|n| n.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };

        let list = format!("{}\nmierus://u:p@a.example\n", node("a"));
        let (url, body) = serve(&b64(list.clone()));
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let m = meta(&id);
        assert_eq!((m.kind.as_str(), m.links), ("mihomo", Some(1)));
        assert_eq!(group(&id), ["AUTO", "a"]);
        assert!(t.eng.status().running, "{:?}", t.eng.status().error);
        *body.lock().unwrap() = b64(format!("{list}{}\n", node("b")));
        t.eng.update_sub(&id).unwrap();
        assert_eq!(group(&id), ["AUTO", "a", "b"]);
        // 同一个地址后来改回给 Clash 配置：原样存
        *body.lock().unwrap() = GOOD.into();
        t.eng.update_sub(&id).unwrap();
        assert_eq!(meta(&id).links, None);
        assert_eq!(t.store.read_body(&id).unwrap(), GOOD);

        // 直接粘贴一条
        let link = node("%E9%A6%99%E6%B8%AF");
        let pasted = t.eng.add_sub("", &link, "mihomo", None).unwrap().id();
        let m = meta(&pasted);
        assert_eq!(
            (m.name.as_str(), m.interval_h, m.links),
            ("香港", 0, Some(0))
        );
        assert_eq!(crate::subscription::host_of(&m.url), "粘贴的链接");
        assert_eq!(group(&pasted), ["AUTO", "香港"]);
        let again = t.eng.add_sub("", &format!(" {link}\n"), "mihomo", None);
        assert_eq!(
            again.unwrap(),
            Added::Exists {
                id: pasted.clone(),
                name: "香港".into()
            }
        );
        // 编辑时换成另一条
        let edit = SubEdit {
            name: "y".into(),
            url: Some(node("c")),
            kind: "mihomo".into(),
            ua: None,
            interval: None,
        };
        t.eng.edit_sub(&pasted, edit).unwrap();
        assert_eq!(group(&pasted), ["AUTO", "c"]);

        // 本地文件里的链接列表
        let file = t.store.dir().join("links.txt");
        std::fs::write(&file, &list).unwrap();
        let path = file.to_str().unwrap();
        let local = t.eng.add_sub("", path, "cantabox", None).unwrap().id();
        assert_eq!(meta(&local).links, Some(1));
        assert_eq!(group(&local), ["AUTO", "a"]);

        // sing-box 订阅读不了链接，要说换成什么；一条能用的都没有的不存
        let saved = t.eng.subs().len();
        let (url, _) = serve(&b64(list));
        for (address, kind, want) in [
            (url.as_str(), "singbox", "mihomo"),
            (link.as_str(), "singbox", "mihomo"),
            ("trojan://SECRET", "mihomo", "没有认得的节点链接"),
        ] {
            let e = t.eng.add_sub("", address, kind, None).unwrap_err();
            assert!(e.contains(want) && !e.contains("SECRET"), "{kind}: {e}");
        }
        assert_eq!(t.eng.subs().len(), saved);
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
    fn expire(e: &Engine, id: &str) {
        let mut m = e.find_sub(id).unwrap();
        m.updated_at = 1;
        e.store.save_sub(&m, None).unwrap();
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
        ids.iter().for_each(|id| expire(&t.eng, id));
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
        expire(&t.eng, &ids[2]);
        t.eng.update_due();
        assert_eq!(saved(2), bad);
        assert_eq!(good(), before);
        assert_eq!(saved(1), GOOD, "刚失败过，十分钟内不再拉");
    }

    /// 自动更新没成的说一次，一直没成不再说，托盘重启过也一样；更新成过（手动的也算）再坏又要说。
    /// 用户自己点的更新，结果当场就看到了
    #[test]
    fn background_failures_are_told_once() {
        let (_d, _store, eng) = idle();
        let (url, body) = serve(GOOD);
        let id = eng.add_sub("机场", &url, "mihomo", None).unwrap().id();
        let serve_now = |s: &str| *body.lock().unwrap() = s.into();
        // 又到期了，也过了重试的十分钟
        let update = |e: &Engine| {
            expire(e, &id);
            e.g().retry_update_at.clear();
            e.update_due();
            told(e)
        };
        assert_eq!(update(&eng), [""; 0]);
        serve_now("<html>");
        eng.update_sub(&id).unwrap_err();
        assert_eq!(told(&eng), [""; 0], "手动更新");
        let got = update(&eng);
        assert!(got.len() == 1 && got[0].contains("机场"), "{got:?}");
        assert!(got[0].contains("网页"), "要说原因：{got:?}");
        assert_eq!(update(&eng), [""; 0]);
        assert_eq!(update(&restarted(&eng)), [""; 0]);
        serve_now(GOOD);
        eng.update_sub(&id).unwrap();
        serve_now("<html>");
        assert_eq!(update(&eng).len(), 1);
    }

    /// 地址等同密码，锁屏上也看得到通知：名称、原因里带着网址的都只留域名
    #[test]
    fn alerts_never_carry_an_address() {
        let (_d, store, eng) = idle();
        let (url, _) = serve(GOOD);
        let id = eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let mut m = eng.find_sub(&id).unwrap();
        m.name = "https://a.example/SECRET?token=SECRET".into();
        m.url = "http://127.0.0.1:1/SECRET?token=SECRET".into();
        store.save_sub(&m, None).unwrap();
        expire(&eng, &id);
        eng.update_due();
        let got = told(&eng);
        assert!(got.len() == 1 && got[0].contains("a.example"), "{got:?}");
        assert!(!got[0].contains("SECRET"), "{got:?}");
    }

    /// 正拉着的时候用户把它删了：没更新成是因为这个，不是后台出了事
    #[test]
    fn a_sub_deleted_while_updating_is_not_told() {
        let (_d, _store, eng) = idle();
        let doomed: Arc<std::sync::Mutex<Option<String>>> = Default::default();
        let (e, d) = (eng.clone(), doomed.clone());
        let (url, _) = serve_hooked(GOOD, move || {
            if let Some(id) = d.lock().unwrap().take() {
                e.remove_sub(&id).unwrap();
            }
        });
        let id = eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        expire(&eng, &id);
        *doomed.lock().unwrap() = Some(id.clone());
        eng.update_due();
        assert!(eng.find_sub(&id).is_none());
        assert_eq!(told(&eng), [""; 0]);
    }

    /// 流量、到期每变重一级说一次，标准和订阅页的一样。记在盘上：天天开机的人不能天天被提醒
    #[test]
    fn usage_is_told_when_it_gets_worse() {
        let (_d, store, eng) = idle();
        let sub = r#"{"id":"a","name":"机场","url":"u"}"#;
        let mut m: SubMeta = serde_json::from_str(sub).unwrap();
        let mut check = |used: Option<u64>, days: Option<i64>, want: &[&str]| {
            // 多给一分钟，免得测试跑着跑着少一天
            let at = |d: i64| (now() as i64 + d * 86400 + 60) as u64;
            (m.used, m.total, m.expire) = (used, used.map(|_| 100), days.map(at));
            store.save_sub(&m, None).unwrap();
            eng.usage_due();
            let got = told(&eng);
            assert_eq!(got.len(), want.len(), "{used:?} {days:?} {got:?}");
            for (got, want) in got.iter().zip(want) {
                assert!(got.contains("机场") && got.contains(want), "{got}");
            }
            eng.usage_due();
            assert_eq!(told(&eng), [""; 0], "说过了");
        };
        check(None, None, &[]);
        check(Some(89), None, &[]);
        check(Some(90), None, &["只剩"]);
        check(Some(95), None, &[]);
        check(Some(100), None, &["已用完"]);
        check(Some(1), None, &[]); // 新的周期
        check(Some(90), Some(8), &["只剩"]);
        check(Some(90), Some(6), &["6 天后到期"]);
        check(Some(90), Some(-1), &["已过期"]);

        let again = restarted(&eng);
        again.usage_due();
        assert_eq!(told(&again), [""; 0], "重启后不再说一遍");
        assert_eq!(again.chores().saved.told.len(), 2);
        again.remove_sub("a").unwrap();
        again.usage_due();
        assert!(Chores::load(store.dir()).told.is_empty());
    }

    /// 存一份快用完的
    fn nearly_used_up(eng: &Engine) {
        let sub = r#"{"id":"a","name":"x","url":"u","used":90,"total":100}"#;
        let sub = serde_json::from_str(sub).unwrap();
        eng.store.save_sub(&sub, Some(GOOD)).unwrap();
    }

    /// 恢复备份时删掉的订阅不经过 `remove_sub`，它说过什么也要忘掉
    #[test]
    fn what_was_told_of_a_sub_gone_in_a_restore_is_forgotten() {
        let (d, eng) = bare(no_service());
        let backup = d.path().join("empty.json");
        std::fs::write(&backup, crate::backup::export(&eng.store).unwrap()).unwrap();
        nearly_used_up(&eng);
        eng.usage_due();
        assert_eq!(told(&eng).len(), 1);
        eng.restore(&backup).unwrap();
        assert!(eng.store.list_subs().is_empty());
        eng.usage_due();
        assert!(Chores::load(eng.store.dir()).told.is_empty());
        assert_eq!(told(&eng), [""; 0]);
    }

    /// 订阅文件这一次读不出来（被杀毒软件占着之类）不等于删了：记录留着，不然下一轮全部重说
    #[test]
    fn a_sub_that_cannot_be_read_keeps_what_was_told() {
        let (_d, eng) = bare(no_service());
        nearly_used_up(&eng);
        eng.usage_due();
        assert_eq!(told(&eng).len(), 1);
        std::fs::write(eng.store.dir().join("subs/a.json"), "{").unwrap();
        eng.usage_due();
        assert!(!Chores::load(eng.store.dir()).told.is_empty());
    }

    /// 正在删（删订阅、恢复备份都拿着引擎锁）的时候轮到看用量：不能给马上就没了的发通知
    #[test]
    fn a_sub_being_deleted_is_not_told() {
        let (_d, eng) = bare(no_service());
        nearly_used_up(&eng);
        std::thread::scope(|s| {
            let deleting = eng.g();
            let due = s.spawn(|| eng.usage_due());
            std::thread::sleep(Duration::from_millis(200));
            eng.store.remove_sub("a");
            drop(deleting);
            due.join().unwrap();
        });
        assert_eq!(told(&eng), [""; 0]);
        assert!(eng.chores().saved.told.is_empty());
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
        expire(&t.eng, &id);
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
}
