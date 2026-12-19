//! `TUI` 상태 모델, 키 바인딩, 포커스 관리 및 모달 복귀 로직(`flow`/`store`/`roster` 직접 연동).
use crate::config::{Config, Provider};
use crate::flow;
use crate::roster;
use crate::snapshot::{Change, Kind};
use crate::store::Store;
use crate::task::Status;
use crate::util::Dirs;
use crate::util::Res;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Tasks,
    Checks,
    Diff,
    Events,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalState {
    None,
    Providers,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    CtrlAltP,
    Tab,
    Up,
    Down,
    Enter,
    Esc,
    CtrlC,
}

#[derive(Debug, Clone)]
pub struct TaskRow {
    pub id: String,
    pub title: String,
    pub state: String,
    pub agent: String,
    pub status: Status,
    pub checks: Vec<String>,
    pub changes: Vec<Change>,
    pub lease_conflicts: Vec<String>,
    pub events: Vec<String>,
}

/// 변경 파일 한 줄. 새로 만듦(A)·고침(M)·지움(D)을 앞에 붙인다.
pub fn change_line(c: &Change) -> String {
    let kind = match c.kind {
        Kind::Added => 'A',
        Kind::Modified => 'M',
        Kind::Deleted => 'D',
    };
    format!("{kind} {}", c.path)
}

#[derive(Debug, Clone)]
pub struct ProviderSlot {
    pub code: &'static str,
    pub label: &'static str,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct TuiState {
    pub providers: Vec<ProviderSlot>,
    pub presets: &'static [&'static str],
    pub preset_idx: usize,
    pub tasks: Vec<TaskRow>,
    pub selected: usize,
    pub focus: FocusPane,
    pub saved_focus: FocusPane,
    pub modal: ModalState,
    pub should_quit: bool,
}

impl TuiState {
    pub fn load(dirs: &Dirs) -> Res<Self> {
        let cfg = Config::load(&dirs.config)?;
        let store = Store::open(&dirs.data)?;
        let (items, _) = flow::tasks(dirs, 40)?;
        let providers =
            [("CLD", "Claude", Provider::Claude), ("GPT", "OpenAI Codex", Provider::Codex), ("GEM", "Google Gemini", Provider::Gemini), ("LOC", "Local Model", Provider::Local)]
                .into_iter()
                .map(|(code, label, p)| ProviderSlot { code, label, enabled: cfg.enabled_provider(p) })
                .collect();

        let preset_idx = cfg.binding_config().active_preset.as_deref().and_then(|name| roster::PRESET_NAMES.iter().position(|&p| p == name)).unwrap_or(0);

        let tasks = items
            .into_iter()
            .map(|item| {
                let r = item.rec;
                let mut checks: Vec<String> = r
                    .checks
                    .iter()
                    .map(|c| {
                        let mark = match c.verdict {
                            crate::task::Verdict::Pass => "PASS",
                            crate::task::Verdict::Fail => "FAIL",
                            crate::task::Verdict::Manual => "MANUAL",
                        };
                        format!("[{mark}] {} - {}", c.id, c.condition)
                    })
                    .collect();
                if let Some(rv) = &r.review {
                    checks.insert(0, format!("[REVIEW:{}] {} - {}", rv.verdict.to_uppercase(), rv.reviewer, rv.summary));
                }
                let mut events: Vec<String> = store.events(&r.id, 12).unwrap_or_default().into_iter().map(|e| format!("{}차 {}", e.round, e.kind)).collect();
                if let Some(now) = item.now {
                    events.push(format!("지금: {now}"));
                }
                for n in &r.notes {
                    events.push(format!("알림: {n}"));
                }
                TaskRow {
                    id: r.id,
                    title: r.title,
                    state: flow::state(r.status).to_string(),
                    agent: r.agent,
                    status: r.status,
                    checks,
                    changes: r.changes,
                    lease_conflicts: r.lease_conflicts,
                    events,
                }
            })
            .collect();

        Ok(Self {
            providers,
            presets: roster::PRESET_NAMES,
            preset_idx,
            tasks,
            selected: 0,
            focus: FocusPane::Tasks,
            saved_focus: FocusPane::Tasks,
            modal: ModalState::None,
            should_quit: false,
        })
    }

    pub fn current_task(&self) -> Option<&TaskRow> {
        self.tasks.get(self.selected)
    }

    pub fn current_preset(&self) -> &'static str {
        self.presets.get(self.preset_idx).copied().unwrap_or("claude-local")
    }

    pub fn running_count(&self) -> usize {
        self.tasks.iter().filter(|t| t.status == Status::Running).count()
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key == KeyEvent::CtrlC {
            self.should_quit = true;
            return;
        }
        match self.modal {
            ModalState::Providers => match key {
                KeyEvent::Esc | KeyEvent::Enter => {
                    self.modal = ModalState::None;
                    self.focus = self.saved_focus;
                }
                KeyEvent::Char('a' | 'A') if !self.presets.is_empty() => {
                    self.preset_idx = (self.preset_idx + 1) % self.presets.len();
                }
                _ => {}
            },
            ModalState::Help => match key {
                KeyEvent::Esc | KeyEvent::Enter | KeyEvent::Char('?') | KeyEvent::Char('q') => {
                    self.modal = ModalState::None;
                    self.focus = self.saved_focus;
                }
                _ => {}
            },
            ModalState::None => match key {
                KeyEvent::Char('q') => self.should_quit = true,
                KeyEvent::CtrlAltP | KeyEvent::Char('p') => {
                    self.saved_focus = self.focus;
                    self.modal = ModalState::Providers;
                }
                KeyEvent::Char('?') => {
                    self.saved_focus = self.focus;
                    self.modal = ModalState::Help;
                }
                KeyEvent::Tab => {
                    self.focus = match self.focus {
                        FocusPane::Tasks => FocusPane::Checks,
                        FocusPane::Checks => FocusPane::Diff,
                        FocusPane::Diff => FocusPane::Events,
                        FocusPane::Events => FocusPane::Tasks,
                    };
                }
                KeyEvent::Char('1') => self.focus = FocusPane::Tasks,
                KeyEvent::Char('2') => self.focus = FocusPane::Checks,
                KeyEvent::Char('3') => self.focus = FocusPane::Diff,
                KeyEvent::Char('4') => self.focus = FocusPane::Events,
                KeyEvent::Down | KeyEvent::Char('j') if !self.tasks.is_empty() => {
                    self.selected = (self.selected + 1) % self.tasks.len();
                }
                KeyEvent::Up | KeyEvent::Char('k') if !self.tasks.is_empty() => {
                    self.selected = if self.selected == 0 { self.tasks.len() - 1 } else { self.selected - 1 };
                }
                _ => {}
            },
        }
    }
}
