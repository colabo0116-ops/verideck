//! 여러 모듈이 함께 쓰는 작은 도구.
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};
use std::{env, fs, io, thread};
use unicode_normalization::UnicodeNormalization;

pub type Res<T> = Result<T, String>;

/// 오류에 무엇을 하다 실패했는지 붙인다.
pub trait Ctx<T> {
    fn ctx(self, what: impl std::fmt::Display) -> Res<T>;
}
impl<T, E: std::fmt::Display> Ctx<T> for Result<T, E> {
    fn ctx(self, what: impl std::fmt::Display) -> Res<T> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

pub fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// 화면을 조작하거나 눈에 보이지 않아 사용자를 속일 수 있는 문자.
pub fn deceptive(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

/// 가족이나 직업 그림 문자처럼 여러 그림을 잇는 데 쓰인 U+200D인지 본다. 다른 자리에 있으면 숨은 글자다.
fn joins_emoji(s: &[char], i: usize) -> bool {
    let emoji = |c: &char| matches!(c, '\u{2190}'..='\u{21ff}' | '\u{2300}'..='\u{23ff}' | '\u{2600}'..='\u{27bf}' | '\u{2b00}'..='\u{2bff}' | '\u{1f000}'..='\u{1faff}');
    let before = s[..i].strip_suffix(&['\u{fe0f}']).unwrap_or(&s[..i]);
    s[i] == '\u{200d}' && before.last().is_some_and(emoji) && s.get(i + 1).is_some_and(emoji)
}

/// 이름에 사용자를 속일 수 있는 문자가 들어 있는지.
pub fn misleading(s: &str) -> bool {
    let s: Vec<char> = s.chars().collect();
    (0..s.len()).any(|i| deceptive(s[i]) && !joins_emoji(&s, i))
}

/// 에이전트나 검사 대상이 만든 글을 터미널에 내보내기 전에, 위험한 문자를 지우지 않고 보이는 형태로 바꾼다.
pub fn printable(s: &str) -> String {
    let (mut o, mut prev) = (String::with_capacity(s.len()), ' ');
    let s: Vec<char> = s.chars().collect();
    for (i, &c) in s.iter().enumerate() {
        // 파일 이름에는 흔히 쓰여 막지 않지만 글 속에 숨길 수 있는 문자. 그림 문자 바로 뒤의 하나는 정상이다.
        let odd = matches!(c, '\u{fe00}'..='\u{fe0e}' | '\u{2800}' | '\u{1d173}'..='\u{1d17a}' | '\u{1bca0}'..='\u{1bca3}')
            || c == '\u{fe0f}' && !(prev >= '\u{2000}' && prev != c || matches!(prev, '0'..='9' | '#' | '*' | '©' | '®'));
        if odd || !matches!(c, '\n' | '\t') && deceptive(c) && !joins_emoji(&s, i) {
            o.extend(c.escape_unicode())
        } else {
            o.push(c)
        }
        prev = c;
    }
    o
}

/// 한 줄에 넣을 이름. 줄바꿈이 든 이름으로 보고서의 다른 줄을 흉내 내지 못하게 한다.
pub fn one_line(s: &str) -> String {
    printable(&s.replace('\n', "\\n").replace('\t', "\\t"))
}

/// macOS 파일 시스템이 같은 이름으로 보는 것끼리 같아지게 한다(유니코드 표기, 대소문자).
pub fn fold(s: &str) -> String {
    // 소문자로만 바꾸면 ß와 SS, µ와 μ처럼 모양이 다른 짝을 놓친다. ı와 i는 다른 이름이다.
    s.nfd()
        .flat_map(|c| {
            let up = if c == 'ı' { vec![c] } else { c.to_lowercase().flat_map(char::to_uppercase).collect() };
            up.into_iter().flat_map(char::to_lowercase)
        })
        .nfc()
        .collect()
}

/// 출력을 받는 쪽이 먼저 닫혀도(`| head`) 작업이 깨지지 않게 한다.
pub fn say(s: impl std::fmt::Display) {
    let _ = writeln!(io::stdout(), "{s}");
}

/// 긴 출력은 끝부분만 남긴다. 실패 이유는 보통 끝에 있다.
pub fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        format!("…{}", s.chars().skip(n - max).collect::<String>())
    }
}

