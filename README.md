# VeriDeck

[English](README.en.md) · [아키텍처](docs/architecture.md) · [보안 모델](docs/security-model.md) · [명세·설정 레퍼런스](docs/spec-reference.md) · [로드맵](docs/roadmap.md)

에이전트의 "완료"를 믿지 말고 확인하는 보드입니다. 코딩 에이전트가 만든 결과를 격리된 곳에서 실제로 실행해 보고, 확인한 것만 승인받아 커밋합니다.

**macOS · Linux · Windows 11 지원.** 작업 입력부터 승인까지 브라우저 보드나 명령줄에서 할 수 있습니다.

![VeriDeck 보드 화면 미리보기](docs/assets/board-preview.svg)

## 작업 하나가 지나가는 길

1. 마지막 커밋에서 기밀 파일과 이력을 뺀 **사본**을 만듭니다.
2. 완료 조건을 구현 전에 한 번 검사합니다. 이때 이미 통과하는 조건은 따로 표시합니다.
3. 에이전트가 사본 안의 파일만 고칩니다. 명령은 실행할 수 없습니다.
4. 변경을 깨끗한 사본에 적용하고 운영체제 커널 격리(`Seatbelt` · `Landlock+Seccomp` · `Job Object`)로 **검사**합니다. 실패하면 결과를 돌려주고 다시 맡깁니다(기본 2회).
5. 사용자가 변경 내용과 검사 기록을 보고 승인하면 `verideck/<작업>` 브랜치에 커밋합니다. 열어 둔 폴더와 스테이징 상태는 바뀌지 않습니다.

## 사전 준비

- **운영체제:**
  - **macOS:** Seatbelt (`sandbox-exec`), Xcode Command Line Tools (`git` ≥ 2.38, `/usr/bin/curl`, `/usr/sbin/lsof`, `/usr/bin/python3`)
  - **Linux:** 커널 Landlock LSM(ABI v1~v4, 네트워크 격리는 Linux 6.7+ ABI v4) + Seccomp-BPF + `PR_SET_CHILD_SUBREAPER` (`git` ≥ 2.38, `curl`)
  - **Windows 11:** Win32 Job Object + Restricted Token(`SandboxOwnership::AdapterDelegated`로 중첩 충돌 방지, `git` ≥ 2.38, `System32\curl.exe`)
- **Rust 툴체인:** Rust `1.89` 이상 (edition 2024)
- **코딩 에이전트(실제 작업 시):** 공식 `claude` CLI, `codex` CLI(Rust 공식 바이너리), `gemini` CLI 또는 로컬 OpenAI 호환 서버(LM Studio `127.0.0.1:1234/v1` · Ollama `127.0.0.1:11434/v1` · llama.cpp/vLLM/기타 `:8080/v1`, `:8080/inference/v1`, `:8000/v1`, `:5000/v1`, 기밀 저장소 지원). `fake:<파일>` 가짜 에이전트나 `cargo test` 실행에는 로그인과 구독이 필요하지 않습니다.

## 사용하기

```bash
cargo install --path .
verideck doctor [--providers all] [--json]
verideck                          # 브라우저에서 보드 열기 (verideck board --no-open)
verideck tui [--once]             # 선택형 터미널 TUI 열기 (--features tui 빌드 시)
verideck init ~/code/my-app --class private --allow claude [--allow codex] [--allow gemini] [--install npm|pip|none] [--tools ~/.nvm/versions/node/v22.11.0] [--secret-glob 'internal/**']
verideck enable claude|codex|gemini --accept   # 안내를 읽은 뒤 클라우드 공급자 켜기
verideck enable local --accept [--endpoint http://127.0.0.1:1234/v1] [--model <이름>]  # 로컬 모델 켜기
verideck validate examples/login.toml [--repo ~/code/my-app]   # 실행 전 명세·명령 점검
verideck draft ~/code/my-app "로그인할 때 비밀번호가 틀려도 들어가져" [--agent claude|local|codex|gemini] [--preset claude-local|claude-gpt|claude-gemini|gpt-local|all-4|airgap-local] [--agents claude,codex] [--model claude-sonnet-4-6] --out login.toml
verideck draft ~/code/my-app --from request.txt --agent claude|local|codex|gemini > login.toml
verideck run ~/code/my-app login.toml [--agent claude|local|codex|gemini] [--preset claude-local|claude-gpt|claude-gemini|gpt-local|all-4|airgap-local] [--agents claude,codex] [--reviewer codex|none] [--model claude-sonnet-4-6] [--max-rework 2]
verideck show <작업|접두사|@last> [--json]
verideck approve <작업|접두사|@last>
verideck list [--repo <저장소>] [--status <상태>]   # 작업 목록과 상태 필터
verideck resume <작업|접두사|@last> [--model claude-haiku-4-5] # 중단된 작업 이어서 하기
verideck stop <작업|접두사|@last>              # 실행 중인 작업 멈추기
verideck steer <작업|접두사|@last> --instruction "예외 처리 보강" # 실행 중/중단 작업에 실시간 추가 지시 주입
verideck swap <작업|접두사|@last> --agent local --reason "할당량 소진" # 보안 게이트·Handoff 저장 후 원자적 담당 교체
verideck reject <작업|접두사|@last> --reason "범위가 너무 넓음"   # 커밋하지 않고 닫기
verideck purge <작업|접두사|@last>             # 끝난 작업의 기록과 사본 지우기 (커밋과 브랜치는 남음)
verideck purge --older-than 30 [--dry-run] [--yes]   # 끝난 지 30일이 넘은 작업을 모두 지우기
verideck forget ~/code/my-app     # 등록만 지우기 (저장소와 작업 기록은 그대로)
verideck trust ~/code/my-app [--accept <지문>|--revoke]  # 저장소 설정 파일의 검사 명령 확인·신뢰·철회
```

