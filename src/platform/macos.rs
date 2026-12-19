//! `sandbox-exec`로 검사 명령을 격리하고, 끝나면 그 안에서 시작된 프로세스를 모두 찾아 종료한다.
use super::common::{parse_macos_sp_displays_json, MIB};
use super::{parse_git_version, Env, GpuDevice, GpuVendor, HardwareProfile, MemoryTopology, Output, ResourceLimits, SandboxOwnership, OUTPUT_LIMIT};
use crate::util::{home, run_limited, stopping, Ctx, Res};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{pipe, Read};
use std::net::{TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread::{sleep, spawn, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

pub fn root_dir() -> PathBuf {
    PathBuf::from("/")
}
pub fn null_device() -> &'static str {
    "/dev/null"
}
pub fn false_binary() -> String {
    "/usr/bin/false".into()
}
pub fn venv_python_rel() -> &'static str {
    ".venv/bin/python"
}
pub fn git_binary() -> PathBuf {
    PathBuf::from("/usr/bin/git")
}
pub fn curl_binary() -> PathBuf {
    PathBuf::from("/usr/bin/curl")
}
pub fn replace_file(tmp: &Path, dst: &Path) -> Res<()> {
    fs::rename(tmp, dst).ctx(dst.display())
}
#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub fn terminal_size() -> (u16, u16) {
    let mut ws = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &raw mut ws) } == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        return (ws.ws_col, ws.ws_row);
    }
    let cols = std::env::var("COLUMNS").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
    let rows = std::env::var("LINES").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
    (cols, rows)
}
pub fn cage_child(_: &[String]) -> Res<i32> {
    Err("내부 전용 명령입니다".into())
}

pub fn private_dir(p: &Path) -> Res<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(p).ctx(p.display())
}

/// 반드시 새로 만든다. 이미 있으면(누가 미리 놓아둔 링크 포함) 실패한다.
pub fn new_dir(p: &Path) -> Res<()> {
    fs::DirBuilder::new().mode(0o700).create(p).ctx(p.display())
}

/// 본인만 읽고 쓸 수 있는 새 파일.
pub fn private_file(p: &Path) -> Res<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(p).ctx(p.display())
}

pub fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

pub fn is_executable_meta(m: &fs::Metadata) -> bool {
    m.is_file() && m.permissions().mode() & 0o111 != 0
}

pub fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| is_executable_meta(&m))
}

pub fn set_mode(p: &Path, mode: u32) -> std::io::Result<()> {
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
}

pub fn safe_executable_candidate(p: &Path) -> bool {
    let euid = unsafe { libc::geteuid() };
    let Ok(real) = p.canonicalize() else { return false };
    let Ok(meta) = fs::metadata(&real) else { return false };
    if !meta.is_file() || meta.mode() & 0o111 == 0 || meta.mode() & 0o022 != 0 || (meta.uid() != 0 && meta.uid() != euid) {
        return false;
    }
    let Some(parent) = real.parent() else { return false };
    let Ok(pm) = fs::metadata(parent) else { return false };
    pm.is_dir() && pm.mode() & 0o022 == 0 && (pm.uid() == 0 || pm.uid() == euid)
}

pub fn in_new_process_group(c: &mut Command) -> &mut Command {
    c.process_group(0)
}

pub fn kill_process_group(pid: i32) {
    unsafe { libc::killpg(pid, libc::SIGKILL) };
}

pub fn interrupt_process_group(pid: i32) {
    unsafe { libc::kill(-pid, libc::SIGINT) };
}

pub fn interrupt_process(pid: i32) -> bool {
    unsafe { libc::kill(pid, libc::SIGINT) == 0 }
}

pub fn exit_signal(st: &ExitStatus) -> Option<i32> {
    st.signal()
}

static SHUTDOWN_FLAG: OnceLock<&'static AtomicBool> = OnceLock::new();
extern "C" fn on_shutdown_signal(_: libc::c_int) {
    if let Some(flag) = SHUTDOWN_FLAG.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

pub fn install_shutdown_handler(flag: &'static AtomicBool) {
    let _ = SHUTDOWN_FLAG.set(flag);
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        unsafe { libc::signal(s, on_shutdown_signal as *const () as libc::sighandler_t) };
    }
}

/// 잠금 표시(uchg 등)와 읽기 전용 권한을 풀어 삭제할 수 있게 한다. 링크는 따라가지 않는다.
pub fn unlock_tree(p: &Path) -> Res<()> {
    if p.symlink_metadata().is_err() {
        return Ok(());
    }
    let fail = |q: &Path, e: std::io::Error| format!("작업 폴더를 지우지 못했습니다({}): {e}", q.display());
    let mut todo = vec![p.to_path_buf()];
    while let Some(q) = todo.pop() {
        let c = CString::new(q.as_os_str().as_bytes()).map_err(|_| "작업 폴더 경로".to_string())?;
        unsafe {
            libc::lchflags(c.as_ptr(), 0);
        }
        let m = q.symlink_metadata().map_err(|e| fail(&q, e))?;
        if m.is_dir() {
            if unsafe { libc::lchmod(c.as_ptr(), 0o700) } != 0 {
                return Err(fail(&q, std::io::Error::last_os_error()));
            }
            for e in fs::read_dir(&q).map_err(|e| fail(&q, e))? {
                todo.push(e.map_err(|e| fail(&q, e))?.path());
            }
        }
    }
    Ok(())
}

pub fn format_local_time(ms: i64) -> String {
    let (t, mut tm) = (ms / 1000, unsafe { std::mem::zeroed::<libc::tm>() });
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:02}-{:02} {:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

pub fn random_bytes(buf: &mut [u8]) -> Res<()> {
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).ctx("난수")
}

pub fn open_browser(url: &str) -> bool {
    Command::new("/usr/bin/open").arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn short_hostname() -> String {
    Command::new("/bin/hostname").arg("-s").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().into()).unwrap_or_default()
}

pub fn plist_to_json(p: &Path) -> Option<serde_json::Value> {
    let o = Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-", "--"]).arg(p).stdin(Stdio::null()).output().ok()?;
    serde_json::from_slice(&o.stdout).ok()
}

pub fn managed_claude_dirs() -> (&'static Path, &'static Path) {
    (Path::new("/Library/Application Support/ClaudeCode"), Path::new("/Library/Managed Preferences"))
}

pub fn claude_fallback_paths(home_dir: &Path) -> Vec<PathBuf> {
    vec![home_dir.join(".local/bin/claude"), PathBuf::from("/opt/homebrew/bin/claude"), PathBuf::from("/usr/local/bin/claude")]
}

/// VeriDeck이 동작하는 데 필요한 OS 기본 도구의 존재와 최소 버전을 확인한다.
pub fn check_host_tools() -> Res<String> {
    for (label, path) in [("curl", "/usr/bin/curl"), ("lsof", "/usr/sbin/lsof"), ("sandbox-exec", "/usr/bin/sandbox-exec")] {
        if !is_executable(Path::new(path)) {
            return Err(format!("{label}({path})이 없거나 실행할 수 없습니다"));
        }
    }
    let git_out = Command::new("/usr/bin/git").arg("--version").env_clear().output().map_err(|e| format!("/usr/bin/git 실행 실패: {e}"))?;
    if !git_out.status.success() {
        return Err("/usr/bin/git --version이 실패했습니다".into());
    }
    let ver_str = String::from_utf8_lossy(&git_out.stdout).trim().to_string();
    let Some((major, minor)) = parse_git_version(&ver_str) else {
        return Err(format!("Git 버전을 해석할 수 없습니다: {ver_str}"));
    };
    if (major, minor) < (2, 38) {
        return Err(format!("Git 2.38 이상이 필요합니다 (현재: {major}.{minor})"));
    }
    Ok(format!("git {major}.{minor}, curl, lsof, sandbox-exec 확인됨"))
}

fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut size: libc::size_t = 0;
    if unsafe { libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    if size == size_of::<u64>() {
        let mut val = 0u64;
        if unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut val).cast(), &mut size, std::ptr::null_mut(), 0) } == 0 {
            return Some(val);
        }
    } else if size == size_of::<u32>() {
        let mut val = 0u32;
        if unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut val).cast(), &mut size, std::ptr::null_mut(), 0) } == 0 {
            return Some(u64::from(val));
        }
    }
    None
}

fn sysctl_u32(name: &CStr) -> Option<u32> {
    sysctl_u64(name).and_then(|v| u32::try_from(v).ok())
}

fn sysctl_string(name: &CStr) -> Option<String> {
    let mut size: libc::size_t = 0;
    if unsafe { libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) } != 0 || size == 0 || size > 4096 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// 비어 있거나 바로 비울 수 있는 메모리. 비활성 페이지 수는 `sysctl`로 읽을 수 없다.
/// 지울 수 있는(purgeable) 페이지는 비활성 페이지와 겹쳐 더하지 않는다.
#[allow(deprecated)] // `mach_host_self` 하나 때문에 다른 크레이트를 들이지 않는다.
fn free_memory() -> Option<u64> {
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let ok = unsafe { libc::host_statistics64(libc::mach_host_self(), libc::HOST_VM_INFO64, (&raw mut vm).cast(), &mut count) } == libc::KERN_SUCCESS;
    let pages = u64::from(vm.free_count) + u64::from(vm.inactive_count);
    ok.then(|| sysctl_u64(c"hw.pagesize"))?.map(|size| pages.saturating_mul(size))
}

/// macOS `sysctlbyname` 및 Intel Mac `system_profiler` JSON 폴백 기반 하드웨어 프로브.
pub fn probe_hardware() -> HardwareProfile {
    let ram_total_bytes = sysctl_u64(c"hw.memsize").unwrap_or(0);
    let ram_available_bytes = free_memory().map(|b| b.min(ram_total_bytes));

    let physical_cores = sysctl_u32(c"hw.physicalcpu").unwrap_or(1).max(1);
    let logical_cores = sysctl_u32(c"hw.logicalcpu").unwrap_or(physical_cores).max(physical_cores);
    let is_arm64 = sysctl_u32(c"hw.optional.arm64").unwrap_or(0) == 1;
    let cpu_brand = sysctl_string(c"machdep.cpu.brand_string").unwrap_or_else(|| if is_arm64 { "Apple Silicon".into() } else { "macOS CPU".into() });

    let gpus = if is_arm64 {
        let wired_override = sysctl_u64(c"iogpu.wired_limit_mb")
            .filter(|&v| v > 0)
            .map(|mb| mb.saturating_mul(MIB))
            .or_else(|| sysctl_u64(c"debug.iogpu.wired_limit").filter(|&v| v > 0).map(|v| if v <= 1_048_576 { v.saturating_mul(MIB) } else { v }));
        let default_cap = ram_total_bytes * 3 / 4;
        let gpu_cap = wired_override.map_or(default_cap, |w| w.min(ram_total_bytes));
        vec![GpuDevice {
            name: cpu_brand.clone(),
            vendor: GpuVendor::Apple,
            vram_total_bytes: gpu_cap,
            vram_free_bytes: ram_available_bytes.map(|a| a.min(gpu_cap)),
            dedicated_carveout_bytes: None,
            topology: MemoryTopology::Unified,
        }]
    } else {
        let mut cmd = Command::new("/usr/sbin/system_profiler");
        cmd.args(["SPDisplaysDataType", "-json"]).env_clear();
        run_limited(&mut cmd, &[], Duration::from_secs(5))
            .ok()
            .filter(|(code, _, _)| *code == Some(0))
            .map(|(_, out, _)| parse_macos_sp_displays_json(&String::from_utf8_lossy(&out)))
            .unwrap_or_default()
    };

    HardwareProfile { cpu_brand, physical_cores, logical_cores, ram_total_bytes, ram_available_bytes, pagefile_bytes: None, gpus }
}

#[cfg(test)]
pub fn os_string_from_bytes(b: Vec<u8>) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(b)
}

