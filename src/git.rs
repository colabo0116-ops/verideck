//! 원본 저장소에 쓰는 Git 명령. 저장소에 심어진 훅이나 감시 명령이 실행되지 않게 한다.
use crate::util::{run_limited, stopping, Ctx, Res};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{env, fs};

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
        let p = p.canonicalize().ctx(p.display())?;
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
        let full = format!("refs/heads/{branch}");
        self.run(&["check-ref-format", &full], &[], &[])?;
        let env = [("GIT_INDEX_FILE", index)];
        self.run(&["read-tree", base], &[], &env)?;
        let mut info = Vec::new();
        for (path, _, _) in files.iter().filter(|f| f.1.is_none()) {
            info.extend(format!("0 {}\t{path}\0", "0".repeat(base.len())).bytes());
        }
        for (path, mode, data) in files {
            if let Some(mode) = mode {
                let oid = text(self.run(&["hash-object", "-w", "--no-filters", "--stdin"], data, &[])?)?;
                info.extend(format!("{mode} {oid}\t{path}\0").bytes());
            }
        }
        self.run(&["update-index", "-z", "--index-info"], &info, &env)?;
        let tree = text(self.run(&["write-tree"], &[], &env)?)?;
        if tree == text(self.run(&["rev-parse", &format!("{base}^{{tree}}")], &[], &[])?)? {
            return Err("커밋할 변경이 없습니다".into());
        }
        // 커밋한 직후 기록을 저장하지 못하고 중단됐다면 그 커밋을 그대로 쓴다.
        if let Ok(old) = self.run(&["rev-parse", "--verify", "--quiet", &full], &[], &[]).and_then(text) {
            let same = text(self.run(&["rev-parse", &format!("{old}^{{tree}}"), &format!("{old}^")], &[], &[])?)?;
            return if same == format!("{tree}\n{base}") { Ok(old) } else { Err(format!("브랜치 {branch}가 이미 있고 내용이 다릅니다")) };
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
        let commit = text(self.run(&["commit-tree", &tree, "-p", base], message.as_bytes(), &ids)?)?;
        if stopping() {
            return Err("사용자가 중단했습니다".into());
        }
        // 이전 값을 0으로 주면 같은 이름의 브랜치가 이미 있을 때 실패한다.
        self.run(&["update-ref", &full, &commit, &"0".repeat(base.len())], &[], &[])?;
        Ok(commit)
    }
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

    #[test]
    fn parse_batch_blobs_handles_truncated_or_oob_safely() {
        assert_eq!(parse_batch_blobs(b"oid blob 3\nabc\n", &["oid"]).unwrap(), vec![b"abc".to_vec()]);
        assert!(parse_batch_blobs(b"oid blob 99\nabc", &["oid", "oid2"]).is_err());
        assert!(parse_batch_blobs(b"oid blob 3\nabc", &["oid"]).is_err());
        assert!(parse_batch_blobs(b"oid blob 3\nabc\n", &["oid", "oid2"]).is_err());
    }
}
