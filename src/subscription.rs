//! 订阅拉取与内容判断（设计 §4）。报错里只出现域名，订阅地址等同密码（§8）。
use std::path::{Component, Path, PathBuf};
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

/// 用户填的订阅地址、节点链接或本地文件：窗口点“添加”时当场查，引擎再查一遍。
/// 网页发来的导入链接不走这里放行节点链接：`deeplink` 只认 http(s)
pub fn check_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err(tr!(
            "填订阅地址、节点链接，或选一个本地文件",
            "Enter a subscription address or node link, or choose a local file"
        )
        .into());
    }
    // 相对路径要文件在才算：不然漏写了 `http://` 的网址也成了本地文件
    let local = match beside_program(url) {
        Some(path) => path.is_file(),
        None => is_local(url),
    };
    if !local && host(url).is_none() && crate::links::text(url).is_none() {
        return Err(tr!(
            "地址要以 http:// 或 https:// 开头，或是节点链接、本地文件的完整路径",
            "The address must start with http:// or https://, or be a node link or the full path of a local file"
        )
        .into());
    }
    Ok(())
}

/// `http(s)://` 后面的部分。协议不分大小写
fn after_scheme(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    let known = ["http", "https"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s));
    known.then_some(rest)
}

/// 是网址，不是本地文件。别处要判断也用它，免得有的分大小写有的不分
pub fn is_http(url: &str) -> bool {
    after_scheme(url).is_some()
}

/// 不是 http(s) 开头的绝对路径视为本地文件（设计 §4 允许导入本地文件）。绿色版还认相对程序目录的
fn is_local(url: &str) -> bool {
    !is_http(url) && (Path::new(url).is_absolute() || beside_program(url).is_some())
}

/// 绿色版里的相对路径指到哪。不许指到程序目录外面
fn beside_program(url: &str) -> Option<PathBuf> {
    let base = crate::portable::app_dir()?;
    let path = Path::new(url);
    let inside = path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    // 链接（`ss://…`、`https://…`）不是路径
    (inside && !url.contains("://")).then(|| base.join(path))
}

/// 存之前：绿色版里程序目录下的文件改存相对路径，整个文件夹挪走、U 盘换了盘符还读得到
pub fn portable_form(url: &str) -> String {
    let relative = || {
        let base = crate::portable::app_dir()?.canonicalize().ok()?;
        let path = Path::new(url);
        if !path.is_absolute() {
            return None;
        }
        let file = path.canonicalize().ok()?;
        file.strip_prefix(base).ok()?.to_str().map(String::from)
    };
    relative().unwrap_or_else(|| url.into())
}

fn host(url: &str) -> Option<String> {
    let auth = after_scheme(url)?.split(['/', '?', '#']).next()?;
    let auth = auth.rsplit('@').next()?;
    let host = if auth.starts_with('[') {
        format!("{}]", auth.split(']').next()?)
    } else {
        auth.split(':').next()?.to_string()
    };
    (!host.is_empty() && !host.contains(char::is_whitespace)).then_some(host)
}

