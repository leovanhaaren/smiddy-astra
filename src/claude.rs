//! Claude owns history, permission decisions and execution. Only observations leave this module.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    executable: String,
    workspace: String,
    home: String,
    billing: String,
}
impl Policy {
    pub fn trusted(&self, workspace: &str) -> bool {
        self.workspace == workspace
            && self.billing == "subscription-overage-possible"
            && Path::new(&self.executable).is_absolute()
            && Path::new(&self.home).is_absolute()
            && std::env::var("HOME").is_ok_and(|h| h == self.home)
    }
    fn command(&self) -> Command {
        let mut c = Command::new(&self.executable);
        c.current_dir(&self.workspace)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("DISABLE_AUTOUPDATER", "1")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        c
    }
    async fn probe(&self, args: &[&str]) -> Result<String> {
        let mut child = self.command().args(args).spawn()?;
        let mut s = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(16384)
            .read_to_string(&mut s)
            .await?;
        ensure!(s.len() < 16384 && child.wait().await?.success());
        Ok(s)
    }
    async fn check(&self) -> Result<()> {
        ensure!(self.trusted(&self.workspace));
        let cwd = Path::new(&self.workspace);
        ensure!(cwd.canonicalize()? == cwd);
        for dir in cwd.ancestors() {
            for path in [
                ".mcp.json",
                ".claude/settings.json",
                ".claude/settings.local.json",
            ] {
                if dir == Path::new(&self.home) && path == ".claude/settings.json" {
                    continue; // User policy is checked separately below.
                }
                ensure!(!dir.join(path).try_exists()?);
            }
        }
        let settings = Path::new(&self.home).join(".claude/settings.json");
        if settings.try_exists()? {
            let file = std::fs::File::open(settings)?;
            ensure!(file.metadata()?.len() <= 65536);
            let v: Value = serde_json::from_reader(file)?;
            ensure!(
                v.is_object()
                    && ["env", "apiKeyHelper", "hooks", "enabledPlugins"]
                        .iter()
                        .all(|k| v.get(k).is_none())
            );
        }
        let version = self.probe(&["--version"]).await?;
        ensure!(version.trim() == "2.1.341 (Claude Code)");
        let auth: Value = serde_json::from_str(&self.probe(&["auth", "status", "--json"]).await?)?;
        ensure!(
            auth["loggedIn"] == true
                && auth["authMethod"] == "claude.ai"
                && auth["apiProvider"] == "firstParty"
                && auth["apiKeySource"].is_null()
                && matches!(auth["subscriptionType"].as_str(), Some("pro" | "max"))
        );
        Ok(())
    }
}

