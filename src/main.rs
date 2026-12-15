mod claude;
mod daemon;
mod handoff;
mod provider;
mod replay;
mod store;
mod tools;
mod trace;
mod ui;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::OnceLock,
};

const SOCKET: &str = "agent.sock";
const LIMIT: u64 = 1024 * 1024;
fn build() -> &'static str {
    static BUILD: OnceLock<String> = OnceLock::new();
    BUILD.get_or_init(|| store::hash(&fs::read(env::current_exe().unwrap()).unwrap()))
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
    Create,
    Handoff {
        target: String,
        note: String,
    },
    Observer {
        mode: String,
    },
    Seen {
        session: i64,
        seq: i64,
    },
    Trace {
        cursor: trace::Cursor,
    },
    Watch {
        after: i64,
        generation: String,
    },
    Status {
        id: String,
    },
    Submit {
        #[serde(default = "first", skip_serializing_if = "is_first")]
        session: i64,
        id: String,
        text: String,
        workspace: String,
    },
    Retry {
        #[serde(default = "first", skip_serializing_if = "is_first")]
        session: i64,
        id: String,
        target: String,
    },
    Cancel {
        #[serde(default = "first", skip_serializing_if = "is_first")]
        session: i64,
        target: String,
    },
    Stop,
}
fn first() -> i64 {
    1
}
fn is_first(session: &i64) -> bool {
    *session == 1
}
fn uid() -> u32 {
    unsafe { libc::geteuid() }
}
fn check_socket(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(m.file_type().is_socket() && m.uid() == uid() && m.mode() & 0o077 == 0);
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn profile(create: bool) -> Result<PathBuf> {
    let home = match env::var_os("SMIDDY_HOME") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(env::var("HOME")?).join(".smiddy"),
    };
    ensure!(home.is_absolute() && home.join(SOCKET).as_os_str().len() < 104);
    if create {
        match fs::DirBuilder::new().mode(0o700).create(&home) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    let m = fs::symlink_metadata(&home)?;
    ensure!(m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0);
    let home = home.canonicalize()?;
    for p in home.ancestors().skip(1) {
        let m = p.metadata()?;
        ensure!(
            (m.uid() == uid() || m.uid() == 0) && (m.mode() & 0o022 == 0 || m.mode() & 0o1000 != 0)
        );
    }
    Ok(home)
}
fn run() -> Result<()> {
    unsafe {
        libc::umask(0o077);
    }
    let command = env::args().nth(1);
    let home = profile(!matches!(command.as_deref(), Some("trace" | "replay")))?;
    match command.as_deref() {
        Some("trace") if trace::enabled() => trace::closed(&home),
        Some("daemon" | "candidate") => {
            env::set_current_dir(home)?;
            handoff::launch(command.as_deref() == Some("candidate"))
        }
        Some("handoff") if env::args().len() == 4 => {
            let target = fs::canonicalize(env::args().nth(2).unwrap())?;
            let note = env::args().nth(3).unwrap();
            let cmd = Command::Handoff {
                target: target
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("path"))?
                    .into(),
                note,
            };
            ensure!(ui::send(&home, &cmd, false)?["status"] == "scheduled");
            Ok(())
        }
        Some("handoff") if env::args().len() == 2 => handoff::status(&home),
        Some("replay") if trace::enabled() => replay::run(&home),
        Some("observer") if env::args().len() == 3 => {
            let mode = env::args().nth(2).unwrap();
            let reply = ui::send(&home, &Command::Observer { mode }, false)?;
            ensure!(reply["status"] == "ok");
            Ok(())
        }
        Some("stop") => {
            ensure!(ui::send(&home, &Command::Stop, false)?["status"] == "stopping");
            Ok(())
        }
        None => ui::run(home),
        _ => bail!("usage"),
    }
}
fn main() {
    if run().is_err() {
        match env::args_os().nth(1).as_deref().and_then(|s| s.to_str()) {
            Some("observer") => eprintln!(
                "smiddy observer builtin|/absolute/executable|off: check daemon, pending events and handshake"
            ),
            Some("trace") => eprintln!(
                "smiddy trace TERMINAL_SEQ: use a closed attempt's final event number in an inspectable profile"
            ),
            Some("replay") => eprintln!(
                "smiddy replay [1|10] [ADMISSION_SEQ]: check admission number, inspection settings and replayable history"
            ),
            _ => eprintln!("smiddy: check profile permissions, configuration and daemon state"),
        }
        std::process::exit(1)
    }
}
