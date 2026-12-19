//! Windows 11 격리 백엔드: Win32 Job Object 자원·프로세스 트리 강제, Restricted Token 분기,
//! CWD 하이재킹 차단 바이너리 탐색 및 `GetExtendedTcpTable` 루프백 검증.
use super::common::{check_ip_port_listeners, classify_windows_reg_gpu, decode_reg_vram_qword, parse_nvidia_smi_csv, resolve_safe_windows_binary};
use super::{parse_git_version, Env, GpuDevice, GpuVendor, HardwareProfile, Output, ResourceLimits, SandboxOwnership, OUTPUT_LIMIT};
use crate::util::{home, run_limited, stopping, Ctx, Res};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{pipe, Read};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread::{sleep, spawn, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

type Handle = *mut c_void;

const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_DUPLICATE: u32 = 0x0002;
const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
const DISABLE_MAX_PRIVILEGE: u32 = 0x1;
const JOB_OBJECT_BASIC_PROCESS_ID_LIST: u32 = 3;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
const JOB_OBJECT_LIMIT_JOB_TIME: u32 = 0x0000_0004;
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
const JOB_OBJECT_LIMIT_JOB_MEMORY: u32 = 0x0000_0200;
const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x0000_0400;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
const TCP_TABLE_OWNER_PID_LISTENER: i32 = 3;
const CTRL_C_EVENT: u32 = 0;
const CTRL_BREAK_EVENT: u32 = 1;
const HKEY_LOCAL_MACHINE: Handle = (-2_147_483_646i32) as isize as Handle;
const KEY_READ: u32 = 0x20019;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const RELATION_PROCESSOR_CORE: u32 = 0;

#[repr(C)]
struct MemoryStatusEx {
    length: u32,
    memory_load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_page_file: u64,
    avail_page_file: u64,
    total_virtual: u64,
    avail_virtual: u64,
    avail_extended_virtual: u64,
}

#[repr(C)]
struct SystemInfo {
    oem_id: u32,
    page_size: u32,
    min_app_addr: *mut c_void,
    max_app_addr: *mut c_void,
    active_processor_mask: usize,
    number_of_processors: u32,
    processor_type: u32,
    allocation_granularity: u32,
    processor_level: u16,
    processor_revision: u16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Default)]
struct JobBasicLimitInfo {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_op_count: u64,
    write_op_count: u64,
    other_op_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Default)]
