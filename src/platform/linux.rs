//! Linux 격리 백엔드: Landlock (FS + Net ABI v1~v4), Seccomp-BPF, `PR_SET_CHILD_SUBREAPER` 및 `/proc` 검증.
use super::common::{
    apply_cgroup_memory_clamp, check_proc_net_listeners, parse_amd_drm_gpu, parse_cgroup_memory_limit, parse_kfd_node_properties, parse_linux_cpuinfo, parse_linux_meminfo,
    parse_nvidia_smi_csv, parse_proc_self_cgroup, parse_proc_stat_ppid_and_starttime, parse_proc_stat_starttime,
};
use super::{parse_git_version, Env, GpuDevice, HardwareProfile, Output, ResourceLimits, SandboxOwnership, OUTPUT_LIMIT};
use crate::util::{home, run_limited, stopping, Ctx, Res};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{pipe, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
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
    for p in ["/usr/bin/false", "/bin/false"] {
        if Path::new(p).exists() {
            return p.into();
        }
    }
    "/bin/false".into()
}
pub fn venv_python_rel() -> &'static str {
    ".venv/bin/python"
}
pub fn git_binary() -> PathBuf {
    for p in ["/usr/bin/git", "/usr/local/bin/git"] {
        if Path::new(p).exists() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("git")
}
pub fn curl_binary() -> PathBuf {
    for p in ["/usr/bin/curl", "/usr/local/bin/curl"] {
        if Path::new(p).exists() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("curl")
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

pub fn replace_file(tmp: &Path, dst: &Path) -> Res<()> {
    fs::rename(tmp, dst).ctx(dst.display())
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

/// 읽기 전용 권한을 풀어 삭제할 수 있게 한다. 심볼릭 링크는 따라가지 않는다.
pub fn unlock_tree(p: &Path) -> Res<()> {
    if p.symlink_metadata().is_err() {
        return Ok(());
    }
    let fail = |q: &Path, e: std::io::Error| format!("작업 폴더를 지우지 못했습니다({}): {e}", q.display());
    let mut todo = vec![p.to_path_buf()];
    while let Some(q) = todo.pop() {
        let m = q.symlink_metadata().map_err(|e| fail(&q, e))?;
        if m.is_dir() {
            fs::set_permissions(&q, fs::Permissions::from_mode(0o700)).map_err(|e| fail(&q, e))?;
            for e in fs::read_dir(&q).map_err(|e| fail(&q, e))? {
                todo.push(e.map_err(|e| fail(&q, e))?.path());
            }
        }
    }
    Ok(())
}

pub fn format_local_time(ms: i64) -> String {
    let (t, mut tm) = ((ms / 1000) as libc::time_t, unsafe { std::mem::zeroed::<libc::tm>() });
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:02}-{:02} {:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

pub fn random_bytes(buf: &mut [u8]) -> Res<()> {
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).ctx("난수")
}

pub fn open_browser(url: &str) -> bool {
    Command::new("xdg-open").arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn short_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().to_string()
}

pub fn plist_to_json(_p: &Path) -> Option<serde_json::Value> {
    None
}

pub fn managed_claude_dirs() -> (&'static Path, &'static Path) {
    (Path::new("/etc/claude-code"), Path::new("/etc/claude-code/managed"))
}

pub fn claude_fallback_paths(home_dir: &Path) -> Vec<PathBuf> {
    vec![home_dir.join(".local/bin/claude"), PathBuf::from("/usr/local/bin/claude"), PathBuf::from("/usr/bin/claude")]
}

pub fn check_host_tools() -> Res<String> {
    let curl = curl_binary();
    if !is_executable(&curl) {
        return Err(format!("curl({})이 없거나 실행할 수 없습니다", curl.display()));
    }
    let git = git_binary();
    let git_out = Command::new(&git).arg("--version").env_clear().output().map_err(|e| format!("{} 실행 실패: {e}", git.display()))?;
    if !git_out.status.success() {
        return Err(format!("{} --version이 실패했습니다", git.display()));
    }
    let ver_str = String::from_utf8_lossy(&git_out.stdout).trim().to_string();
    let Some((major, minor)) = parse_git_version(&ver_str) else {
        return Err(format!("Git 버전을 해석할 수 없습니다: {ver_str}"));
    };
    if (major, minor) < (2, 38) {
        return Err(format!("Git 2.38 이상이 필요합니다 (현재: {major}.{minor})"));
    }
    let abi = landlock_abi_version();
    if abi <= 0 {
        return Err("Linux Landlock LSM이 활성화되어 있지 않습니다 (커널 5.13+ 필요)".into());
    }
    Ok(format!("git {major}.{minor}, curl, Landlock ABI v{abi} 확인됨"))
}

fn probe_linux_amd_gpus(host_ram_total: u64) -> Vec<GpuDevice> {
    let mut apu_render_minors = HashSet::new();
    if let Ok(rd) = fs::read_dir("/sys/class/kfd/kfd/topology/nodes") {
        for entry in rd.flatten() {
            let props = entry.path().join("properties");
            if let Ok(text) = fs::read_to_string(props) {
                let (cpu_cores, simd_count, render_minor) = parse_kfd_node_properties(&text);
                if cpu_cores > 0 && simd_count > 0 && render_minor > 0 {
                    apu_render_minors.insert(render_minor);
                }
            }
        }
    }

    let mut gpus = Vec::new();
    let Ok(cards) = fs::read_dir("/sys/class/drm") else { return gpus };
    for entry in cards.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let dev = entry.path().join("device");
        let Ok(vendor) = fs::read_to_string(dev.join("vendor")) else { continue };
        if !vendor.trim().eq_ignore_ascii_case("0x1002") {
            continue;
        }
        let mut is_apu = false;
        if let Ok(drm_nodes) = fs::read_dir(dev.join("drm")) {
            for node in drm_nodes.flatten() {
                let fname = node.file_name().to_string_lossy().into_owned();
                if let Some(minor) = fname.strip_prefix("renderD").and_then(|s| s.parse::<u32>().ok())
                    && apu_render_minors.contains(&minor)
                {
                    is_apu = true;
                    break;
                }
            }
        }
        let label = fs::read_to_string(dev.join("product_name")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("AMD GPU ({name})"));
        let vram_total = fs::read_to_string(dev.join("mem_info_vram_total")).ok();
        let vram_used = fs::read_to_string(dev.join("mem_info_vram_used")).ok();
        let gtt_total = fs::read_to_string(dev.join("mem_info_gtt_total")).ok();
        if let Some(gpu) = parse_amd_drm_gpu(&label, vram_total.as_deref(), vram_used.as_deref(), gtt_total.as_deref(), is_apu, host_ram_total) {
            gpus.push(gpu);
        }
    }
    gpus
}

fn probe_linux_nvidia_gpus() -> Vec<GpuDevice> {
    if !Path::new("/dev/nvidia0").exists() {
        return Vec::new();
    }
    let Some(bin) = ["/usr/bin/nvidia-smi", "/usr/local/bin/nvidia-smi", "/usr/sbin/nvidia-smi"].into_iter().map(Path::new).find(|p| is_executable(p)) else {
        return Vec::new();
    };
    let mut cmd = Command::new(bin);
    cmd.args(["--query-gpu=name,memory.total,memory.free", "--format=csv,noheader,nounits"]).env_clear();
    run_limited(&mut cmd, &[], Duration::from_secs(3))
        .ok()
        .filter(|(code, _, _)| *code == Some(0))
        .map(|(_, out, _)| parse_nvidia_smi_csv(&String::from_utf8_lossy(&out)))
        .unwrap_or_default()
}

/// Linux `/proc/meminfo`, cgroup v1/v2, `/proc/cpuinfo`, AMD KFD/DRM sysfs, 선택적 `nvidia-smi` 프로브.
pub fn probe_hardware() -> HardwareProfile {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let (host_total, host_avail) = parse_linux_meminfo(&meminfo);

    let read_opt = |p: &Path| fs::read_to_string(p).ok();
    let proc_cg = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let (v2_sub, v1_sub) = parse_proc_self_cgroup(&proc_cg);
    let cg_root = Path::new("/sys/fs/cgroup");
    let mut v2_dirs = Vec::new();
    if let Some(sub) = v2_sub {
        v2_dirs.push(cg_root.join(sub));
    }
    v2_dirs.push(cg_root.to_path_buf());
    let v1_root = cg_root.join("memory");
    let mut v1_dirs = Vec::new();
    if let Some(sub) = v1_sub {
        v1_dirs.push(v1_root.join(sub));
    }
    v1_dirs.push(v1_root);
    let (mut cg_lim, mut cg_avail) = (None, None);
    for d in &v2_dirs {
        let (lim, avail) = parse_cgroup_memory_limit(
            read_opt(&d.join("memory.max")).as_deref(),
            read_opt(&d.join("memory.high")).as_deref(),
            read_opt(&d.join("memory.current")).as_deref(),
            read_opt(&d.join("memory.stat")).as_deref(),
            None,
            None,
            None,
        );
        if lim.is_some() {
            cg_lim = lim;
            cg_avail = avail;
            break;
        }
    }
    if cg_lim.is_none() {
        for d in &v1_dirs {
            let (lim, avail) = parse_cgroup_memory_limit(
                None,
                None,
                None,
                None,
                read_opt(&d.join("memory.limit_in_bytes")).as_deref(),
                read_opt(&d.join("memory.usage_in_bytes")).as_deref(),
                read_opt(&d.join("memory.stat")).as_deref(),
            );
            if lim.is_some() {
                cg_lim = lim;
                cg_avail = avail;
                break;
            }
        }
    }
    let (ram_total_bytes, ram_available_bytes) = apply_cgroup_memory_clamp(host_total, host_avail, cg_lim, cg_avail);

    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let (parsed_brand, physical_cores, logical_cores) = parse_linux_cpuinfo(&cpuinfo);
    let cpu_brand = if parsed_brand.is_empty() { "Linux CPU".into() } else { parsed_brand };

    let mut gpus = probe_linux_nvidia_gpus();
    gpus.extend(probe_linux_amd_gpus(ram_total_bytes));

    HardwareProfile { cpu_brand, physical_cores, logical_cores, ram_total_bytes, ram_available_bytes, pagefile_bytes: None, gpus }
}

#[cfg(test)]
pub fn os_string_from_bytes(b: Vec<u8>) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(b)
}

const DENY_READ_PREFIXES: &[&str] = &["/home", "/root", "/tmp", "/var/tmp", "/dev/shm"];
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const MKTEMP: &str = r#"#!/bin/sh
exec /bin/mktemp "$@"
"#;
const PROCESS_ROOM: u64 = 512;

// Landlock syscalls & ABI constants (arch-independent Linux syscall numbers 444..446)
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
const LANDLOCK_RULE_NET_PORT: u32 = 2;

const LL_FS_EXECUTE: u64 = 1 << 0;
const LL_FS_WRITE_FILE: u64 = 1 << 1;
const LL_FS_READ_FILE: u64 = 1 << 2;
const LL_FS_READ_DIR: u64 = 1 << 3;
const LL_FS_REMOVE_DIR: u64 = 1 << 4;
const LL_FS_REMOVE_FILE: u64 = 1 << 5;
const LL_FS_MAKE_DIR: u64 = 1 << 7;
const LL_FS_MAKE_REG: u64 = 1 << 8;
const LL_FS_MAKE_SOCK: u64 = 1 << 9;
const LL_FS_MAKE_FIFO: u64 = 1 << 10;
const LL_FS_MAKE_SYM: u64 = 1 << 12;
const LL_FS_REFER: u64 = 1 << 13;
const LL_FS_TRUNCATE: u64 = 1 << 14;
const LL_FS_MASK_V1: u64 = (1 << 13) - 1;
const LL_FS_MASK_V2: u64 = (1 << 14) - 1;
const LL_FS_MASK_V3: u64 = (1 << 15) - 1;
/// 파일에 줄 수 있는 권한. 나머지는 폴더에만 줄 수 있어 파일에 함께 주면 커널이 거부한다(EINVAL).
const LL_FS_ON_FILE: u64 = LL_FS_EXECUTE | LL_FS_WRITE_FILE | LL_FS_READ_FILE | LL_FS_TRUNCATE;
/// 격리 밖의 추상 유닉스 소켓 접속과 신호 보내기를 막는다(ABI 6부터).
const LL_SCOPE_ALL: u64 = 0b11;
const LL_NET_BIND_TCP: u64 = 1 << 0;
const LL_NET_CONNECT_TCP: u64 = 1 << 1;

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: libc::c_int,
}

#[repr(C)]
struct LandlockNetPortAttr {
    allowed_access: u64,
    port: u64,
}

fn landlock_abi_version() -> i32 {
    unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, std::ptr::null::<u8>(), 0usize, LANDLOCK_CREATE_RULESET_VERSION) as i32 }
}

