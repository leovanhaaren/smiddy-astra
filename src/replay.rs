use crate::{
    provider::{Reply, Stream},
    store::{Store, hash},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    env,
    path::Path,
    time::{Duration, Instant},
};

fn fragments(body: Value) -> Result<Vec<Value>> {
    let frame: Vec<Value> = serde_json::from_value(body)?;
    ensure!(!frame.is_empty() && frame.iter().all(|v| v.get("omitted").is_none()));
    Ok(frame)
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
    ensure!(!snapshot.prepare("SELECT 1 FROM events WHERE version!=CASE session WHEN 1 THEN 1 ELSE 2 END OR kind NOT IN ('admitted','intent','stream.frame','complete','failed','cancelled','interrupted','unknown','plan','tool.intent','tool.spawn','tool.output','tool.result','observer.annotation','observer.gap')")?.exists([])?);
    let (turn,id,admitted):(String,String,i64)=snapshot.query_row(
        "SELECT turn,attempt,seq FROM events WHERE kind='admitted' AND (?1 IS NULL OR seq=?1) ORDER BY seq DESC LIMIT 1",
        [seq],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let a = source.admission(&id)?.context("admission")?;
    ensure!(a.id == id && a.cutoff < admitted);
    let revision = source.revision(&a.revision)?;
    // Seed with prior history only. Every later request must consume simulated results.
    let mut request = source
        .request_at(&a, &revision, admitted)?
        .context("history")?;
    let mut events = vec![];
    {
        let mut stmt = snapshot.prepare(
            "SELECT seq,kind,body,offset_us FROM events WHERE attempt=? AND seq>? AND kind NOT IN ('observer.annotation','observer.gap') ORDER BY seq",
        )?;
        let mut rows = stmt.query((&id, admitted))?;
        while let Some(row) = rows.next()? {
            let body: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
            ensure!(body.get("omitted").is_none());
            events.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                body,
                row.get::<_, u64>(3)?,
            ));
        }
    }
    snapshot.commit()?;
    drop(source);
    let fresh = Store::init(Connection::open_in_memory()?)?;
    fresh.admit(&turn, &a, &serde_json::to_string(&revision)?)?;
    let append = |kind: &str, us, body| fresh.append(a.session, &turn, &id, kind, us, body);
    let mut through = admitted;
    let mut digests = vec![];
    let mut input = vec![];
    let mut results = 0;
    let mut executing = None;
    let mut planned = false;
    let mut open_request = None;
    let mut settled_at = None;
    let mut terminal = None;
    let start = Instant::now();
    let mut events = events.into_iter().peekable();
    while let Some((seq, kind, body, us)) = events.next() {
        ensure!(terminal.is_none() && us <= 360_000_000);
        let pace = |us| {
            std::thread::sleep(Duration::from_micros(us / speed).saturating_sub(start.elapsed()))
        };
        pace(us);
        match kind.as_str() {
            "intent" if !planned && executing.is_none() => {
                let digest = hash(&serde_json::to_vec(&request)?);
                let mut expected = json!({"adapter":"chat/1","cutoff":a.cutoff,"history":"complete-by-seq","revision":a.revision,"sha256":digest});
                if revision.config.tools {
                    expected["adapter"] = json!("chat/2");
                    expected["turn_through"] = json!(through);
                }
                ensure!(body == expected);
                digests.push(digest);
                open_request = Some(digests.len());
                append(&kind, us, body)?;
                let mut pieces = vec![];
                while let Some((_, _, frame, _)) = events.next_if(|(_, k, ..)| k == "stream.frame")
                {
                    pieces.extend(fragments(frame)?);
                }
                input.extend_from_slice(&pieces);
                let offered = request["tools"].as_array().map_or(&[][..], Vec::as_slice);
                let reply = Stream::new(revision.config.provider).simulate(
                    pieces,
                    start,
                    offered,
                    speed,
                    |frame| append("stream.frame", start.elapsed().as_micros() as u64, frame),
                )?;
                let Some((settlement_seq, kind, body, us)) = events.next() else {
                    break;
                };
                ensure!(us <= 360_000_000);
                pace(us);
                match (kind.as_str(), reply) {
                    ("plan", Some(Reply::Plan(plan))) => {
                        ensure!(body == plan);
                        request["messages"].as_array_mut().unwrap().push(plan);
                        planned = true;
                        open_request = None;
                        settled_at = Some(settlement_seq);
                    }
                    ("complete", Some(Reply::Answer(answer))) => {
                        ensure!(body == answer);
                        terminal = Some(kind.clone());
                    }
                    ("failed" | "cancelled" | "interrupted", _) => terminal = Some(kind.clone()),
                    _ => bail!("settlement"),
                }
                append(&kind, us, body)?;
                continue;
            }
            "tool.intent" if planned && executing.is_none() => {
                let (index, call) = fresh.pending(&turn)?.context("missing plan")?;
                ensure!(
                    body["index"] == index
                        && body["id"] == call["id"]
                        && body["text"] == call["function"]["name"]
                );
                executing = Some((index, call));
            }
            "tool.spawn" | "tool.output" => {
                let (index, call) = executing.as_ref().context("missing intent")?;
                ensure!(body["index"] == *index && call["function"]["name"] == "bash");
            }
            "tool.result" => {
                let (_, call) = executing.take().context("missing intent")?;
                ensure!(body["role"] == "tool" && body["tool_call_id"] == call["id"]);
                let value: Value =
                    serde_json::from_str(body["content"].as_str().context("result")?)?;
                ensure!(value.get("omitted").is_none());
                request["messages"]
                    .as_array_mut()
                    .unwrap()
                    .push(body.clone());
                results += 1;
                through = seq;
                settled_at = Some(seq);
            }
            "failed" | "cancelled" | "interrupted" if executing.is_none() => {
                terminal = Some(kind.clone())
            }
            _ => bail!("order"),
        }
        append(&kind, us, body)?;
        if kind == "tool.result" {
            planned = fresh.pending(&turn)?.is_some();
        }
    }
    ensure!(!digests.is_empty() && executing.is_none());
    if terminal.is_none() {
        append("interrupted", 0, json!({"truncated":true}))?;
    }
    let (_, state, ..) = fresh.last(a.session)?;
    let mut replayed = vec![];
    let mut stmt = fresh
        .0
        .prepare("SELECT body FROM events WHERE kind='stream.frame' ORDER BY seq")?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        replayed.extend(fragments(serde_json::from_str(&row?)?)?);
    }
    ensure!(replayed == input);
    let mut report = json!({"request_sha256":digests[0],"stream_sha256":hash(&serde_json::to_vec(&input)?),"fragments":input.len(),"terminal":state,"failure_after":(state!="complete").then_some(input.len())});
    if revision.config.tools {
        report["requests"] = json!(digests);
        report["simulated_results"] = json!(results);
        if state != "complete" && open_request.is_none() {
            report["failure_after_event"] = json!(settled_at);
        }
        report["failure_request"] = if state == "complete" {
            Value::Null
        } else {
            json!(open_request)
        };
    }
    println!("{report}");
    Ok(())
}
