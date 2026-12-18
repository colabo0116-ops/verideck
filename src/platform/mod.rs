//! 운영체제마다 다른 부분. 지금은 macOS(Seatbelt)를 구현한다.
use crate::util::Res;
use std::path::Path;

pub trait IsolationBackend: Sync {
    fn name(&self) -> &'static str;
    fn os_version(&self) -> String;
    fn self_test(&self, dir: &Path) -> Res<()>;
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(not(target_os = "macos"))]
compile_error!("VeriDeck은 아직 macOS만 지원합니다");
