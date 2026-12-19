//! 공급자별 인증·과금·비신뢰 저장소 설정 가드. 값은 출력하지 않고 항목 이름만 알린다.
pub mod claude;
pub mod codex;
pub mod gemini;
pub mod local;

pub use claude::{check_files, check_user_files, clean_env, ignored_env, judge_auth, judge_event};
pub use local::{check_local_endpoint, LocalEndpoint};