// Landlock이 다루지 못하는 길을 막는 Seccomp 필터: System V 공유 메모리, 유닉스·UDP·RAW 소켓, 포트 규칙을 피하는 TCP.
#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

fn install_seccomp_filter() -> Res<()> {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xC000_00B7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const ARCH: u32 = 0;

    if ARCH == 0 {
        return Ok(());
    }

    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_ALU: u16 = 0x04;
    const BPF_AND: u16 = 0x50;
    const BPF_K: u16 = 0x00;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_RET: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;

    const BPF_JSET: u16 = 0x40;
    const BPF_JGE: u16 = 0x30;
    // seccomp_data의 자리: 번호 0, 구조 4, 인자는 16부터 8바이트씩(아래 32비트만 본다).
    const ARG: [u32; 4] = [16, 24, 32, 40];
    // x32 호출은 번호만 다르고 같은 일을 해 아래 검사를 피한다.
    const X32: u32 = 0x4000_0000;

    let load = |at: u32| SockFilter { code: BPF_LD | BPF_W | BPF_ABS, jt: 0, jf: 0, k: at };
    let jump = |op: u16, k: u32, jt: u8, jf: u8| SockFilter { code: BPF_JMP | op | BPF_K, jt, jf, k };
    let deny = SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ERRNO | libc::EPERM as u32 };

    let mut filter =
        vec![load(4), jump(BPF_JEQ, ARCH, 1, 0), SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_KILL_PROCESS }, load(0), jump(BPF_JGE, X32, 0, 1), deny];
    // 이 번호의 호출이면 안쪽 검사를 한다. 안쪽은 막거나 끝까지 흘러 다음 검사로 간다.
    let mut on = |nr: libc::c_long, inner: &[SockFilter]| {
        filter.push(load(0));
        filter.push(jump(BPF_JEQ, nr as u32, 0, inner.len() as u8));
        filter.extend_from_slice(inner);
    };
    on(libc::SYS_shmget, &[deny]);
    // io_uring으로는 여기서 막는 소켓을 다시 만들 수 있다.
    on(libc::SYS_io_uring_setup, &[deny]);
    // TCP(IPv4, IPv6)와 주소를 알아볼 때 쓰는 NETLINK만 허용한다. 유닉스 소켓은 Landlock이 막지 못해 Docker 같은 프로그램에 닿을 수 있다.
    on(
        libc::SYS_socket,
        &[
            load(ARG[0]),
            jump(BPF_JEQ, libc::AF_INET as u32, 3, 0),
            jump(BPF_JEQ, libc::AF_INET6 as u32, 2, 0),
            jump(BPF_JEQ, libc::AF_NETLINK as u32, 9, 0),
            deny,
            load(ARG[1]),
            SockFilter { code: BPF_ALU | BPF_AND | BPF_K, jt: 0, jf: 0, k: 0x0f },
            jump(BPF_JEQ, libc::SOCK_STREAM as u32, 1, 0),
            deny,
            // MPTCP 같은 다른 규약은 Landlock의 포트 규칙을 받지 않는다.
            load(ARG[2]),
            jump(BPF_JEQ, 0, 2, 0),
            jump(BPF_JEQ, libc::IPPROTO_TCP as u32, 1, 0),
            deny,
        ],
    );
    // 연결하지 않고 보내며 접속하는 TCP Fast Open도 포트 규칙을 받지 않는다.
    let fast_open = libc::MSG_FASTOPEN as u32;
    on(libc::SYS_sendto, &[load(ARG[3]), jump(BPF_JSET, fast_open, 0, 1), deny]);
    on(libc::SYS_sendmsg, &[load(ARG[2]), jump(BPF_JSET, fast_open, 0, 1), deny]);
    on(libc::SYS_sendmmsg, &[load(ARG[3]), jump(BPF_JSET, fast_open, 0, 1), deny]);
    filter.push(SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW });

    let prog = SockFprog { len: filter.len() as u16, filter: filter.as_ptr() };
    let rc = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog) };
    if rc != 0 {
        return Err(format!("Seccomp 필터 적용 실패: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn add_landlock_path(ruleset_fd: libc::c_int, path: &Path, access: u64) -> Res<()> {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else { return Ok(()) };
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Ok(());
    }
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    let is_dir = unsafe { libc::fstat(fd, &mut st) } == 0 && st.st_mode & libc::S_IFMT == libc::S_IFDIR;
    let attr = LandlockPathBeneathAttr { allowed_access: if is_dir { access } else { access & LL_FS_ON_FILE }, parent_fd: fd };
    let rc = unsafe { libc::syscall(SYS_LANDLOCK_ADD_RULE, ruleset_fd, LANDLOCK_RULE_PATH_BENEATH, &attr, 0u32) };
    unsafe { libc::close(fd) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        return Err(format!("Landlock 경로 규칙 추가 실패({}): {e}", path.display()));
    }
    Ok(())
}

fn add_landlock_net(ruleset_fd: libc::c_int, port: u16, access: u64) -> Res<()> {
    let attr = LandlockNetPortAttr { allowed_access: access, port: u64::from(port) };
    let rc = unsafe { libc::syscall(SYS_LANDLOCK_ADD_RULE, ruleset_fd, LANDLOCK_RULE_NET_PORT, &attr, 0u32) };
    if rc != 0 {
        return Err(format!("Landlock 포트 규칙 추가 실패({port}): {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct CageSpec {
    work: PathBuf,
    tmp: PathBuf,
    port: u16,
    peers: Vec<u16>,
    proxy: Option<u16>,
    tools: Vec<PathBuf>,
    extra_read: Option<PathBuf>,
    keep_daemons: bool,
    harness_enforced: bool,
    max_file_bytes: u64,
    max_cpu_secs: u64,
    room: u64,
    cmd: Vec<String>,
}

fn apply_landlock(spec: &CageSpec) -> Res<()> {
    let abi = landlock_abi_version();
    if abi <= 0 {
        return Err("Linux Landlock LSM이 비활성 상태입니다".into());
    }
    let fs_mask = match abi {
        1 => LL_FS_MASK_V1,
        2 => LL_FS_MASK_V2,
        _ => LL_FS_MASK_V3,
    };
    let read_acc = (LL_FS_READ_FILE | LL_FS_READ_DIR | LL_FS_EXECUTE) & fs_mask;
    let rw_acc = (read_acc
        | LL_FS_WRITE_FILE
        | LL_FS_REMOVE_DIR
        | LL_FS_REMOVE_FILE
        | LL_FS_MAKE_DIR
        | LL_FS_MAKE_REG
        | LL_FS_MAKE_FIFO
        | LL_FS_MAKE_SOCK
        | LL_FS_MAKE_SYM
        | LL_FS_REFER
        | LL_FS_TRUNCATE)
        & fs_mask;

    let mut attr = LandlockRulesetAttr { handled_access_fs: fs_mask, handled_access_net: LL_NET_BIND_TCP | LL_NET_CONNECT_TCP, scoped: LL_SCOPE_ALL };
    // 커널이 모르는 칸은 보내지 않는다.
    let attr_size = match abi {
        ..4 => size_of::<u64>(),
        4..6 => 2 * size_of::<u64>(),
        _ => size_of::<LandlockRulesetAttr>(),
    };
    let rs_fd = unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, (&raw mut attr).cast::<libc::c_void>(), attr_size, 0u32) } as libc::c_int;
    if rs_fd < 0 {
        return Err(format!("Landlock 규칙 생성 실패: {}", std::io::Error::last_os_error()));
    }

    let setup = (|| -> Res<()> {
        for sys_ro in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/proc", "/opt", "/dev/null", "/dev/zero", "/dev/urandom", "/dev/random", "/dev/fd", "/dev/tty"] {
            add_landlock_path(rs_fd, Path::new(sys_ro), read_acc)?;
        }
        for t in &spec.tools {
            add_landlock_path(rs_fd, t, read_acc)?;
        }
        if let Some(ex) = &spec.extra_read {
            add_landlock_path(rs_fd, ex, read_acc)?;
            if let Some(parent) = ex.parent() {
                add_landlock_path(rs_fd, parent, read_acc)?;
            }
        }
        add_landlock_path(rs_fd, &spec.work, rw_acc)?;
        add_landlock_path(rs_fd, &spec.tmp, rw_acc)?;
        add_landlock_path(rs_fd, Path::new("/dev/null"), LL_FS_READ_FILE | LL_FS_WRITE_FILE | (LL_FS_TRUNCATE & fs_mask))?;
        add_landlock_path(rs_fd, Path::new("/dev/tty"), LL_FS_READ_FILE | LL_FS_WRITE_FILE)?;

        if abi >= 4 {
            add_landlock_net(rs_fd, spec.port, LL_NET_BIND_TCP | LL_NET_CONNECT_TCP)?;
            for &peer in &spec.peers {
                add_landlock_net(rs_fd, peer, LL_NET_CONNECT_TCP)?;
            }
            if let Some(proxy) = spec.proxy {
                add_landlock_net(rs_fd, proxy, LL_NET_CONNECT_TCP)?;
            }
        }

        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(format!("PR_SET_NO_NEW_PRIVS 실패: {}", std::io::Error::last_os_error()));
        }
        if unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, rs_fd, 0u32) } != 0 {
            return Err(format!("Landlock 적용 실패: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    })();
    unsafe { libc::close(rs_fd) };
    setup
}

pub fn cage_child(args: &[String]) -> Res<i32> {
    let [cfg_path] = args else { return Err("내부 격리 인자가 잘못됐습니다".into()) };
    let raw = fs::read(cfg_path).ctx("격리 설정 읽기")?;
    let _ = fs::remove_file(cfg_path);
    let spec: CageSpec = serde_json::from_slice(&raw).ctx("격리 설정 해석")?;
    if spec.cmd.is_empty() {
        return Err("실행할 명령이 비어 있습니다".into());
    }

    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
        let fsize = libc::rlimit { rlim_cur: spec.max_file_bytes, rlim_max: spec.max_file_bytes };
        libc::setrlimit(libc::RLIMIT_FSIZE, &fsize);
        if spec.max_cpu_secs > 0 {
            let cpu = libc::rlimit { rlim_cur: spec.max_cpu_secs, rlim_max: spec.max_cpu_secs };
            libc::setrlimit(libc::RLIMIT_CPU, &cpu);
        }
        let nproc = libc::rlimit { rlim_cur: spec.room, rlim_max: spec.room };
        libc::setrlimit(libc::RLIMIT_NPROC, &nproc);
    }

    if spec.harness_enforced {
        apply_landlock(&spec)?;
        install_seccomp_filter()?;
    }

    let mut c = Command::new(&spec.cmd[0]);
    c.args(&spec.cmd[1..]).current_dir(&spec.work);
    let mut child = c.spawn().ctx("자식 실행")?;
    let status = child.wait().ctx("자식 대기")?;

    let my_pid = unsafe { libc::getpid() };
    if spec.keep_daemons {
        loop {
            let live = descendants_of(my_pid, started_at(my_pid));
            if live.is_empty() {
                break;
            }
            sleep(Duration::from_millis(50));
        }
    } else {
        let mut fam = Family::default();
        fam.kill_checked(my_pid, started_at(my_pid));
    }

    if let Some(sig) = status.signal() {
        unsafe { libc::raise(sig) };
        return Ok(128 + sig);
    }
    Ok(status.code().unwrap_or(1))
}

fn proc_children_map() -> HashMap<libc::pid_t, Vec<(libc::pid_t, u64)>> {
    let mut map: HashMap<libc::pid_t, Vec<(libc::pid_t, u64)>> = HashMap::new();
    let Ok(rd) = fs::read_dir("/proc") else { return map };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<libc::pid_t>() else { continue };
        if pid <= 1 {
            continue;
        }
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        if let Some((ppid, st)) = parse_proc_stat_ppid_and_starttime(&stat) {
            map.entry(ppid).or_default().push((pid, st));
        }
    }
    map
}

fn descendants_of(root: libc::pid_t, root_at: Option<u64>) -> Vec<(libc::pid_t, u64)> {
    if let Some(at) = root_at
        && started_at(root) != Some(at)
    {
        return Vec::new();
    }
    let tree = proc_children_map();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop().filter(|_| out.len() < 10_000) {
        if !seen.insert(p) {
            continue;
        }
        if let Some(kids) = tree.get(&p) {
            for &(kid, st) in kids {
                out.push((kid, st));
                stack.push(kid);
            }
        }
    }
    out
}

fn members(root: libc::pid_t) -> Vec<libc::pid_t> {
    let mut out = vec![root];
    for (p, _) in descendants_of(root, None) {
        out.push(p);
    }
    out
}

pub struct Sandboxed {
    child: Child,
    marker: String,
    spec_file: PathBuf,
    started: Option<u64>,
    ownership: SandboxOwnership,
    stopped: Option<bool>,
    output: Option<JoinHandle<(Vec<u8>, bool)>>,
}

const STUCK: &str = "검사가 띄운 프로세스를 모두 종료하지 못했습니다. 활동 상태 보기에서 확인하거나 다시 시작하세요";
static SEQ: AtomicU64 = AtomicU64::new(0);

pub struct Cage {
    pub work: PathBuf,
    tmp: PathBuf,
    #[allow(dead_code)]
    protected: Vec<PathBuf>,
    pub port: u16,
    pub peers: Vec<u16>,
    extra_read: Option<PathBuf>,
    pub env: Env,
    pub limits: ResourceLimits,
    pub ownership: SandboxOwnership,
}

impl Cage {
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

    pub fn avoid(&mut self, taken: &[u16]) -> Res<()> {
        for _ in 0..20 {
            if !taken.contains(&self.port) {
                return Ok(());
            }
            self.port = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).ctx("빈 포트")?.port();
        }
        Err("겹치지 않는 빈 포트를 찾지 못했습니다".into())
    }

    pub fn tmp(&self) -> &Path {
        &self.tmp
    }

    pub fn start(&self, cmd: &[String]) -> Res<Sandboxed> {
        self.start_inner(cmd, true)
    }

    fn start_inner(&self, cmd: &[String], keep_daemons: bool) -> Res<Sandboxed> {
        if cmd.is_empty() {
            return Err("실행할 명령이 비어 있습니다".into());
        }
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ctx("시계")?.as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let marker = format!("verideck.{}.{}.{nanos}", std::process::id(), seq);
        let room = process_room(self.limits.max_procs)?;
        let spec_file = self.tmp.join(format!(".vd-cage-{seq}.json"));
        let exe = std::env::current_exe().and_then(|p| p.canonicalize()).ctx("실행 파일")?;
        let spec = CageSpec {
            work: self.work.clone(),
            tmp: self.tmp.clone(),
            port: self.port,
            peers: self.peers.clone(),
            proxy: self.env.proxy,
            tools: self.env.tools.clone(),
            extra_read: self.extra_read.clone(),
            keep_daemons,
            harness_enforced: self.ownership == SandboxOwnership::HarnessEnforced,
            max_file_bytes: self.limits.max_file_bytes,
            max_cpu_secs: self.limits.max_cpu_secs,
            room,
            cmd: cmd.to_vec(),
        };
        let bytes = serde_json::to_vec(&spec).ctx("격리 설정")?;
        private_file(&spec_file)?.write_all(&bytes).ctx("격리 설정 쓰기")?;

        let (mut reader, writer) = pipe().ctx("출력 통로")?;
        let dirs = [self.tmp.join("bin")].into_iter().chain(self.env.path.iter().map(|p| self.work.join(p))).chain(self.env.tools.iter().map(|t| t.join("bin")));
        let path = dirs.map(|d| format!("{}:", d.display())).collect::<String>() + PATH;
        let stdout = writer.try_clone().ctx("출력 통로")?;
        let mut c = Command::new(&exe);
        // 단위 시험에서는 이 실행 파일이 시험 도구라 `__cage`를 모른다. 같은 일을 하는 시험을 대신 부른다.
        if cfg!(test) {
            c.args(["--exact", "platform::linux::tests::cage_entry", "--nocapture", "--quiet"]);
        } else {
            c.arg("__cage").arg(&spec_file);
        }
        c.current_dir(&self.work)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.tmp.join("home"))
            .env("TMPDIR", &self.tmp)
            .env("LANG", "C.UTF-8")
            .env("PORT", self.port.to_string())
            .env("CI", "1")
            .envs(self.env.vars.iter().cloned())
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(writer);
        if cfg!(test) {
            c.env("VERIDECK_TEST_CAGE", &spec_file);
        }
        if self.ownership == SandboxOwnership::HarnessEnforced {
            super::notify_cage_start(&marker, room)?;
        }
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = match c.spawn().ctx("격리 실행") {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_file(&spec_file);
                if self.ownership == SandboxOwnership::HarnessEnforced {
                    super::notify_cage_done(&marker);
                }
                return Err(e);
            }
        };
        let started = started_at(child.id() as libc::pid_t);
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
        Ok(Sandboxed { child, marker, spec_file, started, ownership: self.ownership, output: Some(output), stopped: None })
    }

    pub fn run(&self, cmd: &[String], timeout: Duration) -> Res<Output> {
        let mut p = self.start_inner(cmd, false)?;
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
        // 격리를 시작하면 설정 파일부터 지운다. 남아 있으면 명령을 아예 실행하지 않은 것이다.
        if p.spec_file.exists() {
            let _ = fs::remove_file(&p.spec_file);
            return Err(format!("격리를 시작하지 못했습니다: {}", text.trim()));
        }
        Ok(Output { code, timed_out, resource_exceeded, text, cut })
    }
}

