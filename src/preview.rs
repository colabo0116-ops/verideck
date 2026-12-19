//! 승인하기 전에 결과를 브라우저로 열어 본다. 한 번에 하나만, 정해진 시간 동안만 띄운다.
//!
//! 새로 실행할 수 있게 되는 것은 없다. 검사 때 이미 실행한 서버를 같은 격리에서, 결과의 사본으로 다시 띄울 뿐이다.
//! 띄운 프로그램은 보드의 감시 프로세스에도 알려지므로 보드가 갑자기 꺼져도 남지 않는다.
use crate::config::{Class, Config};
use crate::flow::{self, Showing};
use crate::platform;
use crate::probe::Served;
use crate::task::Status;
use crate::util::{new_dir, stopping, Ctx, Dirs, Res};
use serde::Serialize;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{sleep, JoinHandle};
use std::time::{Duration, Instant};

const LIFE: Duration = Duration::from_secs(15 * 60);
/// 격리된 프로그램을 모두 끝내는 데 걸리는 시간(15초)보다 길어야 한다.
const CLOSE_WAIT: Duration = Duration::from_secs(20);
/// 보드와 다른 프로그램은 운영체제가 주는 번호(리눅스 32768 이상, macOS와 Windows 49152 이상)를 쓴다. 그 밖에서 고른다.
/// 겹치면 미리 본 페이지가 브라우저에 남긴 것(서비스 워커, 저장소)이 나중에 같은 번호로 열린 보드에서 동작한다.
const PORTS: std::ops::Range<u16> = 20000..30000;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Starting,
    Ready,
    /// 사용자가 닫지 않았는데 끝났다. 이유를 알린다.
    Ended,
}

/// 화면에 보일 모습.
#[derive(Debug, Clone, Serialize)]
pub struct View {
    task: String,
    status: Step,
    url: Option<String>,
    note: Option<String>,
}

struct Live {
    view: View,
    round: u32,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Live {
    /// 지켜보던 쪽이 뜻밖에 끝났으면 서버도 함께 끝났으므로, 켜져 있다고 보이지 않게 한다.
    fn shown(&self) -> bool {
        self.view.status == Step::Ended || !self.thread.is_finished()
    }
}

pub struct Previews {
    dirs: Dirs,
    /// 여는 요청은 한 번에 하나만 처리한다.
    opening: Mutex<()>,
    live: Mutex<Option<Live>>,
}

#[derive(Debug, PartialEq)]
enum End {
    /// 사용자가 닫았거나, 승인·반려·재작업으로 더 볼 것이 없다.
    Closed,
    TimeUp,
    Broken(String),
}

impl Previews {
    pub fn new(dirs: Dirs) -> Arc<Self> {
        Arc::new(Previews { dirs, opening: Mutex::new(()), live: Mutex::new(None) })
    }

    fn live(&self) -> MutexGuard<'_, Option<Live>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn view(&self) -> Option<View> {
        self.live().as_ref().filter(|l| l.shown()).map(|l| l.view.clone())
    }

    /// 앞서 갑자기 꺼진 보드가 남긴 사본을 지운다.
    pub fn sweep(&self) {
        let _ = flow::wipe(&self.dirs.runs.join("preview"));
    }

