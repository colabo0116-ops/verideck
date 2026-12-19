//! 기밀과 이력을 뺀 작업 사본을 만들고, 에이전트가 바꾼 내용을 모은다.
use crate::git::{Entry, Repo};
use crate::platform;
use crate::secrets::Secrets;
use crate::util::{fold, misleading, new_dir, one_line, sha256, Ctx, Res};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Excluded {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub path: String,
    pub kind: Kind,
    /// 삭제면 없음.
    pub mode: Option<String>,
    pub sha256: Option<String>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Added,
    Modified,
    Deleted,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Added => "added",
            Kind::Modified => "modified",
            Kind::Deleted => "deleted",
        }
    }
}

/// 저장소가 만든 경로라도 사본 밖이나 `.git`을 가리키면 쓰지 않는다.
pub fn safe_path(p: &str) -> bool {
    !p.is_empty() && !misleading(p) && p.split('/').all(|c| !matches!(c, "" | "." | "..") && !c.eq_ignore_ascii_case(".git"))
}

/// macOS는 대소문자를 구분하지 않으므로, 겹치는 경로가 있으면 다른 파일이나 링크를 통해 쓰게 된다.
fn collision<'a>(paths: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut seen: HashMap<String, &str> = HashMap::new();
    for p in paths {
        for (i, _) in p.match_indices('/').chain([(p.len(), "")]) {
            let part = &p[..i];
            if let Some(old) = seen.insert(fold(part), part).filter(|o| *o != part) {
                return Some(format!("macOS에서 같은 이름이 되는 경로가 함께 있음: {}, {}", one_line(old), one_line(part)));
            }
        }
    }
    None
}

/// 중간 폴더가 링크로 바뀌어 있지 않은지 확인하며 만든다.
pub fn real_parents(root: &Path, rel: &str) -> Res<()> {
    let mut at = root.to_path_buf();
    for c in Path::new(rel).parent().into_iter().flat_map(Path::components) {
        at.push(c);
        match at.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("폴더가 아닌 것을 지나는 경로입니다: {rel}")),
            Err(_) => fs::create_dir(&at).ctx(at.display())?,
        }
    }
    Ok(())
}

/// 링크 위치에서 시작해 글자 그대로 따라가도 사본의 맨 위를 벗어나지 않는지 본다.
/// 사본을 다른 이름의 폴더로 복사해도 같은 곳을 가리키게 하려면 필요하다.
fn stays_inside(link: &str, target: &str) -> bool {
    let mut depth = link.matches('/').count() as i64;
    !target.starts_with('/')
        && target.split('/').all(|c| {
            depth += match c {
                "" | "." => 0,
                ".." => -1,
                _ => 1,
            };
            depth >= 0
        })
}

/// 내용을 한 번에 읽는 묶음. 파일 500개나 64MB를 넘지 않게 해서 큰 저장소에서도 메모리가 넘치지 않게 한다.
fn batches<'a>(repo: &Repo, files: &'a [Entry]) -> Res<Vec<&'a [Entry]>> {
    const MAX_BYTES: u64 = 64 << 20;
    let sizes = repo.sizes(&files.iter().map(|e| e.oid.as_str()).collect::<Vec<_>>())?;
    let (mut out, mut start, mut bytes) = (Vec::new(), 0, 0u64);
    for (i, s) in sizes.iter().enumerate() {
        if i > start && (i - start >= 500 || bytes + s > MAX_BYTES) {
            out.push(&files[start..i]);
            (start, bytes) = (i, 0);
        }
        bytes += s;
    }
    if start < files.len() {
        out.push(&files[start..]);
    }
    Ok(out)
}

