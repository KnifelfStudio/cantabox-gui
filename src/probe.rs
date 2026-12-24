//! 测试页的请求（5d 设计 §2–§4）：窗口进程直接经本地混合端口发，和平时的应用走同一套规则。
//! 域名原样交给代理解析（ureq 走 HTTP 代理时的缺省），域名规则才能命中。

use crate::deeplink::clean;
use std::time::{Duration, Instant};

/// 有些网站按 UA 给不同页面，用桌面 Chrome 的（和 Clash Verge Rev 一样）
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Latency {
    Ms(u32),
    Timeout,
    Failed,
}

/// 只经本地混合端口的客户端。每次新建：复用连接量出来的不是“打开一个网站要多久”
fn agent(port: u16, timeout: Duration, redirects: u32) -> Option<ureq::Agent> {
    let proxy = ureq::Proxy::new(&format!("http://127.0.0.1:{port}")).ok()?;
    let config = ureq::Agent::config_builder()
        .proxy(Some(proxy))
        .timeout_global(Some(timeout))
        .max_redirects(redirects)
        .http_status_as_error(false)
        .user_agent(UA)
        .build();
    Some(config.into())
}

/// 从建连接到收到应答头的时间。不跟重定向，任何状态码都算通
pub fn latency(port: u16, url: &str, timeout: Duration) -> Latency {
    let Some(agent) = agent(port, timeout, 0) else {
        return Latency::Failed;
    };
    let start = Instant::now();
    match agent.get(url).call() {
        Ok(_) => Latency::Ms(start.elapsed().as_millis().try_into().unwrap_or(u32::MAX)),
        Err(ureq::Error::Timeout(_)) => Latency::Timeout,
        Err(_) => Latency::Failed,
    }
}

// —— 解锁检测 ——
// 判定方法移植自 Clash Verge Rev（GPL-3.0，crates/clash-verge-media-unlock，提交 903451e6fc9a），
// 和它不一样的地方见 5d 设计 §4。应答认不出来一律算检测失败，不猜。

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Service {
    Netflix,
    DisneyPlus,
    YouTube,
    ChatGpt,
    Claude,
    Gemini,
}

impl Service {
    pub const ALL: [Service; 6] = [
        Service::Netflix,
        Service::DisneyPlus,
        Service::YouTube,
        Service::ChatGpt,
        Service::Claude,
        Service::Gemini,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Service::Netflix => "Netflix",
            Service::DisneyPlus => "Disney+",
            Service::YouTube => "YouTube Premium",
            Service::ChatGpt => "ChatGPT",
            Service::Claude => "Claude",
            Service::Gemini => "Gemini",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Yes,
    /// 只有 Netflix：只能看它的自制剧
    OriginalsOnly,
    No,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub state: State,
    pub region: Option<String>,
}

/// 判定要发的一个请求；有 `body` 就是 POST
pub struct Request<'a> {
    pub url: &'a str,
    pub auth: Option<&'static str>,
    pub body: Option<Body>,
}

#[derive(Debug)]
pub enum Body {
    Json(String),
    Form(Vec<(&'static str, String)>),
}

/// 跟完重定向的应答
#[derive(Clone)]
pub struct Page {
    pub status: u16,
    pub url: String,
    pub body: String,
}

/// Disney+ 网页客户端公开的密钥（所有解锁检测脚本都用它）
const DISNEY_AUTH: &str =
    "Bearer ZGlzbmV5JmJyb3dzZXImMS4wLjA.Cu56AgSfBTDag5NiRA81oLHkDZfu5L3CKadnefEAY84";
const CLAUDE_BLOCKED: [&str; 10] = ["AF", "BY", "CN", "CU", "HK", "IR", "KP", "MO", "RU", "SY"];
const GEMINI_BLOCKED: [&str; 7] = ["CHN", "RUS", "BLR", "CUB", "IRN", "PRK", "SYR"];

fn verdict(state: State, region: Option<String>) -> Option<Verdict> {
    Some(Verdict { state, region })
}

/// `fetch` 发一个请求，拿不到应答给 None
pub fn check(service: Service, fetch: &dyn Fn(&Request) -> Option<Page>) -> Verdict {
    let get = |url| {
        fetch(&Request {
            url,
            auth: None,
            body: None,
        })
    };
    let found = match service {
        Service::Netflix => netflix(&get),
        Service::DisneyPlus => disney(fetch),
        Service::YouTube => youtube(&get),
        Service::ChatGpt => chatgpt(&get),
        Service::Claude => claude(&get),
        Service::Gemini => gemini(&get),
    };
    found.unwrap_or(Verdict {
        state: State::Failed,
        region: None,
    })
}

type Get<'a> = dyn Fn(&'static str) -> Option<Page> + 'a;

/// 页面里 `"key": "值"` 的值
fn quoted<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let (_, rest) = body.split_once(&format!("\"{key}\""))?;
    let value = rest.split_once(':')?.1.trim_start().strip_prefix('"')?;
    Some(value.split_once('"')?.0)
}

