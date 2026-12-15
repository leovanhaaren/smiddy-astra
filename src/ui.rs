mod inspector;
use super::*;
use ratatui::{
    crossterm::{
        event::{
            self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
            KeyModifiers,
        },
        execute,
    },
    prelude::*,
    widgets::Paragraph,
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{net::UnixStream, process::CommandExt},
    process::Stdio,
    sync::mpsc::{self, SyncSender},
    thread,
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

fn receive(reader: &mut impl BufRead) -> Result<Value> {
    let mut s = String::new();
    reader.take(LIMIT).read_line(&mut s)?;
    ensure!(s.ends_with('\n'));
    Ok(serde_json::from_str(&s)?)
}
fn connect(home: &Path, start: bool) -> Result<UnixStream> {
    let path = home.join(SOCKET);
    let mut spawned = false;
    for n in 0..10 {
        if check_socket(&path)? {
            match UnixStream::connect(&path) {
                Ok(s) => return Ok(s),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !start {
            bail!("offline")
        }
        if !spawned {
            let mut process = std::process::Command::new(env::current_exe()?);
            process
                .arg("daemon")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            unsafe {
                process.pre_exec(|| {
                    if libc::setsid() < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
            let mut child = process.spawn()?;
            thread::spawn(move || child.wait());
            spawned = true;
        }
        thread::sleep(Duration::from_millis((5 << n).min(250)));
    }
    bail!("offline")
}
pub fn send(home: &Path, cmd: &Command, start: bool) -> Result<Value> {
    let socket = connect(home, start)?;
    socket.set_read_timeout(Some(Duration::from_secs(4)))?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(socket);
    let hello = receive(&mut reader)?;
    ensure!(hello["protocol"] == 1 && hello["build"] == build());
    writeln!(reader.get_mut(), "{}", json!({"protocol":1,"command":cmd}))?;
    receive(&mut reader)
}

enum Update {
    Online,
    Page(Value),
    Reply(String),
    Offline,
    Fault,
}
fn watch(home: PathBuf, tx: SyncSender<Update>) {
    let mut after = 0;
    let mut online = false;
    let mut launch = true;
    loop {
        if !online
            && send(
                &home,
                &Command::Status { id: String::new() },
                launch || home.join(SOCKET).exists(),
            )
            .is_ok()
        {
            launch = false;
            online = true;
            if tx.send(Update::Online).is_err() {
                return;
            }
        }
        if online && let Ok(page) = send(&home, &Command::Watch { after }, false) {
            if let Some(rows) = page.as_array() {
                if let Some(row) = rows.last() {
                    after = row[0].as_i64().unwrap();
                    if tx.send(Update::Page(page)).is_err() {
                        return;
                    }
                }
                continue;
            }
            if tx.send(Update::Fault).is_err() {
                return;
            }
        } else if tx.send(Update::Offline).is_err() {
            return;
        }
        online = false;
        thread::sleep(Duration::from_secs(1));
    }
}
fn issue(home: PathBuf, cmd: Command, tx: SyncSender<Update>) {
    thread::spawn(move || {
        let mut reply = send(&home, &cmd, false);
        if reply.is_err()
            && let Command::Submit { id, .. } | Command::Retry { id, .. } = cmd
        {
            reply = send(&home, &Command::Status { id }, true);
        }
        let msg = reply
            .as_ref()
            .ok()
            .and_then(|v| v["status"].as_str())
            .unwrap_or("unknown");
        let _ = tx.send(Update::Reply(msg.into()));
    });
}
fn safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c != '\n'
                && (c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
            {
                '�'
            } else {
                c
            }
        })
        .collect()
}
#[derive(Default)]
struct Chat {
    draft: String,
    shelf: String,
    pending: Option<String>,
    history: String,
    target: String,
    kind: String,
    notice: String,
    online: bool,
    scroll: usize,
}
impl Chat {
    fn type_char(&mut self, c: char) {
        if !c.is_control()
            && self.draft.len() + self.pending.as_ref().map_or(0, String::len) + c.len_utf8()
                <= 32768
        {
            self.draft.push(c)
        }
    }
    fn update(&mut self, update: Update) {
        match update {
            Update::Online => self.online = true,
            Update::Offline => self.online = false,
            Update::Fault => self.notice = "storage fault".into(),
            Update::Reply(msg) => {
                if msg != "accepted"
                    && let Some(old) = self.pending.take()
                {
                    self.draft.insert_str(0, &old);
                }
                self.pending = None;
                self.notice = match msg.as_str() {
                    "accepted" => String::new(),
                    "unknown" => "Uncertain. Check history before sending again.".into(),
                    _ => msg,
                };
            }
            Update::Page(page) => {
                for row in page.as_array().unwrap() {
                    self.target = row[1].as_str().unwrap().into();
                    self.kind = row[2].as_str().unwrap().into();
                    if matches!(self.notice.as_str(), "busy" | "not running" | "cancelled")
                        && matches!(
                            self.kind.as_str(),
                            "admitted" | "complete" | "failed" | "interrupted"
                        )
                    {
                        self.notice.clear();
                    }
                    let text = safe(row[3].as_str().unwrap());
                    match self.kind.as_str() {
                        "admitted" => self.history.push_str(&format!("\nYou  {text}\n\nSmiddy  ")),
                        "stream.frame" => self.history.push_str(&text),
                        "failed" => self.history.push_str(&format!("\n{text}\n")),
                        "interrupted" | "cancelled" => {
                            self.history.push_str(&format!("\n[{}]\n", self.kind))
                        }
                        "complete" => self.history.push('\n'),
                        _ => (),
                    }
                    if self.history.len() > 1_200_000 {
                        let pos = self.history.ceil_char_boundary(600_000);
                        self.history.drain(..pos);
                    }
                }
            }
        }
    }
    fn draw(&self, f: &mut Frame) {
        let [head, body, editor, hint] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());
        let status = if !self.online {
            "Connecting - check profile or daemon if delayed"
        } else if !self.notice.is_empty() {
            &self.notice
        } else if self.pending.is_some() {
            "Sending"
        } else {
            match self.kind.as_str() {
                "intent" | "stream.frame" | "admitted" => "Replying",
                "interrupted" => "Interrupted - Ctrl+R retry (may cost again)",
                _ => "Ready",
            }
        };
        f.render_widget(
            Line::from(vec![" smiddy  ".cyan().bold(), status.into()]),
            head,
        );
        let width = body.width.max(1) as usize;
        let mut lines = Vec::new();
        let wanted = body.height as usize + self.scroll;
        for line in self.history.split('\n').rev() {
            let mut chunks = Vec::new();
            let (mut begin, mut used) = (0, 0);
            for (i, g) in line.grapheme_indices(true) {
                if used + g.width() > width {
                    chunks.push(&line[begin..i]);
                    begin = i;
                    used = 0
                }
                used += g.width();
            }
            chunks.push(&line[begin..]);
            lines.extend(chunks.into_iter().rev().map(Line::raw));
            if lines.len() >= wanted {
                break;
            }
        }
        let start = lines
            .len()
            .saturating_sub(body.height as usize)
            .min(self.scroll);
        let mut visible: Vec<_> = lines
            .into_iter()
            .skip(start)
            .take(body.height as usize)
            .collect();
        visible.reverse();
        f.render_widget(Paragraph::new(visible), body);
        let sanitized = safe(&self.draft);
        let mut draft = sanitized.as_str();
        let max = editor.width.saturating_sub(3) as usize;
        if draft.width() > max {
            let mut start = draft.len();
            for (i, _) in draft.char_indices().rev() {
                if draft[i..].width() > max {
                    break;
                }
                start = i
            }
            draft = &draft[start..];
        }
        f.render_widget(Line::from(vec!["> ".cyan().bold(), draft.into()]), editor);
        if editor.width > 2 {
            f.set_cursor_position((editor.x + 2 + draft.width() as u16, editor.y))
        }
        let help = if self.shelf.is_empty() {
            " Enter send   Ctrl+C shelve/cancel   Ctrl+Q detach"
        } else {
            " Ctrl+U restore draft   Ctrl+Q detach"
        };
        let help = if trace::enabled() {
            format!("{help}   Ctrl+O inspect")
        } else {
            help.to_owned()
        };
        f.render_widget(help, hint);
    }
}
pub fn run(home: PathBuf) -> Result<()> {
    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        let mut chat = Chat::default();
        let (tx, rx) = mpsc::sync_channel(8);
        terminal.draw(|f| chat.draw(f))?;
        let args = (home.clone(), tx.clone());
        thread::spawn(move || watch(args.0, args.1));
        let mut inspector: Option<inspector::Inspector> = None;
        let mut dirty = false;
        loop {
            for u in rx.try_iter().take(8) {
                if let Some(view) = &mut inspector
                    && matches!(u, Update::Page(_) | Update::Online)
                {
                    view.changed();
                }
                chat.update(u);
                dirty = true
            }
            if let Some(view) = &mut inspector
                && !view.tick(&mut dirty)
            {
                inspector = None;
            }
            if dirty {
                terminal.draw(|f| {
                    if let Some(view) = &mut inspector {
                        view.draw(f)
                    } else {
                        chat.draw(f)
                    }
                })?;
                dirty = false
            }
            if !event::poll(Duration::from_millis(12))? {
                continue;
            }
            dirty = true;
            let k = match event::read()? {
                Event::Key(k) => k,
                Event::Paste(text) if inspector.is_none() => {
                    for c in safe(&text).replace('\n', " ").chars() {
                        chat.type_char(c)
                    }
                    continue;
                }
                _ => continue,
            };
            if k.kind == KeyEventKind::Release {
                continue;
            }
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            let id = || uuid::Uuid::new_v4().to_string();
            let target = chat.target.clone();
            let cmd = match (ctrl, k.code) {
                (true, KeyCode::Char('q')) => return Ok(()),
                (true, KeyCode::Char('o')) if trace::enabled() => {
                    inspector = if inspector.is_none() {
                        Some(inspector::Inspector::open(home.clone()))
                    } else {
                        None
                    };
                    continue;
                }
                (_, code) if inspector.is_some() => {
                    if let Some(view) = &mut inspector {
                        view.key(code);
                    }
                    continue;
                }
                (_, KeyCode::PageUp) => {
                    chat.scroll = chat.scroll.saturating_add(8).min(chat.history.len());
                    continue;
                }
                (_, KeyCode::PageDown) => {
                    chat.scroll = chat.scroll.saturating_sub(8);
                    continue;
                }
                (_, KeyCode::End) => {
                    chat.scroll = 0;
                    continue;
                }
                (false, KeyCode::Char(c)) => {
                    chat.type_char(c);
                    continue;
                }
                _ if chat.pending.is_some() => continue,
                (true, KeyCode::Char('c')) if !chat.draft.is_empty() => {
                    std::mem::swap(&mut chat.shelf, &mut chat.draft);
                    continue;
                }
                (true, KeyCode::Char('u')) => {
                    std::mem::swap(&mut chat.shelf, &mut chat.draft);
                    continue;
                }
                (true, KeyCode::Char('c')) if chat.online => Command::Cancel { target },
                (true, KeyCode::Char('r'))
                    if chat.kind == "interrupted" && chat.online && chat.draft.is_empty() =>
                {
                    Command::Retry { id: id(), target }
                }
                (false, KeyCode::Enter) if chat.online && !chat.draft.trim().is_empty() => {
                    Command::Submit {
                        id: id(),
                        text: std::mem::take(&mut chat.draft),
                        workspace: env::current_dir()?.to_string_lossy().into_owned(),
                    }
                }
                (false, KeyCode::Backspace) => {
                    chat.draft.pop();
                    continue;
                }
                _ => continue,
            };
            chat.pending = Some(match &cmd {
                Command::Submit { text, .. } => text.clone(),
                _ => String::new(),
            });
            chat.notice.clear();
            issue(home.clone(), cmd, tx.clone());
        }
    })();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}
