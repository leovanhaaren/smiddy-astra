use super::*;
use crate::{
    provider::Route,
    store::{Admission, Revision, Store, hash},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    fs::File,
    io::Read,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Notify, Semaphore},
    task::{self, AbortHandle},
    time::timeout,
};

struct State {
    db: Store,
    route: Route,
    fault: bool,
    draining: bool,
    jobs: std::collections::HashMap<i64, (AbortHandle, Instant)>,
    generation: String,
    changed: Rc<Notify>,
}
type Shared = Rc<RefCell<State>>;
fn input(path: &str, limit: u64) -> Result<String> {
    let mut s = String::new();
    File::open(path)?.take(limit + 1).read_to_string(&mut s)?;
    ensure!(s.len() as u64 <= limit);
    Ok(s)
}
fn defaults() -> Result<()> {
    fs::create_dir_all("prompts")?;
    for (path, text) in [
        (
            "config.json",
            r#"{"model":"xiaomi/mimo-v2.6-flash","max_tokens":4096,"enabled":false}"#,
        ),
        ("prompts/system.md", "You are a helpful coding assistant.\n"),
    ] {
        match File::create_new(path) {
            Ok(mut f) => std::io::Write::write_all(&mut f, text.as_bytes())?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
fn status(s: &str) -> Value {
    json!({"status":s})
}
fn active(kind: &str) -> bool {
    matches!(kind, "admitted" | "intent" | "stream.frame")
}
impl State {
    fn fault(&mut self) -> Value {
        self.fault = true;
        for (_, (job, _)) in self.jobs.drain() {
            job.abort()
        }
        self.changed.notify_waiters();
        status("storage fault")
    }
    fn metadata_changed(&mut self) {
        self.generation = uuid::Uuid::new_v4().to_string();
        self.changed.notify_waiters();
    }
    fn event(
        &self,
        session: i64,
        turn: &str,
        id: &str,
        kind: &str,
        start: Instant,
        body: Value,
    ) -> Result<()> {
        self.db.append(
            session,
            turn,
            id,
            kind,
            start.elapsed().as_micros() as u64,
            body,
        )?;
        self.changed.notify_waiters();
        Ok(())
    }
    fn start(&mut self, shared: Shared, turn: String, a: Admission) -> Result<()> {
        let start = Instant::now();
        let id = a.id.clone();
        let session = a.session;
        let r = self.db.revision(&a.revision)?;
        let Some(request) = self.db.request(&a, &r)? else {
            return self.event(
                session,
                &turn,
                &id,
                "failed",
                start,
                json!({"text":"History full. Use a fresh profile."}),
            );
        };
        let bytes = serde_json::to_string(&request)?;
        if r.route != self.route.name
            || !self.route.safe(&bytes)
            || !matches!(input("config.json",4096).ok().and_then(|s|serde_json::from_str::<store::Config>(&s).ok()),Some(c) if c.enabled)
        {
            return self.event(
                session,
                &turn,
                &id,
                "failed",
                start,
                json!({"text":"Check route, configuration and credentials."}),
            );
        }
        let intent = json!({"adapter":"chat/1","cutoff":a.cutoff,"history":"complete-by-seq","revision":a.revision,"sha256":hash(bytes.as_bytes())});
        let route = self.route.clone();
        self.event(session, &turn, &id, "intent", start, intent)?;
        let handle = task::spawn_local(async move {
            let result = route
                .run(request, start, |frame| {
                    let mut s = shared.borrow_mut();
                    if s.event(session, &turn, &id, "stream.frame", start, frame)
                        .is_err()
                    {
                        s.fault();
                        bail!("storage")
                    };
                    Ok(())
                })
                .await;
            let mut s = shared.borrow_mut();
            s.jobs.remove(&session);
            if s.fault {
                return;
            }
            let (kind, body) = match result {
                Ok(text) => ("complete", json!({"text":text})),
                Err(_) => (
                    "failed",
                    json!({"text":"Request failed or incomplete. Check access and stream."}),
                ),
            };
            if s.event(session, &turn, &id, kind, start, body).is_err() {
                s.fault();
            }
        });
        self.jobs.insert(session, (handle.abort_handle(), start));
        Ok(())
    }
    fn command(&mut self, shared: Shared, cmd: Command) -> Result<Value> {
        if matches!(cmd, Command::Stop) {
            self.draining = true;
            return Ok(status("stopping"));
        }
        if self.fault {
            return Ok(status("storage fault"));
        }
        if let Command::Trace { cursor } = cmd {
            return if trace::enabled() {
                trace::page(&self.db, cursor)
            } else {
                Ok(status("disabled"))
            };
        }
        if let Command::Watch { after, generation } = cmd {
            let mut out = json!({"rows":self.db.page(after)?});
            if generation != self.generation {
                out["generation"] = json!(self.generation);
                out["sessions"] = json!(self.db.sessions()?);
            }
            return Ok(out);
        }
        if let Command::Seen { session, seq } = cmd {
            if self.db.0.execute("UPDATE sessions SET seen=?2 WHERE id=?1 AND seen<?2 AND EXISTS(SELECT 1 FROM events WHERE session=?1 AND seq=?2 AND kind='complete')",[session,seq])?>0{
                self.metadata_changed();
            }
            return Ok(status("ok"));
        }
        if let Command::Create = cmd {
            if self.draining {
                return Ok(status("busy"));
            }
            if self
                .db
                .0
                .query_row("SELECT max(id) FROM sessions", [], |r| r.get::<_, i64>(0))?
                >= 10000
            {
                return Ok(status("session limit"));
            }
            self.db
                .0
                .execute("INSERT INTO sessions DEFAULT VALUES", [])?;
            self.metadata_changed();
            return Ok(json!({"session":self.db.0.last_insert_rowid()}));
        }
        if let Command::Status { id } = cmd {
            return Ok(status(if self.db.admission(&id)?.is_some() {
                "accepted"
            } else {
                "unknown"
            }));
        }
        let session = match &cmd {
            Command::Submit { session, .. }
            | Command::Retry { session, .. }
            | Command::Cancel { session, .. } => *session,
            _ => unreachable!(),
        };
        if !self
            .db
            .0
            .prepare("SELECT 1 FROM sessions WHERE id=?")?
            .exists([session])?
        {
            return Ok(status("unknown session"));
        }
        let (seq, kind, turn, last) = self.db.last(session)?;
        if let Command::Cancel { target, .. } = cmd {
            if target != last || !active(&kind) {
                return Ok(status("not running"));
            }
            let (handle, start) = self.jobs.remove(&session).unwrap();
            handle.abort();
            self.event(session, &turn, &target, "cancelled", start, json!({}))?;
            return Ok(status("cancelled"));
        }
        let digest = hash(&serde_json::to_vec(&cmd)?);
        let (id, text, workspace, retry) = match cmd {
            Command::Submit {
                id,
                text,
                workspace,
                ..
            } => (id, text, workspace, None),
            Command::Retry { id, target, .. } => (id, String::new(), String::new(), Some(target)),
            _ => unreachable!(),
        };
        if uuid::Uuid::parse_str(&id).is_err() {
            return Ok(status("check credentials or command"));
        }
        if let Some(old) = self.db.admission(&id)? {
            return Ok(status(if old.digest == digest {
                "accepted"
            } else {
                "conflict"
            }));
        }
        if self.draining || active(&kind) {
            return Ok(status("busy"));
        }
        if !self.route.safe(&id) {
            return Ok(status("Check credentials and restart daemon"));
        }
        let Ok(config) =
            input("config.json", 4096).and_then(|s| Ok(serde_json::from_str::<store::Config>(&s)?))
        else {
            return Ok(status("invalid config.json"));
        };
        if !config.enabled {
            return Ok(status("Set enabled in config.json to send"));
        }
        let (turn, text, workspace, cutoff, r) = if let Some(target) = &retry {
            if &last != target || kind != "interrupted" {
                return Ok(status("not interrupted"));
            }
            let old = self.db.admission(target)?.unwrap();
            (
                turn,
                old.text,
                old.workspace,
                old.cutoff,
                self.db.revision(&old.revision)?,
            )
        } else {
            let Ok(system) = input("prompts/system.md", 32768) else {
                return Ok(status("check system prompt"));
            };
            if text.trim().is_empty()
                || text.len() > 32768
                || workspace.len() > 4096
                || !Path::new(&workspace).is_absolute()
                || config.model.is_empty()
                || config.max_tokens == 0
                || config.max_tokens > 65536
            {
                return Ok(status("invalid input"));
            }
            (
                id.clone(),
                text,
                workspace,
                seq,
                Revision {
                    config,
                    system,
                    route: self.route.name.clone(),
                },
            )
        };
        let rev = serde_json::to_string(&r)?;
        if r.route != self.route.name
            || ![&rev, &text, &workspace, &r.system, &r.config.model]
                .into_iter()
                .all(|s| self.route.safe(s))
        {
            return Ok(status("unsafe input or route changed"));
        }
        let a = Admission {
            session,
            id,
            digest,
            revision: hash(rev.as_bytes()),
            text,
            workspace,
            cutoff,
            retry_of: retry,
        };
        self.db.admit(&turn, &a, &rev)?;
        self.start(shared, turn, a)?;
        Ok(status("accepted"))
    }
}
async fn serve(mut socket: UnixStream, state: Shared) -> Result<()> {
    ensure!(socket.peer_cred()?.uid() == uid());
    let hello = json!({"protocol":1,"build":build(),"pid":std::process::id()});
    socket.write_all(format!("{hello}\n").as_bytes()).await?;
    let mut line = String::new();
    BufReader::new((&mut socket).take(256 * 1024))
        .read_line(&mut line)
        .await?;
    ensure!(line.ends_with('\n'));
    #[derive(Deserialize)]
    struct Envelope {
        protocol: u8,
        command: Command,
    }
    let e: Envelope = serde_json::from_str(&line)?;
    ensure!(e.protocol == 1);
    let notify = state.borrow().changed.clone();
    let reply = |cmd| {
        let mut s = state.borrow_mut();
        s.command(state.clone(), cmd).unwrap_or_else(|_| s.fault())
    };
    let mut out = reply(e.command.clone());
    if out["rows"].as_array().is_some_and(Vec::is_empty) && out.get("generation").is_none() {
        let _ = timeout(Duration::from_secs(2), notify.notified()).await;
        out = reply(e.command);
    }
    let line = format!("{out}\n");
    ensure!(line.len() < LIMIT as usize);
    socket.write_all(line.as_bytes()).await?;
    Ok(())
}
async fn listen() -> Result<()> {
    build();
    let socket = Path::new(SOCKET);
    if check_socket(socket)? {
        match timeout(Duration::from_secs(1), UnixStream::connect(socket)).await? {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(socket)?,
            _ => bail!("occupied"),
        }
    }
    defaults()?;
    let db = Store::open()?;
    let route = Route::load()?;
    let sessions = db.sessions()?;
    let shared = Rc::new(RefCell::new(State {
        db,
        route,
        jobs: Default::default(),
        generation: uuid::Uuid::new_v4().to_string(),
        fault: false,
        draining: false,
        changed: Rc::new(Notify::new()),
    }));
    let listener = UnixListener::bind(socket)?;
    for (session, _) in sessions {
        let mut s = shared.borrow_mut();
        let (.., kind, turn, id) = s.db.last(session)?;
        if kind == "admitted" {
            let a = s.db.admission(&id)?.unwrap();
            s.start(shared.clone(), turn, a)?
        } else if active(&kind) {
            s.db.append(
                session,
                &turn,
                &id,
                "interrupted",
                0,
                json!({"restart":true}),
            )?
        }
    }
    let slots = std::sync::Arc::new(Semaphore::new(64));
    loop {
        let permit = slots.clone().acquire_owned().await?;
        tokio::select! {res=listener.accept()=>{
        let (stream,_)=res?;let state=shared.clone();task::spawn_local(async move{let _permit=permit;let _=timeout(Duration::from_secs(5),serve(stream,state)).await;});},
        _=tokio::time::sleep(Duration::from_millis(100))=>{}}
        let s = shared.borrow();
        if s.draining && s.jobs.is_empty() {
            break;
        }
    }
    fs::remove_file(socket)?;
    Ok(())
}
pub fn run() -> Result<()> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open("daemon.lock")?;
    lock.try_lock()?;
    task::LocalSet::new().block_on(
        &tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?,
        listen(),
    )
}
