use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::contracts::{text_enum, CacheMode, CellSpec, EvidenceClass, CONFIG_SCHEMA_VERSION};
use crate::digest::sha256_hex;
use crate::error::ProfilerError;
use crate::http::{Endpoint, Timeouts};
use crate::json::Json;
use crate::reasoning::ReasoningTags;

const RESERVED_BODY_FIELDS: [&str; 4] = ["model", "messages", "stream", "stream_options"];

text_enum!(DesignKind {
    OneFactorAtATime => "one_factor_at_a_time",
    FullFactorial => "full_factorial",
});

text_enum!(CellOrder {
    Declared => "declared",
    Randomized => "randomized",
});

text_enum!(CollectorKind {
    HostCpu => "host_cpu",
    HostMemory => "host_memory",
    ServerProcess => "server_process",
    NvidiaSmi => "nvidia_smi",
    AmdgpuSysfs => "amdgpu_sysfs",
});

#[derive(Clone, Debug, PartialEq)]
pub struct ExperimentConfig {
    pub name: String,
    pub declared_evidence: EvidenceClass,
    pub target: TargetConfig,
    pub reasoning: ReasoningTags,
    pub timeouts: Timeouts,
    pub workload: WorkloadConfig,
    pub telemetry: TelemetryConfig,
    pub retention: RetentionConfig,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TargetConfig {
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub completion_limit_field: String,
    pub extra_body: BTreeMap<String, Json>,
    pub runtime_parameters: BTreeMap<String, Json>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkloadConfig {
    pub design: DesignKind,
    pub order: CellOrder,
    pub seed: u64,
    pub requests_per_cell: u32,
    pub warmup_requests: u32,
    pub cooldown: Duration,
    pub baseline: CellSpec,
    pub factors: FactorLevels,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FactorLevels {
    pub prompt_words: Vec<u32>,
    pub completion_budget: Vec<u32>,
    pub cache_mode: Vec<CacheMode>,
    pub concurrency: Vec<u32>,
    pub streaming: Vec<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetryConfig {
    pub interval: Duration,
    pub collectors: Vec<CollectorKind>,
    pub server_pid: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionConfig {
    pub prompt_text: bool,
    pub visible_text: bool,
    pub reasoning_text: bool,
}

impl ExperimentConfig {
    pub fn load(path: &Path) -> Result<Self, ProfilerError> {
        let text = fs::read_to_string(path).map_err(|source| ProfilerError::Io {
            context: format!("reading {}", path.display()),
            source,
        })?;
        ExperimentConfig::from_json(&Json::parse(&text)?)
    }

    pub fn from_json(document: &Json) -> Result<Self, ProfilerError> {
        let root = Section::open(
            document,
            "config",
            &[
                "schema_version",
                "name",
                "declared_evidence",
                "target",
                "reasoning",
                "timeouts_ms",
                "workload",
                "telemetry",
                "retention",
            ],
        )?;
        if root.unsigned("schema_version", None)? != CONFIG_SCHEMA_VERSION {
            return Err(root.reject("schema_version", "unsupported schema version"));
        }
        let config = ExperimentConfig {
            name: root.text("name", None)?,
            declared_evidence: root.choice("declared_evidence", None, EvidenceClass::parse)?,
            target: read_target(&root)?,
            reasoning: read_reasoning(&root)?,
            timeouts: read_timeouts(&root)?,
            workload: read_workload(&root)?,
            telemetry: read_telemetry(&root)?,
            retention: read_retention(&root)?,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("schema_version", CONFIG_SCHEMA_VERSION.into()),
            ("name", self.name.as_str().into()),
            ("declared_evidence", self.declared_evidence.as_str().into()),
            (
                "target",
                Json::object(vec![
                    ("base_url", self.target.base_url.as_str().into()),
                    ("model", self.target.model.as_str().into()),
                    ("api_key_env", self.target.api_key_env.clone().into()),
                    (
                        "completion_limit_field",
                        self.target.completion_limit_field.as_str().into(),
                    ),
                    ("extra_body", Json::Object(self.target.extra_body.clone())),
                    (
                        "runtime_parameters",
                        Json::Object(self.target.runtime_parameters.clone()),
                    ),
                ]),
            ),
            (
                "reasoning",
                Json::object(vec![
                    ("open_tag", self.reasoning.open.as_str().into()),
                    ("close_tag", self.reasoning.close.as_str().into()),
                    ("starts_open", self.reasoning.starts_open.into()),
                ]),
            ),
            (
                "timeouts_ms",
                Json::object(vec![
                    ("connect", whole_milliseconds(self.timeouts.connect)),
                    ("idle", whole_milliseconds(self.timeouts.idle)),
                    ("total", whole_milliseconds(self.timeouts.total)),
                ]),
            ),
            ("workload", self.workload.to_json()),
            (
                "telemetry",
                Json::object(vec![
                    ("interval_ms", whole_milliseconds(self.telemetry.interval)),
                    (
                        "collectors",
                        names(&self.telemetry.collectors, CollectorKind::as_str),
                    ),
                    ("server_pid", self.telemetry.server_pid.into()),
                ]),
            ),
            (
                "retention",
                Json::object(vec![
                    ("prompt_text", self.retention.prompt_text.into()),
                    ("visible_text", self.retention.visible_text.into()),
                    ("reasoning_text", self.retention.reasoning_text.into()),
                ]),
            ),
        ])
    }

    pub fn fingerprint(&self) -> String {
        sha256_hex(self.to_json().to_string().as_bytes())
    }

    fn validate(&self) -> Result<(), ProfilerError> {
        if self.name.trim().is_empty() {
            return Err(invalid("config.name", "must not be blank"));
        }
        if self.declared_evidence == EvidenceClass::Unverified {
            return Err(invalid(
                "config.declared_evidence",
                "must be simulated or live",
            ));
        }
        if let Err(detail) = Endpoint::parse(&self.target.base_url) {
            return Err(invalid("config.target.base_url", &detail));
        }
        let controlled_fields = RESERVED_BODY_FIELDS
            .iter()
            .copied()
            .chain([self.target.completion_limit_field.as_str()]);
        for field in controlled_fields {
            if self.target.extra_body.contains_key(field) {
                return Err(invalid(
                    &format!("config.target.extra_body.{field}"),
                    "field is controlled by the profiler",
                ));
            }
        }
        if self.reasoning.open.is_empty() || self.reasoning.close.is_empty() {
            return Err(invalid("config.reasoning", "tags must not be empty"));
        }
        if self.workload.uses_warm_cache() && self.workload.warmup_requests == 0 {
            return Err(invalid(
                "config.workload.warmup_requests",
                "warm cells require at least one warm-up request",
            ));
        }
        let monitors_server = self
            .telemetry
            .collectors
            .contains(&CollectorKind::ServerProcess);
        if monitors_server && self.telemetry.server_pid.is_none() {
            return Err(invalid(
                "config.telemetry.server_pid",
                "the server_process collector requires a process identifier",
            ));
        }
        Ok(())
    }
}

impl WorkloadConfig {
    fn uses_warm_cache(&self) -> bool {
        self.baseline.cache_mode == CacheMode::Warm
            || self.factors.cache_mode.contains(&CacheMode::Warm)
    }

    fn to_json(&self) -> Json {
        Json::object(vec![
            ("design", self.design.as_str().into()),
            ("order", self.order.as_str().into()),
            ("seed", self.seed.into()),
            ("requests_per_cell", self.requests_per_cell.into()),
            ("warmup_requests", self.warmup_requests.into()),
            ("cooldown_ms", whole_milliseconds(self.cooldown)),
            ("baseline", cell_to_json(&self.baseline)),
            (
                "factors",
                Json::object(vec![
                    ("prompt_words", self.factors.prompt_words.clone().into()),
                    (
                        "completion_budget",
                        self.factors.completion_budget.clone().into(),
                    ),
                    (
                        "cache_mode",
                        names(&self.factors.cache_mode, CacheMode::as_str),
                    ),
                    ("concurrency", self.factors.concurrency.clone().into()),
                    ("streaming", self.factors.streaming.clone().into()),
                ]),
            ),
        ])
    }
}

pub fn cell_to_json(cell: &CellSpec) -> Json {
    Json::object(vec![
        ("prompt_words", cell.prompt_words.into()),
        ("completion_budget", cell.completion_budget.into()),
        ("cache_mode", cell.cache_mode.as_str().into()),
        ("concurrency", cell.concurrency.into()),
        ("streaming", cell.streaming.into()),
    ])
}

struct Section<'a> {
    path: String,
    members: &'a BTreeMap<String, Json>,
}

impl<'a> Section<'a> {
    fn open(value: &'a Json, path: &str, allowed: &[&str]) -> Result<Self, ProfilerError> {
        let Some(members) = value.as_object() else {
            return Err(invalid(path, "expected an object"));
        };
        for key in members.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(invalid(&format!("{path}.{key}"), "unrecognized field"));
            }
        }
        Ok(Section {
            path: path.to_string(),
            members,
        })
    }

    fn child(&self, key: &str, allowed: &[&str]) -> Result<Option<Section<'a>>, ProfilerError> {
        match self.present(key) {
            Some(value) => {
                Section::open(value, &format!("{}.{key}", self.path), allowed).map(Some)
            }
            None => Ok(None),
        }
    }

