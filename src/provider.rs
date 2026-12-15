#[cfg(test)]
mod tests;
use crate::{store::hash, tools::Action};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    OpenRouter,
    Explabs,
    #[serde(rename = "opencode-go")]
    OpenCodeGo,
    Claude,
}

impl Provider {
    pub fn is_default(&self) -> bool {
        *self == Self::OpenRouter
    }
    fn reasoning(self) -> &'static str {
        match self {
            Self::OpenRouter | Self::OpenCodeGo => "reasoning",
            Self::Explabs => "reasoning_content",
            Self::Claude => unreachable!(),
        }
    }
}

pub fn credential(name: &str) -> bool {
    matches!(
        name,
        "OPENROUTER_API_KEY" | "EXPLABS_API_KEY" | "OPENCODE_API_KEY"
    )
}

pub enum Reply {
    GoDenied,
    Answer(Value),
    Plan(Value),
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fragment {
    index: u8,
    id: Option<String>,
    r#type: Option<String>,
    function: Option<Function>,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Function {
    name: Option<String>,
    arguments: Option<String>,
}
#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
}
impl Call {
    fn extend(&mut self, part: Fragment, key: Option<&str>) -> Result<()> {
        ensure!(part.r#type.is_none_or(|t| t == "function"));
        let fun = part.function.unwrap_or_default();
        for (field, next) in [(&mut self.id, part.id), (&mut self.name, fun.name)] {
            if let Some(value) = next {
                ensure!(
                    value.len() <= 256
                        && key.is_none_or(|k| !value.contains(k))
                        && (field.is_empty() || value.is_empty() || value == *field)
                );
                if !value.is_empty() {
                    *field = value;
                }
            }
        }
        if let Some(s) = fun.arguments {
            let from = self
                .args
                .floor_char_boundary(self.args.len().saturating_sub(key.map_or(0, str::len)));
            self.args.push_str(&s);
            ensure!(self.args.len() <= 32768 && key.is_none_or(|k| !self.args[from..].contains(k)));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Route {
    pub name: String,
    pub provider: Provider,
    key: String,
    url: String,
    client: reqwest::Client,
}
impl Route {
    pub fn load(provider: Provider) -> Result<Self> {
        let (name, host, path, variable) = match provider {
            Provider::Claude => {
                return Ok(Self {
                    provider,
                    name: "claude/1".into(),
                    key: String::new(),
                    url: String::new(),
                    client: reqwest::Client::builder().no_proxy().build()?,
                });
            }
            Provider::OpenRouter => (
                "openrouter/v1",
                "openrouter.ai",
                "/api/v1/chat/completions",
                "OPENROUTER_API_KEY",
            ),
            Provider::OpenCodeGo => (
                "opencode-go/v1",
                "opencode.ai",
                "/inference/go/openai/v1/chat/completions",
                "OPENCODE_API_KEY",
            ),
            Provider::Explabs => (
                "explabs/v1",
                "api.experientiallabs.ai",
                "/v1/chat/completions",
                "EXPLABS_API_KEY",
            ),
        };
        let mut builder = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(300));
        let (name, key, url) = if let Ok(port) = env::var("SMIDDY_LOOPBACK_PORT") {
            let port: u16 = port.parse()?;
            let pem = fs::read("loopback.pem")?;
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
            (
                match provider {
                    Provider::OpenRouter => format!("loopback:{port}:{}", hash(&pem)),
                    Provider::Claude => unreachable!(),
                    Provider::Explabs | Provider::OpenCodeGo => {
                        format!("loopback:{name}:{port}:{}", hash(&pem))
                    }
                },
                match provider {
                    Provider::OpenRouter => "fixture-credential",
                    Provider::Explabs => "fixture-explabs",
                    Provider::OpenCodeGo => "fixture-go",
                    Provider::Claude => unreachable!(),
                }
                .into(),
                format!("https://127.0.0.1:{port}{path}"),
            )
        } else {
            (
                name.into(),
                env::var(variable).unwrap_or_default(),
                format!("https://{host}{path}"),
            )
        };
        Ok(Self {
            provider,
            name,
            key,
            url,
            client: builder.build()?,
        })
    }
    pub fn safe(&self, text: &str) -> bool {
        self.provider == Provider::Claude
            || (8..=512).contains(&self.key.len()) && !text.contains(&self.key)
    }
    pub async fn run(
        &self,
        request: Value,
        conversation: Option<&str>,
        start: Instant,
        mut commit: impl FnMut(Value) -> Result<()>,
    ) -> Result<Reply> {
        let offered = request["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let mut post = self.client.post(&self.url).bearer_auth(&self.key);
        if self.provider == Provider::OpenCodeGo {
            post = post
                .header("User-Agent", concat!("smiddy/", env!("CARGO_PKG_VERSION")))
                .header(
                    "x-opencode-session",
                    conversation.ok_or_else(|| anyhow::anyhow!("missing conversation"))?,
                );
        }
        let mut response = post.json(&request).send().await?;
        if self.provider == Provider::OpenCodeGo && response.status() == 403 {
            return Ok(Reply::GoDenied);
        }
        ensure!(response.status() == 200, "request denied");
        let mut stream = Stream::new(self.provider);
        let mut line = vec![];
        let mut data = String::new();
        let mut total = 0;
        loop {
            let next = tokio::select! {biased;
            _=tokio::time::sleep_until(stream.deadline.into()),if !stream.frame.is_empty()=>{stream.flush(&mut commit)?;continue},
            next=response.chunk()=>next?};
            let Some(chunk) = next else {
                stream.flush(&mut commit)?;
                bail!("incomplete")
            };
            total += chunk.len();
            ensure!(total <= 8_000_000);
            for byte in chunk {
                if byte != b'\n' {
                    line.push(byte);
                    ensure!(line.len() <= 65536);
                    continue;
                }
                let field = std::str::from_utf8(&line)?.trim_end_matches('\r');
                if field.is_empty() && !data.is_empty() {
                    let done = stream.event(
                        data.trim(),
                        start.elapsed().as_micros() as u64,
                        &self.key,
                        &mut commit,
                    )?;
                    data.clear();
                    if done {
                        return stream.settle(offered);
                    }
                } else if let Some(value) = field.strip_prefix("data:") {
                    data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    data.push('\n');
                    ensure!(data.len() <= 65536);
                }
                line.clear();
            }
        }
    }
}
pub(crate) struct Stream {
    provider: Provider,
    frame: Vec<Value>,
    pending: Vec<Value>,
    answer: String,
    reason: String,
    calls: BTreeMap<u8, Call>,
    finish: bool,
    deadline: Instant,
    bytes: usize,
    visible: bool,
    masked: bool,
}
impl Default for Stream {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            frame: vec![],
            pending: vec![],
            answer: String::new(),
            reason: String::new(),
            calls: Default::default(),
            finish: false,
            deadline: Instant::now(),
            bytes: 0,
            visible: false,
            masked: false,
        }
    }
}
impl Stream {
    pub fn new(provider: Provider) -> Self {
        Self {
            provider,
            ..Self::default()
        }
    }
    fn settle(self, offered: &[Value]) -> Result<Reply> {
        let mut body = json!({});
        if !self.provider.is_default() && !self.reason.is_empty() {
            body["reasoning_content"] = Value::String(self.reason);
        }
        if self.calls.is_empty() {
            body["text"] = Value::String(self.answer);
            return Ok(Reply::Answer(body));
        }
        let mut ids = HashSet::new();
        let mut calls = vec![];
        for (index, c) in self.calls {
            ensure!(
                index as usize == calls.len()
                    && !c.id.trim().is_empty()
                    && ids.insert(c.id.clone())
            );
            ensure!(offered.iter().any(|t| t["function"]["name"] == c.name));
            Action::parse(&c.name, &c.args)?;
            calls.push(
                json!({"type":"function","id":c.id,"function":{"name":c.name,"arguments":c.args}}),
            );
        }
        body["role"] = json!("assistant");
        body["content"] = Value::String(self.answer);
        body["tool_calls"] = Value::Array(calls);
        Ok(Reply::Plan(body))
    }
    fn flush(&mut self, commit: &mut impl FnMut(Value) -> Result<()>) -> Result<()> {
        if !self.frame.is_empty() {
            commit(Value::Array(std::mem::take(&mut self.frame)))?;
            self.bytes = 0;
        }
        Ok(())
    }
    fn event(
        &mut self,
        data: &str,
        us: u64,
        key: &str,
        commit: &mut impl FnMut(Value) -> Result<()>,
    ) -> Result<bool> {
        let done = data == "[DONE]";
        let mut item = json!({"us":us});
        if done {
            ensure!(self.finish);
            item["done"] = json!(true)
        } else {
            let v: Value = serde_json::from_str(data)?;
            ensure!(v["error"].is_null());
            let choices = v["choices"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("choices"))?;
            ensure!(choices.len() <= 1);
            if let Some(c) = choices.first() {
                let d = &c["delta"];
                ensure!(
                    c["index"] == 0
                        && c["error"].is_null()
                        && c["message"].is_null()
                        && !matches!(
                            c["native_finish_reason"].as_str(),
                            Some("error" | "length" | "content_filter" | "max_tokens")
                        )
                        && d["error"].is_null()
                        && (d.is_object() || d.is_null())
                        && d["refusal"].is_null()
                        && (d["role"].is_null() || d["role"] == "assistant")
                        && d["function_call"].is_null()
                );
                for (field, out, buf) in [
                    ("content", "text", &mut self.answer),
                    (self.provider.reasoning(), "reasoning", &mut self.reason),
                ] {
                    if !d[field].is_null() {
                        let s = d[field].as_str().ok_or_else(|| anyhow::anyhow!("delta"))?;
                        ensure!(!self.finish || s.is_empty());
                        let from = buf.floor_char_boundary(buf.len().saturating_sub(key.len()));
                        buf.push_str(s);
                        self.masked |= buf[from..].contains(key);
                        ensure!(buf.len() <= 512 * 1024);
                        item[out] = json!(s);
                    }
                }
                if !d["tool_calls"].is_null() {
                    let parts: Vec<Fragment> = serde_json::from_value(d["tool_calls"].clone())?;
                    ensure!(!self.finish || parts.is_empty());
                    for part in parts {
                        ensure!(part.index < 16);
                        self.calls
                            .entry(part.index)
                            .or_default()
                            .extend(part, Some(key))?;
                    }
                    item["tool_calls"] = d["tool_calls"].clone();
                }
                if !c["finish_reason"].is_null() {
                    let expected = if self.calls.is_empty() {
                        "stop"
                    } else {
                        "tool_calls"
                    };
                    ensure!(c["finish_reason"] == expected);
                    self.finish = true;
                    item["finish"] = json!(expected);
                }
            }
            if !v["usage"].is_null() {
                for k in ["prompt_tokens", "completion_tokens", "total_tokens"] {
                    if let Some(n) = v["usage"][k].as_u64() {
                        item["usage"][k] = json!(n)
                    }
                }
            }
            ensure!(!choices.is_empty() || item["usage"].is_object());
        }
        self.pending.push(item);
        // Withhold possible credential prefixes even across interleaved empty/usage records.
        if self.masked {
            self.pending.clear();
            self.pending.push(json!({"us":us,"omitted":true}));
        }
        if !self.masked
            && !done
            && (1..key.len()).any(|n| {
                [&self.answer, &self.reason]
                    .into_iter()
                    .chain(self.calls.values().map(|c| &c.args))
                    .any(|s| s.as_bytes().ends_with(&key.as_bytes()[..n]))
            })
        {
            ensure!(self.pending.len() < 128);
            return Ok(false);
        }
        self.pack(done, commit)?;
        ensure!(!self.masked, "redacted");
        Ok(done)
    }
    fn pack(&mut self, done: bool, commit: &mut impl FnMut(Value) -> Result<()>) -> Result<()> {
        let first = !self.visible && !self.answer.is_empty();
        self.visible |= first;
        for v in std::mem::take(&mut self.pending) {
            let size = v.to_string().len();
            if self.bytes + size > 65536 {
                self.flush(commit)?
            }
            if self.frame.is_empty() {
                self.deadline = Instant::now() + Duration::from_millis(16)
            }
            self.bytes += size;
            self.frame.push(v);
        }
        if first || done || self.finish || self.masked || Instant::now() >= self.deadline {
            self.flush(commit)?
        }
        Ok(())
    }

    // Offline input is already normalized. Never recreate unrecorded wire bytes or credentials.
    pub fn simulate(
        mut self,
        pieces: Vec<Value>,
        start: Instant,
        offered: &[Value],
        speed: u64,
        mut commit: impl FnMut(Value) -> Result<()>,
    ) -> Result<Option<Reply>> {
        let mut last = 0;
        let mut done = false;
        for piece in pieces {
            let us = piece["us"]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("time"))?;
            ensure!(!done && us >= last && us <= 360_000_000);
            last = us;
            let at = start + Duration::from_micros(us / speed);
            if !self.frame.is_empty() && self.deadline <= at {
                std::thread::sleep(self.deadline.saturating_duration_since(Instant::now()));
                self.flush(&mut commit)?;
            }
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            ensure!(
                piece
                    .as_object()
                    .is_some_and(|obj| obj.keys().all(|k| matches!(
                        k.as_str(),
                        "us" | "finish" | "done" | "usage" | "text" | "reasoning" | "tool_calls"
                    )))
            );
            for field in ["text", "reasoning"] {
                if let Some(value) = piece.get(field) {
                    let text = value.as_str().ok_or_else(|| anyhow::anyhow!("fragment"))?;
                    ensure!(!self.finish || text.is_empty());
                    if field == "text" {
                        self.answer.push_str(text);
                    } else {
                        self.reason.push_str(text);
                    }
                }
            }
            if let Some(parts) = piece.get("tool_calls") {
                let parts: Vec<Fragment> = serde_json::from_value(parts.clone())?;
                ensure!(!self.finish || parts.is_empty());
                for part in parts {
                    ensure!(part.index < 16);
                    self.calls
                        .entry(part.index)
                        .or_default()
                        .extend(part, None)?;
                }
            }
            if piece.get("finish").is_some() {
                ensure!(
                    piece["finish"]
                        == if self.calls.is_empty() {
                            "stop"
                        } else {
                            "tool_calls"
                        }
                );
                self.finish = true;
            }
            if piece.get("done").is_some() {
                ensure!(piece["done"] == true && self.finish);
                done = true;
            }
            self.pending.push(piece);
            self.pack(done, &mut commit)?;
        }
        self.flush(&mut commit)?;
        done.then(|| self.settle(offered)).transpose()
    }
}
