# VeriDeck Live Team Workspace 설계서

- **작성일:** 2026-12-19
- **대상 저장소:** `verideck` (`v1.0.0` 기반 확장)
- **채택 접근안:** 접근안 A — 보드 내장 실시간 팀 엔진(`src/team/`) + 메모리 브로드캐스트 & SQLite 영속화

---

## 1. 배경 및 의도 (Intent & Why)

기존 VeriDeck(`v1.0.0`)은 "에이전트의 완료를 믿지 말고 확인한다"는 검증 중심 철학에 따라 **명세(.toml) 작성 → 단일 구현자 백그라운드 실행 → 프로브 검사 → 감사자 1명 사후 검토 → 승인 커밋**의 순차 파이프라인으로 구현되어 있다.

하지만 실제 사용자가 일상 개발에서 원하는 경험은 다음과 같다.
1. **입력 장벽 제로:** 복잡한 명세 양식을 채우지 않고, **대화창에 프롬프트·질문·요청을 한 줄 넣으면 끝**이어야 한다.
2. **가시적인 멀티 에이전트 라이브 창:** `Claude`, `Local`, `Gemini`, `Codex` 각자의 창이 화면에 동시에 떠 있고, 지금 무엇을 생각하고 어떤 파일을 읽거나 고치고 있는지 **실시간으로 확인**할 수 있어야 한다.
3. **공급자 경계 없는 팀 협업:** 서로 다른 모델들이 하나의 팀 대화방에서 `@멘션`으로 질문·반박·합의하며 역할을 나누고, 구현과 검토까지 함께 수행해야 한다.
4. **안전한 코드 반영:** 팀이 작업하는 동안 사용자의 실제 작업 폴더가 망가지지 않도록 **격리 사본에서 작업한 뒤, 완료 시 원클릭으로 Diff 확인 및 반영/커밋**할 수 있어야 한다.

---

## 2. 목표, 비목표 및 안티-목표 (Goals / Non-Goals / Anti-Goals)

### 목표 (Goals)
- **채팅 우선 메인 화면:** `verideck board` 접속 시 **팀 채팅 워크스페이스**를 기본 메인 화면으로 표시하고, 기존 **엄격 검증 보드(칸반)**는 상단 탭으로 병행 유지한다.
- **3단계 자동 적응 라우팅 (Adaptive Fast-Path):** 입력 복잡도에 따라 `트랙 A(즉답/토론)` · `트랙 B(단순 수정)` · `트랙 C(복합 팀 구현)`으로 자동 분기하며, 입력창 옆 모드 칩(`자동` 기본 / `즉답` / `팀 토론` / `팀 구현`)으로 수동 고정도 허용한다.
- **실시간 에이전트 창:** 활성 에이전트별 창(1~4개 적응형 그리드)에 **실시간 토큰·사고 과정(thinking)·현재 읽고/수정 중인 파일·누적 토큰/경과 시간**을 ACP 정렬 이벤트 스키마 기반 저지연(<100ms) SSE로 스트리밍한다.
- **동적 의장 + 역할 관점 분화 + 공유 `plan.md` 합의 보드:** 매 턴 준비된 에이전트 중 1명이 동적 의장(Moderator)을 맡고 참여 에이전트별 관점(설계·보안 / 구현 / 테스트·엣지케이스)을 자동 분화하며, 전체 대화 전문 재전송 대신 **공유 `plan.md` 합의 문서 + 최근 `@멘션` 델타 + 경량 Repo Map**으로 조율 토큰을 절감하면서 **최대 2~3라운드 하드 캡**으로 무한 대화를 방지한다.
- **로컬 오픈소스 LLM 실전 호환:** Qwen3-Coder·DeepSeek·Devstral·GLM·gpt-oss 등 LM Studio/Ollama 로컬 추론 모델의 `<think>` 방화벽 상태 머신·이중 Thinking 채널·트랙별 Thinking 예산 제어를 기본 내장한다.
- **파일 영역 분담 + 공유 격리 사본 + 리스 보호:** 구현 시 CoW 격리 사본 1개를 공유하되, 킥오프 단계에서 파일/모듈 영역을 분담하고 세션 내 파일 리스 + SQLite `file_lease`로 겹침을 즉시 감지·직렬화한다.
- **원클릭 반영 및 파일별 빠른 피드백:** 코드 변경이 끝나면 채팅 타임라인에 Diff 요약·자동 검증 결과 카드를 표시하고, 버튼 한 번으로 안전하게 브랜치 커밋(또는 클린 워킹트리 패치 적용)을 수행하거나 특정 파일만 찍어 `[이 파일만 수정]` 피드백을 바로 후속 턴에 주입한다.
- **장애·미로그인 조기 감지:** `gemini` 미로그인 대화형 프롬프트 행(5분 대기) 같은 장애를 5초 내 감지해 해당 에이전트를 `로그인 필요` 배지로 자동 제외하고, 남은 팀원끼리 중단 없이 계속 진행한다.

