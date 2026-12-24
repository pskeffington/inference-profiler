use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::ExperimentConfig;
use crate::contracts::{
    CacheMode, CellMeasurement, CellRecord, CellSpec, EngineTimings, EvidenceClass,
    ExperimentHeader, ExperimentRecord, ExperimentStatus, FailureKind, MetricSummary, Observed,
    RequestFailure, RequestObservation, RequestPhase, RequestRecord, RetainedText,
    TelemetrySummary, TokenUsage, CONFIG_SCHEMA_VERSION, PROFILER_VERSION, REPORT_SCHEMA_VERSION,
};
use crate::digest::sha256_hex;
use crate::error::ProfilerError;
use crate::json::Json;
use crate::plan::PlannedCell;
use crate::sqlite::{Connection, Row, SqlValue};
use crate::telemetry::TelemetrySample;

const EXPERIMENT_QUERY: &str =
    "SELECT experiments.*, configurations.name, configurations.document \
     FROM experiments JOIN configurations USING (config_sha256)";

#[derive(Clone, Copy, Debug)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: [Migration; 1] = [Migration {
    version: 1,
    name: "initial",
    sql: include_str!("../migrations/0001_initial.sql"),
}];

#[derive(Debug)]
pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn create(path: &Path) -> Result<Self, ProfilerError> {
        Store::with_migrations(path, true, &MIGRATIONS)
    }

    pub fn open(path: &Path) -> Result<Self, ProfilerError> {
        Store::with_migrations(path, false, &MIGRATIONS)
    }

    pub fn with_migrations(
        path: &Path,
        create: bool,
        migrations: &[Migration],
    ) -> Result<Self, ProfilerError> {
        let connection = Connection::open(path, create)?;
        apply_migrations(&connection, migrations)?;
        Ok(Store { connection })
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn begin_experiment(
        &self,
        config: &ExperimentConfig,
        run_nonce: u64,
        environment: &Json,
    ) -> Result<i64, ProfilerError> {
        let fingerprint = config.fingerprint();
        self.connection.transaction(|transaction| {
            transaction.execute(
                "INSERT INTO configurations \
                 (config_sha256, schema_version, name, document, created_unix_ms) \
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT (config_sha256) DO NOTHING",
                &[
                    fingerprint.as_str().into(),
                    CONFIG_SCHEMA_VERSION.into(),
                    config.name.as_str().into(),
                    config.to_json().to_string().into(),
                    unix_milliseconds().into(),
                ],
            )?;
            transaction.insert(
                "experiments",
                vec![
                    ("config_sha256", fingerprint.as_str().into()),
                    ("profiler_version", PROFILER_VERSION.into()),
                    (
                        "declared_evidence",
                        config.declared_evidence.as_str().into(),
                    ),
                    ("evidence_class", EvidenceClass::Unverified.as_str().into()),
                    ("status", ExperimentStatus::Running.as_str().into()),
                    ("run_nonce", run_nonce.into()),
                    ("environment", environment.to_string().into()),
                    ("started_unix_ms", unix_milliseconds().into()),
                ],
            )
        })
    }

    pub fn conclude_experiment(
        &self,
        experiment_id: i64,
        status: ExperimentStatus,
        evidence: EvidenceClass,
    ) -> Result<(), ProfilerError> {
        self.connection.execute(
            "UPDATE experiments SET status = ?, evidence_class = ?, finished_unix_ms = ? \
             WHERE experiment_id = ?",
            &[
                status.as_str().into(),
                evidence.as_str().into(),
                unix_milliseconds().into(),
                experiment_id.into(),
            ],
        )
    }

    pub fn record_cell(
        &self,
        experiment_id: i64,
        execution_order: u32,
        measurement: &CellMeasurement,
    ) -> Result<i64, ProfilerError> {
        let plan = &measurement.plan;
        self.connection.transaction(|transaction| {
            let cell_id = transaction.insert(
                "cells",
                vec![
                    ("experiment_id", experiment_id.into()),
                    ("execution_order", execution_order.into()),
                    ("cell_key", plan.spec.key().into()),
                    ("prompt_words", plan.spec.prompt_words.into()),
                    ("completion_budget", plan.spec.completion_budget.into()),
                    ("cache_mode", plan.spec.cache_mode.as_str().into()),
                    ("concurrency", plan.spec.concurrency.into()),
                    ("streaming", plan.spec.streaming.into()),
                    ("is_baseline", plan.is_baseline.into()),
                    ("varied_factors", plan.varied_factors.join(",").into()),
                    ("wall_ms", measurement.wall_ms.into()),
                ],
            )?;
            for request in &measurement.requests {
                insert_request(transaction, cell_id, request)?;
            }
            for sample in &measurement.telemetry {
                insert_sample(transaction, cell_id, sample)?;
            }
            Ok(cell_id)
        })
    }

    pub fn record_summaries(
        &self,
        cell_id: i64,
        summaries: &[MetricSummary],
    ) -> Result<(), ProfilerError> {
        self.connection.transaction(|transaction| {
            for summary in summaries {
                insert_summary(transaction, cell_id, summary)?;
            }
            Ok(())
        })
    }

    pub fn list_experiments(&self) -> Result<Vec<ExperimentHeader>, ProfilerError> {
        self.connection
            .query(&format!("{EXPERIMENT_QUERY} ORDER BY experiment_id"), &[])?
            .iter()
            .map(read_header)
            .collect()
    }

    pub fn load_experiment(&self, experiment_id: i64) -> Result<ExperimentRecord, ProfilerError> {
        let rows = self.connection.query(
            &format!("{EXPERIMENT_QUERY} WHERE experiment_id = ?"),
            &[experiment_id.into()],
        )?;
        let Some(row) = rows.first() else {
            return Err(ProfilerError::Database(format!(
                "experiment {experiment_id} does not exist"
            )));
        };
        let cells = self.connection.query(
            "SELECT * FROM cells WHERE experiment_id = ? ORDER BY execution_order",
            &[experiment_id.into()],
        )?;
        Ok(ExperimentRecord {
            header: read_header(row)?,
            configuration: Json::parse(&row.text("document")?)?,
            environment: Json::parse(&row.text("environment")?)?,
            cells: cells
                .iter()
                .map(|cell| self.load_cell(cell))
                .collect::<Result<Vec<CellRecord>, ProfilerError>>()?,
        })
    }

    fn load_cell(&self, row: &Row) -> Result<CellRecord, ProfilerError> {
        let cell_id = row.integer("cell_id")?;
        let requests = self.connection.query(
            "SELECT requests.*, retained_texts.prompt, retained_texts.visible, \
             retained_texts.reasoning FROM requests \
             LEFT JOIN retained_texts USING (request_id) \
             WHERE cell_id = ? ORDER BY phase DESC, sequence",
            &[cell_id.into()],
        )?;
        let telemetry = self.connection.query(
            "SELECT metric, device, COUNT(*) AS samples, COUNT(value) AS known_samples, \
             AVG(value) AS mean, MAX(value) AS peak, MIN(unknown_reason) AS unknown_reason \
             FROM telemetry_samples WHERE cell_id = ? \
             GROUP BY metric, device ORDER BY metric, device",
            &[cell_id.into()],
        )?;
        let varied_factors = row.text("varied_factors")?;
        Ok(CellRecord {
            cell_id,
            execution_order: row.count("execution_order")?,
            plan: PlannedCell {
                spec: CellSpec {
                    prompt_words: row.count("prompt_words")?,
                    completion_budget: row.count("completion_budget")?,
                    cache_mode: row.choice("cache_mode", CacheMode::parse)?,
                    concurrency: row.count("concurrency")?,
                    streaming: row.flag("streaming")?,
                },
                is_baseline: row.flag("is_baseline")?,
                varied_factors: varied_factors
                    .split(',')
                    .filter(|factor| !factor.is_empty())
                    .map(|factor| factor.to_string())
                    .collect(),
            },
            wall_ms: row.real("wall_ms")?,
            requests: requests
                .iter()
                .map(read_request)
                .collect::<Result<Vec<RequestRecord>, ProfilerError>>()?,
            telemetry: telemetry
                .iter()
                .map(read_telemetry)
                .collect::<Result<Vec<TelemetrySummary>, ProfilerError>>()?,
        })
    }
}