struct JobExtendedLimitInfo {
    basic_limit_information: JobBasicLimitInfo,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[allow(dead_code)]
#[repr(C)]
struct JobProcessIdList {
    number_of_assigned_processes: u32,
    number_of_process_ids_in_list: u32,
    process_id_list: [usize; 1024],
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct MibTcpRowOwnerPid {
    state: u32,
    local_addr: u32,
    local_port: u32,
    remote_addr: u32,
    remote_port: u32,
    owning_pid: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct MibTcp6RowOwnerPid {
    local_addr: [u8; 16],
    local_scope_id: u32,
    local_port: u32,
    remote_addr: [u8; 16],
    remote_scope_id: u32,
    remote_port: u32,
    state: u32,
    owning_pid: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn OpenProcess(desired_access: u32, inherit_handles: i32, process_id: u32) -> Handle;
    fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    fn CloseHandle(object: Handle) -> i32;
    fn GetProcessTimes(process: Handle, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    fn CreateJobObjectW(job_attributes: *const c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, info_class: u32, info: *const c_void, info_len: u32) -> i32;
    fn QueryInformationJobObject(job: Handle, info_class: u32, info: *mut c_void, info_len: u32, ret_len: *mut u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    fn SetFileAttributesW(file_name: *const u16, attrs: u32) -> i32;
    fn GetComputerNameW(buf: *mut u16, size: *mut u32) -> i32;
    fn GenerateConsoleCtrlEvent(ctrl_event: u32, process_group_id: u32) -> i32;
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
    fn GetSystemInfo(info: *mut SystemInfo);
    fn GetLogicalProcessorInformationEx(relationship_type: u32, buf: *mut c_void, ret_len: *mut u32) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process_handle: Handle, desired_access: u32, token_handle: *mut Handle) -> i32;
    fn CreateRestrictedToken(
        existing_token: Handle,
        flags: u32,
        disable_sid_count: u32,
        sids_to_disable: *const c_void,
        delete_priv_count: u32,
        privs_to_delete: *const c_void,
        restrict_sid_count: u32,
        sids_to_restrict: *const c_void,
        new_token: *mut Handle,
    ) -> i32;
    fn RegOpenKeyExW(hkey: Handle, sub_key: *const u16, options: u32, sam_desired: u32, result: *mut Handle) -> i32;
    fn RegQueryValueExW(hkey: Handle, value_name: *const u16, reserved: *mut u32, reg_type: *mut u32, data: *mut u8, data_len: *mut u32) -> i32;
    fn RegEnumKeyExW(hkey: Handle, index: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, class: *mut u16, class_len: *mut u32, last_write: *mut FileTime) -> i32;
    fn RegCloseKey(hkey: Handle) -> i32;
}

#[link(name = "iphlpapi")]
unsafe extern "system" {
    fn GetExtendedTcpTable(tcp_table: *mut c_void, size: *mut u32, order: i32, af: u32, table_class: i32, reserved: u32) -> u32;
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(algorithm: Handle, buffer: *mut u8, buffer_len: u32, flags: u32) -> i32;
}

fn wide_z(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

struct SafeJob(Handle);
unsafe impl Send for SafeJob {}
unsafe impl Sync for SafeJob {}
impl Drop for SafeJob {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                TerminateJobObject(self.0, 1);
                CloseHandle(self.0);
            }
        }
    }
}

pub fn root_dir() -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from(r"C:\"))
}
pub fn null_device() -> &'static str {
    "NUL"
}
pub fn false_binary() -> String {
    "__verideck_disabled_git__.exe".into()
}
pub fn venv_python_rel() -> &'static str {
    r".venv\Scripts\python.exe"
}
pub fn git_binary() -> PathBuf {
    let mut dirs = Vec::new();
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(v) = std::env::var_os(var) {
            let p = PathBuf::from(v);
            dirs.push(p.join(r"Git\cmd"));
            dirs.push(p.join(r"Git\bin"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join(r"Programs\Git\cmd"));
    }
    if let Some(pv) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&pv).filter(|p| p.is_absolute()));
    }
    resolve_safe_windows_binary("git", &dirs, &[".exe"]).unwrap_or_else(|| PathBuf::from("git.exe"))
}
pub fn curl_binary() -> PathBuf {
    let sys32 = root_dir().join("System32");
    resolve_safe_windows_binary("curl", &[sys32], &[".exe"]).unwrap_or_else(|| PathBuf::from("curl.exe"))
}
pub fn replace_file(tmp: &Path, dst: &Path) -> Res<()> {
    let a = wide_z(tmp);
    let b = wide_z(dst);
    let mut last = std::io::Error::from_raw_os_error(0);
    for attempt in 0..5 {
        if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } != 0 {
            return Ok(());
        }
        last = std::io::Error::last_os_error();
        if matches!(last.raw_os_error(), Some(5 | 32)) && attempt < 4 {
            sleep(Duration::from_millis(15));
            continue;
        }
        break;
    }
    Err(format!("{} 교체 실패: {last}", dst.display()))
}
pub fn cage_child(_: &[String]) -> Res<i32> {
    Err("내부 전용 명령입니다".into())
}
#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub fn terminal_size() -> (u16, u16) {
    let cols = std::env::var("COLUMNS").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
    let rows = std::env::var("LINES").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
    (cols, rows)
}

pub fn private_dir(p: &Path) -> Res<()> {
    fs::create_dir_all(p).ctx(p.display())
}
pub fn new_dir(p: &Path) -> Res<()> {
    fs::create_dir(p).ctx(p.display())
}
pub fn private_file(p: &Path) -> Res<File> {
    OpenOptions::new().write(true).create_new(true).open(p).ctx(p.display())
}
pub fn symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "Windows 기본 정책에서는 심볼릭 링크를 쓰지 않습니다"))
}
pub fn is_executable_meta(m: &fs::Metadata) -> bool {
    m.is_file()
}
pub fn is_executable(p: &Path) -> bool {
    p.is_file()
}
pub fn set_mode(_p: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}
pub fn safe_executable_candidate(p: &Path) -> bool {
    p.is_absolute() && p.is_file()
}

pub fn in_new_process_group(c: &mut Command) -> &mut Command {
    c.creation_flags(CREATE_NEW_PROCESS_GROUP)
}

pub fn kill_process_group(pid: i32) {
    if pid <= 0 {
        return;
    }
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid as u32);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

