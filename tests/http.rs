use inference_profiler::http::{take_line, ChunkDecoder, Endpoint, Head};

#[test]
fn endpoint_parsing() {
    let endpoint = Endpoint::parse("http://127.0.0.1:8080/v1").unwrap();

    assert_eq!(endpoint.host, "127.0.0.1");
    assert_eq!(endpoint.port, 8080);
}

#[test]
fn reject_unsupported_transport() {
    assert!(Endpoint::parse("https://localhost:8080/v1").is_err());
}

#[test]
fn reject_invalid_endpoint() {
    assert!(Endpoint::parse("not-a-url").is_err());
}

#[test]
fn response_headers() {
    let head = Head::parse(&[
        "HTTP/1.1 200 OK".into(),
        "Content-Length: 5".into(),
        "Content-Type: application/json".into(),
    ])
    .unwrap();

    assert_eq!(head.status(), Some(200));
    assert_eq!(head.content_length(), Some(5));
    assert_eq!(head.header("content-type"), Some("application/json"));
}

#[test]
fn complete_chunk() {
    let mut decoder = ChunkDecoder::new();
    let mut pending = b"5\r\nhello\r\n0\r\n\r\n".to_vec();

    assert_eq!(decoder.decode(&mut pending).unwrap(), b"hello");
    assert!(decoder.is_finished());
}

#[test]
fn fragmented_line() {
    let mut pending = b"hello\r".to_vec();

    assert!(take_line(&mut pending).unwrap().is_none());

    pending.extend_from_slice(b"\n");

    assert_eq!(take_line(&mut pending).unwrap().as_deref(), Some("hello"));
}

#[test]
fn malformed_chunk() {
    let mut decoder = ChunkDecoder::new();
    let mut pending = b"ZZ\r\nhello\r\n".to_vec();

    assert!(decoder.decode(&mut pending).is_err());
}