명세 파일의 형식은 [examples/login.toml](examples/login.toml)을 보세요. 검사 방법은 `cmd`(명령 실행), `http`(서버에 요청), `check`(신뢰한 `.verideck.toml`의 `[check]` 단계 실행), `manual`(직접 확인) 네 가지입니다. `http` 검사의 서버는 환경변수 `PORT`의 포트에서 `127.0.0.1`로 열어야 합니다.

## 다중 공급자 교차 감사 · 자동 폴백 · 프로젝트 메모리

- **동적 좌석 배정(`roster.rs`):** `--preset`(`claude-local`, `claude-gpt`, `claude-gemini`, `gpt-local`, `all-4`, `airgap-local`) 또는 `--agents`로 후보 공급자를 고르면 저장소 등급(`secret`/`private`/`open`)과 허용 목록에 맞춰 초안(Drafter)·구현(Coder)·검토(Reviewer) 좌석을 자동 배정합니다.
- **교차 감사(`Reviewer ≠ Coder`):** 허용된 공급자가 2개 이상이면 구현자와 다른 공급자를 감사자로 자동 배정해(예: `--reviewer none`으로 비활성화 가능) 프로브 통과 뒤 변경 diff와 검사 증거를 읽기 전용으로 교차 검토하고, 결과를 `show`·보드의 **검사** / **알림·명세** 탭에 표시합니다. **`secret` 저장소에서는 어떤 폴백·교차 감사 경로에서도 클라우드 공급자를 절대 사용하지 않습니다.**
- **자동 폴백 · FNV-1a 승격 · 4블록 Handoff(`handoff.rs`):** 할당량 소진(`quota`)·타임아웃·일시 장애가 나면 다음 허용 공급자로 자동 전환하고, 같은 오류 지문(64-bit FNV-1a)이 2회 반복되면 대체 공급자로 승격하며 3회 연속이면 토큰 낭비를 막기 위해 조기 중단합니다. 실패 로그는 최대 4 KiB로 압축해 `runs/<작업>/handoff.md`(목표/제약 · 수정/잔여 대상 · 통과/실패 검증 · 실패 이력)에 저장한 뒤 다음 시도 프롬프트에 주입합니다.
- **로컬 프로젝트 교훈 메모리(`memory.rs`) · 출력 압축(`filter.rs`) · 파일 리스(`store.rs`):** 명령어 인자를 재작성하지 않고 캡처된 CLI 출력만 압축하는 `filter.rs`(내장 5종 + 신뢰된 `.verideck.toml` `[check.filters.<name>]`, `expect.output_contains`는 압축 전 원문 판정)와 반려(`reject`)·교차 감사 경고·사후 수정 이력(`outcome.rs`)·Team 실행 교훈을 로컬 SQLite FTS5(`verideck.db`, 스키마 `user_version = 6`, `ImmediateTx` / `store.immediate_tx()`)에 색인합니다. 비비밀 저장소의 4 KiB 초과 실패 로그는 `output_chunk` / `output_chunk_fts`에 청크 색인되어 재작업에 활용되며(`secret` 저장소 0행 격리), `verideck purge` 시 연쇄 삭제됩니다. 또한 동시 실행 작업의 변경 파일은 `file_lease` 테이블로 추적해 겹침(`병합 충돌 주의`)을 알립니다.
- **실시간 제어 · 구조화 Diff · 하드웨어 프로파일:** 브라우저 보드는 **팀 워크스페이스**(기본 화면)와 **엄격 검증 보드** 2개 탭을 제공하며, `SSE(/api/events/stream · /api/team/stream)`, 전역 `[CLD·GPT·GEM·LOC]` HUD, `steer`/`swap`, 구조화 Hunk Diff(`[통합]` / `[나란히]` Side-by-Side 뷰어) 및 라인 범위 인라인 코멘트 재작업을 지원합니다. 로컬 에이전트는 `outline` 심볼 탐색(512 KiB 상한, 마스킹 선행)과 세션 내 SHA-256 `ReadCache`를 제공하며, `verideck doctor [--json]`은 3-OS 무-WMI 하드웨어 프로브(`"hardware"`)와 로컬 모델/양자화/컨텍스트 권장 등급 및 확장 로컬 포트(250ms TCP 프리체크, `/health`·`/props` 폴백) 상태를 보고합니다. macOS APFS `clonefile`·Linux `FICLONE` CoW 복제와 선택형 순수 Rust TUI(`cargo build --features tui`)도 지원합니다.