fn apply_migrations(
    connection: &Connection,
    migrations: &[Migration],
) -> Result<(), ProfilerError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations ( \
         version INTEGER PRIMARY KEY, name TEXT NOT NULL, sha256 TEXT NOT NULL, \
         applied_unix_ms INTEGER NOT NULL) STRICT;",
    )?;
    let mut applied_versions = Vec::new();
    for row in connection.query("SELECT version, sha256 FROM schema_migrations", &[])? {
        let version = row.integer("version")?;
        let known = migrations
            .iter()
            .find(|migration| migration.version == version);
        let Some(migration) = known else {
            return Err(ProfilerError::Database(format!(
                "database schema version {version} is not supported by this build"
            )));
        };
        if row.text("sha256")? != sha256_hex(migration.sql.as_bytes()) {
            return Err(ProfilerError::Database(format!(
                "migration {version} differs from the version already applied"
            )));
        }
        applied_versions.push(version);
    }
    for migration in migrations {
        if applied_versions.contains(&migration.version) {
            continue;
        }
        connection.transaction(|transaction| {
            transaction.execute_batch(migration.sql)?;
            transaction.insert(
                "schema_migrations",
                vec![
                    ("version", migration.version.into()),
                    ("name", migration.name.into()),
                    ("sha256", sha256_hex(migration.sql.as_bytes()).into()),
                    ("applied_unix_ms", unix_milliseconds().into()),
                ],
            )
        })?;
    }
    Ok(())
}

