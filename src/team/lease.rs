//! 워커별 CoW 서브클론 생성과 비중첩 병합·충돌 감지.
use crate::config::Provider;
use crate::git::Repo;
use crate::platform;
use crate::secrets::Secrets;
use crate::snapshot::{self, Change, Excluded};
use crate::util::{fold, sha256, Ctx, Res};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static MERGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 병렬 워커 서브클론을 공유 작업 트리에 병합한 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// `shared_work`에 병합된 파일 경로(정렬·중복 제거).
    pub merged_files: Vec<String>,
    /// 파일별 최초 변경 소유자(`path -> provider`).
    pub owners: BTreeMap<String, Provider>,
    /// 소유권이 겹쳐 덮어쓰지 않은 `(후속 워커, 충돌 경로 목록)` — 순차 리플레이 대상.
    pub conflicts: Vec<(Provider, Vec<String>)>,
    /// 비밀·심볼릭 링크·제외 경로 등으로 차단된 항목.
    pub blocked: Vec<String>,
    /// diff 과정에서 발생한 안내 메시지.
    pub notes: Vec<String>,
}

/// 공유 작업 트리에서 워커 전용 CoW 서브클론을 만든다.
pub fn create_worker_subclone(shared_work: &Path, worker_dir: &Path) -> Res<()> {
    snapshot::copy_tree(shared_work, worker_dir)
}

