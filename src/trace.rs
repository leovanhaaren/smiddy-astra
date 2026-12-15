mod closed;
use crate::store::Store;
use anyhow::Result;
pub use closed::run as closed;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub fn enabled() -> bool {
    std::env::var_os("SMIDDY_INSPECT").is_none_or(|v| v != "0")
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Turn,
    Attempt,
    Event,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Cursor {
    pub session: i64,
    pub level: Level,
    pub seq: i64,
    pub forward: bool,
}

// Inclusive keyset seek. Each page contains one immutable event (possibly many chunks).
pub fn page(db: &Store, cursor: Cursor) -> Result<Value> {
    let (cmp, order) = if cursor.forward {
        (">=", "ASC")
    } else {
        ("<=", "DESC")
    };
    let filter = match cursor.level {
        Level::Turn => "AND kind='admitted' AND turn=attempt",
        Level::Attempt => {
            "AND (kind='admitted' OR (step>1 AND kind='intent' AND NOT EXISTS (SELECT 1 FROM events a WHERE a.attempt=events.attempt AND a.kind='admitted' AND a.step=events.step)))"
        }
        Level::Event => "",
    };
    let sql = format!("SELECT seq,version,turn,step,attempt,wall_us,offset_us,kind,
        CASE WHEN kind='plan' THEN json_object('tool_calls',json_extract(body,'$.tool_calls'),'source','stream.frame') WHEN kind='complete' THEN json_object('text_bytes',length(cast(json_extract(body,'$.text') as blob)),'source','stream.frame') ELSE body END
        FROM events WHERE session=? AND seq {cmp} ? {filter} ORDER BY seq {order} LIMIT 1");
    let mut stmt = db.0.prepare(&sql)?;
    let mut rows = stmt.query([cursor.session, cursor.seq])?;
    let Some(row) = rows.next()? else {
        return Ok(Value::Null);
    };
    let kind: String = row.get(7)?;
    let body: Value = serde_json::from_str(&row.get::<_, String>(8)?)?;
    let mut result = json!({
        "session": cursor.session,
        "seq": row.get::<_,i64>(0)?,
        "version": row.get::<_,i64>(1)?,
        "turn": row.get::<_,String>(2)?,
        "step": row.get::<_,i64>(3)?,
        "attempt": row.get::<_,String>(4)?,
        "wall_us": row.get::<_,i64>(5)?,
        "offset_us": row.get::<_,i64>(6)?,
        "kind":kind,
        "body":body
    });
    if kind == "admitted" {
        let revision: Option<String> =
            db.0.query_row(
                "SELECT body FROM revisions WHERE id=?",
                [body["revision"].as_str().unwrap_or_default()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(revision) = revision {
            result["inputs"] = serde_json::from_str(&revision)?;
        }
    }
    Ok(result)
}