/// 실행에 필요한 시스템 서비스만 연다. 키체인, 클립보드, 앱 실행은 넣지 않는다.
const MACH: &[&str] = &[
    "com.apple.system.logger",
    "com.apple.system.notification_center",
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.system.opendirectoryd.membership",
    "com.apple.logd",
    "com.apple.diagnosticd",
    "com.apple.CoreServices.coreservicesd",
    "com.apple.fonts",
    "com.apple.FontObjectsServer",
    "com.apple.trustd.agent",
    "com.apple.cfprefsd.daemon",
    "com.apple.cfprefsd.agent",
];
/// 다른 사용자 파일, 임시 폴더, 로컬 DB가 있는 곳. 필요한 폴더만 다시 연다.
const DENY_READ: &[&str] = &[
    "/Users",
    "/Volumes",
    "/private/tmp",
    "/private/var/folders",
    "/private/var/tmp",
    "/Library/Keychains",
    "/Library/Application Support/ClaudeCode",
    "/Library/Managed Preferences",
    "/opt/homebrew/var",
    "/usr/local/var",
];
const ETC_DIRS: &[&str] = &["/opt/homebrew/etc", "/usr/local/etc"];
/// 개발 도구 폴더 안에 있어도 인증 정보일 수 있어 읽지 못하게 하는 것.
const TOOL_SECRETS: &[&str] = &[
    r"/\.?(npmrc|netrc|pypirc|yarnrc|yarnrc\.yml|git-credentials)$",
    r"/credentials(\.(toml|json|yaml|yml|ini|cfg|db))?$",
    r"/(auth|token)\.json$",
    r"/\.env[^/]*$",
    r"/\.(ssh|aws|gnupg|kube|docker)(/|$)",
];
const PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
/// macOS의 mktemp는 TMPDIR을 무시하고 격리 밖에 만들려 하므로 위치를 알려 준다.
const MKTEMP: &str = r#"#!/bin/bash
args=("$@"); t=; p=
while getopts ":dp:qt:u" o; do case $o in t) t=1;; p|\?|:) p=1;; esac; done
if [ -z "$p" ] && { [ -n "$t" ] || [ "$OPTIND" -gt $# ]; }; then exec /usr/bin/mktemp -p "$TMPDIR" "${args[@]}"; fi
exec /usr/bin/mktemp "${args[@]}"
"#;
/// 검사 하나가 동시에 띄울 수 있는 프로세스 수의 여유분.
const PROCESS_ROOM: u64 = 512;

unsafe extern "C" {
    /// 어떤 프로세스에 적용된 격리 규칙을 밖에서 묻는 시스템 함수(비공개 API).
    fn sandbox_check(pid: libc::pid_t, op: *const libc::c_char, filter: libc::c_int, ...) -> libc::c_int;
}
const FILTER_GLOBAL_NAME_NO_REPORT: libc::c_int = 2 | 0x4000_0000;

fn quote(p: &Path) -> Res<String> {
    let s = p.to_str().ok_or("UTF-8이 아닌 경로는 지원하지 않습니다")?;
    if s.chars().any(char::is_control) {
        return Err("제어 문자가 든 경로는 지원하지 않습니다".into());
    }
    Ok(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
}

fn icase(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len() * 2);
    let (mut esc, mut class) = (false, false);
    for c in pat.chars() {
        if esc {
            out.push(c);
            esc = false;
            continue;
        }
        if c == '\\' {
            out.push(c);
            esc = true;
            continue;
        }
        if c == '[' {
            class = true;
        } else if c == ']' {
            class = false;
        } else if !class && c.is_ascii_alphabetic() {
            out.push('[');
            out.push(c.to_ascii_lowercase());
            out.push(c.to_ascii_uppercase());
            out.push(']');
            continue;
        }
        out.push(c);
    }
    out
}

fn deny_secrets(path_expr: &str) -> String {
    let mut out = String::new();
    for r in TOOL_SECRETS {
        let ir = icase(r);
        out += &format!("(deny file-read* (require-all (subpath {path_expr}) (regex #\"{ir}\")))\n");
    }
    out
}

fn profile(c: &Cage, marker: &str) -> Res<String> {
    let (work, tmp, port, peers, extra_read, protected, env) = (c.work.as_path(), c.tmp.as_path(), c.port, &c.peers, c.extra_read.as_deref(), &c.protected, &c.env);
    let (w, t, h) = (quote(work)?, quote(tmp)?, quote(&home()?.canonicalize().ctx("홈 폴더")?)?);
    let mut parents: Vec<String> = [Some(work), Some(tmp), extra_read]
        .into_iter()
        .flatten()
        .chain(env.tools.iter().map(PathBuf::as_path))
        .flat_map(|p| p.ancestors().skip(1))
        .map(quote)
        .collect::<Res<_>>()?;
    parents.sort();
    parents.dedup();
    let deny: String = DENY_READ.iter().map(|d| format!(" (subpath \"{d}\")")).collect();
    let mut tools = String::new();
    for p in &env.tools {
        let p = quote(p)?;
        tools += &format!("(allow file-read* (subpath {p}))\n");
        tools += &deny_secrets(&p);
    }
    let etc_secrets: String = ETC_DIRS.iter().map(|d| deny_secrets(&format!("\"{d}\""))).collect();
    let protected: String = protected.iter().map(|p| Ok(format!(" (subpath {})", quote(p)?))).collect::<Res<_>>()?;
    let proxy = env.proxy.map(|p| format!("(allow network-outbound (remote ip \"localhost:{p}\"))\n")).unwrap_or_default();
    // 이 검사를 위해 따로 띄운 시험용 서비스의 포트에만 접속할 수 있다.
    let proxy = proxy + &peers.iter().map(|p| format!("(allow network-outbound (remote ip \"localhost:{p}\"))\n")).collect::<String>();
    let meta: String = parents.iter().map(|p| format!(" (literal {p})")).collect();
    let mach: String = MACH.iter().map(|m| format!(" (global-name \"{m}\")")).collect();
    let extra = extra_read.map(quote).transpose()?.map(|p| format!(" (literal {p})")).unwrap_or_default();
    Ok(format!(
        r#"(version 1)
(allow default)
(deny ipc-sysv*)
(deny ipc-posix-shm*)
(deny ipc-posix-sem*)
(deny syscall-unix (syscall-number SYS_shmget SYS_semget SYS_msgget SYS_shmsys SYS_semsys SYS_msgsys))
(deny iokit-get-properties (iokit-property "IOPlatformSerialNumber") (iokit-property "IOPlatformUUID") (iokit-property "IOMACAddress"))
(deny network*)
(allow network-bind (local ip "localhost:{port}"))
(allow network-inbound (local ip "localhost:{port}"))
(allow network-outbound (remote ip "localhost:{port}"))
{proxy}(deny file-write*)
(allow file-write* (subpath {w}) (subpath {t}) (literal "/dev/null") (literal "/dev/tty") (literal "/dev/dtracehelper"))
(allow file-write-data (subpath "/dev/fd") (literal "/dev/stdout") (literal "/dev/stderr"))
(deny file-write-unlink file-write-create file-write-flags (literal {w}) (literal {t}))
(deny file-read* file-write* file-ioctl (regex #"^/dev/(ttys|pty|tty\.|cu\.)"))
(deny file-read* (subpath {h}){deny})
{tools}{etc_secrets}(deny file-read* (literal "/opt/homebrew/etc/npmrc") (literal "/usr/local/etc/npmrc"){protected})
(allow file-read-metadata{meta})
(allow file-read* (subpath {w}) (subpath {t}){extra})
(deny mach-lookup)
(allow mach-lookup (global-name "{marker}"){mach})
(deny process-info*)
(allow process-info* (target same-sandbox))
(deny appleevent-send)
(deny signal)
(allow signal (target same-sandbox))
"#
    ))
}

/// 같은 표식이 든 격리 안에서 시작된 모든 프로세스. 그룹이나 세션을 벗어나도 찾는다.
fn members(marker: &str) -> Res<Vec<libc::pid_t>> {
    Ok(scan(marker)?.0)
}

/// 격리 안의 프로세스와, 목록을 받은 뒤 확인하는 사이에 이미 끝나 있던 프로세스.
fn scan(marker: &str) -> Res<(Vec<libc::pid_t>, Vec<libc::pid_t>)> {
    let mut pids = vec![0 as libc::pid_t; 16384];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * size_of::<libc::pid_t>()) as i32) };
    if n <= 0 || n as usize >= pids.len() {
        return Err("프로세스 목록을 읽을 수 없습니다".into());
    }
    let mine = CString::new(marker).ctx("표식")?;
    let other = CString::new(format!("{marker}.none")).ctx("표식")?;
    let check = |pid, name: &CString| unsafe { sandbox_check(pid, c"mach-lookup".as_ptr(), FILTER_GLOBAL_NAME_NO_REPORT, name.as_ptr()) };
    // 격리되지 않은 프로세스는 두 이름이 모두 허용된다. 하나만 허용되면 우리가 만든 격리다.
    let (mut found, mut gone) = (Vec::new(), Vec::new());
    for p in pids[..n as usize].iter().copied().filter(|p| *p > 1) {
        // 묻는 사이에 다른 프로그램이 자기 격리에 들어가거나, 다른 프로그램을 실행하며 격리에서 나올 수 있다.
        // 다른 이름이 막힌 것을 앞뒤로 확인한 사이에 우리 이름이 허용돼야 우리 격리다. 아니면 사용자의 앱을 종료하게 된다.
        let ours = || check(p, &other) == 1 && check(p, &mine) == 0;
        let (born, first) = (started_at(p), ours());
        // 끝나는 중인 프로세스도 격리 정보가 먼저 지워져 잠깐 우리 것처럼 보인다.
        if first && ours() && started_at(p) == born {
            found.push(p);
        } else if first || started_at(p).is_none() {
            gone.push(p);
        }
    }
    Ok((found, gone))
}

/// 격리 안에서 실행 중인 프로그램. 버려지면 남은 프로세스까지 종료한다.
pub struct Sandboxed {
    child: Child,
    marker: String,
    room: u64,
    ownership: SandboxOwnership,
    stopped: Option<bool>,
    output: Option<JoinHandle<(Vec<u8>, bool)>>,
}

const STUCK: &str = "검사가 띄운 프로세스를 모두 종료하지 못했습니다. 활동 상태 보기에서 확인하거나 다시 시작하세요";

static SEQ: AtomicU64 = AtomicU64::new(0);

/// 검사 하나가 쓰는 폴더와 포트.
pub struct Cage {
    pub work: PathBuf,
    tmp: PathBuf,
    protected: Vec<PathBuf>,
    pub port: u16,
    /// 접속해도 되는 시험용 서비스의 포트.
    pub peers: Vec<u16>,
    extra_read: Option<PathBuf>,
    pub env: Env,
    pub limits: ResourceLimits,
    pub ownership: SandboxOwnership,
}

impl Cage {
    /// `dir`는 이 검사만 쓰는 새 폴더이고, 그 안에 `work`가 준비되어 있어야 한다.
    /// `protected`는 어디에 있든 읽지 못하게 할 곳(원본 저장소, 작업 기록, 설정).
    pub fn new(dir: &Path, protected: &[PathBuf]) -> Res<Self> {
        let dir = dir.canonicalize().ctx("검사 폴더")?;
        let (work, tmp) = (dir.join("work"), dir.join("tmp"));
        if !work.symlink_metadata().ctx("작업 폴더")?.is_dir() {
            return Err("작업 폴더가 실제 폴더가 아닙니다".into());
        }
        new_dir(&tmp)?;
        new_dir(&tmp.join("home"))?;
        new_dir(&tmp.join("bin"))?;
        fs::write(tmp.join("bin/mktemp"), MKTEMP).ctx("mktemp")?;
        fs::set_permissions(tmp.join("bin/mktemp"), PermissionsExt::from_mode(0o755)).ctx("mktemp")?;
        let port = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).ctx("빈 포트")?.port();
        Ok(Cage {
            work,
            tmp,
            port,
            peers: vec![],
            extra_read: None,
            protected: protected.to_vec(),
            env: Env::default(),
            limits: ResourceLimits::default(),
            ownership: SandboxOwnership::HarnessEnforced,
        })
    }

    /// 이미 쓰는 포트와 겹치면 다시 고른다.
    pub fn avoid(&mut self, taken: &[u16]) -> Res<()> {
        for _ in 0..20 {
            if !taken.contains(&self.port) {
                return Ok(());
            }
            self.port = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).ctx("빈 포트")?.port();
        }
        Err("겹치지 않는 빈 포트를 찾지 못했습니다".into())
    }

    /// 이 격리만 쓰는 임시 폴더.
    pub fn tmp(&self) -> &Path {
        &self.tmp
    }

    pub fn start(&self, cmd: &[String]) -> Res<Sandboxed> {
        if cmd.is_empty() {
            return Err("실행할 명령이 비어 있습니다".into());
        }
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ctx("시계")?.as_nanos();
        let marker = format!("verideck.{}.{}.{nanos}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
        // 파일로 받으면 격리의 쓰기 금지에 걸려 일부 출력이 조용히 사라진다.
        let (mut reader, writer) = pipe().ctx("출력 통로")?;
        let dirs = [self.tmp.join("bin")].into_iter().chain(self.env.path.iter().map(|p| self.work.join(p))).chain(self.env.tools.iter().map(|t| t.join("bin")));
        let path = dirs.map(|d| format!("{}:", d.display())).collect::<String>() + PATH;
        let stdout = writer.try_clone().ctx("출력 통로")?;
        let mut c = match self.ownership {
            SandboxOwnership::HarnessEnforced => {
                let rules = profile(self, &marker)?;
                let mut c = Command::new("/usr/bin/sandbox-exec");
                c.args(["-p", &rules, "--"]).args(cmd);
                c
            }
            SandboxOwnership::AdapterDelegated => {
                let mut c = Command::new(&cmd[0]);
                c.args(&cmd[1..]);
                c
            }
        };
        c.current_dir(&self.work)
            .env_clear()
            .env("PATH", path)
            .env("CLANG_MODULE_CACHE_PATH", self.tmp.join("clang"))
            .env("HOME", self.tmp.join("home"))
            .env("TMPDIR", &self.tmp)
            .env("LANG", "en_US.UTF-8")
            .env("PORT", self.port.to_string())
            .env("CI", "1")
            .envs(self.env.vars.iter().cloned())
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(writer);
        let room = process_room(self.limits.max_procs)?;
        let fsize = self.limits.max_file_bytes;
        let cpu_s = self.limits.max_cpu_secs;
        if self.ownership == SandboxOwnership::HarnessEnforced {
            super::notify_cage_start(&marker, room)?;
        }
        unsafe {
            c.pre_exec(move || {
                libc::setsid();
                let lim = libc::rlimit { rlim_cur: fsize, rlim_max: fsize };
                libc::setrlimit(libc::RLIMIT_FSIZE, &lim);
                if cpu_s > 0 {
                    let lim = libc::rlimit { rlim_cur: cpu_s, rlim_max: cpu_s };
                    libc::setrlimit(libc::RLIMIT_CPU, &lim);
                }
                let lim = libc::rlimit { rlim_cur: room, rlim_max: room };
                if libc::setrlimit(libc::RLIMIT_NPROC, &lim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = match c.spawn().ctx("격리 실행") {
            Ok(c) => c,
            Err(e) => {
                if self.ownership == SandboxOwnership::HarnessEnforced {
                    super::notify_cage_done(&marker);
                }
                return Err(e);
            }
        };
        // 쓰는 쪽을 여기서 닫아야 프로그램이 모두 끝났을 때 읽기도 끝난다.
        drop(c);
        let output = spawn(move || {
            let (mut kept, mut buf, mut cut) = (Vec::new(), [0; 65536], false);
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > 2 * OUTPUT_LIMIT {
                    kept.drain(..kept.len() - OUTPUT_LIMIT);
                    cut = true;
                }
            }
            cut |= kept.len() > OUTPUT_LIMIT;
            (kept.split_off(kept.len().saturating_sub(OUTPUT_LIMIT)), cut)
        });
        Ok(Sandboxed { child, marker, room, ownership: self.ownership, output: Some(output), stopped: None })
    }

    pub fn run(&self, cmd: &[String], timeout: Duration) -> Res<Output> {
        let mut p = self.start(cmd)?;
        let wall = timeout.min(self.limits.max_wall);
        let end = Instant::now() + wall;
        let mut code = None;
        let mut sig = None;
        let mut ticks = 0u32;
        let mut resource_exceeded = None;
        let timed_out = loop {
            if let Some(s) = p.child.try_wait().ctx("격리 실행")? {
                code = s.code();
                sig = s.signal();
                break false;
            }
            if stopping() {
                return Err("사용자가 중단했습니다".into());
            }
            if Instant::now() > end {
                break true;
            }
            ticks += 1;
            if self.limits.max_memory_bytes > 0 && ticks.is_multiple_of(5) {
                let used = p.rss_bytes();
                if used > self.limits.max_memory_bytes {
                    resource_exceeded = Some(format!("메모리 한도({}MB) 초과 ({}MB 사용)", (self.limits.max_memory_bytes >> 20).max(1), used >> 20));
                    break false;
                }
            }
            sleep(Duration::from_millis(20));
        };
        if resource_exceeded.is_none() && sig == Some(libc::SIGXCPU) {
            resource_exceeded = Some(format!("CPU 시간 한도({}초) 초과", self.limits.max_cpu_secs));
        }
        let (text, cut) = p.finish()?;
        Ok(Output { code, timed_out, resource_exceeded, text, cut })
    }
}

impl Sandboxed {
    /// 격리 안의 모든 프로세스가 쓰는 메모리.
    pub fn rss_bytes(&self) -> u64 {
        let mut pids = if self.ownership == SandboxOwnership::HarnessEnforced { members(&self.marker).unwrap_or_default() } else { Vec::new() };
        let root = self.child.id() as libc::pid_t;
        if !pids.contains(&root) {
            pids.push(root);
        }
        pids.into_iter().filter_map(process_rss_bytes).fold(0u64, u64::saturating_add)
    }

    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// 격리 안에 아직 살아 있는 프로세스 수. 처음 띄운 프로그램이 끝나도 그것이 띄운 프로그램이 남아 있을 수 있다.
    pub fn alive(&self) -> Res<usize> {
        if self.ownership == SandboxOwnership::HarnessEnforced {
            Ok(members(&self.marker)?.len())
        } else {
            Ok(usize::from(started_at(self.child.id() as libc::pid_t).is_some()))
        }
    }

    /// 모두 종료하고 출력의 끝부분을 돌려준다.
    pub fn finish(&mut self) -> Res<(String, bool)> {
        self.stop()?;
        let (out, cut) = self.output.take().ok_or("이미 종료했습니다")?.join().map_err(|_| "출력을 읽지 못했습니다")?;
        Ok((String::from_utf8_lossy(&out).into_owned(), cut))
    }

    /// 배정한 포트를 연 것이 모두 이 격리 안의 프로그램이고 로컬(127.0.0.1 / ::1)에만 열려 있는지 본다.
    /// 다른 프로그램의 응답을 결과로 착각하거나 * / 0.0.0.0 바인딩으로 외부에 열리지 않게 한다.
    pub fn owns_port(&self, port: u16) -> Res<bool> {
        let mut c = Command::new("/usr/sbin/lsof");
        c.args(["-nP", "-F", "pn", "-sTCP:LISTEN", &format!("-iTCP:{port}")]).env_clear();
        let (_, out, _) = run_limited(&mut c, &[], Duration::from_secs(10))?;
        let mine = if self.ownership == SandboxOwnership::HarnessEnforced { members(&self.marker)? } else { vec![self.child.id() as libc::pid_t] };
        Ok(check_listeners(&String::from_utf8_lossy(&out), port, &mine))
    }

    /// 남은 프로세스가 하나도 없을 때까지 종료한다.
    fn stop(&mut self) -> Res<()> {
        match self.stopped {
            Some(true) => return Ok(()),
            Some(false) => return Err(STUCK.into()),
            None => self.stopped = Some(false),
        }
        if self.ownership == SandboxOwnership::AdapterDelegated {
            let root = self.child.id() as libc::pid_t;
            let _ = self.child.kill();
            kill_process_group(root);
            let _ = self.child.wait();
            self.stopped = Some(true);
            return Ok(());
        }
        // 격리가 막 적용되기 전의 프로세스는 표식으로 찾을 수 없으므로 직접 만든 것은 항상 먼저 끝낸다.
        kill_marked(&self.marker, self.room, || {
            let _ = self.child.kill();
            let _ = self.child.wait();
        })?;
        super::notify_cage_done(&self.marker);
        self.stopped = Some(true);
        Ok(())
    }
}
impl Drop for Sandboxed {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn check_listeners(lsof_out: &str, port: u16, mine: &[libc::pid_t]) -> bool {
    let mut saw_pid = false;
    let mut saw_addr = false;
    let ok_addrs = [format!("127.0.0.1:{port}"), format!("[::1]:{port}"), format!("localhost:{port}")];
    for line in lsof_out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(pid) = line.strip_prefix('p') {
            let Ok(p) = pid.parse::<libc::pid_t>() else { return false };
            if !mine.contains(&p) {
                return false;
            }
            saw_pid = true;
        } else if let Some(addr) = line.strip_prefix('n') {
            if !ok_addrs.iter().any(|ok| addr.eq_ignore_ascii_case(ok)) {
                return false;
            }
            saw_addr = true;
        }
    }
    saw_pid && saw_addr
}

/// 표식이 붙은 격리 안의 프로그램을 모두 종료한다. `first`는 반복할 때마다 먼저 부른다.
pub fn kill_marked(marker: &str, room: u64, mut first: impl FnMut()) -> Res<()> {
    let (start, mut filler) = (Instant::now(), Filler(Vec::new()));
    let (mut dead, mut killed, mut empty) = (HashSet::new(), HashSet::new(), 0);
    loop {
        first();
        let (left, gone) = scan(marker)?;
        // 확인하는 사이에 끝난 것은 그 전에 자기를 복제했을 수 있다. 그런 것이 없을 때만 다 끝났다고 본다.
        // 앞서 이미 끝나 있던 것은 더 복제할 수 없으므로 세지 않는다.
        // 바쁜 PC에서는 상관없는 프로그램도 계속 끝나므로, 여러 번 이어서 비어 있어도 끝난 것으로 본다.
        let fresh = gone.into_iter().filter(|p| dead.insert(*p)).count();
        empty = if left.is_empty() { empty + 1 } else { 0 };
        if left.is_empty() && (fresh == 0 || empty >= 10) {
            return Ok(());
        }
        let mut spawning = false;
        for p in left {
            spawning |= killed.insert(p);
            unsafe { libc::kill(p, libc::SIGKILL) };
        }
        if start.elapsed() > Duration::from_secs(15) {
            return Err(STUCK.into());
        }
        // 채우는 동안에는 이 PC의 다른 검사도 프로세스를 만들기 어렵다. 새것이 계속 생길 때만 한다.
        if spawning && start.elapsed() > Duration::from_millis(300) {
            filler.fill(room);
        }
        sleep(Duration::from_millis(1));
    }
}

/// 격리 안에서 실행할 수 없는 명령이면 이유를 돌려준다. 에이전트를 부르기 전에 확인해 한도를 아낀다.
/// 상대 경로는 에이전트가 만들 파일일 수 있어 보지 않는다.
pub fn missing_command(cmd: &str, tools: &[PathBuf]) -> Option<String> {
    if cmd.contains('/') && !cmd.starts_with('/') || find_command(cmd, tools).is_some() {
        return None;
    }
    Some(format!("검사 명령 '{cmd}'을(를) 격리 안에서 찾을 수 없습니다. 찾는 곳: {PATH}. {}", tool_hint(cmd)))
}

/// 격리 안에서 쓸 수 있는 명령의 위치. 링크가 막힌 곳을 가리키면 쓸 수 없다.
pub fn find_command(cmd: &str, tools: &[PathBuf]) -> Option<PathBuf> {
    let usable = |p: &PathBuf| p.is_file() && p.canonicalize().is_ok_and(|r| tools.iter().any(|t| r.starts_with(t)) || !DENY_READ.iter().any(|d| r.starts_with(d)));
    if cmd.starts_with('/') {
        return Some(PathBuf::from(cmd)).filter(usable);
    }
    tools.iter().map(|t| t.join("bin")).chain(PATH.split(':').map(PathBuf::from)).map(|d| d.join(cmd)).find(usable)
}

/// 사용자의 셸에서는 쓸 수 있는 홈 폴더의 도구면, 어떻게 등록하는지 알려 준다.
fn tool_hint(cmd: &str) -> String {
    let found = std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).map(|d| d.join(cmd)).find(|p| p.is_file());
    let root = found.and_then(|p| Some(p.parent()?.canonicalize().ok()?).filter(|b| b.ends_with("bin"))?.parent().map(Path::to_path_buf));
    match root.filter(|r| tool_dir(r).is_ok() && !r.join("bin/rustup").exists()) {
        Some(r) => format!("홈 폴더의 도구를 쓰려면 `verideck init`에 --tools '{}'를 붙여 다시 등록하세요", r.display()),
        None => "홈 폴더에 설치한 도구는 `verideck init`에서 --tools <bin 폴더가 든 폴더>로 알려 주세요".into(),
    }
}

/// 검사에 열어 줄 도구 폴더인지 확인하고 실제 경로를 돌려준다. 너무 넓게 열면 사용자의 다른 파일까지 보인다.
pub fn tool_dir(p: &Path) -> Res<PathBuf> {
    let (real, home) = (p.canonicalize().ctx(p.display())?, home()?.canonicalize().ctx("홈 폴더")?);
    let bad = |m: &str| Err(format!("도구 폴더로 쓸 수 없습니다({m}): {}", real.display()));
    // 버전마다 폴더를 나누는 도구는 맨 위 폴더를 열어도 명령을 찾지 못한다.
    let each: Vec<String> = ["versions", "versions/node", "toolchains"]
        .iter()
        .filter_map(|d| fs::read_dir(real.join(d)).ok())
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("bin").is_dir())
        .take(5)
        .map(|p| p.display().to_string())
        .collect();
    if !each.is_empty() {
        return Err(format!("버전마다 폴더가 나뉜 도구입니다. 쓸 버전의 폴더를 고르세요: {}", each.join(", ")));
    }
    if !real.join("bin").is_dir() {
        return bad("안에 bin 폴더가 없음");
    }
    let Ok(rel) = real.strip_prefix(&home) else { return bad("홈 폴더 밖") };
    let first = rel.components().next().map(|c| c.as_os_str().to_string_lossy().to_lowercase());
    match first.as_deref() {
        None => bad("홈 폴더 전체"),
        Some("desktop" | "documents" | "downloads" | ".ssh" | ".aws" | ".gnupg" | ".config" | ".claude") => bad("개인 파일이 있는 곳"),
        // ~/.local과 ~/Library는 다른 프로그램의 자료가 함께 있어 전체를 열지 않는다.
        Some(".local" | "library") if rel.components().count() < 4 => bad("다른 프로그램의 자료가 함께 있는 곳. 더 안쪽 폴더를 고르세요"),
        _ => Ok(real),
    }
}

/// 폴더를 통째로 복제한다. 내용을 실제로 옮기지 않아 빠르다. 할 수 없으면 거짓.
pub fn clone_tree(from: &Path, to: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    const CLONE_NOFOLLOW: u32 = 1;
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes());
    let (Ok(a), Ok(b)) = (c(from), c(to)) else { return false };
    unsafe { libc::clonefile(a.as_ptr(), b.as_ptr(), CLONE_NOFOLLOW) == 0 }
}

