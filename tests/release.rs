//! 배포 파일에 넣을 제3자 라이선스 모음(`scripts/third_party_licenses.py`) 시험.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn collect(project: &Path, out: &Path) -> Output {
    let py = if cfg!(windows) { "python" } else { "python3" };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/third_party_licenses.py");
    let target = format!(
        "{}-{}",
        std::env::consts::ARCH,
        if cfg!(target_os = "macos") {
            "apple-darwin"
        } else if cfg!(windows) {
            "pc-windows-msvc"
        } else {
            "unknown-linux-gnu"
        }
    );
    Command::new(py).arg("-I").arg(script).arg(target).arg(out).current_dir(project).env("CARGO_NET_OFFLINE", "true").output().unwrap()
}

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vd-release-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn every_linked_crate_has_its_licence_text() {
    let dir = temp("real");
    let out = dir.join("licences.txt");
    let o = collect(Path::new(env!("CARGO_MANIFEST_DIR")), &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let text = fs::read_to_string(&out).unwrap();
    // MIT만 허용하는 크레이트, 하위 폴더에 있는 유니코드 고지, Rust 표준 라이브러리까지 본문이 있어야 한다.
    for want in ["\nrusqlite ", "\nwinnow ", "src/unicode_tables/LICENSE-UNICODE", "\nThe Rust Standard Library ", "Permission is hereby granted, free of charge"] {
        assert!(text.contains(want), "{want:?} 없음");
    }
    // 빌드할 때만 쓰는 크레이트는 실행 파일에 들어가지 않는다.
    for skip in ["\ncc ", "\nsyn ", "\nserde_derive ", "\nverideck "] {
        assert!(!text.contains(skip), "{skip:?} 있음");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_crate_without_a_licence_text_stops_the_release() {
    let dir = temp("missing");
    let app = dir.join("app");
    // 배포판은 tui 기능을 켜서 빌드하므로 그 기능만 쓰는 크레이트도 봐야 한다.
    for (name, deps) in [("app", "[features]\ntui = ['dep:bare']\n[dependencies]\nbare = { path = '../bare', optional = true }\n"), ("bare", "")] {
        let d = dir.join(name);
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(d.join("src/lib.rs"), "").unwrap();
        fs::write(d.join("Cargo.toml"), format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2021'\n{deps}")).unwrap();
    }
    let out = dir.join("licences.txt");
    let text = "bare licence text ".repeat(40);
    // 파일이 없을 때뿐 아니라, 본문 없이 이름만 비슷한 파일이 있을 때도 멈춘다.
    for (file, content) in [("README", ""), ("LICENSE", ""), ("LICENSE", "../LICENSE"), ("NOTICE", &text), ("license.json", &text), ("tests/LICENSE", &text)] {
        let path = dir.join("bare").join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        let o = collect(&app, &out);
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && err.contains("bare 0.1.0"), "{file} {content:?}: {err}");
        assert!(!out.exists());
        fs::remove_file(&path).unwrap();
    }

    fs::write(dir.join("bare/LICENSE"), &text).unwrap();
    let o = collect(&app, &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(fs::read_to_string(&out).unwrap().contains(text.trim()));
    let _ = fs::remove_dir_all(&dir);
}