### 비목표 (Non-Goals)
- 에이전트가 작업 도중 사용자의 실제 작업 폴더(Working Tree)를 직접 덮어쓰는 실시간 인플레이스 편집(1단계 범위 밖).
- `xterm.js`·React·Vite 같은 프론트엔드 번들러나 추가 Rust 크레이트 도입(기존 8개 직접 의존성 및 `--offline --locked` 빌드 유지).
- OS별 대화형 PTY 에뮬레이션 및 WebSocket 게이트웨이 구축.
- 외부 클라우드 서버·텔레메트리·계정 동기화.

### 안티-목표 (Anti-Goals — 기술적으로 동작해도 실패로 간주)
- `"test"`나 간단한 질문에 사본 복사·TOML 초안·다중 턴 회의가 돌아 수십 초 이상 대기시키는 UX.
- 4개 에이전트가 동시에 토큰을 스트리밍할 때 SQLite `database is locked` 경합으로 화면이 끊기거나 실패하는 구조.
- 기밀(`Class::Secret`) 저장소에서 팀 대화나 요약 컨텍스트가 클라우드 에이전트(`claude`, `codex`, `gemini`)로 단 1바이트라도 유출되는 경로.
- API 키·토큰 등 시크릿이 마스킹되지 않은 채 라이브 스트림이나 채팅 기록에 노출되는 경로.

---

## 3. 제약 조건 및 보안 불변량 (Constraints & Invariants)

1. **의존성·오프라인 불변량:** `Cargo.toml` 직접 의존성(8개)을 늘리지 않으며 `cargo build/test --offline`을 100% 유지한다.
2. **프론트엔드 보안 불변량:** 기존 테스트(`tests/board.rs:screen_code_never_turns_text_into_html`)를 유지한다. `src/board/index.html`에 외부 `http://`/`https://` URL 및 인라인 스크립트 금지, `src/board/app.js`에 `innerHTML`/`outerHTML`/`insertAdjacentHTML` 금지(순수 DOM API만 사용).
3. **OS 격리 경계 불변량:** `std::os::*` 및 `libc::*` 호출은 `src/platform/` 내부로만 제한한다.
4. **로컬 API 인증·CSRF 보호:** 새로 추가되는 모든 `/api/team/*` 엔드포인트는 기존 `board.rs`와 동일한 `Host: 127.0.0.1:<port>`, `Sec-Fetch-Site`, 인증 쿠키, POST `Origin` + `X-VeriDeck: 1` + `application/json` 검증을 통과해야 한다.
5. **저장소 등급 및 시크릿 경계:**
   - `Class::Secret` 저장소: 팀 로스터에서 클라우드 에이전트(`claude`, `codex`, `gemini`)를 원천 제외하고 `Local`만 활성화한다.
   - `Class::Private` 저장소: `project.allow_private`에 허용된 공급자와 `Local`만 참여시킨다.
   - 모든 라이브 `StreamEvent`, `TeamMessage`, 공유 `plan.md`, 경량 Repo Map 출력은 메모리 브로드캐스트·프롬프트 주입·SQLite 기록 직전에 `Secrets::redact`를 반드시 거친다.
   - 격리 사본과 경량 Repo Map은 모두 `snapshot::export_with_listing`으로 정제된 트리에서만 생성해 `secret_globs` 및 민감 파일을 원천 제외한다.

---

## 4. 검토한 구현 접근안 (Approaches Considered)

| 접근안 | 핵심 구조 | 장점 | 트레이드오프 |
|---|---|---|---|
| **A. 보드 내장 실시간 팀 엔진 + 메모리 브로드캐스트 & SQLite 영속화 (채택)** | `verideck board` 내부에 `src/team/` 오케스트레이터와 인메모리 pub/sub 브로드캐스터를 두고, 확정 메시지·체크포인트만 SQLite에 저장 | 토큰 스트리밍 저지연(<100ms), 동시 스트리밍 시 SQLite 락 경합 없음, 추가 크레이트·데몬 0개, 기존 4대 어댑터·CoW·`file_lease` 100% 재사용 | 보드 프로세스 자체를 종료(`Ctrl-C`)하면 진행 중인 팀 턴은 안전 중단됨(중간 산출물은 보존; 장기 무인 작업은 기존 `엄격 검증 보드` 탭 사용) |
| **B. 세션마다 별도 CLI 서브프로세스 스폰 + SQLite 폴링 중계** | `verideck run`처럼 팀 요청마다 OS 프로세스를 띄우고 모든 스트림 이벤트를 SQLite에 기록 후 보드가 폴링 | 보드를 닫아도 백그라운드 지속 실행 | 4개 에이전트 동시 토큰 쓰기 시 SQLite `database is locked` 경합·지연 증가, 실시간 채팅 개입·취소 제어 복잡 |
| **C. 독립 데몬 + 실제 PTY + WebSocket** | 상주 데몬이 각 CLI를 대화형 PTY로 유지하고 WebSocket + 웹 터미널로 중계 | 네이티브 대화형 CLI 화면·로그인 프롬프트 그대로 노출 | PTY/ConPTY·WebSocket·터미널 번들 의존성 급증, 구조화된 `@멘션`·시크릿 마스킹·파일 리스·원클릭 Diff 통합 난이도 폭증 |

**채택 사유:** 사용자의 핵심 기대치("채팅 입력 → 즉각 반응 + 4개 에이전트 실시간 창 + 팀 대화 + 격리 사본 원클릭 적용")를 기존 VeriDeck의 8-크레이트 경량 아키텍처와 보안 경계를 훼손하지 않고 가장 안정적으로 달성할 수 있는 유일한 구조다.

