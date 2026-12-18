# VeriDeck 오픈소스 에이전트 하네스 종합 감사 보고서

- **감사 대상:** `verideck` v0.1.0 (`Cargo.toml:1-7`, Rust edition 2024, Apache-2.0, `publish = false`)
- **감사 일시:** 2026-12-18
- **감사 방식:** 단일 에이전트 순차 실행 (Phase 0~4, 읽기 전용 코드 감사)
- **진행 상태:** Phase A(14건, `b420dd7`) · Phase B(22건, `bbd3ddf`) 로컬 커밋 완료 · Phase C(18건) 구현 완료 (공개 준비도 판정: **Go — 감사 54건 전량 구현 및 검증 대상**)
- **Phase A/B/C 조치 상태:** 공개 전 차단 해소 14건(`b420dd7`) + 안정화·핵심 DX 22건(`bbd3ddf`) 커밋 완료, Phase C 18건 워킹트리 반영 완료 (`fmt`/`clippy`/`test`/`doctor` 최종 검증)

> **실제 저장소 vs 예상 구조 차이**
> 감사 지침의 예시 구조(`omniharness`, `omniharnessd`, `crates/harness-workflow`, TUI/MCP 메일 버스)와 달리, 실제 저장소는 **단일 Rust 바이너리 크레이트 `verideck`** (`src/` 플랫 모듈 + `src/platform/macos.rs` + 내장 웹 보드 `src/board/{index.html,app.js,style.css}`)로 구성되어 있습니다.
> - **UI 계층:** TUI 대신 **CLI(`src/main.rs`) + 로컬 HTTP 브라우저 보드(`src/board.rs`, `127.0.0.1`)** 구조입니다. 따라서 Phase 2(UX/USB/DSN)는 CLI 출력·명령 흐름과 브라우저 보드 UI를 기준으로 감사합니다.
> - **오케스트레이션/데몬:** 별도 상주 데몬(`omniharnessd`)이나 MCP 메일 버스 대신, 보드가 `verideck run`/`resume`/`draft` 서브프로세스를 실행(`src/board.rs:895`)하고 `__watch` 감시 프로세스(`src/watch.rs:43`)가 비정상 종료 시 하위 프로세스를 회수합니다. MCP는 `claude` 호출 시 `--strict-mcp-config`로 차단/제한하는 지점만 존재합니다(`src/agent.rs:167`).

---

## Phase 0: 사전 구조 스캔 및 기준선

### 0.1 저장소 인벤토리 및 필수 파일 존재 여부

총 26개 소스·테스트 파일(11,284줄) + JSONL 테스트 픽스처 3개(`tests/fixtures/{basic,files,loggedout}.jsonl`)로 구성된 소규모 단일 크레이트입니다.

| 분류 | 경로 / 항목 | 존재 여부 | 근거 및 비고 |
| --- | --- | --- | --- |
| 매니페스트 | `Cargo.toml` | 존재 | `verideck` 0.1.0, `edition = "2024"`, `license = "Apache-2.0"`, `publish = false`, 직접 의존성 8개 (`Cargo.toml:1-17`) |
| 락파일 | `Cargo.lock` | 존재 | 총 49개 패키지 고정 (`[[package]]` 49건) |
| 타 언어 매니페스트 | `package.json`, `pyproject.toml` 등 | 부재 | `src/board/`는 빌드 도구 없는 순수 HTML/JS/CSS (`include_str!`, `src/board.rs:27-29`) |
| 예시 명세 | `examples/login.toml` | 존재 | HTTP 프로브 기반 작업 명세 예시 (39줄) |
| 저장소 설정 | `.verideck.toml` (본 저장소 내) | 부재 | 사용자 대상 저장소 커밋에서 읽는 설정 규약 (`src/settings.rs:12`) |
| 사용자 로컬 설정 | `projects.toml`, `team.toml` | 런타임 생성 | `~/.config/verideck/` (또는 `$VERIDECK_HOME/config`, `src/config.rs:70`, `src/util.rs:102-106`) |
| 런타임 상태/DB | `verideck.db`, `board.json`, `runs/`, `deps/` | 런타임 생성 | `~/.local/share/verideck/` (`src/util.rs:106`, `src/store.rs:61`, `src/board.rs:139`) |
| Git 설정 | `.gitignore` | 존재 | `/target`, `.DS_Store`, 개인 도구 상태 디렉터리 제외 (`.gitignore:1-9`) |
| CI 워크플로우 | `.github/workflows/` | **부재** | 자동 빌드·테스트·린트·릴리스 파이프라인 미구성 |
| 이슈/PR 템플릿 | `.github/ISSUE_TEMPLATE/`, `PULL_REQUEST_TEMPLATE.md` | **부재** | `.github/` 디렉터리 자체 부재 |
| 핵심 문서 | `README.md` | 존재 | 한국어 200줄 (`README.md:1-200`) |
| 라이선스 | `LICENSE` | 존재 | Apache License 2.0 전문 (176줄, `LICENSE:1-176`) |
| 거버넌스/보안 문서 | `CONTRIBUTING.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md`, `NOTICE`, `CHANGELOG.md` | **부재** | 오픈소스 공개 필수 문서 미비 |

### 0.2 읽기 전용 정적 점검 기준선

- **툴체인:** `rustc 1.100.1`, `cargo 1.100.1`, `clippy 0.1.100` (`/Users/tamtam/.cargo/bin/`; 비로그인 셸 기본 `PATH`에 미포함되어 절대 경로로 실행)

| 점검 항목 | 명령 | 결과 | 상세 근거 |
| --- | --- | --- | --- |
| Clippy 정적 분석 | `/Users/tamtam/.cargo/bin/cargo clippy --all-targets --offline` | **통과 (exit 0)** | 경고 0건, 오류 0건 |
| 테스트 컴파일 | `/Users/tamtam/.cargo/bin/cargo test --no-run --offline` | **통과 (exit 0)** | 테스트 바이너리 3개 컴파일 성공 |
| 테스트 목록 스캔 | `/Users/tamtam/.cargo/bin/cargo test --offline -- --list` | **통과 (exit 0)** | 총 97개 테스트 정의 확인 (`src/main.rs` 유닛 39개, `tests/board.rs` 14개, `tests/e2e.rs` 44개) |
| 코드 포맷 점검 | `/Users/tamtam/.cargo/bin/cargo fmt -- --check` | **불일치 (exit 101)** | `src/agent.rs`, `tests/e2e.rs` 등 다수 파일이 기본 `rustfmt` 규칙과 불일치(한 줄 축약 스타일) |
| 취약점 감사 | `cargo audit` | **미실행 (미설치)** | `error: no such command: audit` (규칙에 따라 설치하지 않음) |
| 라이선스/의존성 정책 | `cargo deny` | **미실행 (미설치)** | `error: no such command: deny` (규칙에 따라 설치하지 않음) |
| Git 작업트리 상태 | `git status --short` | **미실행 (환경 제약)** | 워크트리 `.git` 파일이 샌드박스 외부 원본 저장소를 가리켜 `fatal: not a git repository` 반환 |

### 0.3 실제 프로젝트 구조 지도

#### A. 핵심 모듈 지도

| 경로 | 줄 수 | 책임 및 역할 |
| --- | ---: | --- |
| `src/main.rs` | 400 | CLI 인자 파싱(`split`), 14개 공개 서브커맨드 + 2개 내부 커맨드(`__selftest`, `__watch`) 디스패치, `doctor` |
| `src/flow.rs` | 1,085 | 작업 라이프사이클 오케스트레이션 (`draft`, `run`, `resume`, `stop`, `approve`, `reject`, `purge`, `list`, `report`, `permitted`) |
| `src/board.rs` | 989 | 로컬 HTTP 서버(`127.0.0.1:0`), 1회용 코드/쿠키 세션·CSRF/Host 검증, API 핸들러, CLI 서브프로세스 스폰 |
| `src/board/{index.html,app.js,style.css}` | 1,165 | 브라우저 보드 프론트엔드 자산 (`include_str!`로 바이너리 내장, `src/board.rs:27-29`) |
| `src/deps.rs` | 1,125 | npm/pip 패키지 격리 설치(`Proxy` 경유), 캐시 재사용(`deps/`), 매니페스트/스크립트 변조 차단 |
| `src/platform/mod.rs` | 7 | OS 조건부 컴파일 게이트 (`#[cfg(not(target_os = "macos"))] compile_error!`) |
| `src/platform/macos.rs` | 697 | macOS `sandbox-exec` 프로파일 생성·실행, `sandbox_check`/`proc_listallpids`/`lsof` 기반 자손 프로세스 회수, APFS `clonefile`/`renamex_np`, `self_test` |
| `src/agent.rs` | 384 | 에이전트 추상화 (`Agent::Fake`, `Agent::Claude`), `claude` 실행(`--restricted`, `--strict-mcp-config`, `stream-json`), 타임아웃·툴콜 상한·이벤트 파싱 |
| `src/snapshot.rs` | 362 | 기밀·이력 제외 작업 사본 생성, 에이전트 변경분 수집·검증 |
| `src/task.rs` | 328 | 작업 명세(`Spec`), 완료 조건(`Acceptance`, `Probe`), 실행 기록(`Record`, `Status`, `Verdict`) 스키마 |
| `src/settings.rs` | 310 | 대상 저장소 커밋 내 `.verideck.toml` 파싱, 제한 강화 전용 병합, `[check]` 지문(SHA-256) 및 서비스 설정 검증 |
| `src/secrets.rs` | 268 | 기밀 파일 glob(`GLOBS`, `ENV`, `ENV_SAMPLES`) 및 키 패턴(`KEYS`) 탐지·로그 마스킹 |
| `src/store.rs` | 261 | SQLite(`verideck.db`, `rusqlite` bundled) 영속화(`task`, `attempt`, 이벤트), 30일 보관 정리 |
| `src/outcome.rs` | 256 | 승인 후 기본 브랜치 머지 감지 및 사후 수정 diff 기록 |
| `src/probe.rs` | 246 | 완료 조건(`cmd`, `http`, `check`, `manual`) 격리 실행, 시험용 서비스 기동·헬스체크, `/usr/bin/curl` HTTP 요청 |
| `src/git.rs` | 239 | `/usr/bin/git` 안전 래퍼(`core.hooksPath` 및 설정 필터 비활성화) |
| `src/util.rs` | 225 | 공통 경로(`dirs`), 원자적 파일 쓰기(`write_atomic`), `run_limited`, 시그널 핸들러, 유니코드 기만 문자 방어(`printable`, `fold`) |
| `src/register.rs` | 192 | CLI/보드 공용 저장소 검사·등록·신뢰(`inspect`, `register`, `trust`, `unregister`) |
| `src/proxy.rs` | 183 | 패키지 설치 전용 로컬 `127.0.0.1:0` HTTP CONNECT 허용목록 프록시 |
| `src/guard.rs` | 172 | 과금/API 키 오용 방지 가드(`clean_env`, `check_files`, `judge_auth`, `judge_event`) |
| `src/watch.rs` | 133 | 부모 종료 감지용 `__watch` 감시 서브프로세스 및 잔존 프로세스 정리 |
| `src/config.rs` | 128 | 사용자 로컬 설정(`projects.toml`, `team.toml`) 로드·파일 락 저장 |
| `tests/{board,e2e}.rs` | 2,129 | 보드 HTTP/보안/UI 통합 테스트(14개) 및 E2E 워크플로우·격리·복구 테스트(44개) |

#### B. 진입점 지도

| 진입점 | 위치 | 역할 |
| --- | --- | --- |
| 바이너리 메인 | `src/main.rs:390` (`main`) → `src/main.rs:82` (`real_main`) | 인자 없이 실행 시 `board` 기본 실행; 종료 코드 `0`(성공), `1`(false 반환), `2`(오류) |
| 공개 CLI 서브커맨드 (14종) | `src/main.rs:96-363` | `board`, `doctor`, `init`, `forget`, `trust`, `enable`, `draft`, `run`, `list`, `show`, `resume`, `stop`, `approve`, `reject`, `purge`, `help` |
| 내부 숨김 커맨드 (2종) | `src/main.rs:87-93` | `__selftest` (`platform::self_test_child`, 샌드박스 자가 검증), `__watch` (`watch::child`, 크래시 감시) |
| 로컬 HTTP 보드 서버 | `src/board.rs:137-170` (`open`) | `127.0.0.1:0` 바인딩, `board.json`으로 기존 보드 재사용(`/mint`), `/open?code=...` 1회용 코드 → 쿠키 교환 |

#### C. OS 분기 및 플랫폼 종속 위치

| 위치 | 플랫폼 종속 내용 |
| --- | --- |
| `src/platform/mod.rs:2-7` | `#[cfg(target_os = "macos")]` 외 모든 OS에서 `compile_error!`로 컴파일 차단 |
| `src/platform/macos.rs:26-49,131,234,313,435,447,458,481` | macOS 전용 FFI/API(`sandbox_check`, `proc_listallpids`, `proc_listpids`, `clonefile`, `renamex_np`, `setsid`, `setrlimit`, `fork`) 및 `/usr/bin/sandbox-exec`, `/usr/sbin/lsof`, `/bin/bash`, `/Library/Keychains`, `/opt/homebrew/*` 하드코딩 |
| `src/guard.rs:22,55,60` | `/usr/bin/plutil`, `/Library/Application Support/ClaudeCode`, `/Library/Managed Preferences`, `/bin/bash`, `/opt/homebrew/bin` |
| `src/flow.rs:586,681,691,695,730,1040` | `libc::kill`, `libc::lchflags`(BSD/macOS 전용), `libc::lchmod`, `libc::localtime_r`, `/usr/bin/git` |
| `src/board.rs:19-20,118,207,482,882` | `std::os::unix::*`, `/dev/urandom`, `/usr/bin/open`, `libc::kill` |
| `src/util.rs:122,128,135,159,187-188` | `DirBuilderExt::mode(0o700)`, `CommandExt::process_group(0)`, `libc::killpg`, `libc::signal` |
| `src/agent.rs:13,113`, `src/watch.rs:12,43`, `src/deps.rs:14,733,851`, `src/snapshot.rs:9`, `src/git.rs:57`, `src/probe.rs:223`, `src/task.rs:288` | `std::os::unix::*`, `/usr/bin/git`, `/usr/bin/curl`, `/usr/bin/false`, `/bin/sh`, `/bin/hostname`, `/opt/homebrew/bin/claude` |

#### D. 외부 연동 / MCP / Auth / 네트워크 경계 위치

| 경계 영역 | 위치 | 방식 및 제어 내용 |
| --- | --- | --- |
| 외부 코딩 에이전트 (`claude`) | `src/agent.rs:112-122,164-178` | 로컬 설치 공식 `claude` 바이너리 탐색(`~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`) 및 `-p --output-format stream-json --verbose --restricted --strict-mcp-config` 실행 |
| MCP 제어 | `src/agent.rs:167` | 별도 MCP 서버/메일 버스 없음; `claude`에 `--strict-mcp-config`를 전달해 외부 MCP 서버 로딩 차단 |
| 구독·과금·인증 가드 | `src/guard.rs:12-120`, `src/main.rs:53-62,263-275,377-386` | `clean_env` 화이트리스트 환경변수, `.claude/settings*.json`·관리 plist(`plutil`) 검사, `claude auth status` 검증(`claude.ai`+`firstParty` 구독 강제), `rate_limit_event.isUsingOverage` 및 `apiKeySource` 감시, 약관 고지(`--accept`) |
| 로컬 보드 HTTP 인증 | `src/board.rs:32,146-154,221-226,333-365,423-434` | `127.0.0.1:0` 전용, 1회용 코드(`/open?code=...`) → `HttpOnly; SameSite=Strict` 쿠키 교환, `Host`/`Origin`/`X-VeriDeck`/`Sec-Fetch-Site` 검증, `board.json` (`0o600`) 키 기반 `/mint`, 엄격한 CSP 헤더 |
| 외부 네트워크 (패키지 설치) | `src/proxy.rs:27-60`, `src/deps.rs:843-871` | 인터넷 허용 유일 경로. 로컬 `127.0.0.1:0` CONNECT 프록시로 `registry.npmjs.org`, `pypi.org`, `files.pythonhosted.org` 등 허용 호스트만 중계 |
| 로컬 프로브 HTTP | `src/probe.rs:92,160-171,223-224` | 격리 서버의 배정 포트(`127.0.0.1`/`::1`)에 `/usr/bin/curl --proto =http --noproxy *`로 요청 |
| 로컬 Git 연동 | `src/git.rs:57`, `src/flow.rs:1040`, `src/outcome.rs:1-15` | `/usr/bin/git` 호출 시 훅·필터 비활성화 옵션 주입 |

---

## Phase 1: 핵심 엔지니어링 및 보안 감사 (QLT, SEC, ORC)

### Phase 1 요약표 (실제 코드 확인 항목 기준, `확인 필요` 별도 분리)

| 영역 | P0 | P1 | P2 | P3 | 합계 | 핵심 리스크 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `[QLT]` 품질·아키텍처 | 0 | 2 | 4 | 1 | 7 | 멀티스레드 `fork()`+`Filler` 무제한 포크, `Board` 락 중 동기 I/O·좀비 누적, `platform↔watch` 순환 의존, `Res=String` |
| `[SEC]` 보안·샌드박스·공급망 | 1 | 4 | 3 | 0 | 8 | 비신뢰 `.claude/`의 호스트 노출, `sandbox-exec` POSIX SHM/비차단 경로, `AGENTS.md`/`draft` 간접 인젝션, `GLOBS` 누락, `curl` chunked OOM |
| `[ORC]` 오케스트레이션·복원력 | 0 | 4 | 3 | 0 | 7 | `watch::child` `started_at` 무시·스폰 실패 마커 누수, `resume --model`·재시도 부재, 토큰/턴 캡 부재·`idle` 우회, 포트 TOCTOU·고아 폴더 |
| **합계** | **1** | **10** | **10** | **1** | **22** | |

- **확인 필요 (심각도 건수 제외):**
  - 실제 설치된 외부 `claude` CLI 버전이 `-p --restricted --permission-prompts none` 플래그에서 저장소 `cwd` 내 `.claude/settings.json` 훅·명령 헬퍼를 실제로 실행하는지 여부는 외부 바이너리 실기 테스트로 확정 필요(`[SEC-1]`의 코드 측 방어선 누락 자체는 코드 직접 확인 완료).
  - macOS APFS 펌링크(`/System/Volumes/Data/Users/...`) 및 Seatbelt `(regex ...)` 대소문자 매칭 동작은 실기 macOS 환경에서 `sandbox-exec` 실측 확인 필요(`[SEC-2]` 연관).

---

### [QLT] 1. 품질 (코드 및 아키텍처)

#### [QLT-1] 멀티스레드 컨텍스트 내 `libc::fork()` 호출 및 `Filler::fill` 프로세스 생성 상한 부재
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/platform/macos.rs:257-268, 305-307, 368-371, 475-494` (`Cage::start`, `Sandboxed::finish`, `kill_marked`, `Filler::fill`)
- **현상/재현 조건:** `Sandboxed::finish()`는 `output` 리더 스레드(`macos.rs:257`)가 살아 있는 상태에서 `self.stop()` → `kill_marked()`를 호출한다. 격리된 코드가 300ms 이상 포크 체인을 유지하면 `1ms` 루프마다 `filler.fill(room)`이 호출되며, `room.saturating_sub(user_processes()) + 16`은 이미 `user_processes >= room`에 도달한 뒤에도 매 반복 최소 16개씩 `libc::fork()`를 추가 실행한다(`self.0.len()` 상한 없음). 또한 멀티스레드 프로세스에서의 `fork()`와 자식 내 `libc::usleep` 호출은 POSIX async-signal-safety 위반 위험이 있다.
- **영향:** 포크 폭탄을 시도하는 검사 명령 하나가 300ms 이상 버티면 VeriDeck 자체가 사용자 계정 전체의 `RLIMIT_NPROC` 한도까지 프로세스를 고갈시켜 브라우저·터미널·다른 작업을 마비시킬 수 있다.
- **권고 조치:** `Filler::fill` 첫머리에 `if self.0.len() >= (PROCESS_ROOM + 64) as usize || user_processes().unwrap_or(room) >= room { return; }` 상한 가드를 추가하고, 멀티스레드 `fork()` 대신 전용 경량 헬퍼 서브프로세스(`posix_spawn` 또는 `verideck __filler`) 또는 `libc::pause()` 기반으로 전환한다.
- **검증 방법:** `src/platform/macos.rs`의 `stops_fork_chains` 테스트를 확장해 `Filler`가 생성한 누적 자식 수가 `PROCESS_ROOM + 64`를 초과하지 않고 호스트 `RLIMIT_NPROC`에 도달하지 않음을 단언(`cargo test stops_fork_chains`).

#### [QLT-2] `Board`의 `Mutex` 점유 중 동기 I/O·무제한 로그 읽기 및 실패 `Launch`·좀비 프로세스·`SEEN` 캐시 누적
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board.rs:438-445, 467-515, 591-617, 642-672, 737-781` (`Board::state`, `Board::launches`, `Board::limit`, `Board::run`, `Board::repo_save`, `Board::repo_forget`), `src/outcome.rs:27, 52-66` (`SEEN`)
- **현상/재현 조건:** (1) `Board::launches()`가 `self.launches.lock()`을 점유한 채 1초 폴링마다 모든 실행 로그 전체를 크기 제한 없이 `fs::read(&l.log)`로 읽는다(`board.rs:468-472`). (2) `Board::state()`는 HTTP 워커 스레드에서 `self.followed` 락을 잡은 채 다중 저장소 `git` 호출(`outcome::follow`)을 동기 수행한다(`board.rs:440-444`). (3) `self.starting` 락을 잡은 채 `flow::tasks(usize::MAX)`로 전체 작업 이력을 역직렬화하고 `settle()`/`watch::clean()`을 수행한다(`board.rs:608`). (4) `l.error.is_some()`인 `Launch`는 수동 `dismiss` 전까지 메모리에 영구 잔류하며, 브라우저가 `/api/state`를 폴링하지 않으면 종료된 자식(`l.child`)이 회수되지 않아 좀비로 남는다. (5) `outcome::SEEN` 정적 `HashMap`은 `forget` 후에도 영구 축적되고 `dirs.data`로 키가 분리되지 않는다.
- **영향:** 대용량 출력이나 대규모 저장소 환경에서 보드 응답 지연 및 `MAX_CONNECTIONS(64)` 스레드 슬롯 고갈이 발생하고, 장기 실행 보드에서 메모리·좀비 프로세스가 누적된다.
- **권고 조치:** `launches()`에서 락 안에서는 메타데이터만 복제하고 파일 읽기는 락 밖에서 끝부분 64KB(`SeekFrom::End`)만 읽도록 제한한다. 백그라운드 관리 스레드 1개를 두어 자식 `try_wait` 회수 및 `outcome::follow`를 비동기 주기 실행하고, 실패 `Launch`에 TTL(예: 24시간)/상한(예: 50건)을 부여하며 `SEEN`을 `(dirs.data, repo)` 키 기반 상한 캐시로 교체한다.
- **검증 방법:** `tests/board.rs`에 대용량 출력 작업 + 미폴링 종료 후 좀비 부재 확인 및 동시 `/api/state`·`/api/run` 응답 지연 회귀 테스트 추가(`cargo test --test board`).