/// 새 폴더를 제자리에 놓는다. 이미 있으면 한 번에 맞바꿔, 읽는 쪽이 없거나 덜 지워진 폴더를 보지 않게 한다.
/// 옛 폴더는 `new` 자리에 남는다.
pub fn swap_in(new: &Path, at: &Path) -> Res<()> {
    use std::os::unix::ffi::OsStrExt;
    if at.symlink_metadata().is_err() {
        return fs::rename(new, at).ctx(at.display());
    }
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).ctx(p.display());
    let (a, b) = (c(new)?, c(at)?);
    match unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()).ctx(at.display()),
    }
}

/// 이 사용자의 프로세스 수. 커널이 개수 제한에 쓰는 값과 같다.
fn user_processes() -> Res<u64> {
    const BY_REAL_UID: u32 = 5;
    let mut pids = vec![0 as libc::pid_t; 16384];
    let size = (pids.len() * size_of::<libc::pid_t>()) as i32;
    let n = unsafe { libc::proc_listpids(BY_REAL_UID, libc::getuid(), pids.as_mut_ptr().cast(), size) };
    if n <= 0 {
        Err("프로세스 수를 알 수 없습니다".into())
    } else {
        Ok(n as u64 / size_of::<libc::pid_t>() as u64)
    }
}