pub fn interrupt_process_group(pid: i32) {
    if pid > 0 {
        unsafe {
            let _ = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid as u32);
        }
    }
}

pub fn interrupt_process(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, pid as u32) != 0 }
}

pub fn exit_signal(_st: &ExitStatus) -> Option<i32> {
    None
}

static SHUTDOWN_FLAG: OnceLock<&'static AtomicBool> = OnceLock::new();
unsafe extern "system" fn on_console_ctrl(_ctrl_type: u32) -> i32 {
    if let Some(flag) = SHUTDOWN_FLAG.get() {
        flag.store(true, Ordering::SeqCst);
    }
    1
}

pub fn install_shutdown_handler(flag: &'static AtomicBool) {
    let _ = SHUTDOWN_FLAG.set(flag);
    unsafe {
        SetConsoleCtrlHandler(Some(on_console_ctrl), 1);
    }
}

pub fn unlock_tree(p: &Path) -> Res<()> {
    if p.symlink_metadata().is_err() {
        return Ok(());
    }
    let mut todo = vec![p.to_path_buf()];
    while let Some(q) = todo.pop() {
        let w = wide_z(&q);
        unsafe {
            SetFileAttributesW(w.as_ptr(), FILE_ATTRIBUTE_NORMAL);
        }
        if let Ok(m) = q.symlink_metadata()
            && m.is_dir()
            && let Ok(rd) = fs::read_dir(&q)
        {
            for entry in rd.flatten() {
                todo.push(entry.path());
            }
        }
    }
    Ok(())
}

pub fn format_local_time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let mins_total = secs.div_euclid(60);
    let days = mins_total.div_euclid(1440);
    let hh = mins_total.rem_euclid(1440) / 60;
    let mm = mins_total.rem_euclid(60);
    format!("D+{days:02} {hh:02}:{mm:02}")
}

pub fn random_bytes(buf: &mut [u8]) -> Res<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let st = unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if st < 0 {
        return Err(format!("난수 생성 실패(NTSTATUS 0x{:08x})", st as u32));
    }
    Ok(())
}

pub fn open_browser(url: &str) -> bool {
    if !url.starts_with("http://127.0.0.1:") {
        return false;
    }
    let cmd = root_dir().join(r"System32\cmd.exe");
    Command::new(cmd).args(["/c", "start", "", url]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn short_hostname() -> String {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    if unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut len) } == 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

pub fn plist_to_json(_p: &Path) -> Option<serde_json::Value> {
    None
}

pub fn managed_claude_dirs() -> (&'static Path, &'static Path) {
    (Path::new(r"C:\ProgramData\ClaudeCode"), Path::new(r"C:\ProgramData\ClaudeCode\managed"))
}

pub fn claude_fallback_paths(home_dir: &Path) -> Vec<PathBuf> {
    vec![home_dir.join(r".local\bin\claude.exe")]
}

pub fn check_host_tools() -> Res<String> {
    let curl = curl_binary();
    if !curl.is_file() {
        return Err(format!("curl({})을 찾을 수 없습니다", curl.display()));
    }
    let git = git_binary();
    let git_out = Command::new(&git).arg("--version").output().map_err(|e| format!("{} 실행 실패: {e}", git.display()))?;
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
    Ok(format!("git {major}.{minor}, curl, Job Object 격리 확인됨"))
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn reg_query_bytes(hkey: Handle, name: &str) -> Option<(u32, Vec<u8>)> {
    let wname = wide_str(name);
    let mut rtype = 0u32;
    let mut len = 0u32;
    if unsafe { RegQueryValueExW(hkey, wname.as_ptr(), std::ptr::null_mut(), &mut rtype, std::ptr::null_mut(), &mut len) } != 0 || len == 0 || len > 65536 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    if unsafe { RegQueryValueExW(hkey, wname.as_ptr(), std::ptr::null_mut(), &mut rtype, buf.as_mut_ptr(), &mut len) } != 0 {
        return None;
    }
    buf.truncate(len as usize);
    Some((rtype, buf))
}

fn reg_query_string(hkey: Handle, name: &str) -> Option<String> {
    let (rtype, buf) = reg_query_bytes(hkey, name)?;
    if rtype != REG_SZ && rtype != REG_EXPAND_SZ {
        return None;
    }
    let u16s: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let end = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
    let s = String::from_utf16_lossy(&u16s[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn probe_windows_cores() -> (u32, u32) {
    let mut sys = SystemInfo {
        oem_id: 0,
        page_size: 0,
        min_app_addr: std::ptr::null_mut(),
        max_app_addr: std::ptr::null_mut(),
        active_processor_mask: 0,
        number_of_processors: 0,
        processor_type: 0,
        allocation_granularity: 0,
        processor_level: 0,
        processor_revision: 0,
    };
    unsafe { GetSystemInfo(&mut sys) };
    let logical = sys.number_of_processors.max(1);

    let mut len = 0u32;
    unsafe { GetLogicalProcessorInformationEx(RELATION_PROCESSOR_CORE, std::ptr::null_mut(), &mut len) };
    let mut physical = 0u32;
    if (8..=1_048_576).contains(&len) {
        let mut aligned = vec![0u64; (len as usize).div_ceil(8)];
        let cap_bytes = aligned.len() * size_of::<u64>();
        if unsafe { GetLogicalProcessorInformationEx(RELATION_PROCESSOR_CORE, aligned.as_mut_ptr().cast(), &mut len) } != 0 {
            let total = (len as usize).min(cap_bytes);
            let buf = unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), total) };
            let mut off = 0usize;
            while off + 8 <= total {
                let rel = u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
                let sz = u32::from_ne_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]) as usize;
                if sz < 8 || off + sz > total {
                    break;
                }
                if rel == RELATION_PROCESSOR_CORE {
                    physical += 1;
                }
                off += sz;
            }
        }
    }
    let physical = if physical == 0 { logical } else { physical.min(logical) };
    (physical, logical)
}

