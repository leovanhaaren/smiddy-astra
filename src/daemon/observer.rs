use super::*;
use std::{collections::VecDeque, process::Stdio, rc::Weak};
use tokio::process::{Child, ChildStdout};

const LINE: u64 = 1024;
const QUEUE: usize = 8;
const DEADLINE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
struct Exit {
    session: i64,
    seq: i64,
    start: Instant,
    code: i64,
}
impl Exit {
    fn outcome(self) -> &'static str {
        if self.code == 0 { "pass" } else { "fail" }
    }
}

#[derive(Default)]
pub(super) struct Slot {
    mode: Mode,
    pending: VecDeque<Exit>,
}
#[derive(Default)]
enum Mode {
    #[default]
    Off,
    Builtin,
    External(Rc<Notify>, AbortHandle),
    Disconnected,
}
impl Drop for Mode {
    fn drop(&mut self) {
        if let Self::External(_, task) = self {
            task.abort();
        }
    }
}
impl Slot {
    pub(super) fn idle(&self) -> bool {
        self.pending.is_empty()
    }
}

impl State {
    // Called immediately after the result commit, without yielding the writer.
    pub(super) fn observe(&mut self, session: i64, start: Instant, code: i64) -> Result<()> {
        let event = Exit {
            session,
            start,
            code,
            seq: self.db.0.last_insert_rowid(),
        };
        match &self.observer.mode {
            Mode::Off => Ok(()),
            Mode::Builtin => self.note(event, "builtin.test", true),
            Mode::External(ready, _) if self.observer.pending.len() < QUEUE => {
                self.observer.pending.push_back(event);
                ready.notify_one();
                Ok(())
            }
            Mode::External(..) | Mode::Disconnected => {
                self.observer.pending.push_back(event);
                self.disconnect()
            }
        }
    }
    fn disconnect(&mut self) -> Result<()> {
        self.observer.mode = Mode::Off;
        while let Some(event) = self.observer.pending.pop_front() {
            self.note(event, "external.test", false)?;
        }
        Ok(())
    }
    fn note(&self, event: Exit, name: &str, success: bool) -> Result<()> {
        let mut body = json!({"observer":name,"source":event.seq});
        let kind = if success {
            body["outcome"] = json!(event.outcome());
            "observer.annotation"
        } else {
            "observer.gap"
        };
        // A slow observer may finish after another turn. Copy the original address,
        // not the current step, and never advance the runner's state machine.
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_micros() as i64;
        ensure!(self.db.0.execute(
            "INSERT INTO events(version,session,turn,step,attempt,wall_us,offset_us,kind,body)
             SELECT version,session,turn,step,attempt,?,?,?,? FROM events WHERE seq=? AND session=? AND kind='tool.result'",
            rusqlite::params![wall,event.start.elapsed().as_micros() as i64,kind,body.to_string(),event.seq,event.session],
        )? == 1);
        self.changed.notify_waiters();
        Ok(())
    }
}

struct Process {
    child: Child,
    output: BufReader<ChildStdout>,
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}
impl Process {
    async fn start(path: String) -> Result<Self> {
        ensure!(Path::new(&path).is_absolute());
        let mut child = task::spawn_blocking(move || {
            tokio::process::Command::new(path)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .process_group(0)
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        })
        .await??;
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut process = Self { child, output };
        let hello = json!({"version":1,"kinds":["bash.exit"],"line_bytes":LINE,"deadline_ms":1000,"queue":QUEUE});
        ensure!(process.exchange(hello).await? == json!({"version":1,"subscribe":["bash.exit"]}));
        Ok(process)
    }
    async fn exchange(&mut self, request: Value) -> Result<Value> {
        let input = self.child.stdin.as_mut().unwrap();
        input.write_all(format!("{request}\n").as_bytes()).await?;
        let mut line = Vec::new();
        (&mut self.output)
            .take(LINE)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(line.last() == Some(&b'\n'));
        Ok(serde_json::from_slice(&line)?)
    }
    async fn annotate(&mut self, event: Exit) -> Result<()> {
        let Exit {
            session, seq, code, ..
        } = event;
        let reply = self
            .exchange(json!({"kind":"bash.exit","session":session,"seq":seq,"exit":code}))
            .await?;
        ensure!(reply == json!({"session":session,"seq":seq,"outcome":event.outcome()}));
        Ok(())
    }
    async fn run(mut self, state: Weak<RefCell<State>>, ready: Rc<Notify>) {
        let mut last = None;
        loop {
            let Some(shared) = state.upgrade() else {
                return;
            };
            let next = shared.borrow().observer.pending.front().copied();
            let Some(event) = next else {
                tokio::select! {
                    _ = ready.notified() => continue,
                    _ = self.output.fill_buf() => {
                        let mut s = shared.borrow_mut();
                        if !s.observer.idle() {
                            if s.disconnect().is_err() { s.fault(); }
                        } else if let Some(previous) = last {
                            s.observer.mode = Mode::Off;
                            if s.note(previous, "external.test", false).is_err() { s.fault(); }
                        } else {
                            s.observer.mode = Mode::Disconnected;
                        }
                        return;
                    }
                }
            };
            let result = timeout(DEADLINE, self.annotate(event)).await;
            let mut s = shared.borrow_mut();
            if !matches!(result, Ok(Ok(()))) {
                if s.disconnect().is_err() {
                    s.fault();
                }
                return;
            }
            s.observer.pending.pop_front();
            if s.note(event, "external.test", true).is_err() {
                s.fault();
                return;
            }
            last = Some(event);
        }
    }
}

pub(super) async fn configure(shared: &Shared, mode: String) -> Result<()> {
    let loading = shared.borrow().loading.clone();
    ensure!(!loading.replace(true));
    let result = replace(shared, mode).await;
    loading.set(false);
    result
}
async fn replace(shared: &Shared, mode: String) -> Result<()> {
    ensure!(!shared.borrow().draining && !shared.borrow().fault && shared.borrow().observer.idle());
    let candidate = match mode.as_str() {
        "off" => Mode::Off,
        "builtin" => Mode::Builtin,
        _ => {
            let process = timeout(DEADLINE, Process::start(mode)).await??;
            let ready = Rc::new(Notify::new());
            let task = task::spawn_local(process.run(Rc::downgrade(shared), ready.clone()));
            Mode::External(ready, task.abort_handle())
        }
    };
    let mut s = shared.borrow_mut();
    ensure!(s.observer.idle() && !s.draining && !s.fault);
    s.observer.mode = candidate;
    Ok(())
}