/// 사본을 만들지 않고, 만들면 빠질 파일만 알아낸다. 저장소를 등록할 때 보여 준다.
/// 링크가 실제로 어디를 가리키는지는 사본을 만들 때 다시 확인한다.
pub fn scan(repo: &Repo, commit: &str, secrets: &Secrets) -> Res<Vec<Excluded>> {
    let mut out = Vec::new();
    let mut skip = |path: &str, reason: &str| out.push(Excluded { path: path.into(), reason: reason.into() });
    let (mut files, mut links) = (Vec::new(), Vec::new());
    let tree = repo.tree(commit)?;
    // 사본을 만들 때 거부할 저장소는 등록할 때도 알린다.
    if let Some(why) = collision(tree.iter().map(|e| e.path.as_str())) {
        return Err(format!("지원하지 않는 저장소입니다. {}", secrets.redact(&why)));
    }
    for e in tree {
        match e.mode.as_str() {
            _ if !safe_path(&e.path) => skip(&e.path, "안전하지 않은 경로"),
            _ if secrets.has_key(e.path.as_bytes()) => skip(&e.path, "파일 이름에서 키 형식 발견"),
            _ if secrets.secret_path(&e.path) => skip(&e.path, "기밀 파일"),
            "160000" => skip(&e.path, "서브모듈(지원하지 않음)"),
            "120000" => links.push(e),
            _ => files.push(e),
        }
    }
    for chunk in batches(repo, &files)? {
        for (e, d) in chunk.iter().zip(repo.blobs(&chunk.iter().map(|e| e.oid.as_str()).collect::<Vec<_>>())?) {
            if secrets.has_key(&d) {
                skip(&e.path, "파일 안에서 키 형식 발견");
            } else if d.starts_with(b"version https://git-lfs") {
                skip(&e.path, "Git LFS 파일(지원하지 않음)");
            }
        }
    }
    for (e, t) in links.iter().zip(repo.blobs(&links.iter().map(|e| e.oid.as_str()).collect::<Vec<_>>())?) {
        let t = String::from_utf8(t).ctx("링크 대상")?;
        if !stays_inside(&e.path, &t) || secrets.has_key(t.as_bytes()) {
            skip(&e.path, "사본 밖을 가리키는 링크");
        }
    }
    Ok(out)
}

/// 뺀 파일의 이름은 원래대로 돌려준다. 변경을 검사할 때 비교해야 하므로 가리는 것은 기록할 때 한다.
pub fn export(repo: &Repo, commit: &str, to: &Path, secrets: &Secrets) -> Res<Vec<Excluded>> {
    export_with_listing(repo, commit, to, secrets).map(|(out, _)| out)
}

pub fn export_with_listing(repo: &Repo, commit: &str, to: &Path, secrets: &Secrets) -> Res<(Vec<Excluded>, Listing)> {
    new_dir(to)?;
    let (mut out, mut files, mut links) = (Vec::new(), Vec::new(), Vec::new());
    let mut skip = |path: &str, reason: &str| out.push(Excluded { path: path.into(), reason: reason.into() });
    let tree = repo.tree(commit)?;
    if let Some(why) = collision(tree.iter().map(|e| e.path.as_str())) {
        return Err(format!("지원하지 않는 저장소입니다. {}", secrets.redact(&why)));
    }
    let mut expected = BTreeSet::new();
    for e in tree {
        match e.mode.as_str() {
            _ if !safe_path(&e.path) => skip(&e.path, "안전하지 않은 경로"),
            _ if secrets.has_key(e.path.as_bytes()) => skip(&e.path, "파일 이름에서 키 형식 발견"),
            _ if secrets.secret_path(&e.path) => skip(&e.path, "기밀 파일"),
            "160000" => skip(&e.path, "서브모듈(지원하지 않음)"),
            "120000" => links.push(e),
            _ => files.push(e),
        }
    }
    for chunk in batches(repo, &files)? {
        let data = repo.blobs(&chunk.iter().map(|e| e.oid.as_str()).collect::<Vec<_>>())?;
        for (e, d) in chunk.iter().zip(data) {
            if secrets.has_key(&d) {
                skip(&e.path, "파일 안에서 키 형식 발견");
            } else if d.starts_with(b"version https://git-lfs") {
                skip(&e.path, "Git LFS 파일(지원하지 않음)");
            } else {
                write_new(to, &e.path, &d, &e.mode)?;
                expected.insert(e.path.clone());
            }
        }
    }
    // 링크는 파일을 모두 쓴 뒤에 만들고, 실제로 사본 안을 가리키는지 확인한다.
    let targets = repo.blobs(&links.iter().map(|e| e.oid.as_str()).collect::<Vec<_>>())?;
    for (e, t) in links.iter().zip(targets) {
        let (p, t) = (to.join(&e.path), String::from_utf8(t).ctx("링크 대상")?);
        if !stays_inside(&e.path, &t) || secrets.has_key(t.as_bytes()) {
            skip(&e.path, "사본 밖을 가리키는 링크");
            continue;
        }
        real_parents(to, &e.path)?;
        platform::symlink(Path::new(&t), &p).ctx(p.display())?;
        expected.insert(e.path.clone());
    }
    let root = to.canonicalize().ctx("작업 사본")?;
    for e in &links {
        let p = to.join(&e.path);
        if p.is_symlink() && !p.canonicalize().is_ok_and(|r| r.starts_with(&root)) {
            fs::remove_file(&p).ctx(p.display())?;
            skip(&e.path, "사본 밖을 가리키거나 대상이 없는 링크");
            expected.remove(&e.path);
        }
    }
    // 유니코드 표기가 달라 같은 파일로 합쳐지는 경우까지 여기서 걸러진다.
    let mut made = Listing::new();
    list(to, to, &mut made, &mut Vec::new())?;
    if !made.keys().eq(expected.iter()) {
        return Err("저장소의 파일 목록과 만들어진 사본이 다릅니다. 이름이 사실상 같은 파일이 있는지 확인하세요".into());
    }
    Ok((out, made))
}

