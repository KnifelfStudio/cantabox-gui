//! 全局热键（5b 设计 §4）：组合键的解析、录入、显示。注册在托盘进程。
use global_hotkey::GlobalHotKeyManager;
use global_hotkey::hotkey::{HotKey, Modifiers};
use std::collections::BTreeMap;

/// 能绑热键的动作（设置文件里的键）
pub const ACTIONS: [&str; 6] = ["window", "sysproxy", "tun", "rule", "global", "direct"];

/// 组合键文字（`control+alt+KeyP`）→ `HotKey`。必须带 Ctrl、Alt 或 Cmd（Win），否则会吞掉正常打字
pub fn parse(s: &str) -> Result<HotKey, String> {
    let k: HotKey = s
        .parse()
        .map_err(|_| trf!("不支持这个按键：{s}", "Unsupported key: {s}"))?;
    if !k
        .mods
        .intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META)
    {
        return Err(tr!(
            "要和 Ctrl、Alt 或 Cmd（Win）一起按",
            "Hold Ctrl, Alt or Cmd (Win) as well"
        )
        .into());
    }
    Ok(k)
}

/// 录入时按下一个键的结果
#[derive(Debug, PartialEq)]
pub enum Recorded {
    /// 只按了修饰键，继续等
    Ignore,
    /// Tab：退出录入，按键照常交给界面（别把键盘焦点困住）
    Leave,
    Cancel,
    Clear,
    Set(String),
    Invalid(String),
}

/// `code` 是物理键位的 W3C 名字（`KeyP`、`Digit1`、`F5`），winit 与 `global-hotkey` 用同一套
pub fn record(ctrl: bool, alt: bool, shift: bool, meta: bool, code: &str) -> Recorded {
    let bare = !(ctrl || alt || meta);
    match code {
        "ControlLeft" | "ControlRight" | "AltLeft" | "AltRight" | "ShiftLeft" | "ShiftRight"
        | "SuperLeft" | "SuperRight" | "Meta" | "Hyper" | "CapsLock" | "Fn" => Recorded::Ignore,
        "Tab" if bare => Recorded::Leave,
        "Escape" if bare && !shift => Recorded::Cancel,
        "Backspace" | "Delete" if bare && !shift => Recorded::Clear,
        _ => {
            let keys = [
                (ctrl, "control"),
                (alt, "alt"),
                (shift, "shift"),
                (meta, "meta"),
            ]
            .iter()
            .filter(|m| m.0)
            .map(|m| m.1)
            .chain([code])
            .collect::<Vec<_>>()
            .join("+");
            match parse(&keys) {
                Ok(k) => Recorded::Set(k.into_string()),
                Err(e) => Recorded::Invalid(e),
            }
        }
    }
}

/// 给人看的写法。认不出的原样返回
pub fn label(s: &str, os: &str) -> String {
    let Ok(k) = s.parse::<HotKey>() else {
        return s.into();
    };
    let names = match os {
        "macos" => ["⌃", "⌥", "⇧", "⌘"],
        "windows" => ["Ctrl+", "Alt+", "Shift+", "Win+"],
        _ => ["Ctrl+", "Alt+", "Shift+", "Super+"],
    };
    let mods = [
        Modifiers::CONTROL,
        Modifiers::ALT,
        Modifiers::SHIFT,
        Modifiers::META,
    ];
    let mut out: String = mods
        .iter()
        .zip(names)
        .filter(|(m, _)| k.mods.contains(**m))
        .map(|(_, name)| name)
        .collect();
    let code = k.key.to_string();
    out.push_str(match code.as_str() {
        "ArrowUp" => "↑",
        "ArrowDown" => "↓",
        "ArrowLeft" => "←",
        "ArrowRight" => "→",
        "Minus" => "-",
        "Equal" => "=",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Semicolon" => ";",
        "Quote" => "'",
        "Backquote" => "`",
        "Backslash" => "\\",
        "Comma" => ",",
        "Period" => ".",
        "Slash" => "/",
        other => other
            .strip_prefix("Key")
            .or_else(|| other.strip_prefix("Digit"))
            .unwrap_or(other),
    });
    out
}

