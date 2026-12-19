//! 2단 위생 읽기 캐시, 경량 Repo Map(<= 8 KiB), 공유 plan.md(<= 4 KiB), 역할 관점(RoleLens).
use crate::config::Provider;
use crate::git::Repo;
use crate::platform;
use crate::secrets::Secrets;
use crate::snapshot::{export_with_listing, Excluded, Listing};
use crate::team::RoleLens;
use crate::util::{sha256, write_atomic, Ctx, Res};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

const MAX_REPO_MAP_BYTES: usize = 8 * 1024;
const MAX_PLAN_BYTES: usize = 4 * 1024;
const MAX_SCAN_FILE_BYTES: u64 = 512 * 1024;
const TRUNC_SUFFIX: &str = "\n…[생략]";

static CACHE_SEQ: AtomicU64 = AtomicU64::new(0);
static CACHE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct CachedTree {
    pub dir: PathBuf,
    pub listing: Listing,
    pub excluded: Vec<Excluded>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub reused: bool,
}

#[derive(Serialize, Deserialize)]
struct CacheMeta {
    listing: Listing,
    excluded: Vec<Excluded>,
}

pub struct SanitizedReadCache {
    root: PathBuf,
}

impl SanitizedReadCache {
    pub fn new(runs_dir: &Path) -> Self {
        Self { root: runs_dir.join("read-cache") }
    }

    pub fn cache_key(repo_root: &Path, head: &str, secret_globs: &[String]) -> String {
        let globs_hash = crate::secrets::rules_tag(secret_globs);
        let raw = format!("{}\0{head}\0{globs_hash}", repo_root.display());
        sha256(raw.as_bytes())[..16].to_string()
    }

    /// 쓰는 채팅이 없고 하루 넘게 지난 사본을 지운다. `used`는 새로 쓰기 시작하는 채팅을 놓치지 않게 잠근 뒤에 부른다.
    pub fn prune(&self, now_ms: i64, used: impl FnOnce() -> Res<HashSet<String>>) -> Res<()> {
        let _guard = CACHE_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(PoisonError::into_inner);
        let used = used()?;
        for e in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            if !used.contains(&*e.file_name().to_string_lossy()) && older_than_a_day(&e, now_ms) {
                let _ = crate::flow::wipe(&e.path());
            }
        }
        Ok(())
    }

    pub fn get_or_build(&self, repo: &Repo, head: &str, secret_globs: &[String], secrets: &Secrets) -> Res<CachedTree> {
        let _guard = CACHE_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(PoisonError::into_inner);
        let key = Self::cache_key(&repo.root, head, secret_globs);
        let entry_dir = self.root.join(&key);
        let tree_dir = entry_dir.join("tree");
        let meta_path = entry_dir.join("meta.json");

        if tree_dir.is_dir() && meta_path.is_file() {
            let bytes = fs::read(&meta_path).ctx(meta_path.display())?;
            let meta: CacheMeta = serde_json::from_slice(&bytes).ctx("읽기 캐시 메타")?;
            return Ok(CachedTree { dir: tree_dir, listing: meta.listing, excluded: meta.excluded, reused: true });
        }

        platform::private_dir(&self.root)?;
        platform::private_dir(&entry_dir)?;
        let seq = CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage = entry_dir.join(format!(".stage-{}-{seq}", std::process::id()));
        let export_res = export_with_listing(repo, head, &stage, secrets);
        let (excluded, listing) = match export_res {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_dir_all(&stage);
                return Err(e);
            }
        };

        if let Err(e) = platform::swap_in(&stage, &tree_dir) {
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
        if stage.symlink_metadata().is_ok() {
            let _ = fs::remove_dir_all(&stage);
        }
        let meta = CacheMeta { listing: listing.clone(), excluded: excluded.clone() };
        let encoded = serde_json::to_vec(&meta).ctx("읽기 캐시 메타")?;
        write_atomic(&meta_path, &encoded)?;
        Ok(CachedTree { dir: tree_dir, listing, excluded, reused: false })
    }
}