/// 이미 있는 파일이나 링크에는 쓰지 않는다.
fn write_new(root: &Path, rel: &str, data: &[u8], mode: &str) -> Res<()> {
    real_parents(root, rel)?;
    let p = &root.join(rel);
    OpenOptions::new().write(true).create_new(true).open(p).and_then(|mut f| f.write_all(data)).ctx(p.display())?;
    let bits = if mode == "100755" { 0o755 } else { 0o644 };
    platform::set_mode(p, bits).ctx(p.display())
}

/// 새 폴더에 복사한다. APFS/Btrfs/XFS CoW 복제를 우선 시도하고 실패하면 일반 복사로 폴백한다. 링크는 따라가지 않는다.
pub fn copy_tree(from: &Path, to: &Path) -> Res<()> {
    if to.symlink_metadata().is_ok() {
        return Err(format!("작업 폴더가 이미 있습니다: {}", to.display()));
    }
    if platform::clone_tree(from, to) {
        return Ok(());
    }
    copy_tree_recursive(from, to)
}

fn copy_tree_recursive(from: &Path, to: &Path) -> Res<()> {
    new_dir(to)?;
    for e in fs::read_dir(from).ctx(from.display())? {
        let e = e.ctx("폴더 읽기")?;
        let (t, src, dst) = (e.file_type().ctx("파일 종류")?, e.path(), to.join(e.file_name()));
        if t.is_dir() {
            copy_tree_recursive(&src, &dst)?;
        } else if t.is_symlink() {
            platform::symlink(&fs::read_link(&src).ctx(src.display())?, &dst).ctx(dst.display())?;
        } else {
            fs::copy(&src, &dst).ctx(src.display())?;
        }
    }
    Ok(())
}

pub type Listing = BTreeMap<String, (String, String)>;

pub fn save_listing(p: &Path, listing: &Listing) -> Res<()> {
    let json = serde_json::to_vec(listing).ctx("원본 목록")?;
    crate::util::write_atomic(p, &json)
}