    fn present(&self, key: &str) -> Option<&'a Json> {
        self.members.get(key).filter(|value| **value != Json::Null)
    }

    fn reject(&self, key: &str, reason: &str) -> ProfilerError {
        invalid(&format!("{}.{key}", self.path), reason)
    }

    fn missing<T>(&self, key: &str, default: Option<T>) -> Result<T, ProfilerError> {
        default.ok_or_else(|| self.reject(key, "field is required"))
    }

    fn unsigned(&self, key: &str, default: Option<u64>) -> Result<u64, ProfilerError> {
        match self.present(key) {
            Some(value) => value
                .as_u64()
                .ok_or_else(|| self.reject(key, "expected a non-negative integer")),
            None => self.missing(key, default),
        }
    }

    fn bounded(
        &self,
        key: &str,
        default: Option<u64>,
        minimum: u32,
        maximum: u32,
    ) -> Result<u32, ProfilerError> {
        let value = self.unsigned(key, default)?;
        self.within(key, value, minimum, maximum)
    }

    fn within(
        &self,
        key: &str,
        value: u64,
        minimum: u32,
        maximum: u32,
    ) -> Result<u32, ProfilerError> {
        match u32::try_from(value) {
            Ok(number) if (minimum..=maximum).contains(&number) => Ok(number),
            _ => Err(self.reject(key, &format!("must be between {minimum} and {maximum}"))),
        }
    }

    fn boolean(&self, key: &str, default: Option<bool>) -> Result<bool, ProfilerError> {
        match self.present(key) {
            Some(value) => value
                .as_bool()
                .ok_or_else(|| self.reject(key, "expected a boolean")),
            None => self.missing(key, default),
        }
    }

    fn text(&self, key: &str, default: Option<&str>) -> Result<String, ProfilerError> {
        match self.present(key) {
            Some(value) => match value.as_str() {
                Some(text) => Ok(text.to_string()),
                None => Err(self.reject(key, "expected a string")),
            },
            None => self.missing(key, default).map(|text| text.to_string()),
        }
    }

    fn choice<T>(
        &self,
        key: &str,
        default: Option<T>,
        parse: fn(&str) -> Option<T>,
    ) -> Result<T, ProfilerError> {
        match self.present(key) {
            Some(value) => value
                .as_str()
                .and_then(parse)
                .ok_or_else(|| self.reject(key, "unrecognized value")),
            None => self.missing(key, default),
        }
    }

    fn mapping(&self, key: &str) -> Result<BTreeMap<String, Json>, ProfilerError> {
        match self.present(key) {
            Some(value) => match value.as_object() {
                Some(members) => Ok(members.clone()),
                None => Err(self.reject(key, "expected an object")),
            },
            None => Ok(BTreeMap::new()),
        }
    }

    fn list(&self, key: &str) -> Result<Vec<Json>, ProfilerError> {
        match self.present(key) {
            Some(value) => match value.as_array() {
                Some(items) => Ok(items.to_vec()),
                None => Err(self.reject(key, "expected an array")),
            },
            None => Ok(Vec::new()),
        }
    }

    fn choices<T>(
        &self,
        key: &str,
        parse: fn(&str) -> Option<T>,
    ) -> Result<Vec<T>, ProfilerError> {
        let mut parsed = Vec::new();
        for item in self.list(key)? {
            match item.as_str().and_then(parse) {
                Some(value) => parsed.push(value),
                None => return Err(self.reject(key, "unrecognized value")),
            }
        }
        Ok(parsed)
    }

    fn levels(&self, key: &str, minimum: u32, maximum: u32) -> Result<Vec<u32>, ProfilerError> {
        let mut levels = Vec::new();
        for item in self.list(key)? {
            let Some(value) = item.as_u64() else {
                return Err(self.reject(key, "expected non-negative integers"));
            };
            levels.push(self.within(key, value, minimum, maximum)?);
        }
        Ok(levels)
    }
}

