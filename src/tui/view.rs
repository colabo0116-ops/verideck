//! TUI 적응형(1~4패널) 레이아웃 및 전역 HUD 렌더링.
use super::app::{change_line, FocusPane, ModalState, TuiState};
use super::modal::render_modal;
use super::{Color, ScreenBuffer, Style};

struct Rect(u16, u16, u16, u16);

fn list_pane(buf: &mut ScreenBuffer, rect: Rect, title: &str, focused: bool, lines: &[String], accent: Style) {
    let Rect(x, y, w, h) = rect;
    buf.draw_box(x, y, w, h, title, focused);
    if w <= 3 || h <= 2 {
        return;
    }
    let inner_w = w - 2;
    let inner_h = (h - 2) as usize;
    if lines.is_empty() {
        buf.put_str(x + 1, y + 1, inner_w, "(비어 있음)", Style::muted());
        return;
    }
    for (idx, line) in lines.iter().take(inner_h).enumerate() {
        let st = if idx == 0 { accent } else { Style::default() };
        buf.put_str(x + 1, y + 1 + idx as u16, inner_w, line, st);
    }
}

pub fn render_app(buf: &mut ScreenBuffer, st: &TuiState) {
    if buf.width < 80 || buf.height < 24 {
        if buf.width > 0 && buf.height > 0 {
            let cy = buf.height / 2;
            buf.put_str(0, cy, buf.width, "최소 80x24 터미널 크기가 필요합니다", Style::warn());
        }
        return;
    }

    // 1. 헤더 & 전역 공급자 HUD [● CLD · ○ GPT · ○ GEM · ● LOC]
    let hud_parts: Vec<String> = st.providers.iter().map(|p| format!("{} {}", if p.enabled { "●" } else { "○" }, p.code)).collect();
    let header = format!(" VeriDeck v{} | 실행 {}/3 | 프리셋:{} | [{}]", env!("CARGO_PKG_VERSION"), st.running_count(), st.current_preset(), hud_parts.join(" · "));
    buf.put_str(0, 0, buf.width, &header, Style { fg: Color::Accent, bold: true });

    let body_y = 1;
    let body_h = buf.height.saturating_sub(2);
    let task_lines: Vec<String> = st
        .tasks
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{} [{}] {} ({}, {})", if i == st.selected { ">" } else { " " }, t.state, t.title, t.agent, &t.id[..t.id.len().min(8)]))
        .collect();

    let (checks_lines, diff_lines, events_lines, check_style) = if let Some(t) = st.current_task() {
        let mut d = Vec::new();
        for c in &t.lease_conflicts {
            d.push(format!("[충돌주의] {c}"));
        }
        d.extend(t.changes.iter().map(change_line));
        let cst = if matches!(t.status, crate::task::Status::Failed | crate::task::Status::Blocked) { Style::bad() } else { Style::ok() };
        (t.checks.clone(), d, t.events.clone(), cst)
    } else {
        (vec![], vec![], vec![], Style::ok())
    };

    if buf.width < 120 {
        let left_w = 38.min(buf.width / 2);
        let right_w = buf.width.saturating_sub(left_w);
        list_pane(buf, Rect(0, body_y, left_w, body_h), "작업 (1)", st.focus == FocusPane::Tasks, &task_lines, Style::accent());
        let (r_title, r_lines, r_style) = match st.focus {
            FocusPane::Diff => ("변경분 · 리스 (3)", &diff_lines, Style::warn()),
            FocusPane::Events => ("진행 기록 (4)", &events_lines, Style::default()),
            FocusPane::Checks | FocusPane::Tasks => ("검사 · 교차감사 (2)", &checks_lines, check_style),
        };
        list_pane(buf, Rect(left_w, body_y, right_w, body_h), r_title, st.focus != FocusPane::Tasks, r_lines, r_style);
    } else {
        let left_w = 46;
        let right_w = buf.width.saturating_sub(left_w);
        let top_h = body_h / 2;
        let bot_h = body_h.saturating_sub(top_h);
        list_pane(buf, Rect(0, body_y, left_w, top_h), "작업 목록 (1)", st.focus == FocusPane::Tasks, &task_lines, Style::accent());
        list_pane(buf, Rect(left_w, body_y, right_w, top_h), "검사 · 교차감사 (2)", st.focus == FocusPane::Checks, &checks_lines, check_style);
        list_pane(buf, Rect(0, body_y + top_h, left_w, bot_h), "변경분 · 파일 리스 (3)", st.focus == FocusPane::Diff, &diff_lines, Style::warn());
        list_pane(buf, Rect(left_w, body_y + top_h, right_w, bot_h), "진행 기록 · 알림 (4)", st.focus == FocusPane::Events, &events_lines, Style::default());
    }

    // 하단 단축키 안내
    let footer = " [Tab] 패널  [1-4] 전환  [j/k] 이동  [Ctrl+Alt+P] 공급자/프리셋  [?] 도움말  [q] 종료";
    buf.put_str(0, buf.height - 1, buf.width, footer, Style::muted());

    if st.modal != ModalState::None {
        render_modal(buf, st);
    }
}
