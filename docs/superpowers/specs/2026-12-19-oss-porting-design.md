# VeriDeck 오픈소스 해부 및 이식 설계서 (M6)

> **기준 커밋:** `253d58e` (`audit_agent_harness`)  
> **제약 조건:** `Cargo.toml` 직접 의존성 **8개 유지** (`libc`, `regex`, `rusqlite`, `serde`, `serde_json`, `sha2`, `toml`, `unicode-normalization`), `std::os::*`/`libc::*`는 `src/platform/` 내부로 엄격 격리, 웹 UI는 순수 DOM API (`textContent` 전용, `innerHTML`/`http(s)://`/`window.confirm`/`rem`/`#fff` 0건).

---

## 1. 라이선스 감사 및 클린룸 경계표

VeriDeck은 `Apache-2.0` 라이선스이므로, 퍼미시브 라이선스(`Apache-2.0` / `MIT`) 저장소만 참조하고, 카피레프트·소스어베일러블 저장소는 클론 및 코드 열람을 원천 배제했습니다.

| 대상 저장소 | 참조 SHA | 판정 라이선스 | 취급 방식 | 비고 및 `NOTICE` 반영 |
|---|---|---|---|---|
| `rtk-ai/rtk` | `a73d9bb` | **Apache-2.0** *(코어·텍스트·필터)* / ~~BUSL-1.1~~ | **부분 해부·이식** | `engine/`, `proxy/`, `plugin/`, `src/example_plugins.rs`, `src/llm_proxy.rs` 즉시 삭제 격리 후 Apache-2.0 영역(`src/`, `text/`)만 이식. `NOTICE`에 *RTK AI Labs (Apache-2.0)* 고지 추가 |
| `BloopAI/vibe-kanban` | `09576b3` | **Apache-2.0** | **아키텍처·패턴 이식** | `crates/git`, `crates/utils/src/diff.rs`, `packages/web-core` diff/리뷰 구조 참조. `NOTICE`에 고지 추가 |
| `stablyai/orca` | `af952ff3` | **MIT** | **UI/프롬프트 계약 이식** | Copyright (c) 2026 Lovecast Inc. — Side-by-Side 매칭 및 라인 코멘트 포맷 참조. `NOTICE`에 MIT 고지 추가 |
| `magnitudedev/magnitude` | `d85bece` | **Apache-2.0** | **헤드룸·프로파일·포트 참고** | `inference/seismic/discovery`, `headroom.rs`, 로컬 포트/헬스 계약 참조. `NOTICE`에 고지 추가 |
| `Niko1221/Strata` | `eb6613f` | **MIT** | **3-OS 하드웨어·모형 사이징 참고** | Copyright (c) 2026 Niko1221 and the Strata contributors — Windows Registry/sysfs/Mac RAM 수식 참고. `NOTICE`에 MIT 고지 추가 |
| `AzozzALFiras/claude-context-optimizer` | `d3248e7` | **MIT** | **캐시·아웃라인 패턴 참고** | Copyright (c) 2026 Azozz ALFiras — `SmartReadTool`·`SymbolIndex`·`GenericParser` 패턴 참고. `NOTICE`에 MIT 고지 추가 |
| `codingagentsystem/cas` | `a0a4b5a` | **MIT** | **SQLite/FTS5 패턴 참고** | Copyright (c) 2024-2026 CAS — `ImmediateTx`·`recording_text_fts` 패턴 참고. `NOTICE`에 MIT 고지 추가 |
| `mksglu/context-mode` | *(미클론)* | **ELv2** | **클론 금지 · 클린룸** | 소스 미열람. VeriDeck `src/memory.rs` FTS5 기반으로 독자 설계 |
| `oraios/serena` | *(미클론)* | **GPL-3.0** | **클론 금지 · 클린룸** | 소스 미열람. Regex 기반 `outline` 도구는 기존 `team/context.rs` 확장 |
| `smtg-ai/claude-squad` | *(미클론)* | **AGPL-3.0** | **클론 금지** | 기존 VeriDeck TUI/Board로 이미 대체됨 |

> `rtk`의 BUSL 모듈(`engine/`, `proxy/`, `plugin/`) 및 `rtk` 훅 기반 **명령어 인자 재작성(argv rewriting)**은 보안·무결성 원칙(`expect.output_contains` 보호)에 따라 일절 이식하지 않습니다.

---

## 2. VeriDeck 4대 이식 모듈 설계안 (Pack 1~4)

### Pack 1: 스마트 CLI 출력 압축 엔진 (`src/filter.rs` + `probe.rs` + `handoff.rs` + `settings.rs`)

