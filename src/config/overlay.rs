//! 覆写文件（第七阶段设计 §3.1）：用户手写的一小份 YAML，并进订阅里。全局一份，每个订阅再一份。
//! 纯函数；端口、密钥、TUN 开关这些仍由 `config` 在它之后写入，这里写什么都改不了。
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};
use std::net::IpAddr;

const RULES: &str = "rules";
/// 列表类的键：(覆写里的键, 并进订阅的哪个键, 放前面)
const LISTS: [(&str, &str, bool); 6] = [
    ("prepend-rules", RULES, true),
    ("append-rules", RULES, false),
    ("prepend-proxies", "proxies", true),
    ("append-proxies", "proxies", false),
    ("prepend-proxy-groups", "proxy-groups", true),
    ("append-proxy-groups", "proxy-groups", false),
];
/// 逐层合并的键
const MAPS: [&str; 3] = ["dns", "hosts", "tun"];
/// 单个值的键：内核什么时候查一条连接是哪个程序发的
const LOOKUP: &str = "find-process-mode";
const LOOKUP_MODES: [&str; 3] = ["always", "strict", "off"];

/// 校验过的一份覆写
#[derive(Debug, Default)]
pub struct Overlay(Mapping);

/// 空文件、全是注释的算没有覆写。写了不认识的键要报错，不能悄悄忽略
pub fn parse(text: &str) -> Result<Overlay, String> {
    let mut v: Value = serde_yaml_ng::from_str(text)
        .map_err(|e| trf!("不是合法 YAML：{e}", "not valid YAML: {e}"))?;
    if v.is_null() {
        return Ok(Overlay::default());
    }
    crate::config::expand_merge(&mut v).map_err(|_| {
        tr!(
            "有不支持的 YAML 标签或展不开的合并键 <<",
            "unsupported YAML tags, or merge keys (<<) that cannot be expanded"
        )
    })?;
    let Value::Mapping(m) = v else {
        return Err(tr!(
            "顶层要写成“键: 值”",
            "the top level must be “key: value” pairs"
        )
        .into());
    };
    for (key, value) in &m {
        let key = scalar(key).unwrap_or_default();
        if let Some((_, target, _)) = LISTS.iter().find(|l| l.0 == key) {
            check_list(&key, target, value)?;
        } else if key == LOOKUP {
            // 写错的值会被 `config` 当成没写、悄悄换成 `always`，所以在这里就说
            let known = |v: &str| LOOKUP_MODES.iter().any(|m| v.eq_ignore_ascii_case(m));
            if !value.is_null() && !value.as_str().is_some_and(known) {
                return Err(trf!(
                    "{key} 只能写 always、strict、off",
                    "{key} must be always, strict or off"
                ));
            }
        } else if !MAPS.contains(&key.as_str()) {
            let known = LISTS.map(|l| l.0).into_iter().chain(MAPS).chain([LOOKUP]);
            let known = known.collect::<Vec<_>>().join(", ");
            return Err(trf!(
                "不认识的键 {key}，只能写 {known}",
                "unknown key {key}; only these are allowed: {known}"
            ));
        } else if !value.is_mapping() && !value.is_null() {
            return Err(trf!(
                "{key} 要写成“键: 值”",
                "{key} must be “key: value” pairs"
            ));
        }
    }
    Ok(Overlay(m))
}

fn check_list(key: &str, target: &str, value: &Value) -> Result<(), String> {
    let items = match value {
        Value::Null => return Ok(()),
        Value::Sequence(items) => items,
        _ => return Err(trf!("{key} 要写成列表", "{key} must be a list")),
    };
    for (i, item) in items.iter().enumerate() {
        let n = i + 1;
        if target == RULES && !item.is_string() {
            return Err(trf!(
                "{key} 第 {n} 条要写成一行文字",
                "item {n} of {key} must be a line of text"
            ));
        }
        if target != RULES && name_of(item).is_none() {
            return Err(trf!(
                "{key} 第 {n} 项没有 name",
                "item {n} of {key} has no name"
            ));
        }
    }
    Ok(())
}

/// 文字或数字。内核读名字时数字也当文字
fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn name_of(item: &Value) -> Option<String> {
    scalar(item.as_mapping()?.get("name")?)
}

/// 内核读规则类型时不分大小写、去掉两边空格（实测）
fn is_match(rule: &Value) -> bool {
    let kind = rule.as_str().and_then(|r| r.split(',').next());
    kind.is_some_and(|k| k.trim().eq_ignore_ascii_case("MATCH"))
}

