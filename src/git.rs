//! 원본 저장소에 쓰는 Git 명령. 저장소에 심어진 훅이나 감시 명령이 실행되지 않게 한다.
use crate::team::{DiffFilePatch, DiffHunk, DiffLine, DiffLineKind};
use crate::util::{path_err, run_limited, stopping, Ctx, Res};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use std::{env, fs};

static DIFF_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct DiffTempDir(PathBuf);

impl DiffTempDir {
    fn new() -> Res<Self> {
        let seq = DIFF_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("vd-git-diff-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        crate::platform::private_dir(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for DiffTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct Repo {
    pub root: PathBuf,
    /// 저장소, 사용자, 시스템 설정에 적힌 훅과 필터를 끄는 값. 파일 훅은 `core.hooksPath`로 끈다.
    off: Vec<(String, &'static str)>,
}

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub mode: String,
    pub oid: String,
    pub path: String,
}

impl Repo {
    pub fn open(p: &Path) -> Res<Self> {
        let p = p.canonicalize().map_err(|e| path_err(p, e))?;
        let probe = Repo { root: p.clone(), off: vec![] };
        let out = probe.run(&["rev-parse", "--show-toplevel"], &[], &[]).map_err(|_| format!("{}은(는) 파일이 있는 Git 저장소가 아닙니다", p.display()))?;
        let root = PathBuf::from(text(out)?).canonicalize().ctx("저장소 위치")?;
        // 설정 파일에서 이름만 읽는 명령이라 훅이나 필터를 실행하지 않는다.
        let names = match probe.raw(&["config", "-z", "--name-only", "--get-regexp", "^(hook|filter)\\."], &[], &[])? {
            (Some(0), out, _) => out,
            (Some(1), ..) => vec![],
            (_, _, e) => return Err(format!("git config: {}", e.trim())),
        };
        let mut off = Vec::new();
        for name in names.split(|b| *b == 0).filter(|n| !n.is_empty()) {
            let name = std::str::from_utf8(name).ctx("git 설정 이름")?;
            let Some((section, _)) = name.rsplit_once('.').filter(|(s, _)| s.contains('.')) else { continue };
            if section.starts_with("hook.") {
                off.push((format!("{section}.enabled"), "false"));
            } else {
                off.extend(["clean", "smudge", "process"].map(|k| (format!("{section}.{k}"), "")));
                off.push((format!("{section}.required"), "false"));
            }
        }
        off.sort();
        off.dedup();
        Ok(Repo { root, off })
    }

    /// 원본의 이력이 있는 폴더. 연결된 worktree에서는 저장소 밖에 있다.
    pub fn git_dir(&self) -> Res<PathBuf> {
        let d = text(self.run(&["rev-parse", "--path-format=absolute", "--git-common-dir"], &[], &[])?)?;
        PathBuf::from(d).canonicalize().ctx("git 폴더")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(crate::platform::git_binary());
        let null_dev = crate::platform::null_device();
        let hooks_arg = format!("core.hooksPath={null_dev}");
        for (k, _) in env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("GIT_")) {
            c.env_remove(k);
        }
        c.current_dir(&self.root)
            // 하위 모듈의 diff는 따로 실행되는 git이라 --no-ext-diff를 물려받지 않는다. 이름만 보이게 한다.
            .args(["-c", &hooks_arg, "-c", "core.fsmonitor=false", "-c", "diff.submodule=short", "--no-pager"])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_COUNT", self.off.len().to_string());
        for (i, (k, v)) in self.off.iter().enumerate() {
            c.env(format!("GIT_CONFIG_KEY_{i}"), k).env(format!("GIT_CONFIG_VALUE_{i}"), v);
        }
        c
    }

    pub fn run(&self, args: &[&str], input: &[u8], envs: &[(&str, &Path)]) -> Res<Vec<u8>> {
        let (code, out, err) = self.raw(args, input, envs)?;
        if code == Some(0) {
            Ok(out)
        } else {
            Err(format!("git {}: {}", args[0], err.trim()))
        }
    }

    pub fn raw(&self, args: &[&str], input: &[u8], envs: &[(&str, &Path)]) -> Res<(Option<i32>, Vec<u8>, String)> {
        let mut c = self.command(args);
        c.envs(envs.iter().copied());
        run_limited(&mut c, input, Duration::from_secs(120))
    }

    pub fn head(&self) -> Res<String> {
        self.run(&["rev-parse", "--verify", "HEAD^{commit}"], &[], &[]).and_then(text).map_err(|_| "아직 커밋이 없는 저장소입니다. 첫 커밋을 만든 뒤 다시 실행하세요".into())
    }

    pub fn dirty(&self) -> Res<bool> {
        Ok(!self.run(&["status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=all"], &[], &[])?.is_empty())
    }

    pub fn tree(&self, commit: &str) -> Res<Vec<Entry>> {
        let out = self.run(&["ls-tree", "-r", "-z", "--full-tree", commit], &[], &[])?;
        out.split(|b| *b == 0)
            .filter(|r| !r.is_empty())
            .map(|r| {
                let r = std::str::from_utf8(r).map_err(|_| "UTF-8이 아닌 파일 이름은 지원하지 않습니다")?;
                let (meta, path) = r.split_once('\t').ok_or("파일 목록을 해석할 수 없습니다")?;
                let m: Vec<_> = meta.split(' ').collect();
                match m[..] {
                    [mode, _, oid] => Ok(Entry { mode: mode.into(), oid: oid.into(), path: path.into() }),
                    _ => Err("파일 목록을 해석할 수 없습니다".to_string()),
                }
            })
            .collect()
    }

    /// 커밋의 맨 위 폴더에 있는 항목 하나. 저장소 전체 목록을 만들지 않는다.
    pub fn entry(&self, commit: &str, name: &str) -> Res<Option<Entry>> {
        let out = self.run(&["ls-tree", "-z", commit, "--", name], &[], &[])?;
        for r in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let r = std::str::from_utf8(r).map_err(|_| "파일 목록을 해석할 수 없습니다")?;
            let (meta, path) = r.split_once('\t').ok_or("파일 목록을 해석할 수 없습니다")?;
            if let ([mode, _, oid], true) = (&meta.split(' ').collect::<Vec<_>>()[..], path == name) {
                return Ok(Some(Entry { mode: mode.to_string(), oid: oid.to_string(), path: path.into() }));
            }
        }
        Ok(None)
    }

