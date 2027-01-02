//! 手动备份与恢复（5c 设计 §2）：一个 JSON 文件，不加密。只管读写数据目录，应用配置在引擎。
pub(crate) mod webdav;

use crate::hotkey;
use crate::store::{
    AUTO_TESTS, BACKUP_EVERY, LANGS, LEFTOVER_UDP, NODE_SORTS, OLD_SCRIPT, Settings, Store,
    SubMeta, THEMES, check_bypass, check_ports, check_sites, check_tunnels, is_script_id,
    valid_test_url, write_private,
};
use crate::update::sha256;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// 2 = 带覆写文件，3 = 不止一个全局脚本，4 = 订阅带自己的脚本。旧的照常能读
const FORMAT: u32 = 4;
pub const LIMIT: u64 = 64 << 20;
/// 定时备份留几份
pub const KEEP: usize = 10;

/// 一份存下来的备份，本地的或 WebDAV 上的
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct File {
    pub name: String,
    /// 从名字里读出来的，Unix 秒
    pub at: u64,
    /// WebDAV 上的不知道
    pub size: Option<u64>,
}

/// 秒 → `YYYY-MM-DD`（UTC）。不为一个日期格式引入日期库。
pub fn ymd(secs: u64) -> String {
    let z = (secs / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + i64::from(m <= 2))
}

/// `cantabox-20261225T093000Z.json`。用 UTC：按名字排就是按时间排，夏令时往回拨也不乱
pub fn file_name(secs: u64) -> String {
    let (h, m, s) = (secs / 3600 % 24, secs / 60 % 60, secs % 60);
    let day = ymd(secs).replace('-', "");
    format!("cantabox-{day}T{h:02}{m:02}{s:02}Z.json")
}

/// 不是我们的写法就是 None。名字会从窗口、WebDAV 的应答里来，之后要拼进路径和地址，所以一个字符都不能放松
pub fn time_of(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("cantabox-")?.strip_suffix("Z.json")?;
    let (day, time) = digits.split_once('T')?;
    if day.len() != 8 || time.len() != 6 {
        return None;
    }
    let n = |s: &str| s.parse::<u64>().ok();
    let (y, mo, d) = (n(day.get(..4)?)?, n(day.get(4..6)?)?, n(day.get(6..)?)?);
    let (h, mi, s) = (n(time.get(..2)?)?, n(time.get(2..4)?)?, n(time.get(4..)?)?);
    // 一年从三月数起，闰日就在年末
    let (y, mo) = if mo > 2 {
        (y, mo - 3)
    } else {
        (y.checked_sub(1)?, mo + 9)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * mo + 2) / 5 + d;
    let secs = days.checked_sub(719_469)? * 86400 + h * 3600 + mi * 60 + s;
    // 13 月、2 月 30 日、`+2` 之类都在这里挡掉
    (file_name(secs) == name).then_some(secs)
}

/// 目录里我们存的那些，新的在前
pub fn list(dir: &Path) -> Vec<File> {
    let mut found: Vec<File> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let at = time_of(&name)?;
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            let size = Some(meta.len());
            Some(File { name, at, size })
        })
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.at));
    found
}

/// 存一份，返回文件名；存好了才清理旧的
pub fn save(dir: &Path, at: u64, bytes: &[u8]) -> std::io::Result<String> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let name = file_name(at);
    write_private(&dir.join(&name), bytes)?;
    // 刚存的不算在里面：系统时间往回调过的话它反而排在最后
    let others = list(dir).into_iter().filter(|f| f.name != name);
    for old in others.skip(KEEP - 1) {
        let _ = std::fs::remove_file(dir.join(&old.name));
    }
    Ok(name)
}

