//! 网速测试：经本地混合端口向测速接口下载、上传，量能跑多快。和平时的应用走同一套规则

use super::{probe, traffic};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Cloudflare 的测速接口：`/__down?bytes=N` 回 N 字节，`/__up` 收下请求体
pub const BASE: &str = "https://speed.cloudflare.com";

/// 一个方向测多久、最多多少。到哪个先停
#[derive(Clone, Copy)]
pub struct Limits {
    pub time: Duration,
    pub bytes: u64,
    /// 同时几个连接：一个连接在延迟高的线路上跑不满
    pub streams: usize,
    /// 下载一个请求要多少
    pub down_chunk: u64,
    /// 上传头一块多大；一块不到一秒就传完的，下一块翻倍，最大 `up_max`
    pub up_start: usize,
    pub up_max: usize,
}

pub const LIMITS: Limits = Limits {
    time: Duration::from_secs(10),
    bytes: 1_000_000_000,
    streams: 4,
    down_chunk: 25_000_000,
    up_start: 64 << 10,
    up_max: 4 << 20,
};

/// 一个节点测多久、最多多少。节点多时挨个测，比测试页短
pub const NODE_LIMITS: Limits = Limits {
    time: Duration::from_secs(5),
    bytes: 100_000_000,
    ..LIMITS
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Dir {
    Down,
    Up,
}

/// 到现在过去了多少字节
struct Tally {
    bytes: u64,
    /// 从什么时候算起、算到什么时候
    since: Option<Instant>,
    last: Instant,
}

impl Tally {
    fn add(&mut self, n: usize) {
        self.last = Instant::now();
        self.since.get_or_insert(self.last);
        self.bytes += n as u64;
    }

    /// 字节每秒。一个字节都没过去就没有
    fn rate(&self) -> Option<u64> {
        let took = self.last.duration_since(self.since?);
        let took = took.max(Duration::from_millis(1)).as_secs_f64();
        (self.bytes > 0).then(|| (self.bytes as f64 / took) as u64)
    }
}

struct Run<'a> {
    agent: ureq::Agent,
    limits: Limits,
    deadline: Instant,
    cancel: &'a AtomicBool,
    tally: Mutex<Tally>,
}

impl Run<'_> {
    fn tally(&self) -> MutexGuard<'_, Tally> {
        self.tally
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 还能测多久；到点、够数、取消了是 None
    fn left(&self) -> Option<Duration> {
        let full = self.tally().bytes >= self.limits.bytes;
        let left = self.deadline.saturating_duration_since(Instant::now());
        (!full && !self.cancel.load(Relaxed) && !left.is_zero()).then_some(left)
    }

    fn download(&self, url: &str) {
        let mut buf = vec![0; 64 << 10];
        while let Some(left) = self.left() {
            let request = self.agent.get(url).config().timeout_global(Some(left));
            let Ok(mut resp) = request.build().call() else {
                return;
            };
            if !resp.status().is_success() {
                return;
            }
            let mut body = resp.body_mut().as_reader();
            while self.left().is_some() {
                match body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => self.tally().add(n),
                    Err(_) => return,
                }
            }
        }
    }

    /// 服务端应答了一块才算一块：写进本机缓冲区的不等于传出去了
    fn upload(&self, url: &str, zeros: &[u8]) {
        let mut size = self.limits.up_start;
        while let Some(left) = self.left() {
            let sent = Instant::now();
            let request = self.agent.post(url).config().timeout_global(Some(left));
            let request = request.build().content_type("application/octet-stream");
            let Ok(resp) = request.send(&zeros[..size]) else {
                return;
            };
            if !resp.status().is_success() {
                return;
            }
            // 读完应答连接才能接着用
            let _ = resp.into_body().read_to_vec();
            self.tally().add(size);
            if sent.elapsed() < Duration::from_secs(1) {
                size = (size * 2).min(self.limits.up_max);
            }
        }
    }
}

/// 测一个方向，返回字节每秒；取消了、或一个字节都没过去是 None。过程中约每 100 毫秒报一次
pub fn measure(
    port: u16,
    base: &str,
    dir: Dir,
    limits: Limits,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Option<u64> {
    let start = Instant::now();
    let run = Run {
        agent: probe::agent(port, limits.time, 0)?,
        limits,
        deadline: start + limits.time,
        cancel,
        tally: Mutex::new(Tally {
            bytes: 0,
            // 下载从收到第一个字节起算；上传只有整块的应答，从发起时算
            since: (dir == Dir::Up).then_some(start),
            last: start,
        }),
    };
    let url = match dir {
        Dir::Down => format!("{base}/__down?bytes={}", limits.down_chunk),
        Dir::Up => format!("{base}/__up"),
    };
    let zeros = vec![0; if dir == Dir::Up { limits.up_max } else { 0 }];
    let (run, url, zeros) = (&run, url.as_str(), zeros.as_slice());
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..limits.streams)
            .map(|_| {
                s.spawn(move || match dir {
                    Dir::Down => run.download(url),
                    Dir::Up => run.upload(url, zeros),
                })
            })
            .collect();
        while !workers.iter().all(|w| w.is_finished()) {
            std::thread::sleep(Duration::from_millis(100));
            let rate = run.tally().rate();
            rate.into_iter().for_each(&mut *progress);
        }
    });
    let rate = run.tally().rate();
    rate.filter(|_| !cancel.load(Relaxed))
}