    /// 파일 크기. 내용을 한 번에 얼마나 읽을지 정할 때 쓴다.
    pub fn sizes(&self, oids: &[&str]) -> Res<Vec<u64>> {
        let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
        let out = text(self.run(&["cat-file", "--batch-check"], input.as_bytes(), &[])?)?;
        let lines: Vec<&str> = out.lines().collect();
        if lines.len() != oids.len() {
            return Err("파일 크기를 읽을 수 없습니다".into());
        }
        lines
            .iter()
            .map(|l| match l.split(' ').collect::<Vec<_>>()[..] {
                [_, "blob", n] => n.parse().map_err(|_| format!("파일 크기를 읽을 수 없습니다: {l}")),
                _ => Err(format!("파일 크기를 읽을 수 없습니다: {l}")),
            })
            .collect()
    }

    /// 여러 파일의 내용을 한 번에 읽는다. 줄바꿈 변환이나 필터를 거치지 않은 원래 내용이다.
    pub fn blobs(&self, oids: &[&str]) -> Res<Vec<Vec<u8>>> {
        let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
        let out = self.run(&["cat-file", "--batch"], input.as_bytes(), &[])?;
        parse_batch_blobs(&out, oids)
    }

    /// `verideck`이라는 브랜치가 있으면 `verideck/<작업>` 브랜치를 만들 수 없다.
    pub fn blocks_our_branches(&self) -> Res<bool> {
        let all = text(self.run(&["for-each-ref", "--format=%(refname)", "refs/heads"], &[], &[])?)?;
        Ok(all.lines().any(|l| l.eq_ignore_ascii_case("refs/heads/verideck")))
    }

    /// 새 파일 중 .gitignore에 걸리는 것. 사용자가 작업 중인 폴더가 아니라 작업 사본(`work`)을 기준으로 본다.
    pub fn ignored(&self, work: &Path, paths: &[&str]) -> Res<Vec<String>> {
        if paths.is_empty() {
            return Ok(vec![]);
        }
        let input: Vec<u8> = paths.iter().flat_map(|p| format!("./{p}\0").into_bytes()).collect();
        let dir = PathBuf::from(text(self.run(&["rev-parse", "--absolute-git-dir"], &[], &[])?)?);
        let there = Repo { root: work.into(), off: self.off.clone() };
        match there.raw(&["check-ignore", "-z", "--stdin", "--no-index"], &input, &[("GIT_DIR", &dir), ("GIT_WORK_TREE", work)])? {
            (Some(0 | 1), out, _) => {
                Ok(out.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p.strip_prefix(b"./").unwrap_or(p)).into_owned()).collect())
            }
            (_, _, e) => Err(format!("git check-ignore: {}", e.trim())),
        }
    }

    /// 새 브랜치에 커밋한다. 별도 색인만 쓰므로 열어 둔 폴더와 스테이징 상태는 바뀌지 않는다.
    /// `files`: 경로, 모드(삭제는 None), 내용.
    pub fn commit(&self, base: &str, branch: &str, files: &[(String, Option<String>, Vec<u8>)], message: &str, index: &Path) -> Res<String> {
        self.commit_onto(base, branch, None, files, message, index)
    }

    /// 지정한 부모 커밋 위에 새 커밋을 쌓고 `expected_old_tip` 기준으로 원자적으로 브랜치를 갱신한다.
    /// `expected_old_tip`이 `None`이면 새 브랜치 생성(이전 값 0 OID)으로 간주한다.
    pub fn commit_onto(&self, parent: &str, branch: &str, expected_old_tip: Option<&str>, files: &[(String, Option<String>, Vec<u8>)], message: &str, index: &Path) -> Res<String> {
        let full = format!("refs/heads/{branch}");
        self.run(&["check-ref-format", &full], &[], &[])?;
        if parent.is_empty() || parent.starts_with('-') {
            return Err("잘못된 부모 커밋 참조입니다".into());
        }
        let parent_oid = text(self.run(&["rev-parse", "--verify", &format!("{parent}^{{commit}}")], &[], &[])?)?;
        let expected_oid = match expected_old_tip {
            None => "0".repeat(parent_oid.len()),
            Some(tip) if tip.is_empty() || tip.starts_with('-') => return Err("잘못된 기준 커밋 참조입니다".into()),
            Some(tip) if tip.len() == parent_oid.len() && tip.bytes().all(|b| b == b'0') => tip.to_string(),
            Some(tip) => text(self.run(&["rev-parse", "--verify", &format!("{tip}^{{commit}}")], &[], &[])?)?,
        };
        let env = [("GIT_INDEX_FILE", index)];
        self.run(&["read-tree", &parent_oid], &[], &env)?;
        let mut info = Vec::new();
        for (path, _, _) in files.iter().filter(|f| f.1.is_none()) {
            info.extend(format!("0 {}\t{path}\0", "0".repeat(parent_oid.len())).bytes());
        }
        for (path, mode, data) in files {
            if let Some(mode) = mode {
                let oid = text(self.run(&["hash-object", "-w", "--no-filters", "--stdin"], data, &[])?)?;
                info.extend(format!("{mode} {oid}\t{path}\0").bytes());
            }
        }
        self.run(&["update-index", "-z", "--index-info"], &info, &env)?;
        let tree = text(self.run(&["write-tree"], &[], &env)?)?;
        if tree == text(self.run(&["rev-parse", &format!("{parent_oid}^{{tree}}")], &[], &[])?)? {
            return Err("커밋할 변경이 없습니다".into());
        }
        // 새 브랜치를 만들다 기록을 저장하지 못하고 중단됐다면 같은 내용의 커밋을 그대로 쓴다.
        if expected_old_tip.is_none()
            && let Ok(old) = self.run(&["rev-parse", "--verify", "--quiet", &full], &[], &[]).and_then(text)
        {
            let same = text(self.run(&["rev-parse", &format!("{old}^{{tree}}"), &format!("{old}^")], &[], &[])?)?;
            return if same == format!("{tree}\n{parent_oid}") { Ok(old) } else { Err(format!("브랜치 {branch}가 이미 있고 내용이 다릅니다")) };
        }
        // 값이 없는 것과 읽다가 실패한 것을 구분한다. 중단됐을 때 다른 이름으로 커밋하지 않기 위해서다.
        let who = |k: &str| match self.raw(&["config", "--get", k], &[], &[])? {
            (Some(0), v, _) => text(v).map(|v| Some(v).filter(|v| !v.is_empty())),
            (Some(1), ..) => Ok(None),
            _ => Err("git 사용자 이름을 읽지 못했습니다".to_string()),
        };
        let (name, mail) = match (who("user.name")?, who("user.email")?) {
            (Some(n), Some(m)) => (n, m),
            _ => ("VeriDeck".into(), "verideck@localhost".into()),
        };
        let (n, m) = (Path::new(&name), Path::new(&mail));
        let ids = [("GIT_AUTHOR_NAME", n), ("GIT_AUTHOR_EMAIL", m), ("GIT_COMMITTER_NAME", n), ("GIT_COMMITTER_EMAIL", m)];
        let commit = text(self.run(&["commit-tree", &tree, "-p", &parent_oid], message.as_bytes(), &ids)?)?;
        if stopping() {
            return Err("사용자가 중단했습니다".into());
        }
        self.run(&["update-ref", &full, &commit, &expected_oid], &[], &[])?;
        Ok(commit)
    }

    /// 두 커밋 사이에 바뀐 파일 목록.
    pub fn changed_files(&self, from: &str, to: &str) -> Res<Vec<Changed>> {
        let out = self.run(
            &["diff", "--raw", "--no-abbrev", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", "--no-color", valid_commit(from)?, valid_commit(to)?, "--"],
            &[],
            &[],
        )?;
        let bad = || "바뀐 파일 목록을 해석할 수 없습니다".to_string();
        let fields: Vec<&[u8]> = out.split(|b| *b == 0).filter(|f| !f.is_empty()).collect();
        fields
            .chunks(2)
            .map(|pair| {
                let [meta, path] = pair else { return Err(bad()) };
                let meta = std::str::from_utf8(meta).map_err(|_| bad())?;
                let path = std::str::from_utf8(path).map_err(|_| "UTF-8이 아닌 파일 이름은 지원하지 않습니다")?;
                let oid = |s: &str| s.bytes().any(|b| b != b'0').then(|| s.to_string());
                match meta.split(' ').collect::<Vec<_>>()[..] {
                    [_, _, a, b, _] => Ok(Changed { path: path.into(), from: oid(a), to: oid(b) }),
                    _ => Err(bad()),
                }
            })
            .collect()
    }

    /// 사용자의 작업 폴더에 있는 파일을 커밋하면 얻을 ID. 줄바꿈 설정이 달라도 같은 내용이면 같다. 파일이 없으면 없다.
    pub fn disk_oid(&self, path: &str) -> Res<Option<String>> {
        let file = self.root.join(path);
        match file.symlink_metadata() {
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
            Err(e) => Err(format!("{}: {e}", file.display())),
            // 폴더나 링크는 어느 파일과도 같지 않다.
            Ok(m) if !m.is_file() => Ok(Some(String::new())),
            Ok(_) => {
                let data = fs::read(&file).ctx(file.display())?;
                self.run(&["-c", "core.safecrlf=false", "hash-object", &format!("--path={path}"), "--stdin"], &data, &[]).and_then(text).map(Some)
            }
        }
    }

    /// 두 커밋 사이에서 `files`가 바뀐 내용을 바이너리까지 담은 패치로 만든다. 사용자의 diff 설정은 따르지 않는다.
    pub fn diff_commits(&self, from: &str, to: &str, files: &[String]) -> Res<Vec<u8>> {
        let only: Vec<String> = files.iter().map(|f| format!(":(literal){f}")).collect();
        let mut args = vec!["diff", "--binary", "-U3", "--src-prefix=a/", "--dst-prefix=b/", "--no-renames", "--no-ext-diff", "--no-textconv", "--no-color"];
        args.extend([valid_commit(from)?, valid_commit(to)?, "--"]);
        args.extend(only.iter().map(String::as_str));
        self.run(&args, &[], &[])
    }

    /// `HEAD`와 색인을 건드리지 않고 작업 트리에만 패치를 적용하거나 되돌린다. 먼저 `--check`로 검사해 실패 시 작업 트리를 그대로 둔다.
    pub fn apply_patch_unstaged(&self, patch: &[u8], undo: bool) -> Res<()> {
        if patch.is_empty() {
            return Ok(());
        }
        let way: &[&str] = if undo { &["apply", "-R", "--whitespace=nowarn"] } else { &["apply", "--whitespace=nowarn"] };
        self.run(&[way, &["--check", "-"]].concat(), patch, &[])?;
        self.run(&[way, &["-"]].concat(), patch, &[]).map(drop)
    }
}

