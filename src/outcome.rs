//! 승인한 결과가 저장소의 기본 브랜치(main 등)에 들어갔는지 살펴, 들어갈 때 사용자가 고친 내용을 남긴다.
//! 다음 작업의 품질을 높이는 데 쓸 근거다. 원본 저장소는 읽기만 한다.
use crate::config::{Class, Config};
use crate::git::Repo;
use crate::secrets::Secrets;
use crate::settings;
use crate::store::Store;
use crate::task::{Edit, Outcome, Record, Status};
use crate::util::{printable, Dirs, Res};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 한 번에 살펴볼 작업 수와, 반영을 기다리는 기간.
const MAX_TASKS: usize = 20;
const WAIT: Duration = Duration::from_secs(180 * 24 * 60 * 60);
/// 남길 수정 내용의 크기. 파일 수가 많으면 앞의 것만 남긴다.
const MAX_PATCH: usize = 20_000;
const MAX_PATCH_FILES: usize = 50;
/// 첫 부모를 따라 거슬러 볼 커밋 수.
const MAX_HISTORY: usize = 20_000;
/// 결과가 들어갔다고 볼 브랜치. 검토용 브랜치에서 갈라 만든 작업용 브랜치는 세지 않는다.
const BASE_BRANCHES: &[&str] = &["main", "master", "trunk", "develop"];

const MAX_SEEN: usize = 256;

/// 저장소·데이터 폴더마다 지난번에 본 브랜치 끝. 바뀌지 않았으면 다시 살펴보지 않는다(보드처럼 계속 도는 경우).
static SEEN: Mutex<Option<HashMap<(PathBuf, String), String>>> = Mutex::new(None);

pub fn forget_seen(data: &Path, repo: &Path) {
    let key = (data.to_path_buf(), repo.to_string_lossy().into_owned());
    if let Ok(mut s) = SEEN.lock()
        && let Some(m) = s.as_mut()
    {
        m.remove(&key);
    }
}

/// 반영되기를 기다리는 작업을 살펴 기록한다. `only`가 있으면 그 작업만 본다. 실패해도 다른 일을 막지 않는다.
pub fn follow(dirs: &Dirs, only: Option<&str>) {
    let _ = follow_warn(dirs, only);
}

/// 반영되기를 기다리는 작업을 살펴보고, 오류가 나면 가린 한 줄 경고를 돌려준다.
pub fn follow_warn(dirs: &Dirs, only: Option<&str>) -> Option<String> {
    try_follow(dirs, only).err().map(|e| {
        let safe = Secrets::new(&[]).map_or(e.clone(), |s| s.redact(&e));
        crate::util::one_line(&crate::util::tail(&safe, 200))
    })
}

fn try_follow(dirs: &Dirs, only: Option<&str>) -> Res<()> {
    let store = Store::open(&dirs.data)?;
    let cfg = Config::load(&dirs.config)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let mut by_repo: BTreeMap<String, Vec<Record>> = BTreeMap::new();
    for (_, r) in store
        .list()?
        .into_iter()
        .filter(|(at, r)| only.is_none_or(|id| r.id == id) && r.status == Status::Done && r.commit.is_some() && r.outcome.is_none() && now - at < WAIT.as_millis() as i64)
        .take(MAX_TASKS)
    {
        by_repo.entry(r.repo.clone()).or_default().push(r);
    }
    for (path, recs) in by_repo {
        let Ok(repo) = Repo::open(Path::new(&path)) else { continue };
        if repo.root != Path::new(&path) {
            continue;
        }
        let Ok(bases) = base_branches(&repo) else { continue };
        let sig = format!("{bases:?}{:?}", recs.iter().map(|r| &r.id).collect::<Vec<_>>());
        let seen_key = (dirs.data.clone(), path.clone());
        if only.is_none() && SEEN.lock().ok().and_then(|s| s.as_ref().and_then(|m| m.get(&seen_key).cloned())).as_deref() == Some(sig.as_str()) {
            continue;
        }
        for rec in &recs {
            if let Ok(Some(o)) = observe(&cfg, &repo, &bases, rec) {
                // 지운 작업이면 저장하지 못한다. 그대로 둔다.
                if let Ok(Some(mut now)) = store.load(&rec.id)
                    && now.outcome.is_none()
                {
                    if o.edited > 0 {
                        let secrets = Secrets::new(&cfg.project(&repo.root).map(|p| p.secret_globs.clone()).unwrap_or_default())
                            .unwrap_or_else(|_| Secrets::new(&[]).expect("empty secrets"));
                        let is_secret = secret(&cfg, &repo, &rec.base, &secrets) || o.patch.is_none();
                        let summary = format!("{} 브랜치에 합치며 제출 {}줄 중 {}줄 수정됨", o.branch, o.submitted, o.edited);
                        let _ = crate::memory::record_lesson(&store, &now.repo, &now.id, is_secret, "outcome", &now.title, &summary, &secrets);
                    }
                    now.outcome = Some(o);
                    let _ = store.note(&now);
                }
            }
        }
        if let Ok(mut s) = SEEN.lock() {
            let m = s.get_or_insert_with(HashMap::new);
            if m.len() >= MAX_SEEN && !m.contains_key(&seen_key) {
                m.clear();
            }
            m.insert(seen_key, sig);
        }
    }
    Ok(())
}