- **새 모듈 `src/filter.rs` (0 추가 크레이트):**
  - 명령어 문자열을 **변경·재작성하지 않고** 캡처된 stdout/stderr만 명령어 접두사에 따라 지능적으로 압축하는 `compress_command_output(cmd: &[String], raw_redacted: &str, exit_code: Option<i32>, custom: &[CustomFilterRule], max_bytes: usize) -> String`.
  - 내장 컴팩터 5종 (`rtk` Apache-2.0 패턴 기반):
    1. `cargo test` / `nextest`: `Compiling`/`Downloading`/`test ... ok` 제거, `failures:`/`---- ... stdout ----` 블록 보존, 다중 스위트 합산.
    2. `cargo build` / `check` / `clippy`: 에러 블록 보존 + `clippy` 경고를 `[lint_rule]` 단위로 횟수 그룹화(`rule (Nx)` + 최대 3개 위치).
    3. `pytest`: 상태 머신으로 세션 배너·점 진행률·`warnings summary` 제거, `___ test ___`와 `E ` 어설션·`.py:\d+` 라인 보존.
    4. `go test` / `go build` 및 `vitest` / `jest` / `npm`: `node_modules` 스택 프레임 제거, 실패 어설션·요약 라인 우선 추출, 빈 출력 시 `"ok"` 반환.
    5. **범용 정규화 압축 (`handoff::compress_failure_output` 고도화):** `\r` 스피너 덮어쓰기 정리 → ANSI(CSI+OSC) 제거 → 빌드/패스 노이즈 우선 제거(`max_bytes` 이하라도 실행) → `"["` 단일 문자 매처 제거 및 정밀 마커 대체 → 타임스탬프·UUID·hex·임시경로 정규화 비인접 반복 압축(`×N`) → `never_worse` 가드(`raw_redacted.len() <= max_bytes`일 때 압축 결과가 원문보다 길어지면 원문 반환).
- **선언형 커스텀 필터 (`.verideck.toml` `[check.filters.<name>]`):**
  - `src/settings.rs`의 `[check]` 파서 내부에서 선택적 `filters` 테이블을 읽어 `s.hash`와 `s.check_text` / `s.blocked`에 포함시키고, `settings.trusted(proj.trusted_check.as_deref())`일 때만 `probe::run_all_with_filters`로 전달합니다(`replace`/`match_output` 제외, `is_fully_anchored` 검증).
- **`src/probe.rs` 순서 버그 수정:**
  - `expect.output_contains` / `expect.body_contains` 판정은 **반드시 압축 전 원문**에 대해 수행.
  - `Check.evidence`는 `tail(&secrets.redact(s), EVIDENCE)` 대신 `filter::compress_command_output(run, &secrets.redact(s), o.code, custom_filters, EVIDENCE)`를 사용해 4KB 이전 줄의 근본 에러(`error[E...]`)를 보존합니다.

### Pack 2: `outline` 심볼 탐색 + SHA-256 읽기 캐시 + Team FTS5 장기 기억

- **Part A — `src/agent/local.rs` 도구 고도화:**
  - **`outline { path, max_symbols? }` (`ToolKind::Read`, 읽기/쓰기 공용):** `safe_work_path` → 크기 상한(512 KiB) → NUL 검사 → **줄 자르기 전 `secrets.redact()` 선행** → 언어별(`.rs`, `.ts/.js`, `.py`, `.go`, `.toml`, `.md`) 시그니처 + `L<라인번호>` 추출(기본 120 / 최대 200심볼, 16 KiB 상한) + `read_file(path, start_line, end_line)` 유도.
  - **세션 내 SHA-256 `ReadCache` (`chat_once` 내부):** `HashMap<String, CachedFileState { sha256, ranges }>`로 동일 파일·포함 범위 재요청(`!force`) 시 64 KiB 재주입 대신 ~40토큰 확인 메시지(`[캐시 적중] ... sha256:... 변경 없음`) 반환, `write_file`/`edit_file` 시 즉시 무효화, `tool_result` 로그에 `cache_hit`/`saved_bytes` 기록.
- **Part B — `src/memory.rs` + `src/team/{orchestrator,apply}.rs` Team FTS5 연결:**
  - `memory::record_lesson`의 `unchecked_transaction()`을 **`TransactionBehavior::Immediate`**로 교체해 동시 워커/보드 쓰기 시 업그레이드 데드락 제거.
  - 팀 트랙 실행 전 `recall_for_prompt(..., limit=4)`(병렬 워커 진입 전 1회 조회)로 `# 이 저장소의 과거 교훈 (참고용)` 주입, 완료·적용 시 `task_id = "team:<session_id>"`로 자동 저장(`Class::Secret` 격리 준수).
- **Part C — 대용량 실패 출력 FTS5 청크 색인 (`src/store.rs` `VERSION = 6`):**
  - `output_chunk` + `output_chunk_fts(tokenize='unicode61')` 스키마 마이그레이션(`v5 -> v6`, `Store::delete` 정리 포함).
  - **`Class::Secret` 가드:** 비밀 저장소는 `output_chunk`에 **0행만 저장**(미기록), 비비밀 저장소에서 4 KiB를 초과한 실패 로그만 ~40줄(5줄 겹침) 청크로 색인해 재작업 프롬프트에 `bm25()` 관련 진단 발췌를 보충합니다.