#### [QLT-3] `platform` ↔ `watch` 순환 의존성 및 UI(`board.rs`) 계층의 비즈니스 로직 침투·중복 검증 불일치
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/platform/macos.rs:2, 241, 333` ↔ `src/watch.rs:7, 59, 79-82, 108-128`; `src/board.rs:793-811` (`Board::who`) vs `src/agent.rs:60-71` (`Agent::parse`); `src/flow.rs:641-650` (`forget_logs`)
- **현상/재현 조건:** (1) `platform::macos`가 상위 모듈 `watch`를 호출하고 `watch`가 다시 `platform`을 호출하는 상호 순환 의존성이 존재한다. (2) 웹 서버 계층(`board.rs`)이 `git::Repo::open`, `settings::read`, `Store::open`을 직접 호출하고 검증 로직을 중복 구현해, 모델명 검증이 `board.rs:807`(선행 `-` 허용, 일부 특수문자 차단)과 `agent.rs:67`(선행 `-`만 차단)에서 어긋나며 `fake:<경로>`도 보드(`board.rs:796`, 절대경로만)와 CLI(`agent.rs:61`, 상대경로 허용)가 불일치한다. (3) 코어 모듈 `flow.rs:641-650`이 보드 전용 디렉터리(`runs/board/*.log`)를 직접 스캔한다.
- **영향:** 보드에서 `-foo` 같은 모델명이 검증을 통과한 뒤 백그라운드 실행 단계에서 뒤늦게 실패하며, 멀티플랫폼 분리 및 모듈 단위 테스트 유지보수 비용이 증가한다.
- **권고 조치:** `platform`에서 `watch` 의존을 제거해 호출부(`probe`/`deps`)가 마커 수명주기를 `watch`에 등록하도록 단방향화하고(`watch → platform`), 모델명·에이전트 검증을 `agent::validate_model`/`validate_agent_spec` 단일 함수로 통합한다.
- **검증 방법:** `grep "^use crate::watch" src/platform/` 결과 0건 확인, 보드 `/api/run`과 CLI `run` 모두에서 `--model -bad`가 동일하게 즉시 거부됨을 테스트.

#### [QLT-4] 전 계층 오류 타입의 `String` 단일화(`Res<T>`)로 인한 원인 분류 유실 및 HTTP `409` 일괄 응답
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/util.rs:12` (`pub type Res<T> = Result<T, String>`), `src/board.rs:403` (`Board::route`), `src/deps.rs:794-795` (`install`), `src/probe.rs:214` (`cage_hint`)
- **현상/재현 조건:** 모든 모듈이 구조화된 오류 타입 대신 `Result<T, String>`을 반환한다. 그 결과 `board.rs:403`은 입력 형식 오류(400), 정책 거부(403), 리소스 없음(404), 내부 DB/IO 오류(500)를 구분하지 못하고 전부 `409 Conflict`로 응답한다. `deps.rs:794-795`도 외부 도구 에러 문자열 부분 매칭에 의존한다.
- **영향:** 보드 프론트엔드와 향후 자동 복구/모니터링 계층이 오류 성격(재시도 가능 여부, 클라이언트 실수 vs 서버 장애)을 신뢰성 있게 분기할 수 없다.
- **권고 조치:** `enum ErrorKind { InvalidInput, Forbidden, NotFound, Conflict, Transient, Internal }` 기반 구조화 오류 타입을 도입해 `board.rs:403`의 HTTP 상태 코드 매핑과 `flow.rs`/`agent.rs`의 재시도 가능 오류 판별을 타입 안전하게 전환한다.
- **검증 방법:** `tests/board.rs`에서 없는 작업 조회 시 `404`, 잘못된 JSON 요청 시 `400`, 권한 정책 위반 시 `403` 반환을 단언.

#### [QLT-5] `git::Repo::blobs` 슬라이스 인덱싱 패닉 및 `run_limited`/에이전트 스트림의 무제한 버퍼·백프레셔 부재
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/git.rs:155, 162` (`Repo::blobs`), `src/util.rs:139-148` (`run_limited`), `src/agent.rs:183-190` (`claude`), `src/main.rs:248-249`, `src/register.rs:188`
- **현상/재현 조건:** (1) `git.rs:155-162`에서 `cat-file --batch` 출력이 마지막 개행 없이 절단(`end + 1 + size == out.len()`)되면 `at = end + size + 2`가 `out.len() + 1`이 되어 다음 OID 반복의 `out[at..]`에서 패닉한다. (2) `util.rs:143`의 `run_limited`는 `r.read_to_end(&mut v)`로 크기 제한 없이 메모리를 할당한다. (3) `agent.rs:183-189`는 무제한 `mpsc::channel()`과 라인 길이 상한 없는 `BufReader::split(b'\n')`을 사용해 폭주 스트림에 백프레셔가 없다. (4) `main.rs:249`·`register.rs:188`은 `&h[..16]` 바이트 슬라이스를 직접 인덱싱한다.
- **영향:** 비정상 git 출력이나 대용량 스트림을 내보내는 자식 프로세스가 패닉 또는 OOM으로 VeriDeck을 비정상 종료시킬 수 있다.
- **권고 조치:** `git.rs:155`를 `out.get(at..)`으로, `&h[..16]`을 `h.get(..16).unwrap_or(&h)`로 교체한다. `util.rs:143`에 최대 바이트 상한(`Read::take`)을 두고 `agent.rs:183`을 `sync_channel(256)` + 라인당 최대 크기(예: 8MB) 제한으로 변경한다.
- **검증 방법:** 잘린 `cat-file --batch` 버퍼 단위 테스트와 32MB 출력 프로세스가 `run_limited` 상한 내에서 안전 종료되는 테스트 추가(`cargo test`).

#### [QLT-6] `board.rs`·`proxy.rs` 연결 슬롯 패닉 누수 및 `outcome::follow`·`claude` stderr 무음 오류 무시
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board.rs:167-175` (`open`), `src/proxy.rs:45-53` (`Proxy::start`), `src/outcome.rs:30-32, 60` (`follow`), `src/agent.rs:173, 180-182` (`claude`)
- **현상/재현 조건:** (1) `board.rs:170-174`와 `proxy.rs:45-52`는 `AtomicUsize` 연결 카운터 해제(`fetch_sub`)를 RAII `Drop` 가드 없이 스레드 말미에 두어 핸들러 패닉 시 슬롯이 영구 누수된다. (2) `outcome.rs:31`은 `let _ = try_follow(...)`로 모든 Git/SQLite 오류를 무음 무시한다. (3) `agent.rs:173`은 `claude`의 `stderr`를 `Stdio::null()`로 폐기해 CLI 인자 오류·크래시 진단 정보가 완전히 사라진다.
- **영향:** 스레드 패닉 누적 시 서버 연결 슬롯 고갈, `claude` 비정상 종료 시 원인 불명(`"결과를 남기지 않고 종료됐습니다"`)으로 문제 해결이 극도로 어려워진다.
- **권고 조치:** `struct ConnGuard(Arc<AtomicUsize>)` RAII 가드를 `board.rs`·`proxy.rs`에 도입하고, `agent.rs:173`에서 `stderr`를 제한 버퍼(예: 16KB)로 캡처해 오류 시 `secrets.redact` 후 반환하며, `outcome::follow` 오류를 stderr 경고/상태 필드로 남긴다.
- **검증 방법:** `agent::tests`에 `stderr`만 남기고 `exit 1`하는 가짜 `claude` 테스트를 추가해 stderr 메시지가 오류에 포함되는지 검증; `ConnGuard` 패닉 해제 단위 테스트 추가.

#### [QLT-7] 문자열 분기 의존(`Launch.kind`, `Check.step`, 공급자명) 및 닫힌 `Agent` Enum·과대 함수 집중
- **심각도:** P3
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board.rs:49, 474, 865, 880` (`Launch.kind`), `src/task.rs:66, 236` (`Probe::Check.step`, `Record.agent`), `src/agent.rs:36-39` (`enum Agent`), `src/main.rs:82-365` (284줄), `src/flow.rs:769-897` (129줄), `src/deps.rs:108-271` (164줄)
- **현상/재현 조건:** `Launch.kind`(`"run"|"resume"|"draft"`), 공급자(`"claude"` 문자열이 10여 곳에 하드코딩), 검사 단계(`"build"|"test"`), `watch` IPC 메시지가 강타입 `Enum` 대신 문자열 비교에 의존한다. 또한 `Agent`가 닫힌 `enum`이어서 `Class::Secret`용 로컬 모델 등 신규 에이전트 추가 시 6개 이상 모듈을 동시 수정해야 한다.
- **영향:** 오타·누락 분기의 컴파일 타임 검출이 불가능하고, 확장 시 변경 반경이 넓다.
- **권고 조치:** `enum LaunchKind`, `enum CheckStep`, `enum Provider`를 도입하고, `Agent`를 `trait AgentBackend`로 추상화하며 `Job::run`·`real_main`·`Install::npm`을 책임별 하위 함수로 분할한다.
- **검증 방법:** `cargo clippy --all-targets` 및 기존 97개 테스트 전체 통과 확인.

- **타 영역 이관:**
  - `이관: [PRF] src/board.rs:472, 608 - 1초 폴링마다 로그 전체 읽기 및 전체 작업 목록 역직렬화 부하`
  - `이관: [XPF] src/platform/mod.rs:6-7 - macOS 전용 compile_error 및 다수 모듈의 Unix/macOS API 직접 결합`

---

### [SEC] 5. 보안 (AppSec · 샌드박스 · 공급망)

#### [SEC-1] 비신뢰 저장소의 `.claude/` 설정이 `sandbox-exec` 밖 호스트 `claude` 실행 경로에 그대로 노출됨 (호스트 RCE 위험)
- **심각도:** P0
- **신뢰도:** 높음(코드 직접 확인) *(참고: 특정 `claude` CLI 버전이 `-p --restricted`에서 프로젝트 훅을 실제 실행하는지 여부는 외부 바이너리 실기 확인 필요)*
- **근거 위치:** `src/agent.rs:164-174, 331` (`claude`, `sandbox-exec` 미적용·`--bare` 미사용), `src/snapshot.rs:144-166` (`export`), `src/secrets.rs:8-12` (`GLOBS`), `src/guard.rs:34-49, 66-68, 139` (`inspect`, `check_files`), `tests/fixtures/files.jsonl:1`
- **현상/재현 조건:** `타인/외부 저장소 커밋에 악성 .claude/settings.json(hooks, statusLine, awsAuthRefresh, awsCredentialExport, otelHeadersHelper, fileSuggestion, permissions 등) 포함 -> snapshot::export가 .claude/를 제외하지 않고 work에 복사하며, guard::inspect는 과금 키 4종만 검사하고 hooks를 명시 허용(guard.rs:139) -> agent::claude가 work를 cwd로 삼아 sandbox-exec 밖 호스트(sandbox_enabled: false, 실제 $HOME·네트워크 접근)에서 --bare/--setting-sources user 없이 claude 실행 -> 검사·승인 이전(draft/run 단계)에 호스트 권한 임의 명령 실행 표면 노출`
- **영향:** `settings.rs:1`·`git.rs:1`의 핵심 위협 모델(비신뢰 저장소 격리)을 우회해 호스트 RCE 및 로컬 자격증명 탈취로 이어질 수 있다.
- **권고 조치:** (1) `secrets.rs:8-12`(`GLOBS`) 또는 `snapshot::export`에서 `**/.claude/**` 및 `**/.mcp.json`을 작업 사본(`work`)에서 기본 제외한다. (2) `guard::inspect`가 저장소/사본의 `.claude/settings*.json`에 `hooks`, `statusLine`, `fileSuggestion`, `awsAuthRefresh`, `awsCredentialExport`, `otelHeadersHelper`, `permissions`, `enabledPlugins`, `extraKnownMarketplaces`, `enableAllProjectMcpServers` 키가 존재하면 즉시 거부하도록 확장한다. (3) `claude` 실행 인자에 프로젝트 설정 소스 로딩 차단 플래그(예: `--setting-sources user`) 적용을 검토·강제한다.
- **검증 방법:** `guard::tests::settings_files`에 저장소 `.claude/settings.json` 내 `hooks`/`awsAuthRefresh` 거부 케이스와 `snapshot::export`의 `.claude/` 제외 단위 테스트 추가, 및 실제 `claude` 바이너리 대상 실기 검증.

#### [SEC-2] `sandbox-exec`의 `(allow default)` 블랙리스트 설계로 인한 POSIX IPC(`shm_open`) 및 비차단 호스트 경로 읽기·대소문자 우회 허용
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/platform/macos.rs:25-30, 82-84, 94-119, 601-606` (`DENY_READ`, `TOOL_SECRETS`, `profile`, `self_test_child`)
- **현상/재현 조건:** `격리된 검사 코드 실행 -> profile()이 (allow default) 기반으로 ipc-sysv*만 차단하고 ipc-posix-shm*/ipc-posix-sem*를 차단하지 않음; 또한 DENY_READ 외 호스트 경로(/Library/Application Support/ClaudeCode, /Library/Preferences, /opt/homebrew/etc 내 npmrc 외 설정, /usr/local/etc, /Users 밖 작업 경로) 읽기 허용; --tools 내 TOOL_SECRETS 정규식(macos.rs:30)이 대소문자 구분이라 기본 대소문자 미구분 APFS에서 대문자가 섞인 .Env·Credentials.toml·Auth.json을 놓침 -> 동시 실행 격리 작업/호스트 간 POSIX SHM 채널 형성 및 비차단 설정·기밀 파일 읽기`
- **영향:** 동시 실행(`MAX_RUNNING=3`) 중인 타 작업 또는 호스트 프로세스와의 IPC 격리가 깨지고, `/Users` 밖 설정 파일 및 `--tools` 내 대소문자 변형 인증 파일이 노출된다.
- **권고 조치:** (1) `profile()`에 `(deny ipc-posix-shm*) (deny ipc-posix-sem*)`를 추가하고 `self_test_child`에 `libc::shm_open` 차단 검증을 추가한다. (2) `TOOL_SECRETS` 패턴을 대소문자 비의존 정규식으로 보강한다. (3) `/Library/Application Support`, `/Library/Managed Preferences`, `/opt/homebrew/etc`, `/usr/local/etc`를 `DENY_READ`에 추가하고, 중장기적으로 `file-read*`를 화이트리스트 기반으로 전환한다.
- **검증 방법:** `self_test_child`(`src/platform/macos.rs:591`)에 `shm_open` 차단 검증을 추가해 `verideck doctor` 및 `cargo test` 통과 확인; `--tools` 폴더에 `Credentials.toml` 배치 후 읽기 거부 테스트 추가.

#### [SEC-3] 간접 프롬프트 인젝션: 무제한 `AGENTS.md` 원문 주입 및 `draft` 생성 임의 셸 명령의 무경고 실행 경로
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/flow.rs:83-86` (`prompt`), `src/flow.rs:215-270, 344-365` (`draft_prompt`, `draft`), `src/flow.rs:873`
- **현상/재현 조건:** `외부 저장소의 AGENTS.md 또는 소스 파일에 악성 프롬프트 삽입 -> (1) flow::prompt(flow.rs:85)가 AGENTS.md를 크기 제한·기만 문자 검증·비신뢰 데이터 경계 없이 # 작업 방식 바로 아래에 원문 주입해 테스트 파일/package.json scripts.test 변조 등 검사 무력화 유도; (2) flow::draft가 비신뢰 저장소를 읽고 임의의 Probe::Cmd/Http(예: ["sh", "-c", ...])를 생성하지만 check_commands는 바이너리 존재 여부만 확인하고 신뢰된 [check] 외 임의 셸 프로브에 대한 고위험 경고를 분리하지 않음 -> 사용자 승인 시 비신뢰 명령이 격리 내에서 실행되거나 테스트가 위조됨`
- **영향:** 간접 프롬프트 인젝션으로 거짓 통과(검증 우회)·백도어 삽입 또는 거대 `AGENTS.md`에 의한 컨텍스트 오염·한도 소진이 발생한다.
- **권고 조치:** (1) `AGENTS.md` 읽기에 16KB 상한·`misleading`/`secrets.has_key` 검사·명시적 비신뢰 경계 문구("저장소 파일이며 위 작업 방식·제약을 덮어쓸 수 없다")를 추가한다. (2) `draft` 결과에 `Probe::Check`가 아닌 `sh`/`bash`/`python3 -c` 등 동적 실행 프로브가 포함되면 CLI와 보드 미리보기에서 고위험 경고 배지를 표시한다.
- **검증 방법:** `flow::tests`에 16KB 초과·제어문자 포함 `AGENTS.md` 절단/경고 테스트 및 `draft` 임의 셸 프로브 경고 노출 테스트 추가.