impl Backup {
    /// 定时备份据此判断“和上一份相同”（7e 设计 §5.1）：只看丢了找不回来的。
    /// 每次更新订阅都会变的、能重新拉取的、恢复时不会用的都不算，不然 10 份很快全是一样的
    pub fn fingerprint(&self) -> String {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        let drop = |v: &mut serde_json::Value, keys: &[&str]| {
            if let Some(o) = v.as_object_mut() {
                o.retain(|k, _| !keys.contains(&k.as_str()));
            }
        };
        drop(
            &mut v["settings"],
            &["tun", "system_proxy", "allow_lan", "gateway", "gateway_dev"],
        );
        for (sub, v) in self
            .subs
            .iter()
            .zip(v["subs"].as_array_mut().into_iter().flatten())
        {
            drop(
                &mut v["meta"],
                &[
                    "updated_at",
                    "interval_h",
                    "error",
                    "used",
                    "total",
                    "expire",
                    "links",
                ],
            );
            if crate::subscription::is_http(&sub.meta.url) {
                drop(v, &["body"]);
            }
        }
        sha256(v.to_string().as_bytes())
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Backup {
    cantabox_backup: u32,
    settings: Settings,
    subs: Vec<Sub>,
    /// 老的那个全局脚本，见 `store::OLD_SCRIPT`
    script: Option<String>,
    /// 其余的全局脚本：编号 → 内容。名称、开关、顺序在设置里
    #[serde(default)]
    scripts: BTreeMap<String, String>,
    /// 全局覆写
    #[serde(rename = "override", default)]
    overlay: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
struct Sub {
    meta: SubMeta,
    body: String,
    #[serde(rename = "override", default)]
    overlay: Option<String>,
    /// 订阅自己的脚本
    #[serde(default)]
    script: Option<String>,
}

fn read_err(e: std::io::Error) -> String {
    trf!("读取数据失败：{e}", "Cannot read the data: {e}")
}

fn write_err(e: std::io::Error) -> String {
    trf!("写入数据失败：{e}", "Cannot write the data: {e}")
}

pub fn export(store: &Store) -> Result<Vec<u8>, String> {
    let subs = store
        .list_subs()
        .into_iter()
        .map(|meta| {
            let body = store.read_body(&meta.id).map_err(read_err)?;
            let overlay = store.read_override(Some(&meta.id)).map_err(read_err)?;
            let script = store.read_sub_script(&meta.id).map_err(read_err)?;
            Ok(Sub {
                meta,
                body,
                overlay,
                script,
            })
        })
        .collect::<Result<_, String>>()?;
    let read = |path: &Path| match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(read_err(e)),
    };
    let settings = store.load_settings();
    let mut scripts = BTreeMap::new();
    for m in store.scripts(&settings) {
        let path = store.script_file(&m.id).filter(|_| m.id != OLD_SCRIPT);
        if let Some(path) = path
            && let Some(text) = read(&path)?
        {
            scripts.insert(m.id, text);
        }
    }
    let b = Backup {
        cantabox_backup: FORMAT,
        settings,
        subs,
        script: read(&store.script_path())?,
        scripts,
        overlay: store.read_override(None).map_err(read_err)?,
    };
    serde_json::to_vec_pretty(&b).map_err(|e| read_err(e.into()))
}

/// 文件是外来内容：整份校验过了才交给 `write`
pub fn parse(bytes: &[u8]) -> Result<Backup, String> {
    check(bytes).map_err(|what| {
        trf!(
            "备份文件有问题：{what}",
            "The backup file is invalid: {what}"
        )
    })
}

/// 出错时只说哪里不对。自己导出的也用它查一遍
pub fn check(bytes: &[u8]) -> Result<Backup, String> {
    if bytes.len() as u64 > LIMIT {
        return Err(tr!("超过 64 MiB", "larger than 64 MiB").into());
    }
    let v: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| tr!("不是 CantaBox 备份", "not a CantaBox backup"))?;
    match v["cantabox_backup"].as_u64() {
        Some(n) if (1..=u64::from(FORMAT)).contains(&n) => {}
        Some(n) => {
            return Err(trf!(
                "不认识备份版本 {n}，请升级应用",
                "Unknown backup version {n}; upgrade the app"
            ));
        }
        None => return Err(tr!("不是 CantaBox 备份", "not a CantaBox backup").into()),
    }
    // 报错里不带 serde 的原文：它可能引用订阅地址或节点口令
    let mut b: Backup =
        serde_json::from_value(v).map_err(|_| tr!("内容不全", "incomplete content"))?;
    let mut ids = BTreeSet::new();
    for s in &b.subs {
        let id = &s.meta.id;
        // id 会拼进文件名；只认小写，免得在不分大小写的文件系统上互相覆盖
        let ok = (1..=32).contains(&id.len())
            && id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        if !ok || !ids.insert(id.clone()) {
            return Err(tr!("订阅编号", "subscription id").into());
        }
        if !["mihomo", "singbox", "cantabox"].contains(&s.meta.kind.as_str()) {
            return Err(tr!("订阅类型", "subscription type").into());
        }
    }
    // 编号会拼进文件名，同上。老的那个有自己的键
    let listed = b.settings.scripts.iter().flatten().map(|m| m.id.as_str());
    let mut seen = BTreeSet::new();
    if !listed
        .into_iter()
        .all(|id| is_script_id(id) && seen.insert(id))
        || b.scripts
            .keys()
            .any(|id| !is_script_id(id) || id == OLD_SCRIPT)
    {
        return Err(tr!("脚本编号", "script id").into());
    }
    let overlays = b.subs.iter().map(|s| (&s.overlay, s.meta.name.as_str()));
    for (text, name) in overlays.chain([(&b.overlay, "")]) {
        if let Some(Err(e)) = text.as_deref().map(crate::config::overlay::parse) {
            let what = match name {
                "" => trf!("全局覆写：{e}", "global override: {e}"),
                _ => trf!("“{name}”的覆写：{e}", "override of “{name}”: {e}"),
            };
            return Err(what);
        }
    }
    let s = &mut b.settings;
    let mut combos = BTreeSet::new();
    let hotkeys_ok = s.hotkeys.iter().all(|(action, keys)| {
        hotkey::ACTIONS.contains(&action.as_str())
            && hotkey::parse(keys).is_ok_and(|k| combos.insert(k.id()))
    });
    if check_ports(s.ports()).is_err()
        || check_tunnels(&s.tunnels, s.ports()).is_err()
        || !["rule", "global", "direct"].contains(&s.mode.as_str())
        || !THEMES.contains(&s.theme.as_str())
        || !LANGS.contains(&s.lang.as_str())
        || !NODE_SORTS.contains(&s.node_sort.as_str())
        || !LEFTOVER_UDP.contains(&s.leftover_udp.as_str())
        || !AUTO_TESTS.contains(&s.auto_test_min)
        || !BACKUP_EVERY.contains(&s.backup_every_h)
        || !valid_test_url(&s.test_url)
        || !hotkeys_ok
        || check_sites(&s.test_sites).is_err()
        || check_bypass(&s.proxy_bypass).is_err()
    {
        return Err(tr!("设置", "settings").into());
    }
    if s.active.as_ref().is_some_and(|a| !ids.contains(a)) {
        s.active = None;
    }
    Ok(b)
}

/// 恢复写到一半失败时，按刚才 `export` 的换回去。自己导出的不用查：本机的覆写写坏了 `check` 会不收
pub fn undo(store: &Store, before: &[u8]) -> Result<(), String> {
    write(
        store,
        &serde_json::from_slice(before).map_err(|e| e.to_string())?,
    )
}

/// 整个覆盖数据目录里的订阅、覆写、设置、脚本。系统代理与 TUN 改的是整台机器，局域网访问没有密码：
/// 保持本机现状，别人给的备份不能替用户打开
pub fn write(store: &Store, b: &Backup) -> Result<(), String> {
    for s in &b.subs {
        store.save_sub(&s.meta, Some(&s.body)).map_err(write_err)?;
        store
            .write_override(Some(&s.meta.id), s.overlay.as_deref())
            .map_err(write_err)?;
        store
            .write_sub_script(&s.meta.id, s.script.as_deref())
            .map_err(write_err)?;
    }
    for old in store.list_subs() {
        if !b.subs.iter().any(|s| s.meta.id == old.id) {
            store.remove_sub(&old.id);
        }
    }
    store
        .write_override(None, b.overlay.as_deref())
        .map_err(write_err)?;
    match &b.script {
        Some(script) => {
            write_private(&store.script_path(), script.as_bytes()).map_err(write_err)?
        }
        None => match std::fs::remove_file(store.script_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(write_err(e)),
            _ => {}
        },
    }
    for (id, text) in &b.scripts {
        let path = store
            .script_file(id)
            .expect("check 查过编号，自己导出的本来就合格");
        write_private(&path, text.as_bytes()).map_err(write_err)?;
    }
    let local = store.load_settings();
    store
        .save_settings(&Settings {
            tun: local.tun,
            system_proxy: local.system_proxy,
            allow_lan: local.allow_lan,
            gateway: local.gateway,
            gateway_dev: local.gateway_dev,
            ..b.settings.clone()
        })
        .map_err(write_err)?;
    // 设置写成了才删，删不掉也不算没恢复成：停在半路，设置里列着的脚本就没了内容
    for id in store.script_ids() {
        if let Some(path) = store
            .script_file(&id)
            .filter(|_| !b.scripts.contains_key(&id))
        {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ScriptMeta;
    use serde_json::{Value, json};

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path().to_path_buf()).unwrap();
        (d, s)
    }

    fn sub(id: &str) -> SubMeta {
        serde_json::from_value(json!({
            "id": id, "name": "n", "url": "https://a.example.com/x?token=S",
            "selected": {"PROXY": "b"}
        }))
        .unwrap()
    }

    /// 覆写跟着备份走；目标机器上同名订阅、全局的残留都清掉，不然恢复出来的配置里混着本机的规则
    #[test]
    fn overrides_are_backed_up_and_leftovers_cleared() {
        let (_a, from) = filled();
        from.write_override(None, Some("dns: {}\n")).unwrap();
        from.write_override(Some("a1"), Some("# 注释\nhosts: {}\n"))
            .unwrap();
        let read = |s: &Store| {
            [None, Some("a1"), Some("b2")]
                .map(|id| s.read_override(id).unwrap().unwrap_or_default())
        };
        let bytes = export(&from).unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["cantabox_backup"], 4);
        let dirty = || {
            let (d, to) = store();
            for id in [None, Some("a1"), Some("b2")] {
                to.write_override(id, Some("tun: {}")).unwrap();
            }
            (d, to)
        };
        let (_b, to) = dirty();
        write(&to, &parse(&bytes).unwrap()).unwrap();
        assert_eq!(read(&to), ["dns: {}\n", "# 注释\nhosts: {}\n", ""]);

        // 上一版的备份没有覆写
        let mut old = v;
        old["cantabox_backup"] = json!(1);
        old.as_object_mut().unwrap().remove("override");
        for sub in old["subs"].as_array_mut().unwrap() {
            sub.as_object_mut().unwrap().remove("override");
            sub["meta"].as_object_mut().unwrap().remove("added_at");
        }
        let (_c, to) = dirty();
        write(&to, &parse(&serde_json::to_vec(&old).unwrap()).unwrap()).unwrap();
        assert_eq!(read(&to), ["", "", ""]);
        assert_eq!(to.read_body("b2").unwrap(), "body b");
    }