fn proc_rss_bytes(pid: libc::pid_t) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb = rest.split_ascii_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

fn collect_socket_inodes(pids: &[libc::pid_t]) -> HashSet<u64> {
    let mut inodes = HashSet::new();
    for &pid in pids {
        let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
        for entry in rd.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else { continue };
            let s = target.to_string_lossy();
            if let Some(inner) = s.strip_prefix("socket:[").and_then(|t| t.strip_suffix(']'))
                && let Ok(inode) = inner.parse::<u64>()
            {
                inodes.insert(inode);
            }
        }
    }
    inodes
}

impl Sandboxed {
    pub fn rss_bytes(&self) -> u64 {
        members(self.child.id() as libc::pid_t).into_iter().filter_map(proc_rss_bytes).fold(0u64, u64::saturating_add)
    }

    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub fn alive(&self) -> Res<usize> {
        let root = self.child.id() as libc::pid_t;
        Ok(descendants_of(root, self.started).len() + usize::from(started_at(root) == self.started && self.started.is_some()))
    }

    pub fn finish(&mut self) -> Res<(String, bool)> {
        self.stop()?;
        let (out, cut) = self.output.take().ok_or("이미 종료했습니다")?.join().map_err(|_| "출력을 읽지 못했습니다")?;
        Ok((String::from_utf8_lossy(&out).into_owned(), cut))
    }

