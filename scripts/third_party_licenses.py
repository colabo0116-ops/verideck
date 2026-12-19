"""배포 파일에 넣을 제3자 라이선스 본문을 한 파일로 모은다.

사용법: python3 scripts/third_party_licenses.py <타깃> <결과 파일>

MIT 같은 라이선스는 이름이 아니라 저작권 고지와 본문을 함께 배포하라고 요구한다.
실행 파일에 들어가는 크레이트만 담고, 본문이 없는 크레이트가 있으면 실패해서 배포를 멈춘다.
"""
import html
import json
import re
import subprocess
import sys
from pathlib import Path

target, out = sys.argv[1:]
LICENCE = re.compile(r"(un)?licen[sc]e|copying|copyright|notice", re.I)
NOTICE_ONLY = re.compile(r"copyright|notice", re.I)
# 가장 짧은 라이선스 본문도 500자가 넘는다. 그보다 짧으면 빈 파일이거나 "../LICENSE"처럼 다른 파일을 가리키는 한 줄이다.
SHORTEST = 400


def read(path):
    return path.read_text(encoding="utf-8", errors="replace").strip()


cmd = ["cargo", "metadata", "--format-version", "1", "--features", "tui", "--filter-platform", target]
meta = json.loads(subprocess.run(cmd, stdout=subprocess.PIPE, check=True).stdout)
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
root = meta["resolve"]["root"]

linked, todo = set(), [root]
while todo:
    pkg = todo.pop()
    # 매크로 크레이트는 컴파일할 때만 돌고 실행 파일에는 들어가지 않는다.
    if pkg in linked or any("proc-macro" in t["kind"] for t in packages[pkg]["targets"]):
        continue
    linked.add(pkg)
    todo += [d["pkg"] for d in nodes[pkg]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
linked.discard(root)

parts, missing = [], []
for p in sorted((packages[i] for i in linked), key=lambda p: (p["name"], p["version"])):
    folder = Path(p["manifest_path"]).parent
    name = f"{p['name']} {p['version']}"
    # 유니코드 표처럼 일부 파일에만 걸린 고지는 하위 폴더에 있다.
    files = sorted(f for f in folder.rglob("*") if LICENCE.match(f.name) and f.is_file() and f.suffix not in (".rs", ".json"))
    texts = [(f.relative_to(folder).as_posix(), read(f)) for f in files]
    # 크레이트 자신의 라이선스는 맨 위 폴더에 있다. 하위 폴더의 것은 시험 자료나 일부 파일의 것일 수 있다.
    if not any("/" not in path and not NOTICE_ONLY.match(path) and len(text) >= SHORTEST for path, text in texts):
        missing.append(name)
    parts.append((f"{name} ({p['license']})", texts))
if missing:
    sys.exit("no licence text found for: " + ", ".join(missing))

sysroot = subprocess.run(["rustc", "--print", "sysroot"], stdout=subprocess.PIPE, check=True).stdout.decode().strip()
notice = Path(sysroot, "share/doc/rust/COPYRIGHT-library.html")
if not notice.is_file():
    sys.exit(f"the Rust toolchain has no standard library notice: {notice}")
body = re.sub(r"<head>.*?</head>|<[^>]+>", "", read(notice), flags=re.S)
body = re.sub(r"\n\s*\n\s*\n", "\n\n", html.unescape(body)).strip()
parts.append(("The Rust Standard Library (MIT OR Apache-2.0)", [(notice.name, body)]))

text = "Third-party software included in the verideck program, with its licence texts.\n"
for title, files in parts:
    text += f"\n{'=' * 78}\n{title}\n{'=' * 78}\n"
    for name, content in files:
        text += f"\n--- {name} ---\n\n{content}\n"
Path(out).write_bytes(text.encode())
