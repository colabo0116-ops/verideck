//! 팀 세션 변경 검증, 멀티턴 Git 스태킹 커밋, 비스테이징 작업 트리 적용 및 폐기.
use crate::git::Repo;
use crate::platform;
use crate::secrets::Secrets;
use crate::snapshot::{self, Change, Excluded};
use crate::store::Store;
use crate::team::{orchestrator, TeamError, TeamSessionRecord, WorktreeApply};
use crate::util::{sha256, Dirs};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static APPLY_SEQ: AtomicU64 = AtomicU64::new(0);

/// 팀 세션 변경을 원본 저장소에 반영하는 전략.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyStrategy {
    Branch,
    WorkingTree,
}

/// 검사가 보증하지 않는 변경도 적용하겠다고 사용자가 고른 것.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Allow {
    /// 검사를 통과하지 못했어도
    pub failed: bool,
    /// 검사하지 않았어도
    pub unchecked: bool,
}

/// 적용 결과 요약.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyOutcome {
    pub branch: String,
    pub commit: String,
    pub strategy: ApplyStrategy,
    pub wip: bool,
    pub files: Vec<String>,
    pub applied_to_worktree: bool,
}

/// `dirs.runs/team/<session_id>` 경로를 검증해 돌려준다.
pub fn session_dir(dirs: &Dirs, session_id: &str) -> Result<PathBuf, TeamError> {
    if session_id.is_empty() || !session_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return Err(TeamError::bad_request(format!("유효하지 않은 팀 세션 ID입니다: {session_id}")));
    }
    Ok(dirs.runs.join("team").join(session_id))
}