    pub fn owns_port(&self, port: u16) -> Res<bool> {
        let mine = members(self.child.id() as libc::pid_t);
        let inodes = collect_socket_inodes(&mine);
        let tcp4 = fs::read_to_string("/proc/net/tcp").unwrap_or_default();
        let tcp6 = fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
        Ok(check_proc_net_listeners(&tcp4, &tcp6, port, &inodes))
    }

    fn stop(&mut self) -> Res<()> {
        match self.stopped {
            Some(true) => return Ok(()),
            Some(false) => return Err(STUCK.into()),
            None => self.stopped = Some(false),
        }
        let root = self.child.id() as libc::pid_t;
        let mut fam = Family::default();
        fam.kill_checked(root, self.started);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.ownership == SandboxOwnership::HarnessEnforced {
            super::notify_cage_done(&self.marker);
        }
        self.stopped = Some(true);
        Ok(())
    }
}
impl Drop for Sandboxed {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub fn kill_marked(marker: &str, _room: u64, mut first: impl FnMut()) -> Res<()> {
    let _ = marker;
    first();
    Ok(())
}

pub fn missing_command(cmd: &str, tools: &[PathBuf]) -> Option<String> {
    if cmd.contains('/') && !cmd.starts_with('/') || find_command(cmd, tools).is_some() {
        return None;
    }
    Some(format!("검사 명령 '{cmd}'을(를) 격리 안에서 찾을 수 없습니다. 찾는 곳: {PATH}. {}", tool_hint(cmd)))
}

pub fn find_command(cmd: &str, tools: &[PathBuf]) -> Option<PathBuf> {
    let usable = |p: &PathBuf| p.is_file() && p.canonicalize().is_ok_and(|r| tools.iter().any(|t| r.starts_with(t)) || !DENY_READ_PREFIXES.iter().any(|d| r.starts_with(d)));
    if cmd.starts_with('/') {
        return Some(PathBuf::from(cmd)).filter(usable);
    }
    tools.iter().map(|t| t.join("bin")).chain(PATH.split(':').map(PathBuf::from)).map(|d| d.join(cmd)).find(usable)
}

fn tool_hint(cmd: &str) -> String {
    let found = std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).map(|d| d.join(cmd)).find(|p| p.is_file());
    let root = found.and_then(|p| Some(p.parent()?.canonicalize().ok()?).filter(|b| b.ends_with("bin"))?.parent().map(Path::to_path_buf));
    match root.filter(|r| tool_dir(r).is_ok() && !r.join("bin/rustup").exists()) {
        Some(r) => format!("홈 폴더의 도구를 쓰려면 `verideck init`에 --tools '{}'를 붙여 다시 등록하세요", r.display()),
        None => "홈 폴더에 설치한 도구는 `verideck init`에서 --tools <bin 폴더가 든 폴더>로 알려 주세요".into(),
    }
}