/// 두 커밋 사이에 바뀐 파일 하나. 그 커밋에 파일이 없으면 ID가 없다.
pub struct Changed {
    pub path: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

fn valid_commit(c: &str) -> Res<&str> {
    if c.is_empty() || c.starts_with('-') {
        return Err("잘못된 커밋 참조입니다".into());
    }
    Ok(c)
}

/// 환경 변수와 훅/속성/외부 diff를 모두 차단한 안전한 `git diff --no-index` 실행.
pub fn diff_no_index(dir: &Path, left: &str, right: &str) -> Res<(Option<i32>, Vec<u8>, String)> {
    diff_no_index_with_context(dir, left, right, None)
}

fn diff_no_index_with_context(dir: &Path, left: &str, right: &str, context_lines: Option<usize>) -> Res<(Option<i32>, Vec<u8>, String)> {
    let mut c = Command::new(crate::platform::git_binary());
    let null_dev = crate::platform::null_device();
    let hooks_arg = format!("core.hooksPath={null_dev}");
    let attrs_arg = format!("core.attributesFile={null_dev}");
    for (k, _) in env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("GIT_")) {
        c.env_remove(k);
    }
    c.args(["-c", &hooks_arg, "-c", "core.quotePath=false", "-c", &attrs_arg, "--no-pager", "diff", "--no-index", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames"]);
    let ctx_arg = context_lines.map(|n| format!("-U{n}"));
    if let Some(ref arg) = ctx_arg {
        c.arg(arg);
    }
    c.args(["--", left, right])
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir));
    run_limited(&mut c, &[], Duration::from_secs(30))
}

