//! 覆写文件（第七阶段设计 §3.1）：用户手写的一小份 YAML，并进订阅里。全局一份，每个订阅再一份。
//! 纯函数；端口、密钥、TUN 开关这些仍由 `config` 在它之后写入，这里写什么都改不了。
use serde_yaml_ng::{Mapping, Value};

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
        } else if !MAPS.contains(&key.as_str()) {
            let known = LISTS.map(|l| l.0).into_iter().chain(MAPS);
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
            if value.as_mapping().is_some_and(|m| !m.is_empty()) {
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
}
