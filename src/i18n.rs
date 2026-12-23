//! 界面语言（4c 设计 §5）。只有中、英两种，进程内一个开关。
//! `.slint` 里的文字另用打包的 `.po`；内核原样输出和只打到 stderr 的信息不翻。
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static EN: AtomicBool = AtomicBool::new(false);

/// `"en"` 是英文，别的值都当中文
pub fn set(lang: &str) {
    EN.store(lang == "en", Relaxed);
}

pub fn en() -> bool {
    EN.load(Relaxed)
}

/// `.slint` 里打包的译文跟随当前语言。要在 UI 线程、建过第一个组件之后调：
/// Slint 在那时会按系统语言自己选一次，所以选中文也得调
pub fn select_ui() {
    // 只有没打包译文或还没建组件时才失败，单测保证前者不会发生
    let _ = slint::select_bundled_translation(if en() { "en" } else { "" });
}

/// `tr!("中文", "English")` → `&'static str`
macro_rules! tr {
    ($zh:literal, $en:literal) => {
        if $crate::i18n::en() { $en } else { $zh }
    };
}

/// 带参数的那种，两种语言的占位要一一对应（`format!` 会在编译期拦下漏掉的）
macro_rules! trf {
    ($zh:literal, $en:literal $(, $a:expr)* $(,)?) => {
        if $crate::i18n::en() {
            format!($en $(, $a)*)
        } else {
            format!($zh $(, $a)*)
        }
    };
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    /// 测试不改全局语言：别的测试在并行断言中文
    #[test]
    fn tr_defaults_to_chinese() {
        assert_eq!(tr!("好", "ok"), "好");
        let n = 1;
        assert_eq!(trf!("{n} 个", "{n} items"), "1 个");
        assert_eq!(
            trf!("{} 个，{n} 次", "{} items, {n} times", 2),
            "2 个，1 次"
        );
    }

    /// `.slint` 里的字符串字面量：(语境, 原样内容, 是否过了 `@tr`)
    fn slint_strings(src: &str) -> Vec<(Option<String>, String, bool)> {
        let mut out = Vec::new();
        let (mut head, mut ctx) = (String::new(), None::<String>);
        let mut chars = src.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '/' && chars.peek() == Some(&'/') {
                chars.by_ref().find(|c| *c == '\n');
            } else if c == '"' {
                let mut lit = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            lit.push(c);
                            lit.extend(chars.next());
                        }
                        _ => lit.push(c),
                    }
                }
                let marked = head.trim_end().ends_with("@tr(");
                let mut rest = chars.clone().skip_while(|c| c.is_whitespace());
                if marked && rest.next() == Some('=') && rest.next() == Some('>') {
                    ctx = Some(lit);
                    // 吃掉 `=>`，下一个字面量才是原文
                    chars.by_ref().find(|c| *c == '>');
                } else {
                    let marked = marked || ctx.is_some();
                    out.push((ctx.take(), lit, marked));
                }
                head.clear();
            } else {
                head.push(c);
            }
        }
        out
    }

    /// 只认单行条目，够这一个文件用
    fn po_entries(po: &str) -> HashMap<(Option<String>, String), String> {
        let quoted = |l: &str, key: &str| {
            let v = l
                .strip_prefix(key)?
                .strip_prefix(" \"")?
                .strip_suffix('"')?;
            Some(v.to_string())
        };
        let (mut out, mut ctx, mut id) = (HashMap::new(), None, None);
        for l in po.lines() {
            if let Some(v) = quoted(l, "msgctxt") {
                ctx = Some(v);
            } else if let Some(v) = quoted(l, "msgid") {
                id = Some(v);
            } else if let Some(v) = quoted(l, "msgstr")
                && let Some(id) = id.take()
                && !id.is_empty()
            {
                assert!(
                    out.insert((ctx.take(), id.clone()), v).is_none(),
                    "重复：{id}"
                );
            }
        }
        out
    }

    /// 漏过 `@tr` 或漏了译文的字符串，在英文界面里会原样显示中文
    #[test]
    fn every_tr_string_has_english() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let po = root.join("translations/en/LC_MESSAGES/cantabox-gui.po");
        let english = po_entries(&std::fs::read_to_string(po).unwrap());
        let mut used = HashSet::new();
        let mut problems = Vec::new();
        for file in std::fs::read_dir(root.join("ui")).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_none_or(|e| e != "slint") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            for (ctx, text, marked) in slint_strings(&std::fs::read_to_string(&path).unwrap()) {
                if !marked {
                    // 语言名用它自己的文字写
                    if text != "中文" && text.chars().any(|c| c >= '\u{3000}') {
                        problems.push(format!("{name} 没有 @tr：{text}"));
                    }
                    continue;
                }
                let key = (ctx, text);
                match english.get(&key) {
                    Some(v) if v.is_empty() => problems.push(format!("译文为空：{}", key.1)),
                    Some(v) if v.matches("{}").count() != key.1.matches("{}").count() => {
                        problems.push(format!("占位数不一致：{}", key.1))
                    }
                    Some(_) => {}
                    None => problems.push(format!("{name} 缺译文：{key:?}")),
                }
                used.insert(key);
            }
        }
        for key in english.keys() {
            if !used.contains(key) {
                problems.push(format!("po 里多余的条目：{key:?}"));
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }
}
