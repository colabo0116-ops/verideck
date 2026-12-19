//! 검사에 필요한 패키지를 설치하고, 검사마다 새로 복제해 준다.
//!
//! 인터넷이 열리는 유일한 단계다. 그래서 설치하는 곳에는 패키지 목록만 두고 소스 코드는 두지 않으며,
//! 패키지의 설치 스크립트를 실행하지 않고, 명령도 저장소가 아니라 여기서 정한다.
use crate::platform::{self, Cage, Env};
use crate::proxy::Proxy;
use crate::secrets::{glob, Secrets};
use crate::snapshot::{copy_tree, real_parents, safe_path, Change};
use crate::util::{fold, new_dir, one_line, private_dir, run_limited, say, sha256, tail, Ctx, Res};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use unicode_normalization::UnicodeNormalization;

const NPM_HOSTS: &[&str] = &["registry.npmjs.org"];
const PIP_HOSTS: &[&str] = &["pypi.org", "files.pythonhosted.org"];
const TIMEOUT: Duration = Duration::from_secs(900);
/// 이 기간 동안 쓰지 않은 설치 결과는 지운다.
const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
/// 저장 방식을 바꾸면 올려서 예전 결과를 쓰지 않게 한다.
const FORMAT: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Npm,
    Pip,
}

/// 사용자가 켠 설치 하나. `npm` 또는 `pip:api`처럼 적는다.
#[derive(Debug, Clone)]
pub struct Install {
    kind: Kind,
    /// 저장소 맨 위에서 본 폴더. 맨 위면 빈 글.
    dir: String,
}

type ManifestFn<'a> = &'a dyn Fn(&str) -> Res<Option<Map<String, Value>>>;

impl Install {
    pub fn parse(s: &str) -> Res<Self> {
        let (k, dir) = s.split_once(':').unwrap_or((s, ""));
        let kind = match k {
            "npm" => Kind::Npm,
            "pip" => Kind::Pip,
            _ => return Err(format!("모르는 설치 방식: {s}. npm, pip, npm:<폴더>, pip:<폴더>, none 중에서 고르세요")),
        };
        let dir = dir.trim_end_matches('/');
        if !dir.is_empty() && !safe_path(dir) || s.contains(':') && dir.is_empty() {
            return Err(format!("설치할 폴더는 저장소 안의 경로로 적습니다: {s}"));
        }
        Ok(Install { kind, dir: dir.into() })
    }
    fn name(&self) -> String {
        let k = if self.kind == Kind::Npm { "npm" } else { "pip" };
        if self.dir.is_empty() {
            k.into()
        } else {
            format!("{k}:{}", self.dir)
        }
    }
    fn join(&self, rel: &str) -> String {
        [self.dir.as_str(), rel].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/")
    }
    /// 설치한 명령이 들어가는 폴더.
    fn bin(&self) -> String {
        self.join(if self.kind == Kind::Npm { "node_modules/.bin" } else { ".venv/bin" })
    }
}

/// 저장소에서 뽑은 설치 입력.
#[derive(Debug, Default)]
struct Input {
    /// 설치하는 곳에 놓을 파일.
    files: BTreeMap<String, String>,
    /// 에이전트가 설치 내용을 바꿨는지 비교할 값. 저장소 맨 위에서 본 경로로 적는다.
    /// 우리가 npm, pip과 다르게 읽는 부분이 있어도 속지 않도록, 확실히 무해한 것만 빼고 원문을 비교한다.
    same: BTreeMap<String, String>,
    /// 설치 결과가 생길 수 있는 폴더.
    outputs: BTreeSet<String>,
    /// 같은 저장소의 작업 공간을 잇는 링크(`node_modules/x`)와 그 폴더, 잠금 파일에 적힌 명령.
    links: Vec<(String, String, Value)>,
    notes: Vec<String>,
    count: usize,
}

/// 링크를 따라가지 않고 읽는다.
fn read(tree: &Path, rel: &str) -> Res<Option<String>> {
    let mut at = tree.to_path_buf();
    let parts: Vec<_> = rel.split('/').collect();
    for (i, c) in parts.iter().enumerate() {
        at.push(c);
        match at.symlink_metadata() {
            Ok(m) if if i + 1 < parts.len() { m.is_dir() } else { m.is_file() } => {}
            Ok(_) => return Err(format!("일반 파일이 아니거나 링크를 지나는 경로입니다: {rel}")),
            Err(_) => return Ok(None),
        }
    }
    String::from_utf8(fs::read(&at).ctx(rel)?).map(Some).map_err(|_| format!("{rel}이(가) UTF-8이 아닙니다. UTF-8로 다시 저장해 커밋하세요"))
}

impl Install {
    fn input(&self, tree: &Path) -> Res<Input> {
        match self.kind {
            Kind::Npm => self.npm(tree),
            Kind::Pip => self.pip(tree),
        }
        .map_err(|e| format!("패키지 설치({}): {e}", self.name()))
    }

