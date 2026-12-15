mod inspector;
mod workspace;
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
use workspace::Workspace;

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
    ensure!(hello["protocol"] == 1 && handoff::matches(home, &hello)?);
    writeln!(reader.get_mut(), "{}", json!({"protocol":1,"command":cmd}))?;
    receive(&mut reader)
}

enum Update {
    Online,
    Page(Value),
    Reply(i64, String),
    Created(Value),
    Offline,
    Fault,
}
fn watch(home: PathBuf, tx: SyncSender<Update>) {
    let mut after = 0;
    let mut generation = String::new();
    let mut online = false;
    let mut launch = true;
    loop {
        if !online
            && send(
                &home,
                &Command::Status { id: String::new() },
                launch || home.join(SOCKET).exists() || handoff::pending(&home),
            )
            .is_ok()
        {
            launch = false;
            online = true;
            if tx.send(Update::Online).is_err() {
                return;
            }
        }
        if online
            && let Ok(page) = send(
                &home,
                &Command::Watch {
                    after,
                    generation: generation.clone(),
                },
                false,
            )
        {
            if let Some(rows) = page["rows"].as_array() {
                if let Some(g) = page["generation"].as_str() {
                    generation = g.into()
                }
                if let Some(row) = rows.last() {
                    after = row[0].as_i64().unwrap()
                }
                if (!rows.is_empty() || page.get("sessions").is_some())
                    && tx.send(Update::Page(page)).is_err()
                {
                    return;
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
fn issue(session: i64, home: PathBuf, cmd: Command, tx: SyncSender<Update>) {
    thread::spawn(move || {
        let mut reply = send(&home, &cmd, false);
        if matches!(cmd, Command::Create) {
            let _ = tx.send(Update::Created(reply.unwrap_or_default()));
            return;
        }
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
        let _ = tx.send(Update::Reply(session, msg.into()));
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
#[derive(Default, Clone)]
struct Transcript {
    text: String,
    turns: Vec<(usize, i64)>,
    answer: Option<(usize, i64)>,
}
#[derive(Default)]
struct Chat {
    filter: String,
    visible_answer: Option<i64>,
    anchor: Option<i64>,
    draft: String,
    shelf: String,
    pending: Option<String>,
    history: Transcript,
    target: String,
    kind: String,
    notice: String,
    seen: i64,
    complete: i64,
    inspector: Option<inspector::Inspector>,
    frozen: Option<Transcript>,
    scroll: usize,
}
#[test]
fn late_cancel_ack_cannot_hide_unknown_effect() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut chat = Chat::default();
    chat.row(&serde_json::json!([
        1,
        "attempt",
        "unknown",
        "Tool outcome unknown. Check workspace."
    ]));
    chat.reply("cancelled".into());
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let frame = terminal
        .draw(|f| chat.draw(f, true, String::new(), false))
        .unwrap();
    let header: String = (0..80).map(|x| frame.buffer[(x, 0)].symbol()).collect();
    assert!(header.contains("Tool outcome unknown"), "{header}");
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
    fn reply(&mut self, msg: String) {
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
    fn row(&mut self, row: &Value) {
        if let Some(view) = &mut self.inspector {
            view.changed()
        }
        if row[2]
            .as_str()
            .is_some_and(|kind| kind.starts_with("observer."))
        {
            return;
        }
        if row[2] == "complete" {
            self.complete = row[0].as_i64().unwrap();
            self.history.answer = Some((self.history.text.len(), self.complete));
        }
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
        let h = &mut self.history;
        match self.kind.as_str() {
            "admitted" => {
                h.turns.push((h.text.len(), row[0].as_i64().unwrap()));
                h.text.push_str(&format!("\nYou  {text}\n\nSmiddy  "))
            }
            "stream.frame" => h.text.push_str(&text),
            "failed" | "unknown" => h.text.push_str(&format!("\n{text}\n")),
            "interrupted" | "cancelled" => h.text.push_str(&format!("\n[{}]\n", self.kind)),
            "complete" => h.text.push('\n'),
            _ => (),
        }
        if h.text.len() > 1_200_000 {
            let pos = h.text.ceil_char_boundary(600_000);
            h.text.drain(..pos);
            let discard = h
                .turns
                .partition_point(|(start, _)| *start <= pos)
                .saturating_sub(1);
            h.turns.drain(..discard);
            for (start, _) in &mut h.turns {
                *start = start.saturating_sub(pos);
            }
            h.answer = h
                .answer
                .and_then(|(end, seq)| end.checked_sub(pos).map(|p| (p, seq)));
        }
    }
    fn navigate(&mut self, code: KeyCode) {
        match code {
            KeyCode::PageUp => {
                let history = self.frozen.get_or_insert_with(|| self.history.clone());
                self.scroll = (self.scroll + 8).min(history.text.len())
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(8);
                if self.scroll == 0 {
                    self.frozen = None;
                }
            }
            KeyCode::End => {
                self.scroll = 0;
                self.frozen = None;
            }
            _ => (),
        }
    }
    fn draw(&mut self, f: &mut Frame, online: bool, info: String, workspace: bool) {
        let [head, body, editor, hint] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());
        let status = if !online {
            "Connecting - check profile or daemon if delayed"
        } else if self.kind == "unknown" {
            "Tool outcome unknown"
        } else if !self.notice.is_empty() {
            &self.notice
        } else if self.pending.is_some() {
            "Sending"
        } else {
            match self.kind.as_str() {
                "intent" | "stream.frame" | "admitted" => "Replying",
                "plan" | "tool.intent" | "tool.spawn" | "tool.output" | "tool.result" => {
                    "Running tools"
                }
                "interrupted" => "Interrupted - Ctrl+R retry (may cost again)",
                _ => "Ready",
            }
        };
        f.render_widget(
            Line::from(vec![
                " smiddy  ".cyan().bold(),
                status.into(),
                info.yellow(),
            ]),
            head,
        );
        self.transcript(f, body);
        self.editor(f, editor, hint, workspace)
    }
    fn transcript(&mut self, f: &mut Frame, mut body: Rect) {
        // Keep one wrap grid across the composer and the narrower detail pane.
        if self.frozen.is_some() {
            if f.area().width >= 100 {
                body.width = body.width.min(f.area().width - 32);
            }
            body.height = body.height.min(f.area().height.saturating_sub(3));
        }
        let width = body.width.max(1) as usize;
        let mut lines = Vec::new();
        let wanted = body.height as usize + self.scroll;
        let history = self.frozen.as_ref().unwrap_or(&self.history);
        let mut offset = history.text.len();
        for line in history.text.rsplit('\n') {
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
            for chunk in chunks.into_iter().rev() {
                let end = offset;
                lines.push((end - chunk.len(), end, Line::raw(chunk)));
                offset = offset.saturating_sub(chunk.len());
            }
            offset = offset.saturating_sub(1);
            if lines.len() >= wanted {
                break;
            }
        }
        let start = lines
            .len()
            .saturating_sub(body.height as usize)
            .min(self.scroll);
        self.scroll = start;
        let bottom = lines.get(start).map_or(0, |l| l.1);
        let top = lines
            .get(
                (start + body.height as usize)
                    .saturating_sub(1)
                    .min(lines.len().saturating_sub(1)),
            )
            .map_or(0, |l| l.0);
        self.visible_answer = history
            .answer
            .filter(|(end, _)| *end >= top && *end <= bottom)
            .map(|(_, seq)| seq);
        self.anchor = self.frozen.as_ref().and_then(|_| {
            history
                .turns
                .iter()
                .rev()
                .find(|(pos, _)| *pos <= top)
                .map(|(_, seq)| *seq)
        });
        let mut visible: Vec<_> = lines
            .into_iter()
            .skip(start)
            .take(body.height as usize)
            .map(|(_, _, line)| line)
            .collect();
        visible.reverse();
        f.render_widget(Paragraph::new(visible), body);
    }
    fn editor(&self, f: &mut Frame, editor: Rect, hint: Rect, workspace: bool) {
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
        let help = if workspace {
            format!("{}  Ctrl+P list", help.replace("   ", "  "))
        } else {
            help
        };
        f.render_widget(help, hint);
    }
}
pub fn run(home: PathBuf) -> Result<()> {
    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        execute!(std::io::stdout(), EnableBracketedPaste)?;
        let mut app = Workspace::new();
        let (tx, rx) = mpsc::sync_channel(8);
        terminal.draw(|f| app.draw(f))?;
        let args = (home.clone(), tx.clone());
        thread::spawn(move || watch(args.0, args.1));

        let mut dirty = false;
        loop {
            for u in rx.try_iter().take(8) {
                app.update(u);
                dirty = true;
            }
            app.tick(&mut dirty);
            if dirty {
                terminal.draw(|f| app.draw(f))?;
                if terminal.size()?.height >= 5 {
                    app.ack(&home);
                }
                dirty = false;
            }
            if !event::poll(Duration::from_millis(12))? {
                continue;
            }
            dirty = true;
            let k = match event::read()? {
                Event::Key(k) => k,
                Event::Paste(text) if app.editing() => {
                    for c in safe(&text).replace('\n', " ").chars() {
                        app.chat().type_char(c)
                    }
                    continue;
                }
                _ => continue,
            };
            if k.kind == KeyEventKind::Release {
                continue;
            }
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl && k.code == KeyCode::Char('q') {
                return Ok(());
            }
            if app.handle(ctrl, k.code, &home, &tx) {
                continue;
            }
            let id = || uuid::Uuid::new_v4().to_string();
            let online = app.online;
            let session = app.active;
            let chat = app.chat();
            let target = chat.target.clone();
            let cmd = match (ctrl, k.code) {
                (false, KeyCode::Char(c)) => {
                    chat.type_char(c);
                    continue;
                }
                (false, KeyCode::Backspace) => {
                    chat.draft.pop();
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
                (true, KeyCode::Char('c')) if online => Command::Cancel { session, target },
                (true, KeyCode::Char('r'))
                    if chat.kind == "interrupted" && online && chat.draft.is_empty() =>
                {
                    Command::Retry {
                        session,
                        id: id(),
                        target,
                    }
                }
                (false, KeyCode::Enter) if online && !chat.draft.trim().is_empty() => {
                    Command::Submit {
                        session,
                        id: id(),
                        text: std::mem::take(&mut chat.draft),
                        workspace: env::current_dir()?.to_string_lossy().into_owned(),
                    }
                }
                _ => continue,
            };
            chat.pending = Some(match &cmd {
                Command::Submit { text, .. } => text.clone(),
                _ => String::new(),
            });
            chat.notice.clear();
            issue(session, home.clone(), cmd, tx.clone());
        }
    })();
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}
