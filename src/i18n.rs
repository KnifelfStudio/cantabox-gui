//! 界面语言（4c 设计 §5）。只有中、英两种，进程内一个开关。
//! `.slint` 里的文字另用打包的 `.po`；内核原样输出和只打到 stderr 的信息不翻。
use std::sync::Mutex;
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

/// 一条文字的一种语言，拆成字面段和参数
struct Side {
    /// 比参数多一段，哪一段都可能是空的
    text: Vec<String>,
    /// 参数名；没有名字的是它的序号
    args: Vec<String>,
}

impl Side {
    fn new(template: &str, format: bool) -> Side {
        if !format {
            return Side {
                text: vec![template.into()],
                args: vec![],
            };
        }
        let (mut text, mut args, mut unnamed) = (vec![String::new()], vec![], 0);
        let mut chars = template.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '{' && chars.peek() != Some(&'{') {
                let inside: String = chars.by_ref().take_while(|c| *c != '}').collect();
                // 冒号后面是写法（`{x:?}`），和取参数无关
                let mut name = inside.split(':').next().unwrap_or("").to_string();
                if name.is_empty() {
                    name = unnamed.to_string();
                    unnamed += 1;
                }
                args.push(name);
                text.push(String::new());
                continue;
            }
            if matches!(c, '{' | '}') {
                chars.next(); // 成对写的是一个花括号
            }
            text.last_mut().unwrap().push(c);
        }
        Side { text, args }
    }

    /// 除标点空白外不到两个字的，像 `{a}：{b}`，什么都套得上，不能用来认
    fn telling(&self) -> bool {
        let all = self.text.iter().flat_map(|t| t.chars());
        all.filter(|c| c.is_alphanumeric()).nth(1).is_some()
    }

    fn len(&self) -> usize {
        self.text.iter().map(|t| t.chars().count()).sum()
    }

    /// `s` 是不是照这条拼出来的；是就给出各个参数。每一段都取最靠前的一处，不回头再试
    fn capture<'a>(&self, s: &'a str) -> Option<Vec<&'a str>> {
        let (last, rest) = self.text.split_last()?;
        let Some((first, middle)) = rest.split_first() else {
            return (s == last).then(Vec::new);
        };
        let mut left = s.strip_prefix(first.as_str())?;
        left = left.strip_suffix(last.as_str())?;
        let mut got = Vec::with_capacity(self.args.len());
        for text in middle {
            let (arg, tail) = left.split_once(text.as_str())?;
            got.push(arg);
            left = tail;
        }
        got.push(left);
        // 同一个参数写了两次，两处得一样
        let mut each = self.args.iter().zip(&got);
        each.all(|(name, v)| self.arg(name, &got) == Some(v))
            .then_some(got)
    }

    fn arg<'a>(&self, name: &str, got: &[&'a str]) -> Option<&'a str> {
        Some(got[self.args.iter().position(|a| a == name)?])
    }

    fn fill(&self, value: impl Fn(&str) -> Option<String>) -> Option<String> {
        let mut out = self.text[0].clone();
        for (name, text) in self.args.iter().zip(&self.text[1..]) {
            out += &value(name)?;
            out += text;
        }
        Some(out)
    }
}

type Known = (Side, Side);

/// 这个进程走到过的 `tr!`、`trf!`：(中文, 英文)
// ponytail: 只认走到过的。托盘重启前记下的、TUN 服务那个进程拼好送来的，这次运行里没走到同一处就翻不了，原样显示
// （只走到过里层或外层的，翻一半，中英夹杂）；
// 名字恰好和界面用语一字不差的（叫“直连”的节点）会跟着翻。要彻底就存错误的种类和参数，显示时才拼成文字
static KNOWN: Mutex<Vec<Known>> = Mutex::new(Vec::new());

/// 由 `tr!`、`trf!` 调。`format`：是不是格式串，只有格式串里的花括号有特别的意思
pub fn learn(zh: &str, en: &str, format: bool) {
    let sides = (Side::new(zh, format), Side::new(en, format));
    KNOWN.lock().unwrap_or_else(|e| e.into_inner()).push(sides);
}