    fn npm(&self, tree: &Path) -> Res<Input> {
        const FIELDS: &[&str] = &[
            "name",
            "version",
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
            "peerDependenciesMeta",
            "bundleDependencies",
            "bundledDependencies",
            "overrides",
            "workspaces",
            "os",
            "cpu",
            "libc",
            "devEngines",
        ];
        let manifest = |rel: &str| -> Res<Option<Map<String, Value>>> {
            let p = self.join(rel);
            let Some(text) = read(tree, &p)? else { return Ok(None) };
            let mut v: Map<String, Value> = serde_json::from_str(text.trim_start_matches('\u{feff}')).ctx(&p)?;
            // 우리는 실행하지 않지만 사용자가 `npm ci`를 하면 실행되어 설치 내용을 바꿀 수 있다. 비교만 한다.
            let run: BTreeMap<String, Value> = v
                .get("scripts")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter(|(k, _)| {
                    matches!(
                        k.as_str(),
                        "preinstall"
                            | "install"
                            | "postinstall"
                            | "prepublish"
                            | "preprepare"
                            | "prepare"
                            | "postprepare"
                            | "predependencies"
                            | "dependencies"
                            | "postdependencies"
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            v.retain(|k, _| FIELDS.contains(&k.as_str()));
            if !run.is_empty() {
                v.insert("scripts".into(), json!(run));
            }
            Ok(Some(v))
        };
        // 항목의 순서는 뜻이 없으므로 맞춘다. overrides만 npm이 적힌 순서대로 읽으므로 그대로 둔다.
        let text = |v: &Map<String, Value>| {
            let sorted: BTreeMap<_, _> = v
                .iter()
                .map(|(k, v)| {
                    (
                        k,
                        match v.as_object().filter(|_| k != "overrides") {
                            Some(o) => json!(o.iter().collect::<BTreeMap<_, _>>()),
                            None => v.clone(),
                        },
                    )
                })
                .collect();
            serde_json::to_string(&sorted).ctx("package.json")
        };
        let clean = |v: &Map<String, Value>| text(&v.iter().filter(|(k, _)| *k != "scripts").map(|(k, v)| (k.clone(), v.clone())).collect());
        let mut lock = None;
        for n in ["npm-shrinkwrap.json", "package-lock.json"] {
            if lock.is_none() {
                lock = read(tree, &self.join(n))?.map(|t| (n, t));
            }
        }
        let (lock_name, lock) = lock.ok_or("잠금 파일(package-lock.json)이 없어 설치하지 않습니다. `npm install`로 만들어 커밋하세요")?;
        let mut lock: Value = serde_json::from_str(lock.trim_start_matches('\u{feff}')).ctx(lock_name)?;
        // 설치에 쓰지 않는 정보도 몰래 바꾸지 못하게, 비교에는 빼기 전의 것을 쓴다.
        let mut all = lock.clone();
        let top = lock.as_object_mut().ok_or("잠금 파일 형식")?;
        top.shift_remove("dependencies"); // 예전 npm만 읽는 중복 정보
        let packages = top.get_mut("packages").and_then(Value::as_object_mut).ok_or("잠금 파일이 너무 오래된 형식입니다. npm 7 이상에서 `npm install`로 다시 만들어 커밋하세요")?;
        let inside = |k: &str| k.split('/').any(|c| c == "node_modules");
        // npm은 지운 작업 공간을 잠금 파일에 남겨 두기도 한다. 설치하지 않는 것이므로 뺀다.
        let dead: BTreeSet<String> = packages
            .iter()
            .filter(|(k, p)| p["extraneous"] == true && !inside(k) && safe_path(k) && tree.join(self.join(k)).join("package.json").symlink_metadata().is_err())
            .map(|(k, _)| k.clone())
            .collect();
        packages.retain(|k, p| !dead.contains(k) && !(p["link"] == true && p["extraneous"] == true && p["resolved"].as_str().is_some_and(|r| dead.contains(r))));

        let mut out = Input { outputs: BTreeSet::from([self.join("node_modules")]), ..Input::default() };
        let root = manifest("package.json")?.ok_or(format!("{}이(가) 없습니다", self.join("package.json")))?;
        out.files.insert("package.json".into(), clean(&root)?);
        let mut local = BTreeMap::from([(String::new(), root.clone())]);
        let (mut loose, mut scripts) = (0, BTreeSet::new());
        for (path, p) in packages.iter().filter(|(k, _)| !k.is_empty()) {
            let shown = one_line(path);
            if !safe_path(path) {
                return Err(format!("저장소 밖의 폴더를 가리키는 패키지는 지원하지 않습니다: {shown}"));
            }
            let from = p["resolved"].as_str();
            if !inside(path) {
                // 같은 저장소 안의 작업 공간.
                let rel = format!("{path}/package.json");
                let m = manifest(&rel)?.ok_or(format!("잠금 파일에 적힌 {}이(가) 없습니다", self.join(&rel)))?;
                out.files.insert(rel, clean(&m)?);
                local.insert(path.clone(), m);
                out.outputs.insert(self.join(&format!("{path}/node_modules")));
            } else if p["link"] == true {
                match from.filter(|f| packages.contains_key(*f) && !inside(f)) {
                    Some(f) => out.links.push((path.clone(), f.into(), packages[f]["bin"].clone())),
                    None => return Err(format!("저장소 밖의 폴더를 가리키는 패키지는 지원하지 않습니다: {shown}")),
                }
            } else {
                if from.is_some_and(|f| !f.starts_with("https://registry.npmjs.org/")) {
                    return Err(format!("공식 npm 저장소(registry.npmjs.org)에서 받지 않는 패키지는 지원하지 않습니다: {shown}"));
                }
                out.count += 1;
                loose += (p["integrity"].as_str().is_none() && p["inBundle"] != true) as usize;
                if p["hasInstallScript"] == true {
                    scripts.insert(shown.rsplit("node_modules/").next().unwrap_or_default().to_string());
                }
            }
        }
        // 잠금 파일에 없는 작업 공간을 새로 만들면 그 의존성은 설치되지 않은 채로 커밋된다.
        self.check_unlisted_workspaces(&root, tree, &local, &mut out, &manifest, &text)?;
        // 위쪽 폴더가 작업 공간의 뿌리면 npm은 이 폴더의 잠금 파일 대신 그쪽 것을 쓴다. 그러면 여기서 설치한 것과 달라지므로 거부한다.
        self.check_parent_workspaces(tree, &mut out)?;
        // 버전은 다른 패키지가 이름으로 가리킬 때만 설치에 영향을 준다.
        self.record_npm_manifests(tree, lock_name, &mut all, &local, &mut out, &text)?;
        if loose > 0 {
            out.notes.push(format!("잠금 파일에 내용 확인 값(integrity)이 없는 패키지 {loose}개가 있음"));
        }
        if !scripts.is_empty() {
            let more = if scripts.len() > 5 { format!(" 외 {}개", scripts.len() - 5) } else { String::new() };
            out.notes.push(format!(
                "설치 스크립트를 실행하지 않은 패키지: {}{more}. 이 패키지 때문에 검사가 실패할 수 있음",
                scripts.into_iter().take(5).collect::<Vec<_>>().join(", ")
            ));
        }
        out.files.insert(lock_name.into(), serde_json::to_string(&lock).ctx(lock_name)?);
        Ok(out)
    }

    fn check_unlisted_workspaces(
        &self,
        root: &Map<String, Value>,
        tree: &Path,
        local: &BTreeMap<String, Map<String, Value>>,
        out: &mut Input,
        manifest: ManifestFn<'_>,
        text: &dyn Fn(&Map<String, Value>) -> Res<String>,
    ) -> Res<()> {
        for d in workspaces(root, tree, &tree.join(&self.dir))?.0.into_iter().filter(|d| !local.contains_key(d)) {
            let rel = format!("{d}/package.json");
            if let Ok(t) = fs::read(tree.join(self.join(&rel))) {
                let t = String::from_utf8_lossy(&t).into_owned();
                out.same.insert(self.join(&rel), manifest(&rel).ok().flatten().map_or(Ok(t), |m| text(&m))?);
            }
        }
        Ok(())
    }

    fn check_parent_workspaces(&self, tree: &Path, out: &mut Input) -> Res<()> {
        for up in Path::new(&self.dir).ancestors().skip(1) {
            let at = |n: &str| up.join(n).to_string_lossy().into_owned();
            let Some(t) = read(tree, &at("package.json"))? else { continue };
            let here = tree.join(&self.dir).canonicalize().ctx(&self.dir)?;
            let (ours, sure) = match serde_json::from_str::<Map<String, Value>>(t.trim_start_matches('\u{feff}')) {
                Ok(v) => {
                    let (dirs, sure) = workspaces(&v, tree, &tree.join(up))?;
                    (dirs.iter().any(|d| tree.join(up).join(d).canonicalize().is_ok_and(|d| d == here)), sure)
                }
                Err(_) => (true, false),
            };
            if ours && sure {
                let up = up.to_string_lossy();
                let name = if up.is_empty() { "npm".into() } else { format!("npm:{up}") };
                return Err(format!("{}은(는) 위쪽 폴더의 작업 공간이라 npm이 위쪽 잠금 파일을 씁니다. `verideck init`에서 --install {name}(으)로 등록하세요", self.dir));
            }
            if ours {
                for n in ["package.json", "package-lock.json", "npm-shrinkwrap.json", "binding.gyp"] {
                    out.same.extend(read(tree, &at(n))?.map(|t| (at(n), t)));
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_npm_manifests(
        &self,
        tree: &Path,
        lock_name: &str,
        all: &mut Value,
        local: &BTreeMap<String, Map<String, Value>>,
        out: &mut Input,
        text: &dyn Fn(&Map<String, Value>) -> Res<String>,
    ) -> Res<()> {
        let links = &out.links;
        let Some(packages) = all["packages"].as_object() else { return Ok(()) };
        let mut used = BTreeSet::new();
        for p in packages.values().filter_map(Value::as_object).chain(local.values()) {
            for k in ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"] {
                used.extend(p.get(k).and_then(Value::as_object).into_iter().flat_map(|d| d.keys().cloned()));
            }
        }
        let free = |path: &str| {
            let pkg_links = links.iter().filter(|(_, d, _)| d == path).filter_map(|(l, ..)| l.rsplit("node_modules/").next());
            let name = local.get(path).and_then(|m| m.get("name")).and_then(Value::as_str);
            !pkg_links.chain(name.or(path.rsplit('/').next())).any(|n| used.contains(n))
        };
        let mut same = BTreeMap::new();
        for (path, m) in local {
            let mut m = m.clone();
            if free(path) {
                m.shift_remove("version");
            }
            let gyp = self.join(&if path.is_empty() { "binding.gyp".into() } else { format!("{path}/binding.gyp") });
            if let Some(t) = read(tree, &gyp)? {
                same.insert(gyp, t);
            }
            same.insert(self.join(&if path.is_empty() { "package.json".into() } else { format!("{path}/package.json") }), text(&m)?);
        }
        if free("") {
            all.as_object_mut().map(|t| t.shift_remove("version"));
        }
        for (k, p) in all["packages"].as_object_mut().into_iter().flatten() {
            if let (true, Some(p)) = (local.contains_key(k), p.as_object_mut()) {
                let is_free = free(k);
                p.retain(|k, _| !matches!(k.as_str(), "license" | "engines" | "funding") && !(k == "version" && is_free));
                if k.is_empty() {
                    p.shift_remove("bin");
                }
            }
        }
        same.insert(self.join(lock_name), all.to_string());
        out.same.extend(same);
        Ok(())
    }

    fn pip(&self, tree: &Path) -> Res<Input> {
        let first = self.join("requirements.txt");
        if read(tree, &first)?.is_none() {
            return Err(format!("{first}이(가) 없어 설치하지 않습니다"));
        }
        let (mut need, mut limit, mut seen) = (Vec::new(), Vec::new(), BTreeSet::new());
        let mut same = BTreeMap::new();
        requirements(tree, &first, false, &mut need, &mut limit, &mut seen, &mut same)?;
        let mut out = Input { same, outputs: BTreeSet::from([self.join(".venv")]), count: need.len(), ..Input::default() };
        let loose = need.iter().filter(|r| !r.contains("==")).count();
        if loose > 0 {
            out.notes.push(format!("requirements.txt에 버전을 ==로 정하지 않은 패키지 {loose}개가 있어, 설치하는 시점에 따라 버전이 달라질 수 있음"));
        }
        out.files.insert("requirements.txt".into(), need.join("\n") + "\n");
        out.files.insert("constraints.txt".into(), limit.join("\n") + "\n");
        // 예전 pip은 setup.cfg에서 설치할 위치를 읽는다.
        let place = Regex::new(r"(?i)\[\s*(install|global|easy_install)\s*\]").ctx("형식")?;
        for d in Path::new(&self.dir).ancestors() {
            let rel = d.join("setup.cfg").to_string_lossy().into_owned();
            if let Some(t) = read(tree, &rel)?.filter(|t| place.is_match(t)) {
                out.same.insert(rel, t);
            }
        }
        // 하위 폴더에 설치해도 저장소 맨 위까지 올라가며 가장 가까운 것을 따른다.
        let mut at = Some(Path::new(&self.dir));
        let mut version = None;
        while let Some(d) = at.filter(|_| version.is_none()) {
            let rel = d.join(".python-version").to_string_lossy().into_owned();
            version = read(tree, &rel)?.map(|v| (rel, v));
            at = d.parent();
        }
        if let Some((rel, v)) = version {
            let v = v.trim();
            out.same.insert(rel, v.into());
            if !Regex::new(r"^3(\.\d{1,3}){0,2}$").ctx("버전 형식")?.is_match(v) {
                return Err(format!(".python-version은 3.12처럼 적은 것만 지원합니다: {}", one_line(v)));
            }
            out.files.insert(".python-version".into(), v.into());
        }
        Ok(out)
    }
}

/// package.json의 `workspaces` 규칙에 맞을 수 있는 폴더. npm보다 좁게 보면 새 의존성을 놓치므로,
/// 모르는 표기는 모두 맞는 것으로 보고 제외 규칙(`!`)은 쓰지 않는다. 그렇게 넓게 보지 않았으면 참을 함께 돌려준다.
fn workspaces(root: &Map<String, Value>, tree: &Path, dir: &Path) -> Res<(Vec<String>, bool)> {
    let tree = &tree.canonicalize().ctx("작업 공간 찾기")?;
    let list = root.get("workspaces").map(|w| w.get("packages").unwrap_or(w)).and_then(Value::as_array);
    let simple = |r: &str| !r.contains(['(', ')', '|', '{', '}', '[', ']', '!', '\\']) && r.split('/').all(|c| !matches!(c, "" | "." | ".."));
    let (mut all, mut rules) = (false, Vec::new());
    let excludes = list.into_iter().flatten().filter_map(Value::as_str).any(|r| r.starts_with('!'));
    let mut todo: Vec<String> = list.into_iter().flatten().filter_map(Value::as_str).filter(|r| !r.starts_with('!') || r.starts_with("!!")).map(String::from).collect();
    let braces = Regex::new(r"\{([^{}]*,[^{}]*)\}").ctx("형식")?;
    while let Some(r) = todo.pop() {
        if let Some(m) = braces.captures(&r).filter(|_| todo.len() < 1000) {
            let at = m.get(0).map(|m| m.range()).unwrap_or_default();
            todo.extend(m[1].split(',').map(|x| format!("{}{x}{}", &r[..at.start], &r[at.end..])));
            continue;
        }
        let r = r.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
        all |= !simple(r);
        for r in [Some(r), r.strip_suffix("/**")].into_iter().flatten() {
            match glob(r, false) {
                Ok(g) => rules.push(g),
                Err(_) => all = true,
            }
        }
    }
    if rules.is_empty() && !all {
        return Ok((vec![], true));
    }
    let (mut dirs, mut todo) = (Vec::new(), vec![(String::new(), 0)]);
    while let Some((at, links)) = todo.pop() {
        for e in fs::read_dir(dir.join(&at)).ctx("작업 공간 찾기")?.flatten() {
            // npm처럼 폴더를 가리키는 링크도 지나간다. 사본 밖이나 자기 위쪽을 가리키는 것은 뺀다.
            let link = e.file_type().is_ok_and(|t| t.is_symlink());
            if !e.path().is_dir()
                || link && (links == 3 || !e.path().canonicalize().is_ok_and(|p| p.starts_with(tree) && !dir.join(&at).canonicalize().is_ok_and(|at| at.starts_with(p))))
            {
                continue;
            }
            let Some(name) = e.file_name().to_str().filter(|n| *n != "node_modules").map(String::from) else { continue };
            let rel = if at.is_empty() { name } else { format!("{at}/{name}") };
            dirs.push(rel.clone());
            todo.push((rel, links + link as usize));
        }
        if dirs.len() > 200_000 {
            return Err("폴더가 너무 많아 작업 공간을 확인할 수 없습니다".into());
        }
    }
    dirs.retain(|d| all || rules.iter().any(|r| r.is_match(&d.nfc().collect::<String>())));
    Ok((dirs, !all && !excludes))
}

/// 작업 공간이 제공하는 명령. 설치할 때는 소스가 없어 npm이 만들지 못하므로 검사할 사본에서 직접 잇는다.
#[derive(PartialEq)]
struct Bin {
    /// 명령을 둘 폴더(`…/node_modules/.bin`)와 이름.
    at: String,
    name: String,
    /// 그 폴더에서 본 대상과, 저장소 맨 위에서 본 대상.
    to: String,
    file: String,
}
fn bins(i: &Install, input: &Input, tree: &Path) -> Vec<Bin> {
    let mut out = Vec::new();
    for (link, dir, saved) in &input.links {
        // 저장소 맨 위를 가리키면 폴더가 빈 글이다.
        let sub = |f: &str| i.join(&if dir.is_empty() { f.to_string() } else { format!("{dir}/{f}") });
        let Some(m) = read(tree, &sub("package.json")).ok().flatten().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
        let Some(n) = link.rfind("node_modules/").map(|n| n + "node_modules/".len()) else { continue };
        let (parent, package) = link.split_at(n);
        let all: Vec<(String, &Value)> = match &m["bin"] {
            Value::Null => saved.as_object().into_iter().flatten().filter(|_| m["directories"]["bin"].is_string()).map(|(k, v)| (k.clone(), v)).collect(),
            Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), v)).collect(),
            v => vec![(package.rsplit('/').next().unwrap_or_default().into(), v)],
        };
        for (name, file) in all {
            let Some(file) = file.as_str().map(|f| f.trim_start_matches("./")).filter(|f| safe_path(f)) else { continue };
            if safe_path(&name) && !name.contains('/') {
                out.push(Bin { at: i.join(&format!("{parent}.bin")), name, to: format!("../{package}/{file}"), file: sub(file) });
            }
        }
    }
    out
}

/// package.json이 스스로 정하는 패키지와 명령의 이름. 명령 이름은 npm처럼 마지막 부분만 쓴다.
fn own_names(v: &Value, dir: &Path) -> BTreeSet<String> {
    let last = |s: &str| s.rsplit(['/', '\\', ':']).next().unwrap_or_default().to_string();
    let name = v["name"].as_str();
    let mut out: BTreeSet<String> = match &v["bin"] {
        Value::Object(o) => o.keys().map(|k| last(k)).collect(),
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(last).collect(),
        Value::String(_) => name.map(last).into_iter().collect(),
        _ => BTreeSet::new(),
    };
    out.extend(name.map(String::from));
    let mut todo: Vec<PathBuf> =
        v["directories"]["bin"].as_str().map(|d| d.trim_start_matches("./").trim_end_matches('/')).filter(|d| safe_path(d)).map(|d| dir.join(d)).into_iter().collect();
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                todo.push(e.path());
            } else {
                out.insert(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out
}

impl Install {
    /// 설치한 패키지, 모듈, 명령의 이름. 파이썬은 기본 모듈도 넣는다.
    fn names(&self, input: &Input, dir: &Path, outputs: &[String], program: &Path) -> BTreeSet<String> {
        let list =
            |d: &Path| -> Vec<(String, PathBuf)> { fs::read_dir(d).into_iter().flatten().flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect() };
        let mut out = BTreeSet::new();
        if self.kind == Kind::Npm {
            let local: BTreeSet<&str> = input.links.iter().filter_map(|(l, ..)| l.rsplit("node_modules/").next()).collect();
            for n in 0..outputs.len() {
                for (name, p) in list(&dir.join(n.to_string())) {
                    if name == ".bin" {
                        out.extend(list(&p).into_iter().map(|(n, _)| n));
                    } else if name.starts_with('@') {
                        out.extend(list(&p).into_iter().map(|(n, _)| format!("{name}/{n}")));
                    } else {
                        out.insert(name);
                    }
                }
            }
            out.retain(|n| !local.contains(n.as_str()));
            return out;
        }
        let code = "import os,sys;d=os.path.dirname(os.__file__);print(*sys.builtin_module_names,*os.listdir(d),*os.listdir(d+'/lib-dynload'),sep='\\n')";
        if let Ok((_, o, _)) = run_limited(Command::new(program).args(["-I", "-c", code]).env_clear().env("PATH", "/usr/bin:/bin"), &[], Duration::from_secs(20)) {
            out.extend(String::from_utf8_lossy(&o).lines().map(String::from));
        }
        for (_, lib) in list(&dir.join("0/lib")) {
            for (name, p) in list(&lib.join("site-packages")) {
                // __init__.py가 없는 폴더는 여러 패키지가 나누어 쓰므로 안쪽 이름도 본다.
                if p.is_dir() && !name.ends_with("-info") && !p.join("__init__.py").exists() {
                    out.extend(list(&p).into_iter().map(|(n, _)| format!("{name}/{n}")));
                }
                out.insert(name);
            }
        }
        // 흔한 폴더 이름은 패키지에 섞여 들어오기도 해서 뺀다.
        out.iter().map(|n| n.split('.').next().unwrap_or_default().to_string()).filter(|n| !matches!(n.as_str(), "" | "test" | "tests" | "docs" | "examples" | "scripts")).collect()
    }
}

/// requirements 파일을 이름과 버전만 남은 목록으로 편다. 다른 곳에서 받거나 코드를 실행하게 하는 줄은 거부한다.
fn requirements(
    tree: &Path,
    path: &str,
    limits: bool,
    need: &mut Vec<String>,
    limit: &mut Vec<String>,
    seen: &mut BTreeSet<(String, bool)>,
    same: &mut BTreeMap<String, String>,
) -> Res<()> {
    if !seen.insert((path.into(), limits)) {
        return Ok(());
    }
    let text = read(tree, path)?.ok_or(format!("{path}이(가) 없습니다"))?;
    same.insert(path.into(), text.clone());
    // pip은 앞의 두 줄에서 파일의 인코딩을 정한다. 다르게 읽으면 주석에 패키지를 숨길 수 있다.
    let coding = Regex::new(r"coding[:=]\s*([-\w.]+)").ctx("형식")?;
    if text
        .trim_start_matches('\u{feff}')
        .split(['\n', '\r'])
        .take(3)
        .filter(|l| l.trim_start().starts_with('#'))
        .filter_map(|l| coding.captures(l))
        .any(|m| !matches!(m[1].to_lowercase().as_str(), "utf-8" | "utf8" | "utf_8"))
    {
        return Err(format!("{path}에 인코딩 지정이 있습니다. UTF-8만 지원합니다"));
    }
    let comment = Regex::new(r"(^|\s)#.*$").ctx("형식")?;
    let file = Regex::new(r"^(?:(-r|-c)\s*|(--requirement|--constraint)(?:=|\s+))([\w.][\w./-]*)$").ctx("형식")?;
    let index = Regex::new(r"^(-i|--index-url)[\s=]+https://pypi\.org/simple/?$").ctx("형식")?;
    let package = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*\s*(\[[A-Za-z0-9._,\s-]*\])?\s*\(?[A-Za-z0-9.,*+!=<>~\s_-]*\)?\s*(;[^;]*)?$").ctx("형식")?;
    let hash = Regex::new(r"\s--hash[=\s]+[a-z0-9]+:[0-9a-f]+(?:\s|$)").ctx("형식")?;
    // pip은 보이지 않는 줄바꿈 문자도 줄바꿈으로 읽는다. 우리와 다르게 나뉘지 않도록 거부한다.
    if let Some(c) = text.replace("\r\n", "\n").chars().find(|c| matches!(c, '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}')) {
        return Err(format!("{path}에 쓸 수 없는 문자가 있습니다: {}", c.escape_unicode()));
    }
    // pip과 같게, 주석만 있는 줄의 역슬래시는 다음 줄과 잇지 않는다.
    let (mut lines, mut part) = (Vec::new(), String::new());
    for l in text.trim_start_matches('\u{feff}').lines() {
        match l.strip_suffix('\\').filter(|_| !l.trim_start().starts_with('#')) {
            Some(l) => part += l,
            None => lines.push(std::mem::take(&mut part) + if l.starts_with('#') { " " } else { "" } + l),
        }
    }
    lines.push(part);
    for line in &lines {
        let line = comment.replace(line, "");
        let line = line.trim();
        if let Some(c) = line.chars().find(|c| !(' '..='~').contains(c) && *c != '\t') {
            return Err(format!("{path}에 쓸 수 없는 문자가 있습니다: {}", c.escape_unicode()));
        }
        if line.is_empty() || index.is_match(line) {
            continue;
        }
        // 확인 값은 여러 개가 이어질 수 있다. 그 밖의 옵션은 설치 방식을 바꿀 수 있어 받지 않는다.
        let mut plain = line.to_string();
        while let Some(m) = hash.find(&plain).map(|m| m.range()) {
            plain.replace_range(m, " ");
        }
        let plain = plain.trim();
        if let Some(m) = file.captures(line) {
            let at = Path::new(path).parent().unwrap_or(Path::new("")).join(&m[3]);
            let mut parts: Vec<String> = Vec::new();
            for c in at.to_string_lossy().split('/') {
                match c {
                    "." | "" => {}
                    ".." if parts.pop().is_some() => {}
                    _ => parts.push(c.into()),
                }
            }
            let next = parts.join("/");
            if !safe_path(&next) {
                return Err(format!("저장소 밖의 파일을 가리킵니다: {}", one_line(line)));
            }
            requirements(tree, &next, line.starts_with("-c") || line.starts_with("--c"), need, limit, seen, same)?;
        } else if package.is_match(plain) && !plain.contains("://") && !plain.split_whitespace().any(|w| w.starts_with('-')) {
            let list = if limits { &mut *limit } else { &mut *need };
            list.push(line.split_whitespace().collect::<Vec<_>>().join(" "));
        } else {
            return Err(format!("{path}에 지원하지 않는 줄이 있습니다: {}. 공식 PyPI의 패키지 이름과 버전, -r, -c만 쓸 수 있습니다", one_line(&tail(line, 120))));
        }
    }
    Ok(())
}

/// 설치를 마친 결과. 들고 있는 동안에는 다른 작업이 지우지 못한다.
pub struct Deps {
    list: Vec<(Install, Input, Ready)>,
    pub env: Env,
    pub notes: Vec<String>,
    /// 처음 커밋의 작업 공간이 제공하는 명령.
    bins: Vec<Bin>,
    _lock: Option<File>,
}
/// 저장해 둔 설치 결과의 폴더와, 설치할 때의 작업 폴더.
struct Ready {
    dir: PathBuf,
    made_at: String,
    outputs: Vec<String>,
    names: BTreeSet<String>,
    program: PathBuf,
}

pub struct Place<'a> {
    /// 설치 결과를 모아 두는 폴더.
    pub cache: &'a Path,
    /// 이번 작업의 기록 폴더.
    pub run: &'a Path,
    pub protected: &'a [PathBuf],
    pub secrets: &'a Secrets,
    /// 처음 커밋에서 `.npmrc`를 읽는다. 인증 정보가 있을 수 있어 사본에는 넣지 않는다.
    pub npmrc: &'a dyn Fn(&str) -> Res<Option<String>>,
}

impl Deps {
    pub fn prepare(list: &[Install], tools: Vec<PathBuf>, base: &Path, at: &Place) -> Res<Self> {
        let mut d = Deps { list: vec![], env: Env { tools, ..Env::default() }, notes: vec![], bins: vec![], _lock: None };
        if list.is_empty() {
            return Ok(d);
        }
        d._lock = Some(prune(at.cache)?);
        let inputs = list.iter().map(|i| Ok((i, i.input(base)?))).collect::<Res<Vec<_>>>()?;
        let mut seen = BTreeMap::new();
        for (i, input) in &inputs {
            for o in &input.outputs {
                if let Some(other) = seen.insert(o, i.name()) {
                    return Err(format!("설치 {other}와(과) {}이(가) 같은 폴더({o})에 설치합니다. `verideck init`에서 --install을 하나만 고르세요", i.name()));
                }
            }
        }
        drop(seen);
        for (n, (i, input)) in inputs.into_iter().enumerate() {
            let mut ready = install(i, &input, &d.env.tools, n, at).map_err(|e| format!("패키지 설치({}): {e}", i.name()))?;
            d.bins.extend(bins(i, &input, base));
            if ready.names.is_empty() {
                ready.names = i.names(&input, &ready.dir, &ready.outputs, &ready.program);
                let cache_path = ready.dir.join("ready.json");
                if let Ok(raw) = fs::read(&cache_path)
                    && let Ok(mut v) = serde_json::from_slice::<Value>(&raw)
                {
                    v["names"] = json!(ready.names);
                    let _ = crate::util::write_atomic(&cache_path, v.to_string().as_bytes());
                }
            }
            d.notes.extend(input.notes.iter().cloned());
            d.env.path.push(i.bin());
            d.list.push((i.clone(), input, ready));
        }
        if let Some(p) = d.taken(base) {
            return Err(format!("저장소에 설치 결과 폴더가 들어 있어 설치할 수 없습니다: {p}. .gitignore에 넣고 커밋에서 빼세요"));
        }
        Ok(d)
    }
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
    fn taken(&self, tree: &Path) -> Option<&str> {
        self.list.iter().flat_map(|(_, i, _)| &i.outputs).find(|o| tree.join(o).symlink_metadata().is_ok()).map(String::as_str)
    }

    /// 에이전트가 바꾼 결과를 이미 설치한 패키지로 검사해도 되는지 본다. 안 되면 이유를 돌려준다.
    pub fn changed(&self, base: &Path, tree: &Path, changes: &[Change]) -> Option<String> {
        const ASK: &str = "새 라이브러리를 쓸지는 사용자가 정합니다. 필요하면 직접 설치해 커밋한 뒤 다시 실행하세요";
        for (i, old, _) in &self.list {
            match i.input(tree) {
                Err(e) => return Some(format!("{e}. {ASK}")),
                Ok(new) if new.same != old.same => {
                    let names: BTreeSet<_> = old.same.keys().chain(new.same.keys()).filter(|k| old.same.get(*k) != new.same.get(*k)).cloned().collect();
                    return Some(format!("설치할 패키지 목록이 바뀜: {}. {ASK}", names.into_iter().collect::<Vec<_>>().join(", ")));
                }
                _ => {}
            }
        }
        for (c, (i, ..)) in changes.iter().flat_map(|c| self.list.iter().map(move |l| (c, l))) {
            let (dir, name) = c.path.rsplit_once('/').unwrap_or(("", &c.path));
            if c.path.split('/').any(|c| matches!(fold(c).as_str(), "node_modules" | ".venv" | "site-packages")) {
                return Some(format!("설치 결과 폴더에 파일을 만든 변경: {}", c.path));
            }
            if i.kind == Kind::Npm && fold(name) == "yarn.lock" && Path::new(&fold(&i.dir)).starts_with(fold(dir)) {
                return Some(format!("npm은 잠금 파일에 빠진 주소를 yarn.lock에서 찾음: {}. {ASK}", c.path));
            }
            // Git이 파일을 꺼낼 때 내용을 바꾸게 하면 검사한 것과 다른 목록으로 설치된다.
            let alias =
                fs::read_to_string(base.join(".gitattributes")).is_ok_and(|t| t.lines().any(|l| l.trim_start().starts_with("[attr]") && l.contains("working-tree-encoding")));
            let rules = |at: &Path| -> Vec<String> {
                let t = fs::read(at.join(&c.path)).map(|t| String::from_utf8_lossy(&t).into_owned()).unwrap_or_default();
                t.lines().filter(|l| !l.trim_start().starts_with('#') && (alias || l.contains("working-tree-encoding"))).map(String::from).collect()
            };
            if fold(name) == ".gitattributes" && rules(base) != rules(tree) {
                return Some(format!("파일을 꺼낼 때 인코딩을 바꾸는 Git 설정(working-tree-encoding)을 고친 변경: {}", c.path));
            }
        }
        self.taken(tree).map(|p| format!("설치 결과 폴더에 파일을 만든 변경: {p}"))
    }

    /// 설치한 것 대신 쓰일 수 있는 새 파일. 이름이 우연히 같을 수도 있고 모든 방법을 알아낼 수도 없으므로,
    /// 막지 않고 승인하는 사람에게 알린다.
    pub fn shadows(&self, base: &Path, tree: &Path, changes: &[Change]) -> Option<String> {
        let mut found = BTreeSet::new();
        for (c, (i, _, r)) in changes.iter().filter(|c| c.sha256.is_some()).flat_map(|c| self.list.iter().map(move |l| (c, l))) {
            let (dir, name) = c.path.rsplit_once('/').unwrap_or(("", &c.path));
            let hit = match i.kind {
                // Node는 자기 이름의 패키지를, npx는 자기 package.json의 명령을 설치한 것보다 먼저 쓴다.
                Kind::Npm => {
                    name == "package.json" && {
                        let names = |at: &Path| {
                            read(at, &c.path)
                                .ok()
                                .flatten()
                                .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
                                .map(|v| own_names(&v, &at.join(dir)))
                                .unwrap_or_default()
                        };
                        names(tree).difference(&names(base)).any(|n| r.names.contains(n))
                    }
                }
                // 파이썬은 보통 실행하는 파일이나 시험이 있는 폴더의 모듈을 먼저 쓴다. 일반 패키지 안에 있으면 가리지 않는다.
                Kind::Pip => {
                    c.kind == crate::snapshot::Kind::Added && [".py", ".so", ".pyc"].iter().any(|e| name.ends_with(e)) && {
                        let module = if matches!(name, "__init__.py" | "__main__.py") { dir } else { &c.path };
                        let (at, module) = module.rsplit_once('/').unwrap_or(("", module));
                        let module = module.split('.').next().unwrap_or_default();
                        let inner = format!("{}/{module}", at.rsplit('/').next().unwrap_or_default());
                        let package = Path::new(at).ancestors().filter(|d| !d.as_os_str().is_empty()).any(|d| tree.join(d).join("__init__.py").symlink_metadata().is_ok());
                        !package && (r.names.contains(module) || r.names.contains(&inner))
                    }
                }
            };
            if hit {
                found.insert(one_line(&c.path));
            }
        }
        (!found.is_empty()).then(|| {
            format!(
                "설치한 패키지나 명령과 이름이 같아 검사에서 대신 쓰일 수 있는 파일: {}. 검사 결과를 믿기 전에 내용을 확인하세요",
                found.into_iter().collect::<Vec<_>>().join(", ")
            )
        })
    }

    /// 검사할 사본에 설치 결과를 복제한다. 검사가 바꿔도 저장해 둔 것은 그대로다.
    pub fn put(&self, work: &Path) -> Res<()> {
        let work = work.canonicalize().ctx("검사할 사본")?;
        for (i, input, r) in &self.list {
            for (n, rel) in r.outputs.iter().enumerate() {
                let to = work.join(i.join(rel));
                real_parents(&work, &i.join(rel))?;
                if to.symlink_metadata().is_ok() {
                    return Err(format!("설치 결과를 놓을 자리에 다른 파일이 있습니다: {}", i.join(rel)));
                }
                if !platform::clone_tree(&r.dir.join(n.to_string()), &to) {
                    copy_tree(&r.dir.join(n.to_string()), &to)?;
                }
                if i.kind == Kind::Pip {
                    let home = work.join(&i.dir);
                    move_scripts(&to.join("bin"), &r.made_at, home.to_str().ok_or("UTF-8이 아닌 경로는 지원하지 않습니다")?.trim_end_matches('/'))?;
                }
            }
            // 에이전트가 더한 명령은 잇지 않는다. `node` 같은 이름으로 검사 명령을 바꿔치기할 수 있다.
            // npm처럼 이름의 주인을 먼저 정한다. 주인의 파일이 없으면 다른 작업 공간의 것을 대신 쓰지 않는다.
            let mut taken = BTreeSet::new();
            for b in bins(i, input, &work) {
                let name = format!("{}/{}", b.at, b.name);
                if !taken.insert(name.clone()) || !self.bins.contains(&b) {
                    continue;
                }
                let Some(file) = work.join(&b.file).canonicalize().ok().filter(|f| f.starts_with(&work) && f.is_file()) else { continue };
                real_parents(&work, &name)?;
                let at = work.join(&name);
                if at.symlink_metadata().is_err() {
                    platform::symlink(Path::new(&b.to), &at).ctx(at.display())?;
                    platform::set_mode(&file, 0o755).ctx(&b.file)?;
                }
            }
        }
        Ok(())
    }

    /// 설치한 패키지가 제공하는 명령인지. 설치 폴더 안의 경로인데 없으면 거짓, 설치와 관계없으면 없음.
    /// 설치 폴더에는 에이전트가 파일을 만들 수 없으므로, 거짓이면 검사는 반드시 실패한다.
    pub fn has_command(&self, cmd: &str) -> Option<bool> {
        let exists = |path: &str| {
            self.bins.iter().any(|b| format!("{}/{}", b.at, b.name) == path)
                || self.list.iter().any(|(i, _, r)| {
                    r.outputs
                        .iter()
                        .enumerate()
                        .any(|(n, o)| path.strip_prefix(&i.join(o)).and_then(|p| p.strip_prefix('/')).is_some_and(|p| r.dir.join(n.to_string()).join(p).symlink_metadata().is_ok()))
                })
        };
        if !cmd.contains('/') {
            return self.list.iter().any(|(i, _, _)| exists(&format!("{}/{cmd}", i.bin()))).then_some(true);
        }
        let path = cmd.trim_start_matches("./");
        // 작업 공간을 잇는 링크 너머는 저장소의 파일이라 에이전트가 만들 수 있다.
        let linked = self.list.iter().any(|(i, n, _)| n.links.iter().any(|(l, ..)| Path::new(path).starts_with(i.join(l))));
        let ours = !linked && safe_path(path) && self.list.iter().flat_map(|(_, i, _)| &i.outputs).any(|o| Path::new(path).starts_with(o));
        ours.then(|| exists(path))
    }
}

/// 가상환경의 명령에는 만든 곳의 경로가 적혀 있다. 복제한 곳으로 고친다.
fn move_scripts(bin: &Path, from: &str, to: &str) -> Res<()> {
    if !bin.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err("가상환경에 bin 폴더가 없습니다".into());
    }
    for e in fs::read_dir(bin).ctx("가상환경")? {
        let p = e.ctx("가상환경")?.path();
        if !p.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() < 1 << 20) {
            continue;
        }
        if let Ok(t) = fs::read_to_string(&p)
            && t.contains(from)
        {
            let mut t = t.replace(from, to);
            // 첫 줄에 적는 실행 경로에는 공백을 쓸 수 없다. pip이 쓰는 우회 표기로 바꾼다.
            if let Some((first, rest)) = t.strip_prefix("#!").and_then(|t| t.split_once('\n'))
                && first.starts_with(to)
                && (first.contains(' ') || first.len() > 500)
            {
                let escaped = first.replace('\'', r"'\''");
                t = format!("#!/bin/sh\n'''exec' '{escaped}' \"$0\" \"$@\"\n' '''\n{rest}");
            }
            fs::write(&p, t).ctx(p.display())?;
        }
    }
    Ok(())
}

/// 오래 쓰지 않은 설치 결과를 지우고, 쓰는 동안 지워지지 않게 잠근다.
fn prune(cache: &Path) -> Res<File> {
    private_dir(cache)?;
    let lock = File::create(cache.join("lock")).ctx("설치 결과 잠금")?;
    if lock.try_lock().is_ok() {
        for e in fs::read_dir(cache).ctx("설치 결과")?.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
            let done = e.file_name().len() == 64; // 다 만든 것만 내용 지문을 이름으로 쓴다.
            let used = e.path().join("used").metadata().and_then(|m| m.modified());
            if !done || !used.is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d < KEEP) || t > SystemTime::now()) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
        lock.unlock().ctx("설치 결과 잠금")?;
    }
    lock.lock_shared().ctx("설치 결과 잠금")?;
    Ok(lock)
}