## 저장소 등록

작업을 맡기기 전에 저장소를 한 번 등록합니다. 보드의 **저장소** 단추나 `verideck init`으로 합니다. 미리 골라 둔 값은 없습니다.

- **등급:** 비공개(허용한 계정에만 보냄), 공개(이미 공개된 코드), 기밀(로컬 모델 `local`만 사용, 클라우드 전송 차단) 중에서 고릅니다.
- **Claude에 보낼지:** 비공개 저장소에서는 꼭 고릅니다. 기밀 저장소는 클라우드로 보낼 수 없습니다.
- **작업 사본에서 빠질 파일:** 등록할 때 저장소를 살펴 기밀 파일(`.env` 등)과 안에 키처럼 보이는 값이 있는 파일을 보여 줍니다. 이 파일들은 에이전트와 검사에 보이지 않습니다. 키가 보인 파일이 있으면 빼고 진행할지, 저장소를 기밀로 다룰지 고르게 합니다.
- **승인한 뒤:** 지금은 "커밋만 하기"만 있습니다. 작업별 브랜치(`verideck/<작업>`)에만 커밋하고 내 폴더와 지금 브랜치는 건드리지 않습니다.
- 설정은 이 PC에만 저장합니다. 저장소 안의 파일로는 바꿀 수 없습니다. 등록을 지워도 저장소 폴더와 작업 기록은 그대로 남고, 실행 중인 작업이 있으면 지우지 않습니다.

## 저장소 설정 파일 (`.verideck.toml`)

저장소에 검사 명령을 적어 두면 명세에서 이름으로 부를 수 있습니다. 이 파일은 저장소와 함께 다른 사람에게서 올 수 있으므로 **제한을 더하는 값만 따릅니다.**

```toml
repo_class = "private"   # private | secret. 이 PC의 등급보다 엄격할 때만 따름. "open"은 무시

[check]
test = "npm test"        # 셸 없이 실행. 셸 문법이 필요하면 ["sh", "-c", "..."]처럼 배열로
build = ["npm", "run", "build"]
install = ["npm"]        # 설치 제안일 뿐. 실제 설치는 등록할 때 고른 것만
```

- **검사 명령은 신뢰한 뒤에만 씁니다.** 보드의 저장소 화면이나 `verideck trust`에서 `[check]` 내용을 보고 신뢰합니다. 내용이 한 글자라도 바뀌면 다시 확인합니다(주석이나 줄 바꿈만 바뀐 것은 그대로).
- 명세에서는 `probe = { kind = "check", step = "test" }`처럼 씁니다. 신뢰하지 않았거나 내용이 바뀌었으면 작업을 시작하지 않고 이유를 알려 줍니다.
- 언제나 **원본 저장소의 커밋에 있는 파일**을 씁니다. 에이전트가 작업 사본에서 이 파일을 고쳐도 검사는 바뀌지 않습니다.
- 인터넷 허용, 자동 올리기, 클라우드 전송 허용처럼 권한을 넓히는 값은 무시하고 화면에 알려 줍니다. 아직 지원하지 않는 항목(`run`, `test_env` 등)도 무시합니다.

**시험용 서비스(DB 등):** 검사에 DB 같은 서버가 필요하면 `[[check.services]]`에 적습니다.

```toml
[[check.services]]
name = "db"                                   # 검사에는 DB_PORT 환경변수로 포트를 알림
start = ["postgres", "-D", "{tmp}/db", "-p", "{port}"]   # {port}, {tmp}는 띄울 때 바뀜
timeout_s = 30                                # 포트가 응답할 때까지 기다리는 시간(기본 30, 최대 300)
```

