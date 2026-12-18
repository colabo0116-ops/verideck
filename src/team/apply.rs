//! 팀 세션 변경 검증, 멀티턴 Git 스태킹 커밋, 비스테이징 작업 트리 적용 및 폐기.
use crate::git::Repo;
use crate::platform;
use crate::secrets::Secrets;
use crate::snapshot::{self, Excluded};
use crate::store::Store;
use crate::team::TeamError;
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

fn is_ancestor(repo: &Repo, ancestor: &str, descendant: &str) -> Result<bool, TeamError> {
    match repo.raw(&["merge-base", "--is-ancestor", ancestor, descendant], &[], &[]).map_err(TeamError::internal)? {
        (Some(0), ..) => Ok(true),
        (Some(1), ..) => Ok(false),
        (_, _, e) => Err(TeamError::internal(format!("git merge-base: {}", e.trim()))),
    }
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

/// 팀 세션의 검증된 변경을 `verideck/team-<short>` 브랜치에 스태킹 커밋하고, `WorkingTree` 전략이면 작업 트리가 깨끗할 때만 비스테이징 패치로 적용한다.
pub fn apply_session(dirs: &Dirs, store: &Store, session_id: &str, strategy: ApplyStrategy, allow_wip: bool) -> Result<ApplyOutcome, TeamError> {
    let dir = session_dir(dirs, session_id)?;
    let _first = store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
    if !dir.is_dir() {
        return Err(TeamError::conflict(format!("팀 작업 폴더가 없습니다: {}", dir.display())));
    }
    let _lock = lock_session(&dir)?;
    let mut session = store.load_team_session(session_id).map_err(TeamError::internal)?.ok_or_else(|| TeamError::not_found(format!("팀 세션을 찾을 수 없습니다: {session_id}")))?;
    let base_dir = dir.join("base");
    let work_dir = dir.join("work");
    if !base_dir.is_dir() || !work_dir.is_dir() {
        return Err(TeamError::conflict("팀 작업 폴더가 준비되지 않았습니다"));
    }

    let repo = Repo::open(Path::new(&session.repo)).map_err(TeamError::conflict)?;
    if repo.root != Path::new(&session.repo) {
        return Err(TeamError::conflict("저장소의 위치가 바뀌었습니다"));
    }
    let secrets = Secrets::new(&session.meta.secret_globs).map_err(TeamError::conflict)?;

    let d = snapshot::diff(&repo, &base_dir, &work_dir, &session.meta.excluded, &secrets).map_err(TeamError::internal)?;
    if !d.blocked.is_empty() {
        return Err(TeamError::conflict(format!("차단된 변경이 있어 적용할 수 없습니다: {}", d.blocked.join("; "))));
    }
    if d.changes.is_empty() {
        if strategy == ApplyStrategy::WorkingTree
            && session.meta.pending_worktree_apply
            && let (Some(branch), Some(commit)) = (session.meta.applied_branch.clone(), session.meta.applied_commit.clone())
        {
            if !repo.is_clean_worktree().map_err(TeamError::internal)? {
                let short = &commit[..commit.len().min(8)];
                return Err(TeamError::conflict(format!("작업 트리가 깨끗하지 않아 백업 브랜치({branch}, {short})에만 저장했습니다. 변경을 정리한 뒤 다시 적용하세요")));
            }
            let head = repo.head().map_err(TeamError::conflict)?;
            let patch_base = if is_ancestor(&repo, &head, &commit)? {
                head
            } else {
                repo.run(&["rev-parse", "--verify", &format!("{commit}^")], &[], &[]).map(|b| String::from_utf8_lossy(&b).trim().to_string()).unwrap_or(head)
            };
            let patch = repo.diff_commits(&patch_base, &commit).map_err(TeamError::internal)?;
            let files = repo
                .run(&["-c", "core.quotepath=false", "diff", "--name-only", "-z", "--no-ext-diff", "--no-textconv", "--no-color", &patch_base, &commit], &[], &[])
                .map(|b| b.split(|&byte| byte == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect::<Vec<_>>())
                .map_err(TeamError::internal)?;
            repo.apply_patch_unstaged(&patch).map_err(TeamError::conflict)?;
            session.meta.pending_worktree_apply = false;
            store.update_team_session(&session).map_err(TeamError::internal)?;
            store.release_team_file_leases(session_id).map_err(TeamError::internal)?;
            let wip = repo.run(&["log", "-1", "--format=%s", &commit], &[], &[]).is_ok_and(|b| String::from_utf8_lossy(&b).starts_with("[WIP] "));
            record_applied_lesson(store, &session, &branch, &commit, wip, &files, true, &secrets);
            return Ok(ApplyOutcome { branch, commit, strategy, wip, files, applied_to_worktree: true });
        }
        return Err(TeamError::conflict("적용할 변경이 없습니다"));
    }

    let probe_failed = session.meta.last_diff.as_ref().and_then(|ld| ld.probe_passed) == Some(false);
    if probe_failed && !allow_wip {
        return Err(TeamError::conflict("검증을 통과하지 못했습니다. [WIP]로 커밋하려면 allow_wip=true로 다시 시도하세요"));
    }
    let wip = probe_failed;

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
    let expected_old_tip = session.meta.applied_commit.clone();
    let parent = expected_old_tip.as_deref().unwrap_or(&session.base_commit).to_string();

    let index = dir.join("index");
    for f in [index.clone(), dir.join("index.lock")] {
        if f.exists() {
            fs::remove_file(&f).map_err(|e| TeamError::internal(format!("이전 색인 정리: {e}")))?;
        }
    }
    let msg = format!(
        "{}VeriDeck 팀 세션: {}\n\n변경 파일 ({}):\n{}\n",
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

    match strategy {
        ApplyStrategy::Branch => {
            session.meta.pending_worktree_apply = false;
            store.update_team_session(&session).map_err(TeamError::internal)?;
            store.release_team_file_leases(session_id).map_err(TeamError::internal)?;
            record_applied_lesson(store, &session, &branch, &commit, wip, &file_paths, false, &secrets);
            Ok(ApplyOutcome { branch, commit, strategy, wip, files: file_paths, applied_to_worktree: false })
        }
        ApplyStrategy::WorkingTree => {
            session.meta.pending_worktree_apply = true;
            store.update_team_session(&session).map_err(TeamError::internal)?;
            if !repo.is_clean_worktree().map_err(TeamError::internal)? {
                let short = &commit[..commit.len().min(8)];
                return Err(TeamError::conflict(format!("작업 트리가 깨끗하지 않아 백업 브랜치({branch}, {short})에만 저장했습니다. 변경을 정리한 뒤 다시 적용하세요")));
            }
            // HEAD가 아직 세션 커밋의 조상이면 누적 패치(HEAD..commit)를 적용해 같은 파일을 여러 턴 고쳐도 깨끗하게 맞춘다.
            let head = repo.head().map_err(TeamError::conflict)?;
            let patch_base = if is_ancestor(&repo, &head, &commit)? { head } else { parent };
            let patch = repo.diff_commits(&patch_base, &commit).map_err(TeamError::internal)?;
            repo.apply_patch_unstaged(&patch).map_err(TeamError::conflict)?;
            session.meta.pending_worktree_apply = false;
            store.update_team_session(&session).map_err(TeamError::internal)?;
            store.release_team_file_leases(session_id).map_err(TeamError::internal)?;
            record_applied_lesson(store, &session, &branch, &commit, wip, &file_paths, true, &secrets);
            Ok(ApplyOutcome { branch, commit, strategy, wip, files: file_paths, applied_to_worktree: true })
        }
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
        session.meta.last_diff = None;
        session.status = "idle".into();
        store.update_team_session(&session).map_err(TeamError::internal)?;
    } else {
        first.meta.has_unapplied_edits = false;
        first.meta.pending_worktree_apply = false;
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
    use crate::team::{DiffCard, TeamErrKind, TeamMode, TeamSessionMeta, TeamSessionRecord};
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

    #[test]
    fn apply_stacks_multi_turn_commits_and_guards_dirty_working_tree() {
        let tmp = TempDir::new("vd-team-apply");
        let dirs = test_dirs(&tmp);
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);
        let initial_head = repo.head().unwrap();
        let store = Store::open(&dirs.data).unwrap();
        let secrets = Secrets::new(&[]).unwrap();

        let sid = "team-abcd1234ef56";
        let sdir = session_dir(&dirs, sid).unwrap();
        fs::create_dir_all(&sdir).unwrap();
        let base = sdir.join("base");
        let work = sdir.join("work");
        let (excluded, listing) = snapshot::export_with_listing(&repo, &initial_head, &base, &secrets).unwrap();
        snapshot::save_listing(&sdir.join("base-listing.json"), &listing).unwrap();
        snapshot::copy_tree(&base, &work).unwrap();

        let sess = TeamSessionRecord {
            id: sid.into(),
            repo: repo.root.to_string_lossy().into_owned(),
            class: Class::Private,
            base_commit: initial_head.clone(),
            mode: TeamMode::Build,
            status: "idle".into(),
            moderator: Some(Provider::Claude),
            created: 1,
            updated: 1,
            meta: TeamSessionMeta {
                agents: vec![Provider::Claude],
                secret_globs: vec![],
                applied_branch: None,
                applied_commit: None,
                last_diff: None,
                has_unapplied_edits: true,
                pending_worktree_apply: false,
                excluded,
            },
        };
        store.create_team_session(&sess).unwrap();

        // 1. Apply Turn 1 with strategy=Branch -> creates verideck/team-<short>, advances session.base_commit.
        fs::write(work.join("app.txt"), "v1\n").unwrap();
        let out1 = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, false).unwrap();
        assert_eq!(out1.branch, "verideck/team-abcd1234");
        assert!(!out1.applied_to_worktree);
        assert!(!out1.wip);
        let rec1 = store.load_team_session(sid).unwrap().unwrap();
        assert_eq!(rec1.base_commit, out1.commit);
        assert_eq!(rec1.meta.applied_commit.as_deref(), Some(out1.commit.as_str()));
        assert_eq!(repo.head().unwrap(), initial_head);

        // 2. Apply Turn 2 with strategy=Branch -> stacks 2nd commit onto same branch (parent == commit1).
        fs::write(work.join("app.txt"), "v2\n").unwrap();
        let out2 = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, false).unwrap();
        assert_eq!(out2.branch, out1.branch);
        assert_eq!(git_out(&repo, &["rev-parse", &format!("{}^", out2.commit)]), out1.commit);

        // 3. Dirty the working tree, apply Turn 3 with strategy=WorkingTree -> creates backup commit3 on
        //    verideck/team-<short>, returns Err(Conflict dirty worktree), leaves dirty file untouched.
        fs::write(repo_dir.join("app.txt"), "user-dirty\n").unwrap();
        fs::write(work.join("app.txt"), "v3\n").unwrap();
        let err3 = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, false).unwrap_err();
        assert_eq!(err3.kind, TeamErrKind::Conflict);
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
        let out4 = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, false).unwrap();
        assert!(out4.applied_to_worktree);
        assert_eq!(git_out(&repo, &["rev-parse", &format!("{}^", out4.commit)]), commit3);
        assert_eq!(repo.head().unwrap(), initial_head);
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "v4\n");
        assert!(git_out(&repo, &["diff", "--cached", "--name-only"]).is_empty());

        // 5a. Blocked diff (symlink violation) always fails apply even with allow_wip=true.
        platform::symlink(Path::new("app.txt"), &work.join("bad_link")).unwrap();
        let err_blocked = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, true).unwrap_err();
        assert_eq!(err_blocked.kind, TeamErrKind::Conflict);
        fs::remove_file(work.join("bad_link")).unwrap();

        // 5b. Probe failure fails when allow_wip=false and succeeds with "[WIP]" commit prefix when allow_wip=true.
        fs::write(work.join("app.txt"), "v5\n").unwrap();
        let mut rec_wip = store.load_team_session(sid).unwrap().unwrap();
        rec_wip.meta.last_diff = Some(DiffCard { probe_passed: Some(false), probe_summary: "test failed".into(), ..Default::default() });
        store.update_team_session(&rec_wip).unwrap();

        let err_wip = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, false).unwrap_err();
        assert_eq!(err_wip.kind, TeamErrKind::Conflict);

        let out5 = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, true).unwrap();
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
        assert_eq!(apply_session(&dirs, &store, "team-missing", ApplyStrategy::Branch, false).unwrap_err().kind, TeamErrKind::NotFound);
        assert_eq!(discard_session(&dirs, &store, "team-missing").unwrap_err().kind, TeamErrKind::NotFound);
    }

    #[test]
    fn apply_working_tree_retry_after_cleaning_dirty_worktree_succeeds_and_releases_team_leases() {
        let tmp = TempDir::new("vd-team-apply-retry");
        let dirs = test_dirs(&tmp);
        let repo_dir = tmp.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);
        let initial_head = repo.head().unwrap();
        let store = Store::open(&dirs.data).unwrap();
        let secrets = Secrets::new(&[]).unwrap();

        let sid = "team-retry123456";
        let sdir = session_dir(&dirs, sid).unwrap();
        fs::create_dir_all(&sdir).unwrap();
        let base = sdir.join("base");
        let work = sdir.join("work");
        let (excluded, listing) = snapshot::export_with_listing(&repo, &initial_head, &base, &secrets).unwrap();
        snapshot::save_listing(&sdir.join("base-listing.json"), &listing).unwrap();
        snapshot::copy_tree(&base, &work).unwrap();

        let sess = TeamSessionRecord {
            id: sid.into(),
            repo: repo.root.to_string_lossy().into_owned(),
            class: Class::Private,
            base_commit: initial_head.clone(),
            mode: TeamMode::Build,
            status: "idle".into(),
            moderator: Some(Provider::Local),
            created: 1,
            updated: 1,
            meta: TeamSessionMeta { agents: vec![Provider::Local], has_unapplied_edits: true, excluded, ..Default::default() },
        };
        store.create_team_session(&sess).unwrap();
        store.sync_team_file_leases(&sess.repo, sid, &["app.txt".into()]).unwrap();

        // Dirty tree -> backup commit created on verideck/team-*, Conflict returned, pending flag set, lease stays held.
        fs::write(repo_dir.join("app.txt"), "dirty-user\n").unwrap();
        fs::write(work.join("app.txt"), "team-edit\n").unwrap();
        fs::create_dir_all(work.join("문서")).unwrap();
        fs::write(work.join("문서/노트.txt"), "한글 내용\n").unwrap();
        let err = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, false).unwrap_err();
        assert_eq!(err.kind, TeamErrKind::Conflict);
        let after_fail = store.load_team_session(sid).unwrap().unwrap();
        assert!(after_fail.meta.pending_worktree_apply);
        let backup_commit = after_fail.meta.applied_commit.clone().unwrap();
        assert_eq!(fs::read_to_string(repo_dir.join("app.txt")).unwrap(), "dirty-user\n");

        // Clean working tree with NO new edits in work -> retry WorkingTree applies backup commit unstaged (with unquoted non-ASCII paths) and releases lease.
        fs::write(repo_dir.join("app.txt"), "v0\n").unwrap();
        let outcome = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, false).unwrap();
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
        let err_repeat = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, false).unwrap_err();
        assert_eq!(err_repeat.kind, TeamErrKind::Conflict);
        assert_eq!(err_repeat.msg, "적용할 변경이 없습니다");

        // Calling WorkingTree after a clean Branch apply with no pending worktree apply also returns Conflict("적용할 변경이 없습니다").
        fs::write(work.join("app.txt"), "branch-only\n").unwrap();
        let branch_out = apply_session(&dirs, &store, sid, ApplyStrategy::Branch, false).unwrap();
        assert!(!branch_out.applied_to_worktree);
        let after_branch = store.load_team_session(sid).unwrap().unwrap();
        assert!(!after_branch.meta.pending_worktree_apply);
        let err_after_branch = apply_session(&dirs, &store, sid, ApplyStrategy::WorkingTree, false).unwrap_err();
        assert_eq!(err_after_branch.kind, TeamErrKind::Conflict);
        assert_eq!(err_after_branch.msg, "적용할 변경이 없습니다");

        let lease_count: i64 = store.conn().query_row("SELECT COUNT(*) FROM team_file_lease WHERE session_id = ?1", [sid], |r| r.get(0)).unwrap();
        assert_eq!(lease_count, 0);
    }
}
