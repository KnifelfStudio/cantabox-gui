//! 内核用不着的偏好：只存盘，不重新应用。
use super::Engine;
use crate::hotkey;
use crate::store::{AUTO_TESTS, LANGS, NODE_SORTS, Site, THEMES, check_sites, valid_test_url};
use std::collections::BTreeMap;
use std::sync::MutexGuard;

impl Engine {
    pub fn lang(&self) -> String {
        self.store.load_settings().lang
    }

    pub fn set_tray_speed(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.tray_speed = on)
    }

    pub fn set_tray_inline_modes(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.tray_inline_modes = on)
    }

    pub fn set_tray_inline_groups(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.tray_inline_groups = on)
    }

    pub fn set_close_on_switch(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.close_on_switch = on)
    }

    pub fn set_node_sort(&self, sort: &str) -> Result<(), String> {
        if !NODE_SORTS.contains(&sort) {
            return Err(trf!("未知排序：{sort}", "Unknown sort order: {sort}"));
        }
        self.set_pref(|s| s.node_sort = sort.into())
    }

    pub fn set_auto_test(&self, minutes: u32) -> Result<(), String> {
        if !AUTO_TESTS.contains(&minutes) {
            return Err(trf!(
                "不能每 {minutes} 分钟测速一次",
                "Cannot test every {minutes} minutes"
            ));
        }
        self.set_pref(|s| s.auto_test_min = minutes)
    }

    pub fn set_theme(&self, theme: &str) -> Result<(), String> {
        if !THEMES.contains(&theme) {
            return Err(trf!("未知外观：{theme}", "Unknown appearance: {theme}"));
        }
        self.set_pref(|s| s.theme = theme.into())
    }

    pub fn set_lang(&self, lang: &str) -> Result<(), String> {
        if !LANGS.contains(&lang) {
            return Err(trf!("未知语言：{lang}", "Unknown language: {lang}"));
        }
        self.set_pref(|s| s.lang = lang.into())
    }

    pub(super) fn hotkey_errors(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.hotkey_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_hotkey_errors(&self, errors: BTreeMap<String, String>) {
        *self.hotkey_errors() = errors;
    }

    pub fn hotkeys(&self) -> BTreeMap<String, String> {
        self.store.load_settings().hotkeys
    }

    /// 绑定或清除（`keys` 为 None）一个动作的热键；注册是托盘的事
    pub fn set_hotkey(&self, action: &str, keys: Option<&str>) -> Result<(), String> {
        if !hotkey::ACTIONS.contains(&action) {
            return Err(trf!("未知动作：{action}", "Unknown action: {action}"));
        }
        let parsed = keys.map(hotkey::parse).transpose()?;
        let _g = self.g(); // 见 set_mode
        let mut s = self.store.load_settings();
        match parsed {
            Some(k) => {
                let used = s
                    .hotkeys
                    .iter()
                    .any(|(a, v)| a != action && hotkey::parse(v).is_ok_and(|o| o.id() == k.id()));
                if used {
                    return Err(
                        tr!("和别的动作用了同一组按键", "Another action uses these keys").into(),
                    );
                }
                s.hotkeys.insert(action.into(), k.into_string());
            }
            None => {
                s.hotkeys.remove(action);
            }
        }
        self.store.save_settings(&s).map_err(|e| e.to_string())
    }

    pub fn set_silent_start(&self, on: bool) -> Result<(), String> {
        self.set_pref(|s| s.silent_start = on)
    }

    pub fn set_test_url(&self, url: &str) -> Result<(), String> {
        let url = url.trim();
        if !valid_test_url(url) {
            return Err(tr!(
                "测速地址要以 http:// 或 https:// 开头",
                "The test URL must start with http:// or https://"
            )
            .into());
        }
        self.set_pref(|s| s.test_url = url.into())
    }

    pub fn add_test_site(&self, name: &str, url: &str) -> Result<(), String> {
        let _g = self.g(); // 读、校验、写在同一把锁里
        let mut s = self.store.load_settings();
        s.test_sites.push(Site {
            name: name.trim().into(),
            url: url.trim().into(),
        });
        check_sites(&s.test_sites)?;
        self.store.save_settings(&s).map_err(|e| e.to_string())
    }

    pub fn remove_test_site(&self, name: &str) -> Result<(), String> {
        self.set_pref(|s| s.test_sites.retain(|t| t.name != name))
    }
}

#[cfg(test)]
mod tests {
    use crate::engine::ServiceCfg;
    use crate::engine::testing::{bare, engine_on, engine_with_sb};
    use crate::store::Store;
    use std::path::Path;
    use std::time::Duration;