pub fn tool_dir(p: &Path) -> Res<PathBuf> {
    let (real, home_dir) = (p.canonicalize().ctx(p.display())?, home()?.canonicalize().ctx("홈 폴더")?);
    let bad = |m: &str| Err(format!("도구 폴더로 쓸 수 없습니다({m}): {}", real.display()));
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
    let Ok(rel) = real.strip_prefix(&home_dir) else { return bad("홈 폴더 밖") };
    let first = rel.components().next().map(|c| c.as_os_str().to_string_lossy().to_lowercase());
    match first.as_deref() {
        None => bad("홈 폴더 전체"),
        Some("desktop" | "documents" | "downloads" | ".ssh" | ".aws" | ".gnupg" | ".config" | ".claude") => bad("개인 파일이 있는 곳"),
        Some(".local") if rel.components().count() < 4 => bad("다른 프로그램의 자료가 함께 있는 곳. 더 안쪽 폴더를 고르세요"),
        _ => Ok(real),
    }
}

pub fn clone_tree(from: &Path, to: &Path) -> bool {
    fn inner(from: &Path, to: &Path) -> bool {
        if new_dir(to).is_err() {
            return false;
        }
        let Ok(rd) = fs::read_dir(from) else { return false };
        for entry in rd {
            let Ok(e) = entry else { return false };
            let Ok(ft) = e.file_type() else { return false };
            let (src, dst) = (e.path(), to.join(e.file_name()));
            if ft.is_dir() {
                if !inner(&src, &dst) {
                    return false;
                }
            } else if ft.is_symlink() {
                let Ok(t) = fs::read_link(&src) else { return false };
                if symlink(&t, &dst).is_err() {
                    return false;
                }
            } else if ft.is_file() {
                let Ok(sf) = File::open(&src) else { return false };
                let Ok(df) = OpenOptions::new().write(true).create_new(true).open(&dst) else { return false };
                let rc = unsafe { libc::ioctl(df.as_raw_fd(), 0x4004_9409 as _, sf.as_raw_fd()) };
                if rc != 0 {
                    return false;
                }
                if let Ok(meta) = fs::metadata(&src) {
                    let _ = fs::set_permissions(&dst, meta.permissions());
                }
            } else {
                return false;
            }
        }
        true
    }
    if to.symlink_metadata().is_ok() {
        return false;
    }
    if inner(from, to) {
        return true;
    }
    let _ = unlock_tree(to);
    let _ = fs::remove_dir_all(to);
    false
}