    /// 띄우기 시작한다. 준비되면 `view`에 주소가 나온다.
    pub fn open(self: &Arc<Self>, id: &str) -> Res<()> {
        let _one = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, rec) = flow::find(&self.dirs, id)?;
        let (task, round) = (rec.id.clone(), rec.result_round);
        let show = flow::showing(&self.dirs, rec)?;
        if self.live().as_ref().is_some_and(|l| l.view.task == task && l.round == round && l.shown() && l.view.status != Step::Ended && !l.stop.load(Ordering::SeqCst)) {
            return Ok(());
        }
        if !self.close() {
            return Err("앞서 연 미리보기를 아직 닫고 있습니다. 잠시 뒤 다시 시도하세요".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (me, flag) = (self.clone(), stop.clone());
        // 잠금을 잡은 채 시작해, 새 실행이 자기 모습을 적기 전에 먼저 끝나지 않게 한다.
        let mut live = self.live();
        let thread = std::thread::Builder::new().name("preview".into()).spawn(move || me.run(&show, &flag)).ctx("미리보기")?;
        *live = Some(Live { view: View { task, status: Step::Starting, url: None, note: None }, round, stop, thread });
        Ok(())
    }

    /// 닫고 다 끝날 때까지 기다린다. 아직 끝나지 않았으면 거짓.
    pub fn close(&self) -> bool {
        let end = Instant::now() + CLOSE_WAIT;
        loop {
            {
                let mut live = self.live();
                match live.as_ref() {
                    None => return true,
                    Some(l) if l.view.status == Step::Ended || l.thread.is_finished() => {
                        *live = None;
                        return true;
                    }
                    Some(l) => l.stop.store(true, Ordering::SeqCst),
                }
            }
            if Instant::now() > end {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
    }

    /// 보던 결과가 더는 승인을 기다리지 않으면(승인, 반려, 재작업) 닫는다.
    pub fn close_stale(&self) {
        let now = self.live().as_ref().map(|l| (l.view.task.clone(), l.round));
        if now.is_some_and(|(task, round)| !current(&self.dirs, &task, round)) {
            self.close();
        }
    }

    fn run(&self, show: &Showing, stop: &AtomicBool) {
        let halted = || stop.load(Ordering::SeqCst) || stopping();
        let at = self.dirs.runs.join("preview");
        let (task, round) = match self.live().as_ref() {
            Some(l) => (l.view.task.clone(), l.round),
            None => return,
        };
        let r = (|| -> Res<(End, String)> {
            flow::wipe(&at)?;
            new_dir(&at)?;
            let port = free_port()?;
            let mut served = match show.serve(&self.dirs, &at, port, &halted)? {
                Ok(s) => s,
                Err(why) => return Ok((End::Broken(why), String::new())),
            };
            if let Some(l) = self.live().as_mut() {
                // 쿠키가 섞이지 않게 보드(127.0.0.1)와 다른 이름으로 연다.
                l.view.url = Some(format!("http://localhost:{port}{}", ascii_path(&show.path)));
                l.view.status = Step::Ready;
            }
            let end = hold(&mut served, LIFE, &halted, &|| current(&self.dirs, &task, round));
            Ok((end, served.finish(show.secrets())?))
        })();
        // 패키지 폴더까지 베낀 큰 사본이다. 지우지 못해도 다음에 열거나 보드를 켤 때 다시 지운다.
        let _ = flow::wipe(&at);
        let note = match r {
            _ if halted() => None,
            Ok((End::Closed, _)) => None,
            Ok((End::TimeUp, _)) => Some(format!("{}분이 지나 미리보기를 닫았습니다.", LIFE.as_secs() / 60)),
            Ok((End::Broken(why), log)) => Some(format!("미리보기를 띄우지 못했거나 도중에 끝났습니다: {why}\n{log}")),
            Err(e) => Some(format!("미리보기를 띄우지 못했습니다: {e}")),
        };
        let mut live = self.live();
        match (note, live.as_mut()) {
            (Some(n), Some(l)) => {
                l.view.url = None;
                l.view.status = Step::Ended;
                l.view.note = Some(show.secrets().redact(n.trim()));
            }
            _ => *live = None,
        }
    }
}

/// 같은 결과가 아직 승인을 기다리는지. 다른 창이나 명령줄에서 승인하고 반려해도 알 수 있다.
/// 켜 둔 사이에 저장소를 기밀로 바꾸거나 등록을 지웠을 때도 닫는다.
fn current(dirs: &Dirs, task: &str, round: u32) -> bool {
    flow::find(dirs, task).is_ok_and(|(_, r)| {
        let allowed = || Config::load(&dirs.config).is_ok_and(|c| c.project(Path::new(&r.repo)).is_some_and(|p| p.repo_class != Class::Secret));
        r.status == Status::AwaitingApproval && r.result_round == round && allowed()
    })
}

/// 닫을 때가 될 때까지 지켜본다.
fn hold(s: &mut Served, life: Duration, halted: &dyn Fn() -> bool, current: &dyn Fn() -> bool) -> End {
    let start = Instant::now();
    let (mut looked, mut port_looked, mut strange) = (start, start, 0);
    loop {
        if halted() {
            return End::Closed;
        }
        if start.elapsed() >= life {
            return End::TimeUp;
        }
        if looked.elapsed() >= Duration::from_secs(1) {
            looked = Instant::now();
            if !current() {
                return End::Closed;
            }
            if let Some(why) = s.broken() {
                return End::Broken(why);
            }
        }
        // 서버가 스스로 다시 시작하는 사이에는 잠깐 닫혀 있을 수 있어, 이어서 두 번 이상할 때만 닫는다.
        if port_looked.elapsed() >= Duration::from_secs(5) {
            port_looked = Instant::now();
            strange = if s.owns_port() { 0 } else { strange + 1 };
            if strange >= 2 {
                return End::Broken("서버가 포트를 닫았거나, 다른 프로그램이나 이 PC 밖에서 접속할 수 있게 되었습니다".into());
            }
        }
        sleep(Duration::from_millis(50));
    }
}

/// 화면은 ASCII로만 된 주소를 잇는다. 한글이 든 경로도 열리게 한다.
fn ascii_path(p: &str) -> String {
    p.bytes().map(|b| if b.is_ascii_graphic() { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

/// 미리 본 페이지는 함께 띄운 시험용 서비스의 주소로도 옮겨 갈 수 있으므로, 서비스의 포트도 여기서 고른다.
pub fn free_port() -> Res<u16> {
    for _ in 0..50 {
        let mut b = [0u8; 2];
        platform::random_bytes(&mut b)?;
        let port = PORTS.start + u16::from_ne_bytes(b) % (PORTS.end - PORTS.start);
        // IPv6를 끈 PC에서는 ::1을 열 수 없다. 이미 쓰는 번호일 때만 다시 고른다.
        if ["127.0.0.1", "::1"].into_iter().all(|h| !TcpListener::bind((h, port)).is_err_and(|e| e.kind() == ErrorKind::AddrInUse)) {
            return Ok(port);
        }
    }
    Err("빈 포트를 찾지 못했습니다".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::{
        deps::{Deps, Place},
        platform::ResourceLimits,
        probe,
        secrets::Secrets,
    };
    #[cfg(unix)]
    use std::net::TcpStream;

    #[test]
    fn ports_never_meet_the_board() {
        for _ in 0..20 {
            assert!(PORTS.contains(&free_port().unwrap()));
        }
        let asked = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!PORTS.contains(&asked), "보드가 받는 번호와 겹침: {asked}");
    }

    #[test]
    fn korean_paths_can_be_linked() {
        assert_eq!(ascii_path("/a?b=%20"), "/a?b=%20");
        assert_eq!(ascii_path("/가"), "/%EA%B0%80");
    }

    #[cfg(unix)]
    #[test]
    fn closes_by_itself_after_its_time() {
        let t = crate::util::TempDir::new("preview-life");
        let dir = t.canonicalize().unwrap();
        new_dir(&dir.join("tree")).unwrap();
        new_dir(&dir.join("cache")).unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        let deps = Deps::prepare(&[], vec![], &dir.join("tree"), &Place { cache: &dir.join("cache"), run: &dir, protected: &[], secrets: &secrets, npmrc: &|_| Ok(None) }).unwrap();
        let port = free_port().unwrap();
        let code = "import os,socket,time\ns=socket.create_server(('127.0.0.1',int(os.environ['PORT'])))\ntime.sleep(60)";
        let serve = |code: &str, port: u16, name: &str, limits: ResourceLimits, stop: bool| {
            let start = ["/usr/bin/python3", "-c", code].map(String::from);
            probe::serve(&start, Duration::from_secs(30), port, &dir.join("tree"), &dir.join(name), &deps, &[], &[], &secrets, limits, &|| stop)
        };
        // 다른 프로그램이 그 포트에서 응답하면 그 페이지를 결과로 보여 주지 않는다.
        let (idle, other) = ("import time\ntime.sleep(60)", TcpListener::bind("127.0.0.1:0").unwrap());
        let foreign = serve(idle, other.local_addr().unwrap().port(), "foreign", Default::default(), false).unwrap();
        assert!(foreign.err().unwrap().contains("검사 대상이 아닌 프로그램"));
        // 서버가 뜨기를 기다리는 사이에도 멈춘다.
        assert!(serve(idle, port, "stopped", Default::default(), true).err().unwrap().contains("중단"));
        let mut small = serve(code, port, "small", ResourceLimits { max_memory_bytes: 1 << 20, ..Default::default() }, false).unwrap().unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(hold(&mut small, LIFE, &|| false, &|| true), End::Broken(w) if w.contains("메모리")));
        small.finish(&secrets).unwrap();
        let mut served = serve(code, port, "run", Default::default(), false).unwrap().unwrap_or_else(|e| panic!("{e}"));
        assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
        assert_eq!(hold(&mut served, Duration::from_millis(1500), &|| false, &|| true), End::TimeUp);
        // 승인하거나 반려해 더는 기다리지 않으면 시간이 남아도 닫는다.
        assert_eq!(hold(&mut served, LIFE, &|| false, &|| false), End::Closed);
        assert_eq!(hold(&mut served, LIFE, &|| true, &|| true), End::Closed);
        served.finish(&secrets).unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "시간이 지나도 남음");
    }
}
