//! 패키지를 설치할 때만 켜는 중계기. 정해 둔 패키지 저장소로 가는 암호화 접속만 이어 준다.
use crate::util::{one_line, Ctx, Res};
use std::collections::BTreeSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};

const MAX_HEAD: usize = 8 << 10;
const MAX_CONNECTIONS: usize = 128;
/// 한 번의 설치에서 주고받을 수 있는 양.
const MAX_BYTES: u64 = 4 << 30;
/// 양쪽 모두 이만큼 조용하면 끊는다.
const QUIET: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_millis(500);

struct State {
    hosts: &'static [&'static str],
    stop: AtomicBool,
    open: AtomicUsize,
    bytes: AtomicU64,
    refused: Mutex<BTreeSet<String>>,
}

pub struct Proxy {
    pub port: u16,
    state: Arc<State>,
}

impl Proxy {
    pub fn start(hosts: &'static [&'static str]) -> Res<Self> {
        let l = TcpListener::bind("127.0.0.1:0").ctx("설치용 중계기")?;
        l.set_nonblocking(true).ctx("설치용 중계기")?;
        let port = l.local_addr().ctx("설치용 중계기")?.port();
        let state = Arc::new(State { hosts, stop: AtomicBool::new(false), open: AtomicUsize::new(0), bytes: AtomicU64::new(0), refused: Mutex::default() });
        let s = state.clone();
        spawn(move || {
            while !s.stop.load(Ordering::Relaxed) {
                let Ok((c, _)) = l.accept() else {
                    sleep(Duration::from_millis(10));
                    continue;
                };
                if s.open.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
                    s.open.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                let s = s.clone();
                spawn(move || {
                    struct Guard(Arc<State>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            self.0.open.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    let _guard = Guard(s.clone());
                    let _ = serve(c, &s);
                });
            }
        });
        Ok(Proxy { port, state })
    }
    /// 막은 접속 대상. 설치가 실패했을 때 이유를 알려 주는 데 쓴다.
    pub fn refused(&self) -> Vec<String> {
        self.state.refused.lock().unwrap_or_else(PoisonError::into_inner).iter().cloned().collect()
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
    }
}

fn serve(mut c: TcpStream, s: &Arc<State>) -> std::io::Result<()> {
    c.set_nonblocking(false)?;
    c.set_write_timeout(Some(QUIET))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut head, mut buf) = (Vec::new(), [0; 1024]);
    let end = loop {
        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if s.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
            return Ok(());
        };
        c.set_read_timeout(Some(left))?;
        match c.read(&mut buf)? {
            n if n == 0 || head.len() + n > MAX_HEAD => return Ok(()),
            n => head.extend_from_slice(&buf[..n]),
        }
    };
    let line = String::from_utf8_lossy(&head[..end]).lines().next().unwrap_or_default().to_string();
    let mut words = line.split(' ');
    let (method, target) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
    let host = target.strip_suffix(":443").filter(|_| method == "CONNECT").and_then(|h| s.hosts.iter().find(|x| x.eq_ignore_ascii_case(h)));
    let Some(host) = host else {
        let mut r = s.refused.lock().unwrap_or_else(PoisonError::into_inner);
        if r.len() < 5 {
            r.insert(one_line(&target.chars().take(100).collect::<String>()));
        }
        return c.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };
    let up = (*host, 443).to_socket_addrs()?.find_map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(10)).ok());
    let Some(mut up) = up else {
        return c.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };
    up.set_read_timeout(Some(TICK))?;
    up.set_write_timeout(Some(QUIET))?;
    c.set_read_timeout(Some(TICK))?;
    c.write_all(b"HTTP/1.1 200 OK\r\n\r\n")?;
    up.write_all(&head[end..])?;
    let (from, to, st, last) = (c.try_clone()?, up.try_clone()?, s.clone(), Arc::new(Mutex::new(Instant::now())));
    let l = last.clone();
    let t = spawn(move || relay(from, to, &st, &l, QUIET));
    relay(up, c, s, &last, QUIET);
    let _ = t.join();
    Ok(())
}