pub fn apply(root: &mut Mapping, o: Overlay) {
    for (key, value) in o.0 {
        if value.is_null() || value.as_sequence().is_some_and(Vec::is_empty) {
            continue;
        }
        let Some((_, target, front)) = LISTS.iter().find(|l| key == l.0) else {
            if value.as_mapping().is_none_or(|m| !m.is_empty()) {
                merge(root.entry(key).or_insert(Value::Null), value);
            }
            continue;
        };
        let list = root.entry((*target).into()).or_insert(Value::Null);
        if list.is_null() {
            *list = Value::Sequence(vec![]);
        }
        // 订阅里形状不对的留给内核自检报错
        let (Value::Sequence(list), Value::Sequence(mut items)) = (list, value) else {
            continue;
        };
        if *target != RULES {
            items = replace_same_names(list, items);
        }
        let at = match (*front, *target) {
            (true, _) => 0,
            // `MATCH` 之后的规则永远命中不了
            (false, RULES) => list.len() - list.iter().rev().take_while(|r| is_match(r)).count(),
            _ => list.len(),
        };
        list.splice(at..at, items);
    }
}

/// 重名的在原位置换掉：内核不许重名，策略组的先后又决定界面上的先后。返回没有重名的
fn replace_same_names(list: &mut [Value], items: Vec<Value>) -> Vec<Value> {
    let mut new: Vec<Value> = Vec::new();
    for item in items {
        let name = name_of(&item);
        match list
            .iter_mut()
            .chain(new.iter_mut())
            .find(|old| name_of(old) == name)
        {
            Some(old) => *old = item,
            None => new.push(item),
        }
    }
    new
}

/// 映射逐层合并，别的整个换掉
fn merge(old: &mut Value, new: Value) {
    match (old, new) {
        (Value::Mapping(old), Value::Mapping(new)) => {
            for (k, v) in new {
                merge(old.entry(k).or_insert(Value::Null), v);
            }
        }
        (old, new) => *old = new,
    }
}

/// 给一条连接加规则时怎么匹配它
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum Match {
    Domain,
    Suffix,
    Ip,
    /// 程序名（不带路径）
    Process,
}

/// 能不能当规则的去向或程序名。内核按逗号切规则、去掉每段两边的空格，加引号也没用（实测），
/// 名字里有这些的写不进规则
pub fn usable_target(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !name.contains(|c| c == ',' || unprintable(c))
}

