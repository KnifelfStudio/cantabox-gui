//! 手动备份与恢复（5c 设计 §2）：一个 JSON 文件，不加密。只管读写数据目录，应用配置在引擎。
use crate::hotkey;
use crate::store::{
    AUTO_TESTS, NODE_SORTS, Settings, Store, SubMeta, check_bypass, check_ports, check_sites,
    valid_test_url, write_private,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// 2 = 带覆写文件。1 的照常能读
const FORMAT: u32 = 2;
pub const LIMIT: u64 = 64 << 20;

#[derive(Serialize, Deserialize, Debug)]
pub struct Backup {
    cantabox_backup: u32,
    settings: Settings,
    subs: Vec<Sub>,
    script: Option<String>,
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
            Ok(Sub {
                meta,
                body,
                overlay,
            })
        })
        .collect::<Result<_, String>>()?;
    let script = match std::fs::read_to_string(store.script_path()) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(read_err(e)),
    };
    let b = Backup {
        cantabox_backup: FORMAT,
        settings: store.load_settings(),
        subs,
        script,
        overlay: store.read_override(None).map_err(read_err)?,
    };
    serde_json::to_vec_pretty(&b).map_err(|e| read_err(e.into()))
}

/// 文件是外来内容：整份校验过了才交给 `write`
pub fn parse(bytes: &[u8]) -> Result<Backup, String> {
    let bad = |what: &str| {
        trf!(
            "备份文件有问题：{what}",
            "The backup file is invalid: {what}"
        )
    };
    if bytes.len() as u64 > LIMIT {
        return Err(bad(tr!("超过 64 MiB", "larger than 64 MiB")));
    }
    let v: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| bad(tr!("不是 CantaBox 备份", "not a CantaBox backup")))?;
    match v["cantabox_backup"].as_u64() {
        Some(n) if (1..=u64::from(FORMAT)).contains(&n) => {}
        Some(n) => {
            return Err(trf!(
                "不认识备份版本 {n}，请升级应用",
                "Unknown backup version {n}; upgrade the app"
            ));
        }
        None => return Err(bad(tr!("不是 CantaBox 备份", "not a CantaBox backup"))),
    }
    // 报错里不带 serde 的原文：它可能引用订阅地址或节点口令
    let mut b: Backup =
        serde_json::from_value(v).map_err(|_| bad(tr!("内容不全", "incomplete content")))?;
    let mut ids = BTreeSet::new();
    for s in &b.subs {
        let id = &s.meta.id;
        // id 会拼进文件名；只认小写，免得在不分大小写的文件系统上互相覆盖
        let ok = (1..=32).contains(&id.len())
            && id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        if !ok || !ids.insert(id.clone()) {
            return Err(bad(tr!("订阅编号", "subscription id")));
        }
        if !["mihomo", "singbox", "cantabox"].contains(&s.meta.kind.as_str()) {
            return Err(bad(tr!("订阅类型", "subscription type")));
        }
    }
    let overlays = b.subs.iter().map(|s| (&s.overlay, s.meta.name.as_str()));
    for (text, name) in overlays.chain([(&b.overlay, "")]) {
        if let Some(Err(e)) = text.as_deref().map(crate::overlay::parse) {
            let what = match name {
                "" => trf!("全局覆写：{e}", "global override: {e}"),
                _ => trf!("“{name}”的覆写：{e}", "override of “{name}”: {e}"),
            };
            return Err(bad(&what));
        }
    }
    let s = &mut b.settings;
    let mut combos = BTreeSet::new();
    let hotkeys_ok = s.hotkeys.iter().all(|(action, keys)| {
        hotkey::ACTIONS.contains(&action.as_str())
            && hotkey::parse(keys).is_ok_and(|k| combos.insert(k.id()))
    });
    if check_ports(s.ports()).is_err()
        || !["rule", "global", "direct"].contains(&s.mode.as_str())
        || !["dark", "light"].contains(&s.theme.as_str())
        || !["zh", "en"].contains(&s.lang.as_str())
        || !NODE_SORTS.contains(&s.node_sort.as_str())
        || !AUTO_TESTS.contains(&s.auto_test_min)
        || !valid_test_url(&s.test_url)
        || !hotkeys_ok
        || check_sites(&s.test_sites).is_err()
        || check_bypass(&s.proxy_bypass).is_err()
    {
        return Err(bad(tr!("设置", "settings")));
    }
    if s.active.as_ref().is_some_and(|a| !ids.contains(a)) {
        s.active = None;
    }
    Ok(b)
}