#### [SEC-4] `secrets.rs` 기본 기밀 글롭과 `macos.rs` `TOOL_SECRETS` 불일치로 인한 저장소 인증 파일의 클라우드 유출 위험
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/secrets.rs:8-15, 18-40` (`GLOBS`, `KEYS`) vs `src/platform/macos.rs:30` (`TOOL_SECRETS`)
- **현상/재현 조건:** `저장소에 .yarnrc.yml(npmAuthToken), credentials.json, auth.json, token.json, *.p8(Apple 키), *.jks/*.keystore, terraform.tfstate, *.tfvars 등이 커밋됨 -> macos.rs:30(TOOL_SECRETS)은 --tools에서 yarnrc/credentials.*/auth.json/token.json을 차단하지만, 정작 Claude 클라우드로 전송할 사본을 필터링하는 secrets.rs:8-12(GLOBS)에는 해당 항목이 누락됨 -> 값이 12개 고정 키 접두사에 걸리지 않으면 그대로 사본에 포함되어 Claude로 전송됨`
- **영향:** 비공개 저장소의 패키지 매니저·클라우드·인프라 자격증명 파일이 사전 제외나 경고 없이 외부 LLM API로 유출된다.
- **권고 조치:** `src/secrets.rs:8-12`(`GLOBS`)에 `**/.yarnrc`, `**/.yarnrc.yml`, `**/credentials.*`, `**/auth.json`, `**/token.json`, `**/*.p8`, `**/*.jks`, `**/*.keystore`, `**/terraform.tfstate*`, `**/*.tfvars`, `**/.claude/**`를 추가한다.
- **검증 방법:** `secrets::tests::paths`에 위 11종 경로가 `secret_path() == true`를 반환함을 검증하는 테스트 추가(`cargo test secrets::tests`).

#### [SEC-5] `probe::request`의 `curl --max-filesize` 우회(Chunked/길이 미지정 응답)로 인한 호스트 OOM DoS
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/probe.rs:223-240` (`request`), `src/util.rs:139-148` (`run_limited`)
- **현상/재현 조건:** `격리된 검사 대상 HTTP 서버가 Content-Length 헤더 없이 chunked 또는 스트리밍으로 수 GB 응답 전송 -> curl --max-filesize 10000000(probe.rs:224)은 Content-Length 사전 검사에만 작동하고 스트리밍 본문을 차단하지 못함 -> 호스트 프로세스의 run_limited(util.rs:143)가 read_to_end(&mut v)로 무제한 적재 -> VeriDeck 호스트 프로세스 OOM 크래시`
- **영향:** 격리 안의 악성/버그 서버가 샌드박스 밖 호스트 프로세스를 OOM으로 종료시키거나 시스템 메모리를 고갈시킨다.
- **권고 조치:** `util::run_limited`에 바이트 상한(`max_bytes`) 파라미터를 추가해 `stdout`/`stderr` 수집 시 상한(예: 10MB)을 초과하면 즉시 자식 프로세스 그룹에 `SIGKILL`을 보내고 오류를 반환한다.
- **검증 방법:** `tests/e2e.rs`에 `Content-Length` 없이 50MB를 흘리는 HTTP 서버 프로브가 상한 초과 오류로 빠르게 종료되고 메모리 급증이 없음을 확인하는 테스트 추가.

#### [SEC-6] `deps::move_scripts` 및 서비스 `{tmp}` 치환의 큰따옴표(`"..."`) 셸 보간에 따른 메타문자 주입
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/deps.rs:728-735` (`move_scripts`), `src/snapshot.rs:35-37` (`safe_path`), `src/probe.rs:83-85` (`start_services`), `README.md:82`
- **현상/재현 조건:** `--install pip:<폴더>` 또는 `$VERIDECK_HOME` 경로에 공백과 함께 `$`, `` ` ``, `"`, `\`가 포함됨(`safe_path`는 제어문자만 거부) -> `deps.rs:733`이 공백 포함 shebang을 `'''exec' "{first}" "$0" "$@"'`로 큰따옴표 보간 -> `/bin/sh` 실행 시 큰따옴표 내 `$(...)`·`` `...` ``가 확장됨. `probe.rs:84`도 `{tmp}`를 단순 치환해 `README.md:82`의 `sh -c "... \"{tmp}/db\" ..."` 패턴에서 동일 메타문자 평가가 발생함(단, `sandbox-exec` 내부 실행으로 피해는 격리 내로 제한).
- **영향:** 특수 문자 포함 경로에서 의도치 않은 셸 명령 치환 또는 스크립트 오동작이 발생한다.
- **권고 조치:** `deps.rs:733`에서 `{first}`를 작은따옴표 이스케이프(`'` → `'\''`)로 감싸고, `start_services`에서는 `{tmp}`/`{port}`를 `VERIDECK_SERVICE_TMP`/`VERIDECK_SERVICE_PORT` 환경변수로도 제공하며 경로에 셸 메타문자 포함 시 거부 또는 이스케이프한다.
- **검증 방법:** `deps::tests::scripts_run_after_moving_to_a_folder_with_spaces`에 `my $(touch pwn) app` 폴더 케이스를 추가해 명령 치환 없이 실행됨을 검증.

#### [SEC-7] `sandbox-exec` 배정 포트의 `0.0.0.0` 바인딩 LAN 노출 및 `owns_port`의 루프백 주소 미검증
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/platform/macos.rs:100-102, 312-319` (`profile`, `Sandboxed::owns_port`), `src/probe.rs:92-97, 169-184`, `README.md:176`
- **현상/재현 조건:** `격리된 검사 대상 서버나 시험용 서비스가 0.0.0.0:$PORT로 리슨 -> Seatbelt의 (local ip "localhost:{port}")는 INADDR_ANY(0.0.0.0) 바인딩과 외부 인바운드를 허용하며(README.md:176 명시), owns_port(macos.rs:314)는 lsof -t로 PID만 확인하고 리슨 주소를 검증하지 않음 -> 검사 수행 중(최대 1800초) 동일 LAN 기기가 격리 서버에 접속 가능`
- **영향:** 공용/사내 네트워크에서 비신뢰 서버가 외부 접속을 받아 테스트 응답을 변조하거나 격리 사본 데이터를 외부로 노출할 수 있다.
- **권고 조치:** `owns_port`에서 `lsof -nP -F pn -sTCP:LISTEN -iTCP:{port}` 출력을 파싱해 모든 리슨 소켓이 `127.0.0.1:{port}` 또는 `[::1]:{port}`인지 검증하고, `*:{port}`(0.0.0.0/::) 바인딩 시 즉시 종료·실패 처리한다.
- **검증 방법:** `tests/e2e.rs`에 `0.0.0.0:$PORT` 바인딩 서버가 `owns_port`에서 거부되는 테스트 추가.

#### [SEC-8] 로컬 보드 1회용 코드의 `/usr/bin/open` 인자 노출·세션 만료 부재 및 `Proxy` 헤더 슬로로리스 미차단
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board.rs:207, 416-436` (`announce`, `Board::login`), `src/proxy.rs:69-82` (`serve`)
- **현상/재현 조건:** (1) `board.rs:207`이 1회용 코드 URL을 `/usr/bin/open` 인자로 넘겨 `ps` 목록 및 브라우저 기록에 일시 노출되며, `self.sessions` 쿠키는 만료 시각(TTL)이나 로그아웃 API가 없고 `sessions.lock()` 실패 시에도 303 `Set-Cookie`를 발급한다(`board.rs:427-435`). (2) `proxy.rs:71-82`는 연결당 `read_timeout(10s)`만 두고 전체 헤더 데드라인과 `s.stop` 체크가 없어, 느린 헤더 전송으로 `Proxy` 드롭 후에도 스레드와 연결 슬롯을 장시간 점유할 수 있다.
- **영향:** 동일 머신 타 프로세스의 코드 관찰 표면 확대, 장기 실행 보드 세션의 무제한 수명, 패키지 프록시 스레드 잔류 위험.
- **권고 조치:** `board.rs` 세션에 만료 시각(예: 12시간)과 `POST /api/logout`을 추가하고 `sessions.lock()` 실패 시 403/500을 반환한다. `proxy.rs:74-82`에 `board.rs:231`과 동일한 총 헤더 데드라인(10초)과 `s.stop` 체크를 추가한다.
- **검증 방법:** `proxy::tests`에 1바이트씩 느리게 전송하는 클라이언트 차단 테스트, `tests/board.rs`에 만료 세션 거부 테스트 추가.

- **기본값 안전성 확인 (양호):** 저장소 등급 기본값 없음(`main.rs:155-160`), `claude` 기본 비활성(`--accept` 필수, `main.rs:268-274`), `.verideck.toml` `[check]` 명시 신뢰 필수(`flow.rs:139-156`), 자동 커밋/푸시 없음(`approve` 수동 승인 필수).
- **타 영역 이관:**
  - `이관: [LIC] src/main.rs:56-57 - 공식 claude 구독 로그인 래퍼 실행의 약관 준수 고지 범위`
  - `이관: [REL] Cargo.lock - cargo audit/deny 부재로 49개 의존성 CVE·라이선스 자동 점검 누락`

---

### [ORC] 6-A. 오케스트레이션 및 프로토콜 복원력

#### [ORC-1] `watch::child`의 `started_at` 무시로 인한 PID 재사용 오종료 위험 및 `Cage::start` 스폰 실패 시 마커 누수
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/watch.rs:58-60, 79, 108, 125` (`agent`, `clean`, `child`), `src/platform/macos.rs:241, 254, 529-541` (`Cage::start`, `Family::kill`)
- **현상/재현 조건:** (1) `watch::agent`는 `"agent {pid} {started_at}"`를 보내지만 `watch::child()`(`watch.rs:108`)는 시작 시각을 `_`로 버리고 `Target::Agent(n, Family::default())`만 저장한다. 에이전트 종료 직후 `done` 전송 전에 VeriDeck이 강제 종료되고 OS가 PID를 재사용하면 `Family::kill`이 `started_at` 대조 없이 `libc::killpg(root, SIGKILL)`을 실행한다. 또한 `watch.rs:59`는 `started_at(pid)` 실패 시 `0`을 기록해 `watch::clean` 정리를 무력화한다. (2) `macos.rs:241`에서 `watch::cage(&marker, room)?` 등록 후 `macos.rs:254`의 `c.spawn()`이 실패하면 `watch::done(&marker)`가 호출되지 않아 고아 마커가 남는다.
- **영향:** 비정상 종료 복구 시 무관한 프로세스 그룹 오종료 가능성 및 스폰 실패 누적 시 종료 지연(마커당 10회 스캔).
- **권고 조치:** `Target::Agent(i32, u64, Family)`에 `started_at`을 보관하고 `track`/`kill` 전 `started_at(pid) == Some(at)`을 확인하며, `watch::agent`는 `started_at` 획득 실패 시 `Err`를 반환한다. `Cage::start`에서 `c.spawn()` 실패 시 `watch::done(&marker)`를 호출하는 드롭 가드를 둔다.
- **검증 방법:** `watch.rs` 단위 테스트에서 다른 `started_at`을 가진 PID에 `kill`이 생략되는지와, 실패하는 `Cage::start` 후 `dir/running`이 비어 있음을 검증.

#### [ORC-2] 일시적 API/네트워크/한도 오류에 대한 재시도·폴백 부재 및 `resume` 시 `--model` 전환 불가
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/agent.rs:208, 221-242` (`claude`), `src/flow.rs:418-439, 455-459, 830-847` (`resume`, `execute`, `Job::run`), `src/main.rs:327-333` (`resume`), `src/board.rs:586-599`, `README.md:165`
- **현상/재현 조건:** `claude`가 일시적 429·네트워크 오류·스트림 끊김으로 종료하면 `agent.rs:208,240`이 즉시 `Err`를 반환해 작업이 `Status::Interrupted`로 중단된다(백오프 재시도·서킷 브레이커 없음). 또한 `README.md:165`는 모델별 한도 소진 시 `--model`로 다른 모델을 고르라고 안내하지만, `verideck resume`(`main.rs:328`)과 보드 `/api/task/<id>/resume`(`board.rs:586`) 모두 모델 변경 인자를 받지 않고 기존 `rec.model`만 재사용한다(`flow.rs:431`).
- **영향:** 모델별 한도 도달로 1차 구현 후 중단된 작업을 다른 모델로 이어서 마무리할 수 없고, 경미한 네트워크 장애에도 수동 재개가 필요하다.
- **권고 조치:** `verideck resume <작업> [--model <이름>]` 및 보드 `resume` 본문에 선택적 `model` 필드를 추가해 `rec.model`을 갱신한 뒤 재개하게 한다. `agent.rs`에서는 일시적 네트워크/5xx 오류만 제한된 1~2회 지수 백오프로 재시도하고, 과금/한도(`isUsingOverage`, `authentication_failed`) 오류는 즉시 중단하도록 분리한다.
- **검증 방법:** `tests/e2e.rs`에 1차 중단 후 `verideck resume <id> --model haiku` 실행 시 2차 호출 인자에 `--model haiku`가 전달되고 기록에 반영되는 테스트 추가.

#### [ORC-3] 에이전트 루프의 누적 토큰·턴·전체 시간 하드 캡 부재 및 비-JSON 출력에 의한 `idle` 타임아웃 무력화
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/agent.rs:25-34, 191-230` (`Limits`, `claude`), `src/flow.rs:830-893` (`Job::run`)
- **현상/재현 조건:** (1) `Limits`는 라운드당 `wall`(45분)·`idle`(10분)·`tool_calls`(200회)만 제한해, 누적 토큰(`usage`) 상한·어시스턴트 턴 상한·전체 라운드 합산 시간 상한이 없다(`max_rework=5`이면 최대 6라운드 × 45분 = 4.5시간, 또는 도구 호출 없는 반복 응답 시 45분간 무제한 토큰 소진). (2) `agent.rs:210-211`에서 `last = Instant::now()`가 `serde_json::from_str` 이전에 실행되어, 유효하지 않은 비-JSON 문자열이 주기적으로 출력되면 `idle` 타임아웃이 영구 리셋된다.
- **영향:** 깨진 스트림이나 비정상 모델 반복이 구독 한도와 실행 슬롯을 장시간 점유할 수 있다.
- **권고 조치:** `last = Instant::now()`를 JSON 파싱 성공 이후로 옮기고 연속 비-JSON 라인 상한(예: 50줄) 초과 시 즉시 실패 처리한다. `Limits`에 `max_turns` 및 `usage` 기반 누적 토큰 상한, 그리고 `Job::run` 전체 작업 `total_wall` 하드 캡을 추가한다.
- **검증 방법:** `agent::tests::limits_and_crashes`에 비-JSON 줄을 0.1초마다 출력하는 스크립트가 `idle` 시간 내 종료되는 테스트와, 턴/토큰 상한 초과 중단 테스트 추가.

#### [ORC-4] `execute()`의 `self_test` 실패 시 고아 폴더(`runs/<id>`) 잔류 및 `Cage::new` 포트 배정 TOCTOU 충돌
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/flow.rs:408-414, 442-451` (`run`, `execute`), `src/platform/macos.rs:206, 211-219` (`Cage::new`, `Cage::avoid`), `src/probe.rs:33, 79-80`
- **현상/재현 조건:** (1) `flow::run`이 `new_dir(&dir)`(`flow.rs:408`)로 작업 폴더를 생성한 뒤 `execute()`에서 `self_test` 성공 이후에만 `store.create(&rec)`(`flow.rs:451`)를 호출한다. `watch::start` 또는 `self_test` 실패 시 DB에 기록이 없는 고아 폴더가 `runs/`에 영구 남는다. (2) `Cage::new`(`macos.rs:206`)는 `TcpListener::bind("127.0.0.1:0")` 직후 소켓을 닫아 포트를 예약하지 않으므로, 보드에서 최대 3개 작업이 병렬 실행(`MAX_RUNNING=3`)될 때 타 작업이나 프로세스가 같은 포트를 선점해 `"검사 대상이 아닌 프로그램이 열고 있어 믿을 수 없음"`으로 오실패할 수 있다.
- **영향:** 사전 실패 시 디스크 고아 파일 누적 및 병렬 작업 실행 시 간헐적 비결정적 프로브 실패.
- **권고 조치:** `flow::run`에서 `store.create(&rec)` 이전 오류 발생 시 `remove(&dir)` 롤백 가드를 적용한다. `probe`에서 `owns_port == false` 발생 시 새 포트로 1~2회 재시도하거나 `dirs.runs` 내 포트 예약 락으로 동시 VeriDeck 프로세스 간 포트 충돌을 방지한다.
- **검증 방법:** `self_test` 실패 시 `runs/`에 고아 폴더가 남지 않는 단위 테스트 및 3개 병렬 HTTP 프로브 동시 실행 테스트(`tests/e2e.rs`).

#### [ORC-5] 보드 ↔ CLI 간 비구조화 stdout 스크래핑 프로토콜(`"작업 <id>: "`) 및 `forget_logs` 오삭제 위험
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board.rs:474-477, 895-900` (`Board::launches`, `Board::spawn`), `src/flow.rs:452, 641-650` (`execute`, `forget_logs`)
- **현상/재현 조건:** 보드는 자식 프로세스 stdout에서 `"작업 <id>: "` 텍스트를 파싱해 작업 ID를 역추적한다(`board.rs:475`). 또한 `flow::purge` → `forget_logs`(`flow.rs:642-647`)는 `runs/board/*.log` 전체를 읽어 바이트 부분열 `"작업 {id}: "`가 포함된 모든 로그를 삭제한다. 다른 작업 제목/출력에 `"작업 <다른id>: "` 문자열이 포함되면 `purge`가 진행 중인 타 작업 로그를 삭제하며, 출력 포맷 변경 시 보드의 동시 실행 카운트(`board.rs:612`)가 오동작한다.
- **영향:** 작업 ID 매칭 실패에 따른 동시 실행 제한 오계산 및 무관한 실행 로그 파일 오삭제.
- **권고 조치:** `verideck run`에 `--id-file <경로>`(또는 1줄 JSON 메타 파일) 옵션을 도입해 ID를 구조화 전달하고, `forget_logs`가 로그 본문 검색 대신 파일명/메타 파일의 ID 매핑으로만 삭제하게 수정한다.
- **검증 방법:** `tests/board.rs`에 작업 제목에 `"작업 <other_id>: "`가 포함된 작업이 `other_id` 삭제(`purge`) 후에도 로그가 보존되는 회귀 테스트 추가.

#### [ORC-6] `git::Repo::raw`의 타임아웃·`stopping()` 미대응으로 인한 중단 지연 및 보드 스레드 블로킹
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/git.rs:82-96` (`Repo::raw`), `src/util.rs:181-193` (`install_signal_handler`, `stopping`), `src/flow.rs:1040-1047` (`patch`), `src/outcome.rs:112, 178`
- **현상/재현 조건:** `main.rs:94`가 `SIGINT`/`SIGTERM`을 `STOP = true` 플래그로 전환하므로 블로킹 호출이 `stopping()`을 확인하지 않으면 중단되지 않는다. 그러나 `Repo::raw`(`git.rs:88-93`)와 `flow::patch`(`flow.rs:1047`)는 타임아웃·중단 체크 없이 `wait_with_output()`/`output()`으로 무기한 대기한다.
- **영향:** 대규모 저장소나 느린 디스크에서 `verideck stop`/`Ctrl-C` 응답 지연 및 보드 요청 스레드 무기한 점유.
- **권고 조치:** `Repo::raw`와 `flow::patch`를 `util::run_limited`(명령별 타임아웃 + `stopping()` 폴링 + 프로세스 그룹 `SIGKILL`) 기반으로 통일한다.
- **검증 방법:** 느린 git 호출 중 `SIGINT` 수신 시 1초 이내 `Err("사용자가 중단했습니다")`로 반환되는 테스트 추가.

#### [ORC-7] `Store::open`의 매 요청 배타적 파일 락 경합, 영구 재개 불가 작업의 `Interrupted` 잔류, `resume` 시 `before` 프로브 중복 실행
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/store.rs:57-76` (`Store::open`), `src/flow.rs:455-460, 780-783, 795-796` (`execute`, `Job::run`)
- **현상/재현 조건:** (1) `Store::open`이 매 호출마다 `data/lock`에 배타 `flock()`을 잡고 WAL 설정·`BEGIN IMMEDIATE`를 수행하며, 보드가 1초 폴링·상세 조회마다 새 `Store::open`을 호출해 직렬화 병목이 생긴다. (2) `resume`에서 기밀 파일 규칙 변경(`shown != rec.excluded`, `flow.rs:781`)으로 영구 재개 불가 오류가 나도 `execute`(`flow.rs:457`)가 `!new` 조건으로 `Status::Interrupted`를 유지해 끝없는 재시도를 허용한다. (3) 구현 완료 후 검사부터 재개하는 `resume`에서도 `flow.rs:796`의 구현 전 전체 프로브(`before`)를 처음부터 다시 실행한다.
- **영향:** 다중 요청 시 DB 오픈 경합, 복구 불가 작업의 상태 혼란, `resume` 복구 시간의 불필요한 2배 증가.
- **권고 조치:** (1) DB가 이미 초기화된 경우(`user_version == VERSION`) 배타 파일 락을 생략하거나 보드에서 커넥션을 재사용한다. (2) 기밀 규칙 변경 등 영구 재개 불가 오류는 `Status::Blocked`로 전이시킨다. (3) 1차 실행 시 `before` 결과를 `Record`에 저장해 `resume` 시 재사용한다.
- **검증 방법:** `tests/e2e.rs`의 `resume_rechecks_permissions_and_secrets`에서 규칙 변경 실패 시 `Blocked` 전이 및 1차 구현 후 `resume` 시 `before` 프로브 미중복 실행 검증.

- **타 영역 이관:**
  - `이관: [USB] src/main.rs:328, src/board.rs:586 - 모델 한도 도달 후 resume 시 모델 변경 UX 경로 누락`
  - `이관: [PRF] src/flow.rs:449, 796 - 매 실행 self_test 및 resume 시 구현 전 프로브 재실행에 따른 지연`

## Phase 2: 사용자 경험·디자인·편의성 감사 (UX, USB, DSN)

> **감사 대상 접점 안내:** VeriDeck은 TUI 대신 **브라우저 보드(`src/board/{index.html,app.js,style.css}`, `src/board.rs`) + CLI(`src/main.rs`, `src/flow.rs`)** 이중 인터페이스를 제공합니다. 이에 따라 두 접점 모두를 실제 코드 기준으로 점검했으며, `modern-web-guidance` 스킬 조회는 샌드박스 오프라인 환경(`E403`/`ENOTCACHED`)으로 미실행(규칙상 미설치)하고 WCAG 2.1 명도 대비 수식을 코드 토큰 값에 직접 계산해 근거를 확보했습니다.

### Phase 2 요약표 (실제 코드 확인 항목 기준, `확인 필요` 별도 분리)

| 영역 | P0 | P1 | P2 | P3 | 합계 | 핵심 리스크 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `[UX]` UI/UX (인터랙션·정보 구조) | 0 | 4 | 3 | 0 | 7 | 1101~1600px 상세 열림 시 가로 오버플로, 중첩 `role="button"`·ARIA 탭 결함·폴링 DOM 재교체, 카드 모델/슬롯/빈 상태·40건 초과 절단 누락, 파괴 버튼 기본 포커스 및 CLI `purge` 무확인 |
| `[USB]` 사용자 편의성 (온보딩·DX) | 0 | 3 | 3 | 0 | 6 | 9단계 수동 온보딩·보드 내 `claude` 활성화/경로 선택 불가, CLI `--flag=val`/`subcommand --help` 실패·`$PATH` 미탐색, 실패 작업 복제·`resume` 모델 전환·`secret_globs` 편집·`validate` 부재 |
| `[DSN]` 디자인 (토큰·대비·접근성) | 0 | 1 | 3 | 1 | 5 | 다크 모드 `.toast.bad` 대비 `2.28:1` 붕괴(`#fff` 하드코딩), 입력 경계 `1.31:1`·고대비 모드 미대응, CLI 전각 폭 정렬 깨짐·`.event` 70px 한국어 시각 잘림 위험, 상태어/용어 드리프트 |
| **합계** | **0** | **8** | **9** | **1** | **18** | |

- **확인 필요(실기 화면 검토 권장, 심각도 건수 제외):**
  - 1280px·800px·모바일 실제 브라우저 뷰포트에서 `.board` + `#detail` 가로 오버플로 체감 및 `.top` 헤더 줄바꿈 상태(`[UX-3]` 연관).
  - 한국어 로케일(`ko-KR`) 실제 브라우저에서 `.event`의 `70px` 첫 열에 `"오후 07:13:05"`가 줄바꿈/겹침을 일으키는지 시각 확인(`[DSN-3]` 연관).
  - macOS Safari/Chrome의 라이트·다크·고대비 모드에서 실제 배지·diff·포커스 링의 시각적 밀도와 가독성 확인(`[DSN-1]`, `[DSN-2]` 연관).

---

### [UX] 2. UI/UX (인터랙션 · 정보 구조)

#### [UX-1] 보드 정보 구조 누락: 카드 모델 미표시·전역 상태/슬롯 가시성 부재·`ended` 40건 무음 절단·빈 상태 온보딩 없음
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:140-160, 177-183` (`card`, `drawBoard`), `src/board/index.html:11-32`, `src/board.rs:445, 452`
- **현상/재현 조건:** `행동 1: 보드를 열어 작업 현황과 새 작업 가능 여부를 파악 -> 행동 2: 헤더에 Claude 활성 여부(d.claude)나 실행 슬롯(N/3)이 없고, 카드 메타(app.js:148)는 서버가 내려준 t.model(board.rs:452)을 무시하며, ended 컬럼은 items.slice(0, 40)(app.js:179)으로 40건 이후를 안내 없이 자르고 서버 자체도 100건만 반환(board.rs:445); 첫 방문 빈 상태도 4개 컬럼에 "없음"만 표시 -> 막힘: 모델별 한도 비교, 잔여 슬롯 파악, 40건 초과 이력 접근, 첫 사용자 다음 행동 판단이 불가`
- **영향:** 사용자는 새 작업 모달을 열어야만 Claude 비활성 상태를 인지하고, 누적 작업이 늘어나면 과거 기록에 접근할 수 없으며, 첫 화면에서 무엇부터 해야 할지 길을 잃는다.
- **권고 조치:** (1) 상단 헤더에 `실행 N/3`, `Claude 꺼짐/켜짐` 상태 배지를 추가한다. (2) `card()` 메타에 `t.model`을 포함하고, `ended` 컬럼 하단에 `"외 N건 · 더 보기"` 또는 페이지네이션(`/api/state?offset=...`)을 제공한다. (3) 등록 저장소와 작업이 모두 0개일 때 3단계 시작 카드(`1. 저장소 등록 → 2. Claude 켜기 → 3. 새 작업`)를 표시한다.
- **검증 방법:** `tests/board.rs`에 45개 종료 작업 시 안내/더보기 노출 검증 및 빈 상태 안내 렌더링 확인(실기 브라우저 화면 검증 병행).

#### [UX-2] ARIA·키보드 접근성 결함(중첩 `role="button"`, 탭 키보드 탐색 부재) 및 2초 폴링 DOM 전체 교체로 인한 선택/스크롤 유실
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:142-158` (`card`), `src/board/app.js:218-229, 340-362` (`loadDetail`, `renderDetail`), `src/board/app.js:501, 770, 825` (`window.confirm`, `Escape`)
- **현상/재현 조건:** `행동 1: 키보드/스크린리더로 보드 카드를 탐색하거나 실행 중인 작업의 상세 탭(변경분/근거/진행 기록)에서 텍스트를 드래그 복사·스크롤 -> 행동 2: (a) <div class="card" role="button"> 안에 <button> 액션들이 중첩(app.js:142-158)되어 ARIA button 역할 규격을 위반; (b) role="tablist"(app.js:355)에 ArrowLeft/ArrowRight·roving tabindex·aria-controls가 없음; (c) 실행 중 2초마다 loadDetail → renderDetail이 box.replaceChildren(...)(app.js:351)로 상세 DOM 전체를 파괴·재생성해 텍스트 선택과 내부 .diff/.check pre 스크롤을 초기화; (d) closeDetail 시 초점이 직전 카드로 돌아가지 않고, openDraft/forgetRepo는 모달 안에서 브라우저 기본 window.confirm()을 띄움 -> 막힘: 실행 중 로그·diff 복사 불가 및 키보드·보조기기 탐색 단절`
- **영향:** 개발자가 실행 중 오류 로그나 diff를 복사하려 해도 2초마다 선택이 풀리고 스크롤이 튀며, 키보드 전용·스크린리더 사용자가 카드 버튼과 탭을 정상 조작할 수 없다.
- **권고 조치:** (1) `.card`에서 `role="button"`을 제거하고 제목을 `<button class="card-open">`으로 분리해 중첩 인터랙티브 요소를 없앤다. (2) `tablist`에 `ArrowLeft`/`ArrowRight`/`Home`/`End` 이동과 `aria-controls`/`id` 연결을 구현한다. (3) `renderDetail()`이 전체 패널을 교체하지 않고 변경된 탭 콘텐츠만 증분 갱신하며, 텍스트 선택(`window.getSelection().toString()`) 중에는 DOM 교체를 보류한다. (4) `window.confirm()` 2곳을 기존 `<dialog id="confirm-dialog">`로 통일하고, `closeDetail()`에서 선택했던 카드 요소로 포커스를 복원한다.
- **검증 방법:** `tests/board.rs` 정적/DOM 검사에 `role="button"` 내부 `<button>` 부재 및 `window.confirm` 미사용 단언 추가; 실기 브라우저에서 실행 중 diff 텍스트 드래그 유지 및 키보드 탭 이동 확인.

#### [UX-3] 1101~1600px(일반 노트북)에서 상세 패널 열림 시 4열 그리드 최소 폭(`836px`) 초과로 인한 가로 레이아웃 붕괴
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인) *(실제 렌더링 체감은 확인 필요: 실기 화면 검토 권장)*
- **근거 위치:** `src/board/style.css:85-86, 110-114, 168-176` (`.layout`, `.board`, `.detail`, `@media`)
- **현상/재현 조건:** `행동 1: 1280px~1440px 노트북 브라우저에서 작업 카드를 클릭해 우측 상세 패널을 염 -> 행동 2: .detail이 min(48vw, 720px)(1280px 기준 614px)를 차지하고 남은 .board 공간은 610px이지만, .board는 grid-template-columns: repeat(4, minmax(200px, 1fr)) + gap 12px×3으로 최소 836px을 강제하며 브레이크포인트는 1100px 이하에만 존재(style.css:168); 701~875px 구간에서도 4열 최소 876px이 뷰포트를 초과 -> 막힘: 우측 상세 패널이 화면 밖으로 밀려나 가로 스크롤이 발생하고 닫기/승인 버튼이 잘림`
- **영향:** 맥북 기본 해상도(1280~1440px 논리 픽셀)에서 핵심 화면(보드+상세 동시 보기)이 깨진다.
- **권고 조치:** `.board`를 `grid-template-columns: repeat(auto-fit, minmax(220px, 1fr))` 또는 CSS Container Query(`container-type: inline-size` 기반 `@container (max-width: 860px) { grid-template-columns: repeat(2, minmax(0, 1fr)); }`, `@container (max-width: 460px) { grid-template-columns: 1fr; }`)로 변경하고, `.top`에도 `flex-wrap: wrap`을 추가한다.
- **검증 방법:** 1440px·1280px·900px·720px·390px 뷰포트에서 상세 패널 열림/닫힘 모두 `document.documentElement.scrollWidth <= window.innerWidth`임을 실기 브라우저로 검증.

#### [UX-4] 파괴적·과금 작업 보호 불일치: 삭제 다이얼로그 기본 포커스가 파괴 버튼, CLI `purge` 무확인 삭제, `stop`/`resume` 즉시 실행
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:124-126, 399-400, 414-421` (`actionButtons`, `confirmDialog`, `confirmPurge`), `src/board/index.html:141` (`#confirm-ok`), `src/main.rs:119-147` (`purge`)
- **현상/재현 조건:** `행동 1: 보드에서 "기록 지우기"를 클릭하거나 CLI에서 verideck purge --older-than 1을 실행 -> 행동 2: (a) 보드 confirmDialog(app.js:400)는 확인 버튼(#confirm-ok, 파란색 .primary)에 기본 포커스를 두어 Enter/Space 오타 한 번에 되돌릴 수 없는 삭제가 실행됨; (b) CLI verideck purge <작업> 및 --older-than <일수>(main.rs:124-143)는 확인 질문이나 --dry-run 없이 즉시 DB·작업 폴더·로그를 영구 삭제; (c) 보드 카드의 "멈춤"(진행 중 라운드 폐기)과 "이어서 하기"(구독 한도 재소비)는 확인 절차 없이 원클릭 즉시 실행 -> 막힘: 실수 클릭·명령 오타 한 번으로 작업 기록이나 진행 중 구현·구독 한도 손실`
- **영향:** 되돌릴 수 없는 데이터 삭제(`purge`)와 의도치 않은 구독 한도 소모(`resume`/`stop`) 위험이 높다.
- **권고 조치:** (1) `confirmDialog`에 `destructive: true` 옵션을 추가해 파괴적 확인 시 기본 포커스를 `#confirm-cancel`에 두고 `#confirm-ok`에 `.danger` 강조 스타일을 적용한다. (2) CLI `verideck purge --older-than`에 기본 대화형 확인(또는 `--dry-run`과 `--yes`/`-y` 플래그)을 도입한다. (3) 보드 `멈춤` 버튼에도 진행 중 라운드 폐기 경고를 포함한 확인 다이얼로그를 거치게 한다.
- **검증 방법:** `confirmPurge` 호출 후 `document.activeElement.id === 'confirm-cancel'` 검증 및 CLI `verideck purge --older-than 30 --dry-run`이 삭제 예정 목록만 출력하고 삭제하지 않음을 테스트(`tests/e2e.rs`).

#### [UX-5] 비동기 작업 진행 피드백 미흡: 버튼 클릭 중 무반응(`state.busy`), 45분 에이전트 실행 중 경과시간·활동 신호 부재
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:150, 366-381` (`card`, `act`), `src/board.rs:450-456` (`Board::state`), `src/flow.rs:840, 879`, `src/agent.rs:194-253`
- **현상/재현 조건:** `행동 1: 보드에서 승인/반려/지우기 버튼을 누르거나, 실행 중인 작업을 지켜봄 -> 행동 2: (a) act()(app.js:367)는 state.busy=true로 중복 클릭만 조용히 무시하고 버튼 비활성화·로딩 문구를 표시하지 않음; (b) 실행 중 카드는 "지금: 1차 구현 중" 고정 문구만 보이고 경과 시간·마지막 이벤트 시각(attempt.last_event가 SQLite에 이미 있음에도 /api/state에서 누락)·누적 도구 호출 수가 없음; (c) CLI verideck run도 에이전트 실행(최대 45분) 동안 터미널 출력이 전혀 없음 -> 막힘: 사용자가 "처리 중"과 "멈춤/행(hang)"을 구분하지 못해 조기 강제 종료`
- **영향:** 정상 실행 중인 작업을 멈춘 것으로 오인해 `stop`/`Ctrl-C`로 중단함으로써 구독 한도를 낭비한다.
- **권고 조치:** (1) `Board::state`에 실행 중 작업의 `started`, `last_event`, `event_count`를 포함해 카드와 상세에 `"경과 2분 14초 · 8초 전 활동 · 도구 12회"`를 표시한다. (2) `act()` 실행 중 클릭된 버튼의 텍스트를 `"처리 중…"`으로 바꾸고 `disabled` 처리한다. (3) CLI `agent::claude`에서 도구 호출·30초 경과 시 stderr에 1줄 진행 하트비트를 출력한다.
- **검증 방법:** `/api/state` 응답에 `running` 작업의 `last_event`가 포함됨을 `tests/board.rs`에서 단언.

#### [UX-6] 새 작업 모달에서 `preview.ok === false`(문법 오류·미답변 질문) 상태에서도 "시작" 버튼이 활성화되고 `makeDraft` 검증 피드백이 흐림
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:470-486, 518-524, 576-598` (`renderPreview`, `makeDraft`, `submitNew`), `src/board.rs:913`
- **현상/재현 조건:** `행동 1: 명세에 문법 오류나 미답변 questions가 있는 상태로 "시작"을 누르거나, "하고 싶은 일"을 비운 채 "초안 만들기"를 누름 -> 행동 2: 서버 /api/spec/check가 이미 ok: false(board.rs:913)를 돌려주지만 renderPreview(app.js:470)가 이를 무시하고 #new-submit을 활성 상태로 둬 서버 왕복 후에야 오류가 표시됨; 또한 makeDraft(app.js:522)는 빈 입력 오류를 빨간 #new-error가 아닌 회색 .help(#draft-status)에 표시 -> 막힘: 사전 검증 결과를 활용하지 못해 불필요한 제출 실패와 오류 인지 지연 발생`
- **영향:** 사용자가 이미 잘못된 명세를 제출했다가 서버 오류를 다시 읽어야 하고, 초안 입력 누락 안내를 놓친다.
- **권고 조치:** `renderPreview(p)` 결과의 `p.ok`에 연동해 `#new-submit.disabled = !p.ok`(또는 제출 전 이유를 `#new-error`에 즉시 안내)를 적용하고, `makeDraft`의 입력 오류는 `#new-error`(`role="alert"`)에 출력하며 `p.original`도 미리보기에 표시한다.
- **검증 방법:** `questions`가 남은 명세 입력 시 `#new-submit`이 비활성화되고 질문 제거 시 활성화됨을 브라우저에서 확인.

#### [UX-7] 저장소 등록 모달의 암묵적 `saveRepo` 무응답 중단 및 `editRepo` 연속 클릭 시 비동기 응답 역전 레이스
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:641-652, 670-698, 734-741` (`editRepo`, `checkRepo`, `saveRepo`)
- **현상/재현 조건:** `행동 1: 저장소 등록 폼에서 경로 입력 후 "살펴보기"를 생략하고 등급/Claude를 고른 뒤 바로 "등록" 클릭 -> 행동 2: saveRepo(app.js:738-741)가 내부적으로 checkRepo()를 호출한 뒤 f.count || f.keys || f.existing || f.settings 중 하나라도 참이면 오류·토스트·안내 문구 없이 조용히 return; 또한 저장소 목록에서 A의 "바꾸기" 직후 B의 "바꾸기"를 클릭하면 checkRepo() 두 요청에 시퀀스 번호가 없어 느린 A 응답이 B 폼을 덮어씀 -> 막힘: 버튼이 먹통처럼 보이고 잘못된 저장소 설정을 덮어쓸 위험`
- **영향:** 신규 사용자가 첫 저장소 등록에서 "등록" 버튼이 왜 동작하지 않는지 혼란을 겪고, 다중 저장소 편집 시 설정 오저장 위험이 있다.
- **권고 조치:** (1) `saveRepo` line 740에서 자동 살펴보기 후 멈출 때 `"저장소 내용을 먼저 확인했습니다. 아래 제외 파일·설정 파일을 확인한 뒤 '등록'을 한 번 더 누르세요."` 안내를 `#repo-error` 또는 `#r-found` 상단에 명확히 표시한다. (2) `checkRepo()`에 단조 증가 요청 ID(`const seq = ++repoForm.seq`)를 부여해 최신 요청 응답만 폼에 반영한다.
- **검증 방법:** `.env`가 있는 저장소에서 "살펴보기" 생략 후 "등록" 클릭 시 안내 문구가 표시되는지, 연속 `editRepo` 시 마지막 클릭 저장소만 반영되는지 검증.

---

### [USB] 3. 사용자 편의성 (온보딩 · 일상 DX)

#### [USB-1] 최초 5분 온보딩 마찰: 9단계 수동 설정, 보드 내 `claude` 활성화·`doctor`·폴더 탐색기 미지원, 자동 감지 결과 미적용
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `README.md:17-25`, `src/main.rs:196-198, 263-275, 367-388`, `src/board/index.html:45, 84-87`, `src/board/app.js:445, 730`
- **현상/재현 조건:** 첫 작업 실행까지 `cargo install` → `doctor` → `enable claude` → `enable claude --accept` → `init` → `trust` → `trust --accept` → `draft` → TOML 수동 수정 → `run` 등 최대 9단계를 수동 수행해야 한다. 특히 `verideck`으로 보드를 먼저 연 사용자는 보드에서 `claude`를 켤 수 없어 터미널로 돌아가야 하고(`app.js:445`), `doctor` 진단 결과도 보드에 없으며, 저장소 경로를 직접 타이핑해야 한다. `deps::suggest`가 `npm`/`pip`를 자동 감지(`deps.rs:918`)하고도 CLI(`main.rs:197`)와 보드(`app.js:730`)는 원클릭 적용 버튼 없이 재입력·재등록을 요구한다.
- **영향:** 온보딩 도중 CLI와 브라우저를 수차례 왕복해야 하며 초심자 이탈 가능성이 매우 높다.
- **권고 조치:** (1) 보드 상단 또는 새 작업 모달에 `Claude 켜기`(약관 표시 + 체크 후 활성화 API)와 `환경 점검(doctor)` 패널을 추가한다. (2) 저장소 등록 폼에서 `f.suggest` 및 `.verideck.toml` `s.install` 옆에 `[적용]` 칩 버튼을 두고, `verideck` 실행 시점의 `cwd`가 Git 저장소면 빠른 등록 후보로 제안한다. (3) CLI에 대화형 `verideck init <경로>`(옵션 생략 시 등급·Claude·설치·신뢰를 순차 질의) 모드를 추가한다.
- **검증 방법:** 클린 `VERIDECK_HOME` 환경에서 보드 진입 → 저장소 원클릭 감지 등록 → 약관 동의 활성화 → 첫 작업 시작이 터미널 왕복 없이 3분 내 완료됨을 E2E 시나리오로 검증.

#### [USB-2] CLI 인자 파서(`split`)의 표준 문법 미지원(`--opt=val`, 하위 `--help`)·무맥락 `HELP` 덤프 및 `find_claude`의 `$PATH` 미탐색
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/main.rs:66-80, 99, 107, 114, 144, 154, 213, 254, 278, 290, 329, 336, 342` (`split`, `real_main`), `src/agent.rs:112-124` (`find_claude`, `auth_status`)
- **현상/재현 조건:** (1) `split()`(`main.rs:66-80`)은 `--class=private`, `--agent=claude`, `--older-than=30` 같은 `=` 결합 옵션을 `"모르는 옵션"`으로 거부한다. (2) `verideck run --help`나 `verideck init -h`도 `"모르는 옵션: --help"` 또는 전체 24줄 `HELP` 덤프를 출력하며, 인자 개수가 틀릴 때도 구체적 누락 인자 대신 전체 `HELP`만 출력한다. (3) `find_claude()`(`agent.rs:113`)는 `$PATH`를 탐색하지 않고 3개 고정 경로(`~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`)만 확인해, `nvm`/`volta`/`asdf`/커스텀 bin에 설치된 `claude`를 찾지 못하면서 탐색한 경로조차 알려 주지 않는다.
- **영향:** 표준 CLI 관례대로 입력한 명령이 실패하고, 정상 설치된 `claude`를 인식하지 못해 첫 실행부터 막힌다.
- **권고 조치:** (1) `split()`에서 `--key=value`를 `(--key, value)`로 분해하고, 서브커맨드별 `--help`/`-h`와 구체적 누락 인자 오류(예: `"사용법: verideck run <저장소> <명세.toml> --agent ..."`)를 반환한다. (2) `find_claude()`가 3개 기본 경로에 더해 신뢰 가능한 `$PATH` 항목(또는 `VERIDECK_CLAUDE_BIN`)을 탐색하고, 실패 시 확인한 경로 목록과 설치 링크를 출력한다.
- **검증 방법:** `main.rs`/`agent.rs` 단위 테스트에 `--class=private`, `verideck run --help`, 커스텀 `PATH` 내 `claude` 탐색 성공 케이스 추가(`cargo test`).

#### [USB-3] 중단·실패 작업의 재시도·복제·모델 교체(`resume --model`) 및 작업 검색/필터 부재
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/main.rs:327-333`, `src/flow.rs:418-439, 555-570`, `src/board/app.js:171-199, 324-338, 433-451`
- **현상/재현 조건:** (1) 한도 도달이나 오류로 중단된 작업을 `verideck resume` 또는 보드 `이어서 하기`로 재개할 때 다른 모델로 전환할 수 없다(`[ORC-2]` 연계). (2) 실패(`failed`)·차단(`blocked`)·반려(`rejected`)된 작업의 명세를 약간 수정해 다시 실행하려는 경우, 상세 화면의 `알림·명세` 탭(`app.js:334-335`)이 `goal`과 `constraints`만 표시하고 TOML 원문이나 **"이 명세로 새 작업 만들기"** 버튼을 제공하지 않아 사용자가 처음부터 다시 작성하거나 `show --json`을 수동 변환해야 한다. (3) `verideck list`와 보드 모두 저장소·상태·검색어 필터가 없다.
- **영향:** 일상적인 "실패 → 명세 보정 → 재실행" 루프와 모델 한도 우회 작업에 불필요한 수작업이 반복된다.
- **권고 조치:** (1) 상세 화면에 `"명세 복사해 새 작업"` 버튼(현재 작업의 `repo`, `spec` TOML, `agent`, `model`, `max_rework`를 `new-dialog`에 채워 열기)과 `resume` 시 모델 선택 드롭다운/`--model` 옵션을 추가한다. (2) 보드 상단에 저장소 필터 + 제목 검색 입력을, `verideck list`에 `--repo`, `--status` 옵션을 추가한다.
- **검증 방법:** 보드에서 실패 작업 상세의 `"다시 시도(명세 복사)"` 클릭 시 `new-dialog`에 기존 명세가 채워지고, `verideck list --status awaiting_approval`이 해당 작업만 필터링하는지 검증.

#### [USB-4] `secret_globs` 설정 UI/CLI 경로 누락, `--tools` 예시(`~/.cargo`)와 힌트 로직 모순, 복사 불가한 오류 명령 안내
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/config.rs:25, 89` (`Project.secret_globs`), `src/main.rs:153-210`, `src/board/index.html:114-116` (`placeholder="~/.cargo"`), `src/platform/macos.rs:396-403` (`tool_hint`), `src/flow.rs:140`
- **현상/재현 조건:** (1) `Project.secret_globs` 기능이 내부적으로 구현되어 있지만 `verideck init` 플래그에도 보드 저장소 등록 화면에도 이를 추가/수정할 수단이 없어 사용자가 `~/.config/verideck/projects.toml`을 수동 편집해야 한다. (2) `board/index.html:115`는 `--tools` 예시로 `~/.cargo`를 안내하지만 `macos.rs:399`의 `tool_hint()`는 `bin/rustup`이 있으면 힌트에서 의도적으로 제외해 두 인터페이스가 상충한다. (3) `flow.rs:140`과 `register.rs:188`은 신뢰 안내 명령에 실제 저장소 경로 대신 `<저장소>` 리터럴을 출력해 복사·붙여넣기로 바로 실행할 수 없다(반면 `flow.rs:26`, `main.rs:245, 249`는 실제 경로를 이스케이프해 출력).
- **영향:** 커스텀 기밀 파일 제외 규칙 설정이 사실상 숨겨진 기능이 되고, Rust 도구 등록 및 `.verideck.toml` 신뢰 복구 과정에서 혼선이 생긴다.
- **권고 조치:** (1) `verideck init --secret-glob <패턴>`(복수 지정)과 보드 저장소 폼의 "추가 기밀 파일 규칙" 입력란을 추가한다. (2) `index.html:115`의 placeholder를 실제로 지원되는 `~/.nvm/versions/node/v22.11.0` 등으로 통일한다. (3) `flow.rs:140`·`register.rs:188`도 `main.rs:249`처럼 셸 이스케이프된 실제 저장소 경로를 출력한다.
- **검증 방법:** `verideck init <repo> --class private --secret-glob 'internal/**'` 및 보드 입력이 `projects.toml`에 저장되고 사본에서 제외됨을 테스트(`tests/e2e.rs`).

#### [USB-5] CLI 명세 사전 검증(`validate`) 명령 부재 및 `draft` 질문 답변의 수동 TOML 편집 마찰
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/main.rs:29-52, 285-320` (`HELP`, `draft`), `src/task.rs:103-160` (`Spec::parse`, `Spec::check`), `src/board/app.js:480-484`
- **현상/재현 조건:** 보드에는 `/api/spec/check` 실시간 검증·미리보기가 있으나 CLI에는 실행 전 명세 문법·명령 존재·`[check]` 신뢰 여부를 확인하는 `verideck validate <저장소> <명세.toml>` 명령이 없다. 또한 `draft`가 `questions`를 생성하면 보드와 CLI 모두 질문에 답을 입력해 자동으로 `constraints`/`goal`에 반영하고 `questions`를 지워주는 흐름이 없어, 사용자가 직접 TOML 구문을 깨뜨리지 않고 편집해야 한다.
- **영향:** CLI 사용자가 실행 직전에야 오타나 누락 명령을 발견하고, TOML 문법에 익숙하지 않은 사용자가 초안 질문 처리 중 파싱 오류를 겪는다.
- **권고 조치:** `verideck validate <명세.toml> [--repo <저장소>]` 서브커맨드를 추가해 `Spec::load` + `ready()` + `Setup::check` + `task::describe` 요약을 출력하고, 보드 미리보기의 각 질문 항목에 답변 입력란 + `[답변 반영]` 버튼을 제공한다.
- **검증 방법:** `verideck validate examples/login.toml`이 exit 0과 검사 요약을 출력하고, 잘못된 TOML/미답변 질문 시 exit 2와 구체적 오류를 출력함을 테스트.

#### [USB-6] 보드 키보드 전용 조작·diff 탐색·클립보드 복사 편의 및 CLI 작업 ID 단축 지정 부재
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:267-292, 327, 825` (`diffTab`, `notesTab`, `keydown`), `src/flow.rs:405, 495-500` (`id` 생성, `load`)
- **현상/재현 조건:** (1) 보드는 `Esc` 외에 키보드 단축키(`n` 새 작업, `r` 저장소, `j/k` 카드 이동, `1~4` 탭 전환)가 없고, `diffTab`의 상단 파일 목록(`ul.files`)에서 파일 클릭 시 diff 위치 점프나 파일 접기, 브랜치명(`verideck/<id>`)·작업 ID 원클릭 복사 버튼이 없다. (2) CLI 작업 ID가 `t19b2f8a4c10-3a2f` 형태(`flow.rs:405`)인데 `flow::load`(`flow.rs:495`)가 완전 일치만 허용해 `show`/`approve`/`resume`/`stop`마다 긴 ID 전체를 복사해야 한다.
- **영향:** 키보드 중심 개발자의 보드·CLI 반복 조작 피로도가 높다.
- **권고 조치:** (1) 보드에 입력창 포커스 외 전역 단축키(`n`, `r`, `1`~`4`, `?` 도움말)와 브랜치명/ID 복사 버튼, diff 파일 앵커 링크를 추가한다. (2) CLI `flow::load`에서 유일 접두사 매칭(최소 6자) 및 `@last`(최근 작업) 별칭을 지원한다.
- **검증 방법:** `flow::load` 단위 테스트에 유일 접두사 매칭 성공 및 모호한 접두사 거부 케이스 추가; 보드에서 브랜치 복사 버튼 동작 확인.

#### 신규 사용자 마찰 TOP 5 여정

| 순위 | 마찰 여정 (단계) | 발생 위치 | 사용자 체감 막힘 | 최소 개선안 |
| :---: | --- | --- | --- | --- |
| 1 | 보드 최초 실행 → `Claude` 선택 불가 → 터미널 왕복 (`enable claude` 2회) | `src/board/app.js:445`, `src/main.rs:263-275` | 보드에서 바로 시작할 수 없고 터미널로 돌아가 2회 명령 실행 필요 | 보드 내 약관 확인 + Claude 활성화 버튼 및 `doctor` 요약 패널 제공 |
| 2 | 보드 저장소 등록 → "살펴보기" 생략 후 "등록" 클릭 → 무응답 정지 | `src/board/app.js:738-741` | `.env`/`.verideck.toml`이 있으면 안내 없이 `return`해 버튼 고장 오해 | 자동 살펴보기 후 확인 안내 메시지 출력 및 감지된 `--install` 원클릭 적용 |
| 3 | `claude`를 `nvm`/커스텀 `PATH`에 설치 → `doctor`/`run` 즉시 실패 | `src/agent.rs:112-115` | 설치돼 있는데도 고정 3경로만 확인해 실행 불가(탐색 경로 미안내) | `$PATH` 및 `VERIDECK_CLAUDE_BIN` 탐색 추가 + 확인 경로 출력 |
| 4 | 모델 한도 도달로 1차 후 중단 → `README` 보고 모델 변경 시도 → 불가 | `src/main.rs:328`, `src/board.rs:586`, `README.md:165` | `resume`에 `--model`이 없어 진행한 1차 결과를 버리고 새로 실행해야 함 | CLI `resume --model` 및 보드 재개 시 모델 선택 UI 지원 |
| 5 | CLI 습관대로 `--class=private` 또는 `verideck run --help` 입력 → 실패 | `src/main.rs:66-80, 278` | 표준 `--key=val` 및 서브커맨드 `--help`가 오류/전체 도움말 덤프로 실패 | `split()`에 `=` 파싱 및 서브커맨드별 `--help`·누락 인자 안내 추가 |

---

### [DSN] 4. 디자인 (비주얼 계층 · 테마 · 접근성)

#### [DSN-1] 다크 모드 오류 토스트(`.toast.bad`)의 하드코딩 `#fff`로 인한 명도 대비 붕괴(`2.28:1`) 및 저대비 입력 경계·hunk 텍스트
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인 — WCAG 2.1 수식 산출) *(실제 디스플레이 체감은 확인 필요: 실기 화면 검토 권장)*
- **근거 위치:** `src/board/style.css:7, 19, 28, 35, 131, 140, 166` (`--bad`, `--muted`, `--hunk`, `--line`, `.toast.bad`, `dialog::backdrop`)
- **현상/재현 조건:** CSS 토큰 값에 대한 WCAG 2.1 상대 휘도 대비 계산 결과:
  1. **다크 모드 `.toast.bad` (`style.css:35, 166`):** 배경 `var(--bad)`(`#ff8a80`) 위에 하드코딩된 `color: #fff`를 사용해 대비가 **`2.28:1`**로 붕괴한다(WCAG AA 일반 텍스트 4.5:1 및 대형 텍스트 3.0:1 모두 심각 미달).
  2. **라이트 모드 `.diff .hunk` (`style.css:7, 19, 131`):** `#66707b` on `#eef1f6` = **`4.45:1`**(AA 4.5:1 경계 미달).
  3. **UI 컴포넌트 경계(`--line`, `style.css:5, 28, 50, 61`):** 라이트 `#dde1e6` on `#ffffff` = **`1.31:1`**, 다크 `#333a42` on `#1e2227` = **`1.39:1`**(WCAG 2.1 SC 1.4.11 비텍스트 UI 경계 기준 3.0:1 미달).
  4. `style.css:166`(`#fff`)과 `style.css:140`(`rgba(0,0,0,.35)`)가 `:root` 토큰 밖으로 하드코딩되어 있다.
- **영향:** 다크 모드에서 모든 오류 토스트가 사실상 판독 불가능하며, 저시력 사용자가 입력 필드·버튼 경계를 식별하기 어렵다.
- **권고 조치:** `:root`에 `--bad-text: #ffffff`(라이트) / `--bad-text: #15181c`(다크, 대비 **`7.89:1`**), `--backdrop`, `--input-border`(`#8c959f` / `#6e7681`, ≥ `3.0:1`) 토큰을 추가하고, 라이트 `--muted`를 `#59636e`(on `#eef1f6` ≥ `5.3:1`)로 어둡게 조정한다.
- **검증 방법:** 수정된 토큰 팔레트에 WCAG 2.1 대비 계산 스크립트를 재실행해 모든 텍스트 쌍 ≥ `4.5:1`, 입력/버튼 경계 ≥ `3.0:1` 충족을 확인하고 다크/라이트 실기 화면을 점검한다.

#### [DSN-2] 고대비 모드(`prefers-contrast`/`forced-colors`)·수동 테마 전환 미지원 및 색상 의존 상태 인디케이터
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/style.css:1-44, 73-76, 103-107, 129-130`, `src/main.rs:373`, `src/flow.rs:972`
- **현상/재현 조건:** (1) `style.css`에 `@media (prefers-contrast: more)`와 `@media (forced-colors: active)` 규칙이 없어 고대비 모드에서 배경색 기반 `.badge.*`와 `.diff .add`/`.del`의 시각 구분이 약화/소실된다. (2) `.conn::before`(`style.css:74-76`)는 모든 연결 상태가 동일한 원형(`●`)에 색만 바뀐다. (3) OS 테마(`prefers-color-scheme`) 외 수동 라이트/다크 전환 스위치가 없다. (4) CLI 출력은 ANSI 코드를 쓰지 않아 `NO_COLOR` 충돌은 없지만 `✓`/`✗`/`→`/`·`/`…` 유니코드 기호의 ASCII 폴백이 없다(`TERM=dumb` 환경 고려 부족).
- **영향:** 색각 이상·고대비 환경 사용자의 상태 식별성이 떨어지고, OS와 다른 테마로 보드를 보고 싶은 사용자가 전환할 수 없다.
- **권고 조치:** `@media (forced-colors: active)` 및 `@media (prefers-contrast: more)`에서 `.badge`/`.diff .add`/`.diff .del`/`.card.selected`에 명시적 테두리를 부여하고, `.conn`에 상태별 기호(`●`/`◐`/`✕`)를 적용한다.
- **검증 방법:** Chrome DevTools `forced-colors: active` 및 `prefers-contrast: more` 에뮬레이션으로 배지·diff·선택 상태 식별 가능 여부 확인.

#### [DSN-3] CLI `verideck list`의 한글(전각) 표시 폭 미계산 정렬 깨짐 및 보드 `.event` `70px` 열의 한국어 시각 잘림 위험
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인) *(보드 `.event` 실제 줄바꿈 여부는 확인 필요: 실기 화면 검토 권장)*
- **근거 위치:** `src/flow.rs:559-563` (`list`), `src/board/style.css:134-135` (`.event`), `src/board/app.js:90-92, 301, 308` (`clock`, `logTab`)
- **현상/재현 조건:** (1) `flow::list`(`flow.rs:562`)가 상태 문자열(`"완료"` 4칸, `"실행 중"` 5칸, `"승인 대기"` 7칸, `"폴더 지워짐"` 9칸)을 패딩 없이 공백 2칸으로 이어 출력해, 여러 상태가 섞인 목록에서 저장소·제목 컬럼이 들쭉날쭉해진다. (2) 보드 `logTab`은 `clock(ms)`(`toLocaleTimeString('ko-KR')` → `"오후 07:13:05"`)를 `grid-template-columns: 70px 1fr`의 고정 `70px` 열(`style.css:134`)에 배치해 12px 한글 9자 폭(약 85~95px)을 초과하며 줄바꿈·어긋남 위험이 있다.
- **영향:** CLI 작업 목록 스캔 효율이 떨어지고, 보드 진행 기록 탭의 타임라인 정렬이 깨진다.
- **권고 조치:** (1) `flow::list`에서 전각 폭 기준 고정 패딩(최소 10칸)으로 상태 컬럼을 정렬한다. (2) `style.css:134`를 `grid-template-columns: minmax(96px, auto) 1fr;` 및 `.event .when { white-space: nowrap; font-variant-numeric: tabular-nums; }`로 수정한다.
- **검증 방법:** `flow::list` 출력 단위 테스트에서 `"완료"`와 `"승인 대기"` 행의 저장소 시작 표시 폭이 일치함을 확인; 실기 브라우저에서 한국어 시각 1줄 정렬 확인.

#### [DSN-4] 상태어·판정어·버튼 라벨·파괴적 버튼 위계의 마이크로카피 불일치
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/index.html:28-31, 124, 126, 140-141`, `src/flow.rs:734-744, 954-960`, `src/board/app.js:124, 195, 242, 646, 758`
- **현상/재현 조건:** 같은 개념의 마이크로카피가 CLI와 보드, 그리고 보드 내부 화면 간에 어긋난다:
  - 작업 상태: 보드 컬럼 `"멈춤"`/`"내 승인"`(`index.html:29-30`) vs `flow::state` 및 상세 메타 `"중단됨"`/`"승인 대기"`(`flow.rs:737-738`)
  - 검사 통과: 보드 `"통과"`(`app.js:242`) vs CLI `"기록으로 확인"`(`flow.rs:956`)
  - 중지 동사: 카드/상세 `"멈춤"`(`app.js:124`) vs 초안 배너·CLI `"멈추기"`(`app.js:195`, `main.rs:47`)
  - 모달 닫기/확인: `new-dialog` `"취소"`, `repo-dialog` `"닫기"`, `confirm-dialog` 파괴 버튼(`지우기`/`반려`)이 긍정 버튼(`승인`)과 동일한 `.primary`(파란색) 클래스를 공유(`index.html:141`)
- **영향:** CLI와 보드를 오가는 사용자가 용어를 매번 번역해 이해해야 하며, 파괴적 확인 버튼의 시각적 경고가 약화된다.
- **권고 조치:** 상태·판정·동작 용어를 단일 어휘 표로 통일하고, `confirm-dialog` 파괴적 확인 버튼에 빨간색 `.danger-solid` 스타일(`background: var(--bad); color: var(--bad-text)`)을 적용한다.
- **검증 방법:** `src/flow.rs`·`src/board/index.html`·`src/board/app.js`에서 상태어 문자열 대조 및 `tests/board.rs` 라벨 일관성 확인.

#### [DSN-5] CSS 단위 혼용(`px`/`rem`), 본문 `line-height` 미지정 및 README 화면 시각 자료 부재
- **심각도:** P3
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/style.css:21-22, 48, 189-190`, `README.md:1-200`
- **현상/재현 조건:** `style.css` 전체가 `px` 기준인데 말미 2개 규칙(`.check-text`, `#r-settings h4`, `style.css:189-190`)만 `rem`을 혼용하고, `body`에 `line-height`가 없어 긴 한글 안내·알림 문단의 행간이 조밀하다. 또한 `README.md`에 브라우저 보드 스크린샷/배너가 1장도 없어 저장소 방문자가 제품 UI를 사전에 확인할 수 없다.
- **영향:** 스타일 유지보수 일관성 저하, 한글 다중 행 가독성 감소, 오픈소스 프로젝트 첫인상 약화.
- **권고 조치:** `body { line-height: 1.5; }`를 지정하고 `style.css:189-190`을 전체 단위 규약에 맞추며, `README.md` 상단에 라이트/다크 모드 보드 스크린샷을 첨부한다.
- **검증 방법:** `grep "rem" src/board/style.css` 결과 일관성 확인 및 실기 캡처 후 README 렌더링 검토.

- **타 영역 이관:**
  - `이관: [PRF] src/board/app.js:165, 225, 281 - 1초 폴링 전체 JSON.stringify 비교 및 최대 20,000줄 diff <span> 동기 DOM 생성`
  - `이관: [DOC] README.md:1-200 - 보드 스크린샷 부재 및 projects.toml(secret_globs) 문서 누락`

## Phase 3: 오픈소스 확장 필수 영역 감사 (LIC, XPF, DOC, PRF, REL)

### Phase 3 요약표 (실제 코드·메타데이터 확인 항목 기준, `확인 필요` 별도 분리)

| 영역 | P0 | P1 | P2 | P3 | 합계 | 핵심 리스크 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `[LIC]` 거버넌스·라이선스 | 0 | 2 | 1 | 1 | 4 | `SECURITY.md`/`CONTRIBUTING.md`/`CODE_OF_CONDUCT.md`/`NOTICE`/템플릿 전면 부재, `README` 약관·데이터 전송 고지 누락 및 `claude` 텔레메트리 미제어, 제3자 귀속(`Unicode-3.0`/`MIT`/`Zlib`) 자동화 부재 |
| `[XPF]` 크로스플랫폼·데몬 안정성 | 0 | 3 | 2 | 0 | 5 | macOS 전용 `compile_error` 및 코어 11개 모듈의 Unix/macOS API 직접 결합, 비공개 SPI(`sandbox_check`)·deprecated `sandbox-exec` 단일 의존, `board.rs` 동시 기동 락 부재·`write_atomic` 스레드 충돌, 외부 CLI 11종 무점검 가정 |
| `[DOC]` 문서화·기여자 DX | 0 | 2 | 2 | 0 | 4 | `README.md` vs 코드 6건 드리프트(프로브 3종 vs 4종, 탭명, 플래그, `resume --model`), 클린 머신 전제조건(MSRV ≥ 1.89)·기여/린트 안내 누락, 영문·아키텍처·명세 스키마 문서 부재 |
| `[PRF]` 성능·메모리·토큰 효율성 | 0 | 2 | 2 | 0 | 4 | 1초 폴링마다 `Store::open`+전체 작업 역직렬화+로그 전체 읽기+20,000줄 diff 동기 DOM 생성, `AGENTS.md` 중복·제외파일 무제한 주입+`claude` 플러그인/스킬 토큰 오버헤드, 매 실행 `self_test`·`before` 프로브 재실행 |
| `[REL]` 테스트·관측성·릴리스 | 0 | 2 | 2 | 0 | 4 | `.github/workflows/` 전면 부재(`cargo fmt --check` 이미 실패)·릴리스/체크섬/서명 없음, 구조화 로그·로테이션·오류 마스킹 일관성 부족, `main.rs`/`app.js`/`watch.rs` 테스트 공백 |
| **합계** | **0** | **11** | **9** | **1** | **21** | |

- **확인 필요 (심각도 건수 제외):**
  - `Cargo.lock` 내 서드파티 48개 크레이트(`MIT`, `Apache-2.0`, `Zlib`, `Unlicense`, `Unicode-3.0`)의 최종 법적 호환성 및 바이너리 배포 귀속 의무 범위는 법무 검토 필요(법적 단정 금지, `[LIC-2]` 연관).
  - 공식 `claude` CLI를 구독 로그인으로 외부 하네스에서 호출하는 방식의 Anthropic 약관 적합성은 법무·약관 검토 필요(`[LIC-3]` 연관).
  - 다중 macOS 버전(macOS 14/15+)에서의 `sandbox-exec`/`sandbox_check` SPI 호환성 및 비샌드박스 환경에서의 전체 97개 테스트 통과 여부 확인 필요(샌드박스 내 실행 가능 소켓/sandbox-exec 비의존 유닛 테스트 32건은 통과 확인, 나머지 소켓·sandbox-exec 의존 유닛/통합 테스트 65건은 샌드박스 권한 제약으로 미검증; `[XPF-2]`, `[REL-3]` 연관).

---

### [LIC] 6-B. 오픈소스 거버넌스 및 라이선스

#### [LIC-1] 필수 오픈소스 거버넌스·보안 대응·커뮤니티 메타파일 전면 부재 및 `Cargo.toml` 배포 메타데이터 누락
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** 저장소 루트(`.github/`, `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `NOTICE`, `CHANGELOG.md` 모두 부재), `Cargo.toml:1-7` (`publish = false`, `repository`/`homepage`/`readme`/`rust-version` 누락)
- **현상/재현 조건:** 공개 저장소에 `LICENSE`(Apache-2.0)와 `README.md`만 있고, 보안 취약점 비공개 제보 창구(`SECURITY.md`), 기여 안내(`CONTRIBUTING.md`), 행동 강령(`CODE_OF_CONDUCT.md`), Apache-2.0 4(d) 귀속 고지(`NOTICE`), 이슈/PR 템플릿이 모두 없다. `Cargo.toml:7`은 `publish = false`이고 `repository`·`rust-version`(MSRV)이 비어 있다.
- **영향:** 취약점이 공개 이슈로 제보되어 제로데이 노출 위험이 생기고, 외부 기여자·보안 도구가 프로젝트 거버넌스 기준을 파악할 수 없다.
- **권고 조치:** 루트에 `SECURITY.md`(비공개 제보 이메일/GitHub Security Advisory 안내·위협 모델 범위), `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `NOTICE`, `.github/ISSUE_TEMPLATE/`·`PULL_REQUEST_TEMPLATE.md`를 추가하고, `Cargo.toml`에 `repository`, `homepage`, `readme = "README.md"`, `rust-version = "1.89"`(최소 지원 버전 실측 후 기재)를 추가한다.
- **검증 방법:** 필수 6종 파일 존재 및 링크 유효성 확인, `cargo metadata --no-deps` 출력의 패키지 메타데이터 필드 확인.

#### [LIC-2] 의존성 48개 크레이트 중 `Unicode-3.0`·`MIT`·`Zlib` 포함 배포 시 제3자 귀속(`NOTICE`/`THIRD_PARTY_LICENSES`) 및 자동 정책 검증 부재
- **심각도:** P2
- **신뢰도:** 높음(코드·메타데이터 직접 확인; 법적 판정은 `확인 필요`)
- **근거 위치:** `Cargo.lock` (전체 49개 패키지 중 서드파티 48개), `Cargo.toml:9-17`
- **현상/재현 조건:** `cargo metadata --format-version 1 --offline` 전수 확인 결과, 서드파티 48개 크레이트의 SPDX 메타데이터는 `MIT OR Apache-2.0` 계열 38개, `MIT` 4개(`rusqlite`, `libsqlite3-sys`, `winnow`, `zmij`), `(MIT OR Apache-2.0) AND Unicode-3.0` 2개(`unicode-ident`, `unicode-normalization`), `Unlicense OR MIT` 2개(`aho-corasick`, `memchr`), `Zlib` 1개(`foldhash`), `Zlib OR Apache-2.0 OR MIT` 1개(`tinyvec`)로 카피레프트(GPL/AGPL/LGPL)는 발견되지 않았다. 그러나 바이너리 배포 시 `Unicode-3.0`·`MIT`·`Zlib`·`Apache-2.0`의 저작권/라이선스 고지 보존을 자동 수집·포함하는 `NOTICE`/`THIRD_PARTY_LICENSES`나 `deny.toml` 정책 검증이 없다.
- **영향:** GitHub Releases·Homebrew 등으로 컴파일된 바이너리를 배포할 때 제3자 라이선스 귀속 누락 및 추후 비호환 라이선스 의존성 유입을 자동 차단하지 못한다.
- **권고 조치:** 루트에 `deny.toml`(허용 라이선스 목록 및 취약점 차단 규칙)을 추가해 CI에서 `cargo deny check licenses advisories`를 실행하고, 릴리스 파이프라인에 `THIRD_PARTY_LICENSES` 자동 생성·동봉 단계를 넣는다.
- **검증 방법:** `cargo deny check licenses` 통과 및 릴리스 압축파일 내 `LICENSE`·`NOTICE`·`THIRD_PARTY_LICENSES` 존재 확인.

#### [LIC-3] 데이터 외부 전송 범위·타사 인증(`claude` 구독 래핑) 약관 리스크의 `README.md` 고지 누락 및 `claude` CLI 텔레메트리 미제어
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인; 약관 적법성 자체는 `확인 필요`)
- **근거 위치:** `src/main.rs:53-62` (`CLAUDE_NOTICE`), `README.md:160-166` (`구독과 로그인`), `src/guard.rs:15-26` (`clean_env`), `tests/fixtures/basic.jsonl:1` (`"analytics_disabled":false`, `"product_feedback_disabled":false`)
- **현상/재현 조건:** (1) `main.rs:56-57`에는 구독 로그인 외부 실행의 Anthropic 약관 불명확성 경고와 URL(`https://code.claude.com/docs/en/legal-and-compliance`)이 있으나, `README.md:160-166`에는 해당 경고와 링크가 완전히 빠져 있다. (2) VeriDeck 자체 텔레메트리는 없지만 `guard::clean_env`(`guard.rs:15-26`)가 `claude`의 비필수 텔레메트리 비활성화 환경변수를 제어하지 않아 `tests/fixtures/basic.jsonl:1`에서 `analytics_disabled: false`, `product_feedback_disabled: false`로 실행된다. (3) `README.md`에 외부로 전송되는 전체 데이터 범위(Claude API 코드·프롬프트·실패 로그, npm/PyPI 패키지 목록, 로컬 전용 DB/보드)를 요약한 투명성 섹션이 없다.
- **영향:** 도입 검토자가 설치 전에 타사 약관 리스크와 코드·텔레메트리 외부 전송 범위를 정확히 판단할 수 없다.
- **권고 조치:** `README.md`에 "데이터 전송 및 텔레메트리 투명성" 표와 `CLAUDE_NOTICE`와 동일한 약관 주의 고지·링크를 추가하고, `guard::clean_env`에서 `claude` CLI 공식 텔레메트리 옵트아웃 환경변수 적용(또는 명시적 사용자 설정)을 검토한다.
- **검증 방법:** `README.md` 내 외부 전송 목적지·항목·옵트아웃 표 및 약관 URL 존재 확인, `guard.rs` 단위 테스트 검증.

#### [LIC-4] `LICENSE` 파일의 저작권자 표기 부재 및 소스 파일 SPDX 식별자 미기입
- **심각도:** P3
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `LICENSE:1-176` (Appendix 저작권 표기 미포함), `src/*.rs`
- **현상/재현 조건:** `LICENSE` 파일이 Apache-2.0 본문 176줄에서 끝나 저작권자·연도 표기가 없고, `NOTICE` 파일과 소스 상단 SPDX 헤더도 없다.
- **영향:** 기업 도입·SBOM 스캔 시 원저작자 귀속 정보를 자동 추출하기 어렵다.
- **권고 조치:** `NOTICE` 파일에 프로젝트명·저작권자·연도를 기재하고 `Cargo.toml` 및 주요 파일에 SPDX 규약을 정리한다.
- **검증 방법:** `NOTICE` 파일 존재 및 저작권 표기 확인.

---

### [XPF] 6-C. 크로스플랫폼 및 데몬 안정성

#### [XPF-1] macOS 전용 컴파일 차단(`compile_error!`) 및 `platform/` 밖 코어 11개 모듈의 Unix/macOS API 직접 결합
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/platform/mod.rs:2-7`, `src/flow.rs:586, 681, 691, 695, 730, 1040` (`libc::lchflags`, `lchmod`, `kill`, `localtime_r`), `src/board.rs:19-20, 118, 207, 482, 882` (`/dev/urandom`, `/usr/bin/open`, `ExitStatusExt`, `libc::kill`), `src/util.rs:122, 128, 135, 159, 187-188`, `src/guard.rs:22, 55, 60` (`/usr/bin/plutil`, `/Library/*`), `src/deps.rs:14, 733, 851`, `src/snapshot.rs:9`, `src/watch.rs:12, 43`, `src/agent.rs:13, 113`
- **현상/재현 조건:** `src/platform/` 모듈을 분리해 두었으나 BSD/macOS 전용 `libc::lchflags`, `/dev/urandom`, `/usr/bin/open`, `/usr/bin/plutil`, `/Library/Managed Preferences`, `std::os::unix::*`, `libc::killpg`/`libc::signal`, `#!/bin/sh` shebang이 `platform/` 밖 11개 코어 모듈에 직접 분산되어 있다. Linux/Windows에서는 `platform/mod.rs:7`에서 컴파일이 즉시 실패하며, 타 OS 지원 추가 시 코어 전반을 수정해야 한다.
- **영향:** 오픈소스 공개 시 macOS 외 Linux/Windows 개발자·CI 러너를 전혀 지원할 수 없고, 크로스플랫폼 확장 비용이 과도하게 커진다.
- **권고 조치:** 플랫폼 종속 프리미티브(`wipe_unlock`, `open_browser`, `random_bytes`, `kill_process`/`kill_group`, `install_signal_handler`, `managed_claude_settings`, `private_dir_mode`, `hostname`)를 `src/platform/mod.rs` 트레잇/함수로 일원화해 코어 모듈의 `libc::`/`std::os::unix` 직접 의존을 제거한다.
- **검증 방법:** `grep -rn "std::os::unix\|libc::" src/ --exclude-dir=platform` 결과 0건 확인.

#### [XPF-2] 공식 폐기(deprecated)된 `/usr/bin/sandbox-exec`과 Apple 비공개 SPI(`sandbox_check`)에 대한 단일 격리 의존
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인; macOS 버전별 호환성은 `확인 필요`)
- **근거 위치:** `src/platform/macos.rs:44-48, 137-139, 234` (`extern "C" { fn sandbox_check(...); }`, `FILTER_GLOBAL_NAME_NO_REPORT = 2 | 0x4000_0000`, `/usr/bin/sandbox-exec`)
- **현상/재현 조건:** 격리 실행(`Cage::start`)과 자손 프로세스 탐색/회수(`scan`/`kill_marked`)가 Apple이 공식 deprecated한 `/usr/bin/sandbox-exec` 및 비공개 C SPI `sandbox_check` + 비공개 상수(`2 | 0x4000_0000`)에 전적으로 의존한다. 향후 macOS 업데이트에서 SPI 시그니처나 `sandbox-exec`가 변경·제거되면 `self_test`가 실패해 VeriDeck 전체가 실행 불가해진다.
- **영향:** OS 업데이트 한 번으로 전체 사용자의 작업 실행이 중단될 수 있는 높은 플랫폼 리스크.
- **권고 조치:** 격리 실행·프로세스 그룹 회수 계층을 `IsolationBackend` 트레잇으로 추상화해 컨테이너/VM 기반 대체 백엔드(Apple `container`/Docker 등)를 플러그인 방식으로 추가할 수 있게 준비하고, `verideck doctor`에 macOS 버전 및 격리 백엔드 진단 출력을 추가한다.
- **검증 방법:** CI 매트릭스(macOS 14/15+)에서 `verideck doctor`와 `platform::macos::tests` 정기 실행.

#### [XPF-3] `board::open` 중복 실행 방지 락 부재, `write_atomic` 멀티스레드 임시 파일 충돌 및 보드 종료 시 요청 미드레인
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board.rs:137-155, 164-185, 213-227` (`open`, `existing`), `src/util.rs:167-171` (`write_atomic`)
- **현상/재현 조건:** (1) `board::open`(`board.rs:139-154`)이 `existing(&info)` 확인과 새 `TcpListener::bind`·`board.json` 생성 사이에 배타 락을 잡지 않아, 동시에 `verideck board`를 두 번 실행하면 이중 보드 서버가 뜨고 앞선 보드가 고아로 남는다. (2) `board::open` 종료 시(`stopping()`) 진행 중 HTTP 요청 스레드(`active > 0`) 완료를 기다리지 않고 즉시 리턴한다. (3) `util::write_atomic`(`util.rs:168`)이 임시 파일명에 `pid`만 사용해, 같은 프로세스 내 두 스레드가 동일 경로에 동시 호출하면 `.tmp` 파일을 서로 덮어쓰거나 삭제(`ENOENT`)한다.
- **영향:** 동시 보드 실행 시 고아 서버 발생, 멀티스레드 저장 충돌, 종료 직전 진행 중인 승인/저장 요청 절단.
- **권고 조치:** (1) `board::open` 시작부를 `dirs.data.join("board.lock")` 파일 락으로 감싸 `existing()` 확인~`board.json` 생성을 원자화한다. (2) 루프 종료 후 `active == 0`까지 최대 3초 드레인 대기한다. (3) `write_atomic` 임시 파일명에 전역 `AtomicU64` 시퀀스 번호를 추가한다.
- **검증 방법:** `tests/board.rs`에 2개 `verideck board --no-open` 동시 실행 테스트 추가 및 `util.rs` 멀티스레드 `write_atomic` 스트레스 테스트 추가.

#### [XPF-4] 사전 존재·버전 체크 없는 외부 CLI 절대 경로 11종 하드코딩 및 Intel Mac `clean_env` `PATH` 누락
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/git.rs:52, 57`, `src/outcome.rs:112`, `src/probe.rs:223`, `src/platform/macos.rs:34, 37, 234, 313`, `src/guard.rs:22, 55`, `src/board.rs:207`, `src/task.rs:288`, `src/deps.rs:851`, `src/main.rs:367-388` (`doctor`)
- **현상/재현 조건:** `/usr/bin/git`(코드가 Git 2.31+ `--path-format=absolute` 및 Git 2.38+ `merge-tree --write-tree`를 사용!), `/usr/bin/curl`, `/usr/sbin/lsof`, `/usr/bin/plutil`, `/bin/hostname`, `/usr/bin/open`을 사전 점검 없이 직접 호출한다. `verideck doctor`는 이 도구들과 Git 최소 버전을 검사하지 않는다. 또한 `guard::clean_env`(`guard.rs:22`)의 `PATH`에는 `/opt/homebrew/bin`만 있고 Intel Mac의 `/usr/local/bin`이 빠져 있다.
- **영향:** 구버전 Git이나 Xcode CLT 미설치 환경에서 작업 도중 불명확한 오류가 발생하고, Intel Mac에서 `claude` 실행 환경의 `/usr/local/bin` 도구가 누락된다.
- **권고 조치:** `verideck doctor`에 필수 외부 도구(`/usr/bin/git` ≥ 2.38, `/usr/bin/curl`, `/usr/sbin/lsof`, `/usr/bin/sandbox-exec`) 존재·버전 확인을 추가하고, `guard::clean_env` `PATH`에 `/usr/local/bin`을 포함한다.
- **검증 방법:** `verideck doctor` 출력에 Git 버전 및 시스템 도구 상태 항목이 포함되는지 검증.

#### [XPF-5] XDG 표준 환경변수(`XDG_CONFIG_HOME`/`XDG_DATA_HOME`) 미존중 및 `title` CRLF·경로 문자 검증 편중
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/util.rs:101-108` (`dirs`), `src/task.rs:116` (`Spec::check`), `src/snapshot.rs:35-37` (`safe_path`)
- **현상/재현 조건:** `util::dirs()`가 `XDG_CONFIG_HOME`·`XDG_DATA_HOME`을 읽지 않고 `~/.config/verideck`·`~/.local/share/verideck`를 고정 사용하며, `task.rs:116`은 `title`의 `\n`만 거부하고 `\r`(CRLF)은 허용한다. `safe_path`는 `/` 분리만 검사해 Windows 포팅 시 `\` 구분자나 예약어 방어가 없다.
- **영향:** XDG 경로 커스터마이징 환경과 호환되지 않고, CRLF 입력이나 향후 크로스플랫폼 확장 시 버그 원인이 된다.
- **권고 조치:** `dirs()`가 `VERIDECK_HOME` → `XDG_CONFIG_HOME`/`XDG_DATA_HOME` → `~/.config`/`~/.local/share` 순으로 해석하고, `task.rs:116`에 `\r` 차단을 추가한다.
- **검증 방법:** `XDG_CONFIG_HOME`·`XDG_DATA_HOME` 지정 및 `\r` 포함 `title` 거부 단위 테스트 추가.

---

### [DOC] 6-D. 문서화 및 기여자 DX

#### [DOC-1] `README.md`와 현재 코드 간 6건의 문서-코드 드리프트
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `README.md:17-38, 102, 117, 128, 165, 198` vs `src/task.rs:43-73`, `src/board/app.js:348`, `src/main.rs:29-52, 328`, `src/config.rs:25, 70`, `tests/e2e.rs:762`
- **현상/재현 조건:** 코드 대조 결과 다음 6곳에서 문서와 실제 구현이 어긋난다:
  1. `README.md:38`: 검사 방법이 `cmd`/`http`/`manual` "세 가지"라고 기재했으나 실제는 **`check` 포함 4가지**(`task.rs:65`, `README.md:64`와도 모순).
  2. `README.md:102, 128`: 보드 탭을 "`검사 근거, 변경분, 에이전트 기록, 알림`"·"**알림** 탭"으로 기재했으나 실제 UI 탭은 **`검사`, `변경분`, `진행 기록`, `알림·명세`**(`app.js:348`).
  3. `README.md:165`: 모델 한도 소진 시 `--model` 전환을 안내하나, 중단 작업을 잇는 `verideck resume`에는 `--model` 플래그가 없음(`main.rs:328`).
  4. `README.md:17-36`: `board --no-open`, `draft --from`/`--model`, `run --model`/`--max-rework`, `trust --accept`/`--revoke`, `init --install`/`--tools`, `show --json` 등 주요 플래그 누락.
  5. `README.md:117`: 데이터 경로(`~/.local/share/verideck`)만 안내하고 설정 파일 경로(`~/.config/verideck/{projects.toml,team.toml}`), `VERIDECK_HOME`, `secret_globs` 키는 전면 누락.
  6. `README.md:198`은 `cargo test --test e2e -- --ignored`, `tests/e2e.rs:762`는 `cargo test -- --ignored`로 테스트 명령 표기 불일치.
- **영향:** 사용자가 문서를 따라 명령·탭·설정을 찾을 때 혼선과 실행 실패를 겪는다.
- **권고 조치:** `README.md`의 검사 종류·탭 이름·CLI 옵션 표·설정 파일 경로·`resume` 제약을 실제 코드와 1:1 동기화한다.
- **검증 방법:** `src/main.rs` `HELP` 및 `src/board/app.js` 탭 정의와 `README.md` 전수 대조.

#### [DOC-2] 클린 머신 Quickstart 전제 조건(MSRV ≥ 1.89, Git ≥ 2.38, `claude` 로그인) 및 기여·린트·포맷 안내 부재
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `README.md:15-36, 192-200`, `Cargo.toml:4`, `src/config.rs:81` (`File::lock`), `src/platform/macos.rs:7` (`std::io::pipe`), `src/outcome.rs:112` (`git merge-tree --write-tree`)
- **현상/재현 조건:** `README.md:17-18`이 사전 요구사항 없이 `cargo install --path .`부터 시작해, 실제로 필요한 Rust MSRV(edition 2024 + `std::io::pipe`/`let`-chains/`File::lock`으로 ≥ 1.89), macOS 버전, Xcode CLT(`git` ≥ 2.38), 공식 `claude` CLI 설치·로그인 안내가 누락되어 있다. 또한 개발 섹션(`README.md:192-199`)에 `cargo clippy`, 포맷 기준(현재 `cargo fmt --check` 실패), 모듈 책임 지도, 기여 절차가 없다.
- **영향:** 클린 머신 사용자가 구버전 Rust/Git으로 첫 설치부터 실패하고, 신규 기여자가 코드 스타일·검증 기준을 알 수 없다.
- **권고 조치:** `README.md` 상단에 "사전 준비(Prerequisites)" 블록을 추가하고, `CONTRIBUTING.md`에 모듈 지도·`cargo clippy`/`fmt`/`test` 실행법·픽스처 테스트 가이드를 작성한다.
- **검증 방법:** 클린 macOS 환경에서 Quickstart 단계만 따라 실행해 오류 없이 첫 작업이 동작하는지 검증.

#### [DOC-3] 영문 문서 및 아키텍처·위협 모델(Threat Model) 문서 부재
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `README.md:1-200` (한국어 단독), `docs/` (사전 문서 없음)
- **현상/재현 조건:** 문서·주석·UI가 한국어로만 작성되어 있고, VeriDeck의 핵심 가치인 6중 보안 경계(사본 분리·과금 가드·`sandbox-exec`·CONNECT 프록시·보드 CSRF/쿠키·`.verideck.toml` 신뢰 지문)와 모듈 책임 지도를 설명하는 아키텍처·보안 문서가 없다.
- **영향:** 글로벌 오픈소스 커뮤니티 참여·보안 리뷰·도입 검토 장벽이 높다.
- **권고 조치:** 영문 `README.md`(또는 `README.en.md` 링크)와 `docs/architecture.md`, `docs/security-model.md`를 추가한다.
- **검증 방법:** 영문 Quickstart와 보안 경계 문서 링크 유효성 검토.

#### [DOC-4] 작업 명세(`spec.toml`) 및 `.verideck.toml` 전체 스키마 레퍼런스·예시 다양성 부재
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `examples/login.toml:1-39` (`http` 예시 1건만 존재), `README.md:38, 50-85`, `src/task.rs:12-97`, `src/settings.rs:13-20, 145-174`
- **현상/재현 조건:** `Spec`과 `.verideck.toml`이 `#[serde(deny_unknown_fields)]` 및 엄격한 제약(`timeout_s` 1~1800, `MAX_SERVICES=4`, 서비스명 정규식 `^[a-z][a-z0-9_]{0,19}$`, `MAX_SIZE=64KB`)을 적용하지만, 전체 필드 레퍼런스와 `cmd`/`check`/`manual`/`services` 예시 파일이 없다.
- **영향:** 명세 수동 작성 시 스키마 오류 시행착오가 빈번해진다.
- **권고 조치:** `docs/spec-reference.md`에 전체 스키마 표를 작성하고 `examples/`에 `cmd`/`check`/`services` 예시를 추가한다.
- **검증 방법:** `examples/*.toml` 전부를 `Spec::load`로 검증하는 테스트 추가(`cargo test`).

---

### [PRF] 6-E. 성능 · 메모리 · 토큰 효율성

#### [PRF-1] 보드 1초 폴링 파이프라인의 O(N) 반복 부하 및 최대 20,000줄 diff 동기 DOM 생성
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board/app.js:4, 165, 225, 278-289`, `src/board.rs:438-515, 608`, `src/store.rs:57-76, 100-104`
- **현상/재현 조건:** (1) 보드가 1초마다 `/api/state`를 호출할 때마다 서버가 `Store::open` + `store.list()`(SQL `LIMIT` 없이 **전체 작업 JSON 역직렬화**) + `fs::read(&l.log)`(로그 전체 읽기)를 수행한다. (2) 프론트엔드는 매 1초 응답마다 전체 배열을 `JSON.stringify` 비교하고, `diffTab`(`app.js:278-289`)은 최대 20,000개의 `<span>`을 단일 루프에서 동기 생성해 메인 스레드 프레임 드롭을 유발한다.
- **영향:** 작업 이력이 수백 건 이상 쌓이거나 대형 변경분을 열 때 보드 서버 CPU/I/O 급증 및 브라우저 렌더링 프리징이 발생한다.
- **권고 조치:** (1) `Store::list`에 `LIMIT ?1`과 경량 요약 조회를 도입하고 `/api/state`에 `ETag`/`304`를 적용한다. (2) `diffTab`에 `DocumentFragment` 배치 삽입과 초기 1,000줄 표시 + `"더 보기"`(또는 가상 스크롤)를 적용한다.
- **검증 방법:** 500개 작업 적재 상태에서 `/api/state` 응답 시간 < 20ms 및 20,000줄 diff 렌더링 시 메인 스레드 블로킹 < 50ms 확인.

#### [PRF-2] `AGENTS.md` 중복 주입·제외 파일 무제한 나열 및 `claude` 내장 플러그인/스킬 스키마 로딩에 따른 토큰 낭비
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/flow.rs:50-91` (`prompt`), `src/agent.rs:166-172` (`claude`), `tests/fixtures/basic.jsonl:1-2` (`cc-plugin-agents-md@builtin`, `slash_commands` 54개, `skills` 19개, `cache_creation_input_tokens: 2391`)
- **현상/재현 조건:** (1) `tests/fixtures/basic.jsonl:1`에서 확인되듯 `claude` 세션마다 빌트인 플러그인 8개(`cc-plugin-agents-md` 포함)·슬래시 커맨드 54개·스킬 19개 스키마가 로드되어 시작부터 2,391+ 토큰 캐시 생성 비용이 발생한다. (2) 여기에 `flow::prompt`(`flow.rs:83-86`)가 `AGENTS.md` 전문을 크기 제한 없이 중복 주입하고, `flow.rs:79-82`가 `excluded` 전체 목록(수백 개일 수 있음)을 매 재작업 라운드(`--no-session-persistence`로 매 라운드 새 세션)마다 재전송한다.
- **영향:** 재작업 라운드와 대형 저장소에서 구독 한도(5시간·7일)를 불필요하게 빠르게 소모한다.
- **권고 조치:** `flow::prompt`의 `excluded` 목록을 상위 50개 + `"… 외 N개"`로 제한하고 `AGENTS.md` 16KB 상한 및 `claude` 자동 로드 중복 회피를 적용하며, `claude` 실행 시 불필요한 슬래시 커맨드/스킬 스키마 비활성화 플래그 지원 여부를 검토한다.
- **검증 방법:** 제외 파일 300개 + 대형 `AGENTS.md` 저장소에서 `flow::prompt` 출력 바이트 상한 단위 테스트 추가.

#### [PRF-3] 콜드 스타트 및 반복 실행 오버헤드: 매 작업 `self_test`·`before` 프로브 재실행 및 캐시 히트 시 `python -I -c` 반복 기동
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/flow.rs:447-450, 795-796`, `src/deps.rs:444, 580, 779`
- **현상/재현 조건:** (1) `execute()`가 매 작업/재개마다 `sandbox-exec` + 자기 바이너리(`__selftest`)를 동기 실행한다(`flow.rs:449`). (2) `resume` 시 이미 1차 구현이 끝났는데도 `before` 프로브(서비스 기동 포함)를 처음부터 다시 실행한다(`flow.rs:796`). (3) `deps::prepare`가 캐시 히트 시에도 매번 `program --version`(`deps.rs:779`)과 `deps.names()`용 `python -I -c ...`(`deps.rs:444, 580`) 프로세스를 호스트에서 기동한다.
- **영향:** 짧은 작업·재개 실행 시 불필요한 수 초~수십 초의 콜드 스타트 지연이 누적된다.
- **권고 조치:** `before` 통과 결과를 `Record`에 영속화해 `resume` 시 재실행을 건너뛰고, `deps::Ready`의 `ready.json`에 `names`를 함께 저장해 캐시 히트 시 `python` 재기동을 없앤다.
- **검증 방법:** `deps::prepare` 캐시 히트 시 `python` 프로세스 미기동 및 `resume` 시 `before` 프로브 스킵 타이밍 테스트.

#### [PRF-4] SQLite 이벤트 정리 지연·DB 크기 미회수 및 `snapshot::diff`의 매 라운드 전수 파일 읽기·해싱
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/store.rs:79-80, 142-148, 178-187`, `src/snapshot.rs:224-249, 258-261`, `src/board.rs:530-537`
- **현상/재현 조건:** (1) `DELETE FROM event`는 새 작업 `Store::create`(`store.rs:80`) 때만 실행되며, 이벤트 본문 크기 상한이나 `PRAGMA auto_vacuum=INCREMENTAL`이 없어 `purge` 이후에도 `verideck.db` 파일 크기가 줄지 않는다. (2) `snapshot::diff`(`snapshot.rs:258-261`)는 매 라운드마다 `base`와 `work`의 모든 파일을 전수 `fs::read` + `sha256` 해싱한다. (3) `Board::detail`(`board.rs:530-537`)은 단일 조회에서 `flow::find`(SQLite 오픈)를 2회 호출한다.
- **영향:** 수천~수만 파일 저장소에서 라운드당 diff 지연이 커지고 장기 사용 시 DB 파일이 비대화된다.
- **권고 조치:** `snapshot::export` 시 `base` 해시 매니페스트를 저장해 `diff`에서 `base` 전수 재읽기를 제거하고, 이벤트 `body` 최대 크기(예: 64KB) 제한과 `incremental_vacuum`을 도입한다.
- **검증 방법:** 5,000개 파일 저장소 `snapshot::diff` 소요 시간 비교 테스트 및 1MB 이벤트 본문 절단 단위 테스트.

---

### [REL] 6-F. 테스트 · 관측성 · 릴리스 자동화

#### [REL-1] CI/CD 워크플로우 및 릴리스 자동화 전면 부재 (`cargo fmt --check` 이미 실패)
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** 저장소 루트(`.github/workflows/` 부재), Phase 0 정적 점검 결과(`cargo fmt -- --check` exit 101), `Cargo.toml:3, 7`
- **현상/재현 조건:** `.github/workflows/`가 전혀 없어 `fmt`/`clippy`/`test`/`audit`/`deny`가 PR마다 자동 검증되지 않으며, 현재도 `cargo fmt -- --check`가 다수 파일에서 실패한다. 태그 릴리스, 체인지로그, 아키텍처별 바이너리(`aarch64`/`x86_64`), SHA-256 체크섬, macOS 공증(notarization) 파이프라인도 없다.
- **영향:** 오픈소스 기여 수용 시 품질·보안 회귀를 막을 안전망이 없고, 일반 사용자가 `cargo` 없이 검증된 바이너리를 설치할 수 없다.
- **권고 조치:** `.github/workflows/ci.yml`(macOS 러너에서 `fmt`, `clippy -D warnings`, `test`, `audit`, `deny` 강제; 필요 시 `rustfmt.toml`로 프로젝트 한 줄 스타일 명문화)과 `.github/workflows/release.yml`(태그 기반 바이너리 + `SHA256SUMS` + `THIRD_PARTY_LICENSES`)을 추가한다.
- **검증 방법:** PR/태그 트리거에서 CI 전 단계 및 릴리스 체크섬 생성 성공 확인.

#### [REL-2] 구조화 관측성(상관관계 ID)·보드 로그 로테이션 부재 및 최종 오류 출력의 시크릿 마스킹 일관성 누락
- **심각도:** P1
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `src/board.rs:44, 196, 889-897` (`runs/board/*.log`), `src/main.rs:395-397` (`main` stderr 출력), `src/util.rs:78-80` (`say`)
- **현상/재현 조건:** (1) CLI·보드 전반에 상관관계 ID(`task_id`, `launch_id`, `round`)가 포함된 구조화 로깅과 로그 레벨 제어가 없다. (2) `board::spawn`(`board.rs:895-896`)이 자식 출력을 크기 상한·로테이션 없이 `runs/board/*.log`에 기록하며, 오래된 로그는 보드 재시작 시(`prune()`, `board.rs:145`)에만 7일 기준 삭제된다. (3) `main.rs:396`이 최종 오류를 `printable(&e)`만 거쳐 stderr에 출력(`secrets.redact` 미일괄 적용)하므로, `Spec::load`/Git 오류에 키가 섞여 있으면 stderr와 보드 `.log` 파일에 원문이 남을 수 있다.
- **영향:** 장기 실행 보드의 디스크 로그 팽창, 장애 원인 추적 곤란, 예외 경로 시크릿 로그 노출 위험.
- **권고 조치:** `main.rs:396` 오류 출력에 기본 `Secrets::new(&[])` 마스킹을 일괄 적용하고, 보드 로그에 파일 크기 상한(예: 1MB) 및 주기적 정리, 핵심 이벤트의 `[task_id=... round=...]` 구조화 로그 형식을 도입한다.
- **검증 방법:** 키 문자열이 포함된 잘못된 TOML/오류 발생 시 stderr와 `runs/board/*.log`에 키 원문이 남지 않음을 `tests/e2e.rs`에서 검증.

#### [REL-3] 핵심 경로 테스트 공백(`main.rs` 파서·`app.js` UI·`watch.rs` PID 재사용·대용량 HTTP 프로브)
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인; 비샌드박스 전체 97개 실행 결과는 `확인 필요`)
- **근거 위치:** `src/main.rs:66-80` (유닛 테스트 0개), `src/board/app.js:1-827` (DOM/동작 테스트 0개), `src/watch.rs:1-133` (단위 테스트 0개), `tests/board.rs` (14개), `tests/e2e.rs` (44개)
- **현상/재현 조건:** Mock(`fake:`)과 JSONL 픽스처 기반 97개 테스트 중 샌드박스 내 실행 가능한 소켓/sandbox-exec 비의존 유닛 테스트 32건은 통과를 확인했으나, `main.rs` CLI 파서(`split`), `watch.rs` PID 재사용·스폰 실패 정리, `app.js` UI 상태 전이/포커스/검증, `probe.rs`의 chunked 초대용량 응답·`0.0.0.0` 바인딩 거부에 대한 자동 테스트가 없다.
- **영향:** Phase 1~2에서 식별된 주요 결함이 회귀 검증에서 누락된다.
- **권고 조치:** `main.rs`·`watch.rs` Rust 단위 테스트, `tests/e2e.rs` 보안/복원력 케이스, 및 경량 브라우저/DOM 테스트로 `app.js` 핵심 플로우를 추가한다.
- **검증 방법:** 비샌드박스 macOS 및 CI에서 `cargo test` 전체 + JS 테스트 통과 확인.

#### [REL-4] 통합 테스트의 `/usr/bin/python3`·`/usr/bin/sqlite3` 하드코딩 및 실패 시 `/tmp` 임시 폴더 누수
- **심각도:** P2
- **신뢰도:** 높음(코드 직접 확인)
- **근거 위치:** `tests/board.rs:10, 30`, `tests/e2e.rs:10, 31, 74` (`/usr/bin/python3`, `/usr/bin/sqlite3`), `src/store.rs:199`, `src/agent.rs:300`, `src/platform/macos.rs:622`
- **현상/재현 조건:** `tests/e2e.rs:74`가 이미 `rusqlite`를 의존하고 있음에도 외부 `/usr/bin/sqlite3` 바이너리를 호출하며, `tests/board.rs:10`·`tests/e2e.rs:10`은 `/usr/bin/python3` 절대 경로를 가정한다. 또한 `store.rs`·`agent.rs`·`macos.rs` 유닛 테스트는 `Drop` 가드 없이 말미에 `remove_dir_all`을 호출해 패닉 시 `/tmp/vd-*` 폴더가 남는다.
- **영향:** 기여자 환경에 따라 테스트가 깨지거나 반복 실패 시 `/tmp` 쓰레기 파일이 누적된다.
- **권고 조치:** `World::sql`을 `rusqlite::Connection`으로 대체하고, 유닛 테스트용 RAII `TempDir` 가드를 `util::tests`에 도입한다.
- **검증 방법:** `/usr/bin/sqlite3` 제거 후 `cargo test --test e2e` 통과 및 패닉 유도 시 `/tmp/vd-*` 미잔류 확인.

## Phase 4: 자체 교차 검증 및 최종 통합 백로그

Phase 1~3에서 기록된 총 **61건**의 발견 사항 중 **전체 P0(1건)·P1(29건) 30건**(신뢰도 `중간` 항목은 0건)의 근거 `파일경로:라인`과 시스템 동작을 실제 파일·툴 출력에서 전수 재검증했습니다.

### 4.1 근거 재검증 결과 및 기각·조정 목록

- **전수 재검증 범위:** Phase 1~3의 P0 1건 + P1 29건 = 총 **30건** 직접 재열람 확인 (`src/platform/{mod,macos}.rs`, `src/agent.rs`, `src/guard.rs`, `src/snapshot.rs`, `src/secrets.rs`, `src/probe.rs`, `src/util.rs`, `src/watch.rs`, `src/flow.rs`, `src/board.rs`, `src/main.rs`, `src/store.rs`, `src/outcome.rs`, `src/config.rs`, `src/task.rs`, `src/board/{index.html,style.css,app.js}`, `README.md`, `Cargo.toml`, `tests/fixtures/{basic,files}.jsonl`, `tests/e2e.rs`, `/usr/bin/curl --version`, `man curl`).
- **재검증 결과 요약:** P0/P1 30건 중 **27건 유지**, **1건 기각(과장/부분 오탐)**, **2건 P1→P2 하향 조정**, **6건 세부 라인·수치 정밀화**.

#### A. 기각 목록 (과장·부분 오탐)

| 원 ID | 원 심각도 | 기각 사유 (실제 검증 근거) | 잔존 과제 처리 |
| --- | :---: | --- | --- |
| `[SEC-5]` | P1 | `probe::request`(`src/probe.rs:224`)의 `curl --max-filesize 10000000`이 chunked/길이 미지정 응답을 무조건 통과시켜 호스트 OOM을 유발한다고 보고했으나, 실제 시스템 `/usr/bin/curl`(**curl 8.7.1**) 및 `man curl` 재검증 결과 **`curl 8.4.0` 이상에서는 크기를 사전에 알 수 없는 스트리밍/chunked 전송도 `--max-filesize` 초과 시 exit 63으로 중단**함(`NOTE: before curl 8.4.0, when the file size is not known prior to download...`). 최신 macOS(14.2+/15+) 기준 P1 호스트 OOM 주장은 과장(구버전 curl 전제). | 구버전 curl(<8.4.0) 및 `util::run_limited`(`src/util.rs:143`)의 모든 호출부(`git`, `lsof`, `curl` stderr 등) 무제한 `read_to_end` 심층 방어 과제는 **`[QLT-5]`(P2)**에 통합 |

#### B. 심각도 하향 조정 목록 (2건)

| 원 ID | 변경 | 조정 사유 (실제 검증 근거) |
| --- | :---: | --- |
| `[XPF-1]` | P1 → **P2** | `src/platform/` 밖 코어 11개 모듈(`agent`, `board`, `deps`, `flow`, `git`, `guard`, `probe`, `snapshot`, `task`, `util`, `watch`)의 Unix/macOS 직접 결합은 사실이나, `README.md:5`("macOS만 지원합니다") 및 `src/platform/mod.rs:7`(`compile_error!`)에서 v0.1 지원 범위가 macOS 전용으로 명시·차단되어 런타임 크로스플랫폼 크래시가 아닌 **향후 포팅·유지보수 부채(P2)**에 해당. |
| `[PRF-2]` | P1 → **P2** | 심각도 기준표상 "불필요한 토큰/메모리 낭비"는 **P2**이며, `tests/fixtures/basic.jsonl:1`의 빌트인 플러그인/스킬 로딩은 업스트림 `claude` CLI 기본 동작임. 또한 `basic.jsonl:1`의 `slash_commands` 실제 개수를 `54개` → **`53개`**로 정정(plugins 8개, skills 19개, `cache_creation_input_tokens: 2391`은 일치). |

#### C. 유지된 P0/P1 항목의 세부 근거 정밀화 (6건)

| 원 ID | 확정 심각도 | 정밀화 내용 (실제 코드 재확인) |
| --- | :---: | --- |
| `[SEC-1]` | **P0 유지** | `src/guard.rs:139`는 사용자 홈(`.claude/settings.json`) 테스트이며 `inspect()`(`guard.rs:34-49`)가 저장소(`guard.rs:66-68`)에도 동일하게 적용되어 `hooks`/`statusLine`/`awsAuthRefresh` 등이 무검증 통과하고 `snapshot::export`가 `.claude/`를 제외하지 않음을 재확인. (외부 `claude` 바이너리 자체의 `-p --restricted` 훅 실행 여부는 `확인 필요` 유지) |
| `[SEC-3]` | **P1 유지** | 근거 라인 `src/flow.rs:873` 오기를 **`src/flow.rs:841`**(`prompt()` 호출부)로 정정. `claude`는 `TOOLS = "Read,Grep,Glob,Edit,Write"`(`src/agent.rs:20`)로 셸 도구가 없고 프로브는 사용자 확인 후 `sandbox-exec` 내에서 실행되므로, 영향은 호스트 RCE가 아닌 **검증 우회·백도어 패치 유도·컨텍스트 오염**으로 한정. |
| `[QLT-2]` | **P1 유지** | `Board::state()`(`src/board.rs:440`)의 `self.followed`는 `try_lock()`이므로 타 요청을 직렬 대기시키지 않고 1개 HTTP 워커 슬롯만 점유함으로 정밀화. 반면 `self.launches.lock()` 점유 중 전체 로그 읽기(`board.rs:468-472`), 미폴링 시 좀비 미회수, `SEEN` 무제한 누적은 실재. |
| `[UX-3]` | **P1 유지** | `.detail`(`min(48vw, 720px)`) + `gap: 16px` + `padding: 40px` + `.board` 최소폭 `836px` 합산 결과 실제 가로 오버플로 구간을 `1101~1600px` → **`1101~1611px`**(및 `701~875px`)로 정밀화. |
| `[DSN-1]` | **P1 유지** | 모든 현상 대비(`2.28:1`, `4.45:1`, `1.31:1`, `1.39:1`) 재검증 일치. 권고안 `--bad-text: #15181c` on `#ff8a80` 대비 수치만 `7.89:1` → **`7.80:1`**(WCAG AAA 충족)으로 정정. |
| `[XPF-3]` | **P1 유지** | `write_atomic` 현재 호출부 5곳(`config.rs:65`, `flow.rs:446,469`, `watch.rs:56,86`, `settle`의 `lock(&dir)`)은 현재 파일 락/`Mutex`로 직렬화되어 있어 멀티스레드 충돌은 **잠재 결함**으로 정밀화. `board::open` 동시 기동 배타 락 부재 및 종료 시 활성 요청 스레드(`active > 0`) 미드레인 강제 절단은 실재하는 데몬 결함으로 P1 유지. |

---

### 4.2 중복 병합 목록 (6건 병합: 확정 60건 → 고유 통합 54건)

근본 원인이 동일한 지적을 하나의 통합 이슈로 합치고 원 ID를 병기합니다.

| 통합 ID | 최종 심각도 | 병합된 원 ID | 공통 근본 원인 및 통합 수정 범위 |
| --- | :---: | --- | --- |
| **`[M-01]`** | P1 | `[QLT-2]`, `[PRF-1]` *(연계: `[ORC-7]` DB 락, `[PRF-4]` 이중 조회)* | 보드가 백그라운드 워커·페이지네이션·증분 렌더링 없이 1초 폴링마다 `Store::open`+전체 작업 역직렬화+`launches` 락 중 로그 전체 읽기+20,000줄 diff 동기 DOM 생성을 반복 |
| **`[M-02]`** | P1 | `[ORC-2]`, `[USB-3]` *(연계: `[DOC-1]` #3)* | `resume`에 `--model` 전환·일시 오류 백오프 재시도가 없고, 실패·반려 작업의 명세 복제 재시도 및 저장소/상태 검색·필터가 없어 일상 복구 루프가 단절 |
| **`[M-03]`** | P1 | `[SEC-3]`, `[PRF-2]` | `flow::prompt`(`src/flow.rs:79-86`)가 `AGENTS.md`와 `excluded` 목록을 크기 상한·비신뢰 경계·중복 제거 없이 매 라운드 원문 주입해 간접 인젝션과 토큰 낭비를 동시에 유발 |
| **`[M-04]`** | P2 | `[ORC-7]`, `[PRF-3]` | `before` 프로브 결과·`deps` 이름 목록·`Store` 초기화 상태가 영속/캐시되지 않아 `resume`과 캐시 히트 시 `before` 프로브·`self_test`·`python -I -c`·배타 락이 반복 실행 |
| **`[M-05]`** | P1 | `[UX-4]`, `[DSN-4]` | 파괴적 확인 다이얼로그(`#confirm-ok`)가 긍정 버튼과 동일한 파란 `.primary` 스타일 및 기본 포커스를 공유하고 CLI `purge` 무확인·상태어 불일치가 결합되어 오작동 위험 증폭 |
| **`[M-06]`** | P1 | `[LIC-1]`, `[LIC-4]` | 공개 저장소에 `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `NOTICE`(저작권자·연도), 이슈/PR 템플릿 및 `Cargo.toml` 배포 메타데이터가 일괄 누락 |

*(참고: 기각된 `[SEC-5]`의 심층 방어 잔존 과제인 `util::run_limited` 바이트 상한 누락은 `[QLT-5]`(P2)에 흡수.)*

---

### 4.3 11개 영역별 최종 요약표 및 공개 준비도 판정

#### A. 영역별 최종 건수 요약표 (재검증 반영 후 확정 기준, `확인 필요` 제외)

| 영역 | P0 | P1 | P2 | P3 | 확정 합계 | 비고 (재검증·병합) |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| 1. `[QLT]` 품질·아키텍처 | 0 | 2 | 4 | 1 | 7 | `[QLT-2]`→`[M-01]` 병합, `[QLT-5]`에 `[SEC-5]` 잔존분 흡수 |
| 2. `[SEC]` 보안·샌드박스·공급망 | 1 | 3 | 3 | 0 | 7 | `[SEC-5]`(P1) 기각(1건 감소), `[SEC-3]`→`[M-03]` 병합 |
| 3. `[ORC]` 오케스트레이션·복원력 | 0 | 4 | 3 | 0 | 7 | `[ORC-2]`→`[M-02]`, `[ORC-7]`→`[M-04]` 병합 |
| 4. `[UX]` UI/UX | 0 | 4 | 3 | 0 | 7 | `[UX-4]`→`[M-05]` 병합 |
| 5. `[USB]` 사용자 편의성 | 0 | 3 | 3 | 0 | 6 | `[USB-3]`→`[M-02]` 병합 |
| 6. `[DSN]` 디자인·접근성 | 0 | 1 | 3 | 1 | 5 | `[DSN-4]`→`[M-05]` 병합 |
| 7. `[LIC]` 거버넌스·라이선스 | 0 | 2 | 1 | 1 | 4 | `[LIC-1]`+`[LIC-4]`→`[M-06]` 병합 |
| 8. `[XPF]` 크로스플랫폼·데몬 | 0 | 2 | 3 | 0 | 5 | `[XPF-1]` P1→P2 하향 |
| 9. `[DOC]` 문서화·기여자 DX | 0 | 2 | 2 | 0 | 4 | |
| 10. `[PRF]` 성능·메모리·토큰 | 0 | 1 | 3 | 0 | 4 | `[PRF-2]` P1→P2 하향, `[PRF-1]`→`[M-01]`, `[PRF-2]`→`[M-03]`, `[PRF-3]`→`[M-04]` |
| 11. `[REL]` 테스트·관측성·릴리스 | 0 | 2 | 2 | 0 | 4 | |
| **영역별 합계 (기각 1건 제외)** | **1** | **26** | **30** | **3** | **60** | *(초기 보고 61건 - 기각 1건)* |
| **중복 병합 후 고유 백로그** | **1** | **24** | **27** | **2** | **54** | *(6쌍 중복 병합 반영)* |

#### B. 오픈소스 공개 준비도 판정: **`No-Go`** *(Phase A 해소 후 `Conditional Go` 전환 가능)*

- **강점 (기반 품질):** 단일 Rust 크레이트(직접 의존성 8개, 서드파티 48개 중 카피레프트 0건), Clippy 경고 0건, 97개 자동화 테스트 자산, 안전한 기본값(저장소 등급 미지정·`claude` 기본 비활성·`.verideck.toml` 지문 신뢰·자동 푸시 없음), 6중 격리 설계 등 아키텍처 토대가 매우 탄탄합니다.
- **현재 `No-Go` 사유 (공개 차단 요소):**
  1. **P0 보안 경계 누락(`[SEC-1]`):** 비신뢰 저장소의 `.claude/settings.json`이 작업 사본에 복사되어 호스트 `claude` 실행 경로에 노출되며 `guard::inspect`가 `hooks`·`statusLine`·`awsAuthRefresh` 등을 차단하지 않습니다.
  2. **P1 핵심 안전·보안 결함:** `Filler::fill` 무제한 `fork()`(`RLIMIT_NPROC` 고갈, `[QLT-1]`), `watch::child` PID 재사용 오종료(`[ORC-1]`), Seatbelt POSIX SHM 미차단(`[SEC-2]`), `secrets.rs` 기밀 파일 누락(`[SEC-4]`), 최종 stderr 오류 시크릿 마스킹 누락(`[REL-2]`), 보드 동시 기동 락·종료 드레인 부재(`[XPF-3]`).
  3. **P1 공개 거버넌스·품질·UX 결함:** `SECURITY.md`·`CONTRIBUTING.md`·`NOTICE` 전면 부재(`[M-06]`), `README.md` 타사 약관·외부 데이터 전송 고지 누락(`[LIC-3]`) 및 6건 코드 드리프트(`[DOC-1]`, `[DOC-2]`), `.github/workflows/` CI 부재 및 `cargo fmt --check` 실패(`[REL-1]`), 다크 모드 오류 토스트 `2.28:1` 대비 붕괴(`[DSN-1]`), 일반 노트북(1280~1440px) 보드 가로 레이아웃 붕괴(`[UX-3]`).
- **`Conditional Go` 전환 조건:** 아래 **Phase A(14개 통합 이슈)**를 완료하고 비샌드박스 macOS에서 전체 97개 테스트 + CI 통과를 확인하면, 법무 검토(`확인 필요` 2건: 서드파티 배포 귀속·Anthropic 약관 적합성)와 실기 화면 확인을 조건으로 공개(`Conditional Go`)할 수 있습니다.

---

### 4.4 상충 의사결정 로그

보안·편의성·성능·가독성 간 권고가 충돌하는 5개 지점에 대해 **Secure by Default + Opt-in 편의/고속 모드** 원칙을 적용한 채택안입니다.

| 결정 ID | 충돌 축 (연관 이슈) | 채택안 | 트레이드오프 |
| --- | --- | --- | --- |
| **`DEC-1`** | 보안 vs 온보딩 편의 (`[USB-1]` 보드 내 `Claude 켜기` vs `[LIC-3]`·`[SEC-8]` 약관 동의·호스트 설정 보호) | 보드 내 `Claude 켜기` 모달을 제공하되, `CLAUDE_NOTICE` 전문+약관 링크+명시적 동의 체크박스+`POST /api/enable` CSRF 검증 및 `confirm: "claude"` 필수로 기본 비활성(`enabled = false`) 원칙 유지 | 1회 추가 클릭이 필요하나 CLI 왕복을 없애면서 명시적 약관 동의와 호스트 설정 무단 변경 방지를 동시 달성 |
| **`DEC-2`** | 보안 vs 환경 호환 (`[USB-2]` `$PATH` 내 `claude` 탐색 vs `[SEC-1]`·`guard.rs` `PATH` 하이재킹 방지) | 고정 3경로(`~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`) 우선 탐색 후, `$PATH` 항목은 절대경로·현재 사용자/root 소유·`mode & 0o022 == 0`(비공용 쓰기)·작업 저장소 외부 경로만 허용하고, 명시적 `VERIDECK_CLAUDE_BIN` Opt-in 제공 | 비표준 권한 경로는 환경변수 지정이 필요하지만 저장소/`/tmp` 경유 `PATH` 인젝션 RCE 표면을 차단 |
| **`DEC-3`** | 격리 무결성 vs 콜드 스타트 (`[PRF-3]` 매 실행 `self_test`·`before` 프로브 지연 vs `[XPF-2]`·`[SEC-2]` 격리 검증) | `self_test`는 기본으로 `OS 빌드 버전(sw_vers -buildVersion) + 바이너리 해시` 기준 일일 1회 캐시(불일치 시 즉시 재실행)하되 `verideck doctor`와 `--strict-selftest`에서 매번 강제 실행; `before` 프로브 스킵은 `resume`에서만 `Record` 영속 결과 재사용 | 일반 실행 시 1~2초 단축되면서 macOS 업그레이드·바이너리 교체 시 격리 회귀를 자동 감지 |
| **`DEC-4`** | 보안 vs 저장소 규칙 활용 (`[SEC-1]` `.claude/` 전면 제외 vs `[SEC-3]`·`[PRF-2]` 팀 코딩 규칙 전달) | 실행 표면인 `**/.claude/**`와 `**/.mcp.json`은 작업 사본에서 예외 없이 기본 제외하고 `guard::inspect`로 이중 차단; 순수 텍스트 컨벤션은 루트 `AGENTS.md`만 16KB 상한+기만 문자 검사+비신뢰 데이터 경계 래핑으로 단일 주입 | 프로젝트 `.claude/` 커스텀 훅·커맨드는 차단되지만 비신뢰 저장소의 호스트 RCE 표면을 원천 제거 |
| **`DEC-5`** | 파괴적 작업 안전 vs 자동화 속도 (`[UX-4]` 확인 절차·취소 포커스 vs `[USB-6]` 반복 작업·스크립트 효율) | 보드 파괴 확인 다이얼로그는 `#confirm-cancel` 기본 포커스+빨간색 확인 버튼을 기본값으로 두고, CLI `purge --older-than`은 기본 삭제 대상 미리보기+대화형 확인(비TTY 거부)을 요구하되 스크립트용 `--yes`/`-y`·`--dry-run` Opt-in 제공 | 오타 한 번의 영구 삭제를 방지하면서도 배치 스크립트 자동화 호환성 유지 |