fn read_target(root: &Section) -> Result<TargetConfig, ProfilerError> {
    let allowed = [
        "base_url",
        "model",
        "api_key_env",
        "completion_limit_field",
        "extra_body",
        "runtime_parameters",
    ];
    let Some(section) = root.child("target", &allowed)? else {
        return Err(root.reject("target", "field is required"));
    };
    let api_key_env = match section.present("api_key_env") {
        Some(_) => Some(section.text("api_key_env", None)?),
        None => None,
    };
    Ok(TargetConfig {
        base_url: section.text("base_url", None)?,
        model: section.text("model", None)?,
        api_key_env,
        completion_limit_field: section.text("completion_limit_field", Some("max_tokens"))?,
        extra_body: section.mapping("extra_body")?,
        runtime_parameters: section.mapping("runtime_parameters")?,
    })
}

fn read_reasoning(root: &Section) -> Result<ReasoningTags, ProfilerError> {
    let defaults = ReasoningTags {
        open: "<think>".to_string(),
        close: "</think>".to_string(),
        starts_open: false,
    };
    let allowed = ["open_tag", "close_tag", "starts_open"];
    let Some(section) = root.child("reasoning", &allowed)? else {
        return Ok(defaults);
    };
    Ok(ReasoningTags {
        open: section.text("open_tag", Some(&defaults.open))?,
        close: section.text("close_tag", Some(&defaults.close))?,
        starts_open: section.boolean("starts_open", Some(defaults.starts_open))?,
    })
}