pub fn dumb_term() -> bool {
    env::var_os("TERM").is_some_and(|t| t == "dumb")
}

pub fn sym_ok() -> &'static str {
    if dumb_term() {
        "[OK]"
    } else {
        "✓"
    }
}

pub fn sym_fail() -> &'static str {
    if dumb_term() {
        "[FAIL]"
    } else {
        "✗"
    }
}

pub fn sym_arrow() -> &'static str {
    if dumb_term() {
        "->"
    } else {
        "→"
    }
}

fn char_width(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3040..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19
        | 0xFE30..=0xFE6F
        | 0xFF01..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF
        | 0x20000..=0x3FFFF => 2,
        _ => 1,
    }
}

pub fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

pub fn pad_display_left(s: &str, width: usize) -> String {
    let w = display_width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{}{s}", " ".repeat(width - w))
    }
}

/// 사용자가 적은 경로를 열지 못한 이유. 없는 경로는 무엇을 고칠지 알린다.
pub fn path_err(p: &Path, e: io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => format!("{}이(가) 없습니다. 경로를 확인하세요", p.display()),
        _ => format!("{}: {e}", p.display()),
    }
}

/// 안내하는 명령을 그대로 붙여 넣어 쓸 수 있게 경로를 셸 따옴표로 감싼다.
pub fn quoted(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

pub fn home() -> Res<PathBuf> {
    env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")).map(PathBuf::from).filter(|p| p.is_absolute()).ok_or("HOME을 알 수 없습니다".into())
}

/// 설정과 작업 기록의 위치. `VERIDECK_HOME`은 시험에서 한 폴더로 모을 때 쓴다.
pub struct Dirs {
    pub config: PathBuf,
    /// 작업 기록(SQLite).
    pub data: PathBuf,
    pub runs: PathBuf,
    /// 다시 쓰려고 모아 둔 패키지 설치 결과.
    pub deps: PathBuf,
}

fn resolve_dirs_with(vd_home: Option<PathBuf>, xdg_config: Option<PathBuf>, xdg_data: Option<PathBuf>, home_dir: &Path) -> Dirs {
    if let Some(h) = vd_home.filter(|p| !p.as_os_str().is_empty()) {
        return Dirs { config: h.join("config"), data: h.join("data"), runs: h.join("runs"), deps: h.join("deps") };
    }
    let config = xdg_config.filter(|p| p.is_absolute()).map_or_else(|| home_dir.join(".config/verideck"), |p| p.join("verideck"));
    let data_base = xdg_data.filter(|p| p.is_absolute()).map_or_else(|| home_dir.join(".local/share/verideck"), |p| p.join("verideck"));
    Dirs { config, data: data_base.join("data"), runs: data_base.join("runs"), deps: data_base.join("deps") }
}

pub fn dirs() -> Res<Dirs> {
    let vd_home = env::var_os("VERIDECK_HOME").map(PathBuf::from);
    let d = if vd_home.as_ref().is_some_and(|p| !p.as_os_str().is_empty()) {
        resolve_dirs_with(vd_home, None, None, Path::new("/"))
    } else {
        let h = home()?;
        resolve_dirs_with(None, env::var_os("XDG_CONFIG_HOME").map(PathBuf::from), env::var_os("XDG_DATA_HOME").map(PathBuf::from), &h)
    };
    for p in [&d.config, &d.data, &d.runs, &d.deps] {
        private_dir(p)?;
    }
    // 격리 규칙은 실제 경로로 비교하므로 심볼릭 링크를 미리 푼다.
    Ok(Dirs {
        config: d.config.canonicalize().ctx("설정 폴더")?,
        data: d.data.canonicalize().ctx("기록 폴더")?,
        runs: d.runs.canonicalize().ctx("기록 폴더")?,
        deps: d.deps.canonicalize().ctx("설치 결과 폴더")?,
    })
}

pub fn private_dir(p: &Path) -> Res<()> {
    crate::platform::private_dir(p)
}

/// 반드시 새로 만든다. 이미 있으면(누가 미리 놓아둔 링크 포함) 실패한다.
pub fn new_dir(p: &Path) -> Res<()> {
    crate::platform::new_dir(p)
}

/// 다른 프로그램을 제한 시간 안에 실행한다. 사용자가 중단하면 바로 끝낸다.
/// 남은 자식이 출력 통로를 잡고 있어도 기다리지 않는다.
const MAX_RUN_OUTPUT: usize = 128 << 20;

pub fn run_limited(c: &mut Command, input: &[u8], timeout: Duration) -> Res<(Option<i32>, Vec<u8>, String)> {
    run_until(c, input, timeout, stopping)
}

/// 프로그램을 끝내는 중에도 마쳐야 하는 짧은 뒷정리. 중단 신호에 멈추지 않고 제한 시간만 지킨다.
pub fn run_cleanup(c: &mut Command, timeout: Duration) -> Res<(Option<i32>, Vec<u8>, String)> {
    run_until(c, &[], timeout, || false)
}

fn run_until(c: &mut Command, input: &[u8], timeout: Duration, stop: impl Fn() -> bool) -> Res<(Option<i32>, Vec<u8>, String)> {
    crate::platform::in_new_process_group(c);
    let mut p = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ctx("실행")?;
    let (stdin, input) = (p.stdin.take(), input.to_vec());
    thread::spawn(move || stdin.map(|mut i| i.write_all(&input)));
    fn collect(r: Option<impl Read + Send + 'static>) -> std::sync::mpsc::Receiver<(Vec<u8>, bool)> {
        let (tx, rx) = channel();
        thread::spawn(move || {
            let mut v = Vec::new();
            let mut over = false;
            if let Some(mut r) = r {
                let mut buf = [0u8; 65536];
                while let Ok(n @ 1..) = r.read(&mut buf) {
                    if !over {
                        let left = MAX_RUN_OUTPUT.saturating_sub(v.len());
                        let take = n.min(left);
                        v.extend_from_slice(&buf[..take]);
                        if take < n {
                            over = true;
                        }
                    }
                }
            }
            let _ = tx.send((v, over));
        });
        rx
    }
    let (out, err) = (collect(p.stdout.take()), collect(p.stderr.take()));
    let end = Instant::now() + timeout;
    let r = loop {
        match p.try_wait() {
            Ok(Some(st)) => break Ok(st.code()),
            Err(e) => break Err(e.to_string()),
            Ok(None) if stop() => break Err("사용자가 중단했습니다".into()),
            Ok(None) if Instant::now() > end => break Err("제한 시간을 넘겼습니다".into()),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    };
    crate::platform::kill_process_group(p.id() as i32);
    let _ = p.wait();
    let get = |rx: std::sync::mpsc::Receiver<(Vec<u8>, bool)>| rx.recv_timeout(Duration::from_secs(5)).map_err(|_| "출력을 끝까지 읽지 못했습니다".to_string());
    let code = r?;
    let (stdout, out_over) = get(out)?;
    let (stderr, err_over) = get(err)?;
    if out_over || err_over {
        return Err("프로그램 출력이 상한(128MB)을 넘어 중단했습니다".into());
    }
    Ok((code, stdout, String::from_utf8_lossy(&stderr).into_owned()))
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 쓰다가 중단돼도 이전 내용이 깨지지 않게 저장한다.
pub fn write_atomic(p: &Path, data: &[u8]) -> Res<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = p.file_name().ok_or("파일 이름")?.to_string_lossy();
    let tmp = p.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    fs::write(&tmp, data).ctx(tmp.display())?;
    if let Err(e) = crate::platform::replace_file(&tmp, p) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn read_optional(p: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(p) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
/// Ctrl-C를 눌렀을 때 에이전트와 검사 프로그램을 남기지 않고 정리한 뒤 끝내기 위한 표시.
pub fn install_signal_handler() {
    crate::platform::install_shutdown_handler(&STOP);
}
pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) struct TempDir(pub PathBuf);
#[cfg(test)]
impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let d = env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }
}
#[cfg(test)]
impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
#[cfg(test)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 남은 자식이 출력 통로를 잡고 있어도 제한 시간을 지킨다.
    #[test]
    fn run_limited_never_hangs() {
        let t = Instant::now();
        #[cfg(unix)]
        {
            let sh = |s: &str, t| run_limited(Command::new("/bin/sh").args(["-c", s]), b"in", Duration::from_secs(t));
            assert_eq!(sh("cat; sleep 41 &", 20).unwrap().1, b"in");
            assert!(sh("sleep 42; true", 1).is_err());
        }
        #[cfg(windows)]
        {
            let cmd = |s: &str, t| run_limited(Command::new("cmd.exe").args(["/c", s]), b"", Duration::from_secs(t));
            assert!(cmd("echo ok", 10).is_ok());
            assert!(cmd("ping -n 10 127.0.0.1 >nul", 1).is_err());
        }
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    }
    #[test]
    fn folds_names_like_macos() {
        for (a, b) in [("straße", "STRASSE"), ("Σς", "σσ"), ("\u{c124}", "\u{1109}\u{1165}\u{11af}"), ("A", "a"), ("µ", "μ"), ("ſ", "s"), ("\u{1fb7}", "\u{1fbc}\u{342}")] {
            assert_eq!(fold(a), fold(b), "{a}");
        }
        assert_ne!(fold("ı"), fold("i"));
    }
    #[test]
    fn shows_hidden_characters_but_keeps_emoji() {
        assert_eq!(printable("❤\u{fe0f} 1\u{fe0f} a\u{fe0f} b\u{fe00}"), "❤\u{fe0f} 1\u{fe0f} a\\u{fe0f} b\\u{fe00}");
        for ok in ["👨\u{200d}👩\u{200d}👧", "❤\u{fe0f}\u{200d}🔥", "👩🏽\u{200d}💻"] {
            assert!(printable(ok) == ok && !misleading(ok), "{ok}");
        }
        for bad in ["a\u{200d}b", "👩\u{200d}", "👩\u{200d}\u{200d}💻", "\u{200d}💻"] {
            assert!(printable(bad).contains("u{200d}") && misleading(bad), "{bad}");
        }
        assert_eq!(one_line("a\nb\tc"), "a\\nb\\tc");
    }
    #[test]
    fn write_atomic_is_thread_safe() {
        let d = env::temp_dir().join(format!("vd-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let target = d.join("state.txt");
        std::thread::scope(|s| {
            for t in 0..16 {
                let target = &target;
                s.spawn(move || {
                    for i in 0..50 {
                        write_atomic(target, format!("t{t}-{i}").as_bytes()).unwrap();
                    }
                });
            }
        });
        assert!(fs::read_to_string(&target).unwrap().starts_with('t'));
        let leftovers: Vec<_> = fs::read_dir(&d).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains(".tmp")).collect();
        assert!(leftovers.is_empty(), "임시 파일이 남음: {leftovers:?}");
        let _ = fs::remove_dir_all(&d);
    }
    #[test]
    fn resolves_verideck_home_and_xdg_dirs() {
        let home = Path::new("/Users/tester");
        let vd = resolve_dirs_with(Some(PathBuf::from("/tmp/vd")), Some(PathBuf::from("/xdg/cfg")), Some(PathBuf::from("/xdg/data")), home);
        assert_eq!((vd.config, vd.data), (PathBuf::from("/tmp/vd/config"), PathBuf::from("/tmp/vd/data")));
        let xdg = resolve_dirs_with(None, Some(PathBuf::from("/custom/cfg")), Some(PathBuf::from("/custom/data")), home);
        assert_eq!(
            (xdg.config, xdg.data, xdg.runs),
            (PathBuf::from("/custom/cfg/verideck"), PathBuf::from("/custom/data/verideck/data"), PathBuf::from("/custom/data/verideck/runs"))
        );
        let rel = resolve_dirs_with(None, Some(PathBuf::from("relative/cfg")), Some(PathBuf::from("relative/data")), home);
        assert_eq!((rel.config, rel.deps), (PathBuf::from("/Users/tester/.config/verideck"), PathBuf::from("/Users/tester/.local/share/verideck/deps")));
    }
    #[test]
    fn pads_korean_display_width_evenly() {
        assert_eq!(display_width("완료"), 4);
        assert_eq!(display_width("실행 중"), 7);
        assert_eq!(display_width("승인 대기"), 9);
        assert_eq!(display_width("폴더 지워짐"), 11);
        assert_eq!(display_width(&pad_display_left("완료", 10)), 10);
        assert_eq!(display_width(&pad_display_left("실행 중", 10)), 10);
        assert_eq!(display_width(&pad_display_left("승인 대기", 10)), 10);
        assert!(pad_display_left("중단됨", 11).ends_with("중단됨"));
    }
}
