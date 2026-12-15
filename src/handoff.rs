//! One atomic launch record. Only a writer may change it, except while the
//! lifecycle owner talks to a gated candidate over its private socketpair.
use super::*;
use anyhow::Context;
use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Command as Process, Stdio},
    time::Duration,
};

const RECORD: &str = "handoff.json";
const ABI: &str = "smiddy/1/events-2/observer-1";
#[derive(Serialize, Deserialize, PartialEq, Debug)]
enum Phase {
    Draining,
    Postponed,
    Prepared,
    Testing,
    Trial,
    Active,
    Reverted,
}
#[derive(Serialize, Deserialize)]
struct Target {
    path: PathBuf,
    digest: String,
}
impl Target {
    fn new(path: PathBuf) -> Result<Self> {
        ensure!(path.is_absolute() && path.is_file());
        let mut h = Sha256::new();
        io::copy(&mut File::open(&path)?, &mut h)?;
        Ok(Self {
            path,
            digest: format!("{:x}", h.finalize()),
        })
    }
    fn verify(&self) -> Result<()> {
        ensure!(Self::new(self.path.clone())?.digest == self.digest);
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
struct Record {
    phase: Phase,
    old: Target,
    new: Target,
    note: String,
    backup: String,
    mark: i64,
    prefix: String,
}
fn load(home: &Path) -> Result<Option<Record>> {
    match fs::read(home.join(RECORD)) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn current() -> Result<Record> {
    load(Path::new("."))?.context("no handoff")
}
impl Record {
    fn save(&mut self, phase: Phase) -> Result<()> {
        self.phase = phase;
        let path = format!(".launch-{}", uuid::Uuid::new_v4());
        let mut f = File::create_new(&path)?;
        f.write_all(&serde_json::to_vec(self)?)?;
        f.sync_all()?;
        fs::rename(path, RECORD)?;
        File::open(".")?.sync_all()?;
        Ok(())
    }
    fn target(&self) -> &Target {
        match self.phase {
            Phase::Testing | Phase::Trial | Phase::Active => &self.new,
            _ => &self.old,
        }
    }
    fn verify_log(&self, db: &Connection) -> Result<()> {
        ensure!(prefix(db, self.mark)? == self.prefix);
        Ok(())
    }
}
pub fn status(home: &Path) -> Result<()> {
    let r = load(home)?.context("no handoff")?;
    println!(
        "{:?} {} {}",
        r.phase,
        r.target().digest,
        serde_json::to_string(&r.note)?
    );
    Ok(())
}
pub fn pending(home: &Path) -> bool {
    matches!(
        load(home),
        Ok(Some(Record {
            phase: Phase::Prepared | Phase::Testing | Phase::Trial,
            ..
        }))
    )
}
pub fn matches(home: &Path, hello: &Value) -> Result<bool> {
    if hello["build"] == build() {
        return Ok(true);
    }
    Ok(load(home)?.is_some_and(|r| hello["abi"] == ABI && hello["build"] == r.target().digest))
}
pub fn hello() -> Value {
    serde_json::json!({"protocol":1,"abi":ABI,"build":build(),"pid":std::process::id()})
}
pub fn schedule(target: String, note: String) -> Result<()> {
    ensure!(
        env::var("SMIDDY_HANDOFF").as_deref() == Ok("1")
            && !note.trim().is_empty()
            && note.len() <= 4096
            && !note.chars().any(char::is_control)
    );
    // Keep the rollback target until a trial has stopped cleanly.
    ensure!(!load(Path::new("."))?.is_some_and(|r| r.phase == Phase::Trial));
    let old = Target::new(env::current_exe()?)?;
    ensure!(old.digest == build());
    let new = Target::new(target.into())?;
    ensure!(new.path != old.path && new.digest != old.digest);
    Record {
        old,
        new,
        note,
        phase: Phase::Draining,
        backup: format!("recovery-{}.db", uuid::Uuid::new_v4()),
        mark: 0,
        prefix: String::new(),
    }
    .save(Phase::Draining)
}
pub fn postpone() -> Result<()> {
    current()?.save(Phase::Postponed)
}
fn prefix(db: &Connection, mark: i64) -> Result<String> {
    let mut h = Sha256::new();
    let mut q = db.prepare(
        "SELECT json_array(e.seq,e.version,s.id,e.turn,e.step,e.attempt,e.wall_us,e.offset_us,
                           e.kind,e.body,r.body)
         FROM events e JOIN sessions s ON s.id=e.session
         LEFT JOIN revisions r ON e.kind='admitted' AND r.id=json_extract(e.body,'$.revision')
         WHERE e.seq<=? ORDER BY e.seq",
    )?;
    let mut rows = q.query([mark])?;
    while let Some(row) = rows.next()? {
        h.update(row.get_ref(0)?.as_bytes()?);
        h.update(b"\n");
    }
    Ok(format!("{:x}", h.finalize()))
}
pub fn prepare(db: &Connection) -> Result<()> {
    let mut r = current()?;
    ensure!(r.phase == Phase::Draining);
    ensure!(
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row
            .get::<_, i64>(0))?
            == 0
    );
    r.mark = db.query_row("SELECT coalesce(max(seq),0) FROM events", [], |row| {
        row.get(0)
    })?;
    r.prefix = prefix(db, r.mark)?;
    db.execute("VACUUM INTO ?", [&r.backup])?;
    File::open(&r.backup)?.sync_all()?;
    r.save(Phase::Prepared)
}
fn lock(path: &str) -> Result<File> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    f.try_lock()?;
    Ok(f)
}
fn restart(path: &Path) -> Result<()> {
    Err(Process::new(path).arg("daemon").exec().into())
}
fn start_candidate(r: &mut Record) -> Result<()> {
    r.new.verify()?;
    let (mut control, child) = UnixStream::pair()?;
    control.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut child = Process::new(&r.new.path)
        .arg("candidate")
        .stdin(Stdio::from(OwnedFd::from(child)))
        .spawn()?;
    let ready = (|| -> Result<()> {
        let hello: Value = serde_json::from_reader((&mut control).take(1024))?;
        ensure!(
            hello["protocol"] == 1
                && hello["abi"] == ABI
                && hello["build"] == r.new.digest
                && hello["pid"] == child.id()
        );
        r.save(Phase::Trial)?;
        control.write_all(b"+")?;
        Ok(())
    })();
    if ready.is_err() {
        let _ = child.kill();
        child.wait()?;
    }
    ready
}
// Recovery and admission both wait for the predecessor's explicit permission.
pub fn ready(db: &Connection) -> Result<()> {
    let r = current()?;
    ensure!(r.phase == Phase::Testing && r.new.digest == build());
    r.verify_log(db)?;
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    control.write_all(&serde_json::to_vec(&hello())?)?;
    control.shutdown(std::net::Shutdown::Write)?;
    let mut go = [0];
    control.read_exact(&mut go)?;
    ensure!(go == [b'+']);
    Ok(())
}
pub fn launch(candidate: bool) -> Result<()> {
    let lifecycle = if candidate {
        None
    } else {
        Some(lock("launch.lock")?)
    };
    let mut writer = lock("daemon.lock")?;
    if candidate {
        let r = current()?;
        ensure!(r.phase == Phase::Testing && r.new.digest == build());
    } else if let Some(mut r) = load(Path::new("."))? {
        if r.phase == Phase::Prepared && r.old.digest == build() {
            r.save(Phase::Testing)?;
            drop(writer);
            if start_candidate(&mut r).is_ok() {
                return Ok(());
            }
            writer = lock("daemon.lock")?;
        }
        // An abandoned test or unclean trial always returns to the predecessor.
        if matches!(r.phase, Phase::Testing | Phase::Trial | Phase::Draining) {
            r.save(Phase::Reverted)?;
        }
        let target = r.target();
        target.verify()?;
        if target.digest != build() {
            return restart(&target.path);
        }
        if !r.prefix.is_empty() {
            r.verify_log(&Connection::open_with_flags(
                "events.db",
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?)?;
        }
    }
    drop(lifecycle);
    if daemon::run(candidate)? {
        let r = current()?;
        r.old.verify()?;
        return restart(&r.old.path);
    }
    if candidate {
        let mut r = current()?;
        if r.phase == Phase::Trial {
            r.save(Phase::Active)?;
        }
    }
    drop(writer);
    Ok(())
}