fn load_listing(base: &Path) -> Option<Listing> {
    if base.file_name().and_then(|n| n.to_str()) != Some("base") {
        return None;
    }
    let manifest = base.parent()?.join("base-listing.json");
    serde_json::from_slice(&fs::read(manifest).ok()?).ok()
}
fn list(root: &Path, at: &Path, out: &mut Listing, bad: &mut Vec<String>) -> Res<()> {
    for e in fs::read_dir(at).ctx(at.display())? {
        let e = e.ctx("폴더 읽기")?;
        let p = e.path();
        let Some(rel) = p.strip_prefix(root).ctx("경로")?.to_str().map(String::from) else {
            bad.push(format!("UTF-8이 아닌 파일 이름: {}", p.display()));
            continue;
        };
        let t = e.file_type().ctx("파일 종류")?;
        if !safe_path(&rel) {
            bad.push(format!("허용하지 않는 경로: {}", one_line(&rel)));
        } else if t.is_dir() {
            list(root, &p, out, bad)?;
        } else if t.is_symlink() {
            let to = fs::read_link(&p).ctx(p.display())?;
            out.insert(rel, ("120000".into(), sha256(to.as_os_str().as_encoded_bytes())));
        } else if t.is_file() {
            let x = platform::is_executable_meta(&e.metadata().ctx(p.display())?);
            let h = sha256(&fs::read(&p).ctx(p.display())?);
            out.insert(rel, (if x { "100755" } else { "100644" }.into(), h));
        } else {
            bad.push(format!("일반 파일이 아님: {}", one_line(&rel)));
        }
    }
    Ok(())
}

pub struct Diff {
    pub changes: Vec<Change>,
    /// 하나라도 있으면 커밋할 수 없다.
    pub blocked: Vec<String>,
    pub notes: Vec<String>,
}

pub fn diff(repo: &Repo, base: &Path, work: &Path, excluded: &[Excluded], secrets: &Secrets) -> Res<Diff> {
    let (mut b, mut blocked, mut notes) = (Listing::new(), Vec::new(), Vec::new());
    let a = match load_listing(base) {
        Some(cached) => cached,
        None => {
            let mut walked = Listing::new();
            list(base, base, &mut walked, &mut Vec::new())?;
            walked
        }
    };
    list(work, work, &mut b, &mut blocked)?;
    let mut changes = Vec::new();
    for (path, (mode, hash)) in &b {
        let kind = match a.get(path) {
            Some(old) if old == &(mode.clone(), hash.clone()) => continue,
            Some(_) => Kind::Modified,
            None => Kind::Added,
        };
        changes.push(Change { path: path.clone(), kind, mode: Some(mode.clone()), sha256: Some(hash.clone()) });
    }
    for path in a.keys().filter(|p| !b.contains_key(*p)) {
        changes.push(Change { path: path.clone(), kind: Kind::Deleted, mode: None, sha256: None });
    }
    changes.retain(|c| {
        let junk = c.kind == Kind::Added && Path::new(&c.path).file_name().is_some_and(|n| n == ".DS_Store");
        if junk {
            notes.push(format!("macOS가 만드는 파일이라 변경에서 뺌: {}", c.path));
        }
        !junk
    });
    let new: Vec<_> = changes.iter().filter(|c| c.kind == Kind::Added).map(|c| c.path.as_str()).collect();
    let ignored = repo.ignored(work, &new)?;
    changes.retain(|c| c.kind != Kind::Added || !ignored.contains(&c.path));
    notes.extend(ignored.iter().map(|p| format!("저장소가 무시하는 파일이라 변경에서 뺌: {p}")));
    // 승인하면 만들어질 파일 목록. 이 PC에서 꺼낼 수 없는 커밋을 만들지 않는다.
    let gone: BTreeSet<_> = changes.iter().filter(|c| c.kind == Kind::Deleted).map(|c| c.path.as_str()).collect();
    let after = a
        .keys()
        .map(String::as_str)
        .filter(|p| !gone.contains(p))
        .chain(changes.iter().filter(|c| c.kind == Kind::Added).map(|c| c.path.as_str()))
        .chain(excluded.iter().map(|e| e.path.as_str()));
    blocked.extend(collision(after));
    for c in &mut changes {
        if secrets.has_key(c.path.as_bytes()) {
            c.path = secrets.redact(&c.path);
            blocked.push(format!("파일 이름에서 키 형식 발견: {}", c.path));
            continue;
        }
        let low = fold(&c.path);
        let hidden = excluded.iter().any(|e| {
            let x = fold(&e.path);
            x == low || x.starts_with(&format!("{low}/")) || low.starts_with(&format!("{x}/"))
        });
        if hidden {
            blocked.push(format!("사본에서 뺀 파일을 덮어쓰는 변경: {}", c.path));
        } else if secrets.secret_path(&c.path) {
            blocked.push(format!("기밀 파일 이름: {}", c.path));
        } else if c.mode.as_deref() == Some("120000") {
            blocked.push(format!("심볼릭 링크 변경은 아직 지원하지 않음: {}", c.path));
        } else if c.mode.is_some() {
            let data = fs::read(work.join(&c.path)).ctx(&c.path)?;
            if secrets.has_key(&data) {
                blocked.push(format!("변경한 파일 안에서 키 형식 발견: {}", c.path));
            } else if data.contains(&0) {
                notes.push(format!("내용을 글로 보여 줄 수 없는 파일: {} ({}바이트). 승인하기 전에 직접 확인하세요", c.path, data.len()));
            }
        }
    }
    // 글자로는 달라 보여도 파일 시스템에서 같은 자리면 뺀 파일을 덮어쓰게 된다.
    for e in excluded.iter().filter(|e| safe_path(&e.path)) {
        let mut at = work.to_path_buf();
        let parts: Vec<_> = e.path.split('/').collect();
        for (i, c) in parts.iter().enumerate() {
            at.push(c);
            match at.symlink_metadata() {
                Ok(m) if m.is_dir() && i + 1 < parts.len() => {}
                Ok(_) => {
                    blocked.push(format!("사본에서 뺀 파일의 자리를 쓰는 변경: {}", e.path));
                    break;
                }
                Err(_) => break,
            }
        }
    }
    for n in notes.iter_mut().chain(&mut blocked) {
        *n = secrets.redact(n);
    }
    changes.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(Diff { changes, blocked, notes })
}