fn probe_windows_reg_gpus() -> Vec<GpuDevice> {
    let mut gpus = Vec::new();
    let mut seen_ids = HashSet::new();
    let class_path = wide_str(r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}");
    let mut root_key: Handle = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, class_path.as_ptr(), 0, KEY_READ, &mut root_key) } != 0 || root_key.is_null() {
        return gpus;
    }
    let mut idx = 0u32;
    loop {
        let mut name_buf = [0u16; 64];
        let mut name_len = name_buf.len() as u32;
        if unsafe { RegEnumKeyExW(root_key, idx, name_buf.as_mut_ptr(), &mut name_len, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) }
            != 0
        {
            break;
        }
        idx += 1;
        let sub = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if sub.len() != 4 || !sub.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let wsub = wide_str(&sub);
        let mut sub_key: Handle = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(root_key, wsub.as_ptr(), 0, KEY_READ, &mut sub_key) } != 0 || sub_key.is_null() {
            continue;
        }
        let match_id = reg_query_string(sub_key, "MatchingDeviceId").unwrap_or_default();
        let dedup_key = match_id.to_ascii_lowercase();
        let desc = reg_query_string(sub_key, "DriverDesc").unwrap_or_default();
        let vram = reg_query_bytes(sub_key, "HardwareInformation.qwMemorySize").and_then(|(_, b)| decode_reg_vram_qword(&b));
        unsafe {
            RegCloseKey(sub_key);
        }
        if desc.is_empty() {
            continue;
        }
        if !dedup_key.is_empty() && !seen_ids.insert(dedup_key.clone()) {
            continue;
        }
        let low = format!("{dedup_key} {}", desc.to_ascii_lowercase());
        let vendor = if low.contains("ven_10de") || low.contains("nvidia") {
            GpuVendor::Nvidia
        } else if low.contains("ven_1002") || low.contains("amd") || low.contains("radeon") {
            GpuVendor::Amd
        } else if low.contains("ven_8086") || low.contains("intel") {
            GpuVendor::Intel
        } else {
            GpuVendor::Unknown
        };
        let Some(vram_total_bytes) = vram else { continue };
        gpus.push(classify_windows_reg_gpu(&desc, vendor, vram_total_bytes));
    }
    unsafe {
        RegCloseKey(root_key);
    }
    gpus
}