/// 内核日志只留几行，再长的不会是给人看的一句话
const MAX: usize = 32 << 10;
/// 一层上下文套一层原因，实际最多四层
const DEPTH: usize = 6;

/// 已经拼好的一句话换一种语言：记下来的错误，要跟着后来换的语言走（操作反馈设计 §10）。
/// 认不出的（内核的原文、文件名）、已经是那种语言的，原样返回
pub fn translate(s: &str, to_en: bool) -> String {
    let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    translate_with(&known, s, to_en, DEPTH)
}

/// 换成当前语言
pub fn localize(s: &str) -> String {
    translate(s, en())
}

fn translate_with(known: &[Known], s: &str, to_en: bool, depth: usize) -> String {
    if depth == 0 || s.len() > MAX {
        return s.into();
    }
    let hits = known.iter().filter_map(|(zh, en)| {
        let (from, to) = if to_en { (zh, en) } else { (en, zh) };
        Some((from, to, from.capture(s)?))
    });
    let hits = hits.filter(|(from, ..)| from.telling());
    // 套得上好几条时先要开头有固定字的：“上下文：原因”里，以参数开头的原因会把上下文吞进参数，语序就乱了。
    // 再挑固定的字最多的
    let best = hits.max_by_key(|(from, ..)| (!from.text[0].is_empty(), from.len()));
    best.and_then(|(from, to, got)| {
        // 参数可能也是我们拼的（“上下文：原因”），再翻一遍
        to.fill(|name| {
            let arg = from.arg(name, &got)?;
            Some(translate_with(known, arg, to_en, depth - 1))
        })
    })
    .unwrap_or_else(|| s.into())
}

/// 每个调用处第一次走到时登记一次
macro_rules! learn {
    ($zh:literal, $en:literal, $format:literal) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| $crate::i18n::learn($zh, $en, $format));
    }};
}

/// `tr!("中文", "English")` → `&'static str`
macro_rules! tr {
    ($zh:literal, $en:literal) => {{
        learn!($zh, $en, false);
        if $crate::i18n::en() { $en } else { $zh }
    }};
}