/// U+2028/2029 在 YAML 里算换行
pub fn unprintable(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// 写进 `prepend-rules` 的那一行
pub fn rule_line(m: Match, value: &str, target: &str) -> Result<String, String> {
    if !usable_target(target) {
        return Err(tr!(
            "这个策略组的名字写不进规则（有逗号、首尾空格或特殊字符）",
            "This group's name cannot be used in a rule (comma, leading or trailing space, or special characters)"
        )
        .into());
    }
    let ip = value.parse::<IpAddr>().map(|ip| ip.to_canonical());
    let bad = || trf!("不能给 {value} 加规则", "Cannot add a rule for {value}");
    let kind = match m {
        Match::Ip => {
            return match ip.map_err(|_| bad())? {
                // fake-ip 的缺省网段：内核临时编的地址，下次就换了
                IpAddr::V4(ip) if ip.octets()[0] == 198 && ip.octets()[1] & 0xfe == 18 => {
                    Err(bad())
                }
                // no-resolve：不能为了比这一条规则去解析所有域名
                IpAddr::V4(ip) => Ok(format!("IP-CIDR,{ip}/32,{target},no-resolve")),
                IpAddr::V6(ip) => Ok(format!("IP-CIDR6,{ip}/128,{target},no-resolve")),
            };
        }
        Match::Process => {
            // 中间可以有空格（`Google Chrome Helper`），别的限制和去向一样
            return match value.len() <= 253 && usable_target(value) {
                true => Ok(format!("PROCESS-NAME,{value},{target}")),
                false => Err(bad()),
            };
        }
        Match::Domain => "DOMAIN",
        Match::Suffix => "DOMAIN-SUFFIX",
    };
    let odd = |c: char| c == ',' || c.is_whitespace() || unprintable(c);
    if value.is_empty() || value.len() > 253 || value.contains(odd) || ip.is_ok() {
        return Err(bad());
    }
    Ok(format!("{kind},{value},{target}"))
}

const PREPEND: &str = "prepend-rules";

/// 把 `line` 放到 `prepend-rules` 的最前面；已经有同样条件的就把那条挪过来、换掉去向。
/// 文件是用户手写的，按文本改，别处一个字都不动。
// ponytail: 只认顶格的 `prepend-rules:` 加块列表这种写法，别的（行内列表、锚点等）请用户手动改；
// 要全支持得换成带位置信息的 YAML 解析器。
pub fn add_rule(text: &str, line: &str) -> Result<String, String> {
    let mut want = parse(text)?.0;
    let mut rules = prepended(&want);
    if rules.first().and_then(Value::as_str) == Some(line) {
        return Ok(text.into());
    }
    let same = rules
        .iter()
        .position(|r| r.as_str().is_some_and(|r| condition(r) == condition(line)));
    if let Some(i) = same {
        rules.remove(i);
    }
    rules.insert(0, line.into());
    want.insert(PREPEND.into(), Value::Sequence(rules));

    checked(insert(text, line, same), &want).ok_or_else(|| {
        tr!(
            "这份覆写的写法没法自动改，请手动编辑覆写文件加这条规则",
            "This override file is written in a way that cannot be changed automatically; edit it by hand to add the rule"
        )
        .into()
    })
}

/// 从 `prepend-rules` 里去掉内容就是 `line` 的那条，有几份相同的去掉第一份。和加的时候一样按文本改，
/// 那一行（连同行尾注释）之外一个字都不动
pub fn remove_rule(text: &str, line: &str) -> Result<String, String> {
    let mut want = parse(text)?.0;
    let mut rules = prepended(&want);
    let at = rules
        .iter()
        .position(|r| r.as_str() == Some(line))
        .ok_or(tr!(
            "里面没有这条规则，可能刚改过",
            "the rule is not in it; it may have just been edited"
        ))?;
    rules.remove(at);
    // 删空了键还在，后面什么都没有
    let left = match rules.is_empty() {
        true => Value::Null,
        false => Value::Sequence(rules),
    };
    want.insert(PREPEND.into(), left);
    checked(cut(text, at), &want).ok_or_else(|| {
        tr!(
            "这份覆写的写法没法自动改，请手动编辑",
            "This override file is written in a way that cannot be changed automatically; edit it by hand"
        )
        .into()
    })
}

/// `prepend-rules` 里的规则，按顺序。文件解析不了就当没有
pub fn own_rules(text: &str) -> Vec<String> {
    let rules = parse(text).map(|o| prepended(&o.0)).unwrap_or_default();
    let text = |r: &Value| r.as_str().map(String::from);
    rules.iter().filter_map(text).collect()
}

fn prepended(overlay: &Mapping) -> Vec<Value> {
    let rules = overlay.get(PREPEND).and_then(Value::as_sequence);
    rules.cloned().unwrap_or_default()
}

/// 按文本改总有想不到的写法：重新解析，和预想的完全一样才算数
fn checked(new: Option<String>, want: &Mapping) -> Option<String> {
    new.filter(|new| parse(new).is_ok_and(|got| got.0 == *want))
}

/// 规则的条件部分（前两段），比较用
fn condition(rule: &str) -> Vec<String> {
    let parts = rule.split(',').take(2);
    parts.map(|p| p.trim().to_lowercase()).collect()
}

/// `same` 是已有的第几条要换掉。认不出的写法返回 None
fn insert(text: &str, line: &str, same: Option<usize>) -> Option<String> {
    let eol = match text.find('\n') {
        Some(i) if text[..i].ends_with('\r') => "\r\n",
        _ => "\n",
    };
    // JSON 的双引号写法也是合法的 YAML；不加引号的话名字里的 `#`、`: ` 会断开
    let scalar = serde_json::to_string(line).ok()?;
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    let end_line = |l: &mut String| {
        if !l.ends_with('\n') {
            l.push_str(eol);
        }
    };

    let Some((key, colon)) = find_key(&lines) else {
        if let Some(last) = lines.last_mut() {
            end_line(last);
        }
        lines.push(format!("{PREPEND}:{eol}  - {scalar}{eol}"));
        return Some(lines.concat());
    };

    let (value, tail) = split_comment(&lines[key][colon..]);
    match value.trim() {
        "" => {}
        "~" | "null" | "Null" | "NULL" => lines[key] = format!("{}{tail}", &lines[key][..colon]),
        v if v.strip_prefix('[')?.strip_suffix(']')?.trim().is_empty() => {
            lines[key] = format!("{}{tail}", &lines[key][..colon])
        }
        _ => return None,
    }
    end_line(&mut lines[key]);

    let indent = item_indent(&lines, key).unwrap_or("  ").to_string();
    let Some(same) = same else {
        lines.insert(key + 1, format!("{indent}- {scalar}{eol}"));
        return Some(lines.concat());
    };

    let at = nth_item(&lines, key, &indent, same)?;
    let old = &lines[at];
    let start = indent.len() + 1;
    let start = start + old[start..].len() - old[start..].trim_start().len();
    let (_, tail) = split_comment(&old[start..]);
    let mut new = format!("{}{scalar}{tail}", &old[..start]);
    end_line(&mut new);
    if same == 0 {
        lines[at] = new;
    } else {
        lines.remove(at);
        lines.insert(key + 1, new);
    }
    Some(lines.concat())
}

/// 去掉第 `n` 条所在的那一行
fn cut(text: &str, n: usize) -> Option<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    let (key, _) = find_key(&lines)?;
    let at = nth_item(&lines, key, item_indent(&lines, key)?, n)?;
    lines.remove(at);
    Some(lines.concat())
}

