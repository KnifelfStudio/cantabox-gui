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

pub fn singbox_ua(version: &str) -> String {
    format!("sing-box {version}")
}

pub fn default_ua(mihomo_version: &str) -> String {
    // 不能含 cantabox：面板按子串匹配 UA，否则会误发超集格式（设计 §4）
    format!("clash.meta/{mihomo_version}")
}

/// 超集格式（设计 §5）：当前客户端认识的版本
pub const SUPERSET_VERSION: u64 = 1;

pub fn cantabox_ua() -> String {
    format!("cantabox-gui/{}", env!("CARGO_PKG_VERSION"))
}

/// 不是 http(s) 开头的绝对路径视为本地文件（设计 §4 允许导入本地文件）。
fn is_local(url: &str) -> bool {
    !url.starts_with("http://")
        && !url.starts_with("https://")
        && std::path::Path::new(url).is_absolute()
}

pub fn host_of(url: &str) -> String {
    if is_local(url) {
        return tr!("本地文件", "Local file").into();
    }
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

type Response = ureq::http::Response<ureq::Body>;

fn get(
    url: &str,
    ua: &str,
    proxy_port: Option<u16>,
    timeout: Duration,
) -> Result<Response, String> {
    let mut b = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        // 下载的总时限很长：直连不通要早点放弃、改走代理
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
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

/// 先直连，失败再经本地代理端口重试。内核更新的下载也用它（`timeout` 管到读完应答体）
pub(crate) fn get_retry(
    url: &str,
    ua: &str,
    proxy_port: Option<u16>,
    timeout: Duration,
) -> Result<Response, String> {
    let host = host_of(url);
    match get(url, ua, None, timeout) {
        Ok(r) => Ok(r),
        Err(e) => match proxy_port {
            Some(p) => get(url, ua, Some(p), timeout).map_err(|e2| {
                trf!(
                    "拉取 {host} 失败：{e}；经代理重试也失败：{e2}",
                    "Cannot fetch {host}: {e}; retrying through the proxy failed too: {e2}"
                )
            }),
            None => Err(trf!("拉取 {host} 失败：{e}", "Cannot fetch {host}: {e}")),
        },
    }
}

/// 先直连，失败再经本地代理端口重试。
pub fn fetch(url: &str, ua: &str, proxy_port: Option<u16>) -> Result<Fetched, String> {
    if is_local(url) {
        // 报错只带文件名：路径里可能有用户名，与订阅地址一样不外泄（§8）
        let name = std::path::Path::new(url)
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let body = std::fs::read_to_string(url).map_err(|e| {
            trf!(
                "读取本地文件 {name} 失败：{e}",
                "Cannot read local file {name}: {e}"
            )
        })?;
        return Ok(Fetched {
            body,
            title: None,
            interval_h: None,
            used: None,
            total: None,
            expire: None,
        });
    }
    let host = host_of(url);
    let resp = get_retry(url, ua, proxy_port, Duration::from_secs(15))?;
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
    let body = resp.into_body().read_to_string().map_err(|e| {
        trf!(
            "读取 {host} 的响应失败：{e}",
            "Cannot read the response from {host}: {e}"
        )
    })?;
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

pub(crate) fn percent_decode(s: &str) -> String {
    let hex = |b: Option<&u8>| char::from(*b?).to_digit(16);
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(hi), Some(lo)) = (hex(b.get(i + 1)), hex(b.get(i + 2)))
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `Profile-Title` 优先（可带 `base64:` 前缀），其次 Content-Disposition 的文件名。
/// 清掉怪字符后什么都不剩的不算
pub fn parse_title(
    content_disposition: Option<&str>,
    profile_title: Option<&str>,
) -> Option<String> {
    let clean = |t: String| Some(crate::deeplink::clean(&t, usize::MAX)).filter(|t| !t.is_empty());
    let title = profile_title.map(str::trim).map(|t| {
        match t.strip_prefix("base64:").and_then(b64_decode) {
            Some(b) => String::from_utf8_lossy(&b).into_owned(),
            None => t.to_string(),
        }
    });
    title
        .and_then(clean)
        .or_else(|| file_name(content_disposition?).and_then(clean))
}

/// Content-Disposition 里的文件名，不带扩展名
fn file_name(cd: &str) -> Option<String> {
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
    let v = check_common(body)?;
    if has_naive(&v) {
        return Err(tr!(
            "含 naive 节点，mihomo 不支持，请改用 CantaBox 类型",
            "Contains naive nodes, which mihomo does not support; use the CantaBox type"
        )
        .into());
    }
    Ok(())
}

/// sing-box 类型：内容必须是带 `outbounds` 的 JSON 对象。
pub fn check_singbox(body: &str) -> Result<(), String> {
    let t = body.trim();
    if !t.starts_with('{') {
        return Err(match check_common(t) {
            Ok(_) => tr!(
                "返回的是 Clash 配置，请改用 mihomo 或 CantaBox 类型",
                "This is a Clash config; use the mihomo or CantaBox type"
            )
            .into(),
            // 网页和链接列表的提示对 sing-box 同样有用，原样给出
            Err(e) if t.starts_with('<') || is_link_list(t) => e,
            Err(_) => tr!(
                "不是 sing-box 配置（应为 JSON）",
                "Not a sing-box config (JSON expected)"
            )
            .into(),
        });
    }
    // ponytail: sing-box 允许 JSON 里写注释，这里不允许；有订阅这么写再换解析器
    let v: serde_json::Value = serde_json::from_str(t).map_err(|e| {
        trf!(
            "不是 sing-box 配置（JSON 解析失败：{e}）",
            "Not a sing-box config (JSON error: {e})"
        )
    })?;
    if !v["outbounds"].is_array() {
        return Err(tr!(
            "不是 sing-box 配置（没有 outbounds）",
            "Not a sing-box config (no outbounds)"
        )
        .into());
    }
    Ok(())
}

/// CantaBox 类型：Clash 是合法的超集，所以内容判断相同，但允许 naive，并检查格式版本（设计 §5）。
pub fn check_superset(body: &str) -> Result<(), String> {
    let v = check_common(body)?;
    check_version(&v)
}

pub fn check_version(v: &serde_yaml_ng::Value) -> Result<(), String> {
    match v.get("cantabox") {
        None => Ok(()),
        Some(n) => match n.as_u64() {
            Some(n) if n <= SUPERSET_VERSION => Ok(()),
            Some(n) => Err(trf!(
                "订阅格式版本 {n} 高于本客户端支持的 {SUPERSET_VERSION}，请升级客户端",
                "Subscription format version {n} is newer than the supported {SUPERSET_VERSION}; update the client"
            )),
            None => Err(tr!(
                "订阅里的 cantabox 键必须是整数版本号",
                "The cantabox key in the subscription must be an integer version"
            )
            .into()),
        },
    }
}

fn has_naive(v: &serde_yaml_ng::Value) -> bool {
    v.get("proxies")
        .and_then(|p| p.as_sequence())
        .is_some_and(|s| {
            s.iter()
                .any(|n| n.get("type").and_then(|t| t.as_str()) == Some("naive"))
        })
}

// ponytail: 只判断“像不像链接列表”，不解码使用
fn is_link_list(t: &str) -> bool {
    let compact: String = t.split_whitespace().collect();
    compact.len() >= 8
        && b64_decode(&compact).is_some_and(|b| String::from_utf8_lossy(&b).contains("://"))
}

fn check_common(body: &str) -> Result<serde_yaml_ng::Value, String> {
    let t = body.trim();
    if t.starts_with('{') || t.starts_with('[') {
        return Err(tr!(
            "返回的是 JSON（可能是 sing-box 格式），请换订阅类型",
            "Got JSON (maybe sing-box format); change the subscription type"
        )
        .into());
    }
    if t.starts_with('<') {
        return Err(tr!(
            "返回了网页而不是订阅，请检查订阅地址",
            "Got a web page instead of a subscription; check the address"
        )
        .into());
    }
    if is_link_list(t) {
        return Err(tr!(
            "返回的是链接列表（base64），请换订阅类型",
            "Got a base64 link list; change the subscription type"
        )
        .into());
    }
    let v: serde_yaml_ng::Value = serde_yaml_ng::from_str(t).map_err(|_| {
        tr!(
            "不是 Clash 配置（YAML 解析失败）",
            "Not a Clash config (invalid YAML)"
        )
        .to_string()
    })?;
    if v.get("proxies").is_none() && v.get("proxy-providers").is_none() {
        return Err(tr!(
            "不是 Clash 配置（没有 proxies）",
            "Not a Clash config (no proxies)"
        )
        .into());
    }
    Ok(v)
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

    /// 标题是从网上来的：换行、改变书写方向、看不见的字符不能带进来，只剩这些的当作没有标题
    #[test]
    fn title_has_no_odd_characters() {
        let file = Some("attachment; filename=\"file.yaml\"");
        for (cd, title, want) in [
            // “A”换行“B”
            (None, Some("base64:QQpC"), Some("AB")),
            (None, Some("a\u{202e}b\u{200b}c"), Some("abc")),
            (None, Some("香港 01 🇭🇰"), Some("香港 01 🇭🇰")),
            (file, Some("\u{202e}\u{200b}"), Some("file")),
            (None, Some("\u{202e}"), None),
            (
                Some("attachment; filename*=UTF-8''a%0Ab%E2%80%AE.yaml"),
                None,
                Some("ab"),
            ),
            (Some("attachment; filename=\"\u{202e}.yaml\""), None, None),
        ] {
            assert_eq!(parse_title(cd, title).as_deref(), want, "{cd:?} {title:?}");
        }
    }

    /// 要解的东西来自网页和面板，写坏了也不能崩
    #[test]
    fn percent_decode_cases() {
        for (s, want) in [
            ("a%20b", "a b"),
            ("%E4%B8%AD", "中"),
            ("%41", "A"),
            ("x%4", "x%4"),
            ("x%", "x%"),
            ("%zz%2", "%zz%2"),
            ("%中文", "%中文"),
            ("%+1", "%+1"),
            ("%ff", "\u{fffd}"),
        ] {
            assert_eq!(percent_decode(s), want, "{s}");
        }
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
    fn superset_accepts_naive_and_rejects_future_version() {
        assert!(check_superset("cantabox: 1\nproxies:\n  - {name: a, type: naive}").is_ok());
        assert!(check_superset("proxies: []").is_ok());
        assert!(
            check_superset("cantabox: 2\nproxies: []")
                .unwrap_err()
                .contains("请升级客户端")
        );
        assert!(
            check_superset("cantabox: x\nproxies: []")
                .unwrap_err()
                .contains("cantabox")
        );
        assert!(
            check_superset("{\"outbounds\":[]}")
                .unwrap_err()
                .contains("换订阅类型")
        );
        assert!(
            check_superset("dm1lc3M6Ly94eHh4eHg=")
                .unwrap_err()
                .contains("链接列表")
        );
        assert!(
            check_superset("<html>x</html>")
                .unwrap_err()
                .contains("网页")
        );
        assert!(
            check_clash("proxies:\n  - {name: a, type: naive}")
                .unwrap_err()
                .contains("CantaBox")
        );
    }

    #[test]
    fn check_singbox_accepts_json_and_explains_wrong_types() {
        assert!(check_singbox("{\"outbounds\":[]}").is_ok());
        let err = |b: &str| check_singbox(b).unwrap_err();
        assert!(err("proxies: []").contains("mihomo 或 CantaBox"));
        assert!(err("dm1lc3M6Ly94eHh4eHg=").contains("链接列表"));
        assert!(err("<html>x</html>").contains("网页"));
        assert!(err("{\"log\":{}}").contains("outbounds"));
        assert!(err("{broken").contains("JSON"));
        assert!(err("port: 1").contains("JSON"));
    }

    #[test]
    fn local_file_fetch() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("sub.yaml");
        std::fs::write(&f, "proxies: []\n").unwrap();
        let path = f.to_string_lossy().to_string();
        assert_eq!(fetch(&path, "ua", None).unwrap().body, "proxies: []\n");
        assert_eq!(host_of(&path), "本地文件");
        let missing = d.path().join("nope.yaml").to_string_lossy().to_string();
        let e = fetch(&missing, "ua", None).unwrap_err();
        assert!(e.contains("nope.yaml"), "{e}");
        assert!(!e.contains(&*d.path().to_string_lossy()), "{e}");
    }

    #[test]
    fn ua_rules() {
        assert!(cantabox_ua().starts_with("cantabox-gui/"));
        assert!(!default_ua("1.19.35").contains("cantabox"));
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
