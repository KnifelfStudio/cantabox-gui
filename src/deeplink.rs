//! `clash://install-config?url=…&name=…`（第七阶段设计 §3.3），和只有我们认的 `cantabox://`，规则一样；
//! sing-box 官方的是 `sing-box://import-remote-profile?url=…#名称`，有的网页把协议名写成 `singbox`。
//! 任何网页都能触发，所以这里只认出内容，
//! 要不要添加由用户在窗口里确认，确认之前不联网。报错里不带链接的内容：订阅地址等同密码。

use crate::subscription::{host_of, is_http, percent_decode};

/// 认得的链接：（协议, 导入时先选好的订阅类型）。界面上、系统里各登记各的
pub const SCHEMES: [(&str, &str); 4] = [
    ("clash", "mihomo"),
    ("sing-box", "singbox"),
    ("singbox", "singbox"),
    ("cantabox", "cantabox"),
];
/// 正常的链接几百字节；再长的不是订阅
const MAX_LINK: usize = 8192;
const MAX_NAME: usize = 64;

#[derive(Clone, PartialEq)]
#[cfg_attr(test, derive(Debug))]
pub struct Import {
    pub url: String,
    /// 可以为空
    pub name: String,
    /// 订阅类型，按协议定的
    pub kind: &'static str,
}

/// （订阅类型, `://` 后面的部分）；不是我们认得的链接是 None
fn split(s: &str) -> Option<(&'static str, &str)> {
    let (scheme, rest) = s.split_once("://")?;
    let known = SCHEMES.iter().find(|k| scheme.eq_ignore_ascii_case(k.0))?;
    Some((known.1, rest))
}

/// 是不是要交给 `parse` 的链接
pub fn is_link(s: &str) -> bool {
    split(s).is_some()
}

pub fn parse(link: &str) -> Result<Import, String> {
    if link.len() > MAX_LINK {
        return Err(tr!("链接太长", "The link is too long").into());
    }
    let unknown = tr!(
        "不认识的链接，只支持导入订阅的",
        "Unknown link; only links that import a subscription are supported"
    );
    let (kind, rest) = split(link).ok_or(unknown)?;
    let (action, query) = rest.split_once('?').unwrap_or_default();
    let action = action.trim_end_matches('/');
    // 名称在 `#` 后面的只有 sing-box 的写法；`install-config` 里的 `#` 照旧算地址自己的
    let (query, title) = if action.eq_ignore_ascii_case("import-remote-profile") {
        query.split_once('#').unwrap_or((query, ""))
    } else if action.eq_ignore_ascii_case("install-config") {
        (query, "")
    } else {
        return Err(unknown.into());
    };
    let url = param(query, "url=").and_then(sub_url).ok_or(tr!(
        "链接里没有能用的订阅地址（只支持 http、https）",
        "The link has no usable subscription URL (http or https only)"
    ))?;
    let name = if title.is_empty() {
        let name = param(query, "name=").and_then(|n| n.split('&').next());
        name.unwrap_or_default().replace('+', " ")
    } else {
        title.into() // `#` 后面的 `+` 就是加号
    };
    Ok(Import {
        url,
        name: clean(&percent_decode(&name), MAX_NAME),
        kind,
    })
}

/// 参数之后的全部内容：订阅地址常常没转义，自己就带着 `&`，不能按 `&` 切
fn param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    let inner = || Some(&query[query.find(&format!("&{key}"))? + 1 + key.len()..]);
    query.strip_prefix(key).or_else(inner)
}