- `[check]`의 일부이므로 신뢰한 뒤에만 띄웁니다. 적혀 있는데 신뢰하지 않았으면 작업을 시작하지 않습니다.
- **검사마다 새로** 빈 포트와 빈 임시 폴더로 띄우고, 검사가 끝나면 서비스가 띄운 프로그램까지 모두 종료합니다. 앞 검사가 DB에 남긴 것이 다음 검사에 영향을 주지 않습니다. 평소 쓰는 DB에는 연결하지 않습니다.
- 서비스는 따로 격리되어 작업 사본, 홈 폴더, 원본 저장소를 읽지 못하고, 자기 포트만 열 수 있습니다. 검사는 그 포트에만 접속할 수 있습니다.
- 띄우지 못하면 그 조건을 **직접 확인 필요**로 표시하고 서비스의 출력을 남깁니다. 에이전트에게 고치라고 돌려보내지 않습니다.
- 준비 확인은 지금 포트 응답(`tcp`)만 됩니다. 서비스는 `127.0.0.1`(또는 `localhost`)의 배정한 포트에서만 열 수 있습니다. 예를 들어 Redis는 `--bind 127.0.0.1`이 필요합니다.
- 처음에 데이터 폴더를 만들어야 하는 서비스는 `["sh", "-c", "initdb -D \"{tmp}/db\" && exec postgres -D \"{tmp}/db\" -p {port}"]`처럼 적고, 셸 안의 `{tmp}`는 따옴표로 감쌉니다.
- **알려진 한계:** macOS `sandbox-exec`·Linux Seccomp 격리는 System V 공유 메모리를 막습니다. PostgreSQL을 `[[check.services]]`로 띄울 때는 `postgres -c shared_memory_type=mmap -c unix_socket_directories={tmp}` 옵션을 사용하세요.
- 읽을 수 없는 파일(형식 오류 등)이 있으면 제한을 놓치지 않도록 고칠 때까지 작업하지 않습니다.

## 명세 초안 만들기

명세를 처음부터 쓰지 않아도 됩니다. 하고 싶은 일을 평소 말로 적으면 팀리드(고른 담당)가 저장소를 **읽기만** 하고 완료 조건과 검사 방법을 만듭니다.

- 팀리드는 기밀 파일을 뺀 사본만 읽으며(`claude`의 `--restricted`가 사본 밖, `..`, 밖을 가리키는 링크를 막습니다) 파일을 고치거나 명령을 실행할 수 없습니다. `claude`를 고르면 구독 한도를 씁니다.
- 명령줄에서 `--out` 없이 실행하면 명세만 표준 출력으로 내보내므로 `> spec.toml`로 받을 수 있습니다.
- 초안이 형식에 맞지 않거나, 이 PC에 없는 명령을 검사에 쓰면 문제를 알려 주고 한 번 다시 만듭니다. 두 번 모두 실패하면 직접 적어 달라고 안내합니다.
- 초안에는 처음 적은 글(`original`)이 그대로 들어가고, 구현 담당에게도 함께 전합니다. 팀리드가 짐작한 것(`assumptions`)과 하지 않을 것(`out_of_scope`)도 전합니다.
- 팀리드가 꼭 물어야 할 것은 `questions`에 남깁니다(최대 2개). **질문이 남은 명세로는 시작하지 않습니다.** 답을 `goal`이나 `constraints`에 적고 `questions`를 지우세요.
- 초안은 실행 전에 확인하고 고치라고 만든 것입니다. 검사가 원하는 것을 정말 확인하는지 읽어 보세요.

## 브라우저 보드 (팀 워크스페이스 · 엄격 검증 보드)

`verideck`(또는 `verideck board`)를 실행하면 기본 브라우저에서 보드가 열립니다. 인터넷 연결이나 계정은 필요 없습니다.

- **팀 워크스페이스(기본 탭):** 복잡한 명세 작성 없이 프롬프트 한 줄로 질문·토론·수정을 시작합니다. 저장소와 참여 공급자(`Claude` · `Local` · `Gemini` · `Codex`) 상태 칩을 고르면 1~4창 적응형 라이브 패널에 사고 과정(Thinking)·도구 활동 파일 칩·토큰 스트림·누적 토큰/경과 시간이 `SSE(/api/team/stream)`로 실시간 표시됩니다.
  - 우측의 접이식 **공유 합의 보드(`plan.md`)**와 **팀 대화 타임라인**에서 동적 의장 및 `@멘션` 협업을 확인하고, 실행 중에도 `[사용자 개입]` 메시지를 보내거나 **중단**할 수 있습니다.
  - 코드 변경이 끝나면 **Diff 요약·검증 카드**가 나타나며 파일별 `[이 파일만 수정]`(`focus_path` + 담당자 `@멘션` 자동 채움), **`[브랜치에 적용·커밋]`**(`verideck/team-<short>` 누적 커밋), **`[작업 폴더에 반영]`**(백업 브랜치 커밋 + 클린 트리 unstaged diff), **`[폐기]`** 확인 모달을 제공합니다. 검증 실패 시에는 확인 후 `[WIP]` 커밋을 선택할 수 있으며, 보안/차단 위반은 항상 거부됩니다.
  - 하단 입력 바는 모드 칩(`자동` · `즉답` · `팀 토론` · `팀 구현`)과 `@claude @local @gemini @codex` 빠른 삽입 버튼을 제공하며, `Enter`(또는 `Cmd/Ctrl+Enter`)로 전송하고 `Shift+Enter`로 줄바꿈합니다(한국어 IME 조합 안전).