/// `12.3 MB/s · 103 Mbps`：前一个和流量页一个单位，后一个是带宽常用的
pub fn speed_text(rate: u64) -> String {
    let (value, unit) = traffic::speed(rate);
    let bits = rate as f64 * 8. / 1e6;
    let digits = if bits < 10. { 1 } else { 0 };
    format!("{value} {unit} · {bits:.digits$} Mbps")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    /// 假代理兼假测速接口，认 CONNECT 隧道和直接转发。下载回 `bytes=` 那么多字节；上传记下收到多少
    fn serve(status: u16) -> (u16, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let got = Arc::new(AtomicU64::new(0));
        let count = got.clone();
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                let count = count.clone();
                std::thread::spawn(move || talk(c, status, &count));
            }
        });
        (port, got)
    }

    fn talk(mut c: TcpStream, status: u16, got: &AtomicU64) -> Option<()> {
        let mut r = BufReader::new(c.try_clone().ok()?);
        loop {
            let mut head = Vec::new();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).ok()? == 0 {
                    return None;
                }
                if line == "\r\n" {
                    break;
                }
                head.push(line.to_ascii_lowercase());
            }
            if head[0].starts_with("connect ") {
                c.write_all(b"HTTP/1.1 200 OK\r\n\r\n").ok()?;
                continue;
            }
            let sent = head.iter().find_map(|l| l.strip_prefix("content-length:"));
            if let Some(n) = sent.and_then(|n| n.trim().parse::<u64>().ok()) {
                let read = std::io::copy(&mut (&mut r).take(n), &mut std::io::sink()).ok()?;
                got.fetch_add(read, Relaxed);
            }
            let asked = head[0].split_once("bytes=").map(|(_, rest)| rest);
            let n: u64 = asked
                .and_then(|a| a.split(' ').next()?.parse().ok())
                .unwrap_or(0);
            write!(c, "HTTP/1.1 {status} x\r\nContent-Length: {n}\r\n\r\n").ok()?;
            std::io::copy(&mut std::io::repeat(0).take(n), &mut c).ok()?;
        }
    }

    const SMALL: Limits = Limits {
        time: Duration::from_secs(5),
        bytes: 300_000,
        streams: 2,
        down_chunk: 100_000,
        up_start: 20_000,
        up_max: 80_000,
    };

    fn run(port: u16, dir: Dir, limits: Limits, cancel: &AtomicBool) -> (Option<u64>, Duration) {
        let start = Instant::now();
        let rate = measure(port, "http://speed.test", dir, limits, cancel, &mut |_| ());
        (rate, start.elapsed())
    }

    #[test]
    fn both_directions_stop_at_the_byte_cap() {
        let (port, got) = serve(200);
        for dir in [Dir::Down, Dir::Up] {
            let (rate, took) = run(port, dir, SMALL, &AtomicBool::new(false));
            assert!(rate.is_some_and(|r| r > 0), "{dir:?} {rate:?}");
            assert!(took < SMALL.time, "{dir:?} {took:?}");
        }
        // 上传的字节真的到了对面
        assert!(got.load(Relaxed) >= SMALL.bytes);
    }

    #[test]
    fn stops_at_the_time_cap() {
        let (port, _) = serve(200);
        let limits = Limits {
            time: Duration::from_millis(300),
            bytes: u64::MAX,
            ..SMALL
        };
        for dir in [Dir::Down, Dir::Up] {
            let (rate, took) = run(port, dir, limits, &AtomicBool::new(false));
            assert!(rate.is_some(), "{dir:?}");
            assert!(took >= limits.time, "{dir:?} {took:?}");
            assert!(
                took < limits.time + Duration::from_secs(2),
                "{dir:?} {took:?}"
            );
        }
    }

    #[test]
    fn cancelled_or_refused_gives_no_number() {
        let (port, _) = serve(200);
        let cancel = AtomicBool::new(true);
        assert_eq!(run(port, Dir::Down, SMALL, &cancel).0, None);
        let (refuses, _) = serve(403);
        for dir in [Dir::Down, Dir::Up] {
            let (rate, took) = run(refuses, dir, SMALL, &AtomicBool::new(false));
            assert_eq!(rate, None, "{dir:?}");
            assert!(took < SMALL.time);
        }
    }

    #[test]
    fn speed_text_shows_bytes_and_bits() {
        for (rate, text) in [
            (0, "0 B/s · 0.0 Mbps"),
            (1 << 20, "1.0 MB/s · 8.4 Mbps"),
            (12_897_485, "12.3 MB/s · 103 Mbps"),
        ] {
            assert_eq!(speed_text(rate), text);
        }
    }
}
