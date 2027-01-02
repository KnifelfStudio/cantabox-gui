//! MCP 的 HTTP 一层：只听 127.0.0.1，一条连接一个请求。
//!
//! 托盘进程 release 下 panic=abort：对任何输入只回错误或断开，不 `unwrap`、不下标取值、
//! 不用会 panic 的 `thread::spawn`。

use super::{Live, rpc};
use crate::engine::Engine;
use crate::ipc::After;
use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

/// 收完请求头和请求体的总时限：按总时限算，一个字节一个字节地喂也拖不长
const REQUEST_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
/// 应答写不动这么久就断开
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_CONNS: usize = 16;
const BODY_LIMIT: usize = 1 << 20;
const HEAD_LIMIT: usize = 16 << 10;

/// 在听的服务。丢掉它就停止监听，端口随即可再绑
pub struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// 线程里只拿着 `Weak`：引擎和服务互相拿着就放不掉了
    pub fn start(listener: TcpListener, engine: Weak<Engine>) -> io::Result<Server> {
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let port = addr.port();
        let thread = Builder::new().spawn(move || accept(listener, port, engine, flag))?;
        Ok(Server {
            addr,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // accept 是阻塞的：连一下叫醒它。连不上就不等了
        let woke = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1)).is_ok();
        if let Some(t) = self.thread.take()
            && woke
        {
            let _ = t.join();
        }
    }
}

fn accept(listener: TcpListener, port: u16, engine: Weak<Engine>, stop: Arc<AtomicBool>) {
    let active = Arc::new(AtomicUsize::new(0));
    for client in listener.incoming() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(client) = client else {
            // 描述符用完之类，歇一下免得空转
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNS {
            active.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let (engine, slot) = (engine.clone(), Slot(active.clone()));
        // 起不了线程就丢掉这条连接：闭包没跑也会被析构，名额跟着还回去
        let _ = Builder::new().spawn(move || {
            let _slot = slot;
            let _ = serve(client, port, &engine);
        });
    }
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct Head {
    method: String,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    auth: Option<String>,
    len: usize,
    rpc: rpc::Headers,
}

/// 只认得这些头，重复的一律拒绝。Err 是要回的状态码
fn parse_head(head: &[u8]) -> Result<Head, u16> {
    let text = std::str::from_utf8(head).map_err(|_| 400u16)?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(path), Some("HTTP/1.1" | "HTTP/1.0"), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return Err(400);
    };
    let mut out = Head {
        method: method.into(),
        path: path.into(),
        ..Default::default()
    };
    let mut len = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(400);
        }
        let value = value.trim_matches([' ', '\t']);
        let slot = match name.to_ascii_lowercase().as_str() {
            "transfer-encoding" => return Err(411),
            "content-length" => &mut len,
            "host" => &mut out.host,
            "origin" => &mut out.origin,
            "authorization" => &mut out.auth,
            "mcp-protocol-version" => &mut out.rpc.version,
            "mcp-method" => &mut out.rpc.method,
            "mcp-name" => &mut out.rpc.name,
            "user-agent" => &mut out.rpc.user_agent,
            _ => continue,
        };
        if slot.replace(value.into()).is_some() {
            return Err(400);
        }
    }
    if let Some(len) = len {
        if len.is_empty() || !len.bytes().all(|b| b.is_ascii_digit()) {
            return Err(400);
        }
        // 全是数字还解析失败只能是太大
        let n = len.parse().ok().filter(|n| *n <= BODY_LIMIT);
        out.len = n.ok_or(413u16)?;
    }
    Ok(out)
}

/// 浏览器里的网页带 `Origin`：只放本机的（调试工具）和应用自己的协议，挡 DNS 重绑定
fn local_origin(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !matches!(scheme, "http" | "https") {
        return true;
    }
    let host = match rest.strip_prefix("[::1]") {
        Some(port) => return port.is_empty() || port.starts_with(':'),
        None => rest.split_once(':').map_or(rest, |(host, _)| host),
    };
    // `localhost@evil.example` 这种带用户名的过不了下面的相等比较
    let port = rest.strip_prefix(host).unwrap_or_default();
    matches!(host, "localhost" | "127.0.0.1")
        && port
            .strip_prefix(':')
            .is_none_or(|p| p.bytes().all(|b| b.is_ascii_digit()))
}