/// `prepend-rules:` 在第几行，冒号之后的位置
fn find_key(lines: &[String]) -> Option<(usize, usize)> {
    let mut lines = lines.iter().enumerate();
    lines.find_map(|(i, l)| Some((i, key_end(l)?)))
}

fn is_item(l: &str) -> bool {
    l.starts_with("- ") || l.trim_end() == "-"
}

/// 第 `key` 行下面的块列表的缩进，None = 下面不是块列表
fn item_indent(lines: &[String], key: usize) -> Option<&str> {
    let first = lines[key + 1..]
        .iter()
        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .filter(|l| is_item(l.trim_start()))?;
    Some(&first[..first.len() - first.trim_start().len()])
}

/// 块列表的第 `n` 条在第几行
fn nth_item(lines: &[String], key: usize, indent: &str, n: usize) -> Option<usize> {
    let items = lines.iter().enumerate().skip(key + 1);
    let mut items = items.filter(|(_, l)| l.strip_prefix(indent).is_some_and(is_item));
    Some(items.nth(n)?.0)
}

/// 这一行是顶格的 `prepend-rules:` 时，冒号之后的位置
fn key_end(line: &str) -> Option<usize> {
    let l = line.trim_start_matches('\u{feff}');
    let quoted = |q: char| l.strip_prefix(q)?.strip_prefix(PREPEND)?.strip_prefix(q);
    let rest = l
        .strip_prefix(PREPEND)
        .or_else(|| quoted('\''))
        .or_else(|| quoted('"'))?;
    let rest = rest.trim_start_matches([' ', '\t']).strip_prefix(':')?;
    let ends = rest.is_empty() || rest.starts_with(char::is_whitespace);
    ends.then(|| line.len() - rest.len())
}