/// Cloudflare 的 `cdn-cgi/trace` 里的 `loc=`
fn trace_loc(p: &Page) -> Option<String> {
    let loc = p.body.lines().find_map(|l| l.strip_prefix("loc="))?.trim();
    let known = p.status == 200 && loc.len() == 2 && loc.bytes().all(|c| c.is_ascii_uppercase());
    known.then(|| loc.into())
}

/// 两部非自制剧：都没有 = 这个出口只能看自制剧
fn netflix(get: &Get) -> Option<Verdict> {
    let pages = [
        get("https://www.netflix.com/title/81280792")?,
        get("https://www.netflix.com/title/70143836")?,
    ];
    if pages.iter().any(|p| p.status == 403) {
        return verdict(State::No, None);
    }
    if pages.iter().all(|p| p.status == 404) {
        return verdict(State::OriginalsOnly, None);
    }
    // 认得出 `requestCountry` 才算数：别的 200 页面（拦截页之类）不能当成能看
    let region = pages.iter().filter(|p| p.status == 200).find_map(|p| {
        let (_, rest) = p.body.split_once("\"requestCountry\":{")?;
        quoted(rest, "id").map(str::to_string)
    })?;
    verdict(State::Yes, Some(region))
}

/// JSON 里任意一层的第一个 `key`
fn find<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match v {
        serde_json::Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|v| find(v, key))),
        serde_json::Value::Array(all) => all.iter().find_map(|v| find(v, key)),
        _ => None,
    }
}

/// 注册设备 → 换令牌 → 查会话所在地区，另看首页有没有把人挡在外面
fn disney(fetch: &dyn Fn(&Request) -> Option<Page>) -> Option<Verdict> {
    use serde_json::{Value, json};
    let post = |url, body| {
        fetch(&Request {
            url,
            auth: Some(DISNEY_AUTH),
            body: Some(body),
        })
    };
    let parse = |p: &Page| serde_json::from_str::<Value>(&p.body).ok();
    let device = post(
        "https://disney.api.edge.bamgrid.com/devices",
        Body::Json(
            json!({
                "deviceFamily": "browser",
                "applicationRuntime": "chrome",
                "deviceProfile": "windows",
                "attributes": {}
            })
            .to_string(),
        ),
    )?;
    if device.status == 403 {
        return verdict(State::No, None);
    }
    let assertion = parse(&device)?["assertion"].as_str()?.to_string();
    let token = post(
        "https://disney.api.edge.bamgrid.com/token",
        Body::Form(vec![
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange".into(),
            ),
            ("latitude", "0".into()),
            ("longitude", "0".into()),
            ("platform", "browser".into()),
            ("subject_token", assertion),
            (
                "subject_token_type",
                "urn:bamtech:params:oauth:token-type:device".into(),
            ),
        ]),
    )?;
    if token.status == 403
        || token.body.contains("forbidden-location")
        || token.body.contains("403 ERROR")
    {
        return verdict(State::No, None);
    }
    let refresh = parse(&token)?["refresh_token"].as_str()?.to_string();
    let session = post(
        "https://disney.api.edge.bamgrid.com/graph/v1/device/graphql",
        Body::Json(
            json!({
                "query": "mutation refreshToken($input: RefreshTokenInput!) { \
                    refreshToken(refreshToken: $input) { activeSession { sessionId } } }",
                "variables": { "input": { "refreshToken": refresh } }
            })
            .to_string(),
        ),
    )?;
    if session.status != 200 {
        return None;
    }
    let data = parse(&session)?;
    let region = find(&data, "countryCode")?.as_str()?.to_string();
    // 日本的首页本来就跳到别处
    if region == "JP" {
        return verdict(State::Yes, Some(region));
    }
    let home = fetch(&Request {
        url: "https://disneyplus.com",
        auth: None,
        body: None,
    })?;
    if home.url.contains("preview") || home.url.contains("unavailable") {
        return verdict(State::No, Some(region));
    }
    let supported = find(&data, "inSupportedLocation")?.as_bool()?;
    let state = if supported { State::Yes } else { State::No };
    verdict(state, Some(region))
}