fn insert_request(
    transaction: &Connection,
    cell_id: i64,
    request: &RequestRecord,
) -> Result<(), ProfilerError> {
    let observation = &request.observation;
    let failure = observation.failure.as_ref();
    let usage = &observation.usage;
    let timings = &observation.timings;
    let request_id = transaction.insert(
        "requests",
        vec![
            ("cell_id", cell_id.into()),
            ("phase", request.phase.as_str().into()),
            ("sequence", request.sequence.into()),
            ("started_ms", request.started_ms.into()),
            (
                "failure_kind",
                failure.map(|cause| cause.kind.as_str()).into(),
            ),
            (
                "failure_detail",
                failure.map(|cause| cause.detail.as_str()).into(),
            ),
            ("simulated_endpoint", observation.simulated_endpoint.into()),
            ("http_status", observation.http_status.into()),
            ("connect_ms", observation.connect_ms.into()),
            ("ttft_any_ms", observation.ttft_any_ms.into()),
            ("ttft_visible_ms", observation.ttft_visible_ms.into()),
            ("end_to_end_ms", observation.end_to_end_ms.into()),
            (
                "observed_decode_tokens_per_second",
                observation.observed_decode_tokens_per_second.into(),
            ),
            ("prompt_tokens", usage.prompt_tokens.into()),
            ("completion_tokens", usage.completion_tokens.into()),
            ("reasoning_tokens", usage.reasoning_tokens.into()),
            ("cached_prompt_tokens", usage.cached_prompt_tokens.into()),
            ("prefill_ms", timings.prefill_ms.into()),
            (
                "prefill_tokens_per_second",
                timings.prefill_tokens_per_second.into(),
            ),
            ("decode_ms", timings.decode_ms.into()),
            (
                "decode_tokens_per_second",
                timings.decode_tokens_per_second.into(),
            ),
            ("finish_reason", observation.finish_reason.clone().into()),
            ("visible_characters", observation.visible_characters.into()),
            (
                "reasoning_characters",
                observation.reasoning_characters.into(),
            ),
        ],
    )?;
    if observation.retained != RetainedText::default() {
        transaction.insert(
            "retained_texts",
            vec![
                ("request_id", request_id.into()),
                ("prompt", observation.retained.prompt.clone().into()),
                ("visible", observation.retained.visible.clone().into()),
                ("reasoning", observation.retained.reasoning.clone().into()),
            ],
        )?;
    }
    Ok(())
}

fn insert_sample(
    transaction: &Connection,
    cell_id: i64,
    sample: &TelemetrySample,
) -> Result<(), ProfilerError> {
    let (value, unknown_reason) = observed_columns(&sample.reading.value);
    transaction.insert(
        "telemetry_samples",
        vec![
            ("cell_id", cell_id.into()),
            ("offset_ms", sample.offset_ms.into()),
            ("collector", sample.collector.into()),
            ("metric", sample.reading.metric.as_str().into()),
            ("device", sample.reading.device.as_str().into()),
            ("value", value),
            ("unknown_reason", unknown_reason),
        ],
    )?;
    Ok(())
}