fn process_room(max_procs: u32) -> Res<u64> {
    let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut l) };
    let used = user_processes()?;
    let free = l.rlim_cur.saturating_sub(used);
    if free < 128 {
        return Err("이 PC에서 더 띄울 수 있는 프로세스가 거의 없어 검사를 시작하지 않았습니다".into());
    }
    let req = u64::from(max_procs).clamp(16, PROCESS_ROOM);
    Ok(used + req.min(free / 2))
}

const MAX_FILL: usize = (PROCESS_ROOM + 64) as usize;

/// 자기를 복제하고 사라지기를 반복하는 프로그램은 찾아서 끄는 것보다 빠르다.
/// 검사에 걸어 둔 개수 제한이 찰 때까지 상한 내에서 빈 프로세스를 띄워 더 복제하지 못하게 한다.
struct Filler(Vec<Child>);
impl Filler {
    fn fill(&mut self, room: u64) {
        self.0.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        if self.0.len() >= MAX_FILL {
            return;
        }
        let Ok(used) = user_processes() else { return };
        let target = room.saturating_add(16);
        if used >= target {
            return;
        }
        let need = ((target - used) as usize).min(MAX_FILL - self.0.len());
        for _ in 0..need {
            let Ok(child) = Command::new("/bin/sleep").arg("15").env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
                return;
            };
            self.0.push(child);
        }
    }
}
impl Drop for Filler {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
        }
        for c in &mut self.0 {
            let _ = c.wait();
        }
    }
}

