//! 测试页的请求（5d 设计 §2–§4）：窗口进程直接经本地混合端口发，和平时的应用走同一套规则。
//! 域名原样交给代理解析（ureq 走 HTTP 代理时的缺省），域名规则才能命中。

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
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
}
