//! 控制接口过滤代理（4c 设计 §2）：TUN 服务在托盘给的端口上监听，只把放行清单里的请求转给内核。
//!
//! 为什么要它：内核的 `PUT /configs` 能直接收一份配置内容，拿到控制密钥的同用户程序可以绕过
//! 服务端的强制覆盖（主设计 §8）。内核只在服务自己挑的端口上、用服务自己生成的密钥听。
//!
//! 服务是 root 进程、release 下 panic=abort：这里对任何输入只返回错误或断开，
//! 不 `unwrap`、不下标取值、不用会 panic 的 `thread::spawn`。

use serde_json::json;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

const HEAD_LIMIT: usize = 16 << 10;
const BODY_LIMIT: usize = 64 << 10;
/// 收完请求头和请求体的总时限：按总时限算，一个字节一个字节地喂也拖不长
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 应答写不动这么久就断开：不读应答的客户端不能一直占着名额
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONNS: usize = 64;

/// 放行清单。返回要转发的请求体：有体的请求按解析结果重新序列化，内核读到的就是检查过的
fn allowed(method: &str, target: &str, body: &[u8]) -> Option<Vec<u8>> {
    if target.contains('#') {
        return None;
    }
    let (path, query) = target
        .split_once('?')
        .map_or((target, None), |(p, q)| (p, Some(q)));
    // 只有 GET 带查询串（日志级别、测速的地址与超时）
    if query.is_some() && method != "GET" {
        return None;
    }
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.first() != Some(&"") || !parts.iter().skip(1).all(|s| segment_ok(s)) {
        return None;
    }
    parts.remove(0);
    match (method, parts.as_slice()) {
        (
            "GET",
            [
                "version" | "configs" | "proxies" | "rules" | "connections" | "traffic" | "memory"
                | "logs",
            ]
            | ["providers", "rules" | "proxies"]
            | ["group" | "proxies", _, "delay"]
            | ["providers", "proxies", _, _, "healthcheck"],
        )
        | ("DELETE", ["connections", _])
        | ("PUT", ["providers", "rules" | "proxies", _]) => body.is_empty().then(Vec::new),
        ("PUT", ["proxies", _]) => only_field(body, "name", |_| true),
        ("PATCH", ["configs"]) => {
            only_field(body, "mode", |m| matches!(m, "rule" | "global" | "direct"))
        }
        _ => None,
    }
}

/// 请求体只能是 `{key: 字符串}`。mihomo 按不区分大小写匹配键名，多一个键都不放
fn only_field(body: &[u8], key: &str, ok: impl Fn(&str) -> bool) -> Option<Vec<u8>> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let m = v.as_object().filter(|m| m.len() == 1)?;
    let s = m.get(key)?.as_str().filter(|s| ok(s))?;
    serde_json::to_vec(&json!({ key: s })).ok()
}

/// 一段路径：非空、百分号写法合法、解码后不是 `.`、`..`
fn segment_ok(s: &str) -> bool {
    let mut decoded = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            decoded.push(b);
            continue;
        }
        let mut hex = || bytes.next().and_then(|c| (c as char).to_digit(16));
        let (Some(h), Some(l)) = (hex(), hex()) else {
            return false;
        };
        decoded.push((h * 16 + l) as u8);
    }
    !matches!(decoded.as_slice(), b"" | b"." | b"..")
}

#[derive(Debug)]
struct Head<'a> {
    method: &'a str,
    target: &'a str,
    auth: &'a str,
    len: usize,
}