---

## 5. 상세 아키텍처 설계 (접근안 A)

### 5.1 실시간 스트리밍 어댑터 확장 (`src/agent/`) — ACP 정렬 이벤트 & 로컬 `<think>` 방화벽

기존 `AgentBackend`는 턴이 끝난 뒤 결과(`Res<Vec<String>>` / `Res<(String, Vec<String>)>`)만 반환했다. 이를 깨지 않으면서 실시간 스트리밍을 지원하기 위해 `StreamSink` 콜백(또는 `Option<&dyn StreamSink>`)을 도입한다. 내부 이벤트 스키마는 향후 OpenCode 등 외부 ACP(Agent Client Protocol) 에이전트 어댑터를 손쉽게 붙일 수 있도록 ACP 개념(`thought`, `message_chunk`, `tool_call`, `tool_call_update`, `plan`)과 정렬한다.

```rust
pub enum StreamEvent {
    ThoughtDelta(String),        // ACP thought: 모델의 사고·추론 조각
    MessageChunk(String),        // ACP message_chunk: 응답 본문 토큰 조각
    ToolCall {                   // ACP tool_call: 읽고/수정 중인 파일·도구 활동 시작
        id: String,
        tool: String,
        path: Option<String>,
        kind: ToolKind,          // Read | Edit | Search | Command | Other
    },
    ToolCallUpdate {             // ACP tool_call_update: 도구 완료·실패 상태
        id: String,
        status: ToolStatus,      // Running | Done | Failed
        summary: Option<String>,
    },
    PlanUpdate(String),          // ACP plan: 공유 plan.md 요약 갱신
    Usage {                      // 창 헤더 실시간 표시용 누적 사용량
        tokens: u64,
        elapsed_ms: u64,
    },
    Status(String),              // "연결 중", "검토 중", "완료" 등 짧은 상태
    Warning(String),             // 재시도·파일 리스 경고 등
}
```

공급자별 스트리밍 매핑 및 장애 방어:
1. **Claude (`src/agent/claude.rs`):**
   - `--verbose --output-format stream-json --include-partial-messages`를 사용해 `stream_event`(`content_block_delta`의 `thinking_delta` / `text_delta`)를 즉시 `ThoughtDelta`/`MessageChunk`로 전달하고, 턴 사용량을 `Usage`로 발행한다.
   - `tool_use` / `tool_result` 블록에서 `Read`/`Grep`/`Glob`은 `ToolKind::Read`, `Edit`/`Write`/`MultiEdit`은 `ToolKind::Edit`과 대상 파일 경로(`file_path`/`path`)를 추출해 `ToolCall`/`ToolCallUpdate`로 발행한다.
2. **Local (`src/agent/local.rs`) — 오픈소스 코딩 모델(Qwen3·DeepSeek·Devstral·GLM·gpt-oss) 실전 방어:**
   - OpenAI 호환 `/chat/completions` 호출에 `stream: true` SSE 파서를 기존 `TcpStream` 기반으로 추가한다(외부 HTTP 크레이트 없음; 서버가 비스트리밍 JSON을 돌려주면 자동 폴백).
   - **이중 Thinking 채널 + `<think>` 방화벽 상태 머신 ("Prose Trap" 방지):**
     - LM Studio·Ollama 서버와 모델 템플릿에 따라 추론 토큰이 `delta.reasoning_content` / `delta.reasoning` 필드로 오기도 하고 `delta.content` 안의 `<think>...</think>` 태그로 섞여 오기도 한다.
     - 파서는 엄격한 3상태 머신(`Normal` → `InsideThink` → `PostThink`)으로 동작하며, `InsideThink` 상태에서는 모든 청크를 `ThoughtDelta`로만 라우팅하고 `</think>`가 나오기 전까지 도구 호출 패턴(`<tool_call>`, JSON 코드 예시 등)을 **절대 실행 명령으로 해석하지 않는다**.
   - **트랙별 Thinking 예산 제어 (`enable_thinking` / 토큰 상한):**
     - Track A(`즉답`)에서는 로컬 추론 모델이 `"test"` 같은 단문에도 수천 토큰 사고 루프에 빠지지 않도록 낮은 추론 상한(또는 지원 서버 대상 `enable_thinking: false` 힌트)을 적용하고, Track C(복잡한 설계·디버깅)에서는 충분한 추론 예산을 허용하되 도구 루프 하드 캡을 유지한다.
   - **멀티턴 추론 이력 정리:** 다음 턴 메시지 구성 시 일반 텍스트 턴에서는 장황한 사고 원문을 덜어내고 핵심 결론과 도구 결과만 전달해 컨텍스트 낭비와 파싱 루프를 방지한다.
   - 도구 루프의 `read_file`/`list_files` → `ToolKind::Read`, `write_file`/`replace_in_file` → `ToolKind::Edit`으로 `ToolCall`/`ToolCallUpdate`를 발행한다.
