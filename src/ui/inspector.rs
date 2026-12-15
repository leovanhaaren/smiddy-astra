use super::*;
use crate::trace::{Cursor, Level};
use std::collections::VecDeque;

pub(super) struct Inspector {
    session: i64,
    home: PathBuf,
    level: Level,
    row: Value,
    ordinal: usize,
    expanded: bool,
    scroll: usize,
    following: bool,
    pub moved: bool,
    refresh: bool,
    pending: Option<(Cursor, mpsc::Receiver<Value>)>,
    keys: VecDeque<KeyCode>,
    error: bool,
}
impl Inspector {
    pub fn open(home: PathBuf, session: i64, anchor: Option<i64>) -> Self {
        let mut view = Self {
            session,
            home,
            level: Level::Turn,
            row: Value::Null,
            ordinal: 0,
            expanded: false,
            scroll: 0,
            following: false,
            moved: false,
            refresh: false,
            pending: None,
            keys: VecDeque::new(),
            error: false,
        };
        view.seek(Level::Turn, anchor.unwrap_or(i64::MAX), false);
        view
    }
    fn seek(&mut self, level: Level, seq: i64, forward: bool) {
        let cursor = Cursor {
            session: self.session,
            level,
            seq,
            forward,
        };
        let (tx, rx) = mpsc::channel();
        self.pending = Some((cursor, rx));
        let home = self.home.clone();
        thread::spawn(move || {
            if let Ok(row) = send(&home, &Command::Trace { cursor }, false) {
                let _ = tx.send(row);
            }
        });
    }
    pub fn changed(&mut self) {
        self.refresh = true;
    }
    pub fn key(&mut self, key: KeyCode) {
        self.moved = true;
        if self.keys.len() < 64 {
            self.keys.push_back(key)
        }
    }
    fn pieces(&self) -> usize {
        self.row["body"].as_array().map_or(0, Vec::len)
    }
    pub fn tick(&mut self, dirty: &mut bool) -> bool {
        if let Some((cursor, rx)) = &self.pending {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return true,
                Ok(row) if row.is_null() => self.error = false,
                Ok(row) if row["seq"].is_i64() => {
                    self.error = false;
                    self.level = cursor.level;
                    self.row = row;
                    self.ordinal = if cursor.forward {
                        0
                    } else {
                        self.pieces().saturating_sub(1)
                    };
                    self.scroll = 0;
                }
                _ => {
                    self.error = true;
                    self.following = false;
                }
            }
            *dirty = true;
            self.pending = None;
        }
        while let Some(k) = self.keys.pop_front() {
            *dirty = true;
            self.following = false;
            let seq = self.row["seq"].as_i64().unwrap_or_default();
            match k {
                KeyCode::Esc | KeyCode::Left => {
                    if self.expanded {
                        self.expanded = false;
                        self.scroll = 0;
                    } else {
                        match self.level {
                            Level::Turn => return false,
                            Level::Attempt => self.seek(Level::Turn, seq, false),
                            Level::Event => self.seek(Level::Attempt, seq, false),
                        }
                    }
                }
                KeyCode::End => {
                    self.following = true;
                    self.refresh = false;
                    self.seek(Level::Event, i64::MAX, false);
                }
                KeyCode::Enter | KeyCode::Right if seq > 0 => match self.level {
                    Level::Turn => self.seek(Level::Attempt, seq, true),
                    Level::Attempt => self.seek(Level::Event, seq, true),
                    Level::Event => self.expanded = true,
                },
                KeyCode::Up if self.ordinal > 0 => {
                    self.ordinal -= 1;
                    self.scroll = 0;
                }
                KeyCode::Down if self.ordinal + 1 < self.pieces() => {
                    self.ordinal += 1;
                    self.scroll = 0;
                }
                KeyCode::Up => self.seek(self.level, seq - 1, false),
                KeyCode::Down => self.seek(self.level, seq.saturating_add(1), true),
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(6),
                KeyCode::PageDown => self.scroll += 6,
                _ => (),
            }
            if self.pending.is_some() {
                return true;
            }
        }
        if self.refresh {
            self.refresh = false;
            if self.following {
                self.seek(Level::Event, i64::MAX, false);
            } else if self.row.is_null() {
                self.seek(Level::Turn, i64::MAX, false);
            }
        }
        true
    }
    pub fn draw(&mut self, f: &mut Frame) {
        let [head, body, help] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(f.area());
        let row = &self.row;
        let piece = self.pieces() > 0;
        let item = if piece {
            &row["body"][self.ordinal]
        } else {
            &row["body"]
        };
        let step = format!("Step {} / Attempt", row["step"]);
        let stage = match self.level {
            Level::Turn => "Turn",
            Level::Attempt => &step,
            Level::Event if piece => "Chunk",
            Level::Event => "Event",
        };
        let us = if piece {
            &item["us"]
        } else {
            &row["offset_us"]
        };
        let title = if self.error {
            "Inspector unavailable".into()
        } else if row.is_null() {
            "Inspector".into()
        } else {
            format!(
                "{stage} #{}:{}  +{us} us  {}{}",
                row["seq"],
                self.ordinal,
                row["kind"].as_str().unwrap_or_default(),
                if self.following { "  following" } else { "" }
            )
        };
        f.render_widget(Line::raw(safe(&title)).cyan().bold(), head);
        let content = if row.is_null() {
            if self.pending.is_some() {
                "Loading"
            } else {
                "No turns"
            }
            .into()
        } else if self.expanded {
            let mut data = row.clone();
            if piece {
                data["ordinal"] = json!(self.ordinal);
                data["body"] = item.clone();
            }
            format!(
                "Event JSON\n{}",
                serde_json::to_string_pretty(&data).unwrap()
            )
        } else {
            let summary = item.get("text").unwrap_or(item);
            format!(
                "Turn {}\nStep {} / Attempt {}\n\n{summary}",
                row["turn"], row["step"], row["attempt"]
            )
        };
        let mut lines = vec![];
        for line in safe(&content).lines() {
            let mut current = String::new();
            let mut used = 0;
            for g in line.graphemes(true) {
                if used + g.width() > body.width as usize {
                    lines.push(std::mem::take(&mut current));
                    used = 0;
                }
                current.push_str(g);
                used += g.width();
            }
            lines.push(current);
        }
        self.scroll = self
            .scroll
            .min(lines.len().saturating_sub(body.height as usize));
        f.render_widget(
            Paragraph::new(
                lines
                    .into_iter()
                    .skip(self.scroll)
                    .take(body.height as usize)
                    .map(Line::raw)
                    .collect::<Vec<_>>(),
            ),
            body,
        );
        f.render_widget(
            "Up/Down move  Enter open  Esc back  End follow  PgUp/PgDn scroll  Ctrl+O back",
            help,
        );
    }
}
