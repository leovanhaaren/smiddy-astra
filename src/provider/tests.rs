use super::*;

fn parse(records: &[&str]) -> (Result<bool>, Vec<Value>) {
    let mut frames = vec![];
    let mut stream = Stream::default();
    let mut result = Ok(false);
    for (i, s) in records.iter().enumerate() {
        result = stream.event(s, i as u64, "fixture-credential", &mut |v| {
            frames.extend(v.as_array().unwrap().iter().cloned());
            Ok(())
        });
        if !matches!(result, Ok(false)) {
            break;
        }
    }
    (result, frames)
}
const STOP: &str = r#"{"choices":[{"index":0,"finish_reason":"stop","delta":{}}]}"#;
#[test]
fn no_usage_is_not_zero() {
    let (done, frames) = parse(&[
        r#"{"choices":[{"index":0,"delta":{"content":"ok"}}]}"#,
        STOP,
        "[DONE]",
    ]);
    assert!(done.unwrap());
    assert_eq!(frames.len(), 3);
    assert!(frames.iter().all(|v| v.get("usage").is_none()));
}
#[test]
fn refuses_conflicting_finish_and_content_after_finish() {
    for bad in [
        r#"{"choices":[{"index":0,"finish_reason":"length"}]}"#,
        r#"{"choices":[{"index":0,"delta":{"content":"extra"}}]}"#,
        r#"{"error":{"code":403}}"#,
        "{",
    ] {
        assert!(parse(&[STOP, bad, "[DONE]"]).0.is_err());
    }
}
#[test]
fn rejects_invalid_plans_before_dispatch() {
    for (name, args) in [
        ("read", r#"{"path":"x","limit":null}"#),
        ("read", r#"{"path":"x","offset":0}"#),
        ("bash", r#"{"command":"a","command":"b"}"#),
        ("write", "{}"),
        ("bash", r#"{"command":" "}"#),
    ] {
        assert!(Action::parse(name, args).is_err());
    }
    let mut stream = Stream::default();
    let data = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"id":"test","index":0,"function":{"name":"bash","arguments":"{\"command\":\"echo ok\"}"}}]},"finish_reason":"tool_calls"}]});
    assert!(
        !stream
            .event(&data.to_string(), 1, "fixture-credential", &mut |_| Ok(()))
            .unwrap()
    );
    assert!(
        stream
            .event("[DONE]", 2, "fixture-credential", &mut |_| Ok(()))
            .unwrap()
    );
    assert!(stream.settle(false).is_err());
}

#[test]
fn split_key_in_reasoning_is_not_published() {
    let (result, frames) = parse(&[
        r#"{"choices":[{"index":0,"delta":{"reasoning":"fixture-"}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"content":""}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"reasoning":"credential"}}]}"#,
    ]);
    assert!(result.is_err());
    assert_eq!(frames, vec![json!({"us":2,"omitted":true})]);
}