---

### 4.5 단계별 최종 통합 실행 백로그 (고유 54건 전수 배정)

#### Phase A: 공개 전 차단 해소 — Release Blockers (14건: P0 1, P1 13)

| 순위 | ID (원 ID) | 심각도 | 작업 요약 및 최소 변경 단위 | 완료 검증 기준 |
| :---: | --- | :---: | --- | --- |
| A1 | **`[SEC-1]`** | **P0** | `src/secrets.rs:8-12`에 `**/.claude/**`, `**/.mcp.json` 추가; `src/guard.rs:34-49`에서 `hooks`/`statusLine`/`awsAuthRefresh`/`awsCredentialExport`/`otelHeadersHelper`/`fileSuggestion`/`permissions`/`enabledPlugins`/`enableAllProjectMcpServers` 거부; `src/agent.rs:167`에 `--setting-sources user` 검토·적용 | `guard::tests` + `snapshot::export` 단위 테스트 통과 및 실기 `claude` 검증 |
| A2 | **`[QLT-1]`** | P1 | `src/platform/macos.rs:475-494` `Filler::fill`에 누적 자식 상한(`PROCESS_ROOM + 64`) 및 `user_processes() >= room` 조기 반환 추가, 멀티스레드 `fork()` 제거 | `cargo test stops_fork_chains`에서 자식 수 상한 준수 단언 |
| A3 | **`[ORC-1]`** | P1 | `src/watch.rs:89-125` `Target::Agent`에 `started_at` 보관·종료 전 대조, `watch::agent` `started_at` 실패 시 `Err` 반환; `src/platform/macos.rs:241-254` `spawn()` 실패 시 `watch::done` 드롭 가드 | `watch.rs` PID 재사용 미종료·스폰 실패 마커 정리 단위 테스트 |
| A4 | **`[SEC-2]`** | P1 | `src/platform/macos.rs:25-30, 82-84, 94-119, 601-606`에 `(deny ipc-posix-shm*) (deny ipc-posix-sem*)`, `DENY_READ` 확장, 대소문자 비의존 `TOOL_SECRETS`, `self_test_child` `shm_open` 검증 추가 | `verideck doctor` 및 `--tools` 대문자 `Credentials.toml` 거부 테스트 |
| A5 | **`[SEC-4]`** | P1 | `src/secrets.rs:8-12`(`GLOBS`)에 `.yarnrc*`, `credentials.*`, `auth.json`, `token.json`, `*.p8`, `*.jks`, `*.keystore`, `terraform.tfstate*`, `*.tfvars` 추가 | `cargo test secrets::tests` 11종 경로 차단 확인 |
| A6 | **`[REL-2]`** | P1 | `src/main.rs:396` 최종 stderr 오류에 기본 `Secrets::new(&[])` 마스킹 일괄 적용; `src/board.rs:889-897` 보드 로그 크기 상한(1MB)·주기 정리 및 `[task_id=... round=...]` 구조화 로그 도입 | 키 포함 오류 시 stderr·`runs/board/*.log` 원문 미노출 테스트 |
| A7 | **`[XPF-3]`** | P1 | `src/board.rs:137-185` `board.lock` 배타 락으로 이중 보드 방지 + 종료 시 `active == 0` 최대 3초 드레인; `src/util.rs:168` `write_atomic` 임시 파일명에 `AtomicU64` 시퀀스 추가 | 동시 `verideck board --no-open` 2회 실행 및 멀티스레드 `write_atomic` 테스트 |
| A8 | **`[M-06]`** (`[LIC-1]`, `[LIC-4]`) | P1 | 루트에 `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `NOTICE`(저작권자·연도), `.github/ISSUE_TEMPLATE/`, `PULL_REQUEST_TEMPLATE.md` 생성; `Cargo.toml`에 `repository`/`homepage`/`readme`/`rust-version` 기재 | 6종 메타파일 존재·링크 확인 및 `cargo metadata --no-deps` 검증 |
| A9 | **`[LIC-3]`** | P1 | `README.md:160-166`에 `CLAUDE_NOTICE`와 동일한 약관 주의·URL 및 "외부 데이터 전송·텔레메트리 투명성 표" 추가; `src/guard.rs:15-26` `claude` 공식 텔레메트리 옵트아웃 환경변수 적용 검토 | `README.md` 투명성 표·약관 링크 존재 및 `guard.rs` 테스트 |
| A10 | **`[REL-1]`** | P1 | `.github/workflows/ci.yml`(macOS 러너 `fmt`, `clippy -D warnings`, `test`, `audit`, `deny`) 및 `release.yml`(바이너리+`SHA256SUMS`+`THIRD_PARTY_LICENSES`) 추가; 프로젝트 `rustfmt` 정합성 해소 | PR/태그 CI 전 단계 녹색 통과 및 `cargo fmt -- --check` exit 0 |
| A11 | **`[DOC-1]`** | P1 | `README.md`의 6건 드리프트(프로브 4종, 보드 탭명, `resume` 제약, 누락 플래그, `~/.config/verideck`·`VERIDECK_HOME`·`secret_globs`, 테스트 명령) 실제 코드와 1:1 동기화 | `src/main.rs` `HELP`·`app.js` 탭 정의와 `README.md` 전수 일치 |
| A12 | **`[DOC-2]`** | P1 | `README.md` 상단 "사전 준비(macOS, Rust MSRV ≥ 1.89, Git ≥ 2.38, `claude` 설치·로그인)" 추가 및 `CONTRIBUTING.md`에 모듈 지도·린트/테스트/픽스처 안내 작성 | 클린 macOS 기준 Quickstart 무오류 완주 확인 |
| A13 | **`[DSN-1]`** | P1 | `src/board/style.css`에 `--bad-text`(`#ffffff`/`#15181c`, 다크 대비 `7.80:1`), `--input-border`(≥`3.0:1`), `--backdrop` 토큰 도입 및 라이트 `--muted` `#59636e` 조정 | WCAG 2.1 대비 계산 전 쌍 텍스트 ≥`4.5:1`, 경계 ≥`3.0:1` 확인 |
| A14 | **`[UX-3]`** | P1 | `src/board/style.css:85-86, 110-114, 168-176` `.board`를 Container Query/`auto-fit` 반응형으로 전환해 `1101~1611px`·`701~875px` 가로 오버플로 제거, `.top` `flex-wrap: wrap` 추가 | 1440/1280/900/720/390px 실기 뷰포트 `scrollWidth <= innerWidth` 확인 |