pub fn older_than_a_day(e: &fs::DirEntry, now_ms: i64) -> bool {
    let at = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    at.is_some_and(|t| now_ms - t.as_millis() as i64 > 24 * 60 * 60 * 1000)
}

fn should_skip_dir(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "target" | "node_modules" | "__pycache__" | "dist" | "build")
}

fn supported_ext(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|e| e.to_str())? {
        "rs" => Some("rs"),
        "ts" | "tsx" | "js" | "jsx" => Some("js"),
        "py" => Some("py"),
        "go" => Some("go"),
        "toml" => Some("toml"),
        _ => None,
    }
}

fn rs_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?(?:fn|struct|enum|trait|type|mod|impl|const|static|macro_rules!)\b").expect("rs regex")
    })
}

fn js_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:export\s+(?:default\s+)?)?(?:async\s+)?(?:function|class|interface|type|enum|const|let|var)\b").expect("js regex"))
}

fn py_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:async\s+)?(?:def|class)\b").expect("py regex"))
}

fn go_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:func|type|const|var)\b").expect("go regex"))
}

fn toml_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[[^\[\]]+\]$").expect("toml regex"))
}

fn clean_signature(line: &str) -> String {
    let trimmed = line.trim();
    let base = trimmed.strip_suffix('{').unwrap_or(trimmed).trim_end();
    cap_utf8(base, 140, "…")
}

fn extract_symbols(ext: &str, content: &str) -> Vec<String> {
    let mut syms = Vec::new();
    for line in content.lines() {
        // 최상위 정의만 뽑아 컨텍스트 폭증을 막는다.
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let matched = match ext {
            "rs" => rs_re().is_match(t),
            "js" => js_re().is_match(t),
            "py" => py_re().is_match(t),
            "go" => go_re().is_match(t),
            "toml" => toml_re().is_match(t),
            _ => false,
        };
        if matched {
            syms.push(clean_signature(t));
        }
    }
    syms
}

fn collect_repo_files(root: &Path, dir: &Path, secrets: &Secrets, out: &mut BTreeMap<String, (&'static str, PathBuf)>) -> Res<()> {
    let mut entries: Vec<_> = fs::read_dir(dir).ctx(dir.display())?.collect::<Result<Vec<_>, _>>().ctx(dir.display())?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let ftype = entry.file_type().ctx("파일 종류")?;
        if ftype.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        let path = entry.path();
        if ftype.is_dir() {
            if !should_skip_dir(name_str) {
                collect_repo_files(root, &path, secrets, out)?;
            }
            continue;
        }
        if !ftype.is_file() {
            continue;
        }
        let Some(ext) = supported_ext(&path) else { continue };
        let Ok(rel) = path.strip_prefix(root) else { continue };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if secrets.secret_path(&rel_str) || secrets.has_key(rel_str.as_bytes()) {
            continue;
        }
        out.insert(rel_str, (ext, path));
    }
    Ok(())
}

pub fn cap_utf8(s: &str, max_bytes: usize, suffix: &str) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let budget = max_bytes.saturating_sub(suffix.len());
    let mut cut = budget.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    // 가능하면 마지막 완전한 줄 경계에 맞춘다.
    let slice = &s[..cut];
    let aligned = slice.rfind('\n').filter(|&pos| pos > 0).map_or(slice, |pos| &slice[..pos]);
    format!("{aligned}{suffix}")
}

