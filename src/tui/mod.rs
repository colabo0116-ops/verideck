//! 선택형 순수 Rust 터미널 UI (`--features tui`, 외부 크레이트 0개).
//! 전각 한글 폭(`crate::util::display_width`) 2D 셀 버퍼, `NO_COLOR`, 80×24 방어를 제공한다.
pub mod app;
pub mod modal;
pub mod view;

use crate::platform;
use crate::util::{display_width, one_line, printable, Dirs, Res};
use app::{KeyEvent, TuiState};
use std::io::{IsTerminal, Read, Write};
use view::render_app;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Default,
    Accent,
    Ok,
    Warn,
    Bad,
    Muted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bold: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self { fg: Color::Default, bold: false }
    }
}

impl Style {
    pub fn accent() -> Self {
        Self { fg: Color::Accent, bold: true }
    }
    pub fn ok() -> Self {
        Self { fg: Color::Ok, bold: false }
    }
    pub fn warn() -> Self {
        Self { fg: Color::Warn, bold: false }
    }
    pub fn bad() -> Self {
        Self { fg: Color::Bad, bold: false }
    }
    pub fn muted() -> Self {
        Self { fg: Color::Muted, bold: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub cont: bool,
    pub style: Style,
}

impl Default for Cell {
    fn default() -> Self {
        Self { ch: ' ', cont: false, style: Style::default() }
    }
}

pub struct ScreenBuffer {
    pub width: u16,
    pub height: u16,
    cells: Vec<Cell>,
}

impl ScreenBuffer {
    pub fn new(width: u16, height: u16) -> Self {
        Self { width, height, cells: vec![Cell::default(); usize::from(width) * usize::from(height)] }
    }

    pub fn set(&mut self, x: u16, y: u16, ch: char, style: Style) {
        if x >= self.width || y >= self.height {
            return;
        }
        let idx = usize::from(y) * usize::from(self.width) + usize::from(x);
        if self.cells[idx].cont && x > 0 {
            self.cells[idx - 1] = Cell::default();
        }
        if idx + 1 < self.cells.len() && self.cells[idx + 1].cont {
            self.cells[idx + 1] = Cell::default();
        }
        self.cells[idx] = Cell { ch, cont: false, style };
    }

    pub fn put_str(&mut self, x: u16, y: u16, max_w: u16, text: &str, style: Style) {
        if y >= self.height || x >= self.width || max_w == 0 {
            return;
        }
        let limit = x.saturating_add(max_w).min(self.width);
        let clean = one_line(&printable(text));
        let mut cx = x;
        for ch in clean.chars() {
            let mut utf8 = [0u8; 4];
            let cw = display_width(ch.encode_utf8(&mut utf8)) as u16;
            if cw == 0 {
                continue;
            }
            if cx + cw > limit {
                break;
            }
            if cw == 2 {
                self.set(cx, y, ch, style);
                let idx = usize::from(y) * usize::from(self.width) + usize::from(cx + 1);
                if idx < self.cells.len() {
                    if idx + 1 < self.cells.len() && self.cells[idx + 1].cont {
                        self.cells[idx + 1] = Cell::default();
                    }
                    self.cells[idx] = Cell { ch: ' ', cont: true, style };
                }
                cx += 2;
            } else {
                self.set(cx, y, ch, style);
                cx += 1;
            }
        }
        while cx < limit {
            self.set(cx, y, ' ', style);
            cx += 1;
        }
    }

    pub fn draw_box(&mut self, x: u16, y: u16, w: u16, h: u16, title: &str, focused: bool) {
        if w < 2 || h < 2 || x >= self.width || y >= self.height {
            return;
        }
        let x2 = x.saturating_add(w).min(self.width) - 1;
        let y2 = y.saturating_add(h).min(self.height) - 1;
        let st = if focused { Style::accent() } else { Style::default() };
        let (tl, tr, bl, br, hz, vt) = if focused { ('╔', '╗', '╚', '╝', '═', '║') } else { ('┌', '┐', '└', '┘', '─', '│') };
        for row in y..=y2 {
            for col in x..=x2 {
                self.set(col, row, ' ', Style::default());
            }
        }
        self.set(x, y, tl, st);
        self.set(x2, y, tr, st);
        self.set(x, y2, bl, st);
        self.set(x2, y2, br, st);
        for col in (x + 1)..x2 {
            self.set(col, y, hz, st);
            self.set(col, y2, hz, st);
        }
        for row in (y + 1)..y2 {
            self.set(x, row, vt, st);
            self.set(x2, row, vt, st);
        }
        if x2 > x + 3 && !title.is_empty() {
            let label = format!(" {title} ");
            self.put_str(x + 2, y, x2 - x - 3, &label, st);
        }
    }

    pub fn to_plain_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(usize::from(self.height));
        for y in 0..self.height {
            let mut s = String::new();
            for x in 0..self.width {
                let c = self.cells[usize::from(y) * usize::from(self.width) + usize::from(x)];
                if !c.cont {
                    s.push(c.ch);
                }
            }
            lines.push(s);
        }
        lines
    }

    pub fn to_ansi(&self, no_color: bool) -> String {
        let mut out = String::from("\x1b[H");
        let mut last = Style::default();
        for y in 0..self.height {
            for x in 0..self.width {
                let c = self.cells[usize::from(y) * usize::from(self.width) + usize::from(x)];
                if c.cont {
                    continue;
                }
                if !no_color && c.style != last {
                    out.push_str("\x1b[0m");
                    let code = match c.style.fg {
                        Color::Default => None,
                        Color::Accent => Some("34"),
                        Color::Ok => Some("32"),
                        Color::Warn => Some("33"),
                        Color::Bad => Some("31"),
                        Color::Muted => Some("90"),
                    };
                    if let Some(fg) = code {
                        out.push_str(&format!("\x1b[{}{}m", if c.style.bold { "1;" } else { "" }, fg));
                    } else if c.style.bold {
                        out.push_str("\x1b[1m");
                    }
                    last = c.style;
                }
                out.push(c.ch);
            }
            if !no_color && last != Style::default() {
                out.push_str("\x1b[0m");
                last = Style::default();
            }
            if y + 1 < self.height {
                out.push('\n');
            }
        }
        out
    }
}

fn decode_key(buf: &[u8]) -> Option<KeyEvent> {
    match buf {
        [0x03] => Some(KeyEvent::CtrlC),
        [b'\t'] => Some(KeyEvent::Tab),
        [b'\r'] | [b'\n'] => Some(KeyEvent::Enter),
        [0x1b] => Some(KeyEvent::Esc),
        [0x1b, 0x10] => Some(KeyEvent::CtrlAltP),
        [0x1b, b'[', b'A'] => Some(KeyEvent::Up),
        [0x1b, b'[', b'B'] => Some(KeyEvent::Down),
        [b] if *b >= 0x20 && *b < 0x7f => Some(KeyEvent::Char(*b as char)),
        _ => None,
    }
}

struct AltScreen;
impl Drop for AltScreen {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
    }
}

