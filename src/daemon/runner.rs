use super::*;
use crate::{
    provider::Reply,
    tools::{Action, Progress},
};

pub(super) struct Runner {
    pub shared: Shared,
    pub turn: String,
    pub a: Admission,
    pub r: Revision,
    pub start: Instant,
}
impl Runner {
    fn event(&self, kind: &str, body: Value) -> Result<()> {
        let mut s = self.shared.borrow_mut();
        ensure!(!s.fault);
        let committed = s.event(
            self.a.session,
            &self.turn,
            &self.a.id,
            kind,
            self.start,
            body,
        );
        if committed.is_err() {
            s.fault();
        }
        committed
    }
    fn fail(&self, text: &str) -> Result<()> {
        self.event("failed", json!({"text":text}))
    }
    pub async fn run(&self) -> Result<()> {
        let route = self.shared.borrow().route.clone();
        let conversation = (route.provider == crate::provider::Provider::OpenCodeGo)
            .then(|| self.shared.borrow().db.conversation(self.a.session))
            .transpose()?;

        loop {
            let (seq, kind, _, id) = self.shared.borrow().db.last(self.a.session)?;
            if id != self.a.id || !active(&kind) || self.shared.borrow().fault {
                return Ok(());
            }
            let switches = input("config.json", 4096)
                .ok()
                .and_then(|s| serde_json::from_str::<store::Config>(&s).ok());
            if route.name != self.r.route
                || !switches.is_some_and(|c| {
                    c.enabled
                        && c.provider == route.provider
                        && c.claude == self.r.config.claude
                        && (!self.r.config.tools
                            || (c.tools && (!self.r.config.mutations || c.mutations)))
                })
            {
                return self.fail("Check route, configuration and credentials.");
            }
            if let Some(policy) = &self.r.config.claude {
                let external = self.shared.borrow().db.external(self.a.session)?;
                return match claude::run(policy, &self.a.text, external, |k, v| self.event(k, v))
                    .await
                {
                    Ok(answer) => self.event("complete", json!({"text":answer})),
                    Err(_) => {
                        let (_, kind, ..) = self.shared.borrow().db.last(self.a.session)?;
                        if uncertain(&kind) {
                            self.event("unknown",json!({"text":"Claude history unavailable or outcome unknown. Check history and workspace. Start a new session."}))
                        } else {
                            self.fail("Check Claude version, login, policy and billing.")
                        }
                    }
                };
            }
            if matches!(kind.as_str(), "plan" | "tool.result") {
                let next = self.shared.borrow().db.pending(&self.turn)?;
                if let Some((index, call)) = next {
                    if !route.safe(&call.to_string()) || self.r.descriptions.is_none() {
                        return self.fail("Unsafe tool plan.");
                    }
                    if !self.execute(&route, index, call).await? {
                        return Ok(());
                    }
                    continue;
                }
            }
            let request = self.shared.borrow().db.request(&self.a, &self.r)?;
            let Some(request) = request else {
                return self.fail("History full. Start a new session.");
            };
            let bytes = serde_json::to_string(&request)?;
            if !route.safe(&bytes) {
                return self.fail("Check route, configuration and credentials.");
            }
            let mut intent = json!({"adapter":"chat/1","cutoff":self.a.cutoff,"history":"complete-by-seq","revision":self.a.revision,"sha256":hash(bytes.as_bytes())});
            if self.r.config.tools {
                intent["adapter"] = json!("chat/2");
                intent["turn_through"] = json!(seq);
            }
            self.event("intent", intent)?;
            match route
                .run(request, conversation.as_deref(), self.start, |frame| {
                    self.event("stream.frame", frame)
                })
                .await
            {
                Ok(Reply::GoDenied) => {
                    return self.fail("OpenCode Go 403. Check key and plan access.");
                }
                Ok(Reply::Answer(body)) => return self.event("complete", body),
                Ok(Reply::Plan(plan)) => self.event("plan", plan)?,
                Err(_) => {
                    return self.fail("Request failed or incomplete. Check access and stream.");
                }
            }
        }
    }
    async fn execute(&self, route: &Route, index: usize, call: Value) -> Result<bool> {
        let name = call["function"]["name"].as_str().unwrap_or_default();
        let args = call["function"]["arguments"].as_str().unwrap_or_default();
        let action = Action::parse(name, args)?;
        let extra = self
            .r
            .config
            .shell_env
            .get(&self.a.workspace)
            .map_or(&[][..], Vec::as_slice);
        let mut intent = json!({"index":index,"id":call["id"],"text":name,"env":extra});
        let action = action
            .prepare(Path::new(&self.a.workspace), &mut intent)
            .await?;
        if !route.safe(&intent.to_string()) {
            self.fail("Unsafe tool plan.")?;
            return Ok(false);
        }
        self.event("tool.intent", intent)?;
        let result = tools::execute(
            action,
            self.a.cutoff,
            Path::new(&self.a.workspace),
            extra,
            self.r.config.mutations,
            |progress| match progress {
                Progress::Spawn(pid) => {
                    let mut info = json!({"index":index,"pgid":pid});
                    if let Ok(boot) = fs::read_to_string("/proc/sys/kernel/random/boot_id") {
                        info["boot"] = json!(boot.trim());
                    }
                    if let Some(ticks) = fs::read_to_string(format!("/proc/{pid}/stat"))
                        .ok()
                        .and_then(|s| {
                            s.rsplit_once(')')?
                                .1
                                .split_whitespace()
                                .nth(19)?
                                .parse::<u64>()
                                .ok()
                        })
                    {
                        info["start_ticks"] = json!(ticks);
                    }
                    self.event("tool.spawn", info)
                }
                Progress::Output(bytes) => {
                    let text = String::from_utf8_lossy(bytes);
                    let body = if route.safe(&text) {
                        json!({"index":index,"preview":text})
                    } else {
                        json!({"index":index,"omitted":true})
                    };
                    self.event("tool.output", body)
                }
            },
        )
        .await;
        let Ok(value) = result else {
            self.event("unknown", unknown())?;
            return Ok(false);
        };
        let mut content = value.to_string();
        if !route.safe(&content) || !route.safe(value["output"].as_str().unwrap_or_default()) {
            content = json!({"omitted":true,"error":"Output redacted"}).to_string();
        }
        self.event(
            "tool.result",
            json!({"role":"tool","tool_call_id":call["id"],"content":content}),
        )?;
        if name == "bash"
            && value["timeout"] == false
            && let Some(exit) = value["exit"].as_i64()
        {
            self.shared
                .borrow_mut()
                .observe(self.a.session, self.start, exit)?;
        }
        Ok(true)
    }
}