- **엄격 검증 보드(두 번째 탭):** 작업은 실행 중 · 중단됨 · 승인 대기 · 종료됨으로 나뉘어 보입니다. 상태는 SSE 및 1초 폴링으로 갱신되므로 명령줄에서 한 일도 바로 보입니다.
- **+ 새 작업**에서 저장소, 담당, 명세를 넣고 시작합니다. **하고 싶은 일**을 적고 **초안 만들기**를 누르면 명세 칸이 채워지고, 아래에 무엇을 어떻게 확인하는지 쉬운 문장으로 보여 줍니다. 명세를 고칠 때마다 이 설명도 바뀝니다. 만드는 중인 초안은 보드 위쪽에 보이며 멈출 수 있고, 창을 닫아도 다 만들어지면 그 자리에서 다시 열 수 있습니다(한 시간 동안 보관). 카드를 누르면 **검사**, **변경분**, **진행 기록**, **알림·명세** 탭을 볼 수 있고, 멈춤 · 이어서 하기 · 승인 · 반려를 할 수 있습니다. 반려할 때는 이유를 적어야 하며 기록에 남습니다.
- 보드에서 시작한 작업은 명령줄과 같은 명령으로 따로 실행됩니다. 보드를 닫아도(Ctrl-C) 작업은 계속되고, 다시 열면 그대로 보입니다.
- 작업은 동시에 3개까지 실행합니다.

**보안:** 보드는 이 PC(`127.0.0.1`)에서만 열립니다. 터미널에 나오는 주소는 한 번만 쓸 수 있고, 처음 연 브라우저에만 접속 쿠키가 생깁니다. 다른 브라우저에서 열려면 `verideck board`를 다시 실행해 새 주소를 받으세요. 다른 웹사이트가 보낸 요청은 거부하고, 에이전트가 쓴 글은 글자로만 보여 주며 코드로 실행하지 않습니다.

## 중단된 작업 이어서 하기

Ctrl-C로 멈췄거나, 구독 한도가 다 됐거나, VeriDeck이나 PC가 갑자기 꺼진 작업은 `중단됨`으로 표시되고 `verideck resume <작업>`으로 이어서 할 수 있습니다. 저절로 다시 시작하지는 않습니다.

- 구현이 끝난 뒤 멈췄으면 **에이전트를 다시 부르지 않고 검사부터** 합니다.
- 구현 중에 멈췄으면 마지막으로 끝난 차례의 결과에서 그 차례를 **새로** 맡깁니다. 이때 구독 한도를 다시 씁니다. 만들다 만 파일은 섞지 않고 작업 폴더에 따로 보관하며, 위치를 알림으로 보여 줍니다.
- 저장소 등록, 로그인, 격리 상태, 기밀 파일 규칙은 다시 확인합니다. 원본 저장소에 새 커밋이 생겨도 처음 시작한 커밋을 기준으로 합니다.
- VeriDeck이 강제로 종료되면 별도의 감시 프로세스가 실행 중이던 `claude`와 검사 프로그램을 끝냅니다. 감시 프로세스까지 함께 강제로 종료되면 `claude`가 남아 한도를 쓸 수 있습니다. 이때는 `verideck list`나 `resume`을 실행하면 정리합니다.

설정은 `~/.config/verideck/projects.toml`·`team.toml`에, 작업 기록은 `~/.local/share/verideck/data/verideck.db`(SQLite)에, 사본과 로그는 `~/.local/share/verideck/runs`에 둡니다(`VERIDECK_HOME` 환경변수로 기본 루트를 바꿀 수 있습니다). 저장소별로 기본 기밀 규칙 외에 추가로 제외할 파일 패턴이 필요하면 `projects.toml`의 해당 저장소 항목에 `secret_globs = ["..."]`를 적을 수 있습니다. 에이전트가 주고받은 내용은 30일이 지나면 새 작업을 시작할 때 지웁니다. `verideck show <작업> --json`으로 기록 전체를 볼 수 있습니다.