fn read_timeouts(root: &Section) -> Result<Timeouts, ProfilerError> {
    let maximum = 86_400_000;
    let Some(section) = root.child("timeouts_ms", &["connect", "idle", "total"])? else {
        return Err(root.reject("timeouts_ms", "field is required"));
    };
    let connect = section.bounded("connect", None, 1, maximum)?;
    let idle = section.bounded("idle", None, 1, maximum)?;
    let total = section.bounded("total", None, 1, maximum)?;
    Ok(Timeouts {
        connect: Duration::from_millis(u64::from(connect)),
        idle: Duration::from_millis(u64::from(idle)),
        total: Duration::from_millis(u64::from(total)),
    })
}

fn read_workload(root: &Section) -> Result<WorkloadConfig, ProfilerError> {
    let allowed = [
        "design",
        "order",
        "seed",
        "requests_per_cell",
        "warmup_requests",
        "cooldown_ms",
        "baseline",
        "factors",
    ];
    let Some(section) = root.child("workload", &allowed)? else {
        return Err(root.reject("workload", "field is required"));
    };
    let factor_names = [
        "prompt_words",
        "completion_budget",
        "cache_mode",
        "concurrency",
        "streaming",
    ];
    let Some(baseline) = section.child("baseline", &factor_names)? else {
        return Err(section.reject("baseline", "field is required"));
    };
    let factors = match section.child("factors", &factor_names)? {
        Some(levels) => read_factors(&levels)?,
        None => FactorLevels::default(),
    };
    let cooldown = section.bounded("cooldown_ms", Some(0), 0, 3_600_000)?;
    Ok(WorkloadConfig {
        design: section.choice(
            "design",
            Some(DesignKind::OneFactorAtATime),
            DesignKind::parse,
        )?,
        order: section.choice("order", Some(CellOrder::Randomized), CellOrder::parse)?,
        seed: section.unsigned("seed", None)?,
        requests_per_cell: section.bounded("requests_per_cell", None, 1, 1_000_000)?,
        warmup_requests: section.bounded("warmup_requests", Some(1), 0, 1_000)?,
        cooldown: Duration::from_millis(u64::from(cooldown)),
        baseline: CellSpec {
            prompt_words: baseline.bounded("prompt_words", None, 16, 1_000_000)?,
            completion_budget: baseline.bounded("completion_budget", None, 1, 1_000_000)?,
            cache_mode: baseline.choice("cache_mode", None, CacheMode::parse)?,
            concurrency: baseline.bounded("concurrency", None, 1, 1_024)?,
            streaming: baseline.boolean("streaming", None)?,
        },
        factors,
    })
}