/// 처음 상태에 변경만 적용한 깨끗한 폴더. 검사한 내용과 커밋할 내용을 같게 만든다.
pub fn apply(base: &Path, work: &Path, changes: &[Change], to: &Path) -> Res<()> {
    copy_tree(base, to)?;
    for c in changes.iter().filter(|c| c.mode.is_none()) {
        fs::remove_file(to.join(&c.path)).ctx(&c.path)?;
        // 파일을 지우고 같은 이름의 새 파일을 만든 경우를 위해 빈 폴더를 정리한다.
        let mut d = to.join(&c.path);
        while d.pop() && d != to && fs::remove_dir(&d).is_ok() {}
    }
    for c in changes {
        if let Some(m) = &c.mode {
            let data = fs::read(work.join(&c.path)).ctx(&c.path)?;
            if c.sha256.as_deref() != Some(&sha256(&data)) {
                return Err(format!("변경을 모으는 동안 파일이 바뀌었습니다: {}", c.path));
            }
            if c.kind == Kind::Modified {
                fs::remove_file(to.join(&c.path)).ctx(&c.path)?;
            }
            write_new(to, &c.path, &data, m)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diff_uses_cached_base_listing() {
        let d = crate::util::TempDir::new("vd-snap-cache");
        let base = d.join("base");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("a.txt"), "hello").unwrap();
        let mut l = Listing::new();
        l.insert("a.txt".into(), ("100644".into(), sha256(b"hello")));
        save_listing(&d.join("base-listing.json"), &l).unwrap();
        // base 안의 파일을 삭제해도 캐시가 있으면 추가/삭제 비교에 쓰인다.
        fs::remove_file(base.join("a.txt")).unwrap();
        let loaded = load_listing(&base).unwrap();
        assert_eq!(loaded, l);
    }

    #[test]
    fn copy_tree_clones_files_permissions_and_rejects_existing_dest() {
        let d = crate::util::TempDir::new("vd-snap-cow");
        let src = d.join("src");
        let dst = d.join("dst");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/script.sh"), "#!/bin/sh\necho hi\n").unwrap();
        platform::set_mode(&src.join("sub/script.sh"), 0o755).unwrap();

        copy_tree(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("sub/script.sh")).unwrap(), "#!/bin/sh\necho hi\n");
        assert!(platform::is_executable(&dst.join("sub/script.sh")));
        assert!(copy_tree(&src, &dst).is_err(), "이미 존재하는 대상은 덮어쓰지 않아야 함");
    }
}