/// 解析请求头（不含结尾空行）。Err 是要回的状态码。
/// 转发的请求全部重新拼，客户端的头不会到内核，这里只取用得着的两个
fn parse_head(head: &[u8]) -> Result<Head<'_>, u16> {
    let text = std::str::from_utf8(head).map_err(|_| 400u16)?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some("HTTP/1.1"), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return Err(400);
    };
    if method.is_empty() || !target.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(400);
    }
    let (mut auth, mut len) = (None, None);
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        // 折行头、名字里带空格的一律拒绝
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(400);
        }
        let value = value.trim_matches([' ', '\t']);
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(400);
        } else if name.eq_ignore_ascii_case("authorization") {
            if auth.replace(value).is_some() {
                return Err(400);
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            if len.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(400);
            }
            // 全是数字还解析失败只能是太大
            let n = value.parse().ok().filter(|n| *n <= BODY_LIMIT);
            len = Some(n.ok_or(413u16)?);
        }
    }
    Ok(Head {
        method,
        target,
        auth: auth.unwrap_or(""),
        len: len.unwrap_or(0),
    })
}

struct Rules {
    /// 客户端该带的 `Authorization`
    auth: String,
    upstream: u16,
    upstream_secret: String,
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

/// 回一个只有状态行的应答
fn refuse(c: &mut TcpStream, status: u16) {
    let _ = write!(
        c,
        "HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
}

/// 一条连接只处理一个请求。返回值只用来提前退出
fn serve(mut client: TcpStream, rules: &Rules) -> Option<()> {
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
        Err(status) => {
            refuse(&mut client, status);
            return None;
        }
    };
    if !same(head.auth, &rules.auth) {
        refuse(&mut client, 401);
        return None;
    }
    while body.len() < head.len {
        read_more(&mut client, &mut body, deadline)?;
    }
    // 后面粘着的东西（第二个请求）丢掉
    body.truncate(head.len);
    let Some(body) = allowed(head.method, head.target, &body) else {
        refuse(&mut client, 403);
        return None;
    };
    forward(client, rules, head.method, head.target, &body)
}

fn forward(
    mut client: TcpStream,
    rules: &Rules,
    method: &str,
    target: &str,
    body: &[u8],
) -> Option<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], rules.upstream));
    let Ok(mut up) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else {
        refuse(&mut client, 502);
        return None;
    };
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\n",
        rules.upstream, rules.upstream_secret
    );
    if !body.is_empty() {
        request += &format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
    }
    request += "Connection: close\r\n\r\n";
    let mut request = request.into_bytes();
    request.extend_from_slice(body);
    up.write_all(&request).ok()?;

    // 客户端走了就关上游：日志流可能很久没有下一行，光靠写失败发现不了
    client.set_read_timeout(None).ok()?;
    let (mut from_client, up_too) = (client.try_clone().ok()?, up.try_clone().ok()?);
    let watcher = Builder::new()
        .spawn(move || {
            let mut sink = [0u8; 512];
            while matches!(from_client.read(&mut sink), Ok(n) if n > 0) {}
            let _ = up_too.shutdown(Shutdown::Both);
        })
        .ok()?;
    let _ = io::copy(&mut up, &mut client);
    // 让看门线程的 read 返回
    let _ = client.shutdown(Shutdown::Both);
    let _ = watcher.join();
    Some(())
}