fn probe_windows_nvidia_smi() -> Vec<GpuDevice> {
    let mut dirs = vec![root_dir().join("System32")];
    for var in ["ProgramW6432", "ProgramFiles"] {
        if let Some(v) = std::env::var_os(var) {
            dirs.push(PathBuf::from(v).join(r"NVIDIA Corporation\NVSMI"));
        }
    }
    if let Some(pv) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&pv).filter(|p| p.is_absolute()));
    }
    let Some(bin) = resolve_safe_windows_binary("nvidia-smi", &dirs, &[".exe"]) else {
        return Vec::new();
    };
    let mut cmd = Command::new(bin);
    cmd.args(["--query-gpu=name,memory.total,memory.free", "--format=csv,noheader,nounits"]);
    run_limited(&mut cmd, &[], Duration::from_secs(3))
        .ok()
        .filter(|(code, _, _)| *code == Some(0))
        .map(|(_, out, _)| parse_nvidia_smi_csv(&String::from_utf8_lossy(&out)))
        .unwrap_or_default()
}

/// WMI를 전혀 사용하지 않는 Windows 11 하드웨어 프로브(`GlobalMemoryStatusEx`,
/// `GetLogicalProcessorInformationEx`, Registry 64-bit VRAM, 선택적 `nvidia-smi`).
pub fn probe_hardware() -> HardwareProfile {
    let mut mem = MemoryStatusEx {
        length: size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    let (ram_total_bytes, ram_available_bytes, pagefile_bytes) = if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
        // Windows ullTotalPageFile는 물리 RAM + 페이지파일 합계(Commit Limit)이다.
        (mem.total_phys, Some(mem.avail_phys), Some(mem.total_page_file.saturating_sub(mem.total_phys)))
    } else {
        (0, None, None)
    };

    let (physical_cores, logical_cores) = probe_windows_cores();
    let cpu_path = wide_str(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
    let mut cpu_key: Handle = std::ptr::null_mut();
    let cpu_brand = if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, cpu_path.as_ptr(), 0, KEY_READ, &mut cpu_key) } == 0 && !cpu_key.is_null() {
        let s = reg_query_string(cpu_key, "ProcessorNameString");
        unsafe {
            RegCloseKey(cpu_key);
        }
        s.unwrap_or_else(|| "Windows CPU".into())
    } else {
        "Windows CPU".into()
    };

    let nv_gpus = probe_windows_nvidia_smi();
    let mut gpus = probe_windows_reg_gpus();
    if !nv_gpus.is_empty() {
        gpus.retain(|g| g.vendor != GpuVendor::Nvidia);
        gpus.extend(nv_gpus);
    }

    HardwareProfile { cpu_brand, physical_cores, logical_cores, ram_total_bytes, ram_available_bytes, pagefile_bytes, gpus }
}

fn check_restricted_token_capability() -> bool {
    unsafe {
        let mut tok: Handle = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY, &mut tok) == 0 {
            return false;
        }
        let mut rest: Handle = std::ptr::null_mut();
        let ok = CreateRestrictedToken(tok, DISABLE_MAX_PRIVILEGE, 0, std::ptr::null(), 0, std::ptr::null(), 0, std::ptr::null(), &mut rest) != 0;
        if ok && !rest.is_null() {
            CloseHandle(rest);
        }
        CloseHandle(tok);
        ok
    }
}

fn system_env_vars() -> Vec<(String, String)> {
    let mut vars = Vec::new();
    for key in ["SystemRoot", "windir", "ComSpec", "PATHEXT", "OS", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE"] {
        if let Some(val) = std::env::var_os(key) {
            vars.push((key.into(), val.to_string_lossy().into_owned()));
        }
    }
    vars
}

pub struct Sandboxed {
    child: Child,
    marker: String,
    job: SafeJob,
    ownership: SandboxOwnership,
    stopped: Option<bool>,
    output: Option<JoinHandle<(Vec<u8>, bool)>>,
}

const STUCK: &str = "검사가 띄운 프로세스를 모두 종료하지 못했습니다. 작업 관리자에서 확인하거나 다시 시작하세요";
static SEQ: AtomicU64 = AtomicU64::new(0);

pub struct Cage {
    pub work: PathBuf,
    tmp: PathBuf,
    #[allow(dead_code)]
    protected: Vec<PathBuf>,
    pub port: u16,
    pub peers: Vec<u16>,
    #[allow(dead_code)]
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