pub fn swap_in(new: &Path, at: &Path) -> Res<()> {
    if at.symlink_metadata().is_err() {
        return fs::rename(new, at).ctx(at.display());
    }
    let parent = at.parent().ok_or("상위 폴더")?;
    let bak = parent.join(format!(".swap-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::rename(at, &bak).ctx(at.display())?;
    if let Err(e) = fs::rename(new, at).ctx(at.display()) {
        let _ = fs::rename(&bak, at);
        return Err(e);
    }
    let _ = fs::rename(&bak, new);
    Ok(())
}

fn process_room(max_procs: u32) -> Res<u64> {
    let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut l) };
    let used = fs::read_dir("/proc").map(|d| d.count() as u64).unwrap_or(64);
    let free = l.rlim_cur.saturating_sub(used);
    if free < 64 {
        return Err("이 PC에서 더 띄울 수 있는 프로세스가 거의 없어 검사를 시작하지 않았습니다".into());
    }
    let req = u64::from(max_procs).clamp(16, PROCESS_ROOM);
    Ok(used + req.min(free / 2))
}

#[derive(Default)]
pub struct Family(HashMap<libc::pid_t, u64>);
impl Family {
    pub fn track(&mut self, root: libc::pid_t) {
        self.track_checked(root, None);
    }
    pub fn track_checked(&mut self, root: libc::pid_t, root_at: Option<u64>) {
        if let Some(at) = root_at
            && started_at(root) == Some(at)
        {
            self.0.insert(root, at);
        }
        for (p, st) in descendants_of(root, root_at) {
            self.0.insert(p, st);
        }
    }
    pub fn kill(&mut self, root: libc::pid_t) {
        self.kill_checked(root, None);
    }
    pub fn kill_checked(&mut self, root: libc::pid_t, root_at: Option<u64>) {
        for _ in 0..10 {
            self.track_checked(root, root_at);
            for (p, t) in &self.0 {
                if *p != root && started_at(*p) == Some(*t) {
                    unsafe { libc::kill(*p, libc::SIGKILL) };
                }
            }
            if root_at.is_none_or(|at| started_at(root) == Some(at)) && root != unsafe { libc::getpid() } {
                unsafe { libc::killpg(root, libc::SIGKILL) };
                unsafe { libc::kill(root, libc::SIGKILL) };
            }
            let left = descendants_of(root, root_at);
            if left.is_empty() {
                break;
            }
            sleep(Duration::from_millis(5));
        }
    }
}