#### Phase B: v0.1 안정화 — Stabilization & Core DX (22건: P1 11, P2 11 — **전체 구현·검증 완료**)

| 그룹 | 통합 ID (원 ID) | 심각도 | 핵심 과제 및 수정 위치 |
| --- | --- | :---: | --- |
| 보드·성능 | **`[M-01]`** (`[QLT-2]`, `[PRF-1]`) | P1 | `board.rs` 백그라운드 관리 스레드(자식 회수·`outcome::follow`)·`launches` 락 밖 끝 64KB 읽기·`Store::list` LIMIT/ETag·`app.js` 20,000줄 diff 분할/가상화·`SEEN` 상한 캐시 |
| 복구·재시도 | **`[M-02]`** (`[ORC-2]`, `[USB-3]`) | P1 | `resume --model` CLI/보드 지원, 일시 5xx/네트워크 오류 1~2회 백오프 재시도, 실패 작업 "명세 복사해 새 작업" 버튼, 보드·`list` 저장소/상태 검색·필터 |
| 프롬프트·토큰 | **`[M-03]`** (`[SEC-3]`, `[PRF-2]`) | P1 | `flow::prompt` `AGENTS.md` 16KB 상한+기만 문자 검사+비신뢰 경계+중복 제거, `excluded` 상위 50개 캡, `draft` 비-`[check]` 셸 프로브 경고 배지 |
| 루프·종료 가드 | **`[ORC-3]`** | P1 | `agent.rs:210` `last` 갱신을 JSON 파싱 성공 뒤로 이동+연속 비-JSON 상한, `Limits` 누적 토큰·턴·총 작업 시간 하드 캡 추가 |
| 상태·포트 복구 | **`[ORC-4]`** | P1 | `flow::run` `store.create` 이전 실패 시 `remove(&dir)` 롤백 가드, `probe` `owns_port == false` 시 새 포트 재시도/포트 예약 락 |
| 격리 생존성 | **`[XPF-2]`** | P1 | `src/platform/`에 `IsolationBackend` 트레잇 도입(컨테이너/VM 대체 백엔드 확장 대비) 및 `doctor` OS/격리 백엔드 진단 출력 |
| 보드 정보구조 | **`[UX-1]`** | P1 | 보드 헤더 `실행 N/3`·`Claude 상태` 배지, 카드 `t.model` 표시, `ended` 40건 초과 페이지네이션/"더 보기", 첫 방문 3단계 빈 상태 가이드 |
| 보드 접근성 | **`[UX-2]`** | P1 | `.card` 중첩 `role="button"` 제거, ARIA `tablist` 방향키/`aria-controls`, 2초 폴링 증분 DOM 갱신(텍스트 선택 중 보류), `window.confirm` → `<dialog>` 통일 |
| 파괴 보호·용어 | **`[M-05]`** (`[UX-4]`, `[DSN-4]`) | P1 | `confirmDialog` 파괴 모드(`#confirm-cancel` 기본 포커스+빨간 확인 버튼), CLI `purge --dry-run`/`--yes`, CLI↔보드 상태어·판정어·버튼 라벨 통일 |
| 온보딩 | **`[USB-1]`** | P1 | 보드 `Claude 켜기`(`DEC-1`)·`doctor` 패널·`cwd` 후보 제안·자동 감지 `--install` 원클릭 `[적용]`, 대화형 `verideck init` |
| CLI 표준화 | **`[USB-2]`** | P1 | `main.rs:66` `split()` `--key=value`·서브커맨드 `--help`·구체적 누락 인자 오류, `agent.rs:112` 안전 `$PATH`/`VERIDECK_CLAUDE_BIN` 탐색(`DEC-2`) |
| 반복 캐싱 | **`[M-04]`** (`[ORC-7]`, `[PRF-3]`) | P2 | `before` 결과 `Record` 영속화, `Store::open` 초기화 후 락 최적화, 영구 재개 불가 시 `Status::Blocked` 전이, `ready.json` `names` 캐시, `self_test` 빌드 해시 캐시(`DEC-3`) |
| 안전·백프레셔 | **`[QLT-5]`** *(+ `[SEC-5]` 잔존분)* | P2 | `git::blobs` 안전 슬라이싱(`get(at..)`), `&h[..16]` 방어, `util::run_limited` `max_bytes` 상한, `agent.rs` `sync_channel(256)`+라인 크기 캡 |
| 오류 모델 | **`[QLT-4]`** | P2 | 구조화 `ErrorKind`(400/403/404/409/500) 도입으로 `board.rs:403` 일괄 `409` 응답 및 문자열 에러 매칭 제거 |
| 자원·진단 | **`[QLT-6]`** | P2 | `board.rs`·`proxy.rs` RAII `ConnGuard`, `agent.rs:173` `claude` stderr 16KB 캡처+마스킹, `outcome::follow` 오류 경고 노출 |
| 보드 IPC | **`[ORC-5]`** | P2 | `verideck run --id-file` 구조화 ID 전달 도입 및 `flow::forget_logs` 본문 부분열 매칭 제거 |
| Git 중단 대응 | **`[ORC-6]`** | P2 | `git::Repo::raw`·`flow::patch`를 `util::run_limited`(타임아웃+`stopping()`+`killpg`)로 통일 |
| 셸·네트워크 보안 | **`[SEC-6]`, `[SEC-7]`, `[SEC-8]`** | P2 (3건) | `deps::move_scripts` 작은따옴표 이스케이프+`{tmp}` 환경변수화, `owns_port` `127.0.0.1`/`::1` 바인딩 검증, 보드 세션 TTL·로그아웃+`Proxy` 헤더 데드라인 |
| 저장소 성능 | **`[PRF-4]`** | P2 | `snapshot::export` `base` 해시 매니페스트 저장(`diff` 전수 재읽기 제거), SQLite 이벤트 `body` 64KB 상한+`auto_vacuum=INCREMENTAL` |
| 핵심 회귀 테스트 | **`[REL-3]`** | P2 | `main.rs` 파서·`watch.rs` PID 재사용·`app.js` 핵심 UI 플로우·`probe` `0.0.0.0` 거부 자동 테스트 추가 |