pub fn run(dirs: &Dirs, once: bool) -> Res<()> {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let mut state = TuiState::load(dirs)?;
    let (w, h) = platform::terminal_size();
    let mut buf = ScreenBuffer::new(w, h);
    render_app(&mut buf, &state);

    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if once || !tty {
        for line in buf.to_plain_lines() {
            println!("{line}");
        }
        return Ok(());
    }

    let _screen = AltScreen;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J");
    let _ = out.write_all(buf.to_ansi(no_color).as_bytes());
    let _ = out.flush();

    let mut stdin = std::io::stdin();
    let mut raw = [0u8; 8];
    while !state.should_quit {
        let Ok(n) = stdin.read(&mut raw) else { break };
        if n == 0 {
            break;
        }
        if let Some(ev) = decode_key(&raw[..n]) {
            state.handle_key(ev);
        }
        let (nw, nh) = platform::terminal_size();
        let mut next = ScreenBuffer::new(nw, nh);
        render_app(&mut next, &state);
        let _ = out.write_all(next.to_ansi(no_color).as_bytes());
        let _ = out.flush();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{Change, Kind};
    use crate::task::Status;
    use app::{FocusPane, ModalState, ProviderSlot, TaskRow};

    fn sample_state() -> TuiState {
        TuiState {
            providers: vec![
                ProviderSlot { code: "CLD", label: "Claude", enabled: true },
                ProviderSlot { code: "GPT", label: "Codex", enabled: false },
                ProviderSlot { code: "GEM", label: "Gemini", enabled: false },
                ProviderSlot { code: "LOC", label: "Local", enabled: true },
            ],
            presets: crate::roster::PRESET_NAMES,
            preset_idx: 0,
            tasks: vec![TaskRow {
                id: "t1".into(),
                title: "한글 제목 전각 폭 정렬 테스트".into(),
                state: "승인 대기".into(),
                agent: "claude".into(),
                status: Status::AwaitingApproval,
                checks: vec!["[PASS] build - 빌드 성공".into(), "[REVIEW:PASS] local - 교차 검토 통과".into()],
                changes: [("src/new.rs", Kind::Added), ("src/main.rs", Kind::Modified), ("old.rs", Kind::Deleted)]
                    .map(|(path, kind)| Change { path: path.into(), kind, mode: None, sha256: None })
                    .to_vec(),
                lease_conflicts: vec!["작업 t2와 변경 파일 겹침".into()],
                events: vec!["1차 assistant".into()],
            }],
            selected: 0,
            focus: FocusPane::Checks,
            saved_focus: FocusPane::Tasks,
            modal: ModalState::None,
            should_quit: false,
        }
    }

    #[test]
    fn renders_korean_wide_widths_cleanly_on_80x24_and_120x40() {
        let st = sample_state();
        for (w, h) in [(80u16, 24u16), (120u16, 40u16)] {
            let mut buf = ScreenBuffer::new(w, h);
            render_app(&mut buf, &st);
            let lines = buf.to_plain_lines();
            assert_eq!(lines.len(), usize::from(h));
            for (y, line) in lines.iter().enumerate() {
                assert_eq!(display_width(line), usize::from(w), "width mismatch on {w}x{h} row {y}: {line}");
            }
            let joined = lines.join("\n");
            assert!(joined.contains(concat!("VeriDeck v", env!("CARGO_PKG_VERSION"))), "{joined}");
            assert!(joined.contains("● CLD"), "{joined}");
            assert!(joined.contains("한글 제목"), "{joined}");
        }
    }

    #[test]
    fn changed_files_show_whether_they_were_added_edited_or_deleted() {
        let mut buf = ScreenBuffer::new(120, 40);
        render_app(&mut buf, &sample_state());
        let joined = buf.to_plain_lines().join("\n");
        for line in ["A src/new.rs", "M src/main.rs", "D old.rs"] {
            assert!(joined.contains(line), "{line}: {joined}");
        }
    }

    #[test]
    fn handles_narrow_terminals_and_no_color_and_modal_focus_restore() {
        let mut st = sample_state();
        // 극단적으로 좁은 창에서도 패닉 없이 최소 크기 안내 또는 안전한 클리핑을 수행한다.
        for (w, h) in [(0u16, 0u16), (10, 5), (79, 23)] {
            let mut buf = ScreenBuffer::new(w, h);
            render_app(&mut buf, &st);
            assert_eq!(buf.to_plain_lines().len(), usize::from(h));
        }

        // NO_COLOR 환경에서는 ANSI 색상 시퀀스(\x1b[3...m / \x1b[90m / \x1b[0m)를 출력하지 않는다.
        let mut buf = ScreenBuffer::new(100, 30);
        render_app(&mut buf, &st);
        let ansi = buf.to_ansi(true);
        assert!(!ansi.contains("\x1b[0m") && !ansi.contains("\x1b[34m") && !ansi.contains("\x1b[32m"), "{ansi}");

        // Ctrl+Alt+P -> A 프리셋 순환 -> Esc 시 직전 패널(Checks)로 정확히 복원.
        assert_eq!(st.focus, FocusPane::Checks);
        st.handle_key(KeyEvent::CtrlAltP);
        assert_eq!(st.modal, ModalState::Providers);
        let before = st.current_preset();
        st.handle_key(KeyEvent::Char('A'));
        assert_ne!(st.current_preset(), before);
        let mut m_buf = ScreenBuffer::new(100, 30);
        render_app(&mut m_buf, &st);
        assert!(m_buf.to_plain_lines().join("\n").contains("공급자 · 프리셋 설정"));
        st.handle_key(KeyEvent::Esc);
        assert_eq!(st.modal, ModalState::None);
        assert_eq!(st.focus, FocusPane::Checks);
    }
}
