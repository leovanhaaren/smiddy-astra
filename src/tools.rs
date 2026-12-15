use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, BufReader, Read},
    os::unix::{fs::OpenOptionsExt, process::ExitStatusExt},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

mod change;

const BYTES: usize = 50_000;
const LINES: usize = 2000;
#[derive(Clone, Serialize, Deserialize)]
pub struct Descriptions {
    pub read: String,
    pub bash: String,
    #[serde(default)]
    pub changes: Option<[String; 2]>,
}
impl Descriptions {
    pub fn schemas(&self) -> Value {
        let tool = |name: &str, description: &str, properties: Value, required: &str| json!({"type":"function","function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":[required],"additionalProperties":false}}});
        let mut schemas = vec![
            tool(
                "read",
                &self.read,
                json!({"path":{"type":"string"},"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1,"maximum":LINES}}),
                "path",
            ),
            tool(
                "bash",
                &self.bash,
                json!({"command":{"type":"string"}}),
                "command",
            ),
        ];
        if let Some([edit, write]) = &self.changes {
            schemas.extend(change::schemas(edit, write));
        }
        Value::Array(schemas)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    path: String,
    #[serde(default = "first_line")]
    offset: usize,
    #[serde(default = "max_lines")]
    limit: usize,
}
fn first_line() -> usize {
    1
}
fn max_lines() -> usize {
    LINES
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shell {
    command: String,
}
pub enum Action {
    Read(Page),
    Bash(String),
    Change(change::Change),
}
impl Action {
    pub fn parse(name: &str, args: &str) -> Result<Self> {
        ensure!(args.len() <= 32768);
        let valid = |s: &str| !s.trim().is_empty() && !s.contains('\0');
        match name {
            "read" => {
                let p: Page = serde_json::from_str(args)?;
                ensure!(valid(&p.path) && p.offset > 0 && (1..=LINES).contains(&p.limit));
                Ok(Self::Read(p))
            }
            "bash" => {
                let s: Shell = serde_json::from_str(args)?;
                ensure!(valid(&s.command));
                Ok(Self::Bash(s.command))
            }
            "edit" | "write" => Ok(Self::Change(change::Change::parse(name, args)?)),
            _ => anyhow::bail!("unknown tool"),
        }
    }
}
pub enum Prepared {
    Read(Page),
    Bash(String),
    Change(Box<change::Prepared>),
}
impl Action {
    pub async fn prepare(self, cwd: &Path, intent: &mut Value) -> Result<Prepared> {
        Ok(match self {
            Self::Read(p) => Prepared::Read(p),
            Self::Bash(cmd) => Prepared::Bash(cmd),
            Self::Change(c) => Prepared::Change(Box::new(c.prepare(cwd, intent).await?)),
        })
    }
}
fn read(page: Page, cwd: &Path, mutations: bool) -> Result<Value> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(cwd.join(&page.path))?;
    ensure!(file.metadata()?.is_file());
    if mutations && file.metadata()?.len() <= change::LIMIT {
        let mut bytes = vec![];
        file.take(change::LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= change::LIMIT);
        let mut result = lines(page, bytes.as_slice())?;
        result["sha256"] = json!(crate::store::hash(&bytes));
        return Ok(result);
    }
    lines(page, BufReader::new(file))
}
fn lines(page: Page, mut input: impl BufRead) -> Result<Value> {
    for _ in 1..page.offset {
        if input.skip_until(b'\n')? == 0 {
            break;
        }
    }
    let mut buf = Vec::new();
    for _ in 0..page.limit {
        let left = BYTES - buf.len();
        if left == 0
            || Read::by_ref(&mut input)
                .take(left as u64)
                .read_until(b'\n', &mut buf)?
                == 0
        {
            break;
        }
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    let truncated = text.len() > BYTES || !input.fill_buf()?.is_empty();
    text.truncate(text.floor_char_boundary(BYTES.min(text.len())));
    Ok(json!({"output":text,"truncated":truncated}))
}

// Own the group until the child is reaped. Dropping a cancelled future must stop it too.
struct Group(i32);
impl Drop for Group {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}
pub enum Progress<'a> {
    Spawn(u32),
    Output(&'a [u8]),
}
async fn bash(
    command: String,
    cutoff: i64,
    cwd: &Path,
    extra: &[String],
    notify: impl Fn(Progress<'_>) -> Result<()>,
) -> Result<Value> {
    let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let mut reader = tokio::net::UnixStream::from_std(reader)?;
    let out: std::os::fd::OwnedFd = writer.into();
    let mut cmd = Command::new("/bin/bash");
    cmd.env_clear().env(
        "PATH",
        env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
    );
    for key in ["HOME", "TMPDIR", "LANG"]
        .into_iter()
        .chain(extra.iter().map(String::as_str))
    {
        // Old pinned shell_env lists predate the explabs credential.
        if matches!(key, "EXPLABS_API_KEY" | "OPENROUTER_API_KEY") {
            continue;
        }
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("SMIDDY_HOME", env::current_dir()?)
        .env("SMIDDY_BIN", env::current_exe()?)
        .env("SMIDDY_PREVIOUS", cutoff.to_string())
        .env(
            "SMIDDY_INSPECT",
            if crate::trace::enabled() { "1" } else { "0" },
        );
    let mut child = cmd
        .args(["--noprofile", "--norc", "-c", &command])
        .current_dir(cwd)
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out.try_clone()?))
        .stderr(Stdio::from(out))
        .spawn()?;
    drop(cmd);
    let pid = child.id().unwrap();
    let group = Group(pid as i32);
    notify(Progress::Spawn(pid))?;
    let mut buf = [0; 8192];
    let mut tail = Vec::new();
    let mut truncated = false;
    let run = async {
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            if tail.is_empty() {
                notify(Progress::Output(&buf[..n]))?;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > BYTES {
                tail.drain(..tail.len() - BYTES);
                truncated = true;
            }
        }
        Ok::<_, anyhow::Error>(child.wait().await?)
    };
    let (status, timed_out) = match timeout(Duration::from_secs(120), run).await {
        Ok(result) => {
            let status = result?;
            std::mem::forget(group);
            (status, false)
        }
        Err(_) => {
            drop(group);
            (child.wait().await?, true)
        }
    };
    let text = String::from_utf8_lossy(&tail);
    let from = text
        .rmatch_indices('\n')
        .nth(LINES - 1 + usize::from(text.ends_with('\n')))
        .map_or(0, |(i, _)| i + 1)
        .max(text.ceil_char_boundary(text.len().saturating_sub(BYTES)));
    Ok(
        json!({"output":&text[from..],"truncated":truncated||from>0,"timeout":timed_out,"exit":status.code(),"signal":status.signal()}),
    )
}
pub async fn execute(
    action: Prepared,
    cutoff: i64,
    cwd: &Path,
    extra: &[String],
    mutations: bool,
    notify: impl Fn(Progress<'_>) -> Result<()>,
) -> Result<Value> {
    match action {
        Prepared::Read(page) => {
            let cwd = cwd.to_owned();
            Ok(
                tokio::task::spawn_blocking(move || read(page, &cwd, mutations))
                    .await?
                    .unwrap_or_else(|_| json!({"error":"Cannot read regular file"})),
            )
        }
        Prepared::Change(change) => change.execute().await,
        Prepared::Bash(cmd) => bash(cmd, cutoff, cwd, extra, notify).await,
    }
}