- 기밀 저장소의 작업은 에이전트 실행 기록(이벤트)의 내용을 저장하지 않고 종류, 시각, 크기만 남깁니다. 요청과 검사 결과는 이어서 하기와 승인에 필요해 남깁니다.
- `verideck purge`나 보드의 **기록 지우기**로 끝난 작업(완료, 반려, 실패, 차단)의 기록, 사본, 보드의 실행 기록을 지웁니다. 지운 자리는 0으로 덮고 SQLite의 일지 파일도 비웁니다. 다른 창이 기록을 읽는 중이면 일지 파일은 그 창이 닫힐 때 비워지며, 그렇다고 알려 줍니다. 저장소에 만든 커밋과 `verideck/<작업>` 브랜치는 남습니다.
- 지운 파일은 디스크에서 덮어쓰지 않습니다. 디스크 자체를 보호하려면 FileVault 같은 디스크 암호화를 켜 두세요. 패키지 설치 결과(`deps`)는 여러 작업이 함께 쓰므로 지우지 않습니다.
- 승인을 기다리거나 중단된 작업은 지우지 않습니다. 먼저 승인하거나 반려하세요.

## 승인한 뒤 고친 내용 기록

승인한 결과가 기본 브랜치(`main`, `master`, `trunk`, `develop`, `init.defaultBranch`, `origin`의 기본 브랜치)에 합쳐지면, 제출한 모습과 실제로 들어간 모습을 비교해 기록합니다. 다음 작업의 품질을 높이는 근거로 쓰려는 것이며, 원본 저장소는 읽기만 합니다.

- `verideck show <작업>`과 보드의 작업 상세 **알림·명세** 탭에서 볼 수 있습니다. `verideck list`, `show`, 보드(30초마다)가 살펴봅니다.
- 합친 커밋은 git이 저절로 합쳤을 모습과 비교합니다. 그래서 같은 때에 다른 사람이 바꾼 내용은 빠지고, 검토용 브랜치에서 고친 것과 합치며 고친 것만 남습니다. 충돌이 있었으면 충돌을 푼 줄도 고친 줄로 셉니다.
- 이어 붙여(fast-forward) 합쳤으면 검토용 브랜치의 끝과 비교합니다.
- 바뀐 파일, 줄 수, 고친 비율을 남깁니다. 고친 내용(20KB까지)도 남기지만, 기밀 저장소이면 남기지 않고, 기밀 파일이나 어느 쪽에든 키가 보이는 파일은 이름만 남깁니다.
- 검토용 브랜치에서 갈라 만든 작업용 브랜치는 반영으로 보지 않습니다. squash나 rebase로 합친 결과, 승인한 지 180일이 지난 결과는 알아보지 못합니다.

## 패키지 설치

검사에 패키지가 필요하면 등록할 때 켭니다. 하위 폴더는 `npm:web`, `pip:api`처럼 적고, 끄려면 `none`을 씁니다.

```bash
verideck init ~/code/my-app --class private --install npm
verideck init ~/code/my-app --class private --install npm:web --install pip:api
```

- **npm**은 커밋된 잠금 파일(npm 7 이상의 `package-lock.json`)대로 설치합니다. **pip**은 `requirements.txt`를 읽어 `.venv`에 설치합니다. 파이썬 버전은 `.python-version`을 따르고, 없으면 `python3`를 씁니다.
- 설치하는 동안에만 공식 저장소(`registry.npmjs.org`, `pypi.org`, `files.pythonhosted.org`)에 접속합니다. 이때 소스 코드는 두지 않습니다.
- 패키지의 설치 스크립트는 실행하지 않습니다. pip은 미리 만들어진 패키지(wheel)만 받습니다. 그래서 설치할 때 컴파일하거나 파일을 더 내려받는 패키지는 동작하지 않을 수 있습니다.
- 에이전트가 패키지 목록이나 설치할 때 실행되는 스크립트(`postinstall`, `prepare` 등)를 바꾸면 작업을 **차단**합니다. 새 라이브러리가 필요하면 직접 설치해 커밋한 뒤 다시 실행하세요.
- 안전한 쪽으로 막기 때문에 `requirements.txt`는 주석만 바꿔도 차단합니다. 새 작업 공간(workspace)을 추가하거나, 다른 패키지가 의존하는 작업 공간의 버전을 올리는 변경도 차단합니다. 에이전트가 작업 공간에 새로 추가한 명령(`bin`)은 검사에서 쓸 수 없습니다.
- 설치 결과는 `~/.local/share/verideck/deps`에 두고 다시 씁니다. 30일 동안 쓰지 않으면 지웁니다. 폴더를 직접 지워도 됩니다.