fn paths_overlap(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

fn write_stage_file(root: &Path, rel: &str, data: &[u8], mode: &str) -> Res<()> {
    snapshot::real_parents(root, rel)?;
    let p = root.join(rel);
    OpenOptions::new().write(true).create_new(true).open(&p).and_then(|mut f| f.write_all(data)).ctx(p.display())?;
    let bits = if mode == "100755" { 0o755 } else { 0o644 };
    platform::set_mode(&p, bits).ctx(p.display())
}

fn apply_worker_changes_to_stage(shared_work: &Path, stage: &Path, to_apply: &[(PathBuf, Change)]) -> Res<()> {
    snapshot::copy_tree(shared_work, stage)?;
    for (_, c) in to_apply.iter().filter(|(_, c)| c.mode.is_none()) {
        let target = stage.join(&c.path);
        fs::remove_file(&target).ctx(&c.path)?;
        let mut d = target;
        while d.pop() && d != stage && fs::remove_dir(&d).is_ok() {}
    }
    for (worker_dir, c) in to_apply {
        if let Some(m) = &c.mode {
            let data = fs::read(worker_dir.join(&c.path)).ctx(&c.path)?;
            if c.sha256.as_deref() != Some(&sha256(&data)) {
                return Err(format!("병합 중 파일이 바뀌었습니다: {}", c.path));
            }
            if c.kind == snapshot::Kind::Modified {
                fs::remove_file(stage.join(&c.path)).ctx(&c.path)?;
            }
            write_stage_file(stage, &c.path, &data, m)?;
        }
    }
    Ok(())
}

/// 각 워커 서브클론을 초기 `shared_work`와 비교해 비중첩 변경만 원자적으로 병합하고, 겹친 경로는 최초 소유자 내용을 보존한 채 충돌 목록으로 돌려준다.
pub fn merge_worker_subclones(base: &Path, shared_work: &Path, worker_trees: &[(Provider, PathBuf)], excluded: &[Excluded], repo: &Repo, secrets: &Secrets) -> Res<MergeOutcome> {
    // 1단계: `shared_work`를 고치기 전에 모든 워커의 diff를 먼저 수집해야 선행 워커 변경이 후속 워커의 삭제로 오인되지 않는다.
    let mut diffs = Vec::with_capacity(worker_trees.len());
    for (provider, worker_dir) in worker_trees {
        let d = snapshot::diff(repo, shared_work, worker_dir, excluded, secrets)?;
        diffs.push((*provider, worker_dir, d));
    }

    let mut claimed: HashMap<String, usize> = HashMap::new();
    let mut owners: BTreeMap<String, Provider> = BTreeMap::new();
    let mut to_apply: Vec<(PathBuf, Change)> = Vec::new();
    let mut conflicts: Vec<(Provider, Vec<String>)> = Vec::new();
    let mut blocked: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    for (worker_idx, (provider, worker_dir, d)) in diffs.into_iter().enumerate() {
        notes.extend(d.notes);
        if !d.blocked.is_empty() {
            blocked.extend(d.blocked);
            continue;
        }
        let mut worker_conflicts = Vec::new();
        for c in d.changes {
            let folded = fold(&c.path);
            if claimed.iter().any(|(existing, owner_idx)| *owner_idx != worker_idx && paths_overlap(existing, &folded)) {
                worker_conflicts.push(c.path);
            } else {
                claimed.insert(folded, worker_idx);
                owners.insert(c.path.clone(), provider);
                to_apply.push((worker_dir.clone(), c));
            }
        }
        if !worker_conflicts.is_empty() {
            worker_conflicts.sort();
            worker_conflicts.dedup();
            conflicts.push((provider, worker_conflicts));
        }
    }

    if to_apply.is_empty() {
        return Ok(MergeOutcome { merged_files: Vec::new(), owners, conflicts, blocked, notes });
    }

    let parent = shared_work.parent().ok_or_else(|| format!("공유 작업 폴더의 상위 경로를 찾을 수 없습니다: {}", shared_work.display()))?;
    let seq = MERGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage = parent.join(format!(".merge-stage-{}-{seq}", std::process::id()));
    let apply_res = apply_worker_changes_to_stage(shared_work, &stage, &to_apply);
    if let Err(e) = apply_res {
        let _ = fs::remove_dir_all(&stage);
        return Err(e);
    }

    if base.is_dir() {
        let final_diff = match snapshot::diff(repo, base, &stage, excluded, secrets) {
            Ok(d) => d,
            Err(e) => {
                let _ = fs::remove_dir_all(&stage);
                return Err(e);
            }
        };
        if !final_diff.blocked.is_empty() {
            let _ = fs::remove_dir_all(&stage);
            blocked.extend(final_diff.blocked);
            return Ok(MergeOutcome { merged_files: Vec::new(), owners: BTreeMap::new(), conflicts, blocked, notes });
        }
    }

    if let Err(e) = platform::swap_in(&stage, shared_work) {
        let _ = fs::remove_dir_all(&stage);
        return Err(e);
    }
    let _ = fs::remove_dir_all(&stage);

    let mut merged_files: Vec<String> = owners.keys().cloned().collect();
    merged_files.sort();
    merged_files.dedup();
    Ok(MergeOutcome { merged_files, owners, conflicts, blocked, notes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Provider;
    use crate::git::Repo;
    use crate::secrets::Secrets;
    use crate::snapshot;
    use crate::util::TempDir;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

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
        fs::write(dir.join("shared.txt"), "initial\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        Repo::open(dir).unwrap()
    }

    #[test]
    fn merge_worker_subclones_merges_disjoint_files_and_flags_overlapping_file_without_overwrite() {
        let tmp = TempDir::new("vd-team-lease");
        let repo_dir = tmp.join("repo");
        let base_dir = tmp.join("base");
        let shared_work = tmp.join("work");
        let work_a = tmp.join("work-claude");
        let work_b = tmp.join("work-local");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);
        let head = repo.head().unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        let excluded = snapshot::export(&repo, &head, &base_dir, &secrets).unwrap();
        create_worker_subclone(&base_dir, &shared_work).unwrap();
        create_worker_subclone(&shared_work, &work_a).unwrap();
        create_worker_subclone(&shared_work, &work_b).unwrap();

        fs::write(work_a.join("a.txt"), "from A\n").unwrap();
        fs::write(work_a.join("shared.txt"), "from A\n").unwrap();
        fs::write(work_b.join("b.txt"), "from B\n").unwrap();
        fs::write(work_b.join("shared.txt"), "from B\n").unwrap();

        let outcome = merge_worker_subclones(&base_dir, &shared_work, &[(Provider::Claude, work_a), (Provider::Local, work_b)], &excluded, &repo, &secrets).unwrap();

        assert_eq!(fs::read_to_string(shared_work.join("a.txt")).unwrap(), "from A\n");
        assert_eq!(fs::read_to_string(shared_work.join("b.txt")).unwrap(), "from B\n");
        assert_eq!(fs::read_to_string(shared_work.join("shared.txt")).unwrap(), "from A\n");
        assert_eq!(outcome.conflicts, vec![(Provider::Local, vec!["shared.txt".to_string()])]);
        assert!(outcome.blocked.is_empty());
        assert_eq!(outcome.owners.get("a.txt"), Some(&Provider::Claude));
        assert_eq!(outcome.owners.get("shared.txt"), Some(&Provider::Claude));
        assert_eq!(outcome.owners.get("b.txt"), Some(&Provider::Local));
    }

    #[test]
    fn merge_worker_subclones_skips_blocked_worker_and_preserves_clean_edits() {
        let tmp = TempDir::new("vd-team-lease-block");
        let repo_dir = tmp.join("repo");
        let base_dir = tmp.join("base");
        let shared_work = tmp.join("work");
        let work_a = tmp.join("work-claude");
        let work_b = tmp.join("work-local");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);
        let head = repo.head().unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        let excluded = snapshot::export(&repo, &head, &base_dir, &secrets).unwrap();
        create_worker_subclone(&base_dir, &shared_work).unwrap();
        create_worker_subclone(&shared_work, &work_a).unwrap();
        create_worker_subclone(&shared_work, &work_b).unwrap();

        fs::write(work_a.join("good.txt"), "clean\n").unwrap();
        platform::symlink(Path::new("shared.txt"), &work_a.join("link")).unwrap();
        fs::write(work_b.join("ok.txt"), "from B\n").unwrap();

        let outcome = merge_worker_subclones(&base_dir, &shared_work, &[(Provider::Claude, work_a), (Provider::Local, work_b)], &excluded, &repo, &secrets).unwrap();

        assert!(!outcome.blocked.is_empty());
        assert!(!shared_work.join("good.txt").exists());
        assert!(!shared_work.join("link").exists());
        assert_eq!(fs::read_to_string(shared_work.join("ok.txt")).unwrap(), "from B\n");
        assert_eq!(outcome.merged_files, vec!["ok.txt".to_string()]);
    }

    #[test]
    fn merge_worker_subclones_allows_same_worker_file_to_dir_replacement() {
        let tmp = TempDir::new("vd-team-lease-replace");
        let repo_dir = tmp.join("repo");
        let base_dir = tmp.join("base");
        let shared_work = tmp.join("work");
        let work_a = tmp.join("work-claude");
        fs::create_dir_all(&repo_dir).unwrap();
        let _ = init_repo(&repo_dir);
        fs::write(repo_dir.join("foo"), "old file\n").unwrap();
        let git = crate::platform::git_binary();
        for args in [&["add", "foo"][..], &["commit", "-m", "add foo"][..]] {
            let st = Command::new(&git)
                .current_dir(&repo_dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        }
        let repo = Repo::open(&repo_dir).unwrap();
        let head = repo.head().unwrap();
        let secrets = Secrets::new(&[]).unwrap();
        let excluded = snapshot::export(&repo, &head, &base_dir, &secrets).unwrap();
        create_worker_subclone(&base_dir, &shared_work).unwrap();
        create_worker_subclone(&shared_work, &work_a).unwrap();

        fs::remove_file(work_a.join("foo")).unwrap();
        fs::create_dir(work_a.join("foo")).unwrap();
        fs::write(work_a.join("foo/bar"), "now a dir\n").unwrap();

        let outcome = merge_worker_subclones(&base_dir, &shared_work, &[(Provider::Claude, work_a)], &excluded, &repo, &secrets).unwrap();

        assert!(outcome.conflicts.is_empty(), "unexpected conflicts: {:?}", outcome.conflicts);
        assert!(outcome.blocked.is_empty(), "unexpected blocked: {:?}", outcome.blocked);
        assert!(!shared_work.join("foo").is_file());
        assert_eq!(fs::read_to_string(shared_work.join("foo/bar")).unwrap(), "now a dir\n");
        assert_eq!(outcome.merged_files, vec!["foo".to_string(), "foo/bar".to_string()]);
        assert_eq!(outcome.owners.get("foo"), Some(&Provider::Claude));
        assert_eq!(outcome.owners.get("foo/bar"), Some(&Provider::Claude));
    }
}