3. **Gemini (`src/agent/gemini.rs`) — 미로그인 행 조기 감지 포함:**
   - 기존 `stream-json`의 `message(delta=true)` → `MessageChunk`, `thought` 필드 → `ThoughtDelta`, `tool_use`/`tool_result` → `ToolCall`/`ToolCallUpdate`, `stats.total_tokens` → `Usage`로 즉시 발행한다.
   - **조기 인증 실패 감지 (필수 수정):**
     - `preflight`: `~/.gemini/oauth_creds.json` 또는 유효한 인증 상태가 없으면 즉시 `AgentErrorKind::AuthExpired` 성격의 안내를 반환하거나(테스트용 mock 바이너리(`VERIDECK_GEMINI_BIN`) 환경에서는 우회 허용),
     - 실행 루프: stdout/stderr의 비-JSON 줄에서 `Opening authentication page`, `Do you want to continue? [Y/n]`, `Please visit the following URL` 같은 대화형 로그인 프롬프트 패턴이 감지되면 `MAX_BAD_LINES`나 300초 `idle`을 기다리지 않고 **즉시 자식 프로세스를 종료하고 `AuthExpired`("Gemini에 로그인되어 있지 않습니다. 터미널에서 `gemini`를 실행해 로그인하세요")를 반환**한다.
4. **Codex (`src/agent/codex.rs`):**
   - 기존 `codex exec --json` 스트림의 `reasoning` 아이템 → `ThoughtDelta`, `agent_message` → `MessageChunk`, `file_change`/`command_execution` → `ToolCall`/`ToolCallUpdate`, 사용량 → `Usage`로 발행한다.
5. **Fake (`src/agent/fake.rs`):**
   - 테스트에서 스트리밍·사고·파일 활동·토큰 사용량·멘션을 결정론적으로 검증할 수 있도록 선택 필드(`thinking`, `chunks`, `tool_events`, `tokens`)를 하위 호환 방식으로 지원한다.

> **보안:** 모든 `StreamEvent` 텍스트·경로는 `Secrets::redact`를 통과한 뒤에만 `StreamSink`로 전달된다.

---

### 5.2 팀 룸 오케스트레이터 (`src/team/`)

새 모듈 `src/team/`을 구성한다(`mod.rs`, `router.rs`, `context.rs`, `orchestrator.rs`, `hub.rs`, `lease.rs`, `apply.rs`).

#### A. 3단계 자동 적응 라우팅 (`src/team/router.rs`)
사용자가 채팅창에 `text`와 `mode`(`auto | instant | discuss | build`)를 보내면 아래와 같이 실행 트랙을 결정한다.

1. **수동 모드 지정 시:** `instant` → Track A(단일 즉답), `discuss` → Track A(팀 토론), `build` → Track C(팀 구현).
2. **`auto` 모드(기본):**
   - **1차 로컬 규칙 분류 (0ms, 토큰 소모 0):**
     - 인사·테스트·단문 질문(`"test"`, `"안녕"`, 물음표 위주, 코드 수정 동사 없음) → **Track A (`Instant`)**.
     - `"토론"`, `"의견"`, `"비교"`, `"리뷰해줘"`, `"@all"` 또는 복수 `@멘션` 포함 + 수정 지시 없음 → **Track A (`Discuss`)**.
     - 명확한 단일 수정 요청(짧고 파일 1개/오타/설정값 변경 수준, 또는 Diff 카드의 `[이 파일만 수정]` 피드백) → **Track B (`QuickEdit`)**.
   - **2차 경량 분류 (모호한 요청만):** 의장(Moderator)의 첫 응답 헤더에 `[TRACK: instant | discuss | quick_edit | team_build]` 구조화 태그를 포함시켜 즉시 해당 트랙으로 진입한다(추가 별도 왕복 최소화).

#### A-2. 공유 `plan.md` 합의 보드 · 경량 Repo Map · 역할 관점 분화 (`src/team/context.rs`)
다중 에이전트 협업 시 발생하는 "조율 세금(Coordination Tax — 전체 채팅 전문 반복 주입으로 인한 토큰 폭증)"과 "4개 모델의 동일 의견 반복"을 막기 위해 3가지 컨텍스트 압축·분화 장치를 기본 탑재한다.

1. **공유 `plan.md` 합의 보드 (`runs/team-<session>/plan.md`):**
   - 매 턴 전체 대화 기록 전문을 모든 에이전트에 다시 넣지 않고, 의장이 갱신하는 **짧은 살아있는 합의 문서(`plan.md`, 최대 4 KiB: 목표·확정 설계·파일 분담표·미결 쟁점)** + **최근 `@멘션`·직전 2~3개 메시지 델타**만 각 에이전트에 주입한다.
   - `plan.md`가 갱신될 때마다 `StreamEvent::PlanUpdate` 및 SSE `plan_update` 이벤트로 브라우저에 동기화한다.
2. **경량 Repo Map 자동 주입 (Aider 방식 경량 구현):**
   - 위생 읽기 캐시(`snapshot::export_with_listing` 산출물)에서 외부 파서 크레이트 없이 파일 트리 + 주요 언어(`.rs`, `.ts`, `.js`, `.py`, `.go`, `.toml`)의 최상위 심볼 시그니처(`fn`/`struct`/`enum`/`trait`/`class`/`def`/`export`)만 추출해 **상한 8 KiB의 경량 Repo Map**을 캐싱한다.
   - 코드 질문(Track A 코드 조회), 킥오프(Track C), 로컬 모델(`LocalBackend`) 호출 시 프롬프트 상단에 자동 주입해 불필요한 탐색 턴을 크게 줄인다(`Secrets::redact` 필수 적용).
