//! 开着才读内核的一条行流（托盘网速、首页的内核内存）：没人看的时候一个连接都不留（7d 设计 §4）。

use std::io::BufRead;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

/// 断了之后隔多久再接。内核重启、换订阅、换到服务里都要一两秒
const RETRY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });

#[derive(Default)]
pub struct Follow {
    on: bool,
    /// 开关一次加一，旧线程读到下一行就退出（内核每秒一行）
    now: Arc<AtomicU64>,
}

/// 某一次打开的凭据。关掉时可能还有结果在去界面线程的路上，到了那边再看一眼，免得把旧数字写回去
#[derive(Clone)]
pub struct Turn {
    id: u64,
    now: Arc<AtomicU64>,
}

impl Turn {
    pub fn valid(&self) -> bool {
        self.now.load(Relaxed) == self.id
    }
}

impl Follow {
    /// 和现在一样就什么都不做。`open` 每次重连都调，去拿当时的内核；`show` 收到 None 表示断了、旧数字不能再显示。
    /// 线程没人等：进程退出时跟着没，不拖慢退出清理
    pub fn set<R: BufRead>(
        &mut self,
        on: bool,
        open: impl Fn() -> Option<R> + Send + 'static,
        show: impl Fn(&Turn, Option<String>) + Send + 'static,
    ) {
        if on == self.on {
            return;
        }
        self.on = on;
        let turn = Turn {
            id: self.now.fetch_add(1, Relaxed) + 1,
            now: self.now.clone(),
        };
        if !on {
            return;
        }
        std::thread::spawn(move || {
            while turn.valid() {
                for line in open()
                    .into_iter()
                    .flat_map(|r| r.lines().map_while(Result::ok))
                {
                    if !turn.valid() {
                        return;
                    }
                    show(&turn, Some(line));
                }
                show(&turn, None);
                std::thread::sleep(RETRY);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Mutex, mpsc};

    /// 假内核：每 10 毫秒写一行。`open` 是现在连着的数目，`all` 是一共连过几次，`cut` 掐断现在这条
    #[derive(Clone, Default)]
    struct Fake {
        open: Arc<AtomicUsize>,
        all: Arc<AtomicUsize>,
        cut: Arc<AtomicBool>,
    }

    fn fake() -> (Fake, u16) {
        let (f, l) = (Fake::default(), TcpListener::bind("127.0.0.1:0").unwrap());
        let (me, port) = (f.clone(), l.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let f = me.clone();
                f.open.fetch_add(1, Relaxed);
                f.all.fetch_add(1, Relaxed);
                std::thread::spawn(move || {
                    while !f.cut.swap(false, Relaxed) && c.write_all(b"x\n").is_ok() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    f.open.fetch_sub(1, Relaxed);
                });
            }
        });
        (f, port)
    }

    fn eventually(what: &str, ok: impl Fn() -> bool) {
        let done = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            ok()
        });
        assert!(done, "{what}");
    }

    #[test]
    fn follows_only_while_on() {
        let (f, port) = fake();
        let (tx, rx) = mpsc::channel();
        let last: Arc<Mutex<Option<Turn>>> = Default::default();
        let mut follow = Follow::default();
        let mut set = |on| {
            let (tx, last) = (tx.clone(), last.clone());
            follow.set(
                on,
                move || {
                    TcpStream::connect(("127.0.0.1", port))
                        .ok()
                        .map(BufReader::new)
                },
                move |turn, line| {
                    *last.lock().unwrap() = Some(turn.clone());
                    let _ = tx.send(line);
                },
            );
        };
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let open = || f.open.load(Relaxed);

        set(false);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(f.all.load(Relaxed), 0, "没开过就不能连");

        set(true);
        set(true); // 每次刷新都会调一遍
        assert_eq!(next().as_deref(), Some("x"));
        assert_eq!(next().as_deref(), Some("x"));
        assert_eq!((open(), f.all.load(Relaxed)), (1, 1));

        // 断了：先说没有了，再自己接上
        f.cut.store(true, Relaxed);
        eventually("没说断了", || next().is_none());
        eventually("没接上", || next().is_some());
        assert_eq!(f.all.load(Relaxed), 2);

        set(false);
        eventually("关掉后连接还在", || open() == 0);
        assert!(!last.lock().unwrap().as_ref().unwrap().valid());
        while rx.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(200));
        assert!(rx.try_recv().is_err(), "关掉后还在给");

        // 关了马上又开：旧线程不能跟着活过来
        for on in [true, false, true, false, true] {
            set(on);
        }
        eventually("没接上", || open() == 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(open(), 1);
        assert!(last.lock().unwrap().as_ref().unwrap().valid());
    }
}