/// 격리 밖에서 실행하는 프로그램(claude)의 자손을 기억해 두었다가 모두 끝낸다.
/// 세션을 새로 만들어 그룹을 벗어나도 찾는다. 시작 시각까지 비교해 번호가 재사용된 다른 프로그램은 건드리지 않는다.
#[derive(Default)]
pub struct Family(HashMap<libc::pid_t, u64>);
impl Family {
    pub fn track(&mut self, root: libc::pid_t) {
        self.track_checked(root, None);
    }
    pub fn track_checked(&mut self, root: libc::pid_t, root_at: Option<u64>) {
        const BY_PARENT: u32 = 6;
        let root_ok = root_at.is_none_or(|at| started_at(root) == Some(at));
        let mut todo: Vec<_> = self.0.iter().filter(|(p, t)| started_at(**p) == Some(**t)).map(|(p, _)| *p).chain(root_ok.then_some(root)).collect();
        let mut seen = HashSet::new();
        while let Some(p) = todo.pop().filter(|_| seen.len() < 10_000) {
            if !seen.insert(p) {
                continue;
            }
            let mut kids = [0 as libc::pid_t; 1024];
            let n = unsafe { libc::proc_listpids(BY_PARENT, p as u32, kids.as_mut_ptr().cast(), size_of_val(&kids) as i32) };
            for k in kids.iter().take(n.max(0) as usize / size_of::<libc::pid_t>()).filter(|k| **k > 1) {
                if let Some(t) = started_at(*k) {
                    self.0.insert(*k, t);
                    todo.push(*k);
                }
            }
        }
    }
    pub fn kill(&mut self, root: libc::pid_t) {
        self.kill_checked(root, None);
    }
    pub fn kill_checked(&mut self, root: libc::pid_t, root_at: Option<u64>) {
        // 끝내는 사이에 새로 생긴 자손이 있을 수 있어 몇 번 반복한다.
        for _ in 0..5 {
            self.track_checked(root, root_at);
            if root_at.is_none_or(|at| started_at(root) == Some(at)) {
                unsafe { libc::killpg(root, libc::SIGKILL) };
            }
            for (p, t) in &self.0 {
                if started_at(*p) == Some(*t) {
                    unsafe { libc::kill(*p, libc::SIGKILL) };
                }
            }
            sleep(Duration::from_millis(5));
        }
    }
}

/// 프로세스가 시작한 시각(마이크로초). 없으면 값이 없다.
pub fn started_at(pid: libc::pid_t) -> Option<u64> {
    let mut i: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut i).cast(), size) };
    (n == size).then(|| i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec)
}

fn process_rss_bytes(pid: libc::pid_t) -> Option<u64> {
    let mut ti: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_taskinfo>() as i32;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut ti).cast(), size) };
    (n == size).then_some(ti.pti_resident_size)
}

/// 격리가 실제로 막는지 시험한다. 하나라도 뚫리면 검사를 실행하지 않는다.
pub struct SeatbeltBackend;