fn lock_session(dir: &Path) -> Result<File, TeamError> {
    let f = File::create(dir.join("lock")).map_err(|e| TeamError::internal(format!("잠금 파일: {e}")))?;
    let end = Instant::now() + Duration::from_secs(4);
    while f.try_lock().is_err() {
        if Instant::now() > end {
            return Err(TeamError::conflict("다른 곳에서 이 팀 세션을 처리하고 있습니다"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(f)
}

pub(crate) fn is_ancestor(repo: &Repo, ancestor: &str, descendant: &str) -> Result<bool, TeamError> {
    match repo.raw(&["merge-base", "--is-ancestor", ancestor, descendant], &[], &[]).map_err(TeamError::internal)? {
        (Some(0), ..) => Ok(true),
        (Some(1), ..) => Ok(false),
        (_, _, e) => Err(TeamError::internal(format!("git merge-base: {}", e.trim()))),
    }
}

/// 채팅이 만들어진 뒤 저장소에 생긴 커밋을 다음 요청부터 보게 할 새 기준. 그대로 두어야 하면 없다.
/// 적용하지 않은 수정이 있거나, 아직 합치지 않은 이 채팅의 브랜치가 있으면 옮기지 않는다.
pub fn newest_base(repo: &Repo, session: &TeamSessionRecord) -> Option<String> {
    if session.meta.has_unapplied_edits || session.meta.pending_worktree_apply {
        return None;
    }
    let head = repo.head().ok().filter(|h| *h != session.base_commit)?;
    let Some(applied) = session.meta.applied_commit.as_deref() else { return Some(head) };
    if is_ancestor(repo, &head, &session.base_commit).ok()? {
        return None;
    }
    let merged = is_ancestor(repo, applied, &head).ok()? || contains_changes(repo, applied, &head);
    merged.then_some(head)
}

/// 저장소에 새 커밋이 있는데 이 채팅은 아직 합치지 않은 자기 브랜치 위에 있어 그 커밋을 못 보는지.
pub fn is_behind(repo: &Repo, session: &TeamSessionRecord) -> bool {
    session.meta.applied_commit.is_some()
        && newest_base(repo, session).is_none()
        && repo.head().is_ok_and(|h| h != session.base_commit && !is_ancestor(repo, &h, &session.base_commit).unwrap_or(true))
}

/// 사용자가 변경을 직접 커밋했거나 하나로 합쳐(squash) 넣었는지. 그러면 커밋은 달라도 파일 내용은 같다.
fn contains_changes(repo: &Repo, applied: &str, head: &str) -> bool {
    let names = |a: &str, b: &str, only: &[&str]| -> Option<Vec<String>> {
        let mut args = vec!["diff", "--name-only", "-z", "--no-ext-diff", "--no-textconv", "--no-renames", a, b, "--"];
        args.extend(only);
        let out = repo.run(&args, &[], &[]).ok()?;
        Some(out.split(|&c| c == 0).filter(|s| !s.is_empty()).map(|s| format!(":(literal){}", String::from_utf8_lossy(s))).collect())
    };
    let Ok(fork) = repo.run(&["merge-base", applied, head], &[], &[]) else { return false };
    let Some(ours) = names(String::from_utf8_lossy(&fork).trim(), applied, &[]) else { return false };
    let ours: Vec<&str> = ours.iter().map(String::as_str).collect();
    !ours.is_empty() && names(applied, head, &ours).is_some_and(|d| d.is_empty())
}

fn target_branch(session_id: &str, applied_branch: Option<&str>) -> String {
    if let Some(b) = applied_branch {
        return b.to_string();
    }
    let short_src = session_id.strip_prefix("team-").filter(|s| !s.is_empty()).unwrap_or(session_id);
    let short = &short_src[..short_src.len().min(8)];
    format!("verideck/team-{short}")
}

fn refresh_base_snapshot(dir: &Path, repo: &Repo, commit: &str, secrets: &Secrets) -> Result<Vec<Excluded>, TeamError> {
    let base_dir = dir.join("base");
    let seq = APPLY_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage = dir.join(format!(".base-stage-{}-{seq}", std::process::id()));
    let (excluded, listing) = match snapshot::export_with_listing(repo, commit, &stage, secrets) {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(TeamError::internal(e));
        }
    };
    if let Err(e) = platform::swap_in(&stage, &base_dir) {
        let _ = fs::remove_dir_all(&stage);
        return Err(TeamError::internal(e));
    }
    if stage.symlink_metadata().is_ok() {
        let _ = fs::remove_dir_all(&stage);
    }
    snapshot::save_listing(&dir.join("base-listing.json"), &listing).map_err(TeamError::internal)?;
    Ok(excluded.into_iter().map(|e| Excluded { path: secrets.name(&e.path), reason: e.reason }).collect())
}

/// 변경 카드가 보여 준 내용과 실제 파일이 같은지 견줄 지문.
pub(crate) fn change_key(changes: &[Change]) -> String {
    let mut sorted: Vec<_> = changes.iter().map(|c| (&c.path, c.kind, &c.mode, &c.sha256)).collect();
    sorted.sort_by_key(|c| c.0);
    sha256(&serde_json::to_vec(&sorted).unwrap_or_default())
}

/// 잠근 뒤 세션과 저장소를 연다. 잠금은 돌려준 파일을 놓을 때 풀린다.
fn open_locked(dirs: &Dirs, store: &Store, session_id: &str) -> Result<(File, PathBuf, TeamSessionRecord, Repo), TeamError> {
    let load = || store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")));
    let dir = session_dir(dirs, session_id)?;
    load()?;
    if !dir.is_dir() {
        return Err(TeamError::conflict(format!("팀 작업 폴더가 없습니다: {}", dir.display())));
    }
    let lock = lock_session(&dir)?;
    let session = load()?;
    let repo = Repo::open(Path::new(&session.repo)).map_err(TeamError::conflict)?;
    if repo.root != Path::new(&session.repo) {
        return Err(TeamError::conflict("저장소의 위치가 바뀌었습니다"));
    }
    Ok((lock, dir, session, repo))
}

/// 팀 세션의 변경을 `verideck/team-<short>` 브랜치에 이어 커밋하고, `WorkingTree` 전략이면 사용자의 작업 폴더에도 넣는다.
/// 사용자가 화면에서 본 변경만 적용한다.
pub fn apply_session(dirs: &Dirs, store: &Store, session_id: &str, strategy: ApplyStrategy, allow: Allow) -> Result<ApplyOutcome, TeamError> {
    let (_lock, dir, mut session, repo) = open_locked(dirs, store, session_id)?;
    let base_dir = dir.join("base");
    let work_dir = dir.join("work");
    if !base_dir.is_dir() || !work_dir.is_dir() {
        return Err(TeamError::conflict("팀 작업 폴더가 준비되지 않았습니다"));
    }
    let secrets = Secrets::new(&session.meta.secret_globs).map_err(TeamError::conflict)?;

    let d = snapshot::diff(&repo, &base_dir, &work_dir, &session.meta.excluded, &secrets).map_err(TeamError::internal)?;
    if d.changes.is_empty() && d.blocked.is_empty() {
        // 브랜치에만 저장했던 것은 나중에라도 작업 폴더에 넣을 수 있다.
        if strategy == ApplyStrategy::WorkingTree
            && (session.meta.pending_worktree_apply || session.meta.worktree_commit != session.meta.applied_commit)
            && let (Some(branch), Some(commit)) = (session.meta.applied_branch.clone(), session.meta.applied_commit.clone())
        {
            let files = bring_to_folder(&repo, store, &mut session, &branch, &commit, &secrets)?;
            let wip = repo.run(&["log", "-1", "--format=%s", &commit], &[], &[]).is_ok_and(|b| String::from_utf8_lossy(&b).starts_with("[WIP] "));
            record_applied_lesson(store, &session, &branch, &commit, wip, &files, true, &secrets);
            return Ok(ApplyOutcome { branch, commit, strategy, wip, files, applied_to_worktree: true });
        }
        return Err(TeamError::conflict("적용할 변경이 없습니다"));
    }

    let Some(card) = session.meta.last_diff.clone().filter(|c| c.change_key.as_ref() == Some(&change_key(&d.changes))) else {
        session.meta.has_unapplied_edits = true;
        session.meta.last_diff = Some(orchestrator::unchecked_card(&base_dir, &work_dir, &d, "화면에 보인 뒤 파일이 바뀌어 다시 보여 줍니다.", &secrets));
        store.update_team_session(&session).map_err(TeamError::internal)?;
        return Err(TeamError::conflict("화면에 보인 변경과 실제 변경이 다릅니다. 바뀐 카드를 다시 확인하세요"));
    };
    if !d.blocked.is_empty() {
        return Err(TeamError::conflict(format!("차단된 변경이 있어 적용할 수 없습니다: {}", d.blocked.join("; "))));
    }
    if card.probe_passed == Some(false) && !allow.failed {
        return Err(TeamError::conflict("검사를 통과하지 못한 변경입니다. 그래도 적용하려면 '미완성'으로 저장하겠다고 확인해 주세요"));
    }
    if card.probe_passed.is_none() && !allow.unchecked {
        return Err(TeamError::conflict("검사하지 않은 변경입니다. 그래도 적용하려면 확인한 뒤 다시 시도하세요"));
    }
    let wip = card.probe_passed == Some(false);

    let files = d
        .changes
        .iter()
        .map(|c| {
            let data = match &c.sha256 {
                None => Vec::new(),
                Some(expected) => {
                    let bytes = fs::read(work_dir.join(&c.path)).map_err(|e| TeamError::internal(format!("{}: {e}", c.path)))?;
                    if sha256(&bytes) != *expected {
                        return Err(TeamError::conflict(format!("검사한 뒤 내용이 바뀌어 커밋하지 않았습니다: {}", c.path)));
                    }
                    bytes
                }
            };
            Ok((c.path.clone(), c.mode.clone(), data))
        })
        .collect::<Result<Vec<_>, TeamError>>()?;
    let file_paths: Vec<String> = d.changes.iter().map(|c| c.path.clone()).collect();

    if session.meta.applied_branch.is_none() && repo.blocks_our_branches().map_err(TeamError::internal)? {
        return Err(TeamError::conflict("'verideck' 브랜치가 있어 verideck/team-* 브랜치를 만들 수 없습니다"));
    }
    let branch = target_branch(&session.id, session.meta.applied_branch.as_deref());
    // 사용자가 합친 뒤 지운 브랜치는 새로 만든다.
    let branch_ref = format!("refs/heads/{branch}");
    let has_branch = matches!(repo.raw(&["rev-parse", "--verify", "--quiet", &branch_ref], &[], &[]), Ok((Some(0), ..)));
    let expected_old_tip = session.meta.applied_commit.clone().filter(|_| has_branch || session.meta.applied_commit.as_ref() == Some(&session.base_commit));
    let parent = session.base_commit.clone();

    let index = dir.join("index");
    for f in [index.clone(), dir.join("index.lock")] {
        if f.exists() {
            fs::remove_file(&f).map_err(|e| TeamError::internal(format!("이전 색인 정리: {e}")))?;
        }
    }
    let checked = match card.probe_passed {
        Some(true) => card.probe_summary.strip_prefix("검사 ").unwrap_or(&card.probe_summary).to_string(),
        Some(false) => "통과하지 못함".to_string(),
        None => "하지 않음".to_string(),
    };
    let subject = if session.meta.title.is_empty() { format!("VeriDeck 팀 세션: {}", session.id) } else { session.meta.title.clone() };
    let msg = format!(
        "{}{subject}\n\n검사: {checked}\n팀 세션: {}\n\n변경 파일 ({}):\n{}\n",
        if wip { "[WIP] " } else { "" },
        session.id,
        file_paths.len(),
        file_paths.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n"),
    );
    let commit = repo.commit_onto(&parent, &branch, expected_old_tip.as_deref(), &files, &msg, &index).map_err(TeamError::conflict)?;

    let excluded = refresh_base_snapshot(&dir, &repo, &commit, &secrets)?;
    session.base_commit = commit.clone();
    session.meta.applied_branch = Some(branch.clone());
    session.meta.applied_commit = Some(commit.clone());
    session.meta.has_unapplied_edits = false;
    session.meta.last_diff = None;
    session.meta.excluded = excluded;
    session.meta.pending_worktree_apply = strategy == ApplyStrategy::WorkingTree;
    session.meta.pending_conflicts = Vec::new();
    store.update_team_session(&session).map_err(TeamError::internal)?;

    let applied_to_worktree = strategy == ApplyStrategy::WorkingTree;
    let files = if applied_to_worktree { bring_to_folder(&repo, store, &mut session, &branch, &commit, &secrets)? } else { file_paths };
    store.release_team_file_leases(session_id).map_err(TeamError::internal)?;
    record_applied_lesson(store, &session, &branch, &commit, wip, &files, applied_to_worktree, &secrets);
    Ok(ApplyOutcome { branch, commit, strategy, wip, files, applied_to_worktree })
}

/// 브랜치에 저장한 커밋을 사용자의 작업 폴더에 넣고, 넣은 파일을 돌려준다.
/// 다른 파일을 고치는 중이어도 되지만, 사용자가 직접 고친 파일이 하나라도 겹치면 아무것도 바꾸지 않는다.
fn bring_to_folder(repo: &Repo, store: &Store, session: &mut TeamSessionRecord, branch: &str, commit: &str, secrets: &Secrets) -> Result<Vec<String>, TeamError> {
    // 폴더에는 지난번에 넣은 커밋이 있거나, 사용자가 되돌렸거나 직접 커밋했으면 저장소의 지금 커밋이 있다.
    let head = repo.head().map_err(TeamError::conflict)?;
    let fork = repo.run(&["merge-base", &head, commit], &[], &[]).map(|b| String::from_utf8_lossy(&b).trim().to_string()).ok();
    let mut best: Option<(String, Vec<String>, Vec<String>)> = None;
    for from in [session.meta.worktree_commit.clone(), fork].into_iter().flatten() {
        // 오래된 커밋은 git이 이미 치웠을 수 있다.
        let Ok(changed) = repo.changed_files(&from, commit) else { continue };
        let (mut edited, mut files) = (Vec::new(), Vec::new());
        for c in changed {
            let now = repo.disk_oid(&c.path).map_err(TeamError::internal)?;
            if now == c.from {
                files.push(c.path);
            } else if now != c.to {
                edited.push(secrets.name(&c.path));
            }
        }
        if best.as_ref().is_none_or(|b| edited.len() < b.1.len()) {
            best = Some((from, edited, files));
        }
    }
    session.meta.pending_worktree_apply = true;
    let Some((from, edited, files)) = best else {
        store.update_team_session(session).map_err(TeamError::internal)?;
        return Err(TeamError::conflict(format!("작업 폴더와 견줄 커밋을 찾지 못해 반영하지 않았습니다. 변경은 {branch}에 저장돼 있습니다")));
    };
    session.meta.pending_conflicts = edited;
    if !session.meta.pending_conflicts.is_empty() {
        store.update_team_session(session).map_err(TeamError::internal)?;
        let names = session.meta.pending_conflicts.join(", ");
        return Err(TeamError::conflict(format!("다음 파일을 직접 고치셔서 덮어쓰지 않았습니다: {names}. 변경은 {branch}에 저장돼 있습니다")));
    }
    if !files.is_empty() {
        let patch = repo.diff_commits(&from, commit, &files).map_err(TeamError::internal)?;
        repo.apply_patch_unstaged(&patch, false).map_err(TeamError::conflict)?;
    }
    session.meta.pending_worktree_apply = false;
    session.meta.worktree_commit = Some(commit.to_string());
    session.meta.last_worktree_apply = (!files.is_empty()).then(|| WorktreeApply { from, to: commit.to_string(), files: files.clone() });
    store.update_team_session(session).map_err(TeamError::internal)?;
    store.release_team_file_leases(&session.id).map_err(TeamError::internal)?;
    Ok(files)
}

/// 마지막으로 작업 폴더에 넣은 변경을 되돌린다. 브랜치에는 그대로 남는다. 그 뒤에 사용자가 고친 파일이 있으면 아무것도 바꾸지 않는다.
pub fn undo_worktree_apply(dirs: &Dirs, store: &Store, session_id: &str) -> Result<Vec<String>, TeamError> {
    let (_lock, _, mut session, repo) = open_locked(dirs, store, session_id)?;
    let Some(last) = session.meta.last_worktree_apply.clone() else {
        return Err(TeamError::conflict("되돌릴 반영이 없습니다"));
    };
    let secrets = Secrets::new(&session.meta.secret_globs).map_err(TeamError::conflict)?;
    let mut edited = Vec::new();
    for c in repo.changed_files(&last.from, &last.to).map_err(TeamError::conflict)?.into_iter().filter(|c| last.files.contains(&c.path)) {
        if repo.disk_oid(&c.path).map_err(TeamError::internal)? != c.to {
            edited.push(secrets.name(&c.path));
        }
    }
    if !edited.is_empty() {
        return Err(TeamError::conflict(format!("다음 파일을 반영한 뒤에 고치셔서 되돌리지 않았습니다: {}", edited.join(", "))));
    }
    let patch = repo.diff_commits(&last.from, &last.to, &last.files).map_err(TeamError::internal)?;
    repo.apply_patch_unstaged(&patch, true).map_err(TeamError::conflict)?;
    session.meta.worktree_commit = Some(last.from);
    session.meta.last_worktree_apply = None;
    store.update_team_session(&session).map_err(TeamError::internal)?;
    Ok(last.files)
}

/// 작업 폴더에 넣지 못한 변경을 브랜치에만 두기로 한다. 파일은 건드리지 않는다.
pub fn keep_branch_only(dirs: &Dirs, store: &Store, session_id: &str) -> Result<(), TeamError> {
    let (_lock, _, mut session, _) = open_locked(dirs, store, session_id)?;
    session.meta.pending_worktree_apply = false;
    session.meta.pending_conflicts = Vec::new();
    store.update_team_session(&session).map_err(TeamError::internal)?;
    store.release_team_file_leases(session_id).map_err(TeamError::internal)
}

/// 사용자의 저장소가 이 채팅의 변경을 모두 담은 새 커밋으로 나아갔다. 이제부터 그 커밋에서 이어 간다.
pub fn move_base(session: &mut TeamSessionRecord, head: String) {
    if session.base_commit != head {
        session.base_commit = head;
        session.meta.worktree_commit = session.meta.applied_commit.clone();
        session.meta.last_worktree_apply = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn record_applied_lesson(
    store: &Store,
    session: &crate::team::TeamSessionRecord,
    branch: &str,
    commit: &str,
    wip: bool,
    files: &[String],
    applied_to_worktree: bool,
    secrets: &Secrets,
) {
    let is_secret = session.class == crate::config::Class::Secret;
    let short = &commit[..commit.len().min(8)];
    let kind_label = if applied_to_worktree { "작업 트리 적용" } else { "브랜치 커밋" };
    let wip_label = if wip { " [WIP]" } else { "" };
    let preview: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
    let summary = format!("{kind_label}{wip_label} · {branch} ({short}) · 파일 {}개({})", files.len(), preview.join(", "));
    let _ = crate::memory::record_lesson(
        store,
        &session.repo,
        &format!("team:{}", session.id),
        is_secret,
        "team_applied",
        &format!("팀 변경 적용 ({})", session.id),
        &summary,
        secrets,
    );
}

/// 적용되지 않은 작업 트리와 워커 서브클론(`work-*`)을 정리하고 파일 리스를 해제한다. 이미 만들어진 Git 브랜치는 건드리지 않는다.
pub fn discard_session(dirs: &Dirs, store: &Store, session_id: &str) -> Result<(), TeamError> {
    let dir = session_dir(dirs, session_id)?;
    let mut first = store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
    if dir.is_dir() {
        let _lock = lock_session(&dir)?;
        let mut session =
            store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
        for entry in fs::read_dir(&dir).map_err(|e| TeamError::internal(format!("팀 폴더 읽기: {e}")))? {
            let entry = entry.map_err(|e| TeamError::internal(format!("팀 폴더 읽기: {e}")))?;
            if entry.file_name().to_string_lossy().starts_with("work-") {
                let p = entry.path();
                let ft = entry.file_type().map_err(|e| TeamError::internal(format!("{}: {e}", p.display())))?;
                if ft.is_dir() {
                    let _ = platform::unlock_tree(&p);
                    fs::remove_dir_all(&p).map_err(|e| TeamError::internal(format!("{}: {e}", p.display())))?;
                } else {
                    fs::remove_file(&p).map_err(|e| TeamError::internal(format!("{}: {e}", p.display())))?;
                }
            }
        }
        let base_dir = dir.join("base");
        let work_dir = dir.join("work");
        if base_dir.is_dir() {
            let seq = APPLY_SEQ.fetch_add(1, Ordering::Relaxed);
            let stage = dir.join(format!(".work-reset-{}-{seq}", std::process::id()));
            if let Err(e) = snapshot::copy_tree(&base_dir, &stage) {
                let _ = fs::remove_dir_all(&stage);
                return Err(TeamError::internal(e));
            }
            if let Err(e) = platform::swap_in(&stage, &work_dir) {
                let _ = fs::remove_dir_all(&stage);
                return Err(TeamError::internal(e));
            }
            if stage.symlink_metadata().is_ok() {
                let _ = fs::remove_dir_all(&stage);
            }
        } else if let Ok(ft) = work_dir.symlink_metadata().map(|m| m.file_type()) {
            if ft.is_dir() {
                let _ = platform::unlock_tree(&work_dir);
                fs::remove_dir_all(&work_dir).map_err(|e| TeamError::internal(format!("{}: {e}", work_dir.display())))?;
            } else {
                fs::remove_file(&work_dir).map_err(|e| TeamError::internal(format!("{}: {e}", work_dir.display())))?;
            }
        }
        session.meta.has_unapplied_edits = false;
        session.meta.pending_worktree_apply = false;
        session.meta.pending_conflicts = Vec::new();
        session.meta.last_diff = None;
        session.status = "idle".into();
        store.update_team_session(&session).map_err(TeamError::internal)?;
    } else {
        first.meta.has_unapplied_edits = false;
        first.meta.pending_worktree_apply = false;
        first.meta.pending_conflicts = Vec::new();
        first.meta.last_diff = None;
        first.status = "idle".into();
        store.update_team_session(&first).map_err(TeamError::internal)?;
    }
    store.release_team_file_leases(session_id).map_err(TeamError::internal)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Class, Provider};
    use crate::git::Repo;
    use crate::platform;
    use crate::secrets::Secrets;
    use crate::snapshot;
    use crate::store::Store;
    use crate::team::{TeamErrKind, TeamMode, TeamSessionMeta, TeamSessionRecord};
    use crate::util::{Dirs, TempDir};
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn test_dirs(root: &Path) -> Dirs {
        let d = Dirs { config: root.join("config"), data: root.join("data"), runs: root.join("runs"), deps: root.join("deps") };
        for p in [&d.config, &d.data, &d.runs, &d.deps] {
            fs::create_dir_all(p).unwrap();
        }
        d
    }

    fn init_repo(dir: &Path) -> Repo {
        let git = crate::platform::git_binary();
        let run = |args: &[&str]| {
            let st = Command::new(&git)
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init"]);
        fs::write(dir.join("app.txt"), "v0\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        Repo::open(dir).unwrap()
    }

    fn git_out(repo: &Repo, args: &[&str]) -> String {
        String::from_utf8(repo.run(args, &[], &[]).unwrap()).unwrap().trim().to_string()
    }

    /// 사용자가 지금 변경을 카드로 본 상태로 만든다.
    fn show(dirs: &Dirs, store: &Store, sid: &str, probe_passed: Option<bool>) {
        let mut s = store.load_team_session(sid).unwrap().unwrap();
        let (dir, repo, secrets) = (session_dir(dirs, sid).unwrap(), Repo::open(Path::new(&s.repo)).unwrap(), Secrets::new(&[]).unwrap());
        let d = snapshot::diff(&repo, &dir.join("base"), &dir.join("work"), &s.meta.excluded, &secrets).unwrap();
        let mut card = orchestrator::unchecked_card(&dir.join("base"), &dir.join("work"), &d, "", &secrets);
        card.probe_passed = probe_passed;
        if probe_passed == Some(true) {
            card.probe_summary = "검사 2개 통과".into();
        }
        (s.meta.last_diff, s.meta.has_unapplied_edits) = (Some(card), true);
        store.update_team_session(&s).unwrap();
    }

    /// 검사하지 않은 변경을 보고 나서 적용한다.
    fn apply_seen(dirs: &Dirs, store: &Store, sid: &str, strategy: ApplyStrategy) -> Result<ApplyOutcome, TeamError> {
        show(dirs, store, sid, None);
        apply_session(dirs, store, sid, strategy, Allow { unchecked: true, ..Default::default() })
    }

    /// 사본까지 준비된 채팅 하나.
    fn chat(tmp: &TempDir, sid: &str) -> (Dirs, Store, Repo, PathBuf) {
        let dirs = test_dirs(tmp);
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);
        let store = Store::open(&dirs.data).unwrap();
        let sdir = session_dir(&dirs, sid).unwrap();
        fs::create_dir_all(&sdir).unwrap();
        let head = repo.head().unwrap();
        let (excluded, listing) = snapshot::export_with_listing(&repo, &head, &sdir.join("base"), &Secrets::new(&[]).unwrap()).unwrap();
        snapshot::save_listing(&sdir.join("base-listing.json"), &listing).unwrap();
        snapshot::copy_tree(&sdir.join("base"), &sdir.join("work")).unwrap();
        let sess = TeamSessionRecord {
            id: sid.into(),
            repo: repo.root.to_string_lossy().into_owned(),
            class: Class::Private,
            base_commit: head,
            mode: TeamMode::Build,
            status: "idle".into(),
            moderator: Some(Provider::Claude),
            created: 1,
            updated: 1,
            meta: TeamSessionMeta { agents: vec![Provider::Claude], excluded, ..Default::default() },
        };
        store.create_team_session(&sess).unwrap();
        (dirs, store, repo, sdir.join("work"))
    }

    #[test]
    fn only_what_the_card_showed_is_applied() {
        let tmp = TempDir::new("vd-team-apply-key");
        let sid = "team-key123456";
        let (dirs, store, repo, work) = chat(&tmp, sid);
        fs::write(work.join("good.txt"), "ok\n").unwrap();
        show(&dirs, &store, sid, Some(true));
        // 통과한 카드를 본 뒤 생긴 파일은 아무도 확인하지 않았다.
        fs::write(work.join("bad.txt"), "bad\n").unwrap();
        let all = Allow { failed: true, unchecked: true };
        let err = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, all).unwrap_err();
        assert!(err.kind == TeamErrKind::Conflict && err.msg.contains("화면에 보인 변경과"), "{err:?}");
        let card = store.load_team_session(sid).unwrap().unwrap().meta.last_diff.unwrap();
        assert_eq!((card.files.len(), card.probe_passed), (2, None));
        assert!(!repo.root.join("good.txt").exists());
        // 새 카드는 검사하지 않은 것이라, 그렇게 적용하겠다고 해야 한다.
        assert!(apply_session(&dirs, &store, sid, ApplyStrategy::Branch, Allow::default()).unwrap_err().msg.contains("검사하지 않은"));
        let out = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, all).unwrap();
        assert!(!out.wip && git_out(&repo, &["log", "-1", "--format=%b", &out.commit]).contains("검사: 하지 않음"));

        fs::write(work.join("more.txt"), "ok\n").unwrap();
        show(&dirs, &store, sid, Some(true));
        let out = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, Allow::default()).unwrap();
        assert!(git_out(&repo, &["log", "-1", "--format=%b", &out.commit]).contains("검사: 2개 통과"));
    }

    #[test]
    fn changes_go_into_a_folder_the_user_is_working_in() {
        let tmp = TempDir::new("vd-team-apply-twice");
        let sid = "team-twice12345";
        let (dirs, store, repo, work) = chat(&tmp, sid);
        let disk = |f: &str| fs::read_to_string(repo.root.join(f)).ok();
        let meta = || store.load_team_session(sid).unwrap().unwrap().meta;

        // 사용자가 다른 파일을 고치는 중이어도, 앞서 넣은 변경이 커밋되지 않았어도 이어서 들어간다.
        fs::write(repo.root.join("mine.txt"), "작업 중\n").unwrap();
        fs::write(work.join("app.txt"), "v1\n").unwrap();
        let one = apply_seen(&dirs, &store, sid, ApplyStrategy::WorkingTree).unwrap();
        fs::write(work.join("app.txt"), "v2\n").unwrap();
        fs::write(work.join("new.txt"), "n\n").unwrap();
        let two = apply_seen(&dirs, &store, sid, ApplyStrategy::WorkingTree).unwrap();
        assert_eq!((disk("app.txt").as_deref(), disk("new.txt").as_deref(), disk("mine.txt").as_deref()), (Some("v2\n"), Some("n\n"), Some("작업 중\n")));
        assert_eq!(meta().last_worktree_apply, Some(WorktreeApply { from: one.commit.clone(), to: two.commit.clone(), files: vec!["app.txt".into(), "new.txt".into()] }));

        // 넣은 뒤에 사용자가 고친 파일이 있으면 되돌리지 않는다.
        fs::write(repo.root.join("new.txt"), "내가 고침\n").unwrap();
        let err = undo_worktree_apply(&dirs, &store, sid).unwrap_err();
        assert!(err.msg.ends_with(": new.txt") && disk("app.txt").as_deref() == Some("v2\n"), "{err:?}");
        fs::write(repo.root.join("new.txt"), "n\n").unwrap();
        undo_worktree_apply(&dirs, &store, sid).unwrap();
        assert_eq!((disk("app.txt").as_deref(), disk("new.txt")), (Some("v1\n"), None));
        assert_eq!(meta().worktree_commit, Some(one.commit));
        assert!(undo_worktree_apply(&dirs, &store, sid).unwrap_err().msg.contains("되돌릴 반영이 없습니다"));

        // 되돌린 것은 다시 넣을 수 있고, 사용자가 그 채로 커밋해도 다음 변경이 들어간다.
        assert_eq!(apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, Allow::default()).unwrap().files, ["app.txt", "new.txt"]);
        git_out(&repo, &["add", "."]);
        git_out(&repo, &["-c", "user.name=T", "-c", "user.email=t@x.invalid", "commit", "-qm", "mine"]);
        let mut s = store.load_team_session(sid).unwrap().unwrap();
        let head = newest_base(&repo, &s).expect("채팅의 변경을 담은 커밋으로 옮긴다");
        s.meta.has_unapplied_edits = true;
        assert_eq!(newest_base(&repo, &s), None, "적용하지 않은 변경이 있으면 옮기지 않는다");
        s.meta.has_unapplied_edits = false;
        move_base(&mut s, head.clone());
        assert!(s.meta.last_worktree_apply.is_none(), "이미 커밋한 변경은 되돌리기 대상이 아니다");
        store.update_team_session(&s).unwrap();
        for d in ["base", "work"] {
            let dir = session_dir(&dirs, sid).unwrap().join(d);
            fs::remove_dir_all(&dir).unwrap();
            snapshot::export_with_listing(&repo, &head, &dir, &Secrets::new(&[]).unwrap()).unwrap();
        }
        fs::remove_file(session_dir(&dirs, sid).unwrap().join("base-listing.json")).unwrap();
        fs::write(work.join("app.txt"), "v3\n").unwrap();
        fs::write(work.join("mine.txt"), "함께\n").unwrap();
        apply_seen(&dirs, &store, sid, ApplyStrategy::WorkingTree).unwrap();
        assert_eq!((disk("app.txt").as_deref(), disk("mine.txt").as_deref()), (Some("v3\n"), Some("함께\n")));
    }

    #[test]
    fn apply_stacks_multi_turn_commits_and_guards_dirty_working_tree() {
        let tmp = TempDir::new("vd-team-apply");
        let sid = "team-abcd1234ef56";
        let (dirs, store, repo, work) = chat(&tmp, sid);
        let (repo_dir, sdir, initial_head) = (repo.root.clone(), session_dir(&dirs, sid).unwrap(), repo.head().unwrap());

        // 1. Apply Turn 1 with strategy=Branch -> creates verideck/team-<short>, advances session.base_commit.
        fs::write(work.join("app.txt"), "v1\n").unwrap();
        let out1 = apply_seen(&dirs, &store, sid, ApplyStrategy::Branch).unwrap();
        assert_eq!(out1.branch, "verideck/team-abcd1234");
        assert!(!out1.applied_to_worktree);
        assert!(!out1.wip);
        let rec1 = store.load_team_session(sid).unwrap().unwrap();
        assert_eq!(rec1.base_commit, out1.commit);
        assert_eq!(rec1.meta.applied_commit.as_deref(), Some(out1.commit.as_str()));
        assert_eq!(repo.head().unwrap(), initial_head);

        // 2. Apply Turn 2 with strategy=Branch -> stacks 2nd commit onto same branch (parent == commit1).
        fs::write(work.join("app.txt"), "v2\n").unwrap();
        let out2 = apply_seen(&dirs, &store, sid, ApplyStrategy::Branch).unwrap();
        assert_eq!(out2.branch, out1.branch);
        assert_eq!(git_out(&repo, &["rev-parse", &format!("{}^", out2.commit)]), out1.commit);

        // 3. The user edits the same file, apply Turn 3 with strategy=WorkingTree -> creates backup commit3 on
        //    verideck/team-<short>, returns Err(Conflict naming the file), leaves the user's file untouched.
        fs::write(repo_dir.join("app.txt"), "user-dirty\n").unwrap();
        fs::write(work.join("app.txt"), "v3\n").unwrap();
        let err3 = apply_seen(&dirs, &store, sid, ApplyStrategy::WorkingTree).unwrap_err();
        assert!(err3.kind == TeamErrKind::Conflict && err3.msg.contains("덮어쓰지 않았습니다: app.txt. 변경은 verideck/team-abcd1234"), "{err3:?}");
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "user-dirty\n");
        let rec3 = store.load_team_session(sid).unwrap().unwrap();
        let commit3 = rec3.meta.applied_commit.clone().unwrap();
        assert_ne!(commit3, out2.commit);
        assert_eq!(git_out(&repo, &["rev-parse", &format!("{commit3}^")]), out2.commit);
        assert_eq!(git_out(&repo, &["rev-parse", &format!("refs/heads/{}", out1.branch)]), commit3);

        // 4. Clean working tree, apply Turn 4 with strategy=WorkingTree -> creates commit4 on backup branch,
        //    leaves main HEAD unchanged, working tree has unstaged modified file.
        fs::write(repo_dir.join("app.txt"), "v0\n").unwrap();
        fs::write(work.join("app.txt"), "v4\n").unwrap();
        let out4 = apply_seen(&dirs, &store, sid, ApplyStrategy::WorkingTree).unwrap();
        assert!(out4.applied_to_worktree);
        assert_eq!(git_out(&repo, &["rev-parse", &format!("{}^", out4.commit)]), commit3);
        assert_eq!(repo.head().unwrap(), initial_head);
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "v4\n");
        assert!(git_out(&repo, &["diff", "--cached", "--name-only"]).is_empty());

        // 5a. Blocked diff (symlink violation) always fails apply even with allow_wip=true.
        platform::symlink(Path::new("app.txt"), &work.join("bad_link")).unwrap();
        show(&dirs, &store, sid, None);
        let err_blocked = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, Allow { failed: true, unchecked: true }).unwrap_err();
        assert!(err_blocked.kind == TeamErrKind::Conflict && err_blocked.msg.contains("차단된"), "{err_blocked:?}");
        fs::remove_file(work.join("bad_link")).unwrap();

        // 5b. Probe failure fails when allow_wip=false and succeeds with "[WIP]" commit prefix when allow_wip=true.
        fs::write(work.join("app.txt"), "v5\n").unwrap();
        show(&dirs, &store, sid, Some(false));

        let err_wip = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, Allow { unchecked: true, ..Default::default() }).unwrap_err();
        assert_eq!(err_wip.kind, TeamErrKind::Conflict);

        let out5 = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, Allow { failed: true, ..Default::default() }).unwrap();
        assert!(out5.wip);
        let msg5 = git_out(&repo, &["log", "-1", "--format=%s", &out5.commit]);
        assert!(msg5.starts_with("[WIP] "), "msg={msg5}");

        // Discard resets work tree back to base and removes worker subclones without touching backup branch.
        fs::write(work.join("app.txt"), "discard-me\n").unwrap();
        fs::create_dir_all(sdir.join("work-local")).unwrap();
        fs::write(sdir.join("work-local/tmp.txt"), "tmp\n").unwrap();
        discard_session(&dirs, &store, sid).unwrap();
        assert!(!sdir.join("work-local").exists());
        assert_eq!(fs::read_to_string(work.join("app.txt")).unwrap(), "v5\n");
        assert_eq!(git_out(&repo, &["rev-parse", &format!("refs/heads/{}", out1.branch)]), out5.commit);

        // Unknown session maps to NotFound.
        assert_eq!(apply_session(&dirs, &store, "team-missing", ApplyStrategy::Branch, Allow::default()).unwrap_err().kind, TeamErrKind::NotFound);
        assert_eq!(discard_session(&dirs, &store, "team-missing").unwrap_err().kind, TeamErrKind::NotFound);
    }

    #[test]
    fn apply_working_tree_retry_after_cleaning_dirty_worktree_succeeds_and_releases_team_leases() {
        let tmp = TempDir::new("vd-team-apply-retry");
        let sid = "team-retry123456";
        let (dirs, store, repo, work) = chat(&tmp, sid);
        let (repo_dir, initial_head) = (repo.root.clone(), repo.head().unwrap());
        store.sync_team_file_leases(&repo_dir.to_string_lossy(), sid, &["app.txt".into()]).unwrap();

        // Dirty tree -> backup commit created on verideck/team-*, Conflict returned, pending flag set, lease stays held.
        fs::write(repo_dir.join("app.txt"), "dirty-user\n").unwrap();
        fs::write(work.join("app.txt"), "team-edit\n").unwrap();
        fs::create_dir_all(work.join("문서")).unwrap();
        fs::write(work.join("문서/노트.txt"), "한글 내용\n").unwrap();
        let err = apply_seen(&dirs, &store, sid, ApplyStrategy::WorkingTree).unwrap_err();
        assert_eq!(err.kind, TeamErrKind::Conflict);
        let after_fail = store.load_team_session(sid).unwrap().unwrap();
        assert!(after_fail.meta.pending_worktree_apply);
        let backup_commit = after_fail.meta.applied_commit.clone().unwrap();
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "dirty-user\n");

        // Clean working tree with NO new edits in work -> retry WorkingTree applies backup commit unstaged (with unquoted non-ASCII paths) and releases lease.
        fs::write(repo_dir.join("app.txt"), "v0\n").unwrap();
        let outcome = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, Allow::default()).unwrap();
        assert!(outcome.applied_to_worktree);
        assert_eq!(outcome.commit, backup_commit);
        assert_eq!(outcome.branch, "verideck/team-retry123");
        assert_eq!(outcome.files, vec!["app.txt".to_string(), "문서/노트.txt".to_string()]);
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "team-edit\n");
        assert_eq!(fs::read_to_string(repo_dir.join("문서/노트.txt")).unwrap(), "한글 내용\n");
        assert_eq!(repo.head().unwrap(), initial_head);
        assert!(git_out(&repo, &["diff", "--cached", "--name-only"]).is_empty());

        let after_ok = store.load_team_session(sid).unwrap().unwrap();
        assert!(!after_ok.meta.pending_worktree_apply);

        // Retrying WorkingTree again with no new edits and pending_worktree_apply=false returns Conflict("적용할 변경이 없습니다").
        let err_repeat = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, Allow::default()).unwrap_err();
        assert_eq!(err_repeat.kind, TeamErrKind::Conflict);
        assert_eq!(err_repeat.msg, "적용할 변경이 없습니다");

        // A branch-only apply can be brought into the folder later.
        fs::write(work.join("app.txt"), "branch-only\n").unwrap();
        let branch_out = apply_seen(&dirs, &store, sid, ApplyStrategy::Branch).unwrap();
        assert!(!branch_out.applied_to_worktree);
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "team-edit\n");
        let later = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, Allow::default()).unwrap();
        assert_eq!((later.commit, later.files), (branch_out.commit, vec!["app.txt".to_string()]));
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "branch-only\n");

        let lease_count: i64 = store.conn().query_row("SELECT COUNT(*) FROM team_file_lease WHERE session_id = ?1", [sid], |r| r.get(0)).unwrap();
        assert_eq!(lease_count, 0);
    }
}
