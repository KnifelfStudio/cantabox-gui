//! 订阅拉取与内容判断（设计 §4）。报错里只出现域名，订阅地址等同密码（§8）。
use std::time::Duration;

#[derive(Debug)]
pub struct Fetched {
    pub body: String,
    pub title: Option<String>,
    pub interval_h: Option<u64>,
    pub used: Option<u64>,
    pub total: Option<u64>,
    pub expire: Option<u64>,
}

pub fn default_ua(mihomo_version: &str) -> String {
    // 不能含 cantabox：面板按子串匹配 UA，否则会误发超集格式（设计 §4）
    format!("clash.meta/{mihomo_version}")
}

pub fn host_of(url: &str) -> String {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let Some(rest) = rest else {
        return "<invalid url>".into();
    };
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit('@').next().unwrap_or("");
    let host = if auth.starts_with('[') {
        auth.split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        auth.split(':').next().unwrap_or("").to_string()
    };
    if host.is_empty() || host.contains(char::is_whitespace) {
        "<invalid url>".into()
    } else {
        host
    }
}

fn get(
    url: &str,
    ua: &str,
    proxy_port: Option<u16>,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut b = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .user_agent(ua)
        .proxy(None);
    if let Some(p) = proxy_port {
        b = b.proxy(Some(
            ureq::Proxy::new(&format!("http://127.0.0.1:{p}")).map_err(|e| e.to_string())?,
        ));
    }
    let agent: ureq::Agent = b.build().into();
    agent
        .get(url)
        .call()
        .map_err(|e| e.to_string().replace(url, &host_of(url)))
}