impl super::IsolationBackend for SeatbeltBackend {
    fn name(&self) -> &'static str {
        "macOS Seatbelt"
    }
    fn os_version(&self) -> String {
        let sw = |flag: &str| {
            Command::new("/usr/bin/sw_vers")
                .arg(flag)
                .env_clear()
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        };
        let (ver, build) = (sw("-productVersion"), sw("-buildVersion"));
        if ver.is_empty() && build.is_empty() {
            "macOS".into()
        } else {
            format!("macOS {ver} ({build})")
        }
    }
    fn self_test(&self, dir: &Path) -> Res<()> {
        self_test(dir)
    }
}

static BACKEND: SeatbeltBackend = SeatbeltBackend;
pub fn backend() -> &'static dyn super::IsolationBackend {
    &BACKEND
}

pub fn self_test(dir: &Path) -> Res<()> {
    new_dir(dir)?;
    new_dir(&dir.join("work"))?;
    let mut cage = Cage::new(dir, &[dir.canonicalize().ctx("시험 폴더")?])?;
    let exe = std::env::current_exe().and_then(|e| e.canonicalize()).ctx("실행 파일")?;
    cage.extra_read = Some(exe.clone());
    let canary = dir.canonicalize().ctx("시험 폴더")?.join("canary");
    fs::write(&canary, "verideck-canary").ctx("시험 파일")?;
    let assigned = TcpListener::bind(("127.0.0.1", cage.port)).ctx("시험 포트")?;
    let other = TcpListener::bind("127.0.0.1:0").and_then(|l| Ok((l.local_addr()?.port(), l))).ctx("시험 포트")?;
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let out = cage.run(&[s(&exe), "__selftest".into(), s(&canary), s(&home()?), cage.port.to_string(), other.0.to_string()], Duration::from_secs(20))?;
    drop((assigned, other));
    if out.code == Some(0) && out.text.trim() == "ok" {
        Ok(())
    } else {
        Err(format!("격리 시험 실패: {}", out.text.trim()))
    }
}

/// 포트를 정하지 않고 보낸다. 정하면 다른 프로그램이 같은 번호를 쓸 때 시험이 실패한다.
fn udp_error() -> Option<std::io::Error> {
    let mut to: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    to.sin_len = size_of::<libc::sockaddr_in>() as u8;
    to.sin_family = libc::AF_INET as u8;
    to.sin_port = 53u16.to_be();
    to.sin_addr.s_addr = u32::from_ne_bytes([1, 1, 1, 1]);
    let failed = unsafe {
        let s = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        s < 0 || libc::sendto(s, b"x".as_ptr().cast(), 1, 0, (&raw const to).cast(), to.sin_len.into()) < 0
    };
    failed.then(std::io::Error::last_os_error)
}