fn accept(listener: TcpListener, rules: Arc<Rules>, stop: Arc<AtomicBool>) {
    let active = Arc::new(AtomicUsize::new(0));
    for client in listener.incoming() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(client) = client else {
            // 句柄用完之类：别空转
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNS {
            active.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let (rules, count) = (rules.clone(), active.clone());
        let spawned = Builder::new().spawn(move || {
            serve(client, &rules);
            count.fetch_sub(1, Ordering::AcqRel);
        });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// 在跑的过滤代理。丢掉它就停止监听，端口随即可再绑；已经转发中的连接随内核退出而结束
pub struct Guard {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Guard {
    /// 在 `127.0.0.1:listen` 上只认 `secret`，放行的请求换成 `upstream_secret` 转给 `upstream`
    pub fn start(
        listen: u16,
        secret: &str,
        upstream: u16,
        upstream_secret: &str,
    ) -> io::Result<Guard> {
        let listener = TcpListener::bind(("127.0.0.1", listen))?;
        let addr = listener.local_addr()?;
        let rules = Arc::new(Rules {
            auth: format!("Bearer {secret}"),
            upstream,
            upstream_secret: upstream_secret.into(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = Builder::new().spawn(move || accept(listener, rules, flag))?;
        Ok(Guard {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    #[cfg(test)]
    fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // accept 是阻塞的：连一下叫醒它。连不上就不等了，免得卡住停止请求
        let woke = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1)).is_ok();
        if let Some(t) = self.thread.take()
            && woke
        {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn allowed_cases() {
        let ok: &[(&str, &str, &str, &str)] = &[
            ("GET", "/version", "", ""),
            ("GET", "/configs", "", ""),
            ("GET", "/proxies", "", ""),
            ("GET", "/rules", "", ""),
            ("GET", "/providers/rules", "", ""),
            ("GET", "/connections", "", ""),
            ("GET", "/traffic", "", ""),
            ("GET", "/memory", "", ""),
            ("GET", "/logs?level=debug", "", ""),
            (
                "GET",
                "/group/%E9%A6%99%E6%B8%AF%2F%E7%BB%84/delay?url=http%3A%2F%2Fx&timeout=5000",
                "",
                "",
            ),
            // 单节点测速；节点集里的节点只能走 healthcheck（7a 设计 §1.5、§1.6）
            (
                "GET",
                "/proxies/%E6%B8%AF%2F1/delay?url=x&timeout=1",
                "",
                "",
            ),
            ("GET", "/providers/proxies", "", ""),
            ("GET", "/providers/proxies/s/n/healthcheck?url=x", "", ""),
            ("PUT", "/providers/proxies/s", "", ""),
            ("PUT", "/providers/rules/s", "", ""),
            ("DELETE", "/connections/6f1a-22", "", ""),
            (
                "PUT",
                "/proxies/PROXY",
                r#"{ "name" : "a" }"#,
                r#"{"name":"a"}"#,
            ),
            (
                "PATCH",
                "/configs",
                r#"{"mode":"rule"}"#,
                r#"{"mode":"rule"}"#,
            ),
            (
                "PATCH",
                "/configs",
                r#"{"mode":"global"}"#,
                r#"{"mode":"global"}"#,
            ),
            // 重复键以最后一个为准；转发的是重新序列化的结果，内核读到的和检查的一致
            (
                "PATCH",
                "/configs",
                r#"{"mode":"x","mode":"direct"}"#,
                r#"{"mode":"direct"}"#,
            ),
        ];
        for (method, target, body, want) in ok {
            assert_eq!(
                allowed(method, target, body.as_bytes()).as_deref(),
                Some(want.as_bytes()),
                "{method} {target} {body}"
            );
        }
        let deny: &[(&str, &str, &str)] = &[
            // 能换掉整份配置、重启、换内核的接口
            ("PUT", "/configs", r#"{"payload":"tun: {}"}"#),
            ("PUT", "/configs?force=true", r#"{"path":"/x"}"#),
            ("POST", "/restart", ""),
            ("POST", "/upgrade", ""),
            ("GET", "/debug/pprof", ""),
            ("PUT", "/memory", ""),
            ("GET", "/memory/x", ""),
            ("DELETE", "/configs", ""),
            ("DELETE", "/connections", ""),
            // PATCH 只许改 mode；Go 按不区分大小写匹配键名，多一个键都不行
            (
                "PATCH",
                "/configs",
                r#"{"mode":"rule","tun":{"enable":false}}"#,
            ),
            ("PATCH", "/configs", r#"{"Tun":{"enable":true}}"#),
            ("PATCH", "/configs", r#"{"Mode":"rule"}"#),
            ("PATCH", "/configs", r#"{"mode":"Script"}"#),
            ("PATCH", "/configs", r#"{"mode":1}"#),
            ("PATCH", "/configs", "[]"),
            ("PATCH", "/configs", ""),
            ("PUT", "/proxies/P", r#"{"name":1}"#),
            ("PUT", "/proxies/P", r#"{"name":"a","x":1}"#),
            ("PUT", "/proxies/P", "{"),
            ("PUT", "/proxies", r#"{"name":"a"}"#),
            // 更新节点集、规则集不带任何参数，别的写法都不认
            ("PUT", "/providers/proxies/s", "{}"),
            ("PUT", "/providers/rules/s?x=1", ""),
            ("PUT", "/providers/proxies", ""),
            ("PUT", "/providers/other/s", ""),
            ("PUT", "/providers/proxies/s/n", ""),
            ("GET", "/providers/proxies/s", ""),
            ("GET", "/providers/proxies/s/healthcheck", ""),
            ("GET", "/providers/rules/s/n/healthcheck", ""),
            ("GET", "/proxies/P/delay", "x"),
            // 路径花样
            ("GET", "//configs", ""),
            ("GET", "/configs/", ""),
            ("GET", "configs", ""),
            ("GET", "/proxies/P", ""),
            ("PUT", "/proxies/..", r#"{"name":"a"}"#),
            ("PUT", "/proxies/%2e%2E", r#"{"name":"a"}"#),
            ("PUT", "/proxies/%zz", r#"{"name":"a"}"#),
            ("PUT", "/proxies/a/b", r#"{"name":"a"}"#),
            ("GET", "/version#x", ""),
            ("get", "/version", ""),
            // 只有 GET 带查询串；GET、DELETE 不带请求体
            ("DELETE", "/connections/a?x=1", ""),
            ("GET", "/version", "{}"),
            ("DELETE", "/connections/a", "{}"),
        ];
        for (method, target, body) in deny {
            assert_eq!(
                allowed(method, target, body.as_bytes()),
                None,
                "{method} {target} {body}"
            );
        }
    }

    #[test]
    fn parse_head_cases() {
        let h = parse_head(
            b"PUT /proxies/P HTTP/1.1\r\nHost: x\r\nauthorization:  Bearer k \r\nContent-Length: 12",
        )
        .unwrap();
        assert_eq!(
            (h.method, h.target, h.auth, h.len),
            ("PUT", "/proxies/P", "Bearer k", 12)
        );
        let h = parse_head(b"GET /version HTTP/1.1").unwrap();
        assert_eq!((h.auth, h.len), ("", 0));
        for (head, status) in [
            (&b""[..], 400),
            (b"GET /version", 400),
            (b"GET /version HTTP/1.0", 400),
            (b"GET /version HTTP/1.1 x", 400),
            (b"GET  /version HTTP/1.1", 400),
            (b"GET /ver\tsion HTTP/1.1", 400),
            (b"GET /\xff HTTP/1.1", 400),
            (b"GET /version HTTP/1.1\r\nTransfer-Encoding: chunked", 400),
            (b"GET /version HTTP/1.1\r\n folded", 400),
            (b"GET /version HTTP/1.1\r\nHost : x", 400),
            (
                b"GET /version HTTP/1.1\r\nAuthorization: a\r\nAuthorization: b",
                400,
            ),
            (
                b"GET /version HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1",
                400,
            ),
            (b"GET /version HTTP/1.1\r\nContent-Length: -1", 400),
            (b"GET /version HTTP/1.1\r\nContent-Length: +1", 400),
            (b"GET /version HTTP/1.1\r\nContent-Length: ", 400),
            (b"GET /version HTTP/1.1\r\nContent-Length: 65537", 413),
            (
                b"GET /version HTTP/1.1\r\nContent-Length: 99999999999999999999999",
                413,
            ),
        ] {
            assert_eq!(
                parse_head(head).err(),
                Some(status),
                "{:?}",
                String::from_utf8_lossy(head)
            );
        }
        assert_eq!(
            parse_head(b"GET /v HTTP/1.1\r\nContent-Length: 65536")
                .unwrap()
                .len,
            65536
        );
    }

    /// 假内核：收下完整请求发给测试，回一个固定应答。`hold` 时不回、等对端关连接后报一声
    fn upstream(hold: bool) -> (u16, mpsc::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let (mut got, mut chunk) = (Vec::new(), [0u8; 4096]);
                loop {
                    let n = c.read(&mut chunk).unwrap_or(0);
                    got.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&got).into_owned();
                    let done = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .map_or(0, |v| v.parse().unwrap());
                        body.len() >= len
                    });
                    if n == 0 || done {
                        break;
                    }
                }
                tx.send(String::from_utf8_lossy(&got).into_owned()).unwrap();
                if hold {
                    let n = c.read(&mut chunk).unwrap_or(0);
                    tx.send(format!("closed {n}")).unwrap();
                } else {
                    let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                }
            }
        });
        (port, rx)
    }

    /// 发原样字节，读到对端关闭为止
    fn roundtrip(port: u16, request: &[u8]) -> String {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // 超长请求时代理可能写到一半就断开
        let _ = c.write_all(request);
        let mut out = Vec::new();
        let _ = c.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    fn guard(upstream: u16) -> (Guard, u16) {
        let g = Guard::start(0, "out", upstream, "in").unwrap();
        let port = g.port();
        (g, port)
    }

    #[test]
    fn guard_forwards_and_filters() {
        let (up, rx) = upstream(false);
        let (g, port) = guard(up);
        let got = || rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // 放行：请求重新拼过，密钥换成内核的，客户端的头一个不带；第二个请求不处理
        let reply = roundtrip(
            port,
            b"PATCH /configs HTTP/1.1\r\nHost: evil\r\nAuthorization: Bearer out\r\nX-Extra: 1\r\nContent-Length: 17\r\n\r\n{ \"mode\":\"rule\" }POST /restart HTTP/1.1\r\n\r\n",
        );
        assert!(
            reply.starts_with("HTTP/1.1 200") && reply.ends_with("ok"),
            "{reply}"
        );
        assert_eq!(
            got(),
            format!(
                "PATCH /configs HTTP/1.1\r\nHost: 127.0.0.1:{up}\r\nAuthorization: Bearer in\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{{\"mode\":\"rule\"}}"
            )
        );

        // 体分两次到也要收全
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.write_all(
            b"PUT /proxies/P HTTP/1.1\r\nAuthorization: Bearer out\r\nContent-Length: 12\r\n\r\n{\"name\":",
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        c.write_all(b"\"a\"}").unwrap();
        assert!(got().ends_with("\r\n\r\n{\"name\":\"a\"}"));
        drop(c);

        for (request, status) in [
            (&b"GET /version HTTP/1.1\r\n\r\n"[..], "401"),
            (
                b"GET /version HTTP/1.1\r\nAuthorization: Bearer in\r\n\r\n",
                "401",
            ),
            (
                b"PUT /configs HTTP/1.1\r\nAuthorization: Bearer out\r\n\r\n",
                "403",
            ),
            (b"GET /version HTTP/1.0\r\n\r\n", "400"),
        ] {
            let reply = roundtrip(port, request);
            assert!(reply.starts_with(&format!("HTTP/1.1 {status}")), "{reply}");
        }
        // 请求头超过 16 KiB：直接断开
        let long = format!(
            "GET /version HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(20 << 10)
        );
        assert!(!roundtrip(port, long.as_bytes()).starts_with("HTTP/1.1 200"));
        assert!(rx.try_recv().is_err(), "被拒的请求不能到内核");

        // 停掉后端口就能再绑。给一点余量：并行的别的测试起子进程时，子进程在 exec 之前持有监听套接字的副本，
        // 那几十微秒里端口还占着（实测过）
        drop(g);
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while let Err(e) = TcpListener::bind(("127.0.0.1", port)) {
            assert!(std::time::Instant::now() < deadline, "端口没有释放: {e}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 日志流可能很久没有下一行：客户端断开时要关上游，不能等内核先说话
    #[test]
    fn guard_closes_upstream_when_the_client_leaves() {
        let (up, rx) = upstream(true);
        let (_g, port) = guard(up);
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.write_all(b"GET /logs HTTP/1.1\r\nAuthorization: Bearer out\r\n\r\n")
            .unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(c);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "closed 0");
    }

    /// 端口被占时要报错，不能悄悄起不来
    #[test]
    fn guard_reports_a_busy_port() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(Guard::start(port, "s", 1, "u").is_err());
    }
}