/// 단일 파일 쌍(추가·수정·삭제)에 대해 헤더를 `--- a/{label_path}` / `+++ b/{label_path}`로 정규화한 통합 diff를 만든다.
pub fn diff_pair_unified(old_file: Option<&Path>, new_file: Option<&Path>, label_path: &str, context_lines: usize) -> Res<String> {
    if old_file.is_none() && new_file.is_none() {
        return Ok(String::new());
    }
    let tmp = DiffTempDir::new()?;
    let empty = tmp.path().join("empty");
    if old_file.is_none() || new_file.is_none() {
        fs::write(&empty, []).ctx("임시 빈 파일 생성")?;
    }
    let resolve = |p: Option<&Path>| -> Res<String> {
        match p {
            Some(path) => {
                let abs = if path.is_absolute() { path.to_path_buf() } else { env::current_dir().ctx("현재 폴더")?.join(path) };
                Ok(abs.to_string_lossy().into_owned())
            }
            None => Ok(empty.to_string_lossy().into_owned()),
        }
    };
    let left = resolve(old_file)?;
    let right = resolve(new_file)?;
    let (code, stdout, stderr) = diff_no_index_with_context(tmp.path(), &left, &right, Some(context_lines))?;
    match code {
        Some(0) => Ok(String::new()),
        Some(1) => {
            let raw = String::from_utf8_lossy(&stdout);
            Ok(normalize_pair_headers(&raw, label_path, old_file.is_none(), new_file.is_none()))
        }
        _ => Err(format!("git diff: {}", stderr.trim())),
    }
}

fn normalize_pair_headers(raw: &str, label_path: &str, is_added: bool, is_deleted: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_hunk = false;
    let mut saw_mode = false;
    for line in raw.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        let ending = &line[bare.len()..];
        if in_hunk {
            out.push_str(line);
            continue;
        }
        if bare.starts_with("@@ ") {
            in_hunk = true;
            out.push_str(line);
        } else if bare.starts_with("diff --git ") {
            out.push_str(&format!("diff --git a/{label_path} b/{label_path}{ending}"));
        } else if bare.starts_with("new file mode ") || bare.starts_with("deleted file mode ") {
            saw_mode = true;
            out.push_str(line);
        } else if bare.starts_with("index ") {
            if !saw_mode && is_added {
                out.push_str(&format!("new file mode 100644{ending}"));
            } else if !saw_mode && is_deleted {
                out.push_str(&format!("deleted file mode 100644{ending}"));
            }
            out.push_str(line);
        } else if bare.starts_with("--- ") {
            out.push_str(&format!("--- a/{label_path}{ending}"));
        } else if bare.starts_with("+++ ") {
            out.push_str(&format!("+++ b/{label_path}{ending}"));
        } else {
            out.push_str(line);
        }
    }
    out
}

fn hunk_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(.*)$").expect("hunk header regex"))
}

