use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::json;

// The terminal sequence is both the address and the inclusive high-water mark.
// Never follow retries or scan forward into the diagnosing turn.
pub fn run(home: &std::path::Path) -> Result<()> {
    let mut args = std::env::args().skip(2);
    let cutoff = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("terminal sequence"))?
        .parse::<i64>()?;
    ensure!(cutoff > 0 && args.next().is_none());
    let db = Connection::open_with_flags(home.join("events.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let snapshot = db.unchecked_transaction()?;
    let attempt:String=snapshot.query_row(
        "SELECT attempt FROM events WHERE seq=? AND kind IN ('failed','complete','cancelled','interrupted','unknown')",
        [cutoff],|r|r.get(0))?;
    let mut stmt=snapshot.prepare(
        "SELECT seq, step, kind, offset_us, CASE WHEN kind IN ('intent','failed','tool.result','tool.intent','unknown','interrupted','cancelled')
         THEN substr(body,1,113) END FROM events INDEXED BY trace
         WHERE attempt=? AND seq<=? AND kind NOT IN ('observer.annotation','observer.gap') ORDER BY seq DESC LIMIT 33")?;
    let mut rows = stmt.query(params![attempt, cutoff])?;
    let mut events = vec![];
    let mut truncated = false;
    while let Some(row) = rows.next()? {
        if events.len() == 32 {
            truncated = true;
            break;
        }
        let mut event = json!({"seq":row.get::<_,i64>(0)?,"step":row.get::<_,i64>(1)?,
            "kind":row.get::<_,String>(2)?,"us":row.get::<_,i64>(3)?});
        if let Some(s) = row.get::<_, Option<String>>(4)? {
            event["preview"] = json!(s.chars().take(112).collect::<String>());
            event["clipped"] = json!(s.chars().count() > 112);
        }
        events.push(event);
    }
    events.reverse();
    let out = json!({"through":cutoff,"truncated":truncated,"events":events}).to_string();
    // JSON already escapes C0. Also escape C1, DEL and Unicode direction controls.
    let mut safe = String::new();
    for c in out.chars() {
        if c.is_ascii_graphic() || c == ' ' {
            safe.push(c)
        } else {
            for u in c.encode_utf16(&mut [0; 2]) {
                safe.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    ensure!(safe.len() < 50_000);
    println!("{safe}");
    Ok(())
}