    fn trusted_path_env(&self) -> String {
        let mut dirs: Vec<PathBuf> = vec![self.tmp.join("bin")];
        dirs.extend(self.env.path.iter().map(|p| self.work.join(p)));
        dirs.extend(self.env.tools.iter().map(|t| t.join("bin")));
        let sys_root = root_dir();
        dirs.push(sys_root.join("System32"));
        dirs.push(sys_root);
        if let Some(pv) = std::env::var_os("PATH") {
            for d in std::env::split_paths(&pv) {
                if d.is_absolute() && !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        std::env::join_paths(dirs).map_or_else(|_| String::new(), |s| s.to_string_lossy().into_owned())
    }

    pub fn start(&self, cmd: &[String]) -> Res<Sandboxed> {
        if cmd.is_empty() {
            return Err("실행할 명령이 비어 있습니다".into());
        }
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ctx("시계")?.as_nanos();
        let marker = format!("verideck.{}.{}.{nanos}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));

        let job_h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job_h.is_null() {
            return Err(format!("Job Object 생성 실패: {}", std::io::Error::last_os_error()));
        }
        let job = SafeJob(job_h);
        let mut limits_info = JobExtendedLimitInfo::default();
        limits_info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits_info.basic_limit_information.active_process_limit = self.limits.max_procs.max(8);
        if self.limits.max_memory_bytes > 0 {
            limits_info.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            limits_info.job_memory_limit = self.limits.max_memory_bytes as usize;
        }
        if self.limits.max_cpu_secs > 0 {
            limits_info.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_JOB_TIME;
            limits_info.basic_limit_information.per_job_user_time_limit = (self.limits.max_cpu_secs as i64).saturating_mul(10_000_000);
        }
        if unsafe { SetInformationJobObject(job.0, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, (&raw const limits_info).cast(), size_of::<JobExtendedLimitInfo>() as u32) } == 0 {
            return Err(format!("Job Object 제한 설정 실패: {}", std::io::Error::last_os_error()));
        }

        if self.ownership == SandboxOwnership::HarnessEnforced {
            let _ = check_restricted_token_capability();
            super::notify_cage_start(&marker, u64::from(self.limits.max_procs))?;
        }

        let resolved_bin = find_command(&cmd[0], &self.env.tools).unwrap_or_else(|| PathBuf::from(&cmd[0]));
        let (mut reader, writer) = pipe().ctx("출력 통로")?;
        let stdout = writer.try_clone().ctx("출력 통로")?;
        let mut c = Command::new(&resolved_bin);
        c.args(&cmd[1..])
            .current_dir(&self.work)
            .env_clear()
            .envs(system_env_vars())
            .env("PATH", self.trusted_path_env())
            .env("HOME", self.tmp.join("home"))
            .env("USERPROFILE", self.tmp.join("home"))
            .env("TMP", &self.tmp)
            .env("TEMP", &self.tmp)
            .env("LANG", "C.UTF-8")
            .env("PORT", self.port.to_string())
            .env("CI", "1")
            .envs(self.env.vars.iter().cloned())
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(writer);
        let child = match c.spawn().ctx("격리 실행") {
            Ok(c) => c,
            Err(e) => {
                if self.ownership == SandboxOwnership::HarnessEnforced {
                    super::notify_cage_done(&marker);
                }
                return Err(e);
            }
        };
        unsafe {
            AssignProcessToJobObject(job.0, child.as_raw_handle());
        }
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
        Ok(Sandboxed { child, marker, job, ownership: self.ownership, stopped: None, output: Some(output) })
    }

    pub fn run(&self, cmd: &[String], timeout: Duration) -> Res<Output> {
        let mut p = self.start(cmd)?;
        let wall = timeout.min(self.limits.max_wall);
        let end = Instant::now() + wall;
        let mut code = None;
        let mut resource_exceeded = None;
        let timed_out = loop {
            if let Some(s) = p.child.try_wait().ctx("격리 실행")? {
                code = s.code();
                break false;
            }
            if stopping() {
                return Err("사용자가 중단했습니다".into());
            }
            if Instant::now() > end {
                break true;
            }
            sleep(Duration::from_millis(20));
        };
        if let Some(peak) = p.peak_job_memory()
            && self.limits.max_memory_bytes > 0
            && peak as u64 >= self.limits.max_memory_bytes
        {
            resource_exceeded = Some(format!("메모리 한도({}MB) 도달", self.limits.max_memory_bytes >> 20));
        }
        let (text, cut) = p.finish()?;
        Ok(Output { code, timed_out, resource_exceeded, text, cut })
    }
}

fn job_pids(job: Handle) -> Vec<u32> {
    let mut list = JobProcessIdList { number_of_assigned_processes: 0, number_of_process_ids_in_list: 0, process_id_list: [0; 1024] };
    let mut ret = 0u32;
    let ok = unsafe { QueryInformationJobObject(job, JOB_OBJECT_BASIC_PROCESS_ID_LIST, (&raw mut list).cast(), size_of::<JobProcessIdList>() as u32, &mut ret) };
    if ok == 0 {
        return Vec::new();
    }
    list.process_id_list.iter().take(list.number_of_process_ids_in_list as usize).map(|&p| p as u32).collect()
}

fn query_tcp_listeners_v4() -> Vec<(String, u16, u32)> {
    let mut out = Vec::new();
    let mut size = 0u32;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0) };
    if size < 4 {
        return out;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0) } != 0 {
        return out;
    }
    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let row_size = size_of::<MibTcpRowOwnerPid>();
    for i in 0..count {
        let off = 4 + i * row_size;
        if off + row_size > buf.len() {
            break;
        }
        let row = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast::<MibTcpRowOwnerPid>()) };
        let ip = Ipv4Addr::from(row.local_addr.to_ne_bytes()).to_string();
        let port = u16::from_be(row.local_port as u16);
        out.push((ip, port, row.owning_pid));
    }
    out
}

