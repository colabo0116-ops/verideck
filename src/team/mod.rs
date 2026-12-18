//! Live Team Workspace 도메인 모델, 라우터, 컨텍스트 엔진.
pub mod apply;
pub mod context;
pub mod hub;
pub mod lease;
pub mod orchestrator;
pub mod router;

use crate::config::{Class, Provider};
use crate::secrets::Secrets;
use crate::snapshot::Excluded;
use serde::{Deserialize, Serialize};
use std::fmt;

pub use crate::git::{parse_multi_file_unified_diff, parse_unified_diff_hunks};

/// 팀 API 및 오케스트레이터 오류 분류.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamErrKind {
    BadRequest,
    Forbidden,
    NotFound,
    Conflict,
    Internal,
}

/// HTTP 상태 매핑을 포함한 팀 도메인 오류.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamError {
    pub kind: TeamErrKind,
    pub msg: String,
}

impl TeamError {
    pub fn new(kind: TeamErrKind, msg: impl Into<String>) -> Self {
        Self { kind, msg: msg.into() }
    }
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(TeamErrKind::BadRequest, msg)
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(TeamErrKind::Forbidden, msg)
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(TeamErrKind::NotFound, msg)
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(TeamErrKind::Conflict, msg)
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(TeamErrKind::Internal, msg)
    }
}

impl fmt::Display for TeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for TeamError {}

impl From<String> for TeamError {
    fn from(msg: String) -> Self {
        Self::conflict(msg)
    }
}

impl From<TeamError> for String {
    fn from(err: TeamError) -> Self {
        err.msg
    }
}

/// 사용자가 입력창에서 고르는 팀 실행 모드.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamMode {
    #[default]
    Auto,
    Instant,
    Discuss,
    Build,
}

impl TeamMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TeamMode::Auto => "auto",
            TeamMode::Instant => "instant",
            TeamMode::Discuss => "discuss",
            TeamMode::Build => "build",
        }
    }

    pub fn parse(s: &str) -> crate::util::Res<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(TeamMode::Auto),
            "instant" => Ok(TeamMode::Instant),
            "discuss" => Ok(TeamMode::Discuss),
            "build" => Ok(TeamMode::Build),
            _ => Err(format!("지원하지 않는 팀 모드입니다: {s}")),
        }
    }
}

/// 라우터가 결정한 실행 트랙.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Track {
    Instant,
    Discuss,
    QuickEdit,
    TeamBuild,
}

impl Track {
    pub fn as_str(self) -> &'static str {
        match self {
            Track::Instant => "instant",
            Track::Discuss => "discuss",
            Track::QuickEdit => "quick_edit",
            Track::TeamBuild => "team_build",
        }
    }

    #[cfg(test)]
    pub fn parse(s: &str) -> crate::util::Res<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "instant" => Ok(Track::Instant),
            "discuss" => Ok(Track::Discuss),
            "quick_edit" | "quick-edit" => Ok(Track::QuickEdit),
            "team_build" | "team-build" | "build" => Ok(Track::TeamBuild),
            _ => Err(format!("지원하지 않는 트랙입니다: {s}")),
        }
    }
}

/// 참여 에이전트별 역할 관점 프로필.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleLens {
    pub id: String,
    pub label: String,
    pub focus: String,
}

/// Diff 카드에 표시하는 개별 파일 변경 항목.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFileItem {
    pub path: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// 통합 diff 줄 유형.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Add,
    Del,
}

/// 통합 diff hunk 내부의 개별 줄.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<usize>,
    pub text: String,
}

/// 통합 diff의 단일 hunk (`@@ -a,b +c,d @@ ...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    #[serde(default)]
    pub lines: Vec<DiffLine>,
}

/// 파일별 구조화 diff 패치.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffFilePatch {
    pub path: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
    #[serde(default)]
    pub hunks: Vec<DiffHunk>,
}

/// Diff 뷰어 라인 범위 선택에 달린 재작업 코멘트.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineReviewComment {
    pub path: String,
    pub side: String,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default)]
    pub code_line: String,
    pub body: String,
}

/// Hunk 내부 줄에 비밀 토큰과 다중 줄 개인 키 본문이 남지 않게 가린다.
pub(crate) fn redact_hunk_lines(lines: &mut [DiffLine], secrets: &Secrets) {
    if lines.is_empty() {
        return;
    }
    for line in lines.iter_mut() {
        line.text = secrets.redact(&line.text);
    }
    let joined = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
    let cross = secrets.redact(&joined);
    if cross != joined {
        let split: Vec<&str> = cross.split('\n').collect();
        if split.len() == lines.len() {
            for (line, safe) in lines.iter_mut().zip(split) {
                line.text = safe.to_string();
            }
        } else {
            for line in lines.iter_mut() {
                line.text = "(민감한 키가 포함되어 숨김)".to_string();
            }
        }
    }
}

/// 채팅 타임라인에 게시되는 변경 요약·검증 결과 카드.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffCard {
    #[serde(default)]
    pub files: Vec<DiffFileItem>,
    #[serde(default)]
    pub file_diffs: Vec<DiffFilePatch>,
    #[serde(default)]
    pub diff_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_passed: Option<bool>,
    #[serde(default)]
    pub probe_summary: String,
    #[serde(default)]
    pub blocked: Vec<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_summary: Option<String>,
}

/// `team_session.meta` JSON 컬럼에 저장되는 세션 부가 상태.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TeamSessionMeta {
    #[serde(default)]
    pub agents: Vec<Provider>,
    #[serde(default)]
    pub secret_globs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_diff: Option<DiffCard>,
    #[serde(default)]
    pub has_unapplied_edits: bool,
    #[serde(default)]
    pub pending_worktree_apply: bool,
    #[serde(default)]
    pub excluded: Vec<Excluded>,
}

/// SQLite `team_session` 테이블 레코드.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamSessionRecord {
    pub id: String,
    pub repo: String,
    pub class: Class,
    pub base_commit: String,
    pub mode: TeamMode,
    pub status: String,
    pub moderator: Option<Provider>,
    pub created: i64,
    pub updated: i64,
    pub meta: TeamSessionMeta,
}

/// SQLite `team_message` 테이블 레코드.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMessage {
    pub id: i64,
    pub session_id: String,
    pub seq: i64,
    pub sender: String,
    pub target: Option<String>,
    pub kind: String,
    pub body: String,
    pub created: i64,
}

/// 에이전트 창의 최근 도구 활동.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolActivity {
    pub id: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub kind: String,
    pub status: String,
}

/// 에이전트 창 스냅샷 (`team_pane_state` + 메모리 브로드캐스트 공용).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub session_id: String,
    pub agent: String,
    pub status: String,
    pub updated: i64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_lens: Option<RoleLens>,
    #[serde(default)]
    pub thinking: String,
    #[serde(default)]
    pub stream: String,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub tools: Vec<ToolActivity>,
}