pub fn started_at(pid: libc::pid_t) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_starttime(&stat)
}

pub struct LinuxLandlockBackend;

impl super::IsolationBackend for LinuxLandlockBackend {
    fn name(&self) -> &'static str {
        "Linux Landlock + Seccomp"
    }
    fn os_version(&self) -> String {
        let ver = fs::read_to_string("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).unwrap_or_else(|_| "unknown".into());
        format!("Linux {ver} (Landlock ABI v{})", landlock_abi_version().max(0))
    }
    fn self_test(&self, dir: &Path) -> Res<()> {
        self_test(dir)
    }
    fn gap(&self) -> Option<&'static str> {
        (landlock_abi_version() < 4).then_some("이 리눅스 커널로는 검사 프로그램의 인터넷(TCP) 접속을 막지 못합니다. 6.7 이상의 커널을 쓰세요")
    }
    fn doctor_notes(&self) -> Vec<String> {
        vec![format!("Linux 격리 엔진: Landlock ABI v{} · Seccomp-BPF · PR_SET_CHILD_SUBREAPER", landlock_abi_version().max(0))]
    }
}

static BACKEND: LinuxLandlockBackend = LinuxLandlockBackend;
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

fn udp_error() -> Option<std::io::Error> {
    let failed = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) } < 0;
    failed.then(std::io::Error::last_os_error)
}