type Emit<'a> = dyn FnMut(&str, Value) -> Result<()> + 'a;
pub async fn run(
    policy: &Policy,
    prompt: &str,
    resume: Option<String>,
    mut emit: impl FnMut(&str, Value) -> Result<()>,
) -> Result<String> {
    timeout(Duration::from_secs(10), policy.check()).await??;
    let flag = if resume.is_some() {
        "--resume"
    } else {
        "--session-id"
    };
    let id = resume.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    emit(
        "claude.intent",
        json!({"session_id":id,"flag":flag,"version":"2.1.341"}),
    )?;
    timeout(Duration::from_secs(300), async {
        let mut child = policy
            .command()
            .args([
                "-p",
                "--model",
                "haiku",
                "--verbose",
                "--output-format",
                "stream-json",
                "--include-partial-messages",
                "--permission-mode",
                "dontAsk",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--settings",
                r#"{"disableAllHooks":true}"#,
                flag,
                &id,
            ])
            .stdin(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(prompt.as_bytes())
            .await?;
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut stream = Stream::default();
        let mut bytes = 0;
        loop {
            let mut line = String::new();
            let n = (&mut stdout).take(131073).read_line(&mut line).await?;
            if n == 0 {
                break;
            }
            bytes += n;
            ensure!(n <= 131072 && line.ends_with('\n') && bytes <= 8 * 1024 * 1024);
            let v: Value = serde_json::from_str(&line)?;
            ensure!(v["session_id"] == id && !stream.done);
            stream.observe(&v, &mut emit)?;
        }
        ensure!(stream.done && child.wait().await?.success());
        Ok(stream.answer)
    })
    .await?
}

#[derive(Default)]
struct Stream {
    init: bool,
    pending: HashSet<String>,
    seen: HashSet<String>,
    partial: String,
    answer: String,
    done: bool,
}
impl Stream {
    fn text(&mut self, text: &str, emit: &mut Emit) -> Result<()> {
        if !text.is_empty() {
            self.answer.push_str(text);
            emit("claude.frame", json!({"text":text}))?;
        }
        Ok(())
    }
    fn observe(&mut self, v: &Value, emit: &mut Emit) -> Result<()> {
        let kind = v["type"].as_str().context("missing type")?;
        if kind == "system" && v["subtype"] == "init" {
            ensure!(
                !self.init
                    && v["permissionMode"] == "dontAsk"
                    && v["mcp_servers"].as_array().is_some_and(Vec::is_empty)
            );
            self.init = true;
            return emit("claude.event", json!({"init":true,"model":v["model"]}));
        }
        ensure!(self.init);
        match kind {
            "stream_event" => {
                let e = &v["event"];
                let delta = &e["delta"];
                if delta["type"] == "text_delta" {
                    let text = delta["text"].as_str().context("delta")?;
                    self.partial.push_str(text);
                    return self.text(text, emit);
                }
                emit(
                    "claude.event",
                    json!({"event":e["type"],"index":e["index"],"delta":delta["type"],"partial_json":delta["partial_json"]}),
                )?;
            }
            "assistant" | "user" => {
                for block in v["message"]["content"].as_array().context("blocks")? {
                    match (kind, block["type"].as_str()) {
                        ("assistant", Some("text")) => {
                            let full = block["text"].as_str().context("text")?;
                            if self.partial.starts_with(full) {
                                self.partial.drain(..full.len());
                                continue;
                            }
                            let suffix = full
                                .strip_prefix(&self.partial)
                                .context("divergent stream")?;
                            self.text(suffix, emit)?;
                            self.partial.clear();
                        }
                        ("assistant", Some("tool_use")) => {
                            let id = block["id"].as_str().context("use id")?;
                            ensure!(!id.is_empty() && self.seen.insert(id.into()));
                            self.pending.insert(id.into());
                            emit("claude.use", block.clone())?;
                        }
                        ("user", Some("tool_result")) => {
                            let id = block["tool_use_id"].as_str().context("result id")?;
                            ensure!(self.pending.remove(id));
                            emit("claude.output", block.clone())?;
                        }
                        _ => emit("claude.event", json!({"opaque":block["type"]}))?,
                    }
                }
            }
            "rate_limit_event" => {
                let rate = &v["rate_limit_info"];
                emit("claude.event", json!({"rate":rate}))?;
                if rate["isUsingOverage"] == true || rate["is_using_overage"] == true {
                    self.text("\nClaude reports overage. Check billing.\n", emit)?;
                    anyhow::bail!("overage");
                }
            }
            "result" => {
                emit(
                    "claude.result",
                    json!({"subtype":v["subtype"],"is_error":v["is_error"],"usage":v["usage"],"cost_usd":v["total_cost_usd"],"denials":v["permission_denials"],"duration_ms":v["duration_ms"]}),
                )?;
                ensure!(
                    v["subtype"] == "success"
                        && v["is_error"] == false
                        && self.pending.is_empty()
                        && self.partial.is_empty()
                );
                if self.answer.is_empty() {
                    self.text(v["result"].as_str().context("result")?, emit)?;
                }
                if let Some(denials) = v["permission_denials"].as_array().filter(|d| !d.is_empty())
                {
                    for d in denials {
                        ensure!(
                            self.seen
                                .contains(d["tool_use_id"].as_str().context("denial")?)
                        );
                    }
                    self.text("\nClaude denied a tool request.", emit)?;
                }
                self.done = true;
            }
            _ => emit("claude.event", json!({"opaque":kind}))?,
        }
        Ok(())
    }
}