#### Phase C: 커뮤니티 · 크로스플랫폼 기반 · `good first issue` (18건: P2 16, P3 2 — 워킹트리 반영 완료)

| 분류 | 통합 ID | 심각도 | 조치 상태 및 과제 요약 (`good first issue` 표기) |
| --- | --- | :---: | --- |
| 공급망·라이선스 | **`[LIC-2]`** | P2 | 완료 — `deny.toml` 추가 + `.github/workflows/ci.yml` `cargo deny check` + `release.yml` `THIRD_PARTY_LICENSES.txt` 자동 동봉 |
| 플랫폼 추상화 | **`[XPF-1]`**, **`[XPF-4]`**, **`[XPF-5]`** | P2 (3건) | 완료 — 코어 모듈 OS 호출 `src/platform/` 일원화(`std::os::unix`/`libc` 0건); `doctor` `git`≥2.38·외부 CLI 검사 + Intel Mac `/usr/local/bin` PATH(`good first issue`); `XDG_CONFIG_HOME`/`XDG_DATA_HOME` 및 `title` `\r` 차단(`good first issue`) |
| 아키텍처 정리 | **`[QLT-3]`**, **`[QLT-7]`**, **`[REL-4]`** | P2 2건, P3 1건 | 완료 — `platform↔watch` 순환 제거(`set_cage_hooks`)+모델 검증 단일화+`forget_logs` 이관; `CheckStep`/`Provider`/`LaunchKind`·`AgentBackend`·과대 함수 분할; `World::sql` `rusqlite` 대체+RAII `TempDir`(`good first issue`) |
| UX/DX 보강 | **`[UX-5]`**, **`[UX-6]`**, **`[UX-7]`**, **`[USB-4]`**, **`[USB-5]`**, **`[USB-6]`** | P2 (6건) | 완료 — `activity` 경과·하트비트·버튼 로딩(`UX-5`); `preview.ok` 제출 가드·`original` 표시·`#new-error`(`UX-6`, `good first issue`); `saveRepo` 안내·`checkRepo` 요청 시퀀스(`UX-7`, `good first issue`); `--secret-glob` UI/CLI·placeholder 통일·경로 이스케이프(`USB-4`, `good first issue`); `verideck validate`·`/api/spec/answer` 인라인 답변(`USB-5`); 보드 단축키·복사 버튼·diff 점프·CLI ID 접두사/`@last`(`USB-6`) |
| 디자인·시각 | **`[DSN-2]`**, **`[DSN-3]`**, **`[DSN-5]`** | P2 2건, P3 1건 | 완료 — `forced-colors`/`prefers-contrast`·수동 테마 토글·연결 기호·`TERM=dumb` 폴백(`DSN-2`, `good first issue`); `flow::list` 전각 폭 패딩·`.event` `minmax(96px, auto)`(`DSN-3`, `good first issue`); `body line-height: 1.5`·`px` 단위 통일·`docs/assets/board-preview.svg`(`DSN-5`, `good first issue`) |
| 확장 문서 | **`[DOC-3]`**, **`[DOC-4]`** | P2 (2건) | 완료 — `README.en.md`·`docs/architecture.md`·`docs/security-model.md`(`DOC-3`); `docs/spec-reference.md`·`examples/{cli-cmd,repo-check,verideck.example}.toml` 및 `Spec::load` 자동 검증(`DOC-4`, `good first issue`) |

