use std::time::Duration;

use crate::json::Json;
use crate::plan::PlannedCell;
use crate::statistics::Distribution;
use crate::telemetry::TelemetrySample;

pub const CONFIG_SCHEMA_VERSION: u64 = 1;
pub const REPORT_SCHEMA_VERSION: u64 = 1;
pub const PROFILER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MOCK_MARKER_HEADER: &str = "x-inference-profiler-mock";

macro_rules! text_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn parse(text: &str) -> Option<Self> {
                Self::ALL
                    .iter()
                    .copied()
                    .find(|candidate| candidate.as_str() == text)
            }
        }
    };
}
pub(crate) use text_enum;

text_enum!(EvidenceClass {
    Simulated => "simulated",
    Live => "live",
    Unverified => "unverified",
});

text_enum!(FailureKind {
    Connect => "connect",
    Timeout => "timeout",
    HttpStatus => "http_status",
    Protocol => "protocol",
    MalformedResponse => "malformed_response",
    InterruptedStream => "interrupted_stream",
    ApiError => "api_error",
});

text_enum!(CacheMode {
    Cold => "cold",
    Warm => "warm",
});

text_enum!(RequestPhase {
    Warmup => "warmup",
    Measured => "measured",
});

text_enum!(ExperimentStatus {
    Running => "running",
    Completed => "completed",
    Failed => "failed",
});

#[derive(Clone, Debug, PartialEq)]
pub enum Observed<T> {
    Known(T),
    Unknown(String),
}

impl<T> Observed<T> {
    pub fn unknown(reason: &str) -> Self {
        Observed::Unknown(reason.to_string())
    }

    pub fn from_option(value: Option<T>, reason: &str) -> Self {
        match value {
            Some(known) => Observed::Known(known),
            None => Observed::unknown(reason),
        }
    }

    pub fn known(&self) -> Option<&T> {
        match self {
            Observed::Known(value) => Some(value),
            Observed::Unknown(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellSpec {
    pub prompt_words: u32,
    pub completion_budget: u32,
    pub cache_mode: CacheMode,
    pub concurrency: u32,
    pub streaming: bool,
}

impl CellSpec {
    pub fn key(&self) -> String {
        format!(
            "p{}-c{}-{}-n{}-{}",
            self.prompt_words,
            self.completion_budget,
            self.cache_mode.as_str(),
            self.concurrency,
            if self.streaming { "stream" } else { "document" }
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TokenUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cached_prompt_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EngineTimings {
    pub prefill_ms: Option<f64>,
    pub prefill_tokens_per_second: Option<f64>,
    pub decode_ms: Option<f64>,
    pub decode_tokens_per_second: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestFailure {
    pub kind: FailureKind,
    pub detail: String,
}

impl RequestFailure {
    pub fn new(kind: FailureKind, detail: &str) -> Self {
        RequestFailure {
            kind,
            detail: detail.to_string(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedText {
    pub prompt: Option<String>,
    pub visible: Option<String>,
    pub reasoning: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RequestObservation {
    pub failure: Option<RequestFailure>,
    pub simulated_endpoint: bool,
    pub http_status: Option<u16>,
    pub connect_ms: Option<f64>,
    pub ttft_any_ms: Option<f64>,
    pub ttft_visible_ms: Option<f64>,
    pub end_to_end_ms: f64,
    pub observed_decode_tokens_per_second: Option<f64>,
    pub usage: TokenUsage,
    pub timings: EngineTimings,
    pub finish_reason: Option<String>,
    pub visible_characters: u64,
    pub reasoning_characters: u64,
    pub retained: RetainedText,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RequestRecord {
    pub phase: RequestPhase,
    pub sequence: u32,
    pub started_ms: f64,
    pub observation: RequestObservation,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellMeasurement {
    pub plan: PlannedCell,
    pub wall_ms: f64,
    pub requests: Vec<RequestRecord>,
    pub telemetry: Vec<TelemetrySample>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TelemetrySummary {
    pub metric: String,
    pub device: String,
    pub samples: u64,
    pub known_samples: u64,
    pub mean: Observed<f64>,
    pub peak: Observed<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellRecord {
    pub cell_id: i64,
    pub execution_order: u32,
    pub plan: PlannedCell,
    pub wall_ms: f64,
    pub requests: Vec<RequestRecord>,
    pub telemetry: Vec<TelemetrySummary>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExperimentHeader {
    pub experiment_id: i64,
    pub name: String,
    pub config_sha256: String,
    pub profiler_version: String,
    pub declared_evidence: EvidenceClass,
    pub evidence_class: EvidenceClass,
    pub status: ExperimentStatus,
    pub run_nonce: u64,
    pub started_unix_ms: i64,
    pub finished_unix_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExperimentRecord {
    pub header: ExperimentHeader,
    pub configuration: Json,
    pub environment: Json,
    pub cells: Vec<CellRecord>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetricSummary {
    pub metric: &'static str,
    pub unit: &'static str,
    pub value: Observed<Distribution>,
}

pub fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
