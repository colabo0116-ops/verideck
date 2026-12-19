//! 운영체제마다 다른 부분(macOS Seatbelt · Linux Landlock/Seccomp · Windows 11 Job Object).
use crate::config::Provider;
use crate::util::{sha256, Res};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

pub mod common;
#[allow(unused_imports)]
pub use common::{recommend_local_tier, GpuDevice, GpuVendor, HardwareProfile, LocalTierRecommendation, MemoryTopology};

pub const OUTPUT_LIMIT: usize = 4 << 20;

/// 커널 격리의 단일 소유권 계층: 외부 CLI 자체 샌드박스(`AdapterDelegated`)와
/// 하네스 직접 커널 격리(`HarnessEnforced`)를 배타적으로 분리해 중첩 샌드박스 충돌을 차단한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxOwnership {
    AdapterDelegated,
    HarnessEnforced,
}

impl SandboxOwnership {
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxOwnership::AdapterDelegated => "adapter_delegated",
            SandboxOwnership::HarnessEnforced => "harness_enforced",
        }
    }
}

pub fn ownership_for_provider(p: Option<Provider>) -> SandboxOwnership {
    match p {
        Some(Provider::Claude | Provider::Codex | Provider::Gemini) => SandboxOwnership::AdapterDelegated,
        Some(Provider::Local) | None => SandboxOwnership::HarnessEnforced,
    }
}

/// 격리 실행 시 프로브·서비스에 적용되는 자원 상한.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimits {
    pub max_wall: Duration,
    pub max_memory_bytes: u64,
    pub max_cpu_secs: u64,
    pub max_procs: u32,
    pub max_file_bytes: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_wall: Duration::from_secs(600),
            max_memory_bytes: 2 << 30, // 2 GiB
            max_cpu_secs: 300,
            max_procs: 64,
            max_file_bytes: 1 << 30, // 1 GiB
        }
    }
}

/// 격리 안에 더 열어 주거나 알려 줄 환경.
#[derive(Debug, Clone, Default)]
pub struct Env {
    /// 읽고 실행할 수 있는 개발 도구 폴더. 안의 `bin`이 명령을 찾는 곳에 들어간다.
    pub tools: Vec<PathBuf>,
    /// 명령을 먼저 찾을 폴더. 작업 폴더에서 본 경로.
    pub path: Vec<String>,
    pub vars: Vec<(String, String)>,
    /// 패키지를 설치할 때만 여는 중계기의 포트. Windows는 접속을 막지 못해 쓰지 않는다.
    #[cfg_attr(windows, allow(dead_code))]
    pub proxy: Option<u16>,
}

#[derive(Debug)]
pub struct Output {
    /// 시간 초과나 신호로 끝났으면 없음.
    pub code: Option<i32>,
    pub timed_out: bool,
    pub resource_exceeded: Option<String>,
    pub text: String,
    /// 출력이 길어 앞부분을 버렸는지.
    pub cut: bool,
}

pub trait IsolationBackend: Sync {
    fn name(&self) -> &'static str;
    fn os_version(&self) -> String;
    fn self_test(&self, dir: &Path) -> Res<()>;
    /// 이 운영체제에서 격리가 막지 못하는 것. 없으면 모두 막는다.
    fn gap(&self) -> Option<&'static str> {
        None
    }
    fn doctor_notes(&self) -> Vec<String> {
        Vec::new()
    }
}

pub type CageStartHook = fn(&str, u64) -> Res<()>;
pub type CageDoneHook = fn(&str);

static CAGE_HOOKS: Mutex<Option<(CageStartHook, CageDoneHook)>> = Mutex::new(None);

/// 감시 프로세스가 켜졌을 때 격리 시작/종료 알림 훅을 등록한다(`platform -> watch` 순환 참조 방지).
pub fn set_cage_hooks(on_start: CageStartHook, on_done: CageDoneHook) {
    *CAGE_HOOKS.lock().unwrap_or_else(PoisonError::into_inner) = Some((on_start, on_done));
}

pub(crate) fn notify_cage_start(marker: &str, room: u64) -> Res<()> {
    let hook = CAGE_HOOKS.lock().unwrap_or_else(PoisonError::into_inner).map(|(f, _)| f);
    match hook {
        Some(f) => f(marker, room),
        None => Ok(()),
    }
}

pub(crate) fn notify_cage_done(marker: &str) {
    let hook = CAGE_HOOKS.lock().unwrap_or_else(PoisonError::into_inner).map(|(_, f)| f);
    if let Some(f) = hook {
        f(marker);
    }
}

pub fn parse_git_version(out: &str) -> Option<(u32, u32)> {
    let ver = out.split_whitespace().find(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut parts = ver.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().ok()?;
    Some((major, minor))
}

fn selftest_fingerprint() -> String {
    let b = backend();
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).ok();
    let meta = exe.as_ref().and_then(|p| fs::metadata(p).ok());
    let mtime = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let len = meta.as_ref().map_or(0, |m| m.len());
    sha256(format!("{}:{}:{}:{len}:{mtime}:{}", b.name(), b.os_version(), exe.map_or_else(String::new, |p| p.display().to_string()), env!("CARGO_PKG_VERSION")).as_bytes())
}

/// 일반 실행에서 24시간·OS 빌드·바이너리 변경 전까지 격리 자가 점검 결과를 캐시한다(`doctor`·`VERIDECK_STRICT_SELFTEST=1`는 매번 실행).
pub fn self_test_cached(data_dir: &Path, scratch_dir: &Path) -> Res<()> {
    let cache = data_dir.join("selftest.ok");
    let fp = selftest_fingerprint();
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let strict = std::env::var_os("VERIDECK_STRICT_SELFTEST").is_some_and(|v| v == "1");
    if !strict
        && let Ok(text) = fs::read_to_string(&cache)
        && let Some((saved_fp, ts)) = text.trim().split_once(' ')
        && saved_fp == fp
        && ts.parse::<u64>().is_ok_and(|t| now.saturating_sub(t) < 24 * 60 * 60)
    {
        return Ok(());
    }
    self_test(scratch_dir)?;
    let _ = crate::util::write_atomic(&cache, format!("{fp} {now}").as_bytes());
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
compile_error!("VeriDeck은 macOS, Linux, Windows만 지원합니다");
