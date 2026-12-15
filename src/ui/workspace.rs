use super::*;
use std::collections::BTreeMap;

#[derive(Default, PartialEq)]
enum Focus {
    #[default]
    Chat,
    List,
    Filter,
    Detail,
}

#[derive(Default)]
pub(super) struct Workspace {
    sessions: BTreeMap<i64, Chat>,
    pub active: i64,
    selected: i64,
    focus: Focus,
    inspecting: bool,
    filter: String,
    pub online: bool,
    enabled: bool,
    notice: String,
    sent: BTreeMap<i64, i64>,
}
impl Chat {
    fn blocked(&self) -> bool {
        matches!(self.kind.as_str(), "interrupted" | "failed" | "unknown")
    }
    fn unread(&self) -> bool {
        self.complete > self.seen
    }
    fn label(&self, id: i64) -> String {
        let state = match self.kind.as_str() {
            "" => "empty",
            "admitted" | "stream.frame" | "intent" => "replying",
            "plan" | "tool.intent" | "tool.spawn" | "tool.output" | "tool.result" => "tools",
            _ if self.blocked() => "needs you",
            "complete" => "",
            _ => "cancelled",
        };
        let unread = if self.unread() { " unread" } else { "" };
        let draft = if self.draft.is_empty() && self.shelf.is_empty() {
            ""
        } else {
            " draft"
        };
        format!("#{id} {state}{unread}{draft}")
    }
}
impl Workspace {
    pub fn new() -> Self {
        Self {
            sessions: BTreeMap::from([(1, Chat::default())]),
            active: 1,
            selected: 1,
            enabled: env::var_os("SMIDDY_WORKSPACE").is_none_or(|s| s != "0"),
            ..Self::default()
        }
    }
    pub fn chat(&mut self) -> &mut Chat {
        self.sessions.get_mut(&self.active).unwrap()
    }
    fn current(&self) -> i64 {
        if self.focus == Focus::Chat {
            self.active
        } else {
            self.selected
        }
    }
    fn selected_chat(&mut self) -> &mut Chat {
        let id = self.current();
        self.sessions.get_mut(&id).unwrap()
    }
    pub fn editing(&self) -> bool {
        self.focus == Focus::Chat && !self.inspecting
    }
    pub fn update(&mut self, u: Update) {
        match u {
            Update::Online => {
                self.online = true;
                self.sent.clear();
                for c in self.sessions.values_mut() {
                    if let Some(view) = &mut c.inspector {
                        view.changed()
                    }
                }
            }
            Update::Offline => self.online = false,
            Update::Fault => self.notice = "storage fault".into(),
            Update::Reply(id, msg) => self.sessions.get_mut(&id).unwrap().reply(msg),
            Update::Created(v) => {
                self.notice = if let Some(id) = v["session"].as_i64() {
                    self.sessions.entry(id).or_default();
                    format!("Added #{id}")
                } else {
                    v["status"].as_str().unwrap_or("Check list").into()
                };
            }
            Update::Page(page) => {
                if let Some(list) = page["sessions"].as_array() {
                    for pair in list {
                        let id = pair[0].as_i64().unwrap();
                        self.sessions.entry(id).or_default().seen = pair[1].as_i64().unwrap();
                    }
                }
                for row in page["rows"].as_array().unwrap() {
                    let id = row[4].as_i64().unwrap();
                    if self.enabled || id == 1 {
                        self.sessions.entry(id).or_default().row(row)
                    }
                }
            }
        }
    }
    pub fn tick(&mut self, dirty: &mut bool) {
        if self.inspecting && !self.selected_chat().inspector.as_mut().unwrap().tick(dirty) {
            self.inspecting = false;
            self.selected_chat().inspector = None;
        }
    }
    pub fn ack(&mut self, home: &Path) {
        if self.inspecting || !self.online || !matches!(self.focus, Focus::Chat | Focus::Detail) {
            return;
        }
        let session = self.current();
        let c = &self.sessions[&session];
        let Some(seq) = c.visible_answer else {
            return;
        };
        if seq > c.seen && self.sent.get(&session) != Some(&seq) {
            self.sent.insert(session, seq);
            let home = home.to_owned();
            thread::spawn(move || {
                let _ = send(&home, &Command::Seen { session, seq }, false);
            });
        }
    }
    fn ids(&self) -> Vec<i64> {
        self.sessions
            .keys()
            .copied()
            .filter(|id| self.filter.is_empty() || id.to_string().contains(&self.filter))
            .collect()
    }
    pub fn handle(
        &mut self,
        ctrl: bool,
        code: KeyCode,
        home: &Path,
        tx: &SyncSender<Update>,
    ) -> bool {
        if self.notice.starts_with("Added #") {
            self.notice.clear();
        }
        if ctrl && code == KeyCode::Char('o') && trace::enabled() && self.focus != Focus::Filter {
            if !self.inspecting {
                let session = self.current();
                let anchor = self.selected_chat().anchor;
                self.selected_chat().inspector.get_or_insert_with(|| {
                    inspector::Inspector::open(home.to_owned(), session, anchor)
                });
            }
            if self.inspecting
                && self
                    .selected_chat()
                    .inspector
                    .as_ref()
                    .is_some_and(|view| !view.moved)
            {
                self.selected_chat().inspector = None;
            }
            self.inspecting = !self.inspecting;
            return true;
        }
        if self.inspecting {
            self.selected_chat().inspector.as_mut().unwrap().key(code);
            return true;
        }
        if self.enabled && ctrl && code == KeyCode::Char('p') {
            self.focus = if self.focus == Focus::Chat {
                self.selected = self.active;
                self.filter = self.chat().filter.clone();
                Focus::List
            } else {
                Focus::Chat
            };
            return true;
        }
        if matches!(self.focus, Focus::Detail | Focus::Chat)
            && matches!(code, KeyCode::PageUp | KeyCode::PageDown | KeyCode::End)
        {
            let c = self.selected_chat();
            c.navigate(code);
            c.inspector = None;
            return true;
        }
        match self.focus {
            Focus::Chat => return false,
            Focus::Detail => match code {
                KeyCode::Left | KeyCode::Esc => self.focus = Focus::List,
                KeyCode::Enter => {
                    self.active = self.selected;
                    self.chat().filter = self.filter.clone();
                    self.focus = Focus::Chat;
                }
                _ => (),
            },
            Focus::Filter => {
                match code {
                    KeyCode::Char(c) if c.is_ascii_digit() && self.filter.len() < 5 => {
                        self.filter.push(c)
                    }
                    KeyCode::Backspace => {
                        self.filter.pop();
                    }
                    KeyCode::Esc => {
                        self.filter.clear();
                        self.focus = Focus::List;
                    }
                    KeyCode::Enter => self.focus = Focus::List,
                    _ => (),
                }
                let ids = self.ids();
                if ids.is_empty() {
                    self.filter.pop();
                } else if !ids.contains(&self.selected) {
                    self.selected = ids[0];
                }
            }
            Focus::List => match code {
                KeyCode::Esc if !self.filter.is_empty() => self.filter.clear(),
                KeyCode::Esc => self.focus = Focus::Chat,
                KeyCode::Enter | KeyCode::Right => self.focus = Focus::Detail,
                KeyCode::Char('/') => self.focus = Focus::Filter,
                KeyCode::Char('n') if !ctrl && self.online && self.notice != "storage fault" => {
                    self.filter.clear();
                    self.notice = "Adding".into();
                    issue(self.active, home.to_owned(), Command::Create, tx.clone())
                }
                KeyCode::Down | KeyCode::Up | KeyCode::End | KeyCode::Home => {
                    let ids = self.ids();
                    let pos = ids.iter().position(|&id| id == self.selected).unwrap();
                    self.selected = ids[match code {
                        KeyCode::Up => pos.saturating_sub(1),
                        KeyCode::Down => (pos + 1).min(ids.len() - 1),
                        KeyCode::End => ids.len() - 1,
                        _ => 0,
                    }];
                }
                _ => (),
            },
        }
        true
    }
    pub fn draw(&mut self, f: &mut Frame) {
        if self.inspecting {
            self.selected_chat().inspector.as_mut().unwrap().draw(f);
            return;
        }
        let count = |test: fn(&Chat) -> bool| self.sessions.values().filter(|c| test(c)).count();
        let mut info = if self.enabled {
            format!(
                "  #{}  {} unread  {} needs you",
                self.current(),
                count(Chat::unread),
                count(Chat::blocked)
            )
        } else {
            String::new()
        };
        if self.sessions[&self.current()].frozen.is_some() {
            info.push_str("  history")
        }
        if self.notice == "storage fault" {
            info.insert_str(0, "  storage fault")
        }
        if self.focus == Focus::Chat {
            self.sessions
                .get_mut(&self.active)
                .unwrap()
                .draw(f, self.online, info, self.enabled);
            return;
        }
        let detail = self.focus == Focus::Detail;
        let focus = if detail {
            "Detail"
        } else if self.focus == Focus::Filter {
            "Filter"
        } else {
            "List"
        };
        let [head, body, hint] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(f.area());
        f.render_widget(
            Line::raw(format!(
                " Workspace / {focus}{info}  /{}  {}",
                self.filter, self.notice
            ))
            .cyan()
            .bold(),
            head,
        );
        let wide = body.width >= 100;
        let [list, preview] = if wide {
            Layout::horizontal([Constraint::Length(32), Constraint::Min(0)]).areas(body)
        } else {
            [body, body]
        };
        if wide || !detail {
            let ids = self.ids();
            let pos = ids.iter().position(|&id| id == self.selected).unwrap();
            let lines = ids
                .into_iter()
                .skip((pos + 1).saturating_sub(list.height as usize))
                .take(list.height as usize)
                .map(|id| {
                    let label = self.sessions[&id].label(id);
                    if id == self.selected {
                        Line::raw(format!("> {label}")).reversed()
                    } else {
                        Line::raw(format!("  {label}"))
                    }
                })
                .collect::<Vec<_>>();
            f.render_widget(Paragraph::new(lines), list);
        }
        if wide || detail {
            self.sessions
                .get_mut(&self.selected)
                .unwrap()
                .transcript(f, preview)
        }
        let help = match self.focus {
            Focus::Detail => " Enter chat  Esc list  PgUp/PgDn scroll  End follow",
            Focus::Filter => " Type session number  Enter apply  Esc clear",
            _ => " Up/Down move  Enter detail  n new  / filter  Ctrl+P back",
        };
        let inspect = if trace::enabled() && self.focus != Focus::Filter {
            "  Ctrl+O inspect"
        } else {
            ""
        };
        f.render_widget(format!("{help}{inspect}"), hint);
    }
}