지원하지 않는 것: 위쪽 폴더의 작업 공간에 속한 폴더만 따로 설치하기(위쪽 폴더를 등록하세요), pnpm, yarn, Poetry, uv, 비공개 저장소, Git 주소나 파일 주소로 받는 패키지, 프록시를 거쳐야 하는 회사 네트워크. `.npmrc`에서는 `legacy-peer-deps`, `strict-peer-deps`, `install-strategy`만 적용합니다.

## 홈 폴더에 설치한 도구

nvm이나 pyenv 등으로 설치한 도구는 폴더를 알려 주면 검사에서 읽을 수 있습니다. 쓸 버전의 폴더를 고르세요. 폴더 안의 `bin`에서 명령을 찾고, 형식을 아는 인증 파일은 막습니다.

```bash
verideck init ~/code/my-app --class private --tools ~/.nvm/versions/node/v22.11.0
```

## 구독과 로그인

- 설치된 공식 `claude`를 그대로 실행합니다. 로그인 정보를 읽거나 저장하지 않습니다.
- **타사 구독 로그인 실행 유의:** 다른 프로그램이 구독 로그인으로 `claude`를 실행해도 되는지는 Anthropic 약관에 명확히 나와 있지 않습니다. 사용 전 [Anthropic Legal & Compliance](https://code.claude.com/docs/en/legal-and-compliance)에서 약관을 직접 확인하고 판단하세요(`verideck enable claude --accept` 필요).
- Claude 설정 파일에 API 키나 다른 접속 주소가 있으면 실행을 거부합니다. 비신뢰 저장소의 `.claude/settings*.json`(훅·허용 규칙 등)과 `.mcp.json`도 차단하고 작업 사본에서 제외합니다. 셸에 설정된 환경변수는 `claude`에 넘기지 않습니다.
- 추가 요금 구간에 들어갔다는 신호가 오면 중단합니다.
- 작업이 끝나면 Claude가 알려 준 한도 사용률을 **전체 한도(5시간·7일)** 와 **모델별 한도**로 나눠 이름과 함께 보여 줍니다. `draft`·`run`·`resume` 모두 `--model`(보드에서는 모델 칸 및 `"모델 바꿔 이어서"`)로 다른 모델을 고를 수 있습니다.

## 외부 데이터 전송 및 텔레메트리

| 대상 | 전송 시점 | 전송 범위 | 제어 방법 |
| --- | --- | --- | --- |
| Claude API (공식 `claude` CLI 경유) | `claude`로 `draft`·`run`·`resume` 실행 시 | 기밀·`.claude/`·`.codex/`·`.gemini/`·`.mcp.json`·이력을 제외한 작업 사본, 명세 프롬프트, 재작업용 직전 검사 실패 출력 | 저장소 등록 시 `--allow claude` 필요(`secret` 저장소 불가), 보내는 코드의 학습 사용 여부는 claude.ai 개인정보 설정 따름 |
| OpenAI Codex (공식 Rust `codex` CLI 경유) | `codex`로 `draft`·`run`·`resume` 실행 시 | 기밀·설정 파일·이력을 제외한 작업 사본, 명세 프롬프트, 재작업용 실패 출력 | `--allow codex` 필요(`secret` 불가), `OPENAI_API_KEY`/`CODEX_API_KEY` 차단, 격리 `CODEX_HOME`·`speed=standard`·50초 무진전 워치독 적용 |
| Google Gemini (공식 `gemini` CLI 경유) | `gemini`로 `draft`·`run`·`resume` 실행 시 | 기밀·설정 파일·이력을 제외한 작업 사본, 명세 프롬프트, 재작업용 실패 출력 | `--allow gemini` 필요(`secret` 불가), `GOOGLE_CLOUD_PROJECT*` 제거, `GEMINI_TELEMETRY_ENABLED=false`, `--approval-mode plan|auto_edit` 적용 |
| 로컬 OpenAI 호환 서버 (`local`) | `local`로 `draft`·`run`·`resume`·`doctor` 실행 시 | 기밀 파일을 제외한 작업 사본 파일 도구 응답 및 명세 프롬프트 (클라우드 전송 없음) | 기본 루프백(`127.0.0.1`/`::1`/`localhost`)만 허용 (`team.toml` `[providers.local]` 또는 `VERIDECK_LOCAL_URL`, 기밀 저장소 가능) |
| 공식 패키지 레지스트리 (`registry.npmjs.org`, `pypi.org` 등) | `--install npm`/`pip`로 등록한 저장소 검사 준비 시 | 잠금 파일·매니페스트 기준 패키지 이름/버전 조회 및 다운로드 (격리 `Proxy` 경유) | 저장소 등록 시 `--install none`으로 비활성화 가능 |
| VeriDeck 자체 텔레메트리 | 없음 | 없음 (로컬 SQLite 및 `127.0.0.1` 보드만 사용) | `claude` 실행 시에도 `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, `DISABLE_TELEMETRY=1`, `DISABLE_ERROR_REPORTING=1`, `CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY=1` 기본 적용 |

## 검사가 실행되는 환경

- 프로그램은 환경변수 `PORT`의 포트 **하나만** 열 수 있습니다. 0번 포트(아무 빈 포트)를 여는 테스트는 실패합니다.
- **자원 상한(`ResourceLimits`):** 프로브와 시험용 서비스는 기본적으로 메모리 `2 GiB`, CPU 시간 `300초`, 프로세스 수 `64개`, 파일 크기 `1 GiB` 상한 안에서 실행됩니다(`team.toml` `[probe_limits]`에서 조정 가능).
- **단일 계층 샌드박스 소유권(`SandboxOwnership`):** 외부 CLI(`claude`, `codex`, `gemini`)는 `adapter_delegated` 모드로 동작해 중첩 샌드박스 충돌(macOS exit `71` / Win11 err `87`)을 피하고, 프로브·서비스·패키지 설치·로컬 에이전트 경계는 `harness_enforced`로 하네스가 직접 격리합니다.
- `/opt/homebrew/bin`, `/usr/local/bin`과 OS 기본 명령, 설치한 패키지의 명령, `--tools`로 알려 준 폴더의 명령을 쓸 수 있습니다.
- 인터넷, 홈 폴더(`--tools` 폴더 제외), 원본 저장소, 유닉스 소켓은 막혀 있습니다.

## 알려진 한계

- macOS의 격리 기능으로는 **다른 프로그램의 환경변수 읽기를 막을 수 없습니다.** 검사 중인 코드가 읽을 수 있지만 외부로 보내는 길은 막혀 있고, 형식을 아는 키는 기록에서 가립니다.
- 서버가 모든 주소(`0.0.0.0`)로 포트를 열면 `owns_port` 검사 단계에서 실패로 거부하고 프로세스를 종료합니다. 다만 종료되기 전 아주 짧은 순간에는 같은 네트워크의 다른 기기에서 연결을 시도할 수 있습니다.
- `claude`가 곧바로 자기에게서 분리한 프로세스는 실행이 끝난 뒤 남을 수 있습니다. 셸 도구를 주지 않으므로 보통은 생기지 않습니다.
- 기록에서 가리는 것은 **형식을 아는 키**뿐입니다. 개인 키는 시작이나 끝 표시가 있어야 알아봅니다. 비밀번호처럼 정해진 형식이 없는 값은 가리지 못합니다.
- 승인 전에 보여 주는 **변경 내용은 가리지 않고 그대로** 보여 줍니다. 키가 든 변경은 막지만, 키 본문과 시작·끝 표시가 멀리 떨어져 있으면 알아보지 못하므로 승인하기 전에 직접 확인하세요.
- 검사는 에이전트가 고친 코드로 실행합니다. 그래서 에이전트가 **테스트 파일, 테스트 설정(`conftest.py` 등), `package.json`의 `scripts`** 를 고치거나, 설치한 패키지와 같은 이름의 파일을 만들어 검사를 통과시킬 수 있습니다. 이름이 겹치는 파일은 알려 주지만 모든 방법을 찾아내지는 못합니다. 승인하기 전에 변경 내용을 확인하세요.
- 저장소에 설치할 때 실행되는 스크립트(`postinstall`, `prepare` 등)가 이미 있으면, 그 스크립트가 부르는 코드를 에이전트가 고칠 수 있습니다. VeriDeck은 실행하지 않지만 승인한 뒤 직접 `npm ci`를 하면 실행됩니다.

## 아직 안 되는 것

- 브라우저 화면 검사, 실제 PostgreSQL·Redis로 확인한 시험용 서비스
- 멈춘 작업을 저절로 다시 시작하기
- 보드의 macOS·OS 데스크톱 알림
- 서브모듈, Git LFS, 심볼릭 링크 변경

## 개발

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

시험은 가짜 에이전트를 쓰므로 구독 한도를 쓰지 않습니다. 실제 패키지를 내려받는 시험은 `cargo test -- --ignored`로 따로 실행합니다.

기여 절차와 모듈 구조는 [CONTRIBUTING.md](CONTRIBUTING.md) 및 [아키텍처 문서](docs/architecture.md), 보안 취약점 비공개 제보와 위협 모델은 [SECURITY.md](SECURITY.md) 및 [보안 모델](docs/security-model.md), 명세/설정 스키마는 [명세·설정 레퍼런스](docs/spec-reference.md), 저작권·라이선스 고지는 [NOTICE](NOTICE)와 [Apache-2.0](LICENSE)을 참고하세요.