fn insert_summary(
    transaction: &Connection,
    cell_id: i64,
    summary: &MetricSummary,
) -> Result<(), ProfilerError> {
    let mut columns: Vec<(&str, SqlValue)> = vec![
        ("cell_id", cell_id.into()),
        ("metric", summary.metric.into()),
        ("unit", summary.unit.into()),
        ("report_schema_version", REPORT_SCHEMA_VERSION.into()),
    ];
    match &summary.value {
        Observed::Known(distribution) => {
            let p50_interval = distribution.p50_interval;
            let p95_interval = distribution.p95_interval;
            let statistics: Vec<(&str, SqlValue)> = vec![
                ("sample_count", (distribution.count as u64).into()),
                ("minimum", distribution.minimum.into()),
                ("mean", distribution.mean.into()),
                ("p50", distribution.p50.into()),
                ("p50_lower", p50_interval.map(|bounds| bounds.lower).into()),
                ("p50_upper", p50_interval.map(|bounds| bounds.upper).into()),
                ("p95", distribution.p95.into()),
                ("p95_lower", p95_interval.map(|bounds| bounds.lower).into()),
                ("p95_upper", p95_interval.map(|bounds| bounds.upper).into()),
                ("maximum", distribution.maximum.into()),
            ];
            columns.extend(statistics);
        }
        Observed::Unknown(reason) => {
            columns.push(("sample_count", SqlValue::Integer(0)));
            columns.push(("unknown_reason", reason.as_str().into()));
        }
    }
    transaction.insert("cell_summaries", columns)?;
    Ok(())
}

fn observed_columns(value: &Observed<f64>) -> (SqlValue, SqlValue) {
    match value {
        Observed::Known(number) => (SqlValue::Real(*number), SqlValue::Null),
        Observed::Unknown(reason) => (SqlValue::Null, SqlValue::Text(reason.clone())),
    }
}

fn read_header(row: &Row) -> Result<ExperimentHeader, ProfilerError> {
    Ok(ExperimentHeader {
        experiment_id: row.integer("experiment_id")?,
        name: row.text("name")?,
        config_sha256: row.text("config_sha256")?,
        profiler_version: row.text("profiler_version")?,
        declared_evidence: row.choice("declared_evidence", EvidenceClass::parse)?,
        evidence_class: row.choice("evidence_class", EvidenceClass::parse)?,
        status: row.choice("status", ExperimentStatus::parse)?,
        run_nonce: row.unsigned("run_nonce")?,
        started_unix_ms: row.integer("started_unix_ms")?,
        finished_unix_ms: row.optional_integer("finished_unix_ms")?,
    })
}

fn read_request(row: &Row) -> Result<RequestRecord, ProfilerError> {
    let failure = match row.optional_text("failure_detail")? {
        Some(detail) => Some(RequestFailure {
            kind: row.choice("failure_kind", FailureKind::parse)?,
            detail,
        }),
        None => None,
    };
    let http_status = row
        .optional_unsigned("http_status")?
        .and_then(|status| u16::try_from(status).ok());
    Ok(RequestRecord {
        phase: row.choice("phase", RequestPhase::parse)?,
        sequence: row.count("sequence")?,
        started_ms: row.real("started_ms")?,
        observation: RequestObservation {
            failure,
            simulated_endpoint: row.flag("simulated_endpoint")?,
            http_status,
            connect_ms: row.optional_real("connect_ms")?,
            ttft_any_ms: row.optional_real("ttft_any_ms")?,
            ttft_visible_ms: row.optional_real("ttft_visible_ms")?,
            end_to_end_ms: row.real("end_to_end_ms")?,
            observed_decode_tokens_per_second: row
                .optional_real("observed_decode_tokens_per_second")?,
            usage: TokenUsage {
                prompt_tokens: row.optional_unsigned("prompt_tokens")?,
                completion_tokens: row.optional_unsigned("completion_tokens")?,
                reasoning_tokens: row.optional_unsigned("reasoning_tokens")?,
                cached_prompt_tokens: row.optional_unsigned("cached_prompt_tokens")?,
            },
            timings: EngineTimings {
                prefill_ms: row.optional_real("prefill_ms")?,
                prefill_tokens_per_second: row.optional_real("prefill_tokens_per_second")?,
                decode_ms: row.optional_real("decode_ms")?,
                decode_tokens_per_second: row.optional_real("decode_tokens_per_second")?,
            },
            finish_reason: row.optional_text("finish_reason")?,
            visible_characters: row.unsigned("visible_characters")?,
            reasoning_characters: row.unsigned("reasoning_characters")?,
            retained: RetainedText {
                prompt: row.optional_text("prompt")?,
                visible: row.optional_text("visible")?,
                reasoning: row.optional_text("reasoning")?,
            },
        },
    })
}

fn read_telemetry(row: &Row) -> Result<TelemetrySummary, ProfilerError> {
    let reason = row.optional_text("unknown_reason")?.unwrap_or_default();
    Ok(TelemetrySummary {
        metric: row.text("metric")?,
        device: row.text("device")?,
        samples: row.unsigned("samples")?,
        known_samples: row.unsigned("known_samples")?,
        mean: Observed::from_option(row.optional_real("mean")?, &reason),
        peak: Observed::from_option(row.optional_real("peak")?, &reason),
    })
}

pub fn unix_milliseconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}
