# VeriDeck v0.2 → v1.0 통합 확장 로드맵

[한국어 README](../README.md) · [English README](../README.en.md) · [아키텍처](architecture.md) · [보안 모델](security-model.md) · [명세·설정 레퍼런스](spec-reference.md)

VeriDeck `v0.1.0`의 **검증 우선 실행 엔진·6계층 심층 방어·공급망 격리 코어**를 훼손하지 않으면서, 다중 공급자(Local MLX/Ollama · Claude · OpenAI Codex · Google Gemini), 교차 감사(`Reviewer ≠ Coder`), 크로스플랫폼 격리(macOS · Linux · Windows 11), 경량 FTS5 메모리 및 실시간 보드/선택형 TUI로 진화하기 위한 단계별 마스터 로드맵입니다.

## 확정 의사결정 (D-1 ~ D-4)

| 결정 ID | 쟁점 | 채택안 |
| :---: | --- | --- |
| **D-1** | `LocalBackend` HTTP 구현 | `127.0.0.1`/`::1` 전용 최소 동기 HTTP/1.1 클라이언트 직접 구현 (`std::net::TcpStream`, 의존성 **0개 추가**) |
| **D-2** | `CodexBackend` 1차 경로 | 순수 Rust `codex exec --json` 안정 경로 우선 출시, M0 스키마 확정 후 `app-server` JSON-RPC 2.0 옵트인 추가 |
| **D-3** | M4 크로스플랫폼 우선순위 | **Linux 먼저 → Windows 11** 순차 구현 |
| **D-4** | TUI 배포 형태 | 브라우저 보드 우선 고도화 + Ratatui TUI는 `--features tui` 선택형(기본 바이너리 경량성 보존) |

## 불변 원칙 (Global Constraints)

1. **검증 우선 불변식:** 모든 공급자는 편집 전용 도구로 동작하며, 최종 통과 판정은 격리된 `probe.rs` + `passed_before` 기준선이 내린다.
2. **기밀(`Class::Secret`) 클라우드 무유출:** `repo_class = "secret"` 저장소는 어떤 폴백·승격·핫스왑 경로에서도 클라우드 공급자로 라우팅되지 않는다.
3. **비신뢰 저장소 심층 방어 무퇴행:** `.verideck.toml` 축소 전용, SHA-256 `[check]` 신뢰 피닝, 격리 `Proxy` 잠금파일 설치, `AGENTS.md` 16 KiB/bidi 방어, 공급자별 저장소 설정(`.claude/`, `.codex/`, `.gemini/`, `.mcp.json`) 차단, `0.0.0.0` 리스너 거부, `started_at` 기반 회수를 모든 공급자·OS에 동일 적용한다.
4. **의존성 절제:** Node.js 외부 래퍼(`codex-acp` 등)를 기본 경로에서 배제하고 직접 크레이트 증가를 최소화한다.
5. **설정·DB 하위 호환:** `projects.toml`, `team.toml`, `verideck.db`(`user_version = 1`)에 대해 Additive 마이그레이션만 허용한다.
6. **오프라인 회귀 테스트 의무:** 모든 신규 백엔드·바인더·메모리·플랫폼 코드는 외부 API 키/구독 없이 `cargo test --offline`에서 검증 가능해야 한다.

## M0 실기 기준선 점검 결과 (2026-12-18)

| 항목 | 실측 결과 | 비고 |
| --- | --- | --- |
| `v0.1.0` 기준선 커밋 | `0c2df3c` (Phase A 14건 + B 22건 + C 18건 = 54건 해소) | `fmt`/`clippy`/`test` 123 passed, 0 failed, 2 ignored |
| `claude` CLI | `/Users/tamtam/.local/bin/claude` (`2.1.351 (Claude Code)`) | 정상 탐색·실행 확인 |
| `gemini` CLI | `/opt/homebrew/bin/gemini` (`0.34.0`) | 설치 확인 (M2 픽스처 기준) |
| LM Studio (`lms`) | `/Users/tamtam/.lmstudio/bin/lms` (`f2451dc`) | 로컬 OpenAI 호환 엔드포인트(`127.0.0.1:1234/v1`) 대상 |
| `codex` / `ollama` | 호스트 미설치 또는 끊어진 심볼릭 링크 | M2 착수 시 공식 Rust `codex` 실물 설치 후 JSONL 캡처 필요 |
| macOS 중첩 `sandbox-exec` | **exit code `71`** (`sandbox_apply: Operation not permitted`) 실증 | M4 `SandboxOwnership` 배타 분기 필요성 실기 확인 |
| `v0.1` 호환성 픽스처 | `tests/fixtures/v1_compat/{projects,team}.toml` | 모든 마일스톤에서 무수정 역직렬화 회귀 검증 |

## 마일스톤 요약 (M0 ~ M5)

| 마일스톤 | 목표 버전 | 핵심 산출물 | 종료 게이트 |
| :---: | :---: | --- | --- |
| **M0** | `v0.1.0` | **완료** — 기준선 커밋(`0c2df3c`) 고정, 호스트 런타임 실측, `v1_compat` 픽스처 및 v2 스키마 확정 | 기준선 123 tests 통과, `docs/roadmap.md` + `v1_compat` 픽스처 확정 |
| **M1** | `v0.2.0` | **완료** — `Provider` 다중화, `src/agent/` 모듈 분할, **`LocalBackend`(루프백 OpenAI 호환 편집 전용 도구 루프)**, **`Class::Secret` 실행 및 로컬 `draft` 해금** | 기밀 저장소 Mock Local E2E 통과, `v1_compat` 호환 유지, `cargo test --offline` 전량 통과 |
| **M2** | `v0.3.0` | **완료** — `CodexBackend`(Rust `codex exec --json` + 50초 무진전 워치독), `GeminiBackend`, 공급자별 `guard/` 및 `.codex/`·`.gemini/` 차단, 통합 `AgentErrorKind` | 4대 공급자 오프라인 픽스처 E2E + `doctor --providers all` 통과 |
| **M3** | `v0.4.0` | **완료** — `Roster`·`SeatBinder`(15종 조합 `Reviewer ≠ Coder` 및 기밀 불변식), 이기종 교차 리뷰, 자동 폴백·FNV-1a 승격, 실패 로그 압축 + 4블록 Handoff, SQLite FTS5 메모리(`user_version = 2`) | 15종 × 3등급 단위 테스트 100%, `v1 → v2` 무손실 마이그레이션 통과 |
| **M4** | `v0.5.0` | **완료** — `SandboxOwnership` 배타 분기, `ResourceLimits`(CPU/RAM/프로세스), `platform/linux.rs` → `platform/windows.rs`, 3-OS CI/릴리스 매트릭스 | macOS·Linux·Windows 11 CI 전 단계 녹색, 중첩 샌드박스 충돌 0건 |
| **M5** | `v1.0.0` | **완료** — 보드 SSE 스트리밍·실행 중 `steer`·5단계 핫스왑·공급자 HUD, 선택형 순수 Rust TUI(`--features tui`), CoW 스냅샷·Advisory File Lease(`user_version = 3`), GA 하드닝 | 3-OS 클린 머신 Quickstart 완주, 전체 보안 재감사 P0/P1 0건 |