3. **역할 관점 자동 분화 (Roo Code 페르소나 차용):**
   - 팀 토론(Track A `Discuss`) 및 팀 구현(Track C) 시작 시 참여 에이전트 수에 따라 서로 겹치지 않는 짧은 관점 프롬프트를 자동 배정한다:
     - **의장 (Moderator):** 전체 아키텍처·합의 요약·영역 분담
     - **팀원 2:** 구현 단순성·코드 품질·기존 패턴 일관성
     - **팀원 3:** 보안·예외 처리·엣지 케이스·테스트 커버리지
     - **팀원 4:** 성능·메모리·회귀 위험·운영 안정성
   - 향후 레시피 프리셋(`버그 헌팅`, `보안 리뷰`, `리팩터링`)으로 확장할 수 있도록 역할 프로필을 데이터 구조(`RoleLens`)로 분리한다.

#### B. 트랙별 실행 흐름 (`src/team/orchestrator.rs`)

- **Track A · 즉답 / 팀 토론 (2단 격리 읽기 모델 — 빌더 검토 반영 결정)**
  - 외부 CLI(`claude`, `codex`, `gemini`)에는 자체 `secret_globs` 제외 플래그가 없으므로, 실제 저장소 루트(`repo.root`)를 직접 넘기면 기밀/키 파일 경계가 깨진다. 이를 막으면서도 `"test"` 같은 즉답 지연을 0ms로 유지하기 위해 **2단 모델**을 사용한다:
    1. **순수 대화·단문 인사/핑 (`"test"`, `"안녕"`, 저장소 파일 조회 불필요):** 빈 임시 스크래치 폴더(`0ms` 복사)에서 즉시 실행한다.
    2. **저장소 코드 질문·리뷰·토론 (`"이 함수 뭐야?"`, `"아키텍처 비교해줘"`):** `(repo, HEAD, secret_globs_hash)`를 키로 하는 **지연 생성·재사용 위생 읽기 캐시(`snapshot::export_with_listing`)**를 1회 생성해 읽기 전용으로 공유한다(이후 Track B/C 전환 시에도 이 캐시를 CoW `base`로 즉시 재사용).
  - **즉답 (`Instant`):** 저장소 등급에서 허용되고 헬스 체크를 통과한 가장 빠른 활성 에이전트 1개(또는 사용자가 `@claude` 등으로 지목한 에이전트)가 즉시 스트리밍 응답한다.
  - **팀 토론 (`Discuss`):**
    1. 활성·정상 상태인 에이전트들이 동적 의장 주도로 참여한다.
    2. **라운드 1 (의장 오프닝 + 팀원 의견):** 의장이 논점을 정리하고 관련 팀원을 `@멘션`하거나, 활성 팀원들이 병렬로 짧은 관점(설계·보안·테스트 등)을 제시한다.
    3. **라운드 2 (자유 `@멘션` 반박·보완, 선택):** 메시지에 `@claude`/`@local`/`@gemini`/`@codex` 멘션이 있으면 지목된 에이전트만 응답한다.
    4. **라운드 3 (의장 최종 정리, 하드 캡):** 최대 **3라운드(총 발언 최대 8회, 벽시계 최대 3분)** 내에 의장이 합의안을 요약하고 종료한다.

- **Track B · 단순 수정 (격리 사본, 경량 1+1 + 최대 1회 자동 수정)**
  1. 위생 읽기 캐시(또는 저장소 `HEAD`)에서 CoW 격리 사본(`runs/team-<session>/work`)을 생성한다(이미 활성 세션 사본이 있으면 유지).
  2. 담당 에이전트 1명이 사본에서 실시간 스트리밍으로 파일을 수정한다.
  3. 신뢰된 `.verideck.toml` 검사가 있으면 `probe::run_all`을 실행하고, 실패 시 `handoff::compress_failure_output` 피드백을 넣어 **최대 1회 자동 수정**을 시도한다.
  4. 다른 가용 에이전트 1명이 변경 `diff`를 짧게 크로스 체크한다(가용 에이전트가 1개뿐이면 생략).
  5. `snapshot::diff` 및 검사 결과를 **Diff & 적용 카드**로 채팅 타임라인에 게시한다.