pub fn self_test_child(args: &[String]) -> Res<()> {
    let [canary, home_dir, port, other] = args else { return Err("인자가 잘못됐습니다".into()) };
    let denied = |name: &str, e: Option<std::io::Error>| match e {
        Some(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES | libc::ENOENT)) => Ok(()),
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
    denied("작업 폴더 밖 읽기", fs::read(canary).err())?;
    denied("작업 폴더 밖 쓰기", fs::write(format!("{canary}.w"), "x").err())?;
    denied("홈 폴더 읽기", fs::read_dir(home_dir).err())?;
    if landlock_abi_version() >= 4 {
        denied("다른 로컬 포트 열기", TcpListener::bind("127.0.0.1:0").err())?;
        denied("다른 로컬 포트 접속", tcp(format!("127.0.0.1:{other}"))?)?;
        denied("외부 접속", tcp("1.1.1.1:443".into())?)?;
    }
    denied("외부 전송", udp_error())?;
    denied("유닉스 소켓", std::os::unix::net::UnixStream::connect("/run/docker.sock").err())?;
    println!("ok");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 시험 실행 파일이 격리 실행기 노릇을 할 때의 입구. `Cage::start_inner`가 부른다.
    #[test]
    fn cage_entry() {
        let Ok(spec) = std::env::var("VERIDECK_TEST_CAGE") else { return };
        let code = cage_child(&[spec]).unwrap_or_else(|e| {
            eprintln!("{e}");
            126
        });
        std::process::exit(code);
    }
}