    /// 外观、语言、测速地址内核用不着，只落盘；非法值拒掉
    #[test]
    fn prefs_validate_and_persist() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_on(&store, Path::new("/nonexistent"), &Default::default());
        let prefs = || {
            let s = eng.status();
            (s.theme, s.lang, s.test_url)
        };
        assert_eq!(prefs(), ("dark".into(), "system".into(), String::new()));
        for lang in ["zh", "system"] {
            eng.set_lang(lang).unwrap();
            assert_eq!(eng.status().lang, lang);
        }
        for theme in ["system", "dark", "light"] {
            eng.set_theme(theme).unwrap();
            assert_eq!(eng.status().theme, theme);
        }
        eng.set_lang("en").unwrap();
        eng.set_test_url(" http://x.example/204 ").unwrap();
        let want = ("light".into(), "en".into(), "http://x.example/204".into());
        assert_eq!(prefs(), want);
        for bad in ["ftp://x", "x.example", "http://", "https://a b"] {
            assert!(eng.set_test_url(bad).is_err(), "{bad}");
        }
        eng.set_node_sort("delay").unwrap();
        assert!(eng.set_node_sort("x").is_err());
        assert_eq!(eng.status().node_sort, "delay");
        eng.set_auto_test(5).unwrap();
        assert!(eng.set_auto_test(1).is_err());
        assert_eq!(eng.status().auto_test_min, 5);
        assert!(eng.set_theme("blue").is_err());
        assert!(eng.set_lang("fr").is_err());
        assert_eq!(prefs(), want);
        eng.set_test_url("").unwrap();
        assert_eq!(store.load_settings().test_url, "");
    }

    #[test]
    fn test_sites_are_edited_and_validated() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_on(&store, Path::new("/nonexistent"), &Default::default());
        let names = || {
            let sites = eng.status().test_sites;
            sites.into_iter().map(|t| t.name).collect::<Vec<_>>()
        };
        eng.remove_test_site("Apple").unwrap();
        eng.add_test_site(" 百度 ", " https://www.baidu.com ")
            .unwrap();
        let want = ["GitHub", "Google", "YouTube", "百度"];
        assert_eq!(names(), want);
        assert_eq!(eng.status().test_sites[3].url, "https://www.baidu.com");
        for (name, url) in [("百度", "https://x.example.com"), ("x", "ftp://x")] {
            assert!(eng.add_test_site(name, url).is_err(), "{name} {url}");
        }
        assert_eq!(names(), want);
        assert_eq!(store.load_settings().test_sites.len(), 4);
    }

    #[test]
    fn set_hotkey_cases() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        let eng = engine_with_sb(
            &store,
            Path::new("/nonexistent/mihomo"),
            Err("找不到 sing-box".into()),
            &Default::default(),
        );
        let saved = || store.load_settings().hotkeys;
        eng.set_hotkey("window", Some("control+alt+KeyP")).unwrap();
        // 同一动作重设不算和自己撞，存成统一写法
        eng.set_hotkey("window", Some("alt+control+KeyP")).unwrap();
        assert_eq!(saved()["window"], "control+alt+KeyP");
        for (action, keys) in [
            ("tun", "alt+control+KeyP"),
            ("tun", "KeyA"),
            ("没有这个动作", "control+KeyB"),
        ] {
            assert!(
                eng.set_hotkey(action, Some(keys)).is_err(),
                "{action} {keys}"
            );
        }
        assert_eq!(saved().len(), 1);
        eng.set_hotkey("window", None).unwrap();
        assert!(saved().is_empty());
        // 注册失败由托盘回报，随状态带给窗口
        eng.set_hotkey_errors([("tun".to_string(), "被占用".to_string())].into());
        assert_eq!(eng.status().hotkey_errors["tun"], "被占用");
    }

    /// 存设置的读-改-写都在引擎锁里：锁外读到的旧副本会冲掉并发的 set_tun 写的 `tun`（开着 TUN 跑用户位置内核，
    /// 看护也不纠正），两个并发的 `write_private` 还共用 settings.json.tmp，可能写出坏 JSON → 读回默认值
    #[test]
    fn settings_writes_wait_for_engine_lock() {
        let (_d, eng) = bare(ServiceCfg::noop("/nonexistent/cantabox-test.sock".into()));
        let g = eng.g();
        let (e1, e2) = (eng.clone(), eng.clone());
        let a = std::thread::spawn(move || e1.set_mode("global"));
        let b = std::thread::spawn(move || e2.set_system_proxy(true));
        std::thread::sleep(Duration::from_millis(300));
        let s = eng.store.load_settings();
        assert_eq!(
            (s.mode.as_str(), s.system_proxy),
            ("rule", false),
            "持锁期间不能写设置"
        );
        drop(g);
        a.join().unwrap().unwrap();
        b.join().unwrap().unwrap();
        let s = eng.store.load_settings();
        assert_eq!((s.mode.as_str(), s.system_proxy), ("global", true));
    }
}