fn read_factors(section: &Section) -> Result<FactorLevels, ProfilerError> {
    let mut streaming = Vec::new();
    for item in section.list("streaming")? {
        match item.as_bool() {
            Some(level) => streaming.push(level),
            None => return Err(section.reject("streaming", "expected booleans")),
        }
    }
    Ok(FactorLevels {
        prompt_words: section.levels("prompt_words", 16, 1_000_000)?,
        completion_budget: section.levels("completion_budget", 1, 1_000_000)?,
        cache_mode: section.choices("cache_mode", CacheMode::parse)?,
        concurrency: section.levels("concurrency", 1, 1_024)?,
        streaming,
    })
}

fn read_telemetry(root: &Section) -> Result<TelemetryConfig, ProfilerError> {
    let allowed = ["interval_ms", "collectors", "server_pid"];
    let Some(section) = root.child("telemetry", &allowed)? else {
        return Ok(TelemetryConfig {
            interval: Duration::from_millis(250),
            collectors: vec![CollectorKind::HostCpu, CollectorKind::HostMemory],
            server_pid: None,
        });
    };
    let interval = section.bounded("interval_ms", Some(250), 10, 60_000)?;
    let server_pid = match section.present("server_pid") {
        Some(_) => Some(section.bounded("server_pid", None, 1, u32::MAX)?),
        None => None,
    };
    Ok(TelemetryConfig {
        interval: Duration::from_millis(u64::from(interval)),
        collectors: section.choices("collectors", CollectorKind::parse)?,
        server_pid,
    })
}

fn read_retention(root: &Section) -> Result<RetentionConfig, ProfilerError> {
    let allowed = ["prompt_text", "visible_text", "reasoning_text"];
    let Some(section) = root.child("retention", &allowed)? else {
        return Ok(RetentionConfig::default());
    };
    Ok(RetentionConfig {
        prompt_text: section.boolean("prompt_text", Some(false))?,
        visible_text: section.boolean("visible_text", Some(false))?,
        reasoning_text: section.boolean("reasoning_text", Some(false))?,
    })
}

fn names<T: Copy>(values: &[T], name: fn(T) -> &'static str) -> Json {
    Json::Array(values.iter().map(|value| name(*value).into()).collect())
}

fn whole_milliseconds(duration: Duration) -> Json {
    Json::from(duration.as_millis() as u64)
}

fn invalid(path: &str, reason: &str) -> ProfilerError {
    ProfilerError::Configuration(format!("{path}: {reason}"))
}
