use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::contracts::{FailureKind, RequestFailure};

const READ_BUFFER_BYTES: usize = 16 * 1024;
const MAXIMUM_LINE_BYTES: usize = 64 * 1024;
const MAXIMUM_HEADER_LINES: usize = 256;
const MAXIMUM_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub authority: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Endpoint {
    pub fn parse(base_url: &str) -> Result<Self, String> {
        let Some(remainder) = base_url.strip_prefix("http://") else {
            return Err("base_url must use the http:// scheme".to_string());
        };
        let (authority, path) = match remainder.find('/') {
            Some(slash) => (&remainder[..slash], &remainder[slash..]),
            None => (remainder, ""),
        };
        if authority.contains('@') {
            return Err("base_url must not embed credentials".to_string());
        }
        if remainder
            .chars()
            .any(|symbol| symbol.is_control() || symbol.is_whitespace() || "?#".contains(symbol))
        {
            return Err("base_url contains an unsupported character".to_string());
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') || host.ends_with(']') => {
                match port.parse::<u16>() {
                    Ok(number) => (host, number),
                    Err(_) => return Err("base_url has an invalid port".to_string()),
                }
            }
            _ => (authority, 80),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err("base_url has no host".to_string());
        }
        Ok(Endpoint {
            authority: authority.to_string(),
            host: host.to_string(),
            port,
            path: path.trim_end_matches('/').to_string(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: Duration,
    pub idle: Duration,
    pub total: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    Connect(String),
    Timeout(&'static str),
    Interrupted(&'static str),
    Protocol(&'static str),
}

impl From<TransportError> for RequestFailure {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Connect(detail) => RequestFailure::new(FailureKind::Connect, &detail),
            TransportError::Timeout(phase) => RequestFailure::new(FailureKind::Timeout, phase),
            TransportError::Interrupted(phase) => {
                RequestFailure::new(FailureKind::InterruptedStream, phase)
            }
            TransportError::Protocol(detail) => RequestFailure::new(FailureKind::Protocol, detail),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ChunkState {
    Size,
    Data(usize),
    Separator,
    Trailer,
    Finished,
}

#[derive(Debug)]
pub struct ChunkDecoder {
    state: ChunkState,
}

impl ChunkDecoder {
    pub fn new() -> Self {
        ChunkDecoder {
            state: ChunkState::Size,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, ChunkState::Finished)
    }

    pub fn decode(&mut self, pending: &mut Vec<u8>) -> Result<Vec<u8>, &'static str> {
        let mut decoded = Vec::new();
        loop {
            match self.state {
                ChunkState::Size => {
                    let Some(line) = take_line(pending)? else {
                        return Ok(decoded);
                    };
                    let digits = line.split(';').next().unwrap_or("").trim();
                    let Ok(size) = usize::from_str_radix(digits, 16) else {
                        return Err("invalid chunk size");
                    };
                    self.state = if size == 0 {
                        ChunkState::Trailer
                    } else {
                        ChunkState::Data(size)
                    };
                }
                ChunkState::Data(remaining) => {
                    if pending.is_empty() {
                        return Ok(decoded);
                    }
                    let available = remaining.min(pending.len());
                    decoded.extend(pending.drain(..available));
                    self.state = if available == remaining {
                        ChunkState::Separator
                    } else {
                        ChunkState::Data(remaining - available)
                    };
                }
                ChunkState::Separator => {
                    if pending.len() < 2 {
                        return Ok(decoded);
                    }
                    if !pending.starts_with(b"\r\n") {
                        return Err("missing chunk separator");
                    }
                    pending.drain(..2);
                    self.state = ChunkState::Size;
                }
                ChunkState::Trailer => {
                    let Some(line) = take_line(pending)? else {
                        return Ok(decoded);
                    };
                    if line.is_empty() {
                        self.state = ChunkState::Finished;
                    }
                }
                ChunkState::Finished => return Ok(decoded),
            }
        }
    }
}

impl Default for ChunkDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub start_line: String,
    headers: Vec<(String, String)>,
}

impl Head {
    pub fn parse(lines: &[String]) -> Result<Self, &'static str> {
        let Some((start_line, remainder)) = lines.split_first() else {
            return Err("message has no start line");
        };
        let mut headers = Vec::new();
        for line in remainder {
            let Some((name, value)) = line.split_once(':') else {
                return Err("header line has no colon");
            };
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
        Ok(Head {
            start_line: start_line.to_string(),
            headers,
        })
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn status(&self) -> Option<u16> {
        self.start_line
            .strip_prefix("HTTP/1.")?
            .split(' ')
            .nth(1)?
            .parse::<u16>()
            .ok()
    }

    pub fn content_length(&self) -> Option<usize> {
        self.header("content-length")?.parse::<usize>().ok()
    }
}

#[derive(Debug)]
enum Framing {
    Length(usize),
    Chunked(ChunkDecoder),
    UntilClose,
    Complete,
}

#[derive(Debug)]
pub struct Exchange {
    stream: TcpStream,
    pending: Vec<u8>,
    framing: Framing,
    deadline: Instant,
    idle: Duration,
}

impl Exchange {
    pub fn connect(
        endpoint: &Endpoint,
        timeouts: &Timeouts,
        started: Instant,
    ) -> Result<Self, TransportError> {
        let Ok(addresses) = (endpoint.host.as_str(), endpoint.port).to_socket_addrs() else {
            return Err(TransportError::Connect("address_resolution".to_string()));
        };
        let mut failure = TransportError::Connect("no_address".to_string());
        for address in addresses {
            match TcpStream::connect_timeout(&address, timeouts.connect) {
                Ok(stream) => {
                    if stream.set_nodelay(true).is_err() {
                        return Err(TransportError::Connect("socket_option".to_string()));
                    }
                    return Ok(Exchange {
                        stream,
                        pending: Vec::new(),
                        framing: Framing::UntilClose,
                        deadline: started + timeouts.total,
                        idle: timeouts.idle,
                    });
                }
                Err(error) if is_timeout(&error) => failure = TransportError::Timeout("connect"),
                Err(error) => failure = TransportError::Connect(format!("{:?}", error.kind())),
            }
        }
        Err(failure)
    }

    pub fn send(&mut self, message: &str) -> Result<(), TransportError> {
        let allowance = self.remaining("request")?;
        if self.stream.set_write_timeout(Some(allowance)).is_err() {
            return Err(TransportError::Protocol("socket option rejected"));
        }
        self.stream
            .write_all(message.as_bytes())
            .map_err(|error| classify(&error, "request"))
    }

    pub fn read_head(&mut self) -> Result<Head, TransportError> {
        let mut lines: Vec<String> = Vec::new();
        loop {
            match take_line(&mut self.pending).map_err(TransportError::Protocol)? {
                Some(line) if line.is_empty() => break,
                Some(line) => lines.push(line),
                None => {
                    if self.fill("response_head")? == 0 {
                        return Err(TransportError::Interrupted("response_head"));
                    }
                }
            }
            if lines.len() > MAXIMUM_HEADER_LINES {
                return Err(TransportError::Protocol("too many header lines"));
            }
        }
        let head = Head::parse(&lines).map_err(TransportError::Protocol)?;
        let chunked = head
            .header("transfer-encoding")
            .is_some_and(|coding| coding.eq_ignore_ascii_case("chunked"));
        self.framing = if chunked {
            Framing::Chunked(ChunkDecoder::new())
        } else {
            match head.content_length() {
                Some(length) => Framing::Length(length),
                None => Framing::UntilClose,
            }
        };
        Ok(head)
    }

    pub fn next_fragment(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        loop {
            let decoded: Vec<u8> = match &mut self.framing {
                Framing::Complete => return Ok(None),
                Framing::UntilClose => std::mem::take(&mut self.pending),
                Framing::Length(remaining) => {
                    let available = self.pending.len().min(*remaining);
                    *remaining -= available;
                    self.pending.drain(..available).collect()
                }
                Framing::Chunked(decoder) => decoder
                    .decode(&mut self.pending)
                    .map_err(TransportError::Protocol)?,
            };
            let finished = match &self.framing {
                Framing::Length(remaining) => *remaining == 0,
                Framing::Chunked(decoder) => decoder.is_finished(),
                Framing::UntilClose => false,
                Framing::Complete => true,
            };
            let closes_body = matches!(self.framing, Framing::UntilClose);
            if finished {
                self.framing = Framing::Complete;
            }
            if !decoded.is_empty() {
                return Ok(Some(decoded));
            }
            if finished {
                return Ok(None);
            }
            if self.fill("response_body")? == 0 {
                if closes_body {
                    self.framing = Framing::Complete;
                    return Ok(None);
                }
                return Err(TransportError::Interrupted("response_body"));
            }
        }
    }

    pub fn read_document(&mut self) -> Result<Vec<u8>, TransportError> {
        let mut document = Vec::new();
        while let Some(fragment) = self.next_fragment()? {
            document.extend_from_slice(&fragment);
            if document.len() > MAXIMUM_BODY_BYTES {
                return Err(TransportError::Protocol("response body is too large"));
            }
        }
        Ok(document)
    }

    fn remaining(&self, phase: &'static str) -> Result<Duration, TransportError> {
        let now = Instant::now();
        if now < self.deadline {
            Ok(self.deadline - now)
        } else {
            Err(TransportError::Timeout(phase))
        }
    }

    fn fill(&mut self, phase: &'static str) -> Result<usize, TransportError> {
        let mut buffer = [0u8; READ_BUFFER_BYTES];
        loop {
            let allowance = self.remaining(phase)?.min(self.idle);
            if self.stream.set_read_timeout(Some(allowance)).is_err() {
                return Err(TransportError::Protocol("socket option rejected"));
            }
            match self.stream.read(&mut buffer) {
                Ok(count) => {
                    self.pending.extend_from_slice(&buffer[..count]);
                    return Ok(count);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(classify(&error, phase)),
            }
        }
    }
}

pub fn take_line(pending: &mut Vec<u8>) -> Result<Option<String>, &'static str> {
    let Some(end) = pending.iter().position(|byte| *byte == b'\n') else {
        if pending.len() > MAXIMUM_LINE_BYTES {
            return Err("line exceeds the supported length");
        }
        return Ok(None);
    };
    let line: Vec<u8> = pending.drain(..=end).collect();
    match String::from_utf8(line) {
        Ok(text) => Ok(Some(text.trim_end().to_string())),
        Err(_) => Err("line is not UTF-8"),
    }
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn classify(error: &io::Error, phase: &'static str) -> TransportError {
    if is_timeout(error) {
        TransportError::Timeout(phase)
    } else {
        TransportError::Interrupted(phase)
    }
}
