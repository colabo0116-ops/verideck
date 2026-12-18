# VeriDeck 명세(Spec) 및 저장소 설정(`.verideck.toml`) 레퍼런스

[한국어 README](README.md) · [English README](README.en.md) · [Architecture](architecture.md)

## 1. 작업 명세 (`spec.toml`)

작업 명세는 TOML 형식이며 실행 전 `verideck validate <파일.toml>` 또는 보드 미리보기로 검증됩니다.
예시는 [examples/login.toml](../examples/login.toml), [examples/cli-cmd.toml](../examples/cli-cmd.toml), [examples/repo-check.toml](../examples/repo-check.toml)을 참고하세요.

### 최상위 필드 (`Spec`)

| 키 | 필수 | 타입 | 설명 및 제약 |
| --- | :---: | --- | --- |
| `title` | O | String | 한 줄 작업 제목. 비어 있거나 `\n`·`\r` 포함 불가 |
| `goal` | O | String | 무엇을 왜 바꾸는지 설명. 비어 있을 수 없음 |
| `original` | - | String | `draft`가 보존하는 사용자 원문 (직접 작성 시 생략 가능) |
| `constraints` | - | Array\<String\> | 에이전트가 지켜야 할 제약 사항 |
| `out_of_scope` | - | Array\<String\> | 이번 작업에서 수정하지 않을 범위 |
| `assumptions` | - | Array\<String\> | `draft`가 추정한 전제 |
| `questions` | - | Array\<String\> | 미해결 질문 목록. **비어 있지 않으면 실행 거부** (`verideck validate` 및 보드에서 확인/반영) |
| `[[acceptance]]` | O (1개+) | Array\<Table\> | 완료 조건 및 검증 방법. 1개 이상 필수 |

### 완료 조건 (`[[acceptance]]`)

| 키 | 필수 | 타입 | 설명 |
| --- | :---: | --- | --- |
| `id` | O | String | 영문·숫자·`-`·`_`만 허용, 대소문자 구분 없이 중복 불가 |
| `condition` | O | String | 사람이 읽을 통과 기준 |
| `probe` / `[acceptance.probe]` | O | Table | 아래 4가지 검증 프로브 중 하나 (`kind` 태그) |

### 프로브 4종 (`Probe`)

1. **`kind = "cmd"`** (셸 없이 직접 `exec`)
   - `run` (필수, Array\<String\>, 비어 있지 않음): 실행할 명령과 인자 배열
   - `expect` (선택): `{ exit = 0, output_contains = ["..."] }`
   - `timeout_s` (선택, 기본 `120`, 범위 `1..=1800`)
2. **`kind = "http"`** (임시 포트 `PORT`에서 서버 띄우고 HTTP 검사)
   - `start` (필수, Array\<String\>): `PORT` 환경변수를 받아 `127.0.0.1:$PORT`로 여는 서버 명령
   - `method` (선택, 기본 `"GET"`): 대문자 HTTP 메서드 (`HEAD`일 때는 `body` 불가)
   - `path` (필수, String): `/`로 시작하며 공백·제어문자 불가
   - `headers` (선택, Table\<String, String\>) / `body` (선택, String)
   - `expect` (필수): `{ status = 200, body_contains = ["..."] }`
   - `timeout_s` (선택, 기본 `120`, 범위 `1..=1800`)
3. **`kind = "check"`** (신뢰한 `.verideck.toml`의 `[check]` 단계 실행)
   - `step` (필수): `"build"` 또는 `"test"` (`CheckStep`)
   - `expect` (선택): `{ exit = 0, output_contains = ["..."] }`
   - `timeout_s` (선택, 기본 `120`, 범위 `1..=1800`)
4. **`kind = "manual"`**
   - 사람이 승인 화면에서 직접 확인해야 하는 조건 (자동 통과/실패 없음)

---

## 2. 저장소 설정 파일 (`.verideck.toml`)

`HEAD` 커밋에서 직접 읽습니다(에이전트가 작업 사본에서 고쳐도 무시). 예시는 [examples/verideck.example.toml](../examples/verideck.example.toml)을 참고하세요.

| 키 | 설명 | 보안 원칙 |
| --- | --- | --- |
| `repo_class` | `"private"` 또는 `"secret"` | **더 엄격한 방향만 적용** (`"open"` 등 권한 확장 값은 무시됨) |
| `[check].install` | 설치 제안 목록 (`["npm"]`, `["pip:api"]`) | 실제 설치 여부는 사용자가 `init`/보드에서 선택한 설정만 따름 |
| `[check].build` / `test` | 단계별 명령(문자열 또는 문자열 배열) | **SHA-256 지문 신뢰(`verideck trust`) 후에만 실행**, `[check]`가 한 글자라도 바뀌면 재확인 |
| `[[check.services]]` | 검사마다 격리 띄우는 서비스 (`name`, `start`, `ready = "tcp"`, `timeout_s` 1..=300) | 최대 4개. `{port}`, `{tmp}` 자리표시자 지원, `<NAME>_PORT` 환경변수로 전달 |

---

## 3. 사용자 PC 설정 (`team.toml`)

- `[providers.local]`, `[providers.codex]`, `[providers.gemini]`: 공급자별 바이너리/엔드포인트/기본 모델/워치독 설정
- `[presets.<이름>]` / `[binding]` / `[binding.pin_seat]`: 다중 공급자 좌석 배정 프리셋 및 `enforce_cross_audit_separation`
- `[probe_limits]`: `max_memory_mb` (기본 `2048`), `max_cpu_secs` (기본 `300`), `max_procs` (기본 `64`) 프로브 자원 상한
