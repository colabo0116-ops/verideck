//! 운영체제마다 다른 부분. 지금은 macOS(Seatbelt)를 구현한다.
use crate::util::Res;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

pub trait IsolationBackend: Sync {
    fn name(&self) -> &'static str;
    fn os_version(&self) -> String;
    fn self_test(&self, dir: &Path) -> Res<()>;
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

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(not(target_os = "macos"))]
compile_error!("VeriDeck은 아직 macOS만 지원합니다");