pub fn build_repo_map(root: &Path, secrets: &Secrets) -> Res<String> {
    if !root.is_dir() {
        return Ok(String::new());
    }
    let mut files = BTreeMap::new();
    collect_repo_files(root, root, secrets, &mut files)?;

    let mut out = String::new();
    for (rel, (ext, path)) in files {
        let meta = fs::metadata(&path).ctx(path.display())?;
        if meta.len() > MAX_SCAN_FILE_BYTES {
            out.push_str(&format!("{rel}\n"));
            continue;
        }
        let bytes = fs::read(&path).ctx(path.display())?;
        let text = secrets.redact(&String::from_utf8_lossy(&bytes));
        let syms = extract_symbols(ext, &text);
        if syms.is_empty() {
            out.push_str(&format!("{rel}\n"));
        } else {
            out.push_str(&format!("{rel}:\n"));
            for sym in syms {
                out.push_str(&format!("  {sym}\n"));
            }
        }
        if out.len() > MAX_REPO_MAP_BYTES * 2 {
            break;
        }
    }
    let redacted = secrets.redact(&out);
    Ok(cap_utf8(&redacted, MAX_REPO_MAP_BYTES, TRUNC_SUFFIX))
}

pub fn read_plan(dir: &Path) -> String {
    fs::read_to_string(dir.join("plan.md")).unwrap_or_default()
}

pub fn write_plan(dir: &Path, content: &str, secrets: &Secrets) -> Res<String> {
    let redacted = secrets.redact(content);
    let capped = cap_utf8(&redacted, MAX_PLAN_BYTES, TRUNC_SUFFIX);
    platform::private_dir(dir)?;
    write_atomic(&dir.join("plan.md"), capped.as_bytes())?;
    Ok(capped)
}

fn peer_role_lenses() -> [RoleLens; 3] {
    [
        RoleLens { id: "impl".into(), label: "구현·단순성".into(), focus: "구현 단순성·코드 품질·기존 패턴 일관성".into() },
        RoleLens { id: "security".into(), label: "보안·테스트".into(), focus: "보안·예외 처리·엣지 케이스·테스트 커버리지".into() },
        RoleLens { id: "perf".into(), label: "성능·회귀 검토".into(), focus: "성능·메모리·회귀 위험·운영 안정성".into() },
    ]
}

fn moderator_lens() -> RoleLens {
    RoleLens { id: "moderator".into(), label: "의장·설계".into(), focus: "전체 아키텍처·합의 요약·영역 분담".into() }
}

