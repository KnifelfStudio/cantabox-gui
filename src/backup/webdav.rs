//! 把备份放到用户自己的 WebDAV 上（7e 设计 §5.2）：只会存、取、列、删我们自己命名的文件。
//! 备份是明文，密码能打开整个网盘，应答又来自外面：重定向、报错、列表里的名字都按不可信处理。
use crate::backup::{self, File};
use crate::platform::windows::b64;
use crate::store::Secret;
use crate::store::write_private;
use crate::subscription::{cantabox_ua, percent_decode};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;
use ureq::http::uri::Authority;
use ureq::http::{Method, Request, Uri};

/// 存在 `webdav.json` 里的。用户名也不进日志：常常就是邮箱
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    pub url: String,
    pub user: Secret,
    pub pass: Secret,
    /// 定时备份存了新的一份时也传上去
    pub auto: bool,
}

const FILE: &str = "webdav.json";

impl Config {
    /// 没填过、读不出来都是 None
    pub fn load(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        write_private(&dir.join(FILE), &serde_json::to_vec_pretty(self)?)
    }

    pub fn remove(dir: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(dir.join(FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// 我们的文件都在用户给的地址下面这个目录里
const FOLDER: &str = "CantaBox/";
/// 列目录时问什么：只要名字，别的都不需要
const LIST: &[u8] =
    br#"<?xml version="1.0"?><propfind xmlns="DAV:"><prop><resourcetype/></prop></propfind>"#;
/// 列表的应答上限
const LIST_LIMIT: u64 = 4 << 20;
/// 最多列几份。远端不替用户清理，多出来的是旧的
const SHOWN: usize = 200;
const HOPS: usize = 5;

/// 整理用户填的地址：以 `/` 结尾的 https 地址。报错不带地址，里面可能有密码
pub fn check_url(url: &str) -> Result<String, String> {
    let bad = || {
        tr!(
            "地址要写成 https://域名/路径",
            "The address must look like https://host/path"
        )
        .to_string()
    };
    let url = url.trim();
    // `Uri` 会把 `#` 后面的悄悄扔掉
    if url.contains(['?', '#']) {
        return Err(tr!("地址里不能有 ? 和 #", "The address cannot contain ? or #").into());
    }
    let uri: Uri = url.parse().map_err(|_| bad())?;
    let authority = uri.authority().ok_or_else(bad)?;
    if uri.scheme_str() == Some("http") {
        return Err(tr!(
            "只能用 https：备份和密码不能明文传出去",
            "Only https is allowed: the backup and the password must not travel in the clear"
        )
        .into());
    }
    if uri.scheme_str() != Some("https") || authority.host().is_empty() {
        return Err(bad());
    }
    if authority.as_str().contains('@') {
        return Err(tr!(
            "用户名和密码填在下面，不要写在地址里",
            "Enter the user name and password below, not in the address"
        )
        .into());
    }
    let slash = if uri.path().ends_with('/') { "" } else { "/" };
    Ok(format!("https://{authority}{}{slash}", uri.path()))
}

/// 从 `PROPFIND` 的应答里挑出我们的文件名，新的在前。只要 `href` 的最后一段：
/// 各家给的有绝对地址、有相对路径，之后的请求反正用自己拼的地址。
/// ponytail: 不是 XML 解析器，认不出 CDATA 和把整个名字写成字符引用的；真有服务器这么写再引库
fn names(xml: &str) -> Vec<File> {
    let mut found = BTreeSet::new();
    let mut tags = xml.split('<').skip(1).peekable();
    while let Some(tag) = tags.next() {
        let Some((name, text)) = tag.split_once('>') else {
            continue;
        };
        let name = name.split_whitespace().next().unwrap_or("");
        let local = name.rsplit(':').next();
        // 后面没有别的标签就是断在半截了
        if local != Some("href") || name.starts_with('/') || tags.peek().is_none() {
            continue;
        }
        let last = text.trim().rsplit('/').next().unwrap_or("");
        let last = percent_decode(last);
        if let Some(at) = backup::time_of(&last) {
            found.insert((Reverse(at), last));
        }
    }
    let files = found.into_iter().take(SHOWN);
    files
        .map(|(Reverse(at), name)| File {
            name,
            at,
            size: None,
        })
        .collect()
}

/// 重定向去哪，以及是不是还在同一处（协议、主机、端口都一样）。协议不能变，所以 https 不会降成 http
fn next_hop(from: &Uri, location: &str) -> Result<(Uri, bool), String> {
    let refused = || {
        tr!(
            "转到了不能去的地址",
            "redirected to an address that is not allowed"
        )
    };
    let (scheme, authority) = (from.scheme_str(), from.authority());
    let (Some(scheme), Some(authority)) = (scheme, authority) else {
        return Err(refused().into());
    };
    let first = location.split(['/', '?', '#']).next().unwrap_or("");
    let to = if location.is_empty() {
        return Err(refused().into());
    } else if first.contains(':') {
        location.to_string()
    } else if location.starts_with("//") {
        format!("{scheme}:{location}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else {
        let folder = from.path().rsplit_once('/').map_or("", |(f, _)| f);
        format!("{scheme}://{authority}{folder}/{location}")
    };
    let to: Uri = to.parse().map_err(|_| refused().to_string())?;
    let there = to.authority().filter(|a| !a.as_str().contains('@'));
    let Some(there) = there.filter(|_| to.scheme_str() == Some(scheme)) else {
        return Err(refused().into());
    };
    let port = |a: &Authority| {
        let default = if scheme == "https" { 443 } else { 80 };
        a.port_u16().unwrap_or(default)
    };
    let same =
        there.host().eq_ignore_ascii_case(authority.host()) && port(there) == port(authority);
    Ok((to, same))
}

/// 正式代码只能经 `Dav::new` 造出来，它只收 https
pub struct Dav {
    base: Uri,
    auth: String,
    /// 直连不通时经它重试
    proxy: Option<u16>,
}

/// 一次请求没有等到最后的应答
enum Failure {
    /// 连不上、断了：换条路再试
    Net(String),
    /// 我们自己不肯继续
    Refused(String),
}

impl Dav {
    pub fn new(c: &Config, proxy: Option<u16>) -> Result<Self, String> {
        let url = check_url(&c.url)?;
        if c.user.0.is_empty() || c.pass.0.is_empty() {
            return Err(tr!(
                "用户名和密码都要填",
                "Enter both the user name and the password"
            )
            .into());
        }
        // Basic 认证用第一个冒号分开两者
        if c.user.0.contains(':') {
            return Err(tr!("用户名里不能有冒号", "The user name cannot contain a colon").into());
        }
        Ok(Self {
            base: url.parse().map_err(|_| "invalid address")?,
            auth: format!(
                "Basic {}",
                b64(format!("{}:{}", c.user.0, c.pass.0).as_bytes())
            ),
            proxy,
        })
    }

    /// 测试里改指本机的假服务器
    #[cfg(test)]
    pub fn at(self, base: Option<&Uri>) -> Self {
        let base = base.cloned().unwrap_or(self.base);
        Self { base, ..self }
    }

    /// 填好之后试一次：能登录、能建出我们的目录
    pub fn connect(&self) -> Result<(), String> {
        let status = self.send(&method("PROPFIND"), "", LIST, LIST_LIMIT)?.0;
        let status = match status {
            404 => self.send(&method("MKCOL"), "", b"", LIST_LIMIT)?.0,
            207 => return Ok(()),
            // 普通网页：什么方法都应答一个页面
            200..=299 => 405,
            _ => status,
        };
        match status {
            200..=299 => Ok(()),
            _ => Err(self.explain(status)),
        }
    }

    /// 报错里只放它：地址的路径里常常有用户名
    fn host(&self) -> &str {
        self.base.host().unwrap_or_default()
    }

    /// 存着的备份，新的在前。目录还没建 = 一份都没有
    pub fn list(&self) -> Result<Vec<File>, String> {
        match self.send(&method("PROPFIND"), "", LIST, LIST_LIMIT)? {
            (207, body) => Ok(names(&String::from_utf8_lossy(&body))),
            (404, _) => Ok(Vec::new()),
            // 普通网页：什么方法都应答一个页面
            (200..=299, _) => Err(self.explain(405)),
            (status, _) => Err(self.explain(status)),
        }
    }

    /// 内容和从别人那里拿来的备份一样不可信，由 `backup::parse` 去查
    pub fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        match self.send(&Method::GET, ours(name)?, b"", backup::LIMIT)? {
            (200, body) => Ok(body),
            (404, _) => Err(tr!("这份备份已经不在了", "This backup is gone").into()),
            (status, _) => Err(self.explain(status)),
        }
    }

    pub fn put(&self, name: &str, body: &[u8]) -> Result<(), String> {
        let name = ours(name)?;
        let send = || self.send(&Method::PUT, name, body, LIST_LIMIT);
        let mut status = send()?.0;
        // 第一次用：目录还没有。建没建成都看再传一次的结果
        if matches!(status, 404 | 409) {
            self.send(&method("MKCOL"), "", b"", LIST_LIMIT)?;
            status = send()?.0;
        }
        match status {
            200..=299 => Ok(()),
            _ => Err(self.explain(status)),
        }
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        match self.send(&Method::DELETE, ours(name)?, b"", LIST_LIMIT)?.0 {
            200..=299 | 404 | 410 => Ok(()),
            status => Err(self.explain(status)),
        }
    }

    fn explain(&self, status: u16) -> String {
        let host = self.host();
        match status {
            401 | 403 => trf!(
                "{host} 不接受这个用户名或密码",
                "{host} does not accept this user name or password"
            ),
            404 | 409 | 410 => trf!(
                "{host} 上没有这个地址，检查一下路径",
                "{host} has no such address; check the path"
            ),
            405 | 501 => trf!(
                "{host} 的这个地址不是 WebDAV",
                "This address on {host} is not WebDAV"
            ),
            413 => trf!("{host} 不收这么大的文件", "{host} refuses files this large"),
            507 => trf!("{host} 上的空间不够", "{host} is out of space"),
            _ => trf!(
                "{host} 返回了 {status}",
                "{host} replied with HTTP {status}"
            ),
        }
    }

    /// 先直连，不通再经本地代理。`name` 接在我们的目录后面，空 = 目录自己
    fn send(
        &self,
        method: &Method,
        name: &str,
        body: &[u8],
        limit: u64,
    ) -> Result<(u16, Vec<u8>), String> {
        let host = self.host();
        let failed = |e: String| trf!("连接 {host} 失败：{e}", "Cannot reach {host}: {e}");
        let refused = |e: String| {
            trf!(
                "{host} 的应答不对：{e}",
                "Unexpected reply from {host}: {e}"
            )
        };
        let first = match self.follow(method, name, body, limit, None) {
            Ok(got) => return Ok(got),
            Err(Failure::Refused(e)) => return Err(refused(e)),
            Err(Failure::Net(e)) => e,
        };
        let Some(port) = self.proxy else {
            return Err(failed(first));
        };
        match self.follow(method, name, body, limit, Some(port)) {
            Ok(got) => Ok(got),
            Err(Failure::Refused(e)) => Err(refused(e)),
            Err(Failure::Net(e)) => Err(failed(trf!(
                "{first}；经代理重试也失败：{e}",
                "{first}; retrying through the proxy failed too: {e}"
            ))),
        }
    }

    /// 重定向自己跟：`ureq` 会把 `PROPFIND` 变成 `GET`，而且分不出同一台主机的另一个端口
    fn follow(
        &self,
        method: &Method,
        name: &str,
        body: &[u8],
        limit: u64,
        proxy: Option<u16>,
    ) -> Result<(u16, Vec<u8>), Failure> {
        let refused = |e: &str| Failure::Refused(e.to_string());
        let bad = |_| refused("invalid address");
        let agent = agent(proxy).map_err(Failure::Net)?;
        let mut url: Uri = format!("{}{FOLDER}{name}", self.base)
            .parse()
            .map_err(bad)?;
        // 离开过就不再带密码，绕回来也不带：绕回来的地址是别人定的
        let mut home = true;
        for _ in 0..=HOPS {
            let mut request = Request::builder().method(method).uri(&url);
            if home {
                request = request.header("Authorization", &self.auth);
            }
            if method.as_str() == "PROPFIND" {
                request = request
                    .header("Depth", "1")
                    .header("Content-Type", "application/xml");
            }
            let shown = url.to_string();
            // 地址的路径里常常有用户名
            let net = |e: ureq::Error| match e {
                ureq::Error::BodyExceedsLimit(_) => {
                    refused(tr!("应答太大", "the reply is too large"))
                }
                e => Failure::Net(e.to_string().replace(&shown, self.host())),
            };
            let mut reply = if body.is_empty() {
                agent.run(request.body(()).map_err(|_| refused("invalid request"))?)
            } else {
                agent.run(request.body(body).map_err(|_| refused("invalid request"))?)
            }
            .map_err(net)?;
            let status = reply.status().as_u16();
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                let body = reply.body_mut().with_config().limit(limit).read_to_vec();
                return Ok((status, body.map_err(net)?));
            }
            let location = reply
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok());
            let (to, same) = next_hop(&url, location.unwrap_or("")).map_err(Failure::Refused)?;
            home &= same;
            // 备份是明文：不传给没填过的地址。下载没有可泄漏的，有的网盘就是转到存储服务器去取
            if !home && method != Method::GET {
                return Err(refused(tr!(
                    "转到了别的服务器，没有跟过去",
                    "redirected to another server, not followed"
                )));
            }
            url = to;
        }
        Err(refused(tr!("重定向太多次", "too many redirects")))
    }
}

fn method(name: &str) -> Method {
    Method::from_bytes(name.as_bytes()).unwrap_or_default()
}

/// 名字从窗口来，又要拼进地址
fn ours(name: &str) -> Result<&str, String> {
    match backup::time_of(name) {
        Some(_) => Ok(name),
        None => Err(tr!("没有这份备份", "No such backup").into()),
    }
}

fn agent(proxy: Option<u16>) -> Result<ureq::Agent, String> {
    let proxy = proxy.map(|p| ureq::Proxy::new(&format!("http://127.0.0.1:{p}")));
    let config = ureq::Agent::config_builder()
        // 传 64 MiB 也够；和本地定时备份同一个线程，不能无限等
        .timeout_global(Some(Duration::from_secs(300)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .user_agent(cantabox_ua())
        .proxy(proxy.transpose().map_err(|e| e.to_string())?)
        // 地址一直是 https（`Dav::new` 和 `next_hop` 保证），这里再挡一道；测试的假服务器没有证书
        .https_only(!cfg!(test))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .allow_non_standard_methods(true)
        .build();
    Ok(config.into())
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    pub struct Seen {
        pub method: String,
        pub path: String,
        /// 请求头，小写
        pub head: String,
        pub body: Vec<u8>,
    }

    impl Seen {
        pub fn authorized(&self) -> bool {
            self.head.contains("\r\nauthorization: basic ")
        }
    }

    pub struct Answer(pub u16, pub Vec<(&'static str, String)>, pub Vec<u8>);

    impl From<u16> for Answer {
        fn from(status: u16) -> Self {
            Self(status, Vec::new(), Vec::new())
        }
    }

    pub struct Server {
        pub port: u16,
        pub seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Server {
        /// 收过的请求，取走就清掉
        pub fn take(&self) -> Vec<Seen> {
            std::mem::take(&mut self.seen.lock().unwrap())
        }

        pub fn base(&self) -> Uri {
            let base = format!("http://127.0.0.1:{}/dav/", self.port);
            base.parse().unwrap()
        }

        /// 正式代码只能从 https 地址造出 `Dav`，明文的只有测试造得出来
        pub fn dav(&self) -> Dav {
            Dav {
                base: self.base(),
                auth: "Basic dTpw".into(),
                proxy: None,
            }
        }
    }

    /// 记下每个请求，按 `answer` 应答
    pub fn serve(answer: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Server {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let (log, answer) = (seen.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (log, answer) = (log.clone(), answer.clone());
                std::thread::spawn(move || one(c, &log, &*answer));
            }
        });
        Server { port, seen }
    }

    fn one(mut c: std::net::TcpStream, log: &Mutex<Vec<Seen>>, answer: &dyn Fn(&Seen) -> Answer) {
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            match c.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        let mut words = text.split_whitespace();
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        let lower = text.to_lowercase();
        let length = lower
            .split_once("content-length: ")
            .and_then(|(_, r)| r.split("\r\n").next()?.parse().ok());
        let mut body = vec![0; length.unwrap_or(0)];
        let _ = c.read_exact(&mut body);
        let seen = Seen {
            method: method.into(),
            path: path.into(),
            head: lower,
            body,
        };
        let Answer(status, headers, body) = answer(&seen);
        log.lock().unwrap().push(seen);
        let mut out = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in headers {
            out += &format!("{k}: {v}\r\n");
        }
        let _ = c.write_all((out + "\r\n").as_bytes());
        let _ = c.write_all(&body);
    }

    /// 放在内存里的一台 WebDAV。`broken` 非 0 时一律应答它
    #[derive(Default)]
    pub struct Disk {
        pub files: Mutex<BTreeMap<String, Vec<u8>>>,
        pub folder: Mutex<bool>,
        pub broken: Mutex<u16>,
    }

    pub fn disk() -> (Server, Arc<Disk>) {
        let disk = Arc::new(Disk::default());
        let d = disk.clone();
        let server = serve(move |r| {
            let broken = *d.broken.lock().unwrap();
            if broken != 0 {
                return broken.into();
            }
            let mut files = d.files.lock().unwrap();
            let mut folder = d.folder.lock().unwrap();
            let name = r.path.strip_prefix("/dav/CantaBox/").unwrap_or("?");
            match r.method.as_str() {
                "MKCOL" if name.is_empty() => {
                    *folder = true;
                    201.into()
                }
                "PUT" if !*folder => 409.into(),
                "PUT" => {
                    files.insert(name.into(), r.body.clone());
                    201.into()
                }
                "PROPFIND" if !*folder => 404.into(),
                "PROPFIND" => {
                    let hrefs = files
                        .keys()
                        .map(|k| format!("<D:href>/dav/CantaBox/{k}</D:href>"));
                    Answer(207, vec![], hrefs.collect::<String>().into_bytes())
                }
                "GET" => match files.get(name) {
                    Some(body) => Answer(200, vec![], body.clone()),
                    None => 404.into(),
                },
                "DELETE" if files.remove(name).is_some() => 204.into(),
                _ => 404.into(),
            }
        });
        (server, disk)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const A: &str = "cantabox-20261225T093000Z.json";
    const B: &str = "cantabox-20261224T093000Z.json";

    #[test]
    fn address_cases() {
        for (url, want) in [
            ("https://h.example/dav", Some("https://h.example/dav/")),
            (" https://h.example/dav/ ", Some("https://h.example/dav/")),
            ("https://h.example", Some("https://h.example/")),
            (
                "https://h.example:8443/a%20b",
                Some("https://h.example:8443/a%20b/"),
            ),
            ("HTTPS://h.example/dav", Some("https://h.example/dav/")),
            ("http://h.example/dav", None),
            ("http://127.0.0.1/dav", None),
            ("ftp://h.example/", None),
            ("https://u:SECRET@h.example/dav", None),
            ("https://SECRET@h.example/dav", None),
            ("https://h.example/dav?token=SECRET", None),
            ("https://h.example/dav#SECRET", None),
            ("https:///SECRET", None),
            ("https://", None),
            ("h.example/SECRET", None),
            ("https://h.example/SECRET dav", None),
            ("https://h.example/SECRET\r\nX: y", None),
            ("", None),
        ] {
            match (check_url(url), want) {
                (Ok(got), Some(want)) => assert_eq!(got, want, "{url}"),
                (Err(e), None) => {
                    assert!(!e.is_empty(), "{url}");
                    assert!(!e.contains("SECRET"), "{url}: {e}");
                }
                (got, _) => panic!("{url}: {got:?}"),
            }
        }
    }

    /// 应答的写法各家不同；只认我们自己的文件名，别的目录、别的名字、目录自己都不要
    #[test]
    fn listed_names_cases() {
        for (xml, want) in [
            (format!("<D:href>/dav/CantaBox/{A}</D:href>"), vec![A]),
            (format!("<d:href>https://h/dav/{A}</d:href>"), vec![A]),
            (format!("<href>{A}</href>"), vec![A]),
            (
                format!("<x1:href xmlns:x1=\"DAV:\">\n /{A} \n</x1:href>"),
                vec![A],
            ),
            (
                format!("<D:href>/{}</D:href>", A.replace('-', "%2D")),
                vec![A],
            ),
            (format!("<D:href>/a&amp;b/{A}</D:href>"), vec![A]),
            (
                format!("<D:href>/{B}</D:href><D:href>/{A}</D:href><D:href>/{A}</D:href>"),
                vec![A, B],
            ),
            ("<D:href>/dav/CantaBox/</D:href>".into(), vec![]),
            ("<D:href>/dav/notes.json</D:href>".into(), vec![]),
            (format!("<D:href>/x%2F{A}</D:href>"), vec![]),
            (format!("<D:href>/{A}?x</D:href>"), vec![]),
            (format!("<D:displayname>{A}</D:displayname>"), vec![]),
            (format!("<D:hrefs>/{A}</D:hrefs>"), vec![]),
            (format!("</D:href>/{A}<D:href/>/{A}<"), vec![]),
            (format!("<D:href>/{A}"), vec![]),
            ("<D:href".into(), vec![]),
            ("<<<>>><D:href>".into(), vec![]),
            ("".into(), vec![]),
        ] {
            let got: Vec<_> = names(&xml).into_iter().map(|f| f.name).collect();
            assert_eq!(got, want, "{xml}");
        }
        let many: String = (0..SHOWN as u64 + 50)
            .map(|i| format!("<href>{}</href>", backup::file_name(1_798_191_000 + i)))
            .collect();
        let got = names(&many);
        assert_eq!(got.len(), SHOWN);
        assert_eq!(got[0].at, 1_798_191_000 + SHOWN as u64 + 49, "留新的");
    }

    #[test]
    fn next_hop_cases() {
        let from: Uri = "https://h.example/dav/CantaBox/x.json".parse().unwrap();
        for (location, want) in [
            (
                "https://h.example/new/x",
                Some(("https://h.example/new/x", true)),
            ),
            (
                "https://H.example:443/new",
                Some(("https://H.example:443/new", true)),
            ),
            (
                "/new/x?a=http://b",
                Some(("https://h.example/new/x?a=http://b", true)),
            ),
            (
                "y.json",
                Some(("https://h.example/dav/CantaBox/y.json", true)),
            ),
            ("//h.example/z", Some(("https://h.example/z", true))),
            (
                "https://h.example:8443/new",
                Some(("https://h.example:8443/new", false)),
            ),
            (
                "https://evil.example/x",
                Some(("https://evil.example/x", false)),
            ),
            ("//evil.example/x", Some(("https://evil.example/x", false))),
            (
                "https://h.example.evil.example/",
                Some(("https://h.example.evil.example/", false)),
            ),
            ("http://h.example/dav/x", None),
            ("HTTP://h.example/dav/x", None),
            ("https://u:p@h.example/x", None),
            ("javascript:alert(1)", None),
            ("file:///etc/passwd", None),
            ("https://", None),
            ("", None),
        ] {
            let got = next_hop(&from, location);
            let got = got.as_ref().ok().map(|(u, same)| (u.to_string(), *same));
            assert_eq!(got, want.map(|(u, s)| (u.to_string(), s)), "{location}");
        }
    }

    /// 真的看请求头：同一处才带着密码过去，换了地方只跟下载，而且再也不带
    #[test]
    fn redirects_and_credentials() {
        for status in [301, 302, 303, 307, 308] {
            for method in ["GET", "PUT", "PROPFIND", "DELETE"] {
                let elsewhere = serve(|_| Answer(200, vec![], b"x".to_vec()));
                let port = elsewhere.port;
                let home = serve(move |r| match r.path.as_str() {
                    p if p.starts_with("/moved/") => {
                        let ok = if r.method == "PROPFIND" { 207 } else { 200 };
                        Answer(ok, vec![], b"x".to_vec())
                    }
                    p if p.starts_with("/dav/away/") => {
                        let to = format!("http://127.0.0.1:{port}/x");
                        Answer(status, vec![("Location", to)], vec![])
                    }
                    p => {
                        let to = p.replace("/dav/", "/moved/");
                        Answer(status, vec![("Location", to)], vec![])
                    }
                });
                let run = |dav: &Dav| match method {
                    "GET" => dav.get(A).map(drop),
                    "PUT" => dav.put(A, b"plain backup"),
                    "PROPFIND" => dav.list().map(drop),
                    _ => dav.delete(A),
                };
                let what = format!("{method} {status}");

                assert_eq!(run(&home.dav()), Ok(()), "{what}");
                let seen = home.take();
                assert_eq!(seen.len(), 2, "{what}");
                for r in &seen {
                    assert_eq!(r.method, method, "{what}");
                    assert!(r.authorized(), "{what}");
                }
                if method == "PUT" {
                    assert_eq!(seen[1].body, b"plain backup", "{what}");
                }

                let mut dav = home.dav();
                dav.base = format!("http://127.0.0.1:{}/dav/away/", home.port)
                    .parse()
                    .unwrap();
                let got = run(&dav);
                let there = elsewhere.take();
                if method == "GET" {
                    assert_eq!(got, Ok(()), "{what}");
                    assert_eq!(there.len(), 1, "{what}");
                    assert!(!there[0].authorized(), "{what}: {}", there[0].head);
                } else {
                    let e = got.unwrap_err();
                    assert!(e.contains("127.0.0.1"), "{what}: {e}");
                    assert!(there.is_empty(), "{what}: {there:?}");
                }
            }
        }
    }

    /// 从别处绕回来也不再带密码：绕回来的地址是别人定的
    #[test]
    fn coming_back_from_elsewhere_stays_anonymous() {
        let back = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let to = back.clone();
        let elsewhere =
            serve(move |_| Answer(302, vec![("Location", to.lock().unwrap().clone())], vec![]));
        let port = elsewhere.port;
        let home = serve(move |r| match r.path.as_str() {
            "/again" => Answer(200, vec![], b"x".to_vec()),
            _ => {
                let to = format!("http://127.0.0.1:{port}/x");
                Answer(302, vec![("Location", to)], vec![])
            }
        });
        *back.lock().unwrap() = format!("http://127.0.0.1:{}/again", home.port);
        assert_eq!(home.dav().get(A), Ok(b"x".to_vec()));
        let seen = home.take();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].authorized() && !seen[1].authorized());

        // 自己转自己：有个头
        let ring = serve(|r| Answer(302, vec![("Location", r.path.clone())], vec![]));
        assert!(ring.dav().get(A).is_err());
        assert_eq!(ring.take().len(), HOPS + 1);
    }

    #[test]
    fn requests_say_nothing_about_the_user() {
        let (server, _) = disk();
        let dav = server.dav();
        dav.put(A, b"{}").unwrap();
        dav.list().unwrap();
        dav.get(A).unwrap();
        dav.delete(A).unwrap();
        let known = [
            "host",
            "user-agent",
            "authorization",
            "accept",
            "accept-encoding",
            "content-length",
            "content-type",
            "depth",
        ];
        for r in server.take() {
            for line in r.head.lines().skip(1).filter(|l| !l.is_empty()) {
                let (name, value) = line.split_once(": ").unwrap();
                assert!(known.contains(&name), "{line}");
                if name == "user-agent" {
                    assert_eq!(value, crate::subscription::cantabox_ua());
                }
            }
        }
    }

    #[test]
    fn stores_lists_reads_and_removes() {
        let (server, disk) = disk();
        let dav = server.dav();
        assert_eq!(dav.list().unwrap(), vec![], "目录还没建不算错");
        dav.put(A, b"one").unwrap();
        dav.put(B, b"two").unwrap();
        let made = server.take();
        let made = made.iter().filter(|r| r.method == "MKCOL").count();
        assert_eq!(made, 1, "目录在了就不再建");
        let names: Vec<_> = dav.list().unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(names, [A, B]);
        assert_eq!(dav.get(B).unwrap(), b"two");
        dav.delete(B).unwrap();
        dav.delete(B).unwrap(); // 已经不在了也算删掉了
        assert_eq!(disk.files.lock().unwrap().len(), 1);
        // 名字会从窗口来，不能拼出别的地址
        server.take();
        for name in [
            "../x",
            "",
            "notes.json",
            &format!("{A}/"),
            &format!("a/{A}"),
        ] {
            assert!(dav.get(name).is_err(), "{name}");
            assert!(dav.put(name, b"").is_err(), "{name}");
            assert!(dav.delete(name).is_err(), "{name}");
        }
        assert!(server.take().is_empty());
    }

    /// 密码错、连不上、空间不够、不是 WebDAV 要分得清；报错只有主机名
    #[test]
    fn failures_are_told_apart() {
        let mut kinds = std::collections::HashSet::new();
        // 填完试的那一次也说得清
        for (find, make, ok) in [
            (207, 500, true),
            (404, 201, true),
            (404, 409, false),
            (404, 403, false),
            (401, 201, false),
            (200, 201, false),
        ] {
            let server = serve(move |r| match r.method.as_str() {
                "PROPFIND" => find.into(),
                _ => make.into(),
            });
            assert_eq!(server.dav().connect().is_ok(), ok, "{find} {make}");
        }
        for status in [401, 404, 405, 413, 500, 507] {
            let server = serve(move |r| match r.method.as_str() {
                "MKCOL" => 409.into(),
                _ => status.into(),
            });
            let e = server.dav().put(A, b"{}").unwrap_err();
            assert!(e.contains("127.0.0.1") && !e.contains("/dav"), "{e}");
            assert!(!e.contains("dTpw"), "{e}");
            kinds.insert(e);
        }
        let closed = crate::kernel::free_port();
        let dav = Dav {
            base: format!("http://127.0.0.1:{closed}/dav/").parse().unwrap(),
            auth: String::new(),
            proxy: None,
        };
        let e = dav.list().unwrap_err();
        assert!(e.contains("127.0.0.1") && !e.contains("/dav"), "{e}");
        kinds.insert(e);
        assert_eq!(kinds.len(), 7, "{kinds:?}");
        // 403 和 401 是一回事；一个普通网页不是空列表
        let forbidden = serve(|_| 403.into()).dav().list().unwrap_err();
        assert_eq!(forbidden, serve(|_| 401.into()).dav().list().unwrap_err());
        let page = serve(|_| Answer(200, vec![], b"<html>".to_vec()));
        assert!(page.dav().list().is_err());
    }

    /// 直连不通才经代理；代理只看得到主机和端口，看不到路径和密码
    #[test]
    fn falls_back_to_the_proxy_without_telling_it_the_password() {
        let proxy = serve(|_| 502.into());
        let closed = crate::kernel::free_port();
        let c = Config {
            url: format!("https://127.0.0.1:{closed}/dav"),
            user: Secret("someone".into()),
            pass: Secret("hunter2".into()),
            auto: false,
        };
        let e = Dav::new(&c, Some(proxy.port)).unwrap().list().unwrap_err();
        assert!(!e.contains("/dav"), "{e}");
        let seen = proxy.take();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "CONNECT");
        assert_eq!(seen[0].path, format!("127.0.0.1:{closed}"));
        assert!(!seen[0].authorized() && !seen[0].head.contains("/dav"));
    }

    #[test]
    fn replies_are_bounded() {
        let server = serve(|r| {
            let (status, limit) = match r.method.as_str() {
                "GET" => (200, backup::LIMIT),
                _ => (207, LIST_LIMIT),
            };
            Answer(status, vec![], vec![b' '; limit as usize + 1])
        });
        assert!(server.dav().list().is_err());
        assert!(server.dav().get(A).is_err());
        let fits = serve(|_| Answer(200, vec![], vec![b' '; backup::LIMIT as usize]));
        assert_eq!(fits.dav().get(A).unwrap().len() as u64, backup::LIMIT);
    }

    #[test]
    fn secrets_stay_out_of_debug_output() {
        let c = Config {
            url: "https://h.example/dav".into(),
            user: Secret("someone".into()),
            pass: Secret("hunter2".into()),
            auto: false,
        };
        let shown = format!("{c:?}");
        assert!(!shown.contains("someone") && !shown.contains("hunter2"));
        assert_eq!(
            Dav::new(&c, None).unwrap().auth,
            "Basic c29tZW9uZTpodW50ZXIy"
        );
        for (user, pass) in [("", "p"), ("u", ""), ("a:b", "p")] {
            let c = Config {
                user: Secret(user.into()),
                pass: Secret(pass.into()),
                ..c.clone()
            };
            assert!(Dav::new(&c, None).is_err(), "{user} {pass}");
        }
        let plain = Config {
            url: "http://127.0.0.1/dav".into(),
            ..c
        };
        assert!(Dav::new(&plain, None).is_err(), "本机也不收明文");
    }
}