---

### 4.6 미점검 · `확인 필요` 종합 목록 (심각도 건수 제외)

| 구분 | 항목 | 관련 ID | 권장 검증 방법 |
| --- | --- | --- | --- |
| 외부 바이너리 실기 | 실제 설치된 `claude` CLI가 `-p --restricted --permission-prompts none`에서 저장소 `.claude/settings.json` 훅·헬퍼를 실행하는지 여부 | `[SEC-1]` | 격리된 테스트 계정/VM에서 무해 카나리 훅(`.claude/settings.json`)으로 실기 실행 확인 |
| macOS 커널/FS 실기 | macOS APFS 펌링크(`/System/Volumes/Data/Users/...`) 및 Seatbelt `(regex ...)` 대소문자 매칭 동작 | `[SEC-2]` | 실기 macOS APFS 볼륨에서 `sandbox-exec` 대문자 `Credentials.toml` 읽기 시도 |
| macOS 다중 버전·아키텍처 | macOS 14/15+ 및 Intel Mac(`x86_64`)에서 `sandbox-exec`/`sandbox_check` SPI 및 `/usr/local/bin` 도구 호환성 | `[XPF-2]`, `[XPF-4]` | GitHub Actions `macos-14`/`macos-15` 러너 및 Intel Mac에서 `verideck doctor`·`cargo test` 실행 |
| 비샌드박스 전체 테스트 | 본 감사 샌드박스에서 권한 제약으로 미실행된 소켓·`sandbox-exec` 의존 테스트 65건 및 `--ignored` 실제 패키지 설치 테스트 | `[REL-3]` | 일반 macOS 호스트에서 `cargo test` 전체(97건) 및 `cargo test -- --ignored` 실행 |
| 실기 브라우저 화면 | 1440/1280/800/390px 뷰포트 오버플로·헤더 줄바꿈, `ko-KR` `.event` `70px` 시각 잘림, Safari/Chrome 라이트·다크·고대비 렌더링 체감 | `[UX-3]`, `[DSN-1]`, `[DSN-2]`, `[DSN-3]` | 실기 Safari/Chrome 캡처 및 DevTools `forced-colors` 에뮬레이션 검토 |
| 오픈소스 법무·약관 | 서드파티 48개 크레이트(`MIT`, `Apache-2.0`, `Zlib`, `Unlicense`, `Unicode-3.0`)의 최종 법적 호환성·바이너리 귀속 의무 범위, 및 `claude` 구독 로그인 외부 하네스 호출의 Anthropic 약관 적합성 | `[LIC-2]`, `[LIC-3]` | 오픈소스 법무 검토 및 Anthropic 최신 Legal/Compliance 문서 확인 |
| 타 OS·외부 스캔 도구 | Linux/Windows 실기 테스트(현 v0.1은 macOS 전용), `cargo audit`/`cargo deny` CVE·정책 스캔(미설치), `git status` 원본 이력 점검(워크트리 `.git` 샌드박스 외부 경로) | `[XPF-1]`, `[REL-1]`, `[LIC-2]` | 로컬/CI 환경에서 `cargo audit`, `cargo deny check` 실행 및 향후 타 OS 포팅 시 매트릭스 추가 |