/// 先直连，失败再经本地代理端口重试。
pub fn fetch(url: &str, ua: &str, proxy_port: Option<u16>) -> Result<Fetched, String> {
    let host = host_of(url);
    let resp = match get(url, ua, None) {
        Ok(r) => r,
        Err(e) => match proxy_port {
            Some(p) => get(url, ua, Some(p))
                .map_err(|e2| format!("拉取 {host} 失败：{e}；经代理重试也失败：{e2}"))?,
            None => return Err(format!("拉取 {host} 失败：{e}")),
        },
    };
    let h = |n: &str| {
        resp.headers()
            .get(n)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let (used, total, expire) = h("subscription-userinfo")
        .map(|v| parse_userinfo(&v))
        .unwrap_or_default();
    let title = parse_title(
        h("content-disposition").as_deref(),
        h("profile-title").as_deref(),
    );
    let interval_h = h("profile-update-interval").and_then(|v| v.trim().parse().ok());
    let body = resp
        .into_body()
        .read_to_string()
        .map_err(|e| format!("读取 {host} 的响应失败：{e}"))?;
    Ok(Fetched {
        body,
        title,
        interval_h,
        used,
        total,
        expire,
    })
}

/// 返回 (已用, 总量, 到期)。已用 = upload + download。
pub fn parse_userinfo(h: &str) -> (Option<u64>, Option<u64>, Option<u64>) {
    let get = |k: &str| {
        h.split(';').find_map(|kv| {
            kv.trim()
                .strip_prefix(k)?
                .strip_prefix('=')?
                .trim()
                .parse::<u64>()
                .ok()
        })
    };
    let used = match (get("upload"), get("download")) {
        (None, None) => None,
        (u, d) => Some(u.unwrap_or(0) + d.unwrap_or(0)),
    };
    (used, get("total"), get("expire"))
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `Profile-Title` 优先（可带 `base64:` 前缀），其次 Content-Disposition 的文件名。
pub fn parse_title(
    content_disposition: Option<&str>,
    profile_title: Option<&str>,
) -> Option<String> {
    if let Some(t) = profile_title.map(str::trim).filter(|t| !t.is_empty()) {
        return Some(match t.strip_prefix("base64:").and_then(b64_decode) {
            Some(b) => String::from_utf8_lossy(&b).into_owned(),
            None => t.to_string(),
        });
    }
    let cd = content_disposition?;
    let strip_ext = |n: &str| {
        n.rsplit_once('.')
            .map_or(n.to_string(), |(a, _)| a.to_string())
    };
    for part in cd.split(';').map(str::trim) {
        if let Some(v) = part.strip_prefix("filename*=") {
            let v = v.split_once("''").map_or(v, |(_, x)| x);
            return Some(strip_ext(&percent_decode(v)));
        }
    }
    cd.split(';')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("filename="))
        .map(|v| strip_ext(v.trim_matches('"')))
}

/// 内容与所选类型（mihomo）对不上时，给出能直接照做的提示（设计 §4）。
pub fn check_clash(body: &str) -> Result<(), String> {
    let t = body.trim();
    if t.starts_with('{') || t.starts_with('[') {
        return Err("返回的是 JSON（可能是 sing-box 格式），请换订阅类型".into());
    }
    if t.starts_with('<') {
        return Err("返回了网页而不是订阅，请检查订阅地址".into());
    }
    // ponytail: 只判断“像不像链接列表”，不解码使用
    let compact: String = t.split_whitespace().collect();
    if compact.len() >= 8
        && b64_decode(&compact).is_some_and(|b| String::from_utf8_lossy(&b).contains("://"))
    {
        return Err("返回的是链接列表（base64），请换订阅类型".into());
    }
    let v: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(t).map_err(|_| "不是 Clash 配置（YAML 解析失败）".to_string())?;
    if v.get("proxies").is_none() && v.get("proxy-providers").is_none() {
        return Err("不是 Clash 配置（没有 proxies）".into());
    }
    let has_naive = v
        .get("proxies")
        .and_then(|p| p.as_sequence())
        .is_some_and(|s| {
            s.iter()
                .any(|n| n.get("type").and_then(|t| t.as_str()) == Some("naive"))
        });
    if has_naive {
        return Err("含 naive 节点，mihomo 不支持，请改用 CantaBox 类型".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn userinfo_parsing() {
        let (used, total, expire) =
            parse_userinfo("upload=1; download=2; total=10; expire=1700000000");
        assert_eq!((used, total, expire), (Some(3), Some(10), Some(1700000000)));
        assert_eq!(parse_userinfo("total=5"), (None, Some(5), None));
    }

    #[test]
    fn title_priority() {
        assert_eq!(
            parse_title(
                Some("attachment; filename=\"x.yaml\""),
                Some("base64:5qyi6L+O")
            )
            .as_deref(),
            Some("欢迎")
        );
        assert_eq!(
            parse_title(Some("attachment; filename*=UTF-8''%E6%AC%A2.yaml"), None).as_deref(),
            Some("欢")
        );
        assert_eq!(
            parse_title(Some("attachment; filename=\"机场.yaml\""), None).as_deref(),
            Some("机场")
        );
        assert_eq!(parse_title(None, Some("plain")).as_deref(), Some("plain"));
        assert_eq!(parse_title(None, None), None);
    }

    #[test]
    fn host_of_hides_secrets() {
        assert_eq!(
            host_of("https://a.example.com/sub?token=SECRET"),
            "a.example.com"
        );
        assert_eq!(host_of("http://127.0.0.1:8080/x"), "127.0.0.1");
        assert_eq!(host_of("not a url"), "<invalid url>");
        let e = fetch("http://127.0.0.1:1/x?token=SECRET", "ua", None).unwrap_err();
        assert!(!e.contains("SECRET"), "{e}");
        assert!(e.contains("127.0.0.1"), "{e}");
    }

    #[test]
    fn check_clash_rejects_wrong_types() {
        assert!(check_clash("proxies: []").is_ok());
        assert!(check_clash("proxy-providers: {}").is_ok());
        assert!(
            check_clash("{\"outbounds\":[]}")
                .unwrap_err()
                .contains("换订阅类型")
        );
        assert!(
            check_clash("dm1lc3M6Ly94eHh4eHg=")
                .unwrap_err()
                .contains("链接列表")
        );
        assert!(check_clash("<html>x</html>").unwrap_err().contains("网页"));
        assert!(check_clash("port: 1").unwrap_err().contains("不是 Clash"));
        assert!(
            check_clash("proxies:\n  - {name: a, type: naive}")
                .unwrap_err()
                .contains("CantaBox")
        );
    }

    #[test]
    fn fetch_local_server() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = c.read(&mut buf).unwrap();
            let body = "proxies: []\n";
            write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nSubscription-Userinfo: upload=1; download=2; total=10; expire=5\r\nProfile-Update-Interval: 6\r\nProfile-Title: T\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        let f = fetch(
            &format!("http://127.0.0.1:{port}/s"),
            "clash.meta/1.0",
            None,
        )
        .unwrap();
        assert_eq!(f.body, "proxies: []\n");
        assert_eq!(
            (f.used, f.total, f.expire, f.interval_h),
            (Some(3), Some(10), Some(5), Some(6))
        );
        assert_eq!(f.title.as_deref(), Some("T"));
        assert!(
            h.join()
                .unwrap()
                .to_lowercase()
                .contains("user-agent: clash.meta/1.0")
        );
    }
}