/// 整个覆盖数据目录里的订阅、覆写、设置、脚本。系统代理与 TUN 改的是整台机器，局域网访问没有密码：
/// 保持本机现状，别人给的备份不能替用户打开
pub fn write(store: &Store, b: &Backup) -> Result<(), String> {
    for s in &b.subs {
        store.save_sub(&s.meta, Some(&s.body)).map_err(write_err)?;
        store
            .write_override(Some(&s.meta.id), s.overlay.as_deref())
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
    let local = store.load_settings();
    store
        .save_settings(&Settings {
            tun: local.tun,
            system_proxy: local.system_proxy,
            allow_lan: local.allow_lan,
            ..b.settings.clone()
        })
        .map_err(write_err)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(v["cantabox_backup"], 2);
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
        }
        let (_c, to) = dirty();
        write(&to, &parse(&serde_json::to_vec(&old).unwrap()).unwrap()).unwrap();
        assert_eq!(read(&to), ["", "", ""]);
        assert_eq!(to.read_body("b2").unwrap(), "body b");
    }

    fn filled() -> (tempfile::TempDir, Store) {
        let (d, s) = store();
        s.save_settings(&Settings {
            mixed_port: 7001,
            mode: "global".into(),
            theme: "light".into(),
            active: Some("a1".into()),
            tun: true,
            system_proxy: true,
            script: true,
            hotkeys: [("window".into(), "control+alt+KeyP".into())].into(),
            allow_lan: true,
            http_port: 7002,
            tray_speed: true,
            proxy_bypass: vec!["*.corp.example".into()],
            ..Default::default()
        })
        .unwrap();
        s.save_sub(&sub("a1"), Some("body a")).unwrap();
        s.save_sub(&sub("b2"), Some("body b")).unwrap();
        std::fs::write(s.script_path(), "X").unwrap();
        (d, s)
    }

    #[test]
    fn backup_roundtrip_replaces_everything() {
        let (_a, from) = filled();
        let bytes = export(&from).unwrap();
        let (_b, to) = store();
        to.save_sub(&sub("c3"), Some("body c")).unwrap();
        std::fs::write(to.script_path(), "Y").unwrap();

        write(&to, &parse(&bytes).unwrap()).unwrap();
        let ids: Vec<String> = to.list_subs().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["a1", "b2"], "本机多出来的订阅删掉");
        assert_eq!(to.read_body("b2").unwrap(), "body b");
        assert_eq!(to.list_subs()[0].selected["PROXY"], "b");
        assert_eq!(std::fs::read_to_string(to.script_path()).unwrap(), "X");
        let s = to.load_settings();
        assert_eq!(
            (s.mixed_port, s.mode.as_str(), s.theme.as_str(), s.script),
            (7001, "global", "light", true)
        );
        assert_eq!(s.active.as_deref(), Some("a1"));
        assert_eq!(s.hotkeys["window"], "control+alt+KeyP");
        assert_eq!(s.ports(), [7001, 7002, 0]);
        assert!(s.tray_speed);
        assert_eq!(s.proxy_bypass, ["*.corp.example"]);
        // 改的是整台机器的保持本机现状；别人给的备份也不能替用户打开局域网访问
        assert!(!s.tun && !s.system_proxy && !s.allow_lan);

        // 备份里没有脚本：本机的删掉
        std::fs::remove_file(from.script_path()).unwrap();
        write(&to, &parse(&export(&from).unwrap()).unwrap()).unwrap();
        assert!(!to.script_path().exists());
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
            ("新版本", with("/cantabox_backup", json!(3))),
            ("版本 0", with("/cantabox_backup", json!(0))),
            ("全局覆写", with("/override", json!("rules: []"))),
            ("订阅覆写", with("/subs/1/override", json!("dns: {"))),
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
            ("语言", with("/settings/lang", json!("fr"))),
            ("排序", with("/settings/node_sort", json!("x"))),
            ("自动测速", with("/settings/auto_test_min", json!(1))),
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
        let e = parse(&with("/cantabox_backup", json!(3))).unwrap_err();
        assert!(e.contains("请升级应用"), "{e}");
        // 指向不存在订阅的 active 当作没有，不拒绝整份备份
        let b = parse(&with("/settings/active", json!("zz"))).unwrap();
        assert_eq!(b.settings.active, None);
    }
}