/// 단일 파일 통합 diff에서 `@@` hunk 목록과 추가/삭제 줄 수, 잘림 여부를 순수 Rust로 파싱한다.
/// 줄 수는 `max_lines`를 넘어 보여 주지 않는 부분까지 센다.
pub fn parse_unified_diff_hunks(patch: &str, max_lines: usize) -> (Vec<DiffHunk>, usize, usize, bool) {
    let re = hunk_header_re();
    let mut hunks = Vec::<DiffHunk>::new();
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut emitted = 0usize;
    let mut truncated = false;
    let mut old_cur = 0usize;
    let mut new_cur = 0usize;
    let mut in_hunk = false;

    // `lines()`는 줄 끝의 CR을 버려 CRLF만 바뀐 줄이 똑같아 보이게 한다.
    for line in patch.split('\n') {
        if let Some(caps) = re.captures(line) {
            in_hunk = true;
            if emitted >= max_lines {
                truncated = true;
                continue;
            }
            let old_start = caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(0);
            let old_count = caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(1);
            let new_start = caps.get(3).and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(0);
            let new_count = caps.get(4).and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(1);
            old_cur = old_start;
            new_cur = new_start;
            hunks.push(DiffHunk { header: line.to_string(), old_start, old_count, new_start, new_count, lines: Vec::new() });
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.starts_with('\\') {
            continue;
        }
        let (kind, rest) = if let Some(rest) = line.strip_prefix(' ') {
            (DiffLineKind::Context, rest)
        } else if let Some(rest) = line.strip_prefix('-') {
            (DiffLineKind::Del, rest)
        } else if let Some(rest) = line.strip_prefix('+') {
            (DiffLineKind::Add, rest)
        } else {
            continue;
        };
        match kind {
            DiffLineKind::Add => additions += 1,
            DiffLineKind::Del => deletions += 1,
            DiffLineKind::Context => {}
        }
        if emitted >= max_lines {
            truncated = true;
            continue;
        }
        let item = match kind {
            DiffLineKind::Context => {
                let item = DiffLine { kind, old_line: Some(old_cur), new_line: Some(new_cur), text: rest.to_string() };
                old_cur += 1;
                new_cur += 1;
                item
            }
            DiffLineKind::Del => {
                let item = DiffLine { kind, old_line: Some(old_cur), new_line: None, text: rest.to_string() };
                old_cur += 1;
                item
            }
            DiffLineKind::Add => {
                let item = DiffLine { kind, old_line: None, new_line: Some(new_cur), text: rest.to_string() };
                new_cur += 1;
                item
            }
        };
        if let Some(h) = hunks.last_mut() {
            h.lines.push(item);
            emitted += 1;
        }
    }
    (hunks, additions, deletions, truncated)
}

/// 줄 목록만 봐서는 알 수 없는 변경을 쉬운 말로 적는다. `patch`는 파일 하나의 통합 diff다.
pub(crate) fn change_notes(patch: &str, kind: &str) -> Vec<String> {
    let (mut old_mode, mut new_mode) = ("", "");
    let mut last = ' ';
    let (mut old_open, mut new_open) = (false, false);
    // (CRLF로 끝나는 줄, 전체 줄). 엄격 보드의 글은 CR이 이미 보이는 글자로 바뀌어 있다.
    let (mut del, mut add) = ((0usize, 0usize), (0usize, 0usize));
    let mut in_hunk = false;
    for line in patch.split('\n') {
        if line.starts_with("@@ ") {
            in_hunk = true;
        } else if !in_hunk {
            if let Some(m) = line.strip_prefix("old mode ") {
                old_mode = m;
            } else if let Some(m) = line.strip_prefix("new mode ").or_else(|| line.strip_prefix("new file mode ").filter(|_| new_mode.is_empty())) {
                new_mode = m;
            }
        } else if let Some(c) = line.chars().next() {
            let crlf = usize::from(line.ends_with('\r') || line.ends_with("\\u{d}"));
            match c {
                '\\' => {
                    old_open |= last != '+';
                    new_open |= last != '-';
                }
                '-' => del = (del.0 + crlf, del.1 + 1),
                '+' => add = (add.0 + crlf, add.1 + 1),
                _ => {}
            }
            last = c;
        }
    }
    let runs = |mode: &str| mode.trim_end().ends_with("755");
    let mut notes = Vec::new();
    if !in_hunk && kind != "modified" {
        notes.push("내용이 없는 빈 파일입니다.");
    }
    match kind {
        "added" if runs(new_mode) => notes.push("실행할 수 있는 파일로 추가됩니다."),
        "modified" if !runs(old_mode) && runs(new_mode) => notes.push("실행할 수 있는 파일로 바뀝니다(권한 644 → 755)."),
        "modified" if runs(old_mode) && !runs(new_mode) => notes.push("실행할 수 없는 파일로 바뀝니다(권한 755 → 644)."),
        _ => {}
    }
    match (kind, old_open, new_open) {
        ("added", _, true) => notes.push("파일 끝에 줄바꿈이 없습니다."),
        ("modified", false, true) => notes.push("파일 끝의 줄바꿈이 없어집니다."),
        ("modified", true, false) => notes.push("파일 끝에 줄바꿈이 생깁니다."),
        _ => {}
    }
    if del.1 > 0 && add.1 > 0 {
        if del.0 == del.1 && add.0 == 0 {
            notes.push("줄바꿈 방식이 CRLF에서 LF로 바뀐 줄이 있습니다.");
        } else if del.0 == 0 && add.0 == add.1 {
            notes.push("줄바꿈 방식이 LF에서 CRLF로 바뀐 줄이 있습니다.");
        }
    }
    notes.into_iter().map(str::to_string).collect()
}

/// 다중 파일 통합 diff를 `diff --git ` 경계로만 분할하여 파일별 `DiffFilePatch` 목록을 만든다.
/// 내용을 다 담을 수 없어도 파일은 빠뜨리지 않고 `truncated`로 알린다.
pub fn parse_multi_file_unified_diff(patch: &str, max_lines_per_file: usize, max_total_bytes: usize) -> Vec<DiffFilePatch> {
    let mut sections = Vec::<String>::new();
    let mut current: Option<String> = None;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            if let Some(sec) = current.take() {
                sections.push(sec);
            }
            current = Some(line.to_string());
        } else if let Some(ref mut sec) = current {
            sec.push_str(line);
        }
    }
    if let Some(sec) = current {
        sections.push(sec);
    }

    let mut out = Vec::new();
    for sec in sections {
        let mut kind = "modified".to_string();
        let mut old_path: Option<String> = None;
        let mut new_path: Option<String> = None;
        let mut fallback_path: Option<String> = None;
        let mut binary = false;

        for line in sec.lines() {
            if line.starts_with("@@ ") {
                break;
            }
            if let Some(rest) = line.strip_prefix("diff --git ") {
                fallback_path = parse_diff_git_path(rest);
            } else if line.starts_with("new file mode ") {
                kind = "added".to_string();
            } else if line.starts_with("deleted file mode ") {
                kind = "deleted".to_string();
            } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                binary = true;
            } else if let Some(rest) = line.strip_prefix("--- ").map(unquote_path) {
                if rest == "/dev/null" {
                    kind = "added".to_string();
                } else if let Some(p) = rest.strip_prefix("a/") {
                    old_path = Some(p.to_string());
                }
            } else if let Some(rest) = line.strip_prefix("+++ ").map(unquote_path) {
                if rest == "/dev/null" {
                    kind = "deleted".to_string();
                } else if let Some(p) = rest.strip_prefix("b/") {
                    new_path = Some(p.to_string());
                }
            }
        }

        let path = new_path.or(old_path).or(fallback_path).unwrap_or_default();
        out.push(if binary {
            DiffFilePatch { path, kind, binary: true, ..Default::default() }
        } else {
            let (hunks, additions, deletions, cut) = parse_unified_diff_hunks(&sec, max_lines_per_file);
            let notes = change_notes(&sec, &kind);
            let truncated = cut || (hunks.is_empty() && notes.is_empty());
            DiffFilePatch { path, kind, truncated, additions, deletions, notes, hunks, ..Default::default() }
        });
    }
    share_diff_budget(&mut out, max_total_bytes);
    out
}

/// 이름에 빈칸이 있으면 git이 뒤에 붙이는 탭과, 따옴표나 `\`가 있으면 감싸는 따옴표를 벗긴다.
fn unquote_path(s: &str) -> String {
    let s = s.trim_end_matches('\t');
    let Some(inner) = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else { return s.to_string() };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' { chars.next_if(|n| matches!(n, '"' | '\\')).unwrap_or(c) } else { c });
    }
    out
}

fn parse_diff_git_path(rest: &str) -> Option<String> {
    if rest.starts_with('"') {
        return rest.rsplit_once(" \"b/").map(|(_, right)| unquote_path(&format!("\"{right}")));
    }
    if let Some(a_rest) = rest.strip_prefix("a/") {
        if let Some(mid) = a_rest.len().checked_sub(3).map(|n| n / 2)
            && a_rest.is_char_boundary(mid)
            && let Some(right) = a_rest[mid..].strip_prefix(" b/")
        {
            let left = &a_rest[..mid];
            if right == left {
                return Some(left.to_string());
            }
        }
        // 폴더끼리 비교하면 맨 앞의 폴더 이름만 다르다. 파일 이름 안에도 ` b/`가 있을 수 있어 나머지가 같은 자리를 찾는다.
        let below = |p: &str| p.split_once('/').map(|(_, p)| p.to_string());
        let same = a_rest.match_indices(" b/").map(|(i, sep)| (&a_rest[..i], &a_rest[i + sep.len()..])).find(|(l, r)| below(l).is_some() && below(l) == below(r));
        return same.or_else(|| a_rest.rsplit_once(" b/")).map(|(_, right)| right.to_string());
    }
    None
}

/// 한 줄에 보여 줄 최대 크기. 줄바꿈 없이 이어진 파일 하나가 자리를 다 쓰지 않게 한다.
const MAX_SHOWN_LINE_BYTES: usize = 2048;
/// 자리가 모자랄 때도 파일 하나에 이만큼은 준다. 너무 잘게 나누면 아무 파일도 보이지 않는다.
const MIN_FILE_SHARE: usize = 1024;