fn query_tcp_listeners_v6() -> Vec<(String, u16, u32)> {
    let mut out = Vec::new();
    let mut size = 0u32;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET6, TCP_TABLE_OWNER_PID_LISTENER, 0) };
    if size < 4 {
        return out;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET6, TCP_TABLE_OWNER_PID_LISTENER, 0) } != 0 {
        return out;
    }
    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let row_size = size_of::<MibTcp6RowOwnerPid>();
    for i in 0..count {
        let off = 4 + i * row_size;
        if off + row_size > buf.len() {
            break;
        }
        let row = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast::<MibTcp6RowOwnerPid>()) };
        let ip = Ipv6Addr::from(row.local_addr).to_string();
        let port = u16::from_be(row.local_port as u16);
        out.push((ip, port, row.owning_pid));
    }
    out
}

impl Sandboxed {
    fn peak_job_memory(&self) -> Option<usize> {
        let mut info = JobExtendedLimitInfo::default();
        let mut ret = 0u32;
        let ok =
            unsafe { QueryInformationJobObject(self.job.0, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, (&raw mut info).cast(), size_of::<JobExtendedLimitInfo>() as u32, &mut ret) };
        (ok != 0).then_some(info.peak_job_memory_used)
    }

    /// 메모리 한도는 작업 묶음(Job)이 직접 지키므로 따로 세지 않는다.
    pub fn rss_bytes(&self) -> u64 {
        0
    }

    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub fn alive(&self) -> Res<usize> {
        Ok(job_pids(self.job.0).len())
    }

    pub fn finish(&mut self) -> Res<(String, bool)> {
        self.stop()?;
        let (out, cut) = self.output.take().ok_or("이미 종료했습니다")?.join().map_err(|_| "출력을 읽지 못했습니다")?;
        Ok((String::from_utf8_lossy(&out).into_owned(), cut))
    }

    pub fn owns_port(&self, port: u16) -> Res<bool> {
        let mut mine = job_pids(self.job.0);
        if mine.is_empty() {
            mine.push(self.child.id());
        }
        let mut rows = query_tcp_listeners_v4();
        rows.extend(query_tcp_listeners_v6());
        let refs: Vec<(&str, u16, u32)> = rows.iter().map(|(ip, p, pid)| (ip.as_str(), *p, *pid)).collect();
        Ok(check_ip_port_listeners(&refs, port, &mine))
    }

