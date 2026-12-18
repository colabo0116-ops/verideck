//! 공급자 전반에서 공통으로 사용하는 에이전트 오류 분류기.
use crate::config::Provider;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentErrorKind {
    AuthInvalid,
    QuotaExceeded,
    OverageBlocked,
    Transient5xx,
    NoProgressTimeout,
    RequestBlocked,
    ConfigForbidden,
    Stopped,
    Other,
}

impl AgentErrorKind {
    pub fn is_retryable_before_edit(self) -> bool {
        matches!(self, AgentErrorKind::Transient5xx)
    }

    pub fn is_fallback_trigger(self) -> bool {
        matches!(self, AgentErrorKind::QuotaExceeded | AgentErrorKind::NoProgressTimeout | AgentErrorKind::Transient5xx | AgentErrorKind::RequestBlocked)
    }
}

pub fn classify_error(exit_code: Option<i32>, text: &str, provider: Provider) -> AgentErrorKind {
    let low = text.to_ascii_lowercase();
    if low.contains("사용자가 중단") || low.contains("interrupted") {
        return AgentErrorKind::Stopped;
    }
    if low.contains("isusingoverage") || low.contains("추가 요금") || low.contains("billing_hard_limit") {
        return AgentErrorKind::OverageBlocked;
    }
    if low.contains("무진전") || low.contains("no progress") || low.contains("watchdog") {
        return AgentErrorKind::NoProgressTimeout;
    }
    if low.contains("request blocked") || low.contains("request_blocked") || low.contains("content_filter") || low.contains("policy_violation") {
        return AgentErrorKind::RequestBlocked;
    }
    if (provider == Provider::Gemini && exit_code == Some(3))
        || ["usage_limit_exceeded", "rate_limit_exceeded", "rate_limit_error", "resource_exhausted", "quota", "429", "too many requests"].iter().any(|k| low.contains(k))
    {
        return AgentErrorKind::QuotaExceeded;
    }
    if ["authentication_failed", "unauthorized", "not logged in", "login required", "invalid_api_key", "401"].iter().any(|k| low.contains(k)) {
        return AgentErrorKind::AuthInvalid;
    }
    if ["502", "503", "504", "529", "overloaded", "econnreset", "etimedout", "connection reset", "temporarily unavailable", "systemerror"].iter().any(|k| low.contains(k)) {
        return AgentErrorKind::Transient5xx;
    }
    if low.contains("허용하지 않음") || low.contains("거부했습니다") {
        return AgentErrorKind::ConfigForbidden;
    }
    AgentErrorKind::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_provider_errors() {
        assert_eq!(classify_error(Some(3), "", Provider::Gemini), AgentErrorKind::QuotaExceeded);
        assert_eq!(classify_error(Some(1), "RESOURCE_EXHAUSTED 429 quota exceeded", Provider::Gemini), AgentErrorKind::QuotaExceeded);
        assert_eq!(classify_error(Some(1), "usage_limit_exceeded", Provider::Codex), AgentErrorKind::QuotaExceeded);
        assert_eq!(classify_error(Some(1), "Request blocked by safety policy", Provider::Codex), AgentErrorKind::RequestBlocked);
        assert_eq!(classify_error(Some(1), "systemError: internal failure", Provider::Codex), AgentErrorKind::Transient5xx);
        assert_eq!(classify_error(Some(1), "HTTP 503 overloaded", Provider::Claude), AgentErrorKind::Transient5xx);
        assert_eq!(classify_error(Some(1), "authentication_failed: not logged in", Provider::Codex), AgentErrorKind::AuthInvalid);
        assert_eq!(classify_error(None, "무진전 워치독 50초 초과", Provider::Codex), AgentErrorKind::NoProgressTimeout);
        assert!(AgentErrorKind::Transient5xx.is_retryable_before_edit());
        assert!(!AgentErrorKind::QuotaExceeded.is_retryable_before_edit());
        assert!(AgentErrorKind::QuotaExceeded.is_fallback_trigger());
        assert!(AgentErrorKind::NoProgressTimeout.is_fallback_trigger());
    }
}
