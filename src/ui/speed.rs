//! 节点的下载测速：经内核的测速入口向测速接口下载，量能跑多快。走哪个节点由内核里的测速组定

use super::probe;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Cloudflare 的测速接口：`/__down?bytes=N` 回 N 字节
pub const BASE: &str = "https://speed.cloudflare.com";

/// 一个节点测多久、最多多少。到哪个先停
#[derive(Clone, Copy)]
pub struct Limits {
    pub time: Duration,
    pub bytes: u64,
    /// 同时几个连接：一个连接在延迟高的线路上跑不满
    pub streams: usize,
    /// 一个请求要多少
    pub down_chunk: u64,
}

pub const LIMITS: Limits = Limits {
    time: Duration::from_secs(5),
    bytes: 100_000_000,
    streams: 4,
    down_chunk: 25_000_000,
};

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
}

/// 返回字节每秒；取消了、或一个字节都没过去是 None。过程中约每 100 毫秒报一次
pub fn measure(
    port: u16,
    base: &str,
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
        // 从收到第一个字节起算
        tally: Mutex::new(Tally {
            bytes: 0,
            since: None,
            last: start,
        }),
    };
    let url = format!("{base}/__down?bytes={}", limits.down_chunk);
    let (run, url) = (&run, url.as_str());
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..limits.streams)
            .map(|_| s.spawn(move || run.download(url)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// 假代理兼假测速接口，认 CONNECT 隧道和直接转发，回 `bytes=` 那么多字节
    fn serve(status: u16) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                std::thread::spawn(move || talk(c, status));
            }
        });
        port
    }

    fn talk(mut c: TcpStream, status: u16) -> Option<()> {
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
    };

    fn run(port: u16, limits: Limits, cancel: &AtomicBool) -> (Option<u64>, Duration) {
        let start = Instant::now();
        let rate = measure(port, "http://speed.test", limits, cancel, &mut |_| ());
        (rate, start.elapsed())
    }

    #[test]
    fn stops_at_the_byte_cap() {
        let (rate, took) = run(serve(200), SMALL, &AtomicBool::new(false));
        assert!(rate.is_some_and(|r| r > 0), "{rate:?}");
        assert!(took < SMALL.time, "{took:?}");
    }

    #[test]
    fn stops_at_the_time_cap() {
        let limits = Limits {
            time: Duration::from_millis(300),
            bytes: u64::MAX,
            ..SMALL
        };
        let (rate, took) = run(serve(200), limits, &AtomicBool::new(false));
        assert!(rate.is_some());
        assert!(took >= limits.time, "{took:?}");
        assert!(took < limits.time + Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn cancelled_or_refused_gives_no_number() {
        let cancel = AtomicBool::new(true);
        assert_eq!(run(serve(200), SMALL, &cancel).0, None);
        let (rate, took) = run(serve(403), SMALL, &AtomicBool::new(false));
        assert_eq!(rate, None);
        assert!(took < SMALL.time);
    }
}