/// 比较时间不随匹配长度变化
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// 在时限内读一段追加到 `buf`；超时、出错、对端关闭都返回 None
fn read_more(c: &mut TcpStream, buf: &mut Vec<u8>, deadline: Instant) -> Option<()> {
    let left = deadline.checked_duration_since(Instant::now())?;
    // 时长 0 会被 set_read_timeout 当错误拒掉，正好
    c.set_read_timeout(Some(left)).ok()?;
    let mut chunk = [0u8; 4096];
    let n = c.read(&mut chunk).ok().filter(|n| *n > 0)?;
    buf.extend_from_slice(chunk.get(..n)?);
    Some(())
}

fn respond(c: &mut TcpStream, status: u16, body: Option<&[u8]>) -> Option<()> {
    let reason = if status < 300 { "OK" } else { "Refused" };
    let extra = match status {
        401 => "WWW-Authenticate: Bearer\r\n",
        405 => "Allow: POST\r\n",
        _ => "",
    };
    let kind = match body {
        Some(_) => "Content-Type: application/json\r\n",
        None => "",
    };
    let body = body.unwrap_or_default();
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\n{extra}{kind}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    c.write_all(&out).ok()
}

/// 读完整个请求再判断：没读的东西留在缓冲里就关连接，对端收到的是复位、看不到状态码。
/// 返回值只用来提前退出
fn serve(mut client: TcpStream, port: u16, engine: &Weak<Engine>) -> Option<()> {
    client.set_write_timeout(Some(WRITE_TIMEOUT)).ok()?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut buf = Vec::new();
    let end = loop {
        read_more(&mut client, &mut buf, deadline)?;
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > HEAD_LIMIT {
            return None;
        }
    };
    if end > HEAD_LIMIT {
        return None;
    }
    let mut body = buf.split_off(end + 4);
    let head = match parse_head(buf.get(..end)?) {
        Ok(h) => h,
        Err(status) => return respond(&mut client, status, None),
    };
    while body.len() < head.len {
        read_more(&mut client, &mut body, deadline)?;
    }
    // 后面粘着的东西（第二个请求）丢掉
    body.truncate(head.len);
    let engine = engine.upgrade()?;
    let config = engine.mcp.state().config.clone();
    if !config.on {
        return None;
    }
    // 路径在令牌之前：客户端收到 401 会去找 `/.well-known/…`，那里要给 404
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let bearer = format!("Bearer {}", config.token);
    let refused = if head.path != "/mcp" {
        Some(404)
    } else if !head.host.as_ref().is_some_and(|h| hosts.contains(h))
        || !head.origin.as_deref().is_none_or(local_origin)
    {
        Some(403)
    } else if head.method != "POST" {
        Some(405)
    } else if config.token.is_empty() || !same(head.auth.as_deref().unwrap_or_default(), &bearer) {
        Some(401)
    } else {
        None
    };
    if let Some(status) = refused {
        return respond(&mut client, status, None);
    }
    let live = Live {
        engine: &engine,
        config: &config,
        called: RefCell::new(None),
    };
    let reply = rpc::answer(&head.rpc, &body, &live);
    // 同 `ipc::serve_conn`：退出要放在应答之后；写不出去也得退，收尾进程在等
    let mut called = live.called.into_inner();
    if reply.after != After::Quit
        && let Some(c) = called.take()
    {
        engine.mcp.called(c);
    }
    let text = reply.body.map(|b| b.to_string());
    let sent = respond(
        &mut client,
        reply.status,
        text.as_deref().map(str::as_bytes),
    );
    if let Some(c) = called {
        engine.mcp.called(c);
    }
    sent
}