fn youtube(get: &Get) -> Option<Verdict> {
    let p = get("https://www.youtube.com/premium?hl=en")?;
    let region = quoted(&p.body, "GL")
        .or_else(|| quoted(&p.body, "countryCode"))
        .map(str::to_string);
    let body = p.body.to_ascii_lowercase();
    if body.contains("premium is not available in your country")
        || body.contains("premium is not available in your region")
    {
        return verdict(State::No, region);
    }
    let marks = ["youtube premium", "ad-free", r#""browseid":"spunlimited""#];
    if p.status != 200 || !marks.iter().any(|m| body.contains(m)) {
        return None;
    }
    verdict(State::Yes, region)
}

fn chatgpt(get: &Get) -> Option<Verdict> {
    let p = get("https://api.openai.com/compliance/cookie_requirements")?;
    // 地区只是附带信息，拿不到不影响结论
    let region = get("https://chat.openai.com/cdn-cgi/trace").and_then(|t| trace_loc(&t));
    if p.body.to_ascii_lowercase().contains("unsupported_country") {
        return verdict(State::No, region);
    }
    if p.status != 200 || !p.body.contains("cookie_consent_required") {
        return None;
    }
    verdict(State::Yes, region)
}

/// 只按出口地区推断
fn claude(get: &Get) -> Option<Verdict> {
    let loc = trace_loc(&get("https://claude.ai/cdn-cgi/trace")?)?;
    let blocked = CLAUDE_BLOCKED.contains(&loc.as_str());
    let state = if blocked { State::No } else { State::Yes };
    verdict(state, Some(loc))
}

fn gemini(get: &Get) -> Option<Verdict> {
    let p = get("https://gemini.google.com")?;
    let (_, rest) = p.body.split_once(",2,1,200,\"")?;
    let code = rest
        .get(..3)
        .filter(|c| c.bytes().all(|b| b.is_ascii_uppercase()))?;
    let blocked = GEMINI_BLOCKED.contains(&code);
    let state = if blocked { State::No } else { State::Yes };
    verdict(state, Some(code.into()))
}

// —— 出口 IP（7d 设计 §4）——

/// 网站给的一段文字最多留几个字
const FIELD: usize = 60;

/// 字段来自外面的网站，都清过；查不到的留空
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exit {
    pub ip: String,
    pub country: String,
    pub city: String,
    pub isp: String,
}

/// 问两家，头一家不行再问第二家。IP 要真能当 IP 解析才算数
pub fn exit_ip(fetch: &dyn Fn(&Request) -> Option<Page>) -> Option<Exit> {
    let ask = |url| {
        let page = fetch(&Request {
            url,
            auth: None,
            body: None,
        })?;
        let v: serde_json::Value = serde_json::from_str(&page.body).ok()?;
        if page.status != 200 || v["success"] == false {
            return None;
        }
        let ip: std::net::IpAddr = v["ip"].as_str()?.parse().ok()?;
        let text = |v: &serde_json::Value| clean(v.as_str().unwrap_or(""), FIELD);
        Some(Exit {
            ip: ip.to_string(),
            country: text(&v["country"]),
            city: text(&v["city"]),
            isp: text(v["connection"].get("isp").unwrap_or(&v["isp"])),
        })
    };
    ["https://api.ip.sb/geoip", "https://ipwho.is/"]
        .into_iter()
        .find_map(ask)
}

/// 解锁检测要读整页网页
pub const PAGE_LIMIT: u64 = 10 << 20;

/// 真正的 `fetch`：经混合端口、跟重定向。`timeout` 是每个请求的，应答超过 `limit` 字节算没拿到
pub fn fetcher(port: u16, timeout: Duration, limit: u64) -> impl Fn(&Request) -> Option<Page> {
    use ureq::ResponseExt;
    move |req| {
        // 同一项检测里的几个请求也各用各的连接，和量延迟一样简单
        let agent = agent(port, timeout, 10)?;
        let response = match &req.body {
            None => {
                let mut b = agent.get(req.url).header("accept-language", "en");
                if let Some(auth) = req.auth {
                    b = b.header("authorization", auth);
                }
                b.call()
            }
            Some(body) => {
                let mut b = agent.post(req.url).header("accept-language", "en");
                if let Some(auth) = req.auth {
                    b = b.header("authorization", auth);
                }
                match body {
                    Body::Json(json) => b.header("content-type", "application/json").send(json),
                    Body::Form(form) => b.send_form(form.iter().map(|(k, v)| (*k, v.as_str()))),
                }
            }
        };
        let mut response = response.ok()?;
        let body = response.body_mut().with_config().limit(limit);
        Some(Page {
            body: body.read_to_string().ok()?,
            status: response.status().as_u16(),
            url: response.get_uri().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    /// 读一个请求（首行、头、按 content-length 的请求体）
    fn read_request(r: &mut impl BufRead) -> String {
        let (mut all, mut length) = (String::new(), 0);
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                return all;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap();
            }
            all.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = vec![0; length];
        r.read_exact(&mut body).unwrap();
        all + &String::from_utf8_lossy(&body)
    }

    /// 假代理：应答 `CONNECT` 后按 `reply(请求)` 回一段原始应答。收到的每个请求（带上
    /// `CONNECT` 那行）交给测试查看
    fn proxy(reply: impl Fn(&str) -> String + Send + 'static) -> (u16, Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for conn in l.incoming().map_while(Result::ok) {
                let mut r = BufReader::new(conn.try_clone().unwrap());
                let mut w = conn;
                let mut req = read_request(&mut r);
                if req.starts_with("CONNECT ") {
                    let _ = w.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                    req += &read_request(&mut r);
                }
                let out = reply(&req);
                let _ = tx.send(req);
                let _ = w.write_all(out.as_bytes());
            }
        });
        (port, rx)
    }

    fn answer(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn latency_goes_through_the_proxy() {
        let long = Duration::from_secs(5);
        for status in ["200 OK", "403 Forbidden", "302 Found"] {
            let (port, seen) =
                proxy(move |_| answer(status, "location: http://b.invalid/\r\n", ""));
            let got = latency(port, "http://a.invalid/x", long);
            assert!(matches!(got, Latency::Ms(_)), "{status}: {got:?}");
            let req = seen.recv_timeout(long).unwrap();
            // 域名交给代理解析；不跟重定向
            assert!(req.starts_with("CONNECT a.invalid:80"), "{req}");
            assert!(req.contains("GET /x "), "{req}");
            assert!(
                seen.recv_timeout(Duration::from_millis(200)).is_err(),
                "{status}"
            );
        }
        let (port, _seen) = proxy(|_| {
            std::thread::sleep(Duration::from_secs(1));
            answer("200 OK", "", "")
        });
        assert_eq!(
            latency(port, "http://a.invalid/", Duration::from_millis(200)),
            Latency::Timeout
        );
        // 端口上没人听：不能绕开代理直连
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert_eq!(latency(closed, "http://a.invalid/", long), Latency::Failed);
    }

    /// 假应答：按请求的网址取，没给的网址算请求失败
    type Pages = Vec<(&'static str, Page)>;

    fn at(url: &'static str, status: u16, body: &str) -> (&'static str, Page) {
        landed(url, status, url, body)
    }

    /// 跟过重定向后落在 `to`
    fn landed(url: &'static str, status: u16, to: &str, body: &str) -> (&'static str, Page) {
        let page = Page {
            status,
            url: to.into(),
            body: body.into(),
        };
        (url, page)
    }

    const ORIGINAL_1: &str = "https://www.netflix.com/title/81280792";
    const ORIGINAL_2: &str = "https://www.netflix.com/title/70143836";
    const DEVICES: &str = "https://disney.api.edge.bamgrid.com/devices";
    const TOKEN: &str = "https://disney.api.edge.bamgrid.com/token";
    const GRAPHQL: &str = "https://disney.api.edge.bamgrid.com/graph/v1/device/graphql";
    const HOME: &str = "https://disneyplus.com";
    const PREMIUM: &str = "https://www.youtube.com/premium?hl=en";
    const COOKIES: &str = "https://api.openai.com/compliance/cookie_requirements";
    const GPT_TRACE: &str = "https://chat.openai.com/cdn-cgi/trace";
    const CLAUDE_TRACE: &str = "https://claude.ai/cdn-cgi/trace";
    const GEMINI: &str = "https://gemini.google.com";

    /// 一条走得通的 Disney+ 流程，`graphql` 是最后一步的应答
    fn disney(graphql: &str) -> Pages {
        vec![
            at(DEVICES, 201, r#"{"assertion":"a1"}"#),
            at(TOKEN, 200, r#"{"refresh_token":"r1"}"#),
            at(GRAPHQL, 200, graphql),
            at(HOME, 200, ""),
        ]
    }

    fn session(country: &str, supported: bool) -> String {
        format!(
            r#"{{"extensions":{{"sdk":{{"session":{{"inSupportedLocation":{supported},"location":{{"countryCode":"{country}"}}}}}}}}}}"#
        )
    }

    fn with(mut pages: Pages, page: (&'static str, Page)) -> Pages {
        pages.retain(|p| p.0 != page.0);
        pages.push(page);
        pages
    }

    #[test]
    fn verdicts() {
        use Service::*;
        use State::{Failed, No, OriginalsOnly, Yes};
        let netflix = |a: u16, b: u16| -> Pages {
            let body =
                r#"{"requestCountry":{"supportedLocales":["en"],"id":"CA","status":"ALLOW"}}"#;
            vec![at(ORIGINAL_1, a, body), at(ORIGINAL_2, b, body)]
        };
        let premium = |status, body| vec![at(PREMIUM, status, body)];
        let gpt = |status, body| {
            vec![
                at(COOKIES, status, body),
                at(GPT_TRACE, 200, "ip=x\nloc=CA\n"),
            ]
        };
        let claude = |status, body| vec![at(CLAUDE_TRACE, status, body)];
        let gemini = |body| vec![at(GEMINI, 200, body)];
        let consent = r#"{"cookie_consent_required": false}"#;
        let cases: Vec<(&str, Service, Pages, State, Option<&str>)> = vec![
            ("两部都能看", Netflix, netflix(200, 200), Yes, Some("CA")),
            ("一部能看", Netflix, netflix(404, 200), Yes, Some("CA")),
            ("仅自制剧", Netflix, netflix(404, 404), OriginalsOnly, None),
            ("被拒", Netflix, netflix(403, 404), No, None),
            ("别的状态", Netflix, netflix(500, 500), Failed, None),
            (
                "不是 Netflix 的页面",
                Netflix,
                vec![at(ORIGINAL_1, 200, "<html>"), at(ORIGINAL_2, 200, "<html>")],
                Failed,
                None,
            ),
            ("请求失败", Netflix, vec![], Failed, None),
            (
                "可用",
                DisneyPlus,
                disney(&session("CA", true)),
                Yes,
                Some("CA"),
            ),
            (
                "未上线",
                DisneyPlus,
                disney(&session("TR", false)),
                No,
                Some("TR"),
            ),
            (
                "首页跳走",
                DisneyPlus,
                with(
                    disney(&session("CA", true)),
                    landed(HOME, 200, "https://www.disneyplus.com/unavailable", ""),
                ),
                No,
                Some("CA"),
            ),
            (
                "日本不看首页",
                DisneyPlus,
                with(
                    disney(&session("JP", false)),
                    landed(HOME, 200, "https://disneyplus.com/preview", ""),
                ),
                Yes,
                Some("JP"),
            ),
            ("注册被拒", DisneyPlus, vec![at(DEVICES, 403, "")], No, None),
            (
                "地区被拒",
                DisneyPlus,
                with(
                    disney(""),
                    at(TOKEN, 400, r#"{"error_description":"forbidden-location"}"#),
                ),
                No,
                None,
            ),
            (
                "注册应答认不出",
                DisneyPlus,
                vec![at(DEVICES, 200, "<html>")],
                Failed,
                None,
            ),
            ("没给地区", DisneyPlus, disney("{}"), Failed, None),
            (
                "没说支不支持",
                DisneyPlus,
                disney(r#"{"countryCode":"CA"}"#),
                Failed,
                None,
            ),
            (
                "首页打不开",
                DisneyPlus,
                disney(&session("CA", true))
                    .into_iter()
                    .filter(|p| p.0 != HOME)
                    .collect(),
                Failed,
                None,
            ),
            (
                "可用",
                YouTube,
                premium(200, r#"Ad-free "GL":"CA""#),
                Yes,
                Some("CA"),
            ),
            (
                "本国不可用",
                YouTube,
                premium(200, r#"Premium is not available in your country "GL":"CN""#),
                No,
                Some("CN"),
            ),
            (
                "认不出",
                YouTube,
                premium(200, "before you continue"),
                Failed,
                None,
            ),
            ("出错页", YouTube, premium(500, "ad-free"), Failed, None),
            ("请求失败", YouTube, vec![], Failed, None),
            ("可用", ChatGpt, gpt(200, consent), Yes, Some("CA")),
            (
                "地区不支持",
                ChatGpt,
                gpt(403, r#"{"code":"unsupported_country"}"#),
                No,
                Some("CA"),
            ),
            ("认不出", ChatGpt, gpt(200, "<html>"), Failed, None),
            ("出错", ChatGpt, gpt(500, consent), Failed, None),
            (
                "没有地区",
                ChatGpt,
                vec![at(COOKIES, 200, consent)],
                Yes,
                None,
            ),
            ("请求失败", ChatGpt, vec![], Failed, None),
            ("可用", Claude, claude(200, "loc=CA\n"), Yes, Some("CA")),
            ("受限", Claude, claude(200, "loc=CN\n"), No, Some("CN")),
            ("没有地区行", Claude, claude(200, "<html>"), Failed, None),
            ("人机验证", Claude, claude(403, "loc=CA\n"), Failed, None),
            (
                "可用",
                Gemini,
                gemini(r#"x,2,1,200,"CAN",y"#),
                Yes,
                Some("CAN"),
            ),
            (
                "受限",
                Gemini,
                gemini(r#"x,2,1,200,"CHN",y"#),
                No,
                Some("CHN"),
            ),
            ("没有地区码", Gemini, gemini("<html>"), Failed, None),
            (
                "地区码不像",
                Gemini,
                gemini(r#",2,1,200,"ab1""#),
                Failed,
                None,
            ),
        ];
        for (case, service, pages, state, region) in cases {
            let got = check(service, &|req| {
                pages.iter().find(|p| p.0 == req.url).map(|p| p.1.clone())
            });
            let want = Verdict {
                state,
                region: region.map(Into::into),
            };
            assert_eq!(got, want, "{} {case}", service.name());
        }
    }

    /// Disney+ 三步之间要把上一步的令牌带下去，都带网页客户端的密钥
    #[test]
    fn disney_hands_tokens_along() {
        let pages = disney(&session("CA", true));
        let sent = std::cell::RefCell::new(Vec::new());
        check(Service::DisneyPlus, &|req| {
            sent.borrow_mut()
                .push(format!("{:?} {:?}", req.auth, req.body));
            pages.iter().find(|p| p.0 == req.url).map(|p| p.1.clone())
        });
        let sent = sent.into_inner();
        assert!(
            sent[1].contains(r#"("subject_token", "a1")"#),
            "{}",
            sent[1]
        );
        assert!(sent[2].contains("r1"), "{}", sent[2]);
        assert!(
            sent[..3].iter().all(|r| r.starts_with("Some(\"Bearer ")),
            "{sent:?}"
        );
    }

    /// 应答来自外面的网站：认不出就换下一家，都不行算失败；留下来的文字要清过
    #[test]
    fn exit_ip_cases() {
        let long = format!(
            "{{\"ip\":\"203.0.113.7\",\"isp\":\"{}\"}}",
            "长".repeat(500)
        );
        let short = "长".repeat(FIELD);
        // (api.ip.sb 的应答, ipwho.is 的应答, 应为 [IP, 国家, 城市, 运营商])；None 是没连上
        type Reply<'a> = Option<(u16, &'a str)>;
        let sb = r#"{"ip":"203.0.113.7","country":"Canada","city":"Toronto","isp":"Some ISP"}"#;
        let who = r#"{"ip":"2001:DB8::0:1","success":true,"country":"日本","city":"东京","connection":{"isp":"某电信","asn":1}}"#;
        let from_who = Some(["2001:db8::1", "日本", "东京", "某电信"]);
        let cases: &[(Reply, Reply, Option<[&str; 4]>)] = &[
            (
                Some((200, sb)),
                None,
                Some(["203.0.113.7", "Canada", "Toronto", "Some ISP"]),
            ),
            (None, Some((200, who)), from_who),
            (Some((403, sb)), Some((200, who)), from_who),
            (Some((200, "<html>")), Some((200, who)), from_who),
            (
                Some((200, r#"{"ip":"<b>203.0.113.7</b>"}"#)),
                Some((200, who)),
                from_who,
            ),
            (Some((200, r#"{"ip":203}"#)), Some((200, who)), from_who),
            (Some((200, "[]")), Some((200, who)), from_who),
            // 查得到 IP、查不到在哪
            (
                Some((200, r#"{"ip":"203.0.113.7","country":null,"city":5}"#)),
                None,
                Some(["203.0.113.7", "", "", ""]),
            ),
            (
                Some((
                    200,
                    "{\"ip\":\"203.0.113.7\",\"country\":\"加\\n\\u202e拿大\\u0000\"}",
                )),
                None,
                Some(["203.0.113.7", "加拿大", "", ""]),
            ),
            (
                Some((200, &long)),
                None,
                Some(["203.0.113.7", "", "", &short]),
            ),
            // 它说没成就是没成
            (
                None,
                Some((
                    200,
                    r#"{"ip":"203.0.113.7","success":false,"message":"limit"}"#,
                )),
                None,
            ),
            (None, None, None),
        ];
        for (first, second, want) in cases {
            let asked = std::cell::RefCell::new(Vec::new());
            let got = exit_ip(&|req| {
                asked.borrow_mut().push(req.url.to_string());
                let reply = if req.url == "https://api.ip.sb/geoip" {
                    first
                } else {
                    second
                };
                reply.map(|(status, body)| Page {
                    status,
                    url: req.url.into(),
                    body: body.into(),
                })
            });
            let got = got.map(|e| [e.ip, e.country, e.city, e.isp]);
            assert_eq!(
                got,
                want.map(|w| w.map(String::from)),
                "{first:?} {second:?}"
            );
            let asked = asked.into_inner();
            assert!(
                asked.len() == 1 || asked[1] == "https://ipwho.is/",
                "{asked:?}"
            );
        }
    }

    /// 应答要多大网站说了算：超过上限就不要了
    #[test]
    fn fetcher_limits_the_answer() {
        let body = |n: usize| answer("200 OK", "", &"a".repeat(n));
        let (port, _seen) = proxy(move |req| {
            body(if req.contains("GET /big ") {
                1001
            } else {
                1000
            })
        });
        let fetch = fetcher(port, Duration::from_secs(5), 1000);
        let get = |url| {
            fetch(&Request {
                url,
                auth: None,
                body: None,
            })
        };
        assert_eq!(get("http://a.invalid/ok").unwrap().body.len(), 1000);
        assert!(get("http://a.invalid/big").is_none());
    }

    #[test]
    fn fetcher_sends_through_the_proxy() {
        let wait = Duration::from_millis(500);
        let (port, seen) = proxy(|req| {
            if req.contains("GET /old ") {
                answer("302 Found", "location: http://b.invalid/new\r\n", "")
            } else if req.contains("GET /new ") {
                answer("404 Not Found", "", "没有")
            } else {
                answer("200 OK", "", "ok")
            }
        });
        let fetch = fetcher(port, wait * 10, PAGE_LIMIT);
        let get = |url| Request {
            url,
            auth: None,
            body: None,
        };
        // 跟随重定向，给出落脚的网址；4xx 照样是应答
        let p = fetch(&get("http://a.invalid/old")).unwrap();
        let got = (p.status, p.url.as_str(), p.body.as_str());
        assert_eq!(got, (404, "http://b.invalid/new", "没有"));
        let post = |body| Request {
            url: "http://a.invalid/p",
            auth: Some("Bearer k"),
            body: Some(body),
        };
        fetch(&post(Body::Json(r#"{"a":1}"#.into()))).unwrap();
        fetch(&post(Body::Form(vec![("k", "a:b".into())]))).unwrap();
        let sent: Vec<String> = std::iter::from_fn(|| seen.recv_timeout(wait).ok()).collect();
        assert!(sent[1].starts_with("CONNECT b.invalid:80"), "{sent:?}");
        for (req, kind, body) in [
            (&sent[2], "application/json", r#"{"a":1}"#),
            (&sent[3], "application/x-www-form-urlencoded", "k=a%3Ab"),
        ] {
            let lower = req.to_ascii_lowercase();
            assert!(req.contains("POST /p "), "{req}");
            assert!(lower.contains("authorization: bearer k"), "{req}");
            assert!(lower.contains(&format!("content-type: {kind}")), "{req}");
            assert!(req.ends_with(body), "{req}");
        }
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(fetcher(closed, wait, 1)(&get("http://a.invalid/")).is_none());
    }
}