- **Track C · 복합 팀 구현 (동적 의장 + `@멘션` 합의 + 영역 분담 + CoW 서브 사본 병렬 실행 & 무충돌 병합)**
  1. **킥오프 합의 (최대 2~3라운드 하드 캡):**
     - 동적 의장이 요청을 분석해 작업 계획과 **파일/모듈 영역 분담안**을 제시한다(예: `claude: src/auth/**`, `local: tests/auth_*.rs`).
     - 팀원들이 `@멘션`으로 이견·리스크를 조율하고 합의가 완료되거나 라운드 캡에 도달하면 구현 단계로 전환한다.
  2. **영역 분담 + CoW 서브 사본 병렬 실행 + 결정론적 병합 (`src/team/lease.rs` — 빌더 검토 반영 결정):**
     - 외부 CLI(`claude`, `codex`, `gemini`)는 디스크 쓰기를 직접 수행한 뒤 비동기로 JSONL 이벤트를 방출하므로, 동일 디렉터리에서 동시 쓰기를 돌리면 OS 레벨 덮어쓰기를 중간 차단할 수 없다.
     - 따라서 병렬 배치 시작 시 세션의 공유 격리 사본(`runs/team-<session>/work`)에서 **워커별 CoW 서브 사본(`runs/team-<session>/work-<agent>`)**을 즉시 복제(`platform::clone_tree`)해 각 에이전트가 실시간 스트리밍으로 병렬 구현하게 한다.
     - 배치 종료 시 워커별 변경 파일 집합을 비교해 `runs/team-<session>/work`로 결정론적 병합한다:
       - 서로 겹치지 않는 파일 변경은 충돌 없이 즉시 `work`에 통합한다.
       - 두 워커가 같은 파일을 동시에 수정한 경우 `TeamFileLease`가 충돌 경고 이벤트를 발행하고, 주 담당자의 변경을 유지한 채 후순위 워커의 해당 파일 작업만 병합된 `work` 위에서 순차 재실행해 **무음 덮어쓰기를 원천 차단**한다.
     - SQLite `file_lease` 테이블에도 세션 변경 경로를 동기화해 기존 `엄격 검증 보드`의 활성 작업과 파일이 겹칠 경우에도 경고를 표시한다.
  3. **자동 검증 · 최대 2회 자동 수정 · 교차 검토 (사용자 확정):**
     - 모든 구현 워커가 끝나면 `snapshot::diff`로 차단 파일·시크릿·빈 변경을 검사한다(`snapshot::diff.blocked` 위반은 항상 적용을 하드 차단).
     - 저장소에 신뢰된 `.verideck.toml` 체크가 있으면 `probe::run_all`을 실행한다. 검사 실패 시 실패 로그를 `handoff::compress_failure_output`으로 압축하고 FNV-1a 핑거프린트 반복 감지를 적용해 **최대 2회 자동 수정**을 시도한다(실패 영역 담당 워커 또는 의장에게 수정 위임).
     - 구현자와 다른 공급자가 최종 Diff를 감사해 `pass`/`warn` 요약을 남긴다.
  4. **원클릭 반영 카드 게시 (실패 시 WIP 저장 허용 — 사용자 확정):**
     - 채팅 타임라인에 변경 파일 목록, 축약 Diff, 검증 결과와 함께 **`[브랜치에 적용·커밋]`** / **`[작업 폴더에 반영]`** / **`[폐기]`** 버튼을 띄운다.
     - 자동 수정 후에도 `.verideck.toml` 검사가 실패한 경우, 카드에 명확한 경고 배지(`검증 실패 · WIP 저장 가능`)를 표시하되 사용자가 원하면 경고 확인 후 WIP 브랜치 커밋을 허용한다(단, `snapshot::diff.blocked` 보안/시크릿 위반은 예외 없이 `409` 차단).

#### C. 원클릭 반영 / 커밋 및 다중 턴 Git 생명주기 (`src/team/apply.rs`, `src/git.rs`)
- **기본 원클릭 동작 (`strategy = "branch"`):** 기존 `flow::approve`와 동일한 훅 안전 Git 플럼빙으로 `verideck/team-<session-short>` 브랜치에 원자적으로 커밋한다(검사 실패 상태의 적용이면 커밋 메시지에 `[WIP]` 접두사 부여). 사용자의 현재 체크아웃 브랜치나 커밋되지 않은 수정사항을 절대 건드리지 않는다.
- **다중 턴 연속 적용 및 `HEAD` 이동 처리 (빌더 검토 반영 결정):**
  - 같은 채팅 세션에서 1차 적용 후 추가 수정 요청 → 2차 적용을 누르면, 새 브랜치를 난립시키지 않고 `verideck/team-<session-short>` 브랜치 위에 **직전 커밋을 부모로 하는 후속 커밋을 누적(stack)**하고 세션의 `base_commit`과 `base` 스냅샷을 새 커밋 트리로 전진시킨다(`Repo::commit_onto` 훅 안전 `update-ref` 추가).
  - 미적용 수정이 남아 있는 상태에서 사용자가 외부에서 저장소 `HEAD`를 이동한 경우, 세션은 원래 `base_commit` 기준으로 작업을 안전하게 유지하되 상단에 비차단 안내 배너(`저장소 HEAD가 변경됨 — 최신 기준 반영은 폐기 또는 새 대화`)를 표시한다.
- **작업 폴더 반영 동작 (`strategy = "working_tree"` — 사용자 확정):**
  1. 단일 원자적 요청 안에서 **먼저 `verideck/team-<session-short>` 백업 브랜치에 커밋을 생성·갱신**한다(언제든 복구 가능한 안전망 확보).
  2. 사용자의 현재 Git 작업 트리가 **완전히 클린(`git status --porcelain` 비어 있음)**한지 확인한다(더티 상태면 덮어쓰지 않고 백업 브랜치 커밋만 보존한 채 `409`와 안내 메시지 반환).
  3. 작업 트리가 클린하면 현재 체크아웃된 브랜치의 `HEAD`는 **절대 이동시키지 않고**, 훅 안전 `git apply`로 변경사항을 **커밋 전 상태(unstaged diff)**로만 작업 폴더에 적용해 사용자가 IDE에서 검토 후 직접 커밋할 수 있게 한다(패치 충돌 시 작업 트리를 원복하고 백업 브랜치에서 수동 병합하도록 안내).