    fn filled() -> (tempfile::TempDir, Store) {
        let (d, s) = store();
        let script = |id: &str, on| ScriptMeta {
            id: id.into(),
            name: format!("名 {id}"),
            on,
        };
        s.save_settings(&Settings {
            scripts: Some(vec![script("script", true), script("0a1b2c3d", false)]),
            mixed_port: 7001,
            mode: "global".into(),
            theme: "system".into(),
            active: Some("a1".into()),
            tun: true,
            system_proxy: true,
            script: true,
            hotkeys: [("window".into(), "control+alt+KeyP".into())].into(),
            allow_lan: true,
            gateway: true,
            gateway_dev: "eth0".into(),
            http_port: 7002,
            tray_speed: true,
            proxy_bypass: vec!["*.corp.example".into()],
            ..Default::default()
        })
        .unwrap();
        s.save_sub(&sub("a1"), Some("body a")).unwrap();
        s.save_sub(&sub("b2"), Some("body b")).unwrap();
        std::fs::write(s.script_path(), "X").unwrap();
        std::fs::write(s.script_file("0a1b2c3d").unwrap(), "Z").unwrap();
        (d, s)
    }

    #[test]
    fn backup_roundtrip_replaces_everything() {
        let (_a, from) = filled();
        // 恢复出来的顺序和原来一样
        let mut first = sub("b2");
        first.added_at = 5;
        from.save_sub(&first, None).unwrap();
        first.id = "a1".into();
        first.added_at = 6;
        from.save_sub(&first, None).unwrap();
        let bytes = export(&from).unwrap();
        let (_b, to) = store();
        to.save_sub(&sub("c3"), Some("body c")).unwrap();
        std::fs::write(to.script_path(), "Y").unwrap();
        to.save_settings(&Settings {
            gateway: true,
            gateway_dev: "wlan0".into(),
            ..Default::default()
        })
        .unwrap();

        write(&to, &parse(&bytes).unwrap()).unwrap();
        let ids: Vec<String> = to.list_subs().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["b2", "a1"], "本机多出来的订阅删掉");
        assert_eq!(to.read_body("b2").unwrap(), "body b");
        assert_eq!(to.list_subs()[0].selected["PROXY"], "b");
        assert_eq!(std::fs::read_to_string(to.script_path()).unwrap(), "X");
        let s = to.load_settings();
        assert_eq!(
            (s.mixed_port, s.mode.as_str(), s.theme.as_str(), s.script),
            (7001, "global", "system", true)
        );
        assert_eq!(s.active.as_deref(), Some("a1"));
        assert_eq!(s.hotkeys["window"], "control+alt+KeyP");
        assert_eq!(s.ports(), [7001, 7002, 0]);
        assert!(s.tray_speed);
        assert_eq!(s.proxy_bypass, ["*.corp.example"]);
        // 改的是整台机器的保持本机现状；别人给的备份也不能替用户打开局域网访问
        assert!(!s.tun && !s.system_proxy && !s.allow_lan);
        assert!(s.gateway);
        assert_eq!(s.gateway_dev, "wlan0");

