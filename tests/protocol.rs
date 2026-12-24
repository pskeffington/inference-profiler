use inference_profiler::json::Json;
use inference_profiler::reasoning::{ReasoningSeparator, ReasoningTags};
use inference_profiler::sse::SseDecoder;

#[test]
fn json_nested_values() {
    let value = Json::parse(r#"{"usage":{"tokens":42},"stream":true}"#).unwrap();

    assert_eq!(
        value.at(&["usage", "tokens"]).and_then(Json::as_u64),
        Some(42)
    );
    assert_eq!(value.get("stream").and_then(Json::as_bool), Some(true));
}

#[test]
fn json_roundtrip() {
    let source = r#"{"text":"hello\nworld","items":[1,2,3]}"#;
    let value = Json::parse(source).unwrap();
    let rendered = value.to_pretty_string();

    assert_eq!(Json::parse(&rendered).unwrap().to_pretty_string(), rendered);
}

#[test]
fn json_rejects_invalid_input() {
    for input in ["{", "[1,", "true false", r#"{"x":}"#] {
        assert!(Json::parse(input).is_err(), "{input}");
    }
}

#[test]
fn json_unicode() {
    let value = Json::parse(r#""\u0041""#).unwrap();
    assert_eq!(value.as_str(), Some("A"));
}

#[test]
fn sse_complete_event() {
    let mut decoder = SseDecoder::default();
    let events = decoder.push(b"data: hello\n\n").unwrap();
    assert_eq!(events, vec!["hello"]);
}

#[test]
fn sse_fragmented_event() {
    let mut decoder = SseDecoder::default();

    assert!(decoder.push(b"data: hel").unwrap().is_empty());
    assert!(decoder.has_partial_event());

    let events = decoder.push(b"lo\n\n").unwrap();
    assert_eq!(events, vec!["hello"]);
    assert!(!decoder.has_partial_event());
}

#[test]
fn sse_multiple_events() {
    let mut decoder = SseDecoder::default();
    let events = decoder.push(b"data: first\n\ndata: second\n\n").unwrap();

    assert_eq!(events, vec!["first", "second"]);
}

#[test]
fn reasoning_separation() {
    let mut separator = ReasoningSeparator::new(ReasoningTags {
        open: "<think>".into(),
        close: "</think>".into(),
        starts_open: false,
    });

    let first = separator.push("<think>analysis</think>answer");
    let last = separator.finish();

    assert_eq!(first.reasoning + &last.reasoning, "analysis");
    assert_eq!(first.visible + &last.visible, "answer");
}