#### D. 공급자 헬스 게이트 & 실시간 개입 (Live Steer)
- **헬스 게이트:** 세션 시작 시 각 공급자의 가용성(`enabled`, 저장소 등급 허용 여부, 바이너리/서버/인증 상태)을 확인하고 30초간 캐시한다. 실행 중 `AuthExpired` / `QuotaExceeded` / `RateLimited`가 발생하면 즉시 해당 공급자를 세션 내 `degraded/excluded`로 표시하고, 남은 가용 팀원에게 작업을 자연스럽게 넘긴다(의장이 빠지면 다음 우선순위 에이전트로 의장 자동 승계).
- **실시간 개입 & 중단:**
  - 팀 턴이 진행 중인 상태에서 사용자가 채팅창에 추가 메시지를 보내면 즉시 팀 타임라인에 `[사용자 개입]`으로 기록되고, 다음 턴(또는 진행 중인 턴의 steer 큐)에 최우선 컨텍스트로 주입된다.
  - `중단(Stop)` 클릭 시 세션별 `AtomicBool` 취소 플래그를 세워 진행 중인 모든 자식 에이전트 프로세스 그룹을 즉시 정리하고(기존 `Group`/`Family` 재사용), 현재까지의 대화와 사본 상태를 보존한다.

---

### 5.3 인메모리 브로드캐스터 & SQLite 스키마 v4 (`src/team/hub.rs`, `src/store.rs`)

#### 인메모리 브로드캐스터 (`TeamHub`)
- `Board` 구조체가 `Arc<TeamHub>`를 소유한다.
- 각 활성 SSE 구독자는 `mpsc::SyncSender<String>`(버퍼 256개)을 등록한다. 구독자 버퍼가 가득 차면 느린 클라이언트의 구형 델타만 드롭하고 전체 세션/에이전트를 블로킹하지 않는다.
- 각 에이전트 창별로 최근 상태·역할 관점(`role_lens`)·누적 사용량(`tokens`, `elapsed_ms`)·최근 스트림 텍스트(최대 32 KiB 링 버퍼)·최근 파일 활동(최대 30건)과 세션의 공유 `plan.md`를 메모리에 유지해, 브라우저가 새로고침하거나 중간에 접속해도 즉시 현재 진행 중인 창 상태와 합의 보드를 복원(`snapshot` 이벤트)한다.

#### SQLite 무손실 마이그레이션 (`VERSION = 3 -> 4`)
토큰 델타는 SQLite에 쓰지 않고, **확정된 세션·메시지·턴 요약만 저장**해 동시 스트리밍 중 SQLite 락 경합을 원천 차단한다.

```sql
CREATE TABLE IF NOT EXISTS team_session(
  id TEXT PRIMARY KEY,
  repo TEXT NOT NULL,
  class TEXT NOT NULL,
  base_commit TEXT NOT NULL,
  mode TEXT NOT NULL,
  status TEXT NOT NULL,
  moderator TEXT,
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  meta TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS team_message(
  id INTEGER PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES team_session(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  sender TEXT NOT NULL,
  target TEXT,
  kind TEXT NOT NULL,
  body TEXT NOT NULL,
  created INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS team_message_session ON team_message(session_id, seq);

CREATE TABLE IF NOT EXISTS team_pane_state(
  session_id TEXT NOT NULL REFERENCES team_session(id) ON DELETE CASCADE,
  agent TEXT NOT NULL,
  status TEXT NOT NULL,
  updated INTEGER NOT NULL,
  summary TEXT NOT NULL,
  PRIMARY KEY (session_id, agent)
) STRICT;
```

---

### 5.4 HTTP & SSE API (`src/board.rs`)

기존 `/api/state`, `/api/events/stream`, `/api/run`, `/api/tasks/:id/*`는 100% 하위 호환을 유지하며, 아래 팀 전용 API를 추가한다.

| 메서드 및 경로 | 용도 | 비고 |
|---|---|---|
| `GET /api/team/sessions?repo=...` | 최근 팀 세션 목록 및 공급자 준비 상태 조회 | |
| `POST /api/team/sessions` | 새 팀 세션 생성 (`{ repo, agents? }`) | 저장소 등록·등급 검증 |
| `GET /api/team/session/:id` | 세션 상세(메시지 타임라인, 에이전트 창 스냅샷, 공유 `plan.md`, 현재 Diff/검증 카드) | 새로고침 복원용 |
| `POST /api/team/session/:id/send` | 프롬프트·질문·요청·실시간 개입·파일별 수정 피드백 전송 (`{ text, mode, agents?, focus_path? }`) | 시크릿 포함 시 `400` 거부 |
| `POST /api/team/session/:id/stop` | 현재 실행 중인 팀 턴 즉시 중단 | 자식 프로세스 그룹 정리 |
| `POST /api/team/session/:id/apply` | 격리 사본 변경사항 원클릭 반영 (`{ strategy: "branch" \| "working_tree", allow_wip?: bool }`) | `branch`: 전용 브랜치 커밋(다중 턴 누적), `working_tree`: 백업 브랜치 커밋 + 클린 트리 unstaged diff 적용; 보안 차단은 항상 `409` |
| `POST /api/team/session/:id/discard` | 격리 사본을 `base`로 초기화하고 대기 Diff 폐기 | 확인 모달 후 호출 |
| `GET /api/team/stream?session=<id>` | 저지연 실시간 SSE 스트림 | 이벤트: `snapshot`, `pane_delta`, `pane_tool`, `pane_usage`, `pane_status`, `plan_update`, `message`, `diff_card`, `session_status`, 15초 keepalive |

