//! MCP 服务（issue 7）：让 AI 工具经本机端口看和操作 CantaBox。
//! 开关防的是误操作和无意泄漏，不是隔离：同一个系统账号下的程序本来就能读数据目录。

mod http;
pub mod log;
pub mod rpc;
pub mod tools;

use crate::engine::Engine;
use crate::ipc::After;
use crate::store::random_hex;
use crate::subscription::hide_urls;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

pub const DEFAULT_PORT: u16 = 9528;

const FILE: &str = "mcp.json";
/// 日志页最多给这么多条
const LOG_SHOWN: usize = 500;

/// 一个权限开关。序列化出来的名字存在 `mcp.json` 里
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Perm {
    Read,
    Diagnose,
    Node,
    Manage,
    Logs,
    Script,
    Override,
    Mode,
    Tun,
    Network,
    Backup,
    Update,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Group {
    /// 功能
    Basic,
    Sensitive,
    Risky,
}

impl Perm {
    pub const ALL: [Perm; 12] = [
        Perm::Read,
        Perm::Diagnose,
        Perm::Node,
        Perm::Manage,
        Perm::Logs,
        Perm::Script,
        Perm::Override,
        Perm::Mode,
        Perm::Tun,
        Perm::Network,
        Perm::Backup,
        Perm::Update,
    ];

    pub fn group(self) -> Group {
        match self {
            Perm::Read | Perm::Diagnose | Perm::Node | Perm::Manage => Group::Basic,
            Perm::Logs | Perm::Script | Perm::Override => Group::Sensitive,
            Perm::Mode | Perm::Tun | Perm::Network | Perm::Backup | Perm::Update => Group::Risky,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Perm::Read => tr!("读取配置", "Read configuration"),
            Perm::Diagnose => tr!("网络诊断", "Network diagnostics"),
            Perm::Node => tr!("切换节点", "Switch nodes"),
            Perm::Manage => tr!("配置管理", "Manage subscriptions"),
            Perm::Logs => tr!("日志分析", "Read logs"),
            Perm::Script => tr!("脚本管理", "Manage scripts"),
            Perm::Override => tr!("覆写管理", "Manage overrides"),
            Perm::Mode => tr!("代理模式", "Proxy mode"),
            Perm::Tun => tr!("TUN 服务", "TUN service"),
            Perm::Network => tr!("网络设置", "Network settings"),
            Perm::Backup => tr!("备份", "Backups"),
            Perm::Update => tr!("更新", "Updates"),
        }
    }

    /// 设置页每行的说明
    pub fn note(self) -> &'static str {
        match self {
            Perm::Read => tr!(
                "状态、订阅列表、节点、规则、最终配置",
                "Status, subscriptions, nodes, rules and the final configuration"
            ),
            Perm::Diagnose => tr!(
                "节点延迟、网站延迟、出口 IP",
                "Node latency, website latency and exit IP"
            ),
            Perm::Node => tr!("选节点", "Choose nodes"),
            Perm::Manage => tr!(
                "订阅的更新、切换、添加、编辑、删除",
                "Update, switch, add, edit and remove subscriptions"
            ),
            Perm::Logs => tr!("内核日志、当前连接", "Core logs and current connections"),
            Perm::Script => tr!(
                "读写、启停、增删",
                "Read, write, turn on or off, add and remove"
            ),
            Perm::Override => tr!(
                "读写覆写；加、删、停用规则",
                "Read and write overrides; add, remove and disable rules"
            ),
            Perm::Mode => tr!(
                "规则/全局/直连、系统代理",
                "Rule, global or direct mode, and the system proxy"
            ),
            Perm::Tun => tr!(
                "开关、旁路由、重装、卸载",
                "On or off, gateway mode, reinstall, uninstall"
            ),
            Perm::Network => tr!(
                "端口、局域网、绕过名单、流量隧道",
                "Ports, LAN access, bypass list and tunnels"
            ),
            Perm::Backup => tr!(
                "新建、恢复、删除、上传",
                "Create, restore, delete and upload"
            ),
            Perm::Update => tr!(
                "内核、地理数据、应用升级",
                "Cores, geo data and app upgrades"
            ),
        }
    }
}