fn version(cmd: &Path) -> Res<String> {
    let (code, out, err) = run_limited(Command::new(cmd).arg("--version").env_clear().env("PATH", "/usr/bin:/bin"), &[], Duration::from_secs(20))?;
    let v = format!("{}{err}", String::from_utf8_lossy(&out)).trim().to_string();
    if code == Some(0) {
        Ok(v)
    } else {
        Err(format!("{}을(를) 실행할 수 없습니다: {}", cmd.display(), tail(&v, 300)))
    }
}

fn install(i: &Install, input: &Input, tools: &[PathBuf], n: usize, at: &Place) -> Res<Ready> {
    let find = |c: &str| platform::find_command(c, tools);
    let program = match i.kind {
        Kind::Npm => {
            find("npm").ok_or("npm을 찾을 수 없습니다. 홈 폴더에 설치했다면 `verideck init`에서 --tools로 알려 주세요")?;
            find("node").ok_or("node를 찾을 수 없습니다")?
        }
        Kind::Pip => {
            let want = input.files.get(".python-version").map_or("3", String::as_str);
            let short = want.split('.').take(2).collect::<Vec<_>>().join(".");
            let same = |p: &PathBuf| version(p).is_ok_and(|v| format!("{}.", v.trim_start_matches("Python ")).starts_with(&format!("{short}.")));
            find(&format!("python{short}"))
                .or_else(|| find("python3").filter(same))
                .ok_or(format!("python{short}을(를) 찾을 수 없습니다. 홈 폴더에 설치했다면 `verideck init`에서 --tools로 알려 주세요"))?
        }
    };
    let version = version(&program)?;
    let (settings, skipped) = if i.kind == Kind::Npm { npm_settings(&(at.npmrc)(&i.join(".npmrc"))?.unwrap_or_default()) } else { (vec![], false) };
    let id = json!([FORMAT, i.name(), input.files, settings, program, version, std::env::consts::ARCH]);
    let key = sha256(id.to_string().as_bytes());
    let dir = at.cache.join(&key);
    if let Some(r) = load(&dir).map(|r| Ready { program: program.clone(), ..r }) {
        say(format!("패키지 설치({}): 전에 설치한 것을 다시 씁니다", i.name()));
        return Ok(r);
    }
    say(format!("패키지 {}개를 설치합니다({}, {})", input.count, i.name(), if i.kind == Kind::Npm { format!("Node {version}") } else { version.clone() }));
    let stage = at.run.join(format!("install-{n}"));
    new_dir(&stage)?;
    let r = fetch(i, input, &program, &settings, tools, &stage, &key, at);
    let _ = fs::remove_dir_all(&stage);
    r.map_err(|e| {
        let wheel = if e.contains("No matching distribution") {
            format!("\n미리 만들어진 패키지(wheel)만 설치합니다. 사용한 것은 {version}입니다. 다른 버전이 필요하면 .python-version에 적어 커밋하세요")
        } else {
            String::new()
        };
        let sync =
            if e.contains("are in sync") { "\npackage.json과 잠금 파일이 서로 다릅니다. `npm install`을 실행하고 잠금 파일을 커밋하세요" } else { "" };
        let skipped =
            if skipped { "\n.npmrc에서는 의존성 계산 설정만 적용했습니다. 저장소 주소, 인증 같은 다른 설정은 쓰지 않습니다" } else { "" };
        format!("{e}{wheel}{sync}{skipped}")
    })?;
    load(&dir).map(|r| Ready { program, ..r }).ok_or_else(|| format!("설치 결과를 저장하지 못했습니다: {}", dir.display()))
}