/// 设置里的热键 → 要注册的（按 `ACTIONS` 顺序）和各动作的错误。设置文件可能被手改坏
pub fn plan(
    cfg: &BTreeMap<String, String>,
) -> (Vec<(&'static str, HotKey)>, BTreeMap<String, String>) {
    let mut ok: Vec<(&'static str, HotKey)> = vec![];
    let mut errors = BTreeMap::new();
    for action in ACTIONS {
        let Some(keys) = cfg.get(action) else {
            continue;
        };
        let parsed = parse(keys).and_then(|k| {
            if ok.iter().any(|(_, used)| used.id() == k.id()) {
                Err(tr!("和别的动作用了同一组按键", "Another action uses these keys").into())
            } else {
                Ok(k)
            }
        });
        match parsed {
            Ok(k) => ok.push((action, k)),
            Err(e) => {
                errors.insert(action.to_string(), e);
            }
        }
    }
    (ok, errors)
}

/// 注册失败时红字写什么
fn register_error(e: global_hotkey::Error) -> String {
    match e {
        global_hotkey::Error::AlreadyRegistered(_) => tr!(
            "这组按键已被别的程序占用",
            "Another program already uses these keys"
        )
        .into(),
        e => trf!("注册热键失败：{e}", "Cannot register the hotkey: {e}"),
    }
}

/// 注册在系统里的热键。要在主线程、事件循环起来之后建：macOS 的事件目标、Windows 的消息窗口都绑在线程上
pub struct Registrar {
    manager: Result<GlobalHotKeyManager, String>,
    registered: Vec<(&'static str, HotKey)>,
}

impl Registrar {
    pub fn new() -> Self {
        // Linux 只支持 X11，纯 Wayland 下这里就失败
        let manager = GlobalHotKeyManager::new().map_err(|e| {
            trf!(
                "这个系统用不了全局热键：{e}",
                "Global hotkeys are not available here: {e}"
            )
        });
        Self {
            manager,
            registered: vec![],
        }
    }

    /// 换成 `cfg` 里的这一套，返回各动作的错误
    pub fn apply(&mut self, cfg: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let (wanted, mut errors) = plan(cfg);
        for (action, key) in self.registered.drain(..) {
            if let Ok(m) = &self.manager
                && let Err(e) = m.unregister(key)
            {
                eprintln!("cantabox-gui: 注销热键 {action} 失败: {e}");
            }
        }
        for (action, key) in wanted {
            let done = self
                .manager
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|m| m.register(key).map_err(register_error));
            match done {
                Ok(()) => self.registered.push((action, key)),
                Err(e) => {
                    errors.insert(action.to_string(), e);
                }
            }
        }
        errors
    }

    pub fn action_of(&self, id: u32) -> Option<&'static str> {
        let found = self.registered.iter().find(|(_, k)| k.id() == id);
        found.map(|(action, _)| *action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_cases() {
        use Recorded::*;
        // 列是 Ctrl、Alt、Shift、Cmd（Win）
        const NONE: [bool; 4] = [false; 4];
        const CTRL: [bool; 4] = [true, false, false, false];
        const SHIFT: [bool; 4] = [false, false, true, false];
        let rec = |m: [bool; 4], code| record(m[0], m[1], m[2], m[3], code);
        for (mods, code, want) in [
            (SHIFT, "ShiftLeft", Ignore),
            (CTRL, "ControlLeft", Ignore),
            (NONE, "SuperRight", Ignore),
            (NONE, "Escape", Cancel),
            (NONE, "Backspace", Clear),
            (NONE, "Delete", Clear),
            // 别把键盘焦点困在录入按钮上
            (NONE, "Tab", Leave),
            (SHIFT, "Tab", Leave),
        ] {
            assert_eq!(rec(mods, code), want, "{mods:?} {code}");
        }
        for (mods, code, want) in [
            ([true, true, false, false], "KeyP", "control+alt+KeyP"),
            ([false, false, true, true], "F5", "shift+meta+F5"),
            ([false, true, false, false], "Digit1", "alt+Digit1"),
            (CTRL, "Escape", "control+Escape"),
        ] {
            assert_eq!(rec(mods, code), Set(want.into()), "{mods:?} {code}");
            assert!(parse(want).is_ok(), "{want}");
        }
        // 单个键、只带 Shift 会吞掉正常打字；不认识的键位注册不了
        for (mods, code) in [
            (NONE, "KeyP"),
            (SHIFT, "KeyP"),
            (NONE, "F5"),
            (CTRL, "NotAKey"),
        ] {
            assert!(matches!(rec(mods, code), Invalid(_)), "{mods:?} {code}");
        }
    }

    #[test]
    fn label_cases() {
        for (keys, os, want) in [
            ("control+alt+KeyP", "macos", "⌃⌥P"),
            ("shift+control+alt+meta+Digit1", "macos", "⌃⌥⇧⌘1"),
            ("control+ArrowUp", "macos", "⌃↑"),
            ("control+alt+KeyP", "linux", "Ctrl+Alt+P"),
            ("shift+meta+F5", "windows", "Shift+Win+F5"),
            ("shift+meta+Minus", "linux", "Shift+Super+-"),
            ("", "macos", ""),
            // 手改坏的设置：原样显示，用户看得到才能清掉
            ("乱写", "macos", "乱写"),
        ] {
            assert_eq!(label(keys, os), want, "{keys} {os}");
        }
    }

    /// 红字给人看，不能带库的调试输出
    #[test]
    fn taken_keys_error_is_readable() {
        let k = parse("control+alt+KeyP").unwrap();
        assert_eq!(
            register_error(global_hotkey::Error::AlreadyRegistered(k)),
            "这组按键已被别的程序占用"
        );
    }

    /// 设置文件可能被手改过：坏的、重复的逐条报错，别的照常注册
    #[test]
    fn plan_reports_bad_and_duplicate_entries() {
        let cfg = [
            ("window", "control+alt+KeyP"),
            ("tun", "alt+control+KeyP"),
            ("rule", "KeyA"),
            ("global", "control+alt+KeyG"),
            ("没有这个动作", "control+KeyB"),
        ]
        .map(|(a, k)| (a.to_string(), k.to_string()))
        .into();
        let (ok, errors) = plan(&cfg);
        let actions: Vec<&str> = ok.iter().map(|(a, _)| *a).collect();
        assert_eq!(actions, ["window", "global"]);
        let failed: Vec<&str> = errors.keys().map(String::as_str).collect();
        assert_eq!(failed, ["rule", "tun"]);
    }
}