/// 存在数据目录的 `mcp.json`。不放进 `settings.json`：那份会进备份，令牌和权限不该跟着走。
/// 里面有令牌，所以不派生 `Debug`
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Config {
    pub on: bool,
    pub port: u16,
    /// 第一次打开服务时生成
    pub token: String,
    /// 配置脱敏
    pub redact: bool,
    pub perms: BTreeSet<Perm>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            on: false,
            port: DEFAULT_PORT,
            token: String::new(),
            redact: true,
            perms: BTreeSet::from([Perm::Read]),
        }
    }
}

impl Config {
    /// 没有文件、读不了、解析不了（含不认识的权限）都当作缺省：关着
    pub fn load(dir: &Path) -> Config {
        std::fs::read(dir.join(FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::store::write_private(&dir.join(FILE), &text).map_err(|e| e.to_string())
    }
}

/// 一次调用做完之后要托盘做的事
pub struct Called {
    pub after: After,
    /// 系统通知的标题和正文
    pub notify: Option<(String, String)>,
}

pub type Hook = Box<dyn Fn(Called) + Send + Sync>;

/// 给窗口看的现状。没有令牌
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct McpView {
    pub on: bool,
    pub port: u16,
    pub redact: bool,
    pub perms: Vec<Perm>,
    /// 没听上，或日志写不进去
    pub error: Option<String>,
}

/// 托盘进程里的 MCP 服务：开关、监听、每次调用的记录
pub struct Mcp {
    dir: PathBuf,
    state: Mutex<State>,
    hook: OnceLock<Hook>,
}

struct State {
    config: Config,
    server: Option<http::Server>,
    error: Option<String>,
}

impl Mcp {
    pub fn new(dir: &Path) -> Mcp {
        Mcp {
            dir: dir.into(),
            state: Mutex::new(State {
                config: Config::load(dir),
                server: None,
                error: None,
            }),
            hook: OnceLock::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn on_called(&self, hook: Hook) {
        let _ = self.hook.set(hook);
    }

    fn called(&self, c: Called) {
        if let Some(hook) = self.hook.get() {
            hook(c);
        }
    }

    /// 托盘起来时：上次开着就接着听
    pub fn start(&self, e: &Arc<Engine>) {
        let mut s = self.state();
        if s.config.on && s.server.is_none() {
            match listen(e, s.config.port) {
                Ok(server) => s.server = Some(server),
                Err(error) => s.error = Some(error),
            }
        }
    }

    pub fn set_on(&self, e: &Arc<Engine>, on: bool) -> Result<(), String> {
        let mut s = self.state();
        let mut config = s.config.clone();
        config.on = on;
        if !on {
            self.save(&mut s, config)?;
            s.server = None;
            s.error = None;
            return Ok(());
        }
        if config.token.is_empty() {
            config.token = random_hex(32);
        }
        let new = match s.server {
            Some(_) => None,
            None => Some(listen(e, config.port)?),
        };
        self.save(&mut s, config)?;
        if new.is_some() {
            s.server = new;
            s.error = None;
        }
        Ok(())
    }

    /// 开着就先绑新的再放旧的：绑不上还是旧的
    pub fn set_port(&self, e: &Arc<Engine>, port: u16) -> Result<(), String> {
        let mut s = self.state();
        if port == s.config.port && s.server.is_some() {
            return Ok(());
        }
        check_port(e, port)?;
        let new = match s.config.on {
            true => Some(listen(e, port)?),
            false => None,
        };
        let config = Config {
            port,
            ..s.config.clone()
        };
        self.save(&mut s, config)?;
        if new.is_some() {
            s.server = new;
            s.error = None;
        }
        Ok(())
    }

    pub fn reset_token(&self) -> Result<(), String> {
        let mut s = self.state();
        let config = Config {
            token: random_hex(32),
            ..s.config.clone()
        };
        self.save(&mut s, config)
    }

    pub fn set_redact(&self, on: bool) -> Result<(), String> {
        let mut s = self.state();
        let config = Config {
            redact: on,
            ..s.config.clone()
        };
        self.save(&mut s, config)
    }

    pub fn set_perm(&self, perm: Perm, on: bool) -> Result<(), String> {
        let mut s = self.state();
        let mut config = s.config.clone();
        match on {
            true => config.perms.insert(perm),
            false => config.perms.remove(&perm),
        };
        self.save(&mut s, config)
    }

    pub fn view(&self) -> McpView {
        let s = self.state();
        McpView {
            on: s.config.on,
            port: s.config.port,
            redact: s.config.redact,
            perms: s.config.perms.iter().copied().collect(),
            error: s.error.as_deref().map(crate::i18n::localize),
        }
    }

    /// 最近的调用记录，新的在前；原因换成现在的语言
    pub fn log(&self) -> Vec<log::Entry> {
        let mut all = log::tail(&self.dir, LOG_SHOWN);
        for e in &mut all {
            e.note = crate::i18n::localize(&e.note);
        }
        all
    }

    pub fn clear_log(&self) -> Result<(), String> {
        log::clear(&self.dir).map_err(|e| trf!("清空日志失败：{e}", "Cannot clear the log: {e}"))
    }

    /// 写成了才换内存里的
    fn save(&self, s: &mut State, config: Config) -> Result<(), String> {
        config.save(&self.dir).map_err(|e| {
            trf!(
                "保存 MCP 设置失败：{e}",
                "Cannot save the MCP settings: {e}"
            )
        })?;
        s.config = config;
        Ok(())
    }
}

/// 一个请求用的现状：开关改了，下一个请求就按新的来
struct Live<'a> {
    engine: &'a Arc<Engine>,
    config: &'a Config,
    /// 调过工具的话，托盘该做什么
    called: RefCell<Option<Called>>,
}

impl rpc::Host for Live<'_> {
    fn tools(&self) -> Vec<Value> {
        tools::list(&self.config.perms)
    }

    fn closed(&self) -> Vec<&'static str> {
        let closed = Perm::ALL.iter().filter(|p| !self.config.perms.contains(p));
        closed.map(|p| p.title()).collect()
    }

    /// 做完记一条日志，不认识的工具也记
    fn call(&self, client: &str, name: &str, args: &Value) -> Option<tools::Outcome> {
        let start = Instant::now();
        let outcome = tools::call(self.engine, self.config, name, args);
        let (ok, note) = match &outcome {
            Some(o) => match &o.result {
                Ok(_) => (true, String::new()),
                Err(e) => (false, log::short(&hide_urls(e))),
            },
            None => (false, tr!("不认识的工具", "Unknown tool").to_string()),
        };
        let entry = log::Entry {
            time: crate::platform::now_local(),
            client: client.into(),
            tool: log::short(name),
            args: log::safe_args(args),
            ok,
            note: note.clone(),
            ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        };
        let mcp = &self.engine.mcp;
        let written = log::append(&mcp.dir, &entry);
        mcp.state().error = written.err().map(|e| {
            eprintln!("cantabox-gui: 写 MCP 日志失败: {e}");
            trf!("日志写不进去：{e}", "Cannot write the log: {e}")
        });
        let outcome = outcome?;
        // 只有敏感、高危组里改东西的调用发通知；权限没开、被拒绝的不发
        let tell = tools::find(name).filter(|t| {
            t.write && t.perm.group() != Group::Basic && self.config.perms.contains(&t.perm)
        });
        let notify = tell.map(|t| {
            let title = (t.title)();
            let body = match ok {
                true => trf!("已完成 · {client}", "Done · {client}"),
                false => note,
            };
            (trf!("MCP：{title}", "MCP: {title}"), hide_urls(&body))
        });
        *self.called.borrow_mut() = Some(Called {
            after: outcome.after,
            notify,
        });
        Some(outcome)
    }
}

/// 代理入口和隧道要用的端口不能占：内核绑不上端口不会报错
fn check_port(e: &Engine, port: u16) -> Result<(), String> {
    if port < 1024 {
        return Err(tr!(
            "端口要在 1024 到 65535 之间",
            "The port must be between 1024 and 65535"
        )
        .into());
    }
    let settings = e.settings();
    let tunnel = settings.tunnels.iter().any(|t| t.port == port);
    if tunnel || settings.ports().contains(&port) {
        return Err(trf!(
            "端口 {port} 已经用作代理端口或隧道端口",
            "Port {port} is already used as a proxy or tunnel port"
        ));
    }
    Ok(())
}

/// 只绑 127.0.0.1
fn listen(e: &Arc<Engine>, port: u16) -> Result<http::Server, String> {
    check_port(e, port)?;
    TcpListener::bind(("127.0.0.1", port))
        .and_then(|l| http::Server::start(l, Arc::downgrade(e)))
        .map_err(|e| {
            trf!(
                "监听 127.0.0.1:{port} 失败：{e}",
                "Cannot listen on 127.0.0.1:{port}: {e}"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults() {
        let d = tempfile::tempdir().unwrap();
        let c = Config::load(d.path());
        assert!(!c.on && c.redact && c.token.is_empty());
        assert_eq!(c.port, 9528);
        assert_eq!(c.perms, BTreeSet::from([Perm::Read]));
        // 读一下不写盘
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn broken_config_is_off() {
        let d = tempfile::tempdir().unwrap();
        for bad in [
            "{",
            r#"{"on":true,"perms":["read","root"]}"#,
            r#"{"on":"yes"}"#,
        ] {
            std::fs::write(d.path().join("mcp.json"), bad).unwrap();
            assert!(Config::load(d.path()) == Config::default(), "{bad}");
        }
    }

    #[test]
    fn config_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let c = Config {
            on: true,
            port: 19528,
            token: "t".into(),
            redact: false,
            perms: BTreeSet::from(Perm::ALL),
        };
        c.save(d.path()).unwrap();
        assert!(Config::load(d.path()) == c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(d.path().join("mcp.json")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }

    /// 记下来的原因按现在的语言给：英文界面下记的，换回中文看要翻过来
    #[test]
    fn logged_reasons_follow_the_language() {
        let d = tempfile::tempdir().unwrap();
        // 走一次就登记了这条模板
        let why = "x";
        let _ = trf!("探针失败：{why}", "probe failed: {why}");
        let entry = log::Entry {
            time: "2027-01-02 12:00:00".into(),
            client: "t".into(),
            tool: "get_status".into(),
            args: Value::Null,
            ok: false,
            note: "probe failed: x".into(),
            ms: 0,
        };
        log::append(d.path(), &entry).unwrap();
        assert_eq!(Mcp::new(d.path()).log()[0].note, "探针失败：x");
    }

    #[test]
    fn perms_are_grouped_and_named() {
        let of = |g| Perm::ALL.iter().filter(|p| p.group() == g).count();
        assert_eq!(
            (of(Group::Basic), of(Group::Sensitive), of(Group::Risky)),
            (4, 3, 5)
        );
        // 文件里存的编号，改名会让用户已经开的权限失效
        let ids = serde_json::to_string(&Perm::ALL).unwrap();
        assert_eq!(
            ids,
            r#"["read","diagnose","node","manage","logs","script","override","mode","tun","network","backup","update"]"#
        );
        for p in Perm::ALL {
            assert!(!p.title().is_empty() && !p.note().is_empty(), "{p:?}");
        }
    }

    use crate::engine::Engine;
    use crate::ipc::After;
    use crate::kernel::free_port;
    use crate::mcp::tools::tests::bare;
    use crate::store::{Store, Tunnel};
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// 别的测试正在起子进程时，子进程换成新程序之前还拿着我们的套接字（见 `kernel::free_port`），
    /// 所以“关了就连不上”“马上能再绑”要等一下才算数
    fn soon(what: &str, mut ok: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect(port: u16) -> std::io::Result<TcpStream> {
        TcpStream::connect(("127.0.0.1", port))
    }

    /// 发一段原始请求，收到对端关连接为止。返回状态码和整个应答
    fn send(port: u16, request: &str) -> (u16, String) {
        let mut c = connect(port).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        // 服务端可能没等发完就回了
        let _ = c.write_all(request.as_bytes());
        let mut got = Vec::new();
        let _ = c.read_to_end(&mut got);
        let got = String::from_utf8_lossy(&got).into_owned();
        let status = got.split(' ').nth(1).and_then(|s| s.parse().ok());
        (status.unwrap_or(0), got)
    }

    fn raw(method: &str, path: &str, headers: &[(&str, String)], body: &str) -> String {
        let mut text = format!("{method} {path} HTTP/1.1\r\n");
        for (name, value) in headers {
            text += &format!("{name}: {value}\r\n");
        }
        text + "\r\n" + body
    }

    /// 正常客户端带的头
    fn headers(port: u16, token: &str, body: &str) -> Vec<(&'static str, String)> {
        vec![
            ("Host", format!("127.0.0.1:{port}")),
            ("Authorization", format!("Bearer {token}")),
            ("Content-Length", body.len().to_string()),
            ("User-Agent", "agent/1".into()),
        ]
    }

    fn post(port: u16, token: &str, body: Value) -> (u16, Value) {
        let body = body.to_string();
        let request = raw("POST", "/mcp", &headers(port, token, &body), &body);
        let (status, got) = send(port, &request);
        let json = got.split_once("\r\n\r\n").map(|(_, b)| b);
        let json = json.and_then(|b| serde_json::from_str(b).ok());
        (status, json.unwrap_or(Value::Null))
    }

    fn call_body(name: &str, args: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": name, "arguments": args}})
    }

    fn token(e: &Engine) -> String {
        Config::load(e.mcp.dir()).token
    }

    /// 挑个空端口打开
    fn open(e: &Arc<Engine>) -> (u16, String) {
        let port = free_port();
        e.mcp.set_port(e, port).unwrap();
        e.mcp.set_on(e, true).unwrap();
        (port, token(e))
    }

    #[test]
    fn only_the_right_requests_get_in() {
        let (_d, _s, e) = bare();
        let (port, token) = open(&e);
        assert_eq!(token.len(), 64);
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();
        let good = || headers(port, &token, &body);
        let with = |name: &'static str, value: &str| {
            let mut h = good();
            match h.iter_mut().find(|(n, _)| *n == name) {
                Some(slot) => slot.1 = value.into(),
                None => h.push((name, value.into())),
            }
            h
        };
        let twice = |name: &'static str| {
            let mut h = good();
            let again = h.iter().find(|(n, _)| *n == name).unwrap().clone();
            h.push(again);
            h
        };
        let mut unsigned = good();
        unsigned.retain(|(n, _)| *n != "Authorization");
        let mut homeless = good();
        homeless.retain(|(n, _)| *n != "Host");
        let bearer = format!("Bearer {token}x");
        let host = format!("localhost:{port}");
        // (说明, 方法, 路径, 请求头, 应得的状态码)
        type Case<'a> = (&'a str, &'a str, &'a str, Vec<(&'a str, String)>, u16);
        let cases: Vec<Case> = vec![
            ("正常", "POST", "/mcp", good(), 200),
            ("localhost", "POST", "/mcp", with("Host", &host), 200),
            ("没令牌", "POST", "/mcp", unsigned.clone(), 401),
            (
                "令牌多一位",
                "POST",
                "/mcp",
                with("Authorization", &bearer),
                401,
            ),
            (
                "空令牌",
                "POST",
                "/mcp",
                with("Authorization", "Bearer "),
                401,
            ),
            (
                "不是 Bearer",
                "POST",
                "/mcp",
                with("Authorization", &token),
                401,
            ),
            ("根路径", "POST", "/", good(), 404),
            ("子路径", "POST", "/mcp/x", good(), 404),
            (
                "找 OAuth",
                "GET",
                "/.well-known/oauth-authorization-server",
                unsigned,
                404,
            ),
            ("GET", "GET", "/mcp", good(), 405),
            ("DELETE", "DELETE", "/mcp", good(), 405),
            (
                "别的主机名",
                "POST",
                "/mcp",
                with("Host", "evil.example"),
                403,
            ),
            (
                "主机名没端口",
                "POST",
                "/mcp",
                with("Host", "127.0.0.1"),
                403,
            ),
            ("没有 Host", "POST", "/mcp", homeless, 403),
            (
                "网页来源",
                "POST",
                "/mcp",
                with("Origin", "https://evil.example"),
                403,
            ),
            ("null 来源", "POST", "/mcp", with("Origin", "null"), 403),
            (
                "像本机的来源",
                "POST",
                "/mcp",
                with("Origin", "http://localhost.evil.example"),
                403,
            ),
            (
                "像回环的来源",
                "POST",
                "/mcp",
                with("Origin", "http://127.0.0.1.evil.example"),
                403,
            ),
            (
                "带用户名的来源",
                "POST",
                "/mcp",
                with("Origin", "http://localhost@evil.example"),
                403,
            ),
            (
                "本机网页",
                "POST",
                "/mcp",
                with("Origin", "http://localhost:6274"),
                200,
            ),
            (
                "IPv6 回环",
                "POST",
                "/mcp",
                with("Origin", "http://[::1]:80"),
                200,
            ),
            (
                "应用来源",
                "POST",
                "/mcp",
                with("Origin", "vscode-file://vscode-app"),
                200,
            ),
            (
                "分块",
                "POST",
                "/mcp",
                with("Transfer-Encoding", "chunked"),
                411,
            ),
            (
                "太大",
                "POST",
                "/mcp",
                with("Content-Length", "1048577"),
                413,
            ),
            ("两个长度", "POST", "/mcp", twice("Content-Length"), 400),
            ("两个令牌", "POST", "/mcp", twice("Authorization"), 400),
            ("两个 Host", "POST", "/mcp", twice("Host"), 400),
            (
                "长度不是数",
                "POST",
                "/mcp",
                with("Content-Length", "-1"),
                400,
            ),
        ];
        for (what, method, path, mut headers, wanted) in cases {
            if method != "POST" {
                headers.retain(|(n, _)| *n != "Content-Length");
            }
            let sent = if method == "POST" { &body } else { "" };
            let (status, got) = send(port, &raw(method, path, &headers, sent));
            assert_eq!(status, wanted, "{what}: {got}");
            assert!(got.contains("Connection: close\r\n"), "{what}");
            if wanted == 405 {
                assert!(got.contains("Allow: POST\r\n"), "{got}");
            }
            if wanted == 401 {
                assert!(got.contains("WWW-Authenticate: Bearer\r\n"), "{got}");
            }
        }
        assert_eq!(send(port, "HELLO\r\n\r\n").0, 400);
        // 通知：202，没有正文
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(post(port, &token, note), (202, Value::Null));
    }

    #[test]
    fn switch_opens_and_closes_the_port() {
        let (_d, _s, e) = bare();
        let port = free_port();
        e.mcp.set_port(&e, port).unwrap();
        assert!(connect(port).is_err(), "关着时不占端口");
        assert!(!e.mcp.view().on);
        for _ in 0..2 {
            soon("同一端口马上能再开", || {
                e.mcp.set_on(&e, true).is_ok()
            });
            e.mcp.set_on(&e, true).unwrap();
            let view = e.mcp.view();
            assert_eq!((view.on, view.port, view.error), (true, port, None));
            let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
            assert_eq!(post(port, &token(&e), ping).0, 200);
            e.mcp.set_on(&e, false).unwrap();
            soon("关了就连不上", || connect(port).is_err());
            assert!(!e.mcp.view().on);
        }
    }

    #[test]
    fn a_taken_port_is_told() {
        let (d, store, e) = bare();
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let taken = held.local_addr().unwrap().port();
        e.mcp.set_port(&e, taken).unwrap();
        assert!(e.mcp.set_on(&e, true).is_err());
        assert!(!e.mcp.view().on);

        let mut s = store.load_settings();
        s.http_port = free_port();
        s.socks_port = free_port();
        s.tunnels = vec![Tunnel {
            network: "tcp".into(),
            port: free_port(),
            target: "a.example:1".into(),
            proxy: String::new(),
        }];
        store.save_settings(&s).unwrap();
        for port in [
            80,
            1023,
            s.mixed_port,
            s.http_port,
            s.socks_port,
            s.tunnels[0].port,
        ] {
            assert!(e.mcp.set_port(&e, port).is_err(), "{port}");
            assert_eq!(e.mcp.view().port, taken, "{port}");
        }

        // 开着改到被占的端口：还是旧的在听
        let (port, token) = open(&e);
        assert!(e.mcp.set_port(&e, taken).is_err());
        assert_eq!((e.mcp.view().port, e.mcp.view().error), (port, None));
        let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        assert_eq!(post(port, &token, ping).0, 200);
        e.mcp.set_on(&e, false).unwrap();

        // 上次开着，这次起来端口被别人占了
        let mut config = Config::load(d.path());
        (config.on, config.port) = (true, taken);
        config.save(d.path()).unwrap();
        let (_other, e2) = engine_at(d.path());
        e2.mcp.start(&e2);
        let view = e2.mcp.view();
        assert!(view.on && view.error.is_some(), "{view:?}");
        // 占用的走了，再点一次就起来了
        drop(held);
        soon("点一次就起来", || e2.mcp.set_on(&e2, true).is_ok());
        assert_eq!(e2.mcp.view().error, None);
        assert!(connect(taken).is_ok());
    }

    /// 同一个数据目录上再起一个引擎（相当于托盘重启）
    fn engine_at(dir: &std::path::Path) -> (Store, Arc<Engine>) {
        use crate::engine::{ProxyCtl, ServiceCfg};
        let store = Store::new(dir.to_path_buf()).unwrap();
        let eng = Engine::with(
            store.clone(),
            Err(String::new()),
            Err(String::new()),
            ProxyCtl::fake(|_, _| Ok(())),
            ServiceCfg::noop(dir.join("no-service.sock")),
        );
        (store, eng)
    }

    #[test]
    fn changes_apply_to_the_running_server() {
        let (_d, _s, e) = bare();
        let (port, old) = open(&e);
        let status = || call_body("get_status", json!({}));
        assert_eq!(post(port, &old, status()).1["result"]["isError"], false);
        e.mcp.reset_token().unwrap();
        let new = token(&e);
        assert_ne!(new, old);
        assert_eq!(post(port, &old, status()).0, 401);
        assert_eq!(post(port, &new, status()).0, 200);

        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let tools = |v: &Value| v["result"]["tools"].as_array().unwrap().len();
        assert!(tools(&post(port, &new, list.clone()).1) > 0);
        e.mcp.set_perm(Perm::Read, false).unwrap();
        assert_eq!(tools(&post(port, &new, list.clone()).1), 0);
        assert_eq!(post(port, &new, status()).1["result"]["isError"], true);
        e.mcp.set_perm(Perm::Read, true).unwrap();
        assert_eq!(post(port, &new, status()).1["result"]["isError"], false);
        e.mcp.set_redact(false).unwrap();
        assert!(!e.mcp.view().redact);
        let got = post(port, &new, status()).1;
        let text = got["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"redaction\":false"), "{text}");
        assert_eq!(e.mcp.view().perms, [Perm::Read]);
    }

    #[test]
    fn every_call_is_logged_and_reported() {
        let (d, _s, e) = bare();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let got = seen.clone();
        e.mcp.on_called(Box::new(move |c: Called| {
            got.lock().unwrap().push((c.after, c.notify));
        }));
        e.mcp.set_perm(Perm::Mode, true).unwrap();
        e.mcp.set_perm(Perm::Manage, true).unwrap();
        let (port, token) = open(&e);
        for (name, args) in [
            ("set_mode", json!({"mode": "global"})),
            ("list_nodes", json!({})),
            ("set_tun", json!({"on": true})),
            ("set_mode", json!({"mode": "fast"})),
            (
                "add_subscription",
                json!({"name": "n", "url": "ftp://h.example/SECRET", "kind": "mihomo"}),
            ),
        ] {
            assert_eq!(post(port, &token, call_body(name, args)).0, 200);
        }
        // 不是调用工具的请求不算
        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        post(port, &token, list);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 5);
        assert_eq!(seen[0].0, After::Changed);
        let (title, body) = seen[0].1.as_ref().expect("高危组里改了东西");
        assert!(
            title.starts_with("MCP") && body.contains("agent/1"),
            "{title} {body}"
        );
        assert!(seen[1].1.is_none(), "只读的不发");
        assert!(seen[2].1.is_none(), "被拒绝的不发");
        let failed = seen[3].1.as_ref().expect("没做成也发");
        assert!(failed.1.contains("mode"), "{failed:?}");
        assert!(seen[4].1.is_none(), "功能组的不发");

        let mut entries = log::tail(d.path(), 10);
        entries.reverse();
        let tools: Vec<_> = entries.iter().map(|e| (e.tool.as_str(), e.ok)).collect();
        assert_eq!(
            tools,
            [
                ("set_mode", true),
                ("list_nodes", false),
                ("set_tun", false),
                ("set_mode", false),
                ("add_subscription", false),
            ]
        );
        assert!(
            entries
                .iter()
                .all(|e| e.client == "agent/1" && e.time.len() == 19)
        );
        assert!(!entries[2].note.is_empty());
        let text = std::fs::read_to_string(d.path().join("mcp-log.jsonl")).unwrap();
        assert!(!text.contains("SECRET") && !text.contains(&token), "{text}");
        drop(seen);

        // 日志写不进去：调用照常，界面上说一声
        std::fs::remove_file(d.path().join("mcp-log.jsonl")).unwrap();
        std::fs::create_dir(d.path().join("mcp-log.jsonl")).unwrap();
        let got = post(port, &token, call_body("get_status", json!({})));
        assert_eq!(got.1["result"]["isError"], false);
        assert!(e.mcp.view().error.is_some());
    }

    #[test]
    fn slow_clients_are_dropped() {
        let (_d, _s, e) = bare();
        let (port, token) = open(&e);
        let ping = || {
            post(
                port,
                &token,
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            )
            .0
        };

        let mut slow = connect(port).unwrap();
        slow.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let start = Instant::now();
        let mut closed = false;
        while !closed && start.elapsed() < Duration::from_secs(8) {
            let _ = slow.write_all(b"P");
            closed = match slow.read(&mut [0u8; 16]) {
                Ok(n) => n == 0,
                Err(e) => !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ),
            };
        }
        assert!(
            closed && start.elapsed() >= Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );

        let idle: Vec<_> = (0..http::MAX_CONNS)
            .map(|_| connect(port).unwrap())
            .collect();
        let mut extra = connect(port).unwrap();
        extra
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(extra.read(&mut [0u8; 16]).unwrap(), 0, "名额满了直接关");
        for c in &idle {
            let _ = c.shutdown(Shutdown::Both);
        }
        drop(idle);
        let start = Instant::now();
        while ping() != 200 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