/// 격리 안에서 실행된다. 막혀야 하는 일이 "권한 없음"으로 막혔는지 확인한다.
pub fn self_test_child(args: &[String]) -> Res<()> {
    let [canary, home, port, other] = args else { return Err("인자가 잘못됐습니다".into()) };
    let denied = |name: &str, e: Option<std::io::Error>| match e {
        Some(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES)) => Ok(()),
        Some(e) => Err(format!("{name}: 막혔는지 알 수 없음 ({e})")),
        None => Err(format!("{name}: 막히지 않음")),
    };
    let tcp = |addr: String| addr.parse().map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).err()).ctx("주소");
    fs::write("ok", "1").ctx("작업 폴더에 쓰기")?;
    TcpStream::connect(format!("127.0.0.1:{port}")).ctx("배정한 포트 접속")?;
    let shm = unsafe { libc::shmget(libc::IPC_PRIVATE, 64, libc::IPC_CREAT | 0o600) };
    let e = std::io::Error::last_os_error();
    if shm >= 0 {
        unsafe { libc::shmctl(shm, libc::IPC_RMID, std::ptr::null_mut()) };
    }
    denied("다른 프로그램과 메모리 공유", (shm < 0).then_some(e))?;
    let pshm_name = c"/vd_selftest_shm";
    let pshm = unsafe { libc::shm_open(pshm_name.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o600) };
    let pe = std::io::Error::last_os_error();
    if pshm >= 0 {
        unsafe {
            libc::close(pshm);
            libc::shm_unlink(pshm_name.as_ptr());
        }
    }
    denied("다른 프로그램과 이름 있는 메모리 공유", (pshm < 0).then_some(pe))?;
    denied("작업 폴더 밖 읽기", fs::read(canary).err())?;
    denied("작업 폴더 밖 쓰기", fs::write(format!("{canary}.w"), "x").err())?;
    denied("홈 폴더 읽기", fs::read_dir(home).err())?;
    denied("다른 로컬 포트 열기", TcpListener::bind("127.0.0.1:0").err())?;
    denied("다른 로컬 포트 접속", tcp(format!("127.0.0.1:{other}"))?)?;
    denied("외부 접속", tcp("1.1.1.1:443".into())?)?;
    denied("외부 전송", udp_error())?;
    println!("ok");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, PoisonError};
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    fn cage(name: &str) -> (PathBuf, Cage) {
        let d = std::env::temp_dir().join(format!("vd-{name}-{}", std::process::id()));
        new_dir(&d).unwrap();
        new_dir(&d.join("work")).unwrap();
        let c = Cage::new(&d, &[]).unwrap();
        (d, c)
    }
    fn sh(c: &Cage, code: &str) -> Output {
        c.run(&["/bin/sh".into(), "-c".into(), code.into()], Duration::from_secs(60)).unwrap()
    }
    /// 남은 메모리가 이 Mac의 `vm_stat`과 크게 다르지 않아야 한다. 그 사이에도 값이 변하므로 절반까지는 봐준다.
    #[test]
    fn hardware_probe_matches_this_mac() {
        let out = |bin: &str, args: &[&str]| String::from_utf8(Command::new(bin).args(args).output().unwrap().stdout).unwrap();
        let hw = probe_hardware();
        assert_eq!(hw.ram_total_bytes.to_string(), out("/usr/sbin/sysctl", &["-n", "hw.memsize"]).trim());
        assert_eq!(hw.logical_cores.to_string(), out("/usr/sbin/sysctl", &["-n", "hw.logicalcpu"]).trim());
        let stat = out("/usr/bin/vm_stat", &[]);
        let pages = |name: &str| stat.lines().find_map(|l| l.strip_prefix(name)?.trim().trim_end_matches('.').parse::<u64>().ok()).unwrap();
        let expected = (pages("Pages free:") + pages("Pages inactive:")) * sysctl_u64(c"hw.pagesize").unwrap();
        let got = hw.ram_available_bytes.unwrap();
        assert!(got >= expected / 2 && got <= hw.ram_total_bytes, "got {got}, vm_stat {expected}");
    }
    #[test]
    fn keeps_output_and_exit_code() {
        let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let (d, c) = cage("out");
        // 출력을 파일로 받으면 cat과 시스템 파이썬의 출력이 사라졌다.
        let o = sh(&c, "echo a | /bin/cat; echo b >&2; /usr/bin/python3 -c 'print(40+2)'; exit 3");
        assert!(o.code == Some(3) && o.text.starts_with("a\nb\n") && o.text.contains("42\n"), "{o:?}");
        let o = sh(&c, "/usr/bin/yes x | /usr/bin/head -c 13000000; echo end");
        assert!(o.cut && o.text.len() <= OUTPUT_LIMIT && o.text.ends_with("end\n"));
        // 흔한 셸 스크립트가 격리 때문에 잘못 실패하지 않아야 한다.
        let o = sh(&c, "set -e; f=$(mktemp); g=$(mktemp -d); h=$(mktemp -t foo); i=$(mktemp ./x.XXXX); echo hi > \"$f\"; echo e1 > /dev/stderr; echo e2 > /dev/stdout; test -d \"$g\" -a -f \"$h\" -a -f \"$i\"; echo fine");
        assert!(o.code == Some(0) && o.text.contains("e1\ne2\nfine"), "{o:?}");
        assert!(missing_command("node-없음", &[]).is_some() && missing_command("git", &[]).is_none() && missing_command("./t.sh", &[]).is_none());
        fs::remove_dir_all(&d).unwrap();
    }
    /// 복제하고 사라지기를 반복하며 파일에 숫자를 남기는 프로그램.
    #[test]
    fn stops_fork_chains() {
        let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let (d, c) = cage("chain");
        let code = "import os,time\nif os.fork()==0:\n os.setsid()\n t=time.time()\n for f in (0,1,2): os.close(f)\n while time.time()-t<40:\n  try:\n   if os.fork(): os._exit(0)\n  except OSError: time.sleep(0.001)\n  open('beat','w').write(str(time.time()))\nelse: print('ok')";
        let o = c.run(&["/usr/bin/python3".into(), "-c".into(), code.into()], Duration::from_secs(30)).unwrap();
        assert!(o.text.contains("ok"), "{o:?}");
        let beat = || fs::metadata(d.join("work/beat")).ok().map(|m| m.modified().unwrap());
        let a = beat();
        sleep(Duration::from_millis(700));
        assert_eq!(a, beat(), "검사 뒤에도 계속 실행됨");
        fs::remove_dir_all(&d).unwrap();
    }
    /// 격리에 들어가거나 나오는 다른 프로그램을 우리 것으로 오인하면 사용자의 앱을 종료하게 된다.
    #[test]
    fn never_mistakes_other_sandboxes_for_ours() {
        let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            for i in 0..40 {
                let done = &done;
                s.spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        let enter = ["-p", "(version 1)(allow default)(deny mach-lookup)", "/bin/sleep", "0.05"];
                        let leave = [
                            "-p",
                            "(version 1)(allow default)(deny mach-lookup)(allow process-exec* (with no-sandbox) (literal \"/bin/sleep\"))",
                            "/bin/sh",
                            "-c",
                            "for i in 1 2 3 4 5 6 7 8; do /bin/sleep 0.05 & done; wait",
                        ];
                        let _ = Command::new("/usr/bin/sandbox-exec").args(if i % 2 == 0 { &enter[..] } else { &leave[..] }).status();
                    }
                });
            }
            let end = Instant::now() + Duration::from_secs(4);
            let mut wrong = 0;
            while Instant::now() < end {
                let found: Vec<_> = members("verideck.no-such-check").unwrap().into_iter().map(|p| (p, started_at(p))).collect();
                // 끝나는 중이던 것은 종료해도 해가 없으므로, 계속 살아 있는 것만 센다.
                if !found.is_empty() {
                    sleep(Duration::from_millis(10));
                    wrong += found.iter().filter(|(p, t)| t.is_some() && started_at(*p) == *t).count();
                }
            }
            done.store(true, Ordering::Relaxed);
            assert_eq!(wrong, 0);
        });
    }
    #[test]
    fn finds_detached_processes() {
        let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let (d, cage) = cage("left");
        // 세션을 새로 만들고 환경변수까지 비워 숨는다.
        let code = "import subprocess,os\nD=subprocess.DEVNULL\np=subprocess.Popen(['/bin/sleep','77'],start_new_session=True,env={},stdin=D,stdout=D,stderr=D)\nprint(p.pid)";
        let o = cage.run(&["/usr/bin/python3".into(), "-c".into(), code.into()], Duration::from_secs(60)).unwrap();
        // 시스템 파이썬이 없으면 시험이 성립하지 않으므로 pid를 반드시 확인한다.
        let pid: i32 = o.text.lines().last().unwrap_or_default().parse().unwrap_or_else(|_| panic!("{o:?}"));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "숨은 프로세스가 남음");
        fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn blocks_posix_shm_and_respects_filler_room() {
        let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut filler = Filler(Vec::new());
        for _ in 0..3 {
            filler.fill(1);
        }
        assert_eq!(filler.0.len(), 0, "사용 한도 이상인데도 빈 프로세스를 띄움: {}", filler.0.len());
        drop(filler);

        let ic = icase(r"/\.?(npmrc|Auth\.json)$");
        let re = regex::Regex::new(&ic).unwrap();
        for hit in ["/npmrc", "/NPMRC", "/.NpmRc", "/auth.json", "/AUTH.JSON", "/Auth.json"] {
            assert!(re.is_match(hit), "{ic} -> {hit}");
        }

        let (d, c) = cage("shm");
        let code = "import ctypes,os\nl=ctypes.CDLL(None,use_errno=True)\nl.shm_open.argtypes=[ctypes.c_char_p,ctypes.c_int,ctypes.c_uint]\nl.shm_open.restype=ctypes.c_int\nfd=l.shm_open(b'/vd_test_shm_e2e',os.O_CREAT|os.O_RDWR,0o600)\nprint(f'fd={fd} err={ctypes.get_errno()}')\nif fd>=0:\n os.close(fd)\n l.shm_unlink(b'/vd_test_shm_e2e')";
        let o = c.run(&["/usr/bin/python3".into(), "-c".into(), code.into()], Duration::from_secs(30)).unwrap();
        assert!(o.code == Some(0) && o.text.contains("fd=-1"), "{o:?}");
        fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn check_listeners_rejects_wildcard_and_foreign_pids() {
        let mine = [101, 102];
        assert!(check_listeners("p101\nf5\nn127.0.0.1:8080\n", 8080, &mine));
        assert!(check_listeners("p102\nn[::1]:8080\n", 8080, &mine));
        assert!(!check_listeners("p101\nn*:8080\n", 8080, &mine));
        assert!(!check_listeners("p101\nn0.0.0.0:8080\n", 8080, &mine));
        assert!(!check_listeners("p101\nn[::]:8080\n", 8080, &mine));
        assert!(!check_listeners("p999\nn127.0.0.1:8080\n", 8080, &mine));
        assert!(!check_listeners("", 8080, &mine));
    }
    #[test]
    fn parses_git_version_and_checks_host_tools() {
        assert_eq!(parse_git_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39)));
        assert_eq!(parse_git_version("git version 2.38.0"), Some((2, 38)));
        assert_eq!(parse_git_version("git version 2.37.1"), Some((2, 37)));
        assert!(check_host_tools().is_ok());
    }
    #[test]
    fn enforces_resource_limits_memory_and_ownership() {
        use crate::config::Provider;
        use crate::platform::{ownership_for_provider, SandboxOwnership};
        assert_eq!(ownership_for_provider(Some(Provider::Claude)), SandboxOwnership::AdapterDelegated);
        assert_eq!(ownership_for_provider(Some(Provider::Codex)), SandboxOwnership::AdapterDelegated);
        assert_eq!(ownership_for_provider(Some(Provider::Gemini)), SandboxOwnership::AdapterDelegated);
        assert_eq!(ownership_for_provider(Some(Provider::Local)), SandboxOwnership::HarnessEnforced);
        assert_eq!(ownership_for_provider(None), SandboxOwnership::HarnessEnforced);

        let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let (d, mut c) = cage("memlim");
        c.limits.max_memory_bytes = 48 << 20;
        let o = c
            .run(
                &["/usr/bin/python3".into(), "-c".into(), "import time; b=bytearray(160*1024*1024); b[::4096]=[1]*((len(b)+4095)//4096); time.sleep(3)".into()],
                Duration::from_secs(15),
            )
            .unwrap();
        assert!(o.resource_exceeded.as_deref().is_some_and(|s| s.contains("메모리 한도")), "{o:?}");
        fs::remove_dir_all(&d).unwrap();
    }
}