/// 저장소의 .npmrc에서 의존성 계산에만 영향을 주는 설정을 고른다. 주소, 인증, 실행에 관한 것은 쓰지 않는다.
fn npm_settings(text: &str) -> (Vec<(String, String)>, bool) {
    let (mut out, mut skipped) = (Vec::new(), false);
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with(['#', ';'])) {
        let (k, v) = l.split_once('=').map_or((l, "true"), |(k, v)| (k.trim(), v.trim()));
        match (k, v) {
            ("legacy-peer-deps" | "strict-peer-deps", "true" | "false") | ("install-strategy", "hoisted" | "nested" | "shallow" | "linked") => {
                out.push((format!("npm_config_{}", k.replace('-', "_")), v.into()));
            }
            _ => skipped = true,
        }
    }
    (out, skipped)
}

/// npm은 원인을 앞에, pip은 뒤에 적는다. 길면 가운데를 줄인다.
fn brief(s: &str) -> String {
    let s: Vec<&str> = s.lines().take_while(|l| !l.ends_with("Clean install a project")).filter(|l| !l.contains("A complete log of this run")).collect();
    let s = s.join("\n");
    if s.chars().count() <= 3000 {
        s
    } else {
        format!("{}\n…\n{}", s.chars().take(1500).collect::<String>(), tail(&s, 1500))
    }
}