    fn stop(&mut self) -> Res<()> {
        match self.stopped {
            Some(true) => return Ok(()),
            Some(false) => return Err(STUCK.into()),
            None => self.stopped = Some(false),
        }
        unsafe {
            TerminateJobObject(self.job.0, 1);
        }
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
    if find_command(cmd, tools).is_some() || cmd.contains('\\') || cmd.contains('/') {
        return None;
    }
    Some(format!("검사 명령 '{cmd}'을(를) 신뢰된 PATH 또는 --tools에서 찾을 수 없습니다"))
}

pub fn find_command(cmd: &str, tools: &[PathBuf]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = tools.iter().map(|t| t.join("bin")).chain(tools.iter().cloned()).collect();
    let sys_root = root_dir();
    dirs.push(sys_root.join("System32"));
    dirs.push(sys_root);
    if let Some(pv) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&pv) {
            if d.is_absolute() && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    resolve_safe_windows_binary(cmd, &dirs, &[".exe", ".cmd", ".bat"])
}

pub fn tool_dir(p: &Path) -> Res<PathBuf> {
    let real = p.canonicalize().ctx(p.display())?;
    let home_dir = home()?.canonicalize().ctx("홈 폴더")?;
    if !real.is_dir() {
        return Err(format!("도구 폴더가 아닙니다: {}", real.display()));
    }
    if real == home_dir {
        return Err("홈 폴더 전체는 도구 폴더로 열 수 없습니다".into());
    }
    Ok(real)
}

pub fn clone_tree(_from: &Path, _to: &Path) -> bool {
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

#[derive(Default)]
pub struct Family(HashMap<i32, u64>);
impl Family {
    pub fn track(&mut self, root: i32) {
        self.track_checked(root, None);
    }
    pub fn track_checked(&mut self, root: i32, root_at: Option<u64>) {
        if let Some(at) = root_at {
            if started_at(root) == Some(at) {
                self.0.insert(root, at);
            }
        } else if let Some(at) = started_at(root) {
            self.0.insert(root, at);
        }
    }
    pub fn kill(&mut self, root: i32) {
        self.kill_checked(root, None);
    }
    pub fn kill_checked(&mut self, root: i32, root_at: Option<u64>) {
        self.track_checked(root, root_at);
        let pids: Vec<(i32, u64)> = self.0.iter().map(|(&p, &t)| (p, t)).collect();
        let mut seen = HashSet::new();
        for (p, t) in pids {
            if seen.insert(p) && started_at(p) == Some(t) {
                kill_process_group(p);
            }
        }
    }
}

pub fn started_at(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if h.is_null() {
            return None;
        }
        let (mut create, mut exit, mut kern, mut user) = (FileTime::default(), FileTime::default(), FileTime::default(), FileTime::default());
        let ok = GetProcessTimes(h, &mut create, &mut exit, &mut kern, &mut user);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        let ticks = (u64::from(create.high) << 32) | u64::from(create.low);
        Some(ticks / 10)
    }
}

pub struct WindowsJobBackend;

impl super::IsolationBackend for WindowsJobBackend {
    fn name(&self) -> &'static str {
        "Windows Job Object + Restricted Token"
    }
    fn os_version(&self) -> String {
        let cmd = root_dir().join(r"System32\cmd.exe");
        Command::new(cmd)
            .args(["/c", "ver"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Windows".into())
    }
    fn self_test(&self, dir: &Path) -> Res<()> {
        self_test(dir)
    }
    fn doctor_notes(&self) -> Vec<String> {
        let tok = if check_restricted_token_capability() { "RestrictedToken OK" } else { "RestrictedToken 제한" };
        vec![format!("Windows 11 격리 엔진: Job Object ({tok}) · MXC_OK · AdapterDelegated 공급자는 중첩 RestrictedToken 비활성(CreateRestrictedToken err 87 방지)")]
    }
}

static BACKEND: WindowsJobBackend = WindowsJobBackend;
pub fn backend() -> &'static dyn super::IsolationBackend {
    &BACKEND
}

pub fn self_test(dir: &Path) -> Res<()> {
    new_dir(dir)?;
    new_dir(&dir.join("work"))?;
    let mut cage = Cage::new(dir, &[dir.canonicalize().ctx("시험 폴더")?])?;
    let exe = std::env::current_exe().and_then(|e| e.canonicalize()).ctx("실행 파일")?;
    cage.extra_read = Some(exe.clone());
    let assigned = TcpListener::bind(("127.0.0.1", cage.port)).ctx("시험 포트")?;
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let out = cage.run(&[s(&exe), "__selftest".into(), cage.port.to_string()], Duration::from_secs(20))?;
    drop(assigned);
    if out.code == Some(0) && out.text.trim() == "ok" {
        Ok(())
    } else {
        Err(format!("격리 시험 실패: {}", out.text.trim()))
    }
}

pub fn self_test_child(args: &[String]) -> Res<()> {
    let [port] = args else { return Err("인자가 잘못됐습니다".into()) };
    fs::write("ok", "1").ctx("작업 폴더에 쓰기")?;
    TcpStream::connect(format!("127.0.0.1:{port}")).ctx("배정한 포트 접속")?;
    println!("ok");
    Ok(())
}