/// 있는 기본 브랜치와 그 끝. 지금 브랜치가 기본 브랜치면 먼저 둔다.
fn base_branches(repo: &Repo) -> Res<Vec<(String, String)>> {
    let mut names: Vec<String> = BASE_BRANCHES.iter().map(|s| s.to_string()).collect();
    if let (Some(0), out, _) = repo.raw(&["config", "--get", "init.defaultBranch"], &[], &[])? {
        names.push(String::from_utf8_lossy(&out).trim().into());
    }
    if let (Some(0), out, _) = repo.raw(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"], &[], &[])? {
        names.extend(String::from_utf8_lossy(&out).trim().strip_prefix("refs/remotes/origin/").map(String::from));
    }
    let here = String::from_utf8_lossy(&repo.raw(&["symbolic-ref", "-q", "HEAD"], &[], &[])?.1).trim().to_string();
    let mut v = Vec::new();
    for n in names {
        let r = format!("refs/heads/{n}");
        if n.is_empty() || n.starts_with("verideck/") || v.iter().any(|(x, _)| *x == r) {
            continue;
        }
        if let Some(c) = commit_of(repo, &r)? {
            v.push((r, c));
        }
    }
    v.sort_by_key(|(r, _)| *r != here);
    Ok(v)
}

/// 승인한 커밋이 기본 브랜치에 들어갔으면, 들어간 모습과 사람이 손대지 않았을 모습을 비교한다.
fn observe(cfg: &Config, repo: &Repo, bases: &[(String, String)], rec: &Record) -> Res<Option<Outcome>> {
    let Some(submitted) = &rec.commit else { return Ok(None) };
    let mut branch = None;
    for (name, tip) in bases {
        if tip != submitted && ancestor(repo, submitted, tip)? {
            branch = Some(name.clone());
            break;
        }
    }
    let Some(branch) = branch else { return Ok(None) };
    let Some(m) = merge_point(repo, submitted, &branch)? else { return Ok(None) };
    let parents = text(repo.run(&["rev-list", "--parents", "-n", "1", &m, "--"], &[], &[])?);
    let parents: Vec<&str> = parents.split_whitespace().skip(1).collect();
    let (from, last, through_review, conflicted) = if let [first, rest @ ..] = &parents[..]
        && !rest.is_empty()
    {
        // 합친 커밋: git이 저절로 합쳤을 모습과 비교한다. 같은 때에 다른 사람이 바꾼 내용은 양쪽에 다 있어 빠지고,
        // 검토용 브랜치에서 고친 것과 합치며 고친 것만 남는다.
        let (code, out, err) = repo.raw(&["merge-tree", "--write-tree", "--no-messages", first, submitted], &[], &[])?;
        let tree = String::from_utf8_lossy(&out).lines().next().unwrap_or_default().to_string();
        if !matches!(code, Some(0 | 1)) || tree.is_empty() {
            return Err(format!("git merge-tree: {}", err.trim()));
        }
        (tree, m.clone(), rest.iter().any(|p| p != submitted), code == Some(1))
    } else {
        // 그대로 이어 붙였다(fast-forward). 검토용 브랜치에서 고친 커밋까지 이어 붙였으면 그 끝을 본다.
        let review = format!("refs/heads/verideck/{}", rec.id);
        let tip = match commit_of(repo, &review)? {
            Some(t) if t != *submitted && ancestor(repo, submitted, &t)? && ancestor(repo, &t, &branch)? && no_merges(repo, submitted, &t)? => Some(t),
            _ => None,
        };
        match tip {
            Some(t) => (submitted.clone(), t, true, false),
            None => (submitted.clone(), m.clone(), false, false),
        }
    };
    let mut files = numstat(repo, &from, &last)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let sum = |v: &[Edit]| v.iter().map(|e| e.added.unwrap_or(1) + e.removed.unwrap_or(0)).sum::<u64>();
    let size = sum(&numstat(repo, &rec.base, submitted)?);
    let edited = sum(&files);
    let secrets = Secrets::new(&cfg.project(&repo.root).map(|p| p.secret_globs.clone()).unwrap_or_default())?;
    let hide = [rec.base.as_str(), submitted, &last].iter().any(|c| secret(cfg, repo, c, &secrets));
    let patch = if edited == 0 || hide { None } else { Some(patch(repo, &from, &last, &files, &secrets)?) };
    Ok(Some(Outcome {
        branch: branch.trim_start_matches("refs/heads/").into(),
        commit: last,
        through_review,
        conflicted,
        submitted: size,
        edited,
        files: files
            .into_iter()
            .map(|mut e| {
                e.path = secrets.name(&e.path);
                e
            })
            .collect(),
        patch,
    }))
}

fn text(b: Vec<u8>) -> String {
    String::from_utf8_lossy(&b).trim().to_string()
}