/// 한 방향으로 옮긴다. 한쪽이 끝나거나 설치가 끝나면 양쪽을 모두 닫는다.
/// 내려받는 동안 요청하는 쪽은 조용하므로, 마지막으로 움직인 시각을 두 방향이 함께 쓴다.
fn relay(mut from: TcpStream, mut to: TcpStream, s: &State, last: &Mutex<Instant>, quiet: Duration) {
    let mut buf = [0; 65536];
    let at = || last.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !s.stop.load(Ordering::Relaxed) && at().elapsed() < quiet => continue,
            Err(_) => break,
        };
        *at() = Instant::now();
        if s.stop.load(Ordering::Relaxed) || s.bytes.fetch_add(n as u64, Ordering::Relaxed) > MAX_BYTES || to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 내려받는 데 오래 걸려도 자료가 오는 동안에는 끊지 않고, 양쪽이 모두 조용하면 끊는다.
    #[test]
    fn slow_downloads_are_not_cut() {
        let pair = || {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            (a, l.accept().unwrap().0)
        };
        let ((mut client, c), (up, mut server)) = (pair(), pair());
        for x in [&c, &up] {
            x.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        }
        let s = Arc::new(State { hosts: &[], stop: AtomicBool::new(false), open: AtomicUsize::new(0), bytes: AtomicU64::new(0), refused: Mutex::default() });
        let (last, quiet) = (Arc::new(Mutex::new(Instant::now())), Duration::from_millis(1000));
        for (a, b) in [(c.try_clone().unwrap(), up.try_clone().unwrap()), (up, c)] {
            let (s, last) = (s.clone(), last.clone());
            spawn(move || relay(a, b, &s, &last, quiet));
        }
        let t = spawn(move || {
            for _ in 0..25 {
                server.write_all(b"x").unwrap();
                sleep(Duration::from_millis(100));
            }
            server
        });
        let (start, mut got) = (Instant::now(), Vec::new());
        client.read_to_end(&mut got).unwrap();
        assert!(got.len() == 25 && start.elapsed() > Duration::from_millis(3000), "{} {:?}", got.len(), start.elapsed());
        drop(t.join());
    }
    #[test]
    fn refuses_everything_but_listed_hosts() {
        let p = Proxy::start(&["registry.npmjs.org"]).unwrap();
        for r in [
            "CONNECT example.com:443",
            "CONNECT registry.npmjs.org:80",
            "CONNECT registry.npmjs.org.evil.com:443",
            "CONNECT 127.0.0.1:443",
            "CONNECT x@registry.npmjs.org:443",
            "GET http://registry.npmjs.org/:443",
            "connect registry.npmjs.org:443",
            "",
        ] {
            let mut c = TcpStream::connect(("127.0.0.1", p.port)).unwrap();
            c.write_all(format!("{r} HTTP/1.1\r\nHost: registry.npmjs.org\r\n\r\n").as_bytes()).unwrap();
            let mut s = String::new();
            c.read_to_string(&mut s).unwrap();
            assert!(s.starts_with("HTTP/1.1 403"), "{r}: {s}");
        }
        assert!(p.refused().contains(&"example.com:443".to_string()) && p.refused().len() <= 5);
        // 끝없이 긴 머리글은 끊는다.
        let mut c = TcpStream::connect(("127.0.0.1", p.port)).unwrap();
        let _ = c.write_all(&vec![b'a'; 4 * MAX_HEAD]);
        assert!(!matches!(c.read(&mut [0; 16]), Ok(1..)));
    }
    #[test]
    fn slow_headers_are_dropped_within_deadline() {
        let p = Proxy::start(&["registry.npmjs.org"]).unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", p.port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
        c.write_all(b"CONNECT registry.npmjs.org:443 HTTP/1.1\r\n").unwrap();
        let start = Instant::now();
        let mut out = [0u8; 32];
        assert_eq!(c.read(&mut out).unwrap_or(0), 0);
        assert!(start.elapsed() < Duration::from_secs(12), "{:?}", start.elapsed());
    }
}
