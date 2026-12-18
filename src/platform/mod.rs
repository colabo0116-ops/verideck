//! 운영체제마다 다른 부분. 지금은 macOS만 구현한다.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(not(target_os = "macos"))]
compile_error!("VeriDeck은 아직 macOS만 지원합니다");