/// 带参数的那种，两种语言的占位要一一对应（`format!` 会在编译期拦下漏掉的）
macro_rules! trf {
    ($zh:literal, $en:literal $(, $a:expr)* $(,)?) => {{
        learn!($zh, $en, true);
        if $crate::i18n::en() {
            format!($en $(, $a)*)
        } else {
            format!($zh $(, $a)*)
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// 有这些模板时怎么翻。第三项：是不是格式串
    #[test]
    fn translate_cases() {
        let known: Vec<Known> = [
            ("订阅不存在", "The subscription no longer exists", false),
            ("更新的内容", "The update", false),
            ("好", "ok", false),
            ("写成 {a}", "Write {a}", false),
            (
                "读取订阅失败：{e}",
                "Cannot read the subscription: {e}",
                true,
            ),
            ("失败：{e}", "Failed: {e}", true),
            ("{} 配置自检失败：{}", "{} config check failed: {}", true),
            (
                "{what}有错。原因：{e}",
                "{what} is wrong. Reason: {e}",
                true,
            ),
            (
                "{key} 第 {n} 项没有 name",
                "item {n} of {key} has no name",
                true,
            ),
            ("{a} 换成了 {b}，{a} 不再用", "{b} replaced {a}", true),
            ("{busy}。换一个端口", "{busy}. Pick another port", true),
            (
                "端口 {port:>5} 用不了：{why:?}",
                "Port {port:>5} is taken: {why:?}",
                true,
            ),
            ("用 {{{x}}} 括起来", "Wrap it in {{{x}}}", true),
            ("{what}：{msg}", "{what}: {msg}", true),
            ("{n} 个", "{n} it", true),
            ("全局覆写出错：{e}", "Global override failed: {e}", true),
            (
                "{key} 第 {n} 条要写成一行文字",
                "item {n} of {key} must be a line of text",
                true,
            ),
            (
                "这个订阅需要 sing-box：{e}",
                "This subscription needs sing-box: {e}",
                true,
            ),
            (
                "订阅含 naive/snell 节点，需要 sing-box：{e}",
                "The subscription has naive/snell nodes, which need sing-box: {e}",
                true,
            ),
            (
                "找不到 {}。已查找：{}（可用环境变量 {} 指定）",
                "{} not found. Looked in: {} (set it with the {} environment variable)",
                true,
            ),
        ]
        .map(|(zh, en, format)| (Side::new(zh, format), Side::new(en, format)))
        .into();
        let log =
            "time=\"T\" level=info msg=\"Start\"\nlevel=error msg=\"proxy [香港：1] not found\"";
        for (zh, en) in [
            ("订阅不存在", "The subscription no longer exists"),
            ("写成 {a}", "Write {a}"),
            (
                "读取订阅失败：No such file",
                "Cannot read the subscription: No such file",
            ),
            // 字面长的那条胜出，参数自己也翻
            (
                "读取订阅失败：订阅不存在",
                "Cannot read the subscription: The subscription no longer exists",
            ),
            (
                "更新的内容有错。原因：失败：订阅不存在",
                "The update is wrong. Reason: Failed: The subscription no longer exists",
            ),
            // 两种语言里先后不一样、同一个出现两次
            ("rules 第 3 项没有 name", "item 3 of rules has no name"),
            (
                "端口   443 用不了：\"x\"。换一个端口",
                "Port   443 is taken: \"x\". Pick another port",
            ),
            ("用 {x} 括起来", "Wrap it in {x}"),
            ("甲 换成了 乙，甲 不再用", "乙 replaced 甲"),
            // 里层的固定字更多、又以参数开头：外层的上下文不能被它吞进参数里
            (
                "全局覆写出错：prepend-rules 第 2 条要写成一行文字",
                "Global override failed: item 2 of prepend-rules must be a line of text",
            ),
            (
                "这个订阅需要 sing-box：找不到 sing-box。已查找：/a（可用环境变量 X 指定）",
                "This subscription needs sing-box: sing-box not found. Looked in: /a (set it with the X environment variable)",
            ),
            (
                "订阅含 naive/snell 节点，需要 sing-box：找不到 sing-box。已查找：/a（可用环境变量 X 指定）",
                "The subscription has naive/snell nodes, which need sing-box: sing-box not found. Looked in: /a (set it with the X environment variable)",
            ),
        ] {
            assert_eq!(translate_with(&known, zh, true, DEPTH), en);
            assert_eq!(translate_with(&known, en, false, DEPTH), zh);
            // 已经是那种语言的不动
            assert_eq!(translate_with(&known, zh, false, DEPTH), zh);
            assert_eq!(translate_with(&known, en, true, DEPTH), en);
        }
        let to_en = |s: &str| translate_with(&known, s, true, DEPTH);
        // 内核的原文（带着换行、中文节点名）一个字都不动
        let checked = |zh: &str| format!("更新的内容有错。原因：mihomo 配置自检失败：{zh}");
        assert_eq!(
            to_en(&checked(log)),
            format!("The update is wrong. Reason: mihomo config check failed: {log}")
        );
        // 同一个参数两处不一样：不是照那条拼的。没几个字的、没登记过的也不动
        for same in [
            "甲 换成了 乙，丙 不再用",
            "",
            "好",
            "香港：订阅不存在",
            "3 个",
            "没见过的话",
        ] {
            assert_eq!(to_en(same), same);
        }
        // 太长的不翻；到得了上限的也不会算不完
        let long = "失败：".repeat(MAX / "失败：".len());
        assert!(to_en(&long).starts_with("Failed: Failed: "));
        let long = long + "失败：";
        assert_eq!(to_en(&long), long);
    }

    /// 走到过的才认得；两种宏都登记
    #[test]
    fn macros_teach_translate() {
        let (what, n) = (tr!("登记的甲", "taught A"), 3);
        let said = trf!(
            "登记了 {n} 次{}：{what}",
            "taught {n} times{}: {what}",
            "。"
        );
        assert_eq!(said, "登记了 3 次。：登记的甲");
        assert_eq!(translate(&said, true), "taught 3 times。: taught A");
        assert_eq!(translate("taught 3 times。: taught A", false), said);
    }

    /// 源码里从 `at` 开始的字符串字面量，和它后面的位置
    fn literal(src: &str, at: usize) -> Option<(String, usize)> {
        let mut chars = src[at..].char_indices();
        chars
            .find(|(_, c)| !c.is_whitespace() && *c != ',')
            .filter(|(_, c)| *c == '"')?;
        let mut out = String::new();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return Some((out, at + i + 1)),
                '\\' => match chars.next()?.1 {
                    'n' => out.push('\n'),
                    c => out.push(c),
                },
                _ => out.push(c),
            }
        }
        None
    }

    /// 源码里全部的 `tr!`、`trf!`
    fn everything() -> Vec<Known> {
        let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut out = Vec::new();
        while let Some(dir) = dirs.pop() {
            for file in std::fs::read_dir(dir).unwrap() {
                let path = file.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("i18n.rs")
                {
                    let src = std::fs::read_to_string(&path).unwrap();
                    for (mark, format) in [("tr!(", false), ("trf!(", true)] {
                        // `include_str!(` 不是
                        let ours = |i: &usize| !src[..*i].ends_with(char::is_alphanumeric);
                        for i in src.match_indices(mark).map(|m| m.0).filter(ours) {
                            let (zh, at) = literal(&src, i + mark.len()).unwrap();
                            let (en, _) = literal(&src, at).unwrap();
                            out.push((Side::new(&zh, format), Side::new(&en, format)));
                        }
                    }
                }
            }
        }
        assert!(out.len() > 500, "只找到 {} 条", out.len());
        out
    }

    /// 每一条都翻得过去、翻得回来：两种语言的参数对得上，也没有别的更长的冒认
    #[test]
    fn every_message_translates_both_ways() {
        let known = everything();
        for to_en in [true, false] {
            let pairs = known
                .iter()
                .map(|(zh, en)| if to_en { (zh, en) } else { (en, zh) });
            let mut want: HashMap<String, Vec<String>> = HashMap::new();
            for (from, to) in pairs.filter(|(from, _)| from.telling()) {
                // 参数按在 `from` 里的先后编号：同一句话在两处用的名字可能不一样
                let number = |name: &str| from.args.iter().position(|a| a == name);
                let filled = |side: &Side| side.fill(|name| Some(format!("<{}>", number(name)?)));
                let (Some(from), Some(to)) = (filled(from), filled(to)) else {
                    panic!("两种语言的参数对不上：{:?} {:?}", from.text, to.text);
                };
                want.entry(from).or_default().push(to);
            }
            for (from, to) in want {
                let got = translate_with(&known, &from, to_en, DEPTH);
                assert!(to.contains(&got), "{from}\n翻成了 {got}\n应当是 {to:?}");
            }
        }
    }

    /// 内核和系统的英文原文，不能被哪一条套上改掉几个字
    #[test]
    fn kernel_output_stays_as_it_is() {
        let known = everything();
        for said in [
            "time=\"2026-12-25T10:00:00Z\" level=info msg=\"Start initial configuration in progress\"\n\
             time=\"2026-12-25T10:00:00Z\" level=error msg=\"proxy group[2]: 自动: 'x' not found\"\n\
             configuration file /x/candidate.yaml test failed",
            "level=fatal msg=\"Parse config error: rules[0] [GEOIP,CN,P] error: can't download MMDB: context deadline exceeded\"",
            "FATAL[0000] decode config at /x/main.json: outbounds[0]: unknown outbound type: nonsense",
            "FATAL[0010] start service: start router: initialize rule-set[0]: dial tcp 127.0.0.1:1: connect: connection refused",
            "initialize outbound[0] failed: missing password",
            "server returned 403 Forbidden",
            "No such file or directory (os error 2)",
            "io: Connection reset by peer",
            "** Error: Unable to find item in network database.",
        ] {
            for to_en in [true, false] {
                assert_eq!(translate_with(&known, said, to_en, DEPTH), said);
            }
        }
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