/// 정해진 크기를 작은 파일부터 나눠 준다. 큰 파일 하나 때문에 다른 파일의 내용이 빠지지 않는다.
pub(crate) fn share_diff_budget(files: &mut [DiffFilePatch], max_bytes: usize) {
    let mut order = Vec::with_capacity(files.len());
    for (i, f) in files.iter_mut().enumerate() {
        for line in f.hunks.iter_mut().flat_map(|h| &mut h.lines).filter(|l| l.text.len() > MAX_SHOWN_LINE_BYTES) {
            line.text = crate::team::context::cap_utf8(&line.text, MAX_SHOWN_LINE_BYTES, "…");
            f.truncated = true;
        }
        order.push((cap_diff_file_patch(f, usize::MAX).0, i));
    }
    order.sort_unstable();
    let mut left = max_bytes;
    for (n, &(_, i)) in order.iter().enumerate() {
        let share = (left / (order.len() - n)).max(MIN_FILE_SHARE).min(left);
        left = left.saturating_sub(cap_diff_file_patch(&mut files[i], share).0);
    }
}

/// 단일 `DiffFilePatch`를 남은 바이트 예산 안으로 자르고 사용량과 상한 도달 여부를 반환한다.
fn cap_diff_file_patch(patch: &mut DiffFilePatch, max_bytes: usize) -> (usize, bool) {
    let mut used = patch.path.len() + patch.kind.len() + patch.owner.as_deref().map_or(0, str::len) + patch.notes.iter().map(String::len).sum::<usize>() + 32;
    if used >= max_bytes {
        if !patch.hunks.is_empty() {
            patch.hunks.clear();
            patch.truncated = true;
        }
        return (max_bytes, true);
    }
    let mut hit_cap = false;
    let mut keep_hunks = 0usize;
    for hunk in &mut patch.hunks {
        let h_cost = hunk.header.len() + 24;
        if used + h_cost > max_bytes {
            patch.truncated = true;
            hit_cap = true;
            break;
        }
        used += h_cost;
        let mut keep_lines = 0usize;
        for line in &hunk.lines {
            let l_cost = line.text.len() + 16;
            if used + l_cost > max_bytes {
                patch.truncated = true;
                hit_cap = true;
                break;
            }
            used += l_cost;
            keep_lines += 1;
        }
        hunk.lines.truncate(keep_lines);
        if keep_lines > 0 {
            keep_hunks += 1;
        }
        if hit_cap {
            break;
        }
    }
    if hit_cap {
        patch.hunks.truncate(keep_hunks);
    }
    (used, hit_cap)
}

fn text(v: Vec<u8>) -> Res<String> {
    let _ = fs::metadata(".");
    Ok(String::from_utf8(v).ctx("git 출력")?.trim_end_matches('\n').to_string())
}