pub fn assign_role_lenses(agents: &[Provider], moderator: Provider) -> Vec<(Provider, RoleLens)> {
    let peers = peer_role_lenses();
    let mut peer_idx = 0usize;
    let mut seen = Vec::new();
    let mut assigned = Vec::new();
    for &agent in agents {
        if seen.contains(&agent) {
            continue;
        }
        seen.push(agent);
        let lens = if agent == moderator {
            moderator_lens()
        } else {
            let l = peers[peer_idx % peers.len()].clone();
            peer_idx += 1;
            l
        };
        assigned.push((agent, lens));
    }
    assigned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;
    use std::fs;
    use std::process::Command;

    fn init_temp_repo(dir: &Path) -> Repo {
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
        fs::write(dir.join(".env"), format!("GITHUB_TOKEN={}{}\n", "ghp_", "a".repeat(36))).unwrap();
        fs::create_dir_all(dir.join("internal")).unwrap();
        fs::write(dir.join("internal/secret.rs"), "pub fn secret_internal() {}\n").unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/lib.rs"),
            "pub fn hello(name: &str) -> String {\n    format!(\"hi {name}\")\n}\npub fn end_mark() {} // -----END PRIVATE KEY-----\npub struct Config;\n",
        )
        .unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        Repo::open(dir).unwrap()
    }

    #[test]
    fn sanitized_read_cache_and_repo_map_exclude_secrets_and_cap_8kb() {
        // 내장 규칙을 바꾸면 예전 사본을 쓰지 않도록 규칙 전체가 열쇠에 들어간다.
        let only_globs = sha256(format!("/r\0h\0{}", sha256(b"")).as_bytes())[..16].to_string();
        assert_ne!(SanitizedReadCache::cache_key(Path::new("/r"), "h", &[]), only_globs);
        let tmp = TempDir::new("vd-ctx");
        let repo_dir = tmp.join("repo");
        let runs_dir = tmp.join("runs");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();
        let repo = init_temp_repo(&repo_dir);
        let head = repo.head().unwrap();
        let globs = vec!["internal/**".to_string()];
        let secrets = Secrets::new(&globs).unwrap();

        let cache = SanitizedReadCache::new(&runs_dir);
        let first = cache.get_or_build(&repo, &head, &globs, &secrets).unwrap();
        assert!(!first.reused);
        assert!(!first.dir.join(".env").exists());
        assert!(!first.dir.join("internal").exists());
        assert!(first.dir.join("src/lib.rs").is_file());

        let map = build_repo_map(&first.dir, &secrets).unwrap();
        assert!(map.contains("pub fn hello"), "{map}");
        assert!(!map.contains("secret_internal"), "{map}");
        assert!(!map.contains("PRIVATE KEY"), "{map}");
        assert!(map.contains("[가림]"), "{map}");
        assert!(map.len() <= 8 * 1024, "len={}", map.len());

        let second = cache.get_or_build(&repo, &head, &globs, &secrets).unwrap();
        assert!(second.reused);
        assert_eq!(second.dir, first.dir);

        // Verify ghp_ redaction and 8 KiB cap directly on a large sanitized tree.
        let large_dir = tmp.join("large");
        fs::create_dir_all(large_dir.join("src")).unwrap();
        let key = format!("{}{}", "ghp_", "z".repeat(36));
        let mut big = format!("pub fn has_key() /* {key} */ {{}}\n");
        for i in 0..400 {
            big.push_str(&format!("pub fn symbol_with_a_fairly_long_name_{i:03}(arg_one: usize, arg_two: usize) -> usize {{ arg_one + arg_two }}\n"));
        }
        fs::write(large_dir.join("src/many.rs"), big).unwrap();
        let big_map = build_repo_map(&large_dir, &secrets).unwrap();
        assert!(!big_map.contains(&key), "{big_map}");
        assert!(big_map.contains("[가림]"), "{big_map}");
        assert!(big_map.len() <= 8 * 1024, "len={}", big_map.len());

        // Regression: long (>120 byte) signature line ending in a ghp_ token must redact before 140-byte line cap.
        let long_dir = tmp.join("long_sig");
        fs::create_dir_all(long_dir.join("src")).unwrap();
        let long_sig_prefix = format!("pub fn {}() // ", "a".repeat(110));
        assert!(long_sig_prefix.len() > 120);
        let long_line = format!("{long_sig_prefix}{key}\n");
        fs::write(long_dir.join("src/long.rs"), long_line).unwrap();
        let long_map = build_repo_map(&long_dir, &secrets).unwrap();
        assert!(!long_map.contains("ghp_"), "{long_map}");
        assert!(!long_map.contains(&key[..8]), "{long_map}");
        assert!(long_map.contains("[가림]"), "{long_map}");
    }

    #[test]
    fn plan_md_redacts_and_caps_4kb_and_role_lenses_are_distinct() {
        let tmp = TempDir::new("vd-plan");
        let secrets = Secrets::new(&[]).unwrap();
        assert_eq!(read_plan(&tmp), "");

        let key = format!("{}{}", "ghp_", "q".repeat(36));
        let huge = format!("목표: {key}\n{}", "a".repeat(5000));
        let written = write_plan(&tmp, &huge, &secrets).unwrap();
        assert!(!written.contains(&key));
        assert!(written.contains("[가림]"));
        assert!(written.len() <= 4 * 1024);
        assert_eq!(read_plan(&tmp), written);

        let assigned = assign_role_lenses(&[Provider::Claude, Provider::Local, Provider::Gemini, Provider::Codex], Provider::Local);
        assert_eq!(assigned.len(), 4);
        let labels: Vec<&str> = assigned.iter().map(|(_, r)| r.label.as_str()).collect();
        assert_eq!(labels, vec!["구현·단순성", "의장·설계", "보안·테스트", "성능·회귀 검토"]);
    }
}
