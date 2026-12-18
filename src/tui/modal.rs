//! TUI 공급자/프리셋 모달 및 도움말 오버레이 렌더링.
use super::app::{ModalState, TuiState};
use super::{ScreenBuffer, Style};

pub fn render_modal(buf: &mut ScreenBuffer, st: &TuiState) {
    let mw = 58.min(buf.width.saturating_sub(4));
    let mh = 12.min(buf.height.saturating_sub(4));
    if mw < 10 || mh < 6 {
        return;
    }
    let mx = (buf.width - mw) / 2;
    let my = (buf.height - mh) / 2;

    match st.modal {
        ModalState::Providers => {
            buf.draw_box(mx, my, mw, mh, "공급자 · 프리셋 설정 (Ctrl+Alt+P)", true);
            let inner = mw - 2;
            for (idx, p) in st.providers.iter().enumerate() {
                if idx + 1 >= (mh - 2) as usize {
                    break;
                }
                let line = format!(" {} {} ({})", if p.enabled { "[ON ]" } else { "[OFF]" }, p.code, p.label);
                let style = if p.enabled { Style::ok() } else { Style::muted() };
                buf.put_str(mx + 1, my + 1 + idx as u16, inner, &line, style);
            }
            let preset_y = my + 1 + st.providers.len().min((mh - 4) as usize) as u16;
            buf.put_str(mx + 1, preset_y, inner, &format!(" 활성 프리셋: {}", st.current_preset()), Style::accent());
            buf.put_str(mx + 1, my + mh - 2, inner, " [A] 프리셋 전환 · [Esc] 닫기 (포커스 복원)", Style::muted());
        }
        ModalState::Help => {
            buf.draw_box(mx, my, mw, mh, "VeriDeck TUI 도움말", true);
            let inner = mw - 2;
            let rows = [
                " 1~4 / Tab : 패널 포커스 이동",
                " j / k     : 작업 선택 위/아래",
                " Ctrl+Alt+P: 공급자 상태 · 프리셋 토글 모달",
                " Esc       : 모달 닫기 및 직전 패널 복귀",
                " q         : 종료 (실행 중 작업은 백그라운드 유지)",
            ];
            for (idx, r) in rows.iter().take((mh - 3) as usize).enumerate() {
                buf.put_str(mx + 1, my + 1 + idx as u16, inner, r, Style::default());
            }
            buf.put_str(mx + 1, my + mh - 2, inner, " [Esc] 닫기", Style::muted());
        }
        ModalState::None => {}
    }
}