fn parse_batch_blobs(out: &[u8], oids: &[&str]) -> Res<Vec<Vec<u8>>> {
    let mut at = 0usize;
    oids.iter()
        .map(|oid| {
            let bad = || format!("파일 내용을 읽을 수 없습니다: {oid}");
            let rest = out.get(at..).ok_or_else(bad)?;
            let rel_end = rest.iter().position(|b| *b == b'\n').ok_or_else(bad)?;
            let end = at.checked_add(rel_end).ok_or_else(bad)?;
            let head = String::from_utf8_lossy(out.get(at..end).ok_or_else(bad)?);
            let size: usize = match head.split(' ').collect::<Vec<_>>()[..] {
                [_, "blob", n] => n.parse().map_err(|_| bad())?,
                _ => return Err(bad()),
            };
            let start = end.checked_add(1).ok_or_else(bad)?;
            let finish = start.checked_add(size).ok_or_else(bad)?;
            let data = out.get(start..finish).ok_or_else(bad)?.to_vec();
            if out.get(finish) != Some(&b'\n') {
                return Err(bad());
            }
            at = finish.checked_add(1).ok_or_else(bad)?;
            Ok(data)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        fs::write(dir.join("a.txt"), "v0\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        Repo::open(dir).unwrap()
    }

    #[test]
    fn parse_batch_blobs_handles_truncated_or_oob_safely() {
        assert_eq!(parse_batch_blobs(b"oid blob 3\nabc\n", &["oid"]).unwrap(), vec![b"abc".to_vec()]);
        assert!(parse_batch_blobs(b"oid blob 99\nabc", &["oid", "oid2"]).is_err());
        assert!(parse_batch_blobs(b"oid blob 3\nabc", &["oid"]).is_err());
        assert!(parse_batch_blobs(b"oid blob 3\nabc\n", &["oid", "oid2"]).is_err());
    }

    #[test]
    fn commit_onto_stacks_atomically_and_rejects_stale_expected_tip() {
        let d = crate::util::TempDir::new("vd-git-onto");
        let repo_dir = d.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);
        let head = repo.head().unwrap();
        let index = d.join("index");

        let c1 = repo.commit_onto(&head, "verideck/stack-test", None, &[("a.txt".into(), Some("100644".into()), b"v1\n".to_vec())], "turn 1", &index).unwrap();
        let c2 = repo.commit_onto(&c1, "verideck/stack-test", Some(&c1), &[("b.txt".into(), Some("100644".into()), b"b1\n".to_vec())], "turn 2", &index).unwrap();
        let parent2 = text(repo.run(&["rev-parse", &format!("{c2}^")], &[], &[]).unwrap()).unwrap();
        assert_eq!(parent2, c1);
        assert_eq!(repo.head().unwrap(), head);

        // Stale expected_old_tip must fail atomically without moving branch.
        let stale = repo.commit_onto(&c1, "verideck/stack-test", Some(&c1), &[("b.txt".into(), Some("100644".into()), b"b2\n".to_vec())], "stale", &index);
        assert!(stale.is_err());
        let tip = text(repo.run(&["rev-parse", "refs/heads/verideck/stack-test"], &[], &[]).unwrap()).unwrap();
        assert_eq!(tip, c2);
    }

    #[test]
    fn patches_between_commits_reach_only_the_working_tree() {
        let d = crate::util::TempDir::new("vd-git-patch");
        let repo_dir = d.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let repo = init_repo(&repo_dir);
        let head = repo.head().unwrap();
        let index = d.join("index");

        // 사용자의 diff 설정이 패치를 망가뜨리지 않는다.
        repo.run(&["config", "diff.noprefix", "true"], &[], &[]).unwrap();
        let c1 = repo.commit_onto(&head, "verideck/patch-test", None, &[("a.txt".into(), Some("100644".into()), b"v1\n".to_vec())], "turn 1", &index).unwrap();
        let patch = repo.diff_commits(&head, &c1, &["a.txt".into()]).unwrap();
        assert!(!patch.is_empty());
        let moved = repo.changed_files(&head, &c1).unwrap();
        assert!(moved.len() == 1 && moved[0].path == "a.txt" && repo.disk_oid("a.txt").unwrap() == moved[0].from && repo.disk_oid("none/x").unwrap().is_none());

        // Dirty file causes apply_patch_unstaged check failure without modifying worktree.
        fs::write(repo_dir.join("a.txt"), "dirty\n").unwrap();
        assert!(repo.apply_patch_unstaged(&patch, false).is_err());
        assert_eq!(fs::read_to_string(repo_dir.join("a.txt")).unwrap(), "dirty\n");

        // Clean worktree receives unstaged patch while HEAD and index stay unchanged.
        fs::write(repo_dir.join("a.txt"), "v0\n").unwrap();
        repo.apply_patch_unstaged(&patch, false).unwrap();
        assert_eq!(repo.disk_oid("a.txt").unwrap(), moved[0].to);
        assert_eq!(fs::read_to_string(repo_dir.join("a.txt")).unwrap(), "v1\n");
        assert_eq!(repo.head().unwrap(), head);
        let staged = repo.run(&["diff", "--cached", "--name-only"], &[], &[]).unwrap();
        assert!(staged.is_empty());
        repo.apply_patch_unstaged(&patch, true).unwrap();
        assert_eq!(fs::read_to_string(repo_dir.join("a.txt")).unwrap(), "v0\n");
    }

    #[test]
    fn parses_unified_hunks_preserving_dash_lines_and_no_newline() {
        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,4 @@ fn top()
 ctx1
---- old comment
++++ extra
 ctx2
 ctx3
@@ -20,2 +20,2 @@ fn tail()
-old_last
\\ No newline at end of file
+new_last
\\ No newline at end of file
diff --git a/notes.md b/notes.md
new file mode 100644
--- /dev/null
+++ b/notes.md
@@ -0,0 +1,2 @@
+--- header line
+body
";
        let (hunks, adds, dels, trunc) = parse_unified_diff_hunks(patch.split("diff --git a/notes.md").next().unwrap(), 800);
        assert!(!trunc);
        assert_eq!(adds, 2);
        assert_eq!(dels, 2);
        assert_eq!(hunks.len(), 2);

        let h0 = &hunks[0];
        assert_eq!((h0.old_start, h0.old_count, h0.new_start, h0.new_count), (1, 4, 1, 4));
        assert_eq!(h0.lines.len(), 5);
        assert_eq!(h0.lines[1].text, "--- old comment");
        assert_eq!((h0.lines[1].old_line, h0.lines[1].new_line), (Some(2), None));
        assert_eq!(h0.lines[2].text, "+++ extra");
        assert_eq!((h0.lines[2].old_line, h0.lines[2].new_line), (None, Some(2)));
        assert_eq!((h0.lines[3].old_line, h0.lines[3].new_line), (Some(3), Some(3)));

        let h1 = &hunks[1];
        assert_eq!((h1.old_start, h1.old_count, h1.new_start, h1.new_count), (20, 2, 20, 2));
        assert_eq!(h1.lines.len(), 2);
        assert_eq!((h1.lines[0].old_line, h1.lines[0].new_line, h1.lines[0].text.as_str()), (Some(20), None, "old_last"));
        assert_eq!((h1.lines[1].old_line, h1.lines[1].new_line, h1.lines[1].text.as_str()), (None, Some(20), "new_last"));

        let files = parse_multi_file_unified_diff(patch, 800, 64 * 1024);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].kind, "modified");
        assert_eq!(files[1].path, "notes.md");
        assert_eq!(files[1].kind, "added");
        assert_eq!(files[1].hunks[0].lines[0].text, "--- header line");

        // diff_pair_unified handles Added, Modified, Deleted cleanly.
        let d = crate::util::TempDir::new("vd-git-pair");
        let old_f = d.join("old.txt");
        let new_f = d.join("new.txt");
        fs::write(&old_f, "line1\nline2\n").unwrap();
        fs::write(&new_f, "line1\nline2-mod\n").unwrap();
        let added = diff_pair_unified(None, Some(&new_f), "dir/new.txt", 3).unwrap();
        assert!(added.contains("--- a/dir/new.txt\n+++ b/dir/new.txt\n"));
        assert!(added.contains("+line2-mod\n"));
        let deleted = diff_pair_unified(Some(&old_f), None, "dir/old.txt", 3).unwrap();
        assert!(deleted.contains("--- a/dir/old.txt\n+++ b/dir/old.txt\n"));
        assert!(deleted.contains("-line2\n"));
        let modified = diff_pair_unified(Some(&old_f), Some(&new_f), "dir/mod.txt", 3).unwrap();
        assert!(modified.contains("-line2\n+line2-mod\n"));
    }

    #[test]
    fn parses_utf8_diff_git_headers_without_panicking() {
        assert_eq!(parse_diff_git_path("a/가나다라 b/xy"), Some("xy".to_string()));
        assert_eq!(parse_diff_git_path("a/xy b/가나다라"), Some("가나다라".to_string()));
        assert_eq!(parse_diff_git_path("a/가나다라 b/가나다라"), Some("가나다라".to_string()));

        let patch = "\
diff --git a/가나다라 b/xy
Binary files a/가나다라 and b/xy differ
diff --git a/가나다라 b/최종경로.rs
--- a/가나다라
+++ b/최종경로.rs
@@ -1 +1 @@
-old
+new
";
        let files = parse_multi_file_unified_diff(patch, 800, 64 * 1024);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "xy");
        assert!(files[0].binary);
        assert_eq!(files[1].path, "최종경로.rs");
        assert!(!files[1].binary);
        assert_eq!((files[1].additions, files[1].deletions), (1, 1));
    }

    #[test]
    fn folder_diffs_name_every_file_and_explain_odd_changes() {
        let d = crate::util::TempDir::new("vd-git-folders");
        let put = |tree: &str, name: &str, text: &str| {
            let p = d.join(tree).join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            p
        };
        for (name, old, new) in
            [("수정 파일.txt", "v1\n", "v2\n"), ("nonl.txt", "a\nlast", "a\nlast\n"), ("crlf.txt", "x\r\ny\r\n", "x\ny\n"), ("run b/x b/run.sh", "go\n", "go\n")]
        {
            put("base", name, old);
            put("final-1", name, new);
        }
        put("base", "옮기기 전.txt", "same\n");
        put("final-1", "옮긴 뒤.txt", "same\n");
        put("final-1", "empty file.txt", "");
        crate::platform::set_mode(&d.join("final-1/run b/x b/run.sh"), 0o755).unwrap();
        let mut want = vec![
            ("base/옮기기 전.txt", "deleted", (0, 1), vec![]),
            ("final-1/crlf.txt", "modified", (2, 2), vec!["줄바꿈 방식이 CRLF에서 LF로 바뀐 줄이 있습니다."]),
            ("final-1/empty file.txt", "added", (0, 0), vec!["내용이 없는 빈 파일입니다."]),
            ("final-1/nonl.txt", "modified", (1, 1), vec!["파일 끝에 줄바꿈이 생깁니다."]),
            ("final-1/수정 파일.txt", "modified", (1, 1), vec![]),
            ("final-1/옮긴 뒤.txt", "added", (1, 0), vec![]),
        ];
        // Windows에는 실행 권한이 없고 이름에 따옴표를 쓸 수 없다.
        if cfg!(unix) {
            put("final-1", "q\"b\\.txt", "");
            want.push(("final-1/q\"b\\.txt", "added", (0, 0), vec!["내용이 없는 빈 파일입니다."]));
            want.push(("final-1/run b/x b/run.sh", "modified", (0, 0), vec!["실행할 수 있는 파일로 바뀝니다(권한 644 → 755)."]));
        }
        want.sort();

        let (_, raw, _) = diff_no_index(&d, "base", "final-1").unwrap();
        let files = parse_multi_file_unified_diff(&String::from_utf8(raw).unwrap(), 800, 64 * 1024);
        let mut got: Vec<_> =
            files.iter().map(|f| (f.path.as_str(), f.kind.as_str(), (f.additions, f.deletions), f.notes.iter().map(String::as_str).collect::<Vec<_>>())).collect();
        got.sort();
        assert_eq!(got, want);
        assert!(files.iter().all(|f| !f.truncated && !f.binary), "{files:#?}");
    }

    #[test]
    fn one_huge_file_does_not_hide_the_small_ones() {
        let long = "y".repeat(70_000);
        let many: String = (0..2000).map(|i| format!("+new {i}\n")).collect();
        let small = |p: &str| format!("diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}\n@@ -1 +1 @@\n-old\n+IMPORTANT {p}\n");
        let patch = format!(
            "diff --git a/m.js b/m.js\n--- a/m.js\n+++ b/m.js\n@@ -1 +1 @@\n-x\n+{long}\n{}diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2000 @@\n{many}{}",
            small("n.rs"),
            small("z.rs")
        );
        let files = parse_multi_file_unified_diff(&patch, 800, 8 * 1024);
        assert_eq!(
            files.iter().map(|f| (f.path.as_str(), f.additions, f.deletions, f.truncated)).collect::<Vec<_>>(),
            [("m.js", 1, 1, true), ("n.rs", 1, 1, false), ("new.txt", 2000, 0, true), ("z.rs", 1, 1, false)]
        );
        assert_eq!(files[3].hunks[0].lines[1].text, "IMPORTANT z.rs");
        let shown = &files[0].hunks[0].lines[1].text;
        assert!(shown.len() <= MAX_SHOWN_LINE_BYTES && shown.ends_with("y…"), "{}", shown.len());
        assert!(!files[2].hunks[0].lines.is_empty());

        // 무엇이 바뀌었는지 풀어 쓰지 못한 파일은 다 보여 준 것으로 치지 않는다.
        assert!(parse_multi_file_unified_diff("diff --git a/x b/x\nstrange header\n", 800, 8 * 1024)[0].truncated);

        // 자리가 아무리 모자라도 파일 이름과 줄 수는 남는다.
        let crowd: String = (0..100).map(|i| small(&format!("f{i}.rs"))).collect();
        let files = parse_multi_file_unified_diff(&crowd, 800, 4 * 1024);
        assert_eq!(files.len(), 100);
        assert!(files.iter().all(|f| (f.additions, f.deletions) == (1, 1) && f.truncated == f.hunks.is_empty()));
        let shown = files.iter().filter(|f| !f.truncated).count();
        assert!(shown > 10 && shown < 100, "{shown}");
    }

    #[test]
    fn parses_omitted_hunk_counts_and_truncates_counts_exactly() {
        let omitted = "\
@@ -1 +1 @@
-old
+new
";
        let (hunks, adds, dels, trunc) = parse_unified_diff_hunks(omitted, 10);
        assert!(!trunc);
        assert_eq!(hunks.len(), 1);
        assert_eq!((hunks[0].old_start, hunks[0].old_count, hunks[0].new_start, hunks[0].new_count), (1, 1, 1, 1));
        assert_eq!((adds, dels), (1, 1));

        let exact_no_nl = "\
@@ -1 +1 @@
-d1
+a1
\\ No newline at end of file
";
        let (hunks_exact, adds_exact, dels_exact, trunc_exact) = parse_unified_diff_hunks(exact_no_nl, 2);
        assert!(!trunc_exact);
        assert_eq!(hunks_exact[0].lines.len(), 2);
        assert_eq!((adds_exact, dels_exact), (1, 1));

        let (hunks_one, adds_one, dels_one, trunc_one) = parse_unified_diff_hunks(omitted, 1);
        assert!(trunc_one);
        assert_eq!(hunks_one[0].lines.len(), 1);
        assert_eq!((adds_one, dels_one), (1, 1), "보이지 않는 줄도 세야 함");

        let multi = "\
@@ -1,2 +1,2 @@
-d1
+a1
+a2
-d2
";
        let (hunks_two, adds_two, dels_two, trunc_two) = parse_unified_diff_hunks(multi, 2);
        assert!(trunc_two);
        assert_eq!(hunks_two[0].lines.len(), 2);
        assert_eq!((adds_two, dels_two), (2, 2));
    }
}