pub fn host_of(url: &str) -> String {
    // 节点链接整条就是口令，一个字都不显示
    if crate::links::text(url).is_some() {
        return tr!("粘贴的链接", "Pasted link").into();
    }
    if is_local(url) {
        return tr!("本地文件", "Local file").into();
    }
    host(url).unwrap_or_else(|| "<invalid url>".into())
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

/// 一段话里的网址都只留域名：路径和参数里可能就是令牌。节点链接整条换掉。
/// 网址到空白、引号、中文标点为止，节点链接的口令里可能有标点，只到空白、引号；
/// 前面有引号的只认后一个引号。分不清哪里完的，宁可少显示
pub fn hide_urls(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find("://") {
        // 节点链接按紧挨着的整个协议名认：只比结尾的话 `wss` 会当成 `ss`，`naive+https` 会当成网址
        let word = |c: char| c.is_ascii_alphanumeric() || c == '+';
        let word = &rest[rest[..at].trim_end_matches(word).len()..at];
        let link = crate::links::SCHEMES
            .iter()
            .any(|s| word.eq_ignore_ascii_case(s));
        let web = |s: &&str| {
            let start = at.checked_sub(s.len());
            let found = start.and_then(|start| rest.get(start..at));
            found.is_some_and(|found| found.eq_ignore_ascii_case(s))
        };
        let scheme = match link {
            true => Some(word),
            false => ["https", "http"].into_iter().find(web),
        };
        let Some(scheme) = scheme else {
            let (skipped, after) = rest.split_at(at + "://".len());
            out += skipped;
            rest = after;
            continue;
        };
        let (before, url) = rest.split_at(at - scheme.len());
        let quoted = before.ends_with('"');
        let ends = |c: char| {
            let mark = c.is_whitespace() || !link && "<>`“”‘’「」，。；：、（）《》".contains(c);
            c == '"' || !quoted && mark
        };
        let url = &url[..url.find(ends).unwrap_or(url.len())];
        // 紧跟在后面的标点不是网址的；mihomo 日志里的引号前面还有个反斜杠
        let url = url.trim_end_matches([':', ',', '.', ';', ')', '!', '?', '\'', '\\', '！', '？']);
        out += before;
        if url.len() == scheme.len() + "://".len() {
            out += url; // 光是一个 `http://`，说的是地址该怎么写
        } else if link {
            out += "…";
        } else {
            out += &host_of(url);
        }
        rest = &rest[before.len() + url.len()..];
    }
    out + rest
}

/// 报错里的订阅地址换成域名。空串在每个字符之间都算出现过，不能拿去换
fn hide(error: &str, url: &str) -> String {
    if url.trim().is_empty() {
        return error.into();
    }
    error.replace(url, &host_of(url))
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
    agent.get(url).call().map_err(|e| hide(&e.to_string(), url))
}

/// 先直连，失败再经本地代理端口重试。内核更新的下载也用它（`timeout` 管到读完应答体）
pub(crate) fn get_retry(
    url: &str,
    ua: &str,
    proxy_port: Option<u16>,
    timeout: Duration,
) -> Result<Response, String> {
    get_retry_unless(url, ua, proxy_port, timeout, || false)
}

/// 直连不成时 `stop` 为真就不再试代理：用户已经取消了
pub(crate) fn get_retry_unless(
    url: &str,
    ua: &str,
    proxy_port: Option<u16>,
    timeout: Duration,
    stop: impl Fn() -> bool,
) -> Result<Response, String> {
    let host = host_of(url);
    match get(url, ua, None, timeout) {
        Ok(r) => Ok(r),
        Err(e) => match proxy_port.filter(|_| !stop()) {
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
    // 节点链接本身就是内容：不联网，也没什么可自动更新的
    if let Some(body) = crate::links::text(url) {
        let only = crate::links::convert(&body).ok().and_then(|c| c.only);
        return Ok(Fetched {
            body,
            title: only,
            interval_h: Some(0),
            used: None,
            total: None,
            expire: None,
        });
    }
    if is_local(url) {
        // 报错只带文件名：路径里可能有用户名，与订阅地址一样不外泄（§8）
        let path = beside_program(url).unwrap_or_else(|| url.into());
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let body = std::fs::read_to_string(path).map_err(|e| {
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

pub(crate) fn b64_decode(s: &str) -> Option<Vec<u8>> {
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
    let clean = |t: String| Some(self::clean(&t, usize::MAX)).filter(|t| !t.is_empty());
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
    if crate::links::text(t).is_some() {
        return Err(tr!(
            "这是节点链接（或链接列表），请改用 mihomo 或 CantaBox 类型",
            "These are node links; use the mihomo or CantaBox type"
        )
        .into());
    }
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

/// base64 里带网址样子的东西。认得的节点链接在这之前就转走了（`links::text`），走到这里的是别的协议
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
            "返回的是链接列表（base64），里面没有认得的节点链接",
            "Got a base64 link list with no node links we recognize"
        )
        .into());
    }
    crate::config::check_size(t)?;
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

    /// 用户取消了，直连不成之后就不再试代理
    #[test]
    fn a_cancelled_fetch_does_not_try_the_proxy() {
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let port = proxy.local_addr().unwrap().port();
        for stop in [true, false] {
            let limit = Duration::from_millis(300);
            let r = get_retry_unless("http://127.0.0.1:1/x", "ua", Some(port), limit, || stop);
            assert!(r.is_err());
            assert_eq!(proxy.accept().is_err(), stop, "取消了：{stop}");
        }
    }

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

    /// 内核的报错里带着规则集、节点集的完整网址，令牌常在里面
    #[test]
    fn hide_urls_cases() {
        for (text, want) in [
            // sing-box；mihomo 的日志里引号还多一个反斜杠
            (
                r#"Get "http://r.example:8080/SECRET?token=SECRET": connection refused"#,
                r#"Get "r.example": connection refused"#,
            ),
            (
                r#"Get \"http://r.example/SECRET\": EOF"#,
                r#"Get \"r.example\": EOF"#,
            ),
            (
                "HTTPS://user:SECRET@R.example/SECRET: timeout",
                "R.example: timeout",
            ),
            // 几个网址，后面紧跟着标点
            (
                "(https://a.example/SECRET), 'https://b.example/SECRET' https://c.example/SECRET.",
                "(a.example), 'b.example' c.example.",
            ),
            (
                "拉取 http://a.example/SECRET：连接被拒（“https://b.example/SECRET”，超时）",
                "拉取 a.example：连接被拒（“b.example”，超时）",
            ),
            // 挨在一起的分不开，宁可少显示
            (
                "https://a.example/x,https://b.example/SECRET x",
                "a.example x",
            ),
            // 没转义的中文是地址的一部分；引号里的到引号为止，标点也是
            ("https://a.example/订阅?token=SECRET", "a.example"),
            (
                r#""https://a.example/订阅（新），?token=SECRET" 不行"#,
                r#""a.example" 不行"#,
            ),
            ("http://[fd00::1]:80/SECRET", "[fd00::1]"),
            ("http:///SECRET", "<invalid url>"),
            // 节点链接整条就是口令，不留域名
            ("vmess://QUJD 错", "… 错"),
            ("解析 SS://SECRET@a.example:443#香港 失败", "解析 … 失败"),
            (
                r#"Get "naive+https://u:SECRET@a.example": EOF"#,
                r#"Get "…": EOF"#,
            ),
            // 口令里可能有中文标点：到空白为止
            ("hy2://SECRET，SECRET@a.example，超时", "…"),
            (
                "链接ss://SECRET\n链接trojan://SECRET@a.example",
                "链接…\n链接…",
            ),
            // 协议名要整个对上，`wss` 不是 `ss`
            (
                "wss://a.example 用 ss:// 开头",
                "wss://a.example 用 ss:// 开头",
            ),
            // 不是网址的不动
            (
                "地址要以 http:// 或 https:// 开头",
                "地址要以 http:// 或 https:// 开头",
            ),
            ("a://b http:/x 香港://", "a://b http:/x 香港://"),
            ("", ""),
        ] {
            assert_eq!(hide_urls(text), want);
        }
    }

    /// 报错里要把地址换成域名；地址是空的，照换就会在每个字之间插进东西，成了乱码
    #[test]
    fn an_empty_address_does_not_garble_the_reason() {
        for url in ["", " "] {
            let e = fetch(url, "ua", None).unwrap_err();
            assert_eq!(e.matches("<invalid url>").count(), 1, "{e}");
        }
    }

    #[test]
    fn address_rules() {
        let file = std::env::temp_dir().join("我的 订阅.yaml");
        for ok in [
            "https://a.example.com/sub?token=x",
            "http://127.0.0.1:8080",
            "http://[fd00::1]/x",
            "https://u:p@a.example.com/",
            " https://a.example.com/x\n",
            // 协议不分大小写，手机键盘爱把头一个字母改成大写
            "Https://a.example.com/x",
            file.to_str().unwrap(),
            // 节点链接直接当内容用
            "vmess://QUJD",
            "naive+https://u:p@a.example",
            " SS://x@a.example:1#香港 01",
        ] {
            assert_eq!(check_url(ok), Ok(()), "{ok:?}");
        }
        for (bad, want) in [
            ("", "填订阅地址"),
            (" \n\t", "填订阅地址"),
            ("a.example.com/sub", "http://"),
            ("ftp://a.example.com/x", "http://"),
            ("clash://install-config?url=x", "http://"),
            ("https://", "http://"),
            ("https:///x", "http://"),
            ("https://?x", "http://"),
            ("https:a.example.com", "http://"),
            ("https://a b/x", "http://"),
            ("sub.yaml", "http://"),
            ("./sub.yaml", "http://"),
        ] {
            let e = check_url(bad).expect_err(bad);
            assert!(e.contains(want), "{bad:?}：{e}");
        }
    }

    /// 粘贴的节点链接本身就是内容：不联网，也没什么可自动更新的
    #[test]
    fn pasted_links_are_their_own_content() {
        let one = "trojan://pw@a.example:443#%E9%A6%99%E6%B8%AF";
        let f = fetch(one, "ua", None).unwrap();
        assert_eq!((f.body.as_str(), f.interval_h), (one, Some(0)));
        assert_eq!(f.title.as_deref(), Some("香港"), "只有一条时用它的名称");
        assert_eq!(host_of(one), "粘贴的链接");
        let two = format!("{one} trojan://pw@b.example:443#b");
        assert_eq!(fetch(&two, "ua", None).unwrap().title, None);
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
        // 全是认不得的链接（`mierus://`）：换类型也没用
        assert!(
            check_clash("bWllcnVzOi8veHh4eHg=")
                .unwrap_err()
                .contains("没有认得的节点链接")
        );
        assert!(check_clash("<html>x</html>").unwrap_err().contains("网页"));
        assert!(check_clash("port: 1").unwrap_err().contains("不是 Clash"));
        assert!(
            check_clash("proxies:\n  - {name: a, type: naive}")
                .unwrap_err()
                .contains("CantaBox")
        );
    }

    /// 几 KB 的别名能展开成几个 GB。托盘每次重启都会再拉一次，只有不展开才拦得住
    #[test]
    fn alias_bombs_are_refused() {
        let refs = |n| "*a,".repeat(n);
        let many = format!("a: &a [{}]\nb: [{}]", "x,".repeat(1000), refs(1000));
        // 个数不多、每个都很长
        let long = format!("a: &a {}\nb: [{}]", "x".repeat(100_000), refs(1000));
        // 藏在键、标签里也算
        let key = format!(
            "a: &a [{}]\nb: {{? [{}] : 1}}",
            "x,".repeat(1000),
            refs(1000)
        );
        let tag = format!("a: &a [{}]\nb: !t [{}]", "x,".repeat(1000), refs(1000));
        // 前面放一个大到读不进来的整数，不能让人数到它就停
        let int = format!("z: {}\n{many}", "9".repeat(30));
        for bomb in [many, long, key, tag, int] {
            let e = check_clash(&format!("proxies: []\n{bomb}\n")).unwrap_err();
            assert!(e.contains("别名"), "{e}");
        }
        // 几十个策略组共用一份上千个节点名的单子是常见写法；没有别名的，多大都行
        let names = "香港 IEPL 专线 01,".repeat(2000);
        let groups = "  - {name: g, type: select, proxies: *a}\n".repeat(60);
        let shared = format!("proxies: []\na: &a [{names}]\nproxy-groups:\n{groups}");
        check_clash(&shared).unwrap();
        let big = format!("proxies: []\nrules: [{}]", "a,".repeat(1_000_000));
        check_clash(&big).unwrap();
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
        assert!(err("ss://x@a.example:1").contains("mihomo 或 CantaBox"));
        assert!(err("<html>x</html>").contains("网页"));
        assert!(err("{\"log\":{}}").contains("outbounds"));
        assert!(err("{broken").contains("JSON"));
        assert!(err("port: 1").contains("JSON"));
    }

    /// 相对路径只有绿色版认：以程序目录为准，文件要在，不许指到外面
    #[test]
    fn relative_paths_only_in_portable() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        std::fs::create_dir_all(app.join("subs")).unwrap();
        std::fs::write(app.join("subs/a.yaml"), "proxies: []\n").unwrap();
        std::fs::write(d.path().join("outside.yaml"), "proxies: []\n").unwrap();
        assert!(check_url("subs/a.yaml").is_err(), "安装版");
        crate::portable::APP_DIR.set(Some(app));
        for (url, ok) in [
            ("subs/a.yaml", true),
            ("./subs/a.yaml", true),
            ("subs/none.yaml", false),
            ("subs", false),
            ("../outside.yaml", false),
            ("example.com/sub", false),
            ("http://a.example/sub", true),
        ] {
            assert_eq!(check_url(url).is_ok(), ok, "{url}");
        }
        assert_eq!(host_of("subs/a.yaml"), "本地文件");
        assert_eq!(
            fetch("subs/a.yaml", "ua", None).unwrap().body,
            "proxies: []\n"
        );
        // 文件没了：说读不到，别当网址去连
        let e = fetch("subs/none.yaml", "ua", None).unwrap_err();
        assert!(e.contains("读取本地文件 none.yaml 失败"), "{e}");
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