        // 备份里没有脚本：本机的删掉
        std::fs::remove_file(from.script_path()).unwrap();
        write(&to, &parse(&export(&from).unwrap()).unwrap()).unwrap();
        assert!(!to.script_path().exists());
    }

    /// 每个脚本的内容、名称、开关、顺序都回来；本机多出来的删掉
    #[test]
    fn scripts_are_backed_up() {
        let (_a, from) = filled();
        from.write_sub_script("a1", Some("订阅的")).unwrap();
        let bytes = export(&from).unwrap();
        let read = |s: &Store, id: &str| std::fs::read_to_string(s.script_file(id).unwrap()).ok();
        let subs = |s: &Store| ["a1", "b2"].map(|id| s.read_sub_script(id).unwrap());
        let dirty = || {
            let (d, to) = store();
            for id in ["script", "0a1b2c3d", "ffffffff"] {
                std::fs::write(to.script_file(id).unwrap(), "本机的").unwrap();
            }
            for id in ["a1", "b2"] {
                to.write_sub_script(id, Some("本机的")).unwrap();
            }
            std::fs::write(d.path().join("scripts/notes.txt"), "不是我们的").unwrap();
            (d, to)
        };
        let (d, to) = dirty();
        write(&to, &parse(&bytes).unwrap()).unwrap();
        assert_eq!(
            to.scripts(&to.load_settings()),
            from.scripts(&from.load_settings())
        );
        let files = |s: &Store| ["script", "0a1b2c3d", "ffffffff"].map(|id| read(s, id));
        assert_eq!(files(&to), [Some("X".into()), Some("Z".into()), None]);
        assert_eq!(subs(&to), [Some("订阅的".into()), None]);
        assert!(d.path().join("scripts/notes.txt").exists());

        // 格式 3 的备份还没有订阅脚本：照样恢复，那份订阅就是没有
        let mut old: Value = serde_json::from_slice(&bytes).unwrap();
        old["cantabox_backup"] = json!(3);
        for sub in old["subs"].as_array_mut().unwrap() {
            sub.as_object_mut().unwrap().remove("script");
        }
        let (_c, restored) = dirty();
        write(
            &restored,
            &parse(&serde_json::to_vec(&old).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(subs(&restored), [None, None]);
        assert_eq!(files(&restored), files(&to));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = to.script_file("0a1b2c3d").unwrap();
            let mode = file.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "脚本里可能写着节点口令");
        }

        // 有一个删不掉（Windows 上编辑器开着它）：照样恢复完，别的不丢。
        // 半路停下的话设置还是旧的，再点一次，恢复前存的那份也只剩残缺的
        let (_d, to) = dirty();
        let stuck = to.script_file("ffffffff").unwrap();
        std::fs::remove_file(&stuck).unwrap();
        std::fs::create_dir(&stuck).unwrap();
        write(&to, &parse(&bytes).unwrap()).unwrap();
        assert_eq!(
            to.scripts(&to.load_settings()),
            from.scripts(&from.load_settings())
        );

        // 0.2.x 的备份：只有老的那个，本机后来加的不留
        let mut old: Value = serde_json::from_slice(&bytes).unwrap();
        old["cantabox_backup"] = json!(2);
        old.as_object_mut().unwrap().remove("scripts");
        old["settings"].as_object_mut().unwrap().remove("scripts");
        let (_d, to) = dirty();
        write(&to, &parse(&serde_json::to_vec(&old).unwrap()).unwrap()).unwrap();
        assert_eq!(files(&to), [Some("X".into()), None, None]);
        let list = to.scripts(&to.load_settings());
        assert_eq!(list.len(), 1);
        assert!(list[0].id == "script" && list[0].on);

        // 清单里有、文件没了的：备份照样能做、能恢复，那一个到时候自己报错
        std::fs::remove_file(from.script_file("0a1b2c3d").unwrap()).unwrap();
        let (_d, to) = dirty();
        write(&to, &parse(&export(&from).unwrap()).unwrap()).unwrap();
        assert_eq!(files(&to), [Some("X".into()), None, None]);
        assert_eq!(to.scripts(&to.load_settings()).len(), 2);
    }

    #[test]
    fn file_names_round_trip() {
        let mut last = String::new();
        for (secs, name) in [
            (0, "cantabox-19700101T000000Z.json"),
            (951_782_400, "cantabox-20000229T000000Z.json"),
            (1_798_191_000, "cantabox-20261225T093000Z.json"),
            (1_798_761_599, "cantabox-20261231T235959Z.json"),
            // 32 位装不下的秒数
            (4_102_444_800, "cantabox-21000101T000000Z.json"),
        ] {
            assert_eq!(file_name(secs), name);
            assert_eq!(time_of(name), Some(secs), "{name}");
            assert!(last.as_str() < name, "按名字排就是按时间排");
            last = name.into();
        }
        // 名字会从窗口、WebDAV 的应答里来，又要拼进路径和地址
        for bad in [
            "",
            "cantabox-.json",
            "../cantabox-20261225T093000Z.json",
            "cantabox-20261225T093000Z.json/..",
            "/etc/cantabox-20261225T093000Z.json",
            "cantabox-20261225T093000Z.json ",
            "cantabox-20261225T093000Z.json.tmp",
            "cantabox-20261225T093000z.json",
            "CantaBox-20261225T093000Z.json",
            "cantabox-20261332T093000Z.json",
            "cantabox-20260229T093000Z.json",
            "cantabox-20261225T243000Z.json",
            "cantabox-20261225T093060Z.json",
            "cantabox-2026+225T093000Z.json",
            "cantabox-２０261225T093000Z.json",
            "cantabox-19691231T235959Z.json",
            "before-restore.json",
        ] {
            assert_eq!(time_of(bad), None, "{bad:?}");
        }
    }

    /// 节点链接转来的订阅：恢复后还得知道它是，不然 naive、snell 不会拆给 sing-box
    #[test]
    fn link_subscriptions_stay_so_after_a_restore() {
        let (_a, from) = filled();
        let mut m = sub("a1");
        m.links = Some(2);
        from.save_sub(&m, None).unwrap();
        let bytes = export(&from).unwrap();
        let links = |doc: &[u8]| {
            let (_d, to) = store();
            write(&to, &parse(doc).unwrap()).unwrap();
            to.list_subs()
                .into_iter()
                .map(|m| (m.id, m.links))
                .collect::<Vec<_>>()
        };
        let want = |a| [("a1".to_string(), a), ("b2".to_string(), None)];
        assert_eq!(links(&bytes), want(Some(2)));
        // 以前的备份没有这个键
        let mut old: Value = serde_json::from_slice(&bytes).unwrap();
        old["cantabox_backup"] = json!(3);
        for sub in old["subs"].as_array_mut().unwrap() {
            sub["meta"].as_object_mut().unwrap().remove("links");
        }
        assert_eq!(links(&serde_json::to_vec(&old).unwrap()), want(None));
    }

    /// 定时备份靠它判断要不要存。订阅每次自动更新都会改一堆东西，算进去的话 10 份很快全是一样的
    #[test]
    fn fingerprint_ignores_what_updates_change() {
        let (_d, s) = filled();
        s.write_override(None, Some("dns: {}\n")).unwrap();
        s.write_override(Some("a1"), Some("hosts: {}\n")).unwrap();
        let mut local = sub("c3");
        // 协议的大小写不算数，一样能重新拉
        local.id = "b2".into();
        local.url = "Https://b.example.com/x".into();
        s.save_sub(&local, Some("body b")).unwrap();
        local.id = "c3".into();
        local.url = "/home/u/x.yaml".into();
        s.save_sub(&local, Some("body c")).unwrap();
        local.id = "d4".into();
        local.url = String::new();
        s.save_sub(&local, Some("body d")).unwrap();
        let good: Value = serde_json::from_slice(&export(&s).unwrap()).unwrap();
        let print = |v: &Value| {
            parse(&serde_json::to_vec(v).unwrap())
                .unwrap()
                .fingerprint()
        };
        let base = print(&good);
        assert_eq!(base, print(&good));
        for (pointer, v, same) in [
            ("/subs/0/meta/updated_at", json!(9), true),
            ("/subs/0/meta/interval_h", json!(9), true),
            ("/subs/0/meta/error", json!("x"), true),
            ("/subs/0/meta/used", json!(9), true),
            ("/subs/0/meta/total", json!(9), true),
            ("/subs/0/meta/expire", json!(9), true),
            ("/subs/0/meta/links", json!(9), true),
            // 机场常把剩余流量写成一个节点：能重新拉的正文不算
            ("/subs/0/body", json!("x"), true),
            ("/subs/1/body", json!("x"), true),
            // 恢复时保持本机现状的
            ("/settings/tun", json!(false), true),
            ("/settings/system_proxy", json!(false), true),
            ("/settings/allow_lan", json!(false), true),
            ("/settings/gateway", json!(false), true),
            ("/settings/gateway_dev", json!("wlan0"), true),
            // 从文件导入的没处重新拉
            ("/subs/2/body", json!("x"), false),
            ("/subs/3/body", json!("x"), false),
            ("/subs/0/meta/name", json!("x"), false),
            ("/subs/0/meta/url", json!("https://b.example.com/"), false),
            ("/subs/0/meta/interval_set", json!(0), false),
            ("/subs/0/meta/selected", json!({}), false),
            ("/subs/0/override", Value::Null, false),
            ("/subs/0/script", json!("Y"), false),
            ("/override", json!("dns: {ipv6: true}"), false),
            ("/script", json!("Y"), false),
            ("/scripts/0a1b2c3d", json!("Y"), false),
            ("/settings/scripts/1/on", json!(true), false),
            ("/settings/theme", json!("dark"), false),
            ("/settings/active", json!("b2"), false),
            ("/subs", json!([]), false),
        ] {
            let mut doc = good.clone();
            *doc.pointer_mut(pointer).unwrap() = v;
            assert_eq!(print(&doc) == base, same, "{pointer}");
        }
    }

    #[test]
    fn save_keeps_the_newest_ten() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("backups");
        let names = |dir: &std::path::Path| -> Vec<String> {
            list(dir).into_iter().map(|f| f.name).collect()
        };
        assert!(names(&dir).is_empty(), "还没有这个目录");
        save(&dir, 1000, b"0").unwrap();
        // 别的文件、别人的文件、我们写到一半的都不归它管
        let others = [
            "notes.txt",
            "before-restore.json",
            "cantabox-x.json",
            "cantabox-19700101T000000Z.json.tmp",
        ];
        for f in others {
            std::fs::write(dir.join(f), "mine").unwrap();
        }
        // 名字对、但是个目录
        let folder = file_name(1);
        std::fs::create_dir(dir.join(&folder)).unwrap();
        for i in 1..=11u64 {
            save(&dir, 1000 + i, &vec![b'x'; i as usize]).unwrap();
        }
        let left = list(&dir);
        assert_eq!(left.len(), KEEP);
        assert_eq!((left[0].at, left[0].size), (1011, Some(11)), "新的在前");
        assert_eq!(left[KEEP - 1].at, 1002);
        for f in others.iter().chain([&folder.as_str()]) {
            assert!(dir.join(f).exists(), "{f}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join(&left[0].name)), 0o600);
        }

        // 存不成（这里让改名失败）：旧的一份不少，也不留写了一半的：磁盘满时每次重试都会再堆一个
        let before = names(&dir);
        let blocked = dir.join(file_name(2000));
        std::fs::create_dir(&blocked).unwrap();
        assert!(save(&dir, 2000, b"x").is_err());
        assert_eq!(names(&dir), before);
        assert!(!dir.join(file_name(2000) + ".tmp").exists());

        // 系统时间往回调过，目录里全是“将来”的：刚存的这份不能马上被当成最旧的删掉
        save(&dir, 500, b"x").unwrap();
        let left = list(&dir);
        assert_eq!((left.len(), left[KEEP - 1].at), (KEEP, 500));
    }

    #[test]
    fn parse_rejects_bad_files() {
        let (_d, s) = filled();
        let good: Value = serde_json::from_slice(&export(&s).unwrap()).unwrap();
        let with = |pointer: &str, v: Value| {
            let mut doc = good.clone();
            *doc.pointer_mut(pointer).unwrap() = v;
            serde_json::to_vec(&doc).unwrap()
        };
        assert!(parse(&serde_json::to_vec(&good).unwrap()).is_ok());
        for (case, bytes) in [
            ("不是 JSON", b"proxies: []".to_vec()),
            ("别的 JSON", b"{}".to_vec()),
            ("新版本", with("/cantabox_backup", json!(5))),
            ("版本 0", with("/cantabox_backup", json!(0))),
            ("全局覆写", with("/override", json!("rules: []"))),
            ("订阅覆写", with("/subs/1/override", json!("dns: {"))),
            // 脚本编号也会拼进文件名
            ("脚本路径穿越", with("/scripts", json!({"../a1b2c": "x"}))),
            ("老脚本走另一个键", with("/scripts", json!({"script": "x"}))),
            (
                "清单里的脚本编号",
                with("/settings/scripts/1/id", json!("../a1b2c")),
            ),
            (
                "脚本编号重复",
                with("/settings/scripts/1/id", json!("script")),
            ),
            // id 会拼进文件名
            ("路径穿越", with("/subs/0/meta/id", json!("../x"))),
            ("大写 id", with("/subs/0/meta/id", json!("A1"))),
            ("空 id", with("/subs/0/meta/id", json!(""))),
            ("重复 id", with("/subs/0/meta/id", json!("b2"))),
            ("类型", with("/subs/0/meta/kind", json!("clash"))),
            ("端口", with("/settings/mixed_port", json!(80))),
            ("HTTP 端口", with("/settings/http_port", json!(80))),
            ("端口相同", with("/settings/socks_port", json!(7002))),
            ("绕过名单", with("/settings/proxy_bypass", json!(["a;b"]))),
            ("模式", with("/settings/mode", json!("x"))),
            ("主题", with("/settings/theme", json!("blue"))),
            (
                "隧道端口",
                with(
                    "/settings/tunnels",
                    json!([{"network": "tcp", "port": 80, "target": "a.com:1"}]),
                ),
            ),
            ("语言", with("/settings/lang", json!("fr"))),
            ("排序", with("/settings/node_sort", json!("x"))),
            ("漏网 UDP", with("/settings/leftover_udp", json!("x"))),
            ("自动测速", with("/settings/auto_test_min", json!(1))),
            ("备份间隔", with("/settings/backup_every_h", json!(1))),
            ("测速地址", with("/settings/test_url", json!("ftp://x"))),
            (
                "测试网站",
                with(
                    "/settings/test_sites",
                    json!([{"name": "a", "url": "file:///etc/passwd"}]),
                ),
            ),
            (
                "热键动作",
                with("/settings/hotkeys", json!({"boom": "control+KeyP"})),
            ),
            (
                "热键按键",
                with("/settings/hotkeys", json!({"window": "KeyP"})),
            ),
            (
                "热键重复",
                with(
                    "/settings/hotkeys",
                    json!({"window": "control+KeyP", "tun": "control+KeyP"}),
                ),
            ),
            ("太大", vec![b' '; LIMIT as usize + 1]),
        ] {
            assert!(parse(&bytes).is_err(), "{case}");
        }
        assert!(parse(&with("/settings/lang", json!("system"))).is_ok());
        let e = parse(&with("/cantabox_backup", json!(5))).unwrap_err();
        assert!(e.contains("请升级应用"), "{e}");
        // 指向不存在订阅的 active 当作没有，不拒绝整份备份
        let b = parse(&with("/settings/active", json!("zz"))).unwrap();
        assert_eq!(b.settings.active, None);
    }
}
