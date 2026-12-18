//! VeriDeck이 갑자기 사라져도 에이전트와 검사 프로그램이 남지 않게 하는 감시 프로세스.
//! 남은 에이전트는 아무도 쓰지 않을 결과를 만들면서 구독 한도를 쓴다.
//!
//! 감시 프로세스의 표준 입력은 VeriDeck이 쥔 통로다. VeriDeck이 어떻게 끝나든 운영체제가 통로를 닫으므로,
//! 닫혔을 때 끝났다고 알리지 않은 것을 모두 종료한다. 작업 잠금도 함께 쥐고 있어 정리가 끝나야 잠금이 풀린다.
//! 감시 프로세스까지 함께 강제로 종료될 때를 위해 실행 중인 목록을 작업 폴더에도 적어 둔다.
use crate::platform::{self, kill_marked, started_at, Family};
use crate::util::{read_optional, write_atomic, Ctx, Res};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

struct State {
    pipe: ChildStdin,
    file: PathBuf,
    live: Vec<String>,
}
static STATE: Mutex<Option<State>> = Mutex::new(None);

/// 버려지면 감시를 끝낸다.
pub struct Watch(Child);
impl Drop for Watch {
    fn drop(&mut self) {
        *STATE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = self.0.wait();
    }
}

fn list_file(dir: &Path) -> PathBuf {
    dir.join("running")
}

/// 다른 프로그램을 띄우기 전에 부른다. `lock`은 `dir`에 있는 작업의 잠금이다.
pub fn start(lock: &File, dir: &Path) -> Res<Watch> {
    let exe = std::env::current_exe().ctx("실행 파일")?;
    let mut cmd = Command::new(exe);
    cmd.arg("__watch").env_clear().current_dir(platform::root_dir()).stdin(Stdio::piped()).stdout(lock.try_clone().ctx("작업 잠금")?).stderr(Stdio::null());
    platform::in_new_process_group(&mut cmd);
    let mut c = cmd.spawn().ctx("감시 프로세스")?;
    let pipe = c.stdin.take().ok_or("감시 프로세스의 입력을 열 수 없습니다")?;
    *STATE.lock().unwrap_or_else(PoisonError::into_inner) = Some(State { pipe, file: list_file(dir), live: vec![] });
    platform::set_cage_hooks(cage, |k| done(k));
    Ok(Watch(c))
}

fn tell(line: &str, change: impl FnOnce(&mut Vec<String>)) -> Res<()> {
    let mut s = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(s) = s.as_mut() else { return Ok(()) };
    change(&mut s.live);
    // 디스크가 가득 차 적지 못해도 감시 프로세스에는 알린다.
    let sent = s.pipe.write_all(format!("{line}\n").as_bytes()).ctx("감시 프로세스가 사라졌습니다");
    write_atomic(&s.file, s.live.join("\n").as_bytes()).and(sent)
}
pub fn agent(pid: i32) -> Res<()> {
    let at = started_at(pid).ok_or("에이전트 시작 시각을 확인할 수 없습니다")?;
    let line = format!("agent {pid} {at}");
    tell(&line, |l| l.push(line.clone()))
}
/// 격리된 프로그램은 띄우기 전에 표식부터 알린다.
pub fn cage(marker: &str, room: u64) -> Res<()> {
    let line = format!("cage {marker} {room}");
    tell(&line, |l| l.push(line.clone()))
}
/// 다 종료한 뒤에 알린다.
pub fn done(key: impl std::fmt::Display) {
    let key = key.to_string();
    let _ = tell(&format!("done {key}"), |l| l.retain(|x| x.split(' ').nth(1) != Some(&key)));
}

/// 감시 프로세스도 정리하지 못하고 남은 것을 종료한다. 작업 잠금을 잡고 불러야 한다.
pub fn clean(dir: &Path) -> Res<()> {
    let text = read_optional(&list_file(dir)).ctx("실행 중이던 목록")?.unwrap_or_default();
    for l in String::from_utf8_lossy(&text).lines() {
        match l.split(' ').collect::<Vec<_>>()[..] {
            // 시작 시각이 다르면 번호가 재사용된 다른 프로그램이다.
            ["agent", p, at] => {
                if let (Ok(p), Ok(at)) = (p.parse(), at.parse())
                    && at > 0
                    && started_at(p) == Some(at)
                {
                    Family::default().kill_checked(p, Some(at));
                }
            }
            ["cage", m, room] => kill_marked(m, room.parse().unwrap_or(0), || {})?,
            _ => {}
        }
    }
    if !text.is_empty() {
        write_atomic(&list_file(dir), b"")
    } else {
        Ok(())
    }
}

enum Target {
    Agent(i32, u64, Family),
    Cage(String, u64),
}

fn step_line(list: &mut HashMap<String, Target>, l: &str) {
    match l.split(' ').collect::<Vec<_>>()[..] {
        ["agent", p, at] => {
            if let (Ok(n), Ok(at)) = (p.parse(), at.parse())
                && at > 0
            {
                list.insert(p.into(), Target::Agent(n, at, Family::default()));
            }
        }
        ["cage", m, room] => drop(list.insert(m.into(), Target::Cage(m.into(), room.parse().unwrap_or(0)))),
        ["done", k] => drop(list.remove(k)),
        _ => {}
    }
}

/// 감시 프로세스가 하는 일.
pub fn child() {
    let (tx, rx) = channel();
    thread::spawn(move || {
        for l in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    let mut list: HashMap<String, Target> = HashMap::new();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(l) => step_line(&mut list, &l),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // 그룹을 벗어난 자손은 부모가 살아 있을 때만 찾을 수 있어 미리 기억해 둔다.
        for t in list.values_mut() {
            if let Target::Agent(p, at, f) = t {
                f.track_checked(*p, Some(*at));
            }
        }
    }
    for t in list.values_mut() {
        match t {
            Target::Agent(p, at, f) => f.kill_checked(*p, Some(*at)),
            // 방금 띄워 아직 격리되지 않은 프로그램은 표식으로 찾을 수 없으므로 조금 더 지켜본다.
            Target::Cage(m, room) => (0..10).for_each(|_| {
                let _ = kill_marked(m, *room, || {});
                thread::sleep(Duration::from_millis(50));
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_rejects_missing_started_at() {
        assert!(agent(-1).is_err(), "존재하지 않는 PID의 에이전트 등록이 성공함");
    }

    #[test]
    fn skips_reused_root_pid_when_started_at_differs() {
        #[cfg(unix)]
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        #[cfg(windows)]
        let mut child = Command::new("cmd.exe").args(["/c", "ping -n 30 127.0.0.1 >nul"]).spawn().unwrap();
        let pid = child.id() as i32;
        let actual_at = started_at(pid).unwrap();
        let mut list = HashMap::new();
        step_line(&mut list, &format!("agent {pid} {}", actual_at.saturating_add(1)));
        match list.get_mut(&pid.to_string()) {
            Some(Target::Agent(p, at, f)) => f.kill_checked(*p, Some(*at)),
            _ => panic!("에이전트 항목이 등록되지 않음"),
        }
        assert!(matches!(child.try_wait(), Ok(None)), "시작 시각이 다른 PID가 잘못 종료됨");
        let _ = child.kill();
        let _ = child.wait();
    }
}