fn commit_of(repo: &Repo, name: &str) -> Res<Option<String>> {
    let (code, out, _) = repo.raw(&["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")], &[], &[])?;
    Ok((code == Some(0)).then(|| text(out)))
}

fn ancestor(repo: &Repo, a: &str, b: &str) -> Res<bool> {
    match repo.raw(&["merge-base", "--is-ancestor", a, b], &[], &[])? {
        (Some(0), ..) => Ok(true),
        (Some(1), ..) => Ok(false),
        (_, _, e) => Err(format!("git merge-base: {}", e.trim())),
    }
}

/// 검토용 브랜치에 다른 브랜치를 합쳐 넣었으면 그 끝과 비교할 때 남의 변경이 섞인다.
fn no_merges(repo: &Repo, a: &str, b: &str) -> Res<bool> {
    Ok(repo.run(&["rev-list", "--merges", "-n", "1", &format!("{a}..{b}"), "--"], &[], &[])?.is_empty())
}

/// 브랜치의 첫 부모를 따라가며, 결과를 처음 품은 커밋을 찾는다. 새 커밋일수록 품고 있으므로 반씩 좁힌다.
/// 너무 오래전에 들어가 찾을 수 없으면 없음.
fn merge_point(repo: &Repo, commit: &str, branch: &str) -> Res<Option<String>> {
    let out = repo.run(&["rev-list", "--first-parent", "--max-count", &MAX_HISTORY.to_string(), branch, "--"], &[], &[])?;
    let line: Vec<String> = String::from_utf8_lossy(&out).lines().map(String::from).collect();
    if line.len() == MAX_HISTORY && ancestor(repo, commit, &line[MAX_HISTORY - 1])? {
        return Ok(None);
    }
    let (mut found, mut lo, mut hi) = (None, 0, line.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if ancestor(repo, commit, &line[mid])? {
            found = Some(mid);
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(found.map(|i| line[i].clone()))
}

/// 바뀐 파일과 줄 수. 이진 파일은 줄 수가 없다.
fn numstat(repo: &Repo, a: &str, b: &str) -> Res<Vec<Edit>> {
    let out = repo.run(&["diff", "--numstat", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", "--submodule=short", a, b, "--"], &[], &[])?;
    let mut v = Vec::new();
    for rec in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let s = String::from_utf8_lossy(rec);
        let mut it = s.splitn(3, '\t');
        let (Some(ad), Some(rm), Some(path)) = (it.next(), it.next(), it.next()) else { return Err("git diff 결과를 읽지 못했습니다".into()) };
        v.push(Edit { path: path.into(), added: ad.parse().ok(), removed: rm.parse().ok() });
    }
    Ok(v)
}

/// 등록이나 저장소 설정 파일이 기밀로 정했으면 내용을 남기지 않는다. 알 수 없으면 기밀로 다룬다.
fn secret(cfg: &Config, repo: &Repo, commit: &str, secrets: &Secrets) -> bool {
    let Some(p) = cfg.project(&repo.root) else { return true };
    match settings::read(repo, commit, secrets) {
        Ok(s) => s.map_or(p.repo_class, |s| s.class(p.repo_class)) == Class::Secret,
        Err(_) => true,
    }
}

/// 파일의 한쪽 모습. 없으면 빈 것.
fn blob(repo: &Repo, at: &str, path: &str) -> Vec<u8> {
    match repo.raw(&["cat-file", "blob", &format!("{at}:{path}")], &[], &[]) {
        Ok((Some(0), out, _)) => out,
        _ => vec![],
    }
}

/// 사용자가 고친 내용. 기밀 파일과, 어느 쪽에든 키가 보이는 파일은 이름만 남긴다.
fn patch(repo: &Repo, a: &str, b: &str, files: &[Edit], secrets: &Secrets) -> Res<String> {
    let mut s = String::new();
    for (i, e) in files.iter().enumerate() {
        if i >= MAX_PATCH_FILES || s.len() >= MAX_PATCH {
            s += &format!("(그 밖에 파일 {}개)\n", files.len() - i);
            break;
        }
        if secrets.secret_path(&e.path) || secrets.has_key(e.path.as_bytes()) {
            s += &format!("{}: 기밀 파일이라 내용을 남기지 않음\n", secrets.name(&e.path));
            continue;
        }
        // 고친 부분만 보면 키의 시작과 끝 표시가 빠져 알아보지 못한다. 파일 전체를 본다.
        if secrets.has_key(&blob(repo, a, &e.path)) || secrets.has_key(&blob(repo, b, &e.path)) {
            s += &format!("{}: 키처럼 보이는 값이 있어 내용을 남기지 않음\n", e.path);
            continue;
        }
        let out = repo.run(&["--literal-pathspecs", "diff", "--no-ext-diff", "--no-textconv", "--submodule=short", "--no-color", "--no-renames", a, b, "--", &e.path], &[], &[])?;
        s += &String::from_utf8_lossy(&out);
    }
    let mut s = secrets.redact(&s);
    if s.len() > MAX_PATCH {
        let mut cut = MAX_PATCH;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s += "\n(길어서 여기까지만 남김)\n";
    }
    Ok(printable(&s))
}