/// 切成（值, 值后面的空白、注释和换行）。`#` 在引号里、或前面没有空白时不是注释
fn split_comment(s: &str) -> (&str, &str) {
    let mut quote = None;
    let mut escaped = false;
    let mut prev = ' ';
    let mut end = s.len();
    for (i, c) in s.char_indices() {
        match quote {
            _ if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            // 单引号里的 `''` 会被当成关上又打开，结果一样
            None if matches!(c, '"' | '\'') && (prev.is_whitespace() || prev == c) => {
                quote = Some(c)
            }
            None if c == '#' && prev.is_whitespace() => {
                end = i;
                break;
            }
            None => {}
        }
        prev = c;
    }
    s.split_at(s[..end].trim_end().len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(s: &str) -> Value {
        serde_yaml_ng::from_str(s).unwrap()
    }

    #[test]
    fn parse_names_what_is_wrong() {
        for (text, hint) in [
            ("rules: []", "rules"),
            ("mixed-port: 1", "mixed-port"),
            ("prepend-rule: []", "prepend-rule"),
            ("5: x", "5"),
            ("- a", "顶层"),
            ("just text", "顶层"),
            ("prepend-rules: 'MATCH,DIRECT'", "prepend-rules"),
            ("append-rules: {a: b}", "append-rules"),
            ("prepend-rules: ['MATCH,DIRECT', {DOMAIN: x}]", "第 2 条"),
            ("prepend-rules: [null]", "第 1 条"),
            ("append-proxies: [{type: direct}]", "name"),
            ("prepend-proxies: [hk]", "name"),
            ("prepend-proxy-groups: [{name: [a]}]", "name"),
            ("dns: 5", "dns"),
            ("hosts: [a]", "hosts"),
            ("tun: true", "tun"),
            ("find-process-mode: fast", "find-process-mode"),
            ("find-process-mode: true", "find-process-mode"),
            ("find-process-mode: {}", "find-process-mode"),
            ("dns: {}\ndns: {}", "YAML"),
            ("dns: {", "YAML"),
            ("dns: !x {listen: '0.0.0.0:53'}", "标签"),
            ("dns: {? {<<: {a: 1}} : v}", "标签"),
        ] {
            let e = parse(text).unwrap_err();
            assert!(e.contains(hint), "{text}: {e}");
        }
        for text in [
            "",
            "# 只有注释\n",
            "---\n",
            "{}",
            "prepend-rules:\ndns:\n",
            "find-process-mode: always",
            "find-process-mode: Strict",
            "find-process-mode: off",
            "find-process-mode:",
            "prepend-rules: [a]\nappend-rules: [b]\nprepend-proxies: [{name: a}]\nappend-proxies: [{name: 5}]\nprepend-proxy-groups: []\nappend-proxy-groups: []\ndns: {}\nhosts: {}\ntun: {}\n",
            "append-proxy-groups: [&t {name: a, type: select}, {<<: *t, name: b}]",
        ] {
            parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        }
    }

    #[test]
    fn apply_cases() {
        for (what, sub, overlay, want) in [
            ("没有覆写", "{a: 1}", "", "{a: 1}"),
            (
                "空的不添键",
                "{a: 1}",
                "{prepend-rules: [], append-proxies: , dns: {}}",
                "{a: 1}",
            ),
            (
                "规则插在前面，追加的在 MATCH 之前",
                "{rules: ['DOMAIN,a,X', 'MATCH,X']}",
                "{prepend-rules: [p1, p2], append-rules: [z1, z2]}",
                "{rules: [p1, p2, 'DOMAIN,a,X', z1, z2, 'MATCH,X']}",
            ),
            (
                "内核认的几种 MATCH 写法，连着几个也一样",
                "{rules: [a, ' match , X', 'Match,Y']}",
                "{append-rules: [z]}",
                "{rules: [a, z, ' match , X', 'Match,Y']}",
            ),
            (
                "末尾不是 MATCH：放最后",
                "{rules: ['MATCH,X', 'MATCHING,a,X']}",
                "{append-rules: [z]}",
                "{rules: ['MATCH,X', 'MATCHING,a,X', z]}",
            ),
            (
                "订阅没有的就新建",
                "{rules: }",
                "{prepend-rules: [p], append-proxies: [{name: a}], prepend-proxy-groups: [{name: g}], hosts: {h: 1.1.1.1}}",
                "{rules: [p], proxies: [{name: a}], proxy-groups: [{name: g}], hosts: {h: 1.1.1.1}}",
            ),
            (
                "重名在原位置换掉，新的才放到头尾",
                "{proxies: [{name: a, port: 1}, {name: 5, port: 1}, {name: c}]}",
                "{prepend-proxies: [{name: '5', port: 2}, {name: p}], append-proxies: [{name: a, port: 2}, {name: z}]}",
                "{proxies: [{name: p}, {name: a, port: 2}, {name: '5', port: 2}, {name: c}, {name: z}]}",
            ),
            (
                "策略组同理",
                "{proxy-groups: [{name: G, proxies: [a]}, {name: H}]}",
                "{append-proxy-groups: [{name: G, proxies: [b]}, {name: Z}], prepend-proxy-groups: [{name: P}]}",
                "{proxy-groups: [{name: P}, {name: G, proxies: [b]}, {name: H}, {name: Z}]}",
            ),
            (
                "映射逐层合并，列表和标量整个换掉",
                "{dns: {enable: true, nameserver: [a, b], policy: {x: [1], y: 2}}, tun: {stack: gvisor}, hosts: {h: 1}}",
                "{dns: {nameserver: [c], policy: {x: [3], z: 4}, enable: }, tun: {stack: system, mtu: 1400}, hosts: {i: 2}}",
                "{dns: {enable: , nameserver: [c], policy: {x: [3], y: 2, z: 4}}, tun: {stack: system, mtu: 1400}, hosts: {h: 1, i: 2}}",
            ),
            (
                "单个值整个换掉",
                "{find-process-mode: always}",
                "find-process-mode: strict",
                "{find-process-mode: strict}",
            ),
            (
                "单个值空着不动订阅的",
                "{find-process-mode: off}",
                "find-process-mode:",
                "{find-process-mode: off}",
            ),
            (
                "形状不对的留给内核自检报错",
                "{rules: x, proxies: {a: 1}, proxy-groups: [5]}",
                "{prepend-rules: [p], append-proxies: [{name: a}], append-proxy-groups: [{name: g}]}",
                "{rules: x, proxies: {a: 1}, proxy-groups: [5, {name: g}]}",
            ),
        ] {
            let mut root = yaml(sub);
            apply(root.as_mapping_mut().unwrap(), parse(overlay).unwrap());
            assert_eq!(root, yaml(want), "{what}");
        }
    }

    #[test]
    fn rule_line_cases() {
        use Match::{Domain, Ip, Process, Suffix};
        for (m, value, target, want) in [
            (
                Domain,
                "www.example.com",
                "PROXY",
                "DOMAIN,www.example.com,PROXY",
            ),
            (
                Suffix,
                "例子.中国",
                "🚀 节点 选择",
                "DOMAIN-SUFFIX,例子.中国,🚀 节点 选择",
            ),
            (
                Ip,
                "1.2.3.4",
                "DIRECT",
                "IP-CIDR,1.2.3.4/32,DIRECT,no-resolve",
            ),
            (
                Ip,
                "::ffff:1.2.3.4",
                "DIRECT",
                "IP-CIDR,1.2.3.4/32,DIRECT,no-resolve",
            ),
            (
                Ip,
                "2001:db8::1",
                "REJECT",
                "IP-CIDR6,2001:db8::1/128,REJECT,no-resolve",
            ),
            // 程序名中间可以有空格和括号
            (
                Process,
                "Google Chrome Helper",
                "PROXY",
                "PROCESS-NAME,Google Chrome Helper,PROXY",
            ),
            (
                Process,
                "Code Helper (Renderer)",
                "DIRECT",
                "PROCESS-NAME,Code Helper (Renderer),DIRECT",
            ),
        ] {
            assert_eq!(rule_line(m, value, target).unwrap(), want);
        }
        let long = "a".repeat(254);
        for (m, value, target) in [
            (Domain, "", "PROXY"),
            (Domain, "a,b", "PROXY"),
            (Domain, "a b", "PROXY"),
            (Domain, "a\nb", "PROXY"),
            (Domain, "1.2.3.4", "PROXY"),
            (Suffix, "::1", "PROXY"),
            (Domain, long.as_str(), "PROXY"),
            (Ip, "example.com", "PROXY"),
            (Ip, "1.2.3.4/8", "PROXY"),
            (Ip, "fe80::1%en0", "PROXY"),
            // 内核临时编的地址，下次就换了
            (Ip, "198.18.0.5", "PROXY"),
            (Ip, "198.19.255.255", "PROXY"),
            (Ip, "::ffff:198.18.0.5", "PROXY"),
            (Domain, "a.example", "a,b"),
            (Domain, "a.example", " PROXY"),
            (Domain, "a.example", "PROXY "),
            (Domain, "a.example", ""),
            (Domain, "a.example", "a\u{7}b"),
            (Domain, "a.example", "a\u{2028}b"),
            // 逗号会拆开规则行；两端的空格内核会去掉，写了也匹配不上
            (Process, "a,b", "PROXY"),
            (Process, "", "PROXY"),
            (Process, " a", "PROXY"),
            (Process, "a\n", "PROXY"),
            (Process, long.as_str(), "PROXY"),
            (Process, "curl", "a,b"),
        ] {
            let e = rule_line(m, value, target);
            assert!(e.is_err(), "{value:?} {target:?}: {e:?}");
        }
    }

    /// 改的是用户手写的文件：除了那一行，一个字都不能动
    #[test]
    fn add_rule_keeps_the_text() {
        const LINE: &str = "DOMAIN,new.example,G \"x\" #1";
        const NEW: &str = r#""DOMAIN,new.example,G \"x\" #1""#;
        for (what, text, want) in [
            ("空文件", "", "prepend-rules:\n  - NEW\n"),
            (
                "只有注释，末尾没有换行",
                "# 说明\n# prepend-rules:\n#   - X",
                "# 说明\n# prepend-rules:\n#   - X\nprepend-rules:\n  - NEW\n",
            ),
            (
                "没有这个键",
                "hosts: {a: 1.1.1.1}  # c\n\nappend-rules:\n- a\n",
                "hosts: {a: 1.1.1.1}  # c\n\nappend-rules:\n- a\nprepend-rules:\n  - NEW\n",
            ),
            (
                "没有这个键，CRLF",
                "dns: {}\r\n",
                "dns: {}\r\nprepend-rules:\r\n  - NEW\r\n",
            ),
            (
                "值为空，后面还有别的键",
                "prepend-rules:\n\ndns: {}\n",
                "prepend-rules:\n  - NEW\n\ndns: {}\n",
            ),
            (
                "值为空，没有换行",
                "prepend-rules:",
                "prepend-rules:\n  - NEW\n",
            ),
            (
                "空列表",
                "prepend-rules: []   # 我的规则\ndns: {}\n",
                "prepend-rules:   # 我的规则\n  - NEW\ndns: {}\n",
            ),
            (
                "空列表的别的写法",
                "'prepend-rules' : [ ]\r\ndns: {}",
                "'prepend-rules' :\r\n  - NEW\r\ndns: {}",
            ),
            (
                "块列表，照它的缩进；注释留在原来那条上面",
                "# 头\nprepend-rules: # c\n\n    # 内网\n    - DOMAIN,a,DIRECT   # 行尾\n    - 'DOMAIN,b,X'\n\n# 尾\n",
                "# 头\nprepend-rules: # c\n    - NEW\n\n    # 内网\n    - DOMAIN,a,DIRECT   # 行尾\n    - 'DOMAIN,b,X'\n\n# 尾\n",
            ),
            (
                "不缩进的块列表，CRLF，末尾没有换行",
                "\"prepend-rules\":\r\n- a\r\n- b",
                "\"prepend-rules\":\r\n- NEW\r\n- a\r\n- b",
            ),
            (
                "带 BOM",
                "\u{feff}prepend-rules:\n  - a\n",
                "\u{feff}prepend-rules:\n  - NEW\n  - a\n",
            ),
            (
                "已有同样的条件：挪到最前面换去向，行尾注释跟着",
                "prepend-rules:\n  - DOMAIN-SUFFIX,example,A\n  - domain, New.example ,B  # 记一笔\n  - c\n",
                "prepend-rules:\n  - NEW  # 记一笔\n  - DOMAIN-SUFFIX,example,A\n  - c\n",
            ),
            (
                "同样的条件在最后一行，带引号，没有换行",
                "prepend-rules:\n  - a\n  - 'DOMAIN,new.example,B'",
                "prepend-rules:\n  - NEW\n  - a\n",
            ),
            (
                "同样的条件就在第一条，引号里有转义和 #",
                "prepend-rules:\n  # 上面的注释\n  -  \"DOMAIN,new\\x2eexample,\\\" #B\" # c\n",
                "prepend-rules:\n  # 上面的注释\n  -  NEW # c\n",
            ),
        ] {
            let got = add_rule(text, LINE).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(got, want.replace("NEW", NEW), "{what}");
            // 再加一次什么都不变
            assert_eq!(add_rule(&got, LINE).unwrap(), got, "{what}");
        }

        for (what, text) in [
            ("行内列表", "prepend-rules: [a, b]\n"),
            ("跨行的行内列表", "prepend-rules: [\n  a,\n]\n"),
            ("整个文件是一个行内映射", "{prepend-rules: [a]}\n"),
            ("空的行内映射", "{}\n"),
            ("锚点", "prepend-rules: &r\n  - a\nappend-rules: *r\n"),
            (
                "要改的那条跨了两行",
                "prepend-rules:\n  - DOMAIN,\n    new.example,B\n",
            ),
            ("后面还有一份文档", "dns: {}\n...\n"),
        ] {
            let e = add_rule(text, LINE).unwrap_err();
            assert!(e.contains("手动"), "{what}: {e}");
        }
        let e = add_rule("rules: []\n", LINE).unwrap_err();
        assert!(e.contains("不认识的键"), "本来就坏着的说原来的错：{e}");
    }

    /// 删的也是用户手写的文件：只少那一行，别处一个字都不动
    #[test]
    fn remove_rule_keeps_the_text() {
        const LINE: &str = "DOMAIN,a.example,X";
        for (what, text, want) in [
            (
                "中间一条：注释、空行、缩进不动，它自己的行尾注释跟着走",
                "# 头\nprepend-rules: # c\n\n    # 内网\n    - b # LINE\n    - LINE   # 行尾\n\n    # - LINE\n    - c\n# 尾\ndns: {}\n",
                "# 头\nprepend-rules: # c\n\n    # 内网\n    - b # LINE\n\n    # - LINE\n    - c\n# 尾\ndns: {}\n",
            ),
            (
                "第一条，不缩进，CRLF",
                "\"prepend-rules\":\r\n- LINE\r\n- b\r\ndns: {}",
                "\"prepend-rules\":\r\n- b\r\ndns: {}",
            ),
            (
                "最后一条，末尾没有换行",
                "prepend-rules:\r\n- b\r\n- LINE",
                "prepend-rules:\r\n- b\r\n",
            ),
            (
                "双引号，里面有转义",
                "prepend-rules:\n  - \"DOMAIN,a\\x2eexample,X\" # c\n  - b\n",
                "prepend-rules:\n  - b\n",
            ),
            (
                "单引号",
                "prepend-rules:\n  - b\n  -   'LINE'\n",
                "prepend-rules:\n  - b\n",
            ),
            (
                "只有这一条：键和注释留着",
                "prepend-rules: # 我的\n  # 说明\n  - LINE\ndns: {}\n",
                "prepend-rules: # 我的\n  # 说明\ndns: {}\n",
            ),
            (
                "相同的有几份，删第一份",
                "prepend-rules:\n  - b\n  - LINE # 一\n  - c\n  - LINE # 二\n",
                "prepend-rules:\n  - b\n  - c\n  - LINE # 二\n",
            ),
            (
                "别的键里相同的不动",
                "append-rules:\n  - LINE\nprepend-rules:\n  - b\n  - LINE\nappend-proxies: []\n",
                "append-rules:\n  - LINE\nprepend-rules:\n  - b\nappend-proxies: []\n",
            ),
        ] {
            let fill = |s: &str| s.replace("LINE", LINE);
            let got = remove_rule(&fill(text), LINE).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(got, fill(want), "{what}");
            parse(&got).unwrap_or_else(|e| panic!("{what}: {e}"));
        }

        for (what, text) in [
            ("行内列表", "prepend-rules: ['LINE', b]\n"),
            ("整个文件是一个行内映射", "{prepend-rules: ['LINE']}\n"),
            (
                "别处引用了整个列表",
                "prepend-rules: &r\n  - LINE\nappend-rules: *r\n",
            ),
            (
                "别处引用了这一条",
                "prepend-rules:\n  - &r LINE\nappend-rules: [*r]\n",
            ),
            ("写在下一行", "prepend-rules:\n  -\n    LINE\n  - b\n"),
        ] {
            let e = remove_rule(&text.replace("LINE", LINE), LINE).unwrap_err();
            assert!(e.contains("手动"), "{what}: {e}");
        }

        for (what, text, line) in [
            ("空文件", "", LINE),
            ("空列表", "prepend-rules:\n", LINE),
            ("在注释里", "prepend-rules:\n  # - LINE\n  - b\n", LINE),
            (
                "去向不同",
                "prepend-rules:\n  - LINE\n",
                "DOMAIN,a.example,Y",
            ),
            (
                "只对上一部分",
                "prepend-rules:\n  - LINE\n",
                "DOMAIN,a.example",
            ),
            (
                "带着别的内容",
                "prepend-rules:\n  - LINE\n",
                "DOMAIN,a.example,X\n  - MATCH,X",
            ),
        ] {
            let e = remove_rule(&text.replace("LINE", LINE), line).unwrap_err();
            assert!(e.contains("没有这条规则"), "{what}: {e}");
        }
        let e = remove_rule("rules: []\n", LINE).unwrap_err();
        assert!(e.contains("不认识的键"), "本来就坏着的说原来的错：{e}");
    }

    #[test]
    fn own_rules_cases() {
        for (text, want) in [
            ("", &[][..]),
            ("append-rules: [a]", &[]),
            ("prepend-rules:\n", &[]),
            (
                "prepend-rules:\n  - b # c\n  # - x\n  - 'a'\n  - b\n",
                &["b", "a", "b"],
            ),
            ("prepend-rules: [a, 'DOMAIN,x,Y']", &["a", "DOMAIN,x,Y"]),
            // 解析不了的
            ("prepend-rules: [a]\nrules: []", &[]),
            ("prepend-rules: [", &[]),
        ] {
            assert_eq!(own_rules(text), want, "{text}");
        }
    }
}