### Pack 3: 구조화 Hunk Diff 뷰어 & 라인 인라인 코멘트 재작업 (`src/git.rs` + `src/team/` + `src/board/`)

- **구조화 Diff 모델 (`src/team/mod.rs`) & Git 통합 Diff 파서 (`src/git.rs`, `src/team/orchestrator.rs`):**
  - `flow::patch`와 공유하는 안전한 `git::diff_no_index_dir` / `git::diff_pair_unified`(`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=null`, `core.hooksPath=null`, `--no-ext-diff`)로 `build_diff_card`의 앞 20줄 덤프를 대체하고, 순수 Rust `parse_unified_hunks`로 `DiffFilePatch { path, kind, owner, binary, truncated, additions, deletions, hunks: Vec<DiffHunk> }` 생성(카드당 64 KiB / 파일당 800줄 상한, `DiffCard.file_diffs` 추가 + `diff_preview` 하위 호환 유지).
  - 엄격 보드 `board::detail`에도 `file_diffs` 선택 필드를 함께 제공.
- **순수 DOM Unified / Side-by-Side 렌더러 (`src/board/{index.html,style.css,app.js}`):**
  - Diff 카드 헤더(및 엄격 보드 Diff 탭)에 `[통합]` / `[나란히]` 토글 추가, `pairHunkLines`로 연속 `del`/`add` 런을 4컬럼 CSS Grid(`.diff-grid-split`)로 정렬(`px` 단위, `rem`/`#fff`/`innerHTML` 0건).
- **라인 범위 선택 & 인라인 코멘트 재작업:**
  - `.diff-ln-btn` 클릭(`Shift+클릭`으로 범위 선택) → 순수 DOM 인라인 코멘트 폼 → `[코멘트 기반 수정 요청]`이 `review_comments` + 자동 `focus_path`를 `/api/team/session/:id/send`로 전달(`TeamHub::send`가 `snapshot::safe_path`·`secrets.has_key` 검증 후 `[라인별 수정 요청 (N건)]` 포맷으로 턴 시작 또는 `steer_queue` 전달).

### Pack 4: 3-OS 하드웨어 프로파일러 & 로컬 엔진 카탈로그 (`src/platform/` + `src/agent/local.rs` + `doctor`)

- **3-OS 무의존성 하드웨어 프로브 (`src/platform/{mod,macos,linux,windows}.rs`):**
  - **macOS:** `libc::sysctlbyname`(`hw.memsize`, `hw.pagesize`, `vm.page_*`, `iogpu.wired_limit_mb`, `hw.optional.arm64`, `machdep.cpu.brand_string`) + Apple Silicon Unified 풀 / Intel `system_profiler` JSON.
  - **Linux:** `/proc/meminfo` + cgroup v1/v2(`memory.max`/`high`/`current`) 클램프, `/proc/cpuinfo`, AMD KFD/DRM sysfs(`mem_info_vram_total`, `mem_info_gtt_total`), `/dev/nvidia0` 존재 시 `nvidia-smi`.
  - **Windows:** WMI 미사용 — `GlobalMemoryStatusEx` + `GetLogicalProcessorInformationEx` + Registry(`ProcessorNameString`, `HardwareInformation.qwMemorySize` 64-bit VRAM) + 선택적 `nvidia-smi`.
- **권장 양자화/컨텍스트 산출 & `verideck doctor` 통합 (`src/main.rs`):** Unified / Discrete 실효 메모리 공식으로 로컬 모델·양자화·컨텍스트 권장 등급 및 Windows 페이지파일 `< 4 GiB` 경고를 `doctor` 및 `doctor --json`(`"hardware"`)으로 출력.
- **로컬 엔드포인트 탐지 확장 (`src/agent/local.rs`):** `DEFAULT_ENDPOINTS`에 `:8080/v1`, `:8080/inference/v1`, `:8000/v1`, `:5000/v1` 추가, 포트당 250ms TCP connect 프리체크, `/health`·`/props` 폴백(`n_ctx`·로딩 중 상태 표시).

---

## 3. 구현 마일스톤 로드맵 (`M6-1` ~ `M6-4`)

- **M6-1 (`Task 1`):** `NOTICE` + `src/filter.rs` + `src/handoff.rs` + `src/settings.rs` + `src/probe.rs` + `src/flow.rs` + `src/team/orchestrator.rs`
- **M6-2 (`Task 2`–`Task 3`):** `src/agent/local.rs`(`outline` + `ReadCache`) + `src/store.rs`(`v5 -> v6`) + `src/memory.rs` + `src/team/` + `src/flow.rs`
- **M6-3 (`Task 4`–`Task 5`):** `src/git.rs` + `src/team/` + `src/board.rs` + `src/board/{index.html,style.css,app.js}` + `tests/{board,team}.rs`
- **M6-4 (`Task 6`):** `src/platform/{mod,common,macos,linux,windows}.rs` + `src/agent/local.rs` + `src/main.rs` + `tests/cross_platform.rs` + 문서 동기화