> **SSE 연결 풀:** 팀 스트림과 보드 스트림을 합쳐 안전한 동시 연결 상한(예: `MAX_SSE = 16`)을 두고, 세션 전환 시 클라이언트가 기존 `EventSource`를 닫고 새 스트림을 열도록 관리한다.

---

### 5.5 브라우저 UI 설계 (`src/board/{index.html,style.css,app.js}`)

1. **상단 탭 네비게이션:**
   - 브랜드 옆에 **`팀 워크스페이스` (기본 활성)** | **`엄격 검증 보드`** 2개 탭을 배치한다.
   - 기존 저장소 등록·공급자 설정·환경 점검·테마·로그아웃 버튼은 상단 헤더에서 공통으로 유지한다.
2. **팀 워크스페이스 레이아웃 (데스크톱 2분할 / 좁은 화면 세로 스택):**
   - **상단 컨트롤 바:** 저장소 선택 드롭다운, 팀원 상태/참여 토글 칩(`● Claude`, `● Local`, `○ Gemini · 로그인 필요`, `○ Codex · 미설치`), 세션 선택/`+ 새 대화`, 실행 중 `중단` 버튼.
   - **좌측 메인 — 라이브 에이전트 창 그리드 (1~4창 적응형 2x2):**
     - 활성·참여 에이전트 창이 나란히 표시되며, 각 창 헤더에 **공급자 색상 배지 + 역할 관점(`의장·설계`/`구현`/`보안·테스트`/`성능·검토`) + 라이브 상태(`생각 중`/`파일 읽는 중`/`코드 수정 중`/`대기`) + 누적 토큰·경과 시간**을 실시간 표시한다.
     - 본문 상단에 **현재 읽고/수정 중인 파일 칩 목록**, 접기/펼치기 가능한 **사고 과정(Thinking)** 영역, 실시간으로 흐르는 **토큰 스트림** 출력(자동 스크롤 + 사용자가 위로 스크롤하면 자동 스크롤 일시 정지).
   - **우측 — 공유 팀 대화방 (Team Timeline) & 접이식 `plan.md` 합의 보드:**
     - 상단에 접이식 **공유 합의 보드(`plan.md`)** 패널을 두어 현재 확정된 설계·파일 영역 분담·미결 쟁점을 한눈에 확인한다.
     - 사용자 메시지와 에이전트 간 `@멘션` 대화가 말풍선/카드로 누적된다.
     - 코드 수정이 완료되면 타임라인에 **변경 파일 목록·Diff 미리보기·검증 결과 카드**와 **`[브랜치에 적용·커밋]`** / **`[작업 폴더에 반영]`** / **`[폐기]`** 액션 버튼이 즉시 노출되며, 각 변경 파일 행마다 **`[이 파일만 수정]`** 빠른 피드백 버튼을 두어 클릭 시 해당 파일(`focus_path`)과 담당자 `@멘션`이 채워진 수정 지시를 바로 보낼 수 있다.
   - **하단 고정 입력 바:**
     - 모드 칩(`자동` / `즉답` / `팀 토론` / `팀 구현`), `@claude @local @gemini @codex` 빠른 멘션 삽입 버튼, 멀티라인 입력창(`Enter` 전송, `Shift+Enter` 줄바꿈).
3. **접근성·보안 준수:**
   - 모든 렌더링은 `document.createElement` + `textContent`만 사용(zero `innerHTML`).
   - 기존 라이트/다크/고대비(`prefers-contrast`, `forced-colors`) CSS 토큰 체계를 그대로 확장한다.

---

## 6. 구현자(Builder)에게 위임되는 세부 결정

아래 사항은 전체 제품 동작과 계약을 바꾸지 않으므로 구현 계획 수립 및 구현 단계에서 합리적으로 결정한다.
- 의장 프롬프트의 정확한 JSON/마크다운 마커 포맷 및 `@멘션` 파싱 정규식 세부 규칙.
- 각 에이전트 창 링 버퍼의 정확한 바이트/라인 상한과 DOM 노드 재사용 전략.
- CSS 그리드 브레이크포인트 픽셀 수치 및 Diff 접기/펼치기 최대 표시 줄 수.
- 단위·통합 테스트용 `FakeBackend` 스트리밍 픽스처 세부 구조 및 `tests/team.rs` 테스트 케이스 분할.
- 기존 `verideck tui`에 팀 세션 요약을 읽기 전용으로 연동할지 여부(1차 릴리스는 브라우저 보드 메인 + 기존 TUI 호환 유지가 필수 범위).