fn load(dir: &Path) -> Option<Ready> {
    let v: Value = serde_json::from_slice(&fs::read(dir.join("ready.json")).ok()?).ok()?;
    let outputs: Vec<String> = v["outputs"].as_array()?.iter().map(|o| o.as_str().map(String::from)).collect::<Option<_>>()?;
    if !(0..outputs.len()).all(|n| dir.join(n.to_string()).symlink_metadata().is_ok_and(|m| m.is_dir())) {
        return None;
    }
    let names: BTreeSet<String> = v["names"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    fs::write(dir.join("used"), "").ok()?;
    Some(Ready { dir: dir.into(), made_at: v["made_at"].as_str()?.into(), outputs, names, program: PathBuf::new() })
}

#[allow(clippy::too_many_arguments)]
fn fetch(i: &Install, input: &Input, program: &Path, settings: &[(String, String)], tools: &[PathBuf], stage: &Path, key: &str, at: &Place) -> Res<()> {
    let work = stage.join("work");
    new_dir(&work)?;
    for (p, text) in &input.files {
        real_parents(&work, p)?;
        fs::write(work.join(p), text).ctx(p)?;
    }
    let mut cage = Cage::new(stage, at.protected)?;
    let proxy = Proxy::start(if i.kind == Kind::Npm { NPM_HOSTS } else { PIP_HOSTS })?;
    let url = format!("http://127.0.0.1:{}", proxy.port);
    let none = |n: &str| work.join(n).to_string_lossy().into_owned();
    let mut vars = vec![("HTTPS_PROXY", url.clone()), ("HTTP_PROXY", url.clone())];
    vars.extend(match i.kind {
        Kind::Npm => vec![
            ("npm_config_https_proxy", url.clone()),
            ("npm_config_proxy", url),
            ("npm_config_registry", "https://registry.npmjs.org/".into()),
            ("npm_config_globalconfig", none("no-global-config")),
            ("npm_config_userconfig", none("no-user-config")),
            ("npm_config_update_notifier", "false".into()),
            ("npm_config_allow_git", "none".into()),
            ("npm_config_git", platform::false_binary()),
        ],
        Kind::Pip => vec![
            ("PIP_CONFIG_FILE", platform::null_device().into()),
            ("PIP_INDEX_URL", "https://pypi.org/simple".into()),
            ("PIP_NO_INPUT", "1".into()),
            ("PIP_DISABLE_PIP_VERSION_CHECK", "1".into()),
            ("PIP_NO_CACHE_DIR", "1".into()),
        ],
    });
    cage.env =
        Env { tools: tools.to_vec(), proxy: Some(proxy.port), vars: vars.into_iter().map(|(k, v)| (k.into(), v)).chain(settings.iter().cloned()).collect(), ..Env::default() };
    let commands: Vec<Vec<&str>> = match i.kind {
        Kind::Npm => vec![vec!["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"]],
        Kind::Pip => vec![
            vec![program.to_str().ok_or("UTF-8이 아닌 경로는 지원하지 않습니다")?, "-I", "-m", "venv", ".venv"],
            // 미리 만들어진 패키지(wheel)만 받는다. 소스 패키지는 설치하면서 코드를 실행한다.
            vec![platform::venv_python_rel(), "-I", "-m", "pip", "install", "-q", "--only-binary", ":all:", "-r", "requirements.txt", "-c", "constraints.txt"],
        ],
    };
    for c in commands {
        let o = cage.run(&c.iter().map(|s| s.to_string()).collect::<Vec<_>>(), TIMEOUT)?;
        if o.code != Some(0) {
            let why = if o.timed_out { format!("{}분 안에 끝나지 않음", TIMEOUT.as_secs() / 60) } else { "실패".into() };
            let refused = proxy.refused();
            let refused = if refused.is_empty() { String::new() } else { format!("\n막은 접속: {}", refused.join(", ")) };
            return Err(format!("{why}\n{}{refused}", brief(&at.secrets.redact(o.text.trim()))));
        }
    }
    // 격리 안의 프로세스는 모두 끝났으므로 이제 바뀌지 않는다.
    let dir = at.cache.join(format!("new-{key}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    new_dir(&dir)?;
    let mut outputs = Vec::new();
    for o in &input.outputs {
        let rel = o.strip_prefix(&i.dir).unwrap_or(o).trim_start_matches('/');
        let from = cage.work.join(rel);
        match from.symlink_metadata() {
            Ok(m) if m.is_dir() => {
                fs::rename(&from, dir.join(outputs.len().to_string())).ctx("설치 결과 저장")?;
                outputs.push(rel.to_string());
            }
            Ok(_) => return Err(format!("설치 결과가 폴더가 아닙니다: {rel}")),
            Err(_) => {}
        }
    }
    let names = i.names(input, &dir, &outputs, program);
    fs::write(dir.join("used"), "").ctx("설치 결과 저장")?;
    fs::write(dir.join("ready.json"), json!({"made_at": cage.work, "outputs": outputs, "names": names}).to_string()).ctx("설치 결과 저장")?;
    // 같은 것을 동시에 설치한 다른 작업이 먼저 끝냈으면 그것을 쓰고, 이미 있는 것이 깨져 있으면 바꾼다.
    let to = at.cache.join(key);
    let lock = File::create(at.cache.join("save")).ctx("설치 결과 저장")?;
    lock.lock().ctx("설치 결과 저장")?;
    let old = at.cache.join(format!("old-{key}-{}", std::process::id()));
    if load(&to).is_none() {
        if to.symlink_metadata().is_ok() {
            fs::rename(&to, &old).ctx(to.display())?;
        }
        fs::rename(&dir, &to).ctx(to.display())?;
    }
    drop(lock);
    let _ = fs::remove_dir_all(&old);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

/// 같은 폴더를 두 번 설치하지 않게 정리한다.
pub fn unique(list: &[String]) -> Res<Vec<String>> {
    Ok(list.iter().map(|s| Install::parse(s).map(|i| i.name())).collect::<Res<BTreeSet<_>>>()?.into_iter().collect())
}

/// 등록할 때 알려 줄 만한 설치 방식.
pub fn suggest(repo: &Path) -> Option<&'static str> {
    [("package-lock.json", "npm"), ("requirements.txt", "pip")].into_iter().find(|(f, _)| repo.join(f).is_file()).map(|(_, k)| k)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vd-deps-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for (p, t) in files {
            fs::create_dir_all(d.join(p).parent().unwrap()).unwrap();
            fs::write(d.join(p), t).unwrap();
        }
        d
    }
    fn npm(pkg: Value, lock: Value) -> Res<Input> {
        let d = tree(
            "npm",
            &[
                ("package.json", &pkg.to_string()),
                ("package-lock.json", &lock.to_string()),
                ("other/package.json", "{\"name\":\"other\"}"),
                ("w/package.json", "{\"name\":\"w\",\"version\":\"1.0.0\",\"scripts\":{\"a\":\"b\"}}"),
            ],
        );
        let r = Install::parse("npm").unwrap().input(&d);
        fs::remove_dir_all(d).unwrap();
        r
    }
    #[test]
    fn npm_input_ignores_unrelated_edits_and_refuses_other_sources() {
        let lock = |k: &str, v: Value| json!({"name": "a", "version": "1.0.0", "lockfileVersion": 3, "packages": {"": {"version": "1.0.0"}, "w": {"version": "1.0.0"}, "node_modules/w": {"resolved": "w", "link": true}, k: v}});
        let ok = json!({"version": "1.0.0", "resolved": "https://registry.npmjs.org/x/-/x-1.0.0.tgz", "integrity": "sha512-x", "hasInstallScript": true});
        let a = npm(json!({"name": "a", "version": "1.0.0", "scripts": {"test": "x"}, "dependencies": {"x": "1"}}), lock("node_modules/x", ok.clone())).unwrap();
        let b = npm(json!({"name": "a", "version": "2.0.0", "scripts": {"test": "y"}, "dependencies": {"x": "1"}}), lock("node_modules/x", ok.clone())).unwrap();
        assert!(a.same == b.same && a.files != b.files && a.count == 1 && a.notes.len() == 1 && a.outputs.contains("w/node_modules"), "{a:?}");
        assert!(!a.files.values().any(|t| t.contains("scripts")));
        let c = npm(json!({"name": "a", "dependencies": {"x": "1", "y": "1"}}), lock("node_modules/x", ok.clone())).unwrap();
        assert_ne!(a.same, c.same);
        // 관계없는 잠금 파일 항목은 무시하고, 예전 npm용 정보는 비교한다.
        let mut l = lock("node_modules/x", ok.clone());
        l["packages"][""]["license"] = json!("MIT");
        let base = json!({"name": "a", "version": "1.0.0", "dependencies": {"x": "1"}});
        assert_eq!(a.same, npm(base.clone(), l.clone()).unwrap().same);
        for (at, v) in [
            ("/dependencies", json!({"x": {"resolved": "https://evil.com/x.tgz"}})),
            ("/packages/w", json!({"version": "1.0.0", "link": true, "resolved": "../out"})),
            ("/packages/gone", json!({"version": "1.0.0", "extraneous": true})),
        ] {
            let mut l = l.clone();
            let (parent, key) = at.rsplit_once('/').unwrap();
            l.pointer_mut(parent).unwrap()[key] = v;
            assert_ne!(a.same, npm(base.clone(), l).unwrap().same, "{at}");
        }
        // 지운 작업 공간의 흔적은 설치에서 빼지만, 그것을 가리키는 살아 있는 링크는 거부한다.
        l["packages"]["gone"] = json!({"version": "1.0.0", "extraneous": true});
        l["packages"]["node_modules/gone"] = json!({"resolved": "gone", "link": true, "extraneous": true});
        assert!(!npm(base.clone(), l.clone()).unwrap().files["package-lock.json"].contains("gone"));
        l["packages"]["node_modules/gone"] = json!({"resolved": "gone", "link": true});
        assert!(npm(base, l).is_err());
        // 버전은 누가 이름으로 가리킬 때만 비교한다.
        let v = |version: &str, peer: &str| npm(json!({"name": "a", "version": version, "peerDependencies": {peer: "1"}}), lock("node_modules/x", ok.clone())).unwrap().same;
        assert!(v("1.0.0", "b") == v("2.0.0", "b") && v("1.0.0", "a") != v("2.0.0", "a"));
        // 잠금 파일에 없는 작업 공간.
        for (w, n) in [
            (json!(["*"]), 4),
            (json!({"packages": ["./w/"]}), 3),
            (json!(["{w,z}"]), 3),
            (json!(["{w,{z,other}}"]), 4),
            (json!(["{w"]), 4),
            (json!(["*", "!other"]), 4),
            (json!(["!other"]), 3),
            (json!(["!!other"]), 4),
            (json!(["none/**"]), 3),
            (json!(["Other/**"]), 4),
            (json!(["+(other|w)"]), 4),
            (json!(["w/../other"]), 4),
        ] {
            let r = npm(json!({"name": "a", "workspaces": w}), lock("node_modules/x", ok.clone())).unwrap();
            assert_eq!(r.same.len(), n, "{w}: {r:?}");
        }
        for (k, v) in [
            ("node_modules/x", json!({"resolved": "git+ssh://git@github.com/a/b.git#abc"})),
            ("node_modules/x", json!({"resolved": "https://registry.npmjs.org.evil.com/x.tgz"})),
            ("node_modules/x", json!({"resolved": "http://registry.npmjs.org/x.tgz"})),
            ("node_modules/x", json!({"resolved": "file:../x.tgz"})),
            ("node_modules/x", json!({"resolved": "../x", "link": true})),
            ("../x", json!({"version": "1.0.0"})),
            ("no-such-folder", json!({"version": "1.0.0"})),
        ] {
            assert!(npm(json!({"name": "a"}), lock(k, v.clone())).is_err(), "{k} {v}");
        }
        assert!(npm(json!({}), json!({"lockfileVersion": 1, "dependencies": {}})).unwrap_err().contains("오래된"));
    }
    #[test]
    fn pip_input_reads_nested_files_and_refuses_other_sources() {
        let pip = |files: &[(&str, &str)]| {
            let d = tree("pip", files);
            let r = Install::parse("pip:api").unwrap().input(&d);
            fs::remove_dir_all(d).unwrap();
            r
        };
        let a = pip(&[
            (
                "api/requirements.txt",
                "# 경로 C:\\\n-r ../base.txt\n-c limits.txt\nFlask[async]==3.0 ; python_version >= '3.8'  # 이유\nrequests==2.0 \\\n    --hash=sha256:ab12 --hash=sha256:cd34\n",
            ),
            ("base.txt", "--index-url https://pypi.org/simple\nsix>=1.0,<2\n-r api/requirements.txt\n"),
            ("api/limits.txt", "idna<4\n"),
        ])
        .unwrap();
        assert_eq!(a.files["requirements.txt"], "six>=1.0,<2\nFlask[async]==3.0 ; python_version >= '3.8'\nrequests==2.0 --hash=sha256:ab12 --hash=sha256:cd34\n");
        assert_eq!((a.files["constraints.txt"].as_str(), a.count, a.notes.len()), ("idna<4\n", 3, 1));
        for bad in [
            "-e .",
            "--extra-index-url https://evil.com/simple",
            "-i https://evil.com/simple",
            "x @ https://evil.com/x.whl",
            "git+https://github.com/a/b",
            "./local",
            "../x",
            "/etc/x",
            "--find-links http://x",
            "-r ../../outside.txt",
            "-r /etc/passwd",
            "x --config-settings=a=b",
            "x ; python_version>'3' --config-settings=a=b",
            "--no-binary :all:",
            "https://a/b.whl",
        ] {
            assert!(pip(&[("api/requirements.txt", bad)]).is_err(), "{bad}");
        }
        for c in ["\x1c", "\x1f", "\x0b", "\x0c", "\x1e", "\u{85}", "\u{2028}", "\r"] {
            assert!(pip(&[("api/requirements.txt", &format!("docopt==0.6.2 ; python_version>'3'{c}--no-binary=:all:\n"))]).is_err(), "{c:?}");
        }
        assert!(pip(&[("api/requirements.txt", "six\n"), ("api/.python-version", "3.11; rm\n")]).is_err());
        assert_eq!(pip(&[("api/requirements.txt", "six\n"), (".python-version", "3.11\n")]).unwrap().files[".python-version"], "3.11");
    }
    /// 우리와 pip, npm이 같은 파일을 다르게 읽는 점을 이용한 변경. 설치 내용이 같아 보여도 막아야 한다.
    #[test]
    fn edits_that_only_the_real_tool_understands_are_noticed() {
        let check = |install: &str, base: &[(&str, &str)], edit: &[(&str, &str)], link: Option<(&str, &str)>| {
            let d = tree("trick", base);
            #[cfg(unix)]
            if let Some((to, at)) = link {
                platform::symlink(Path::new(to), &d.join(at)).unwrap();
            }
            #[cfg(not(unix))]
            if link.is_some() {
                fs::remove_dir_all(d).unwrap();
                return true;
            }
            let i = Install::parse(install).unwrap();
            let old = i.input(&d).unwrap().same;
            for (p, t) in edit {
                fs::create_dir_all(d.join(p).parent().unwrap()).unwrap();
                fs::write(d.join(p), t).unwrap();
            }
            let new = i.input(&d);
            fs::remove_dir_all(d).unwrap();
            new.map_or(true, |n| n.same != old)
        };
        let six = ("requirements.txt", "six==1.17.0\n");
        for edit in [
            vec![("requirements.txt", "# -*- coding: utf-7 -*-\nsix==1.17.0\n# note +AAo-idna==3.7\n")],
            vec![("requirements.txt", "-r \"base.txt\"\n"), ("\"base.txt\"", "six==1.17.0\n"), ("base.txt", "six==1.17.0\nidna==3.7\n")],
            vec![("requirements.txt", "-r ${LOGNAME}.txt\n"), ("${LOGNAME}.txt", "six==1.17.0\n")],
            vec![("requirements.txt", "-r=b.txt\n"), ("b.txt", "six==1.17.0\n"), ("=b.txt", "idna==3.7\n")],
            vec![("requirements.txt", "-r https://evil.com/x.txt\n"), ("https:/evil.com/x.txt", "six==1.17.0\n")],
            vec![("requirements.txt", "six==1.17.0\n# 새 주석\n")],
            vec![(".python-version", "3\n")],
            vec![("setup.cfg", "[install]\ninstall_lib=./x\n")],
            vec![("setup.cfg", "# c\r[install]\rinstall_lib=./x\r")],
            vec![("setup.cfg", "\x1f[install]\ninstall_lib=./x\n")],
        ] {
            assert!(check("pip", &[six], &edit, None), "{edit:?}");
        }
        assert!(check("pip", &[("requirements.txt", "six\n-c c.txt\n"), ("c.txt", "idna==3.7\n")], &[("c.txt", "-r c2.txt\n"), ("c2.txt", "idna==3.7\n")], None));
        assert!(!check("pip", &[six], &[("other.txt", "idna\n"), ("setup.cfg", "[flake8]\nmax-line-length=99\n")], None));
        assert!(check(
            "npm:web",
            &[("web/package.json", "{}"), ("web/package-lock.json", r#"{"lockfileVersion":3,"packages":{"":{}}}"#)],
            &[("package.json", r#"{"workspaces":["w*"]}"#)],
            None
        ));

        let lock = r#"{"lockfileVersion":3,"packages":{"":{}}}"#;
        let web = [("web/package.json", r#"{"name":"web","workspaces":["pk/*"]}"#), ("web/package-lock.json", lock), ("shared/k.txt", "")];
        let new = r#"{"name":"new","dependencies":{"left-pad":"1.3.0"}}"#;
        assert!(check("npm:web", &web, &[("package.json", r#"{"workspaces":["web"]}"#)], None));
        assert!(!check("npm:web", &web, &[("package.json", r#"{"name":"tools"}"#), ("shared/new/package.json", new)], None));
        assert!(check("npm:web", &web, &[("shared/new/package.json", new)], Some(("../shared", "web/pk"))));
        for x in ["1e999".to_string(), "[".repeat(200) + &"]".repeat(200), r#""\ud800""#.into()] {
            assert!(check("npm:web", &web, &[("package.json", &format!(r#"{{"workspaces":["web"],"x":{x}}}"#))], None), "{x}");
        }
        for run in ["postinstall", "prepare", "predependencies", "dependencies", "postdependencies"] {
            assert!(check("npm:web", &web, &[("web/package.json", &format!(r#"{{"name":"web","workspaces":["pk/*"],"scripts":{{"{run}":"x"}}}}"#))], None), "{run}");
        }
        assert!(check("npm:web", &web, &[("web/binding.gyp", "{}")], None));
        for (from, to) in [
            (r#"{"dependencies":{"b":"1","a":"1"}}"#, r#"{"dependencies":{"a":"1","b":"1"}}"#),
            (r#"{"private":true,"dependencies":{},"devDependencies":{}}"#, r#"{"version":"1.0.0","private":true,"dependencies":{},"devDependencies":{}}"#),
            (r#"{"dependencies":{},"scripts":{"prepare":"a","postinstall":"b"}}"#, r#"{"scripts":{"postinstall":"b","prepare":"a"},"dependencies":{}}"#),
        ] {
            assert!(!check("npm", &[("package.json", from), ("package-lock.json", lock)], &[("package.json", to)], None), "{to}");
            assert!(!check("npm", &[("package.json", to), ("package-lock.json", lock)], &[("package.json", from)], None), "{from}");
        }
        // 위쪽 작업 공간에 속한 폴더는 처음부터 거부하고, 확실하지 않으면 바뀌는 것만 막는다.
        let up = |w: &str| {
            let d = tree("up", &[web[0], web[1], ("package.json", w)]);
            let r = Install::parse("npm:web").unwrap().input(&d);
            fs::remove_dir_all(d).unwrap();
            r
        };
        assert!(up(r#"{"workspaces":["web"]}"#).unwrap_err().contains("--install npm(으)로"));
        for w in ["web", "./web", "/web", "web/", "we?", "{web,o}", "**"] {
            assert!(up(&json!({"workspaces": [w]}).to_string()).is_err(), "{w}");
        }
        for w in [
            json!(["packages/*"]),
            json!(["*", "!web"]),
            json!(["/packages/*"]),
            json!(["packages/?"]),
            json!(["packages/a+b"]),
            json!([".", "packages/*"]),
            json!(["packages//*"]),
            json!(["packages/./a"]),
            json!(["packages/{a}"]),
            json!(["../x"]),
        ] {
            assert!(up(&json!({"workspaces": w}).to_string()).is_ok(), "{w}");
        }
        assert!(check("npm:web", &[web[0], web[1], web[2], ("package.json", r#"{"workspaces":["*","!web"]}"#)], &[("binding.gyp", "{}")], None));
        let order = |a: &str, b: &str| format!(r#"{{"overrides":{{"{a}":"1","{b}":"1"}}}}"#);
        assert!(check("npm", &[("package.json", &order("x@^6", "x")), ("package-lock.json", lock)], &[("package.json", &order("x", "x@^6"))], None));
        assert!(!check("npm:web", &web, &[("web/package.json", r#"{"name":"web","workspaces":["pk/*"],"scripts":{"test":"x"}}"#)], None));
        // 위쪽 작업 공간이 이 폴더를 포함하지 않으면 관계없다. 위를 가리키는 링크가 있어도 끝없이 돌지 않는다.
        assert!(!check("npm:web", &web, &[("package.json", r#"{"workspaces":["packages/*"]}"#)], Some(("..", "web/up"))));
        // 작업 공간과 관계없는 폴더 링크가 있어도 시험 자료까지 막지는 않는다.
        assert!(!check("npm:web", &web, &[("web/test/p/package.json", new)], Some(("../shared", "web/docs"))));
        for extra in [r#""os":["win32"]"#, r#""cpu":["x64"]"#, r#""libc":["musl"]"#, r#""devEngines":{"packageManager":{"name":"yarn"}}"#] {
            assert!(check("npm", &[("package.json", "{}"), ("package-lock.json", lock)], &[("package.json", &format!("{{{extra}}}"))], None), "{extra}");
        }
        let lock = r#"{"lockfileVersion":3,"packages":{"":{},"p/left-pad":{"version":"1.3.0"},"node_modules/left-pad":{"resolved":"p/left-pad","link":true},"p/b":{"dependencies":{"left-pad":"^1.0.0"}}}}"#;
        let b = ("p/b/package.json", r#"{"name":"b","dependencies":{"left-pad":"^1.0.0"}}"#);
        assert!(check(
            "npm",
            &[("package.json", "{}"), ("package-lock.json", lock), ("p/left-pad/package.json", r#"{"version":"1.3.0"}"#), b],
            &[("p/left-pad/package.json", r#"{"version":"2.0.0"}"#)],
            None
        ));
    }
    #[test]
    fn own_names_follow_npm() {
        let d = tree("names", &[("b/s/deep", ""), ("b/top", "")]);
        let n = |v: Value| own_names(&v, &d).into_iter().collect::<Vec<_>>().join(" ");
        assert_eq!(n(json!({"name": "@a/b", "bin": "x.js"})), "@a/b b");
        assert_eq!(n(json!({"bin": {"x/semver": "f", "./a": "f", "c:d": "f", "e\\f": "f"}})), "a d f semver");
        assert_eq!(n(json!({"bin": ["b/semver"], "directories": {"bin": "b"}})), "deep semver top");
        fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn npm_settings_never_change_where_packages_come_from() {
        let (s, skipped) =
            npm_settings("# c\nlegacy-peer-deps = true\nregistry=https://evil.com\n//x/:_authToken=abc\nscript-shell=./x\nignore-scripts=false\ninstall-strategy=../x\n");
        assert_eq!((s, skipped), (vec![("npm_config_legacy_peer_deps".into(), "true".into())], true));
    }
    #[cfg(unix)]
    #[test]
    fn scripts_run_after_moving_to_a_folder_with_spaces_and_quotes() {
        let d = tree("sh ebang", &[("my '$app/bin/x", "#!/old/place/python\nimport sys\n")]);
        // 이름에 따라 다르게 도는 echo도 있어(uutils) 링크 대신 작은 스크립트를 쓴다.
        let python = d.join("my '$app/python");
        fs::write(&python, "#!/bin/sh\necho \"$@\"\n").unwrap();
        platform::set_mode(&python, 0o755).unwrap();
        let to = d.join("my '$app");
        move_scripts(&to.join("bin"), "/old/place", to.to_str().unwrap()).unwrap();
        let x = to.join("bin/x");
        platform::set_mode(&x, 0o755).unwrap();
        let o = Command::new(&x).env("app", "INJECTED").arg("a b").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout), format!("{} a b\n", x.display()));
        fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn install_names() {
        for ok in ["npm", "pip", "npm:web", "pip:a/b/"] {
            assert!(Install::parse(ok).is_ok(), "{ok}");
        }
        for bad in ["", "yarn", "npm:", "npm:..", "npm:/etc", "npm:a/../b", "npm:.git"] {
            assert!(Install::parse(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn ready_json_caches_package_names() {
        let d = tree("ready-names", &[("0/empty", "")]);
        fs::write(d.join("ready.json"), json!({"made_at": "/tmp/w", "outputs": ["node_modules"], "names": ["foo", "bar"]}).to_string()).unwrap();
        let loaded = load(&d).unwrap();
        assert_eq!(loaded.outputs, vec!["node_modules"]);
        assert_eq!(loaded.names, ["bar", "foo"].into_iter().map(String::from).collect());
        fs::remove_dir_all(d).unwrap();
    }
}
