use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "crate::provider::Provider::is_default")]
    pub provider: crate::provider::Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<crate::claude::Policy>,
    pub model: String,
    pub max_tokens: u32,
    pub enabled: bool,
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub mutations: bool,
    #[serde(default)]
    pub shell_env: std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Revision {
    pub config: Config,
    pub system: String,
    pub route: String,
    #[serde(default)]
    pub descriptions: Option<crate::tools::Descriptions>,
}

#[derive(Serialize, Deserialize)]
pub struct Admission {
    #[serde(default = "crate::first")]
    pub session: i64,
    pub id: String,
    pub digest: String,
    pub revision: String,
    pub text: String,
    pub cutoff: i64,
    pub workspace: String,
    pub retry_of: Option<String>,
}

pub struct Store(pub Connection);
impl Store {
    pub fn open() -> Result<Self> {
        let db = Connection::open("events.db")?;
        let mode: String = db.query_row("pragma journal_mode=WAL", [], |r| r.get(0))?;
        ensure!(mode == "wal");
        Self::init(db)
    }
    pub fn init(db: Connection) -> Result<Self> {
        db.execute_batch("PRAGMA synchronous=FULL;
 CREATE TABLE IF NOT EXISTS sessions(id INTEGER PRIMARY KEY,seen INTEGER NOT NULL DEFAULT 0);
 INSERT OR IGNORE INTO sessions(id) VALUES(1);
 CREATE TABLE IF NOT EXISTS revisions(id TEXT PRIMARY KEY,body TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY, version INTEGER NOT NULL DEFAULT 1,
 session INTEGER NOT NULL DEFAULT 1, turn TEXT NOT NULL,step INTEGER NOT NULL DEFAULT 1,
 attempt TEXT NOT NULL,wall_us INTEGER NOT NULL,offset_us INTEGER NOT NULL,kind TEXT NOT NULL,body TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS by_turn ON events(turn,seq);
 CREATE INDEX IF NOT EXISTS trace ON events(attempt,seq);
 CREATE INDEX IF NOT EXISTS turns ON events(seq) WHERE kind='admitted';
 CREATE INDEX IF NOT EXISTS timeline ON events(session,seq);
 CREATE UNIQUE INDEX IF NOT EXISTS admission ON events(attempt) WHERE kind='admitted';
 CREATE UNIQUE INDEX IF NOT EXISTS terminal ON events(attempt) WHERE kind IN ('complete','cancelled','failed','interrupted');")?;
        ensure!(!db.prepare("SELECT 1 FROM events WHERE version!=CASE session WHEN 1 THEN 1 ELSE 2 END OR kind NOT IN ('admitted','intent','stream.frame','complete','failed','cancelled','interrupted','plan','tool.intent','tool.spawn','tool.output','tool.result','unknown','claude.intent','claude.frame','claude.event','claude.use','claude.output','claude.result','observer.annotation','observer.gap')")?.exists([])?);
        Ok(Self(db))
    }
    pub fn sessions(&self) -> Result<Vec<(i64, i64)>> {
        Ok(self
            .0
            .prepare("SELECT id,seen FROM sessions ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
    // Local session numbers repeat across profiles. Hash the immutable first
    // admission instead of sending a local path or a caller-supplied ID.
    pub fn conversation(&self, session: i64) -> Result<String> {
        Ok(self.0.query_row(
            "SELECT wall_us,attempt FROM events WHERE session=? AND kind='admitted' ORDER BY seq LIMIT 1",
            [session],
            |row| {
                let wall: i64 = row.get(0)?;
                let attempt: String = row.get(1)?;
                Ok(hash(format!("{session}:{wall}:{attempt}").as_bytes()))
            },
        )?)
    }
    pub fn external(&self, session: i64) -> Result<Option<String>> {
        Ok(self.0.query_row("SELECT json_extract(body,'$.session_id') FROM events WHERE session=? AND kind='claude.intent' ORDER BY seq DESC LIMIT 1",[session], |r|r.get(0)).optional()?)
    }
    pub fn last(&self, session: i64) -> Result<(i64, String, String, String)> {
        Ok(self
            .0
            .query_row(
                "SELECT seq,kind,turn,attempt FROM events WHERE session=? AND kind NOT IN ('observer.annotation','observer.gap') ORDER BY seq DESC LIMIT 1",
                [session],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .unwrap_or_default())
    }
    pub fn admission(&self, id: &str) -> Result<Option<Admission>> {
        let row: Option<String> = self
            .0
            .query_row(
                "SELECT body FROM events WHERE attempt=? AND kind='admitted'",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.map(|s| serde_json::from_str(&s)).transpose()?)
    }
    pub fn revision(&self, id: &str) -> Result<Revision> {
        let s: String = self
            .0
            .query_row("SELECT body FROM revisions WHERE id=?", [id], |r| r.get(0))?;
        ensure!(hash(s.as_bytes()) == id);
        Ok(serde_json::from_str(&s)?)
    }
    pub fn append(
        &self,
        session: i64,
        turn: &str,
        id: &str,
        kind: &str,
        us: u64,
        body: Value,
    ) -> Result<()> {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64;
        self.0.execute(
            // S1/S2 read one global history. Make them reject profiles with multiple conversations.
            "INSERT INTO events(version,session,turn,attempt,wall_us,offset_us,kind,body,step)
             VALUES(CASE ?1 WHEN 1 THEN 1 ELSE 2 END,?1,?2,?3,?4,?5,?6,?7,
             coalesce((SELECT step+(kind='tool.result' AND ?6='intent') FROM events WHERE turn=?2 AND kind NOT IN ('observer.annotation','observer.gap') ORDER BY seq DESC LIMIT 1),1))",
            params![session,turn, id, wall, us, kind, body.to_string()],
        )?;
        Ok(())
    }
    pub fn admit(&self, turn: &str, a: &Admission, revision: &str) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO revisions VALUES(?,?)",
            params![a.revision, revision],
        )?;
        self.append(a.session, turn, &a.id, "admitted", 0, json!(a))?;
        tx.commit()?;
        Ok(())
    }
    pub fn request(&self, a: &Admission, r: &Revision) -> Result<Option<Value>> {
        self.request_at(a, r, i64::MAX)
    }
    pub fn request_at(&self, a: &Admission, r: &Revision, through: i64) -> Result<Option<Value>> {
        let mut messages = vec![json!({"role":"system","content":r.system})];
        let mut size = r.system.len() + a.text.len();
        let mut q=self.0.prepare("SELECT a.body,c.body,c.turn FROM events c JOIN events a ON a.attempt=c.attempt AND a.kind='admitted' WHERE c.kind='complete' AND c.session=? AND c.seq<=? ORDER BY c.seq")?;
        let mut rows = q.query([a.session, a.cutoff])?;
        while let Some(row) = rows.next()? {
            let past: Admission = serde_json::from_str(&row.get::<_, String>(0)?)?;
            let answer: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
            size += past.text.len() + answer["text"].as_str().unwrap_or_default().len() + 64;
            messages.push(json!({"role":"user","content":past.text}));
            if !self.history(
                &row.get::<_, String>(2)?,
                a.cutoff,
                &mut messages,
                &mut size,
            )? {
                return Ok(None);
            }
            let mut message = json!({"role":"assistant","content":answer["text"]});
            if let Some(reason) = answer.get("reasoning_content") {
                size += reason.to_string().len();
                message["reasoning_content"] = reason.clone();
            }
            messages.push(message);
        }
        messages.push(json!({"role":"user","content":a.text}));
        let turn: String = self.0.query_row(
            "SELECT turn FROM events WHERE attempt=? AND kind='admitted'",
            [&a.id],
            |r| r.get(0),
        )?;
        if !self.history(&turn, through, &mut messages, &mut size)? {
            return Ok(None);
        }
        let mut req = json!({"messages":messages,"model":r.config.model,"max_tokens":r.config.max_tokens,"stream":true});
        if let Some(desc) = &r.descriptions {
            req["tools"] = desc.schemas();
        }
        Ok(Some(req))
    }
    fn history(
        &self,
        turn: &str,
        through: i64,
        messages: &mut Vec<Value>,
        size: &mut usize,
    ) -> Result<bool> {
        let mut q = self.0.prepare(
            "SELECT body FROM events WHERE turn=? AND seq<=? AND kind IN ('plan','tool.result') ORDER BY seq",
        )?;
        let mut rows = q.query(params![turn, through])?;
        while let Some(row) = rows.next()? {
            let s: String = row.get(0)?;
            *size += s.len();
            if *size > 2_000_000 {
                return Ok(false);
            }
            messages.push(serde_json::from_str(&s)?);
        }
        Ok(*size <= 2_000_000)
    }
    pub fn pending(&self, turn: &str) -> Result<Option<(usize, Value)>> {
        let (plan,count):(String,usize)=self.0.query_row("SELECT p.body,(SELECT count(*) FROM events r WHERE r.turn=p.turn AND r.seq>p.seq AND r.kind='tool.result') FROM events p WHERE turn=? AND kind='plan' ORDER BY seq DESC LIMIT 1",[turn],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let plan: Value = serde_json::from_str(&plan)?;
        Ok(plan["tool_calls"]
            .get(count)
            .map(|call| (count, call.clone())))
    }
    // Only the conversation projection crosses this boundary. Never send request inputs or reasoning.
    pub fn page(&self, after: i64) -> Result<Value> {
        let mut q = self.0.prepare(
            "SELECT seq,attempt,kind,body,session FROM events WHERE seq>? ORDER BY seq LIMIT 128",
        )?;
        let mut rows = q.query([after])?;
        let mut page = vec![];
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(2)?;
            let body: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
            let text: String = match kind.as_str() {
                "admitted" | "failed" | "unknown" | "tool.intent" | "claude.frame" => {
                    body["text"].as_str().unwrap_or_default().into()
                }
                "stream.frame" => body
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|v| v["text"].as_str())
                    .collect(),
                _ => String::new(),
            };
            bytes += text.len();
            page.push(json!([
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                if kind.starts_with("claude.") {
                    "stream.frame"
                } else {
                    &kind
                },
                text,
                row.get::<_, i64>(4)?
            ]));
            if bytes >= 32768 {
                break;
            }
        }
        Ok(Value::Array(page))
    }
}
