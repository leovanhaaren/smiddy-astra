use crate::{
    provider::Stream,
    store::{Store, hash},
};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    env,
    path::Path,
    time::{Duration, Instant},
};

fn pieces(db: &Store, id: &str) -> Result<Vec<Value>> {
    let mut stmt = db
        .0
        .prepare("SELECT body FROM events WHERE attempt=? AND kind='stream.frame' ORDER BY seq")?;
    let mut rows = stmt.query([id])?;
    let mut out = vec![];
    while let Some(row) = rows.next()? {
        let frame: Vec<Value> = serde_json::from_str(&row.get::<_, String>(0)?)?;
        ensure!(!frame.is_empty() && frame.iter().all(|v| v.get("omitted").is_none()));
        out.extend(frame);
    }
    Ok(out)
}

pub fn run(home: &Path) -> Result<()> {
    let mut args = env::args().skip(2);
    let speed = args.next().unwrap_or_else(|| "1".into()).parse::<u64>()?;
    let seq = args.next().map(|s| s.parse::<i64>()).transpose()?;
    ensure!(matches!(speed, 1 | 10) && args.next().is_none());
    let source = Store(Connection::open_with_flags(
        home.join("events.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?);
    let snapshot = source.0.unchecked_transaction()?;
    ensure!(!snapshot.prepare("SELECT 1 FROM events WHERE version!=CASE session WHEN 1 THEN 1 ELSE 2 END OR kind NOT IN ('admitted','intent','stream.frame','complete','failed','cancelled','interrupted','unknown','plan','tool.intent','tool.spawn','tool.output','tool.result')")?.exists([])?);
    let (turn,id):(String,String)=snapshot.query_row(
        "SELECT turn,attempt FROM events WHERE kind='admitted' AND (?1 IS NULL OR seq=?1) ORDER BY seq DESC LIMIT 1",
        [seq],|r|Ok((r.get(0)?,r.get(1)?))
    )?;
    let a = source
        .admission(&id)?
        .ok_or_else(|| anyhow::anyhow!("admission"))?;
    ensure!(a.id == id);
    let revision = source.revision(&a.revision)?;
    let request = source
        .request(&a, &revision)?
        .ok_or_else(|| anyhow::anyhow!("history"))?;
    let digest = hash(&serde_json::to_vec(&request)?);
    let intent = json!({"adapter":"chat/1","cutoff":a.cutoff,"history":"complete-by-seq","revision":a.revision,"sha256":digest});
    let mut terminal = None;
    let mut started = false;
    {
        let mut stmt = snapshot
            .prepare("SELECT kind,body,offset_us FROM events WHERE attempt=? ORDER BY seq")?;
        let mut rows = stmt.query([&id])?;
        ensure!(
            rows.next()?
                .ok_or_else(|| anyhow::anyhow!("missing admission"))?
                .get::<_, String>(0)?
                == "admitted"
        );
        while let Some(row) = rows.next()? {
            ensure!(terminal.is_none());
            let kind: String = row.get(0)?;
            match kind.as_str() {
                "intent" if !started => {
                    ensure!(serde_json::from_str::<Value>(&row.get::<_, String>(1)?)? == intent);
                    started = true;
                }
                "stream.frame" if started => (),
                "complete" | "failed" | "cancelled" | "interrupted" if started => {
                    terminal = Some((
                        kind,
                        serde_json::from_str::<Value>(&row.get::<_, String>(1)?)?,
                        row.get::<_, u64>(2)?,
                    ))
                }
                _ => bail!("order"),
            }
        }
    }
    ensure!(started);
    let input = pieces(&source, &id)?;
    snapshot.commit()?;
    drop(source);
    let count = input.len();
    let order = hash(&serde_json::to_vec(&input)?);
    let fresh = Store::init(Connection::open_in_memory()?)?;
    fresh.admit(&turn, &a, &serde_json::to_string(&revision)?)?;
    fresh.append(a.session, &turn, &id, "intent", 0, intent)?;
    let start = Instant::now();
    let (answer, done) = Stream::default().simulate(input, speed, |frame| {
        fresh.append(
            a.session,
            &turn,
            &id,
            "stream.frame",
            start.elapsed().as_micros() as u64,
            frame,
        )
    })?;
    let (kind, body, us) =
        terminal.unwrap_or_else(|| ("interrupted".into(), json!({"truncated":true}), 0));
    ensure!(us <= 360_000_000);
    std::thread::sleep(Duration::from_micros(us / speed).saturating_sub(start.elapsed()));
    if kind == "complete" {
        ensure!(done && body == json!({"text":answer}));
    }
    fresh.append(a.session, &turn, &id, &kind, us, body)?;
    ensure!(hash(&serde_json::to_vec(&pieces(&fresh, &id)?)?) == order);
    let (_, state, ..) = fresh.last(a.session)?;
    println!(
        "{}",
        json!({
            "request_sha256":digest,
            "stream_sha256":order,
            "fragments":count,
            "terminal":state,
            "failure_after":(state!="complete").then_some(count)
        })
    );
    Ok(())
}
