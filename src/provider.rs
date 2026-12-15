#[cfg(test)]
mod tests;
use crate::store::hash;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Route {
    pub name: String,
    key: String,
    url: String,
    client: reqwest::Client,
}
impl Route {
    pub fn load() -> Result<Self> {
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
                format!("loopback:{port}:{}", hash(&pem)),
                "fixture-credential".into(),
                format!("https://127.0.0.1:{port}/api/v1/chat/completions"),
            )
        } else {
            (
                "openrouter/v1".into(),
                env::var("OPENROUTER_API_KEY").unwrap_or_default(),
                "https://openrouter.ai/api/v1/chat/completions".into(),
            )
        };
        Ok(Self {
            name,
            key,
            url,
            client: builder.build()?,
        })
    }
    pub fn safe(&self, text: &str) -> bool {
        (8..=512).contains(&self.key.len()) && !text.contains(&self.key)
    }
    pub async fn run(
        &self,
        request: Value,
        start: Instant,
        mut commit: impl FnMut(Value) -> Result<()>,
    ) -> Result<String> {
        let mut response = self
            .client
            .post(&self.url)
            .bearer_auth(&self.key)
            .json(&request)
            .send()
            .await?;
        ensure!(response.status() == 200, "request denied");
        let mut stream = Stream::default();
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
                        return Ok(stream.answer);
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
    frame: Vec<Value>,
    pending: Vec<Value>,
    answer: String,
    reason: String,
    finish: bool,
    deadline: Instant,
    bytes: usize,
    visible: bool,
    masked: bool,
}
impl Default for Stream {
    fn default() -> Self {
        Self {
            frame: vec![],
            pending: vec![],
            answer: String::new(),
            reason: String::new(),
            finish: false,
            deadline: Instant::now(),
            bytes: 0,
            visible: false,
            masked: false,
        }
    }
}
impl Stream {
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
                        && (d.is_object() || d.is_null())
                        && d["tool_calls"].is_null()
                        && d["function_call"].is_null()
                );
                for (field, out, buf) in [
                    ("content", "text", &mut self.answer),
                    ("reasoning", "reasoning", &mut self.reason),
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
                if !c["finish_reason"].is_null() {
                    ensure!(c["finish_reason"] == "stop");
                    self.finish = true;
                    item["finish"] = json!("stop");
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
                    .iter()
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
        speed: u64,
        mut commit: impl FnMut(Value) -> Result<()>,
    ) -> Result<(String, bool)> {
        let start = Instant::now();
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
                        "us" | "finish" | "done" | "usage" | "text" | "reasoning"
                    )))
            );
            for field in ["text", "reasoning"] {
                if let Some(value) = piece.get(field) {
                    let text = value.as_str().ok_or_else(|| anyhow::anyhow!("fragment"))?;
                    ensure!(!self.finish || text.is_empty());
                    if field == "text" {
                        self.answer.push_str(text);
                    }
                }
            }
            if piece.get("finish").is_some() {
                ensure!(piece["finish"] == "stop");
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
        Ok((self.answer, done))
    }
}