fn sub_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let start = if is_http(raw) {
        raw.find("://")? + 3
    } else {
        0
    };
    // `&` 前面没有 `/`、`?`，就不是地址自己的（地址转义过，或者只有域名），后面是链接的下一个参数
    let end = match raw[start..].find(['/', '?', '&']) {
        Some(i) if raw[start + i..].starts_with('&') => start + i,
        _ => raw.len(),
    };
    // 有的面板转义了两次。没转义的不能解：里面的 `%26` 是地址自己的
    let mut url = raw[..end].to_string();
    for _ in 0..2 {
        if !is_http(&url) {
            url = percent_decode(&url);
        }
    }
    if !is_http(&url) {
        return None;
    }
    // 协议统一成小写：和手填的同一个地址才比得上（`Engine::same_sub` 按原文比）
    let at = url.find("://")?;
    url[..at].make_ascii_lowercase();
    // 确认框里显示的是 `host_of`，要和真正去连的是同一个
    let uri: ureq::http::Uri = url.parse().ok()?;
    let host = uri.host().filter(|h| !h.is_empty())?;
    (host == host_of(&url)).then_some(url)
}

/// 从网上来的一行文字（链接里的名称、订阅名、节点名、查 IP 的应答）拿去显示之前：
/// 去掉控制字符、看不见的字符、改变书写方向的字符，它们会让确认框和菜单显示成别的样子；最多 `max` 个字
pub fn clean(name: &str, max: usize) -> String {
    let odd = |c: char| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}' | '\u{e0000}'..='\u{e007f}')
    };
    let clean: String = name.chars().filter(|c| !odd(*c)).collect();
    let clean: String = clean.trim().chars().take(max).collect();
    clean.trim_end().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cases() {
        let long_name = format!(
            "clash://install-config?url=https://a.example&name={}",
            "名".repeat(80)
        );
        let n64 = "名".repeat(64);
        for (link, url, name) in [
            (
                "clash://install-config?url=https%3A%2F%2Fa.example%2Fs%3Ft%3D1%26u%3D2&name=My%20VPN",
                "https://a.example/s?t=1&u=2",
                "My VPN",
            ),
            // 没转义的，自己带 `&`；分不清后面的 name 是谁的，地址里就留着
            (
                "clash://install-config?name=A+B&url=https://a.example/s?t=1&u=2",
                "https://a.example/s?t=1&u=2",
                "A B",
            ),
            (
                "clash://install-config?url=https://a.example/s?t=1&u=2&name=x",
                "https://a.example/s?t=1&u=2&name=x",
                "x",
            ),
            // 转了两次
            (
                "CLASH://Install-Config/?url=https%253A%252F%252Fa.example%252Fs%253Ft%253D%252541&name=",
                "https://a.example/s?t=%41",
                "",
            ),
            // 只转了一半
            (
                "clash://install-config?url=https%3A%2F%2Fa.example/a&b/f?token=1",
                "https://a.example/a&b/f?token=1",
                "",
            ),
            // 没转义的原样用：里面的 %26 是订阅地址自己的
            (
                "clash://install-config?url=HTTP://a.example:8080/s?t=a%26b",
                "http://a.example:8080/s?t=a%26b",
                "",
            ),
            (
                "clash://install-config?name=myurl=notes&url=http://[::1]:80/s",
                "http://[::1]:80/s",
                "myurl=notes",
            ),
            // 名称来自网页：控制字符、改变书写方向的字符去掉，限长
            (
                "clash://install-config?url=https://a.example&name=%20a%0A%1Bb%E2%80%AEc%E2%81%A6%E2%80%8B%20",
                "https://a.example",
                "abc",
            ),
            (&long_name, "https://a.example", &n64),
        ] {
            // 我们自己的 `cantabox://` 规则完全一样
            let ours = format!("CantaBox{}", &link["clash".len()..]);
            for (link, kind) in [(link, "mihomo"), (&ours, "cantabox")] {
                assert!(is_link(link));
                let want = Import {
                    url: url.into(),
                    name: name.into(),
                    kind,
                };
                assert_eq!(parse(link).as_ref(), Ok(&want), "{link}");
            }
        }

        let long = format!(
            "clash://install-config?url=https://secret.example/{}",
            "a".repeat(8192)
        );
        for link in [
            "clash://install-config?url=file:///secret",
            "clash://install-config?url=/secret/passwd",
            "clash://install-config?url=javascript:alert('secret')",
            "clash://install-config?url=ftp%3A%2F%2Fsecret.example",
            "clash://install-config?url=clash%3A%2F%2Finstall-config",
            "clash://install-config?url=https://",
            "clash://install-config?url=https:///secret",
            "clash://install-config?url=https://:80/secret",
            "clash://install-config?url=https%3A%2F%2Fsecret.example%2Fa%20b",
            "clash://install-config?url=https%3A%2F%2Fsecret.example%2F%0A",
            "clash://install-config?url=https%3A%2F%2Fsecret%E2%80%AE.example%2F",
            "clash://install-config?url=https%3A%2F%2Fa.example%5C@secret.example%2F",
            "clash://install-config?url=",
            "clash://install-config?name=secret",
            "clash://install-config?name=myurl=secret",
            "clash://install-config",
            "clash://other?url=https://secret.example",
            "clash://",
            "cantabox://other?url=https://secret.example",
            "cantabox://install-config?url=cantabox%3A%2F%2Finstall-config",
            "sing-box://other?url=https://secret.example",
            "sing-box://import-remote-profile#secret",
            "singbox://import-remote-profile?url=file:///secret",
            "clash:install-config?url=https://secret.example",
            "http://secret.example",
            "",
            &long,
        ] {
            let e = parse(link).unwrap_err();
            assert!(!e.is_empty() && !e.contains("secret"), "{link}: {e}");
        }
    }

    /// sing-box 官方的写法：名称在 `#` 后面。有的网页协议名不带连字符，名称也写成参数
    #[test]
    fn sing_box_links() {
        for (rest, url, name) in [
            (
                "import-remote-profile?url=https%3A%2F%2Fa.example%2Fs%3Ft%3D1%26u%3D2#My%20VPN+1",
                "https://a.example/s?t=1&u=2",
                "My VPN+1",
            ),
            // 没转义的地址
            (
                "Import-Remote-Profile/?url=https://a.example/s?t=1&u=2#%E5%90%8D%0A",
                "https://a.example/s?t=1&u=2",
                "名",
            ),
            (
                "import-remote-profile?url=https%3A%2F%2Fa.example%2Fs&name=A+B",
                "https://a.example/s",
                "A B",
            ),
            (
                "import-remote-profile?url=https%3A%2F%2Fa.example%2Fs#",
                "https://a.example/s",
                "",
            ),
            (
                "install-config?url=https%3A%2F%2Fa.example%2Fs&name=x",
                "https://a.example/s",
                "x",
            ),
        ] {
            for scheme in ["sing-box", "singbox", "Sing-Box"] {
                let link = format!("{scheme}://{rest}");
                let got = parse(&link).map(|i| (i.url, i.name));
                assert_eq!(got, Ok((url.into(), name.into())), "{link}");
            }
        }
    }

    /// 确认框里显示的域名必须就是真正会去连的那个
    #[test]
    fn shown_host_is_the_one_contacted() {
        for (url, host) in [
            ("https://a.example@b.example/", "b.example"),
            ("https://a.example:80@b.example:81/x", "b.example"),
            ("https://b.example?@a.example/", "b.example"),
            ("https://b.example/@a.example", "b.example"),
        ] {
            let link = format!("clash://install-config?url={url}");
            match parse(&link) {
                Ok(i) => {
                    assert_eq!(crate::subscription::host_of(&i.url), host, "{url}");
                    let uri: ureq::http::Uri = i.url.parse().unwrap();
                    assert_eq!(uri.host(), Some(host), "{url}");
                }
                Err(e) => panic!("{url}: {e}"),
            }
        }
    }

    #[test]
    fn only_these_links_count() {
        for (s, yes) in [
            ("clash://x", true),
            ("Clash://", true),
            ("clash:", false),
            ("clash-verge://x", false),
            ("cantabox://x", true),
            ("cantabox:", false),
            ("cantabox-gui://x", false),
            ("sing-box://x", true),
            ("singbox://x", true),
            ("sing-box:", false),
            ("xclash://x", false),
            ("ui clash://x", false),
            ("ui", false),
            ("--clash://", false),
            ("中文中文中文", false),
        ] {
            assert_eq!(is_link(s), yes, "{s}");
        }
    }
}
