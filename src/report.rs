use std::collections::{BTreeMap, BTreeSet};

use crate::config::cell_to_json;
use crate::contracts::{
    text_enum, CacheMode, CellRecord, EvidenceClass, ExperimentHeader, ExperimentRecord,
    ExperimentStatus, MetricSummary, Observed, RequestObservation, RequestPhase, TelemetrySummary,
    PROFILER_VERSION, REPORT_SCHEMA_VERSION,
};
use crate::http::Endpoint;
use crate::json::Json;
use crate::statistics::{
    bootstrap_difference, percentile, sorted, summarize, wilson_interval, Distribution, Interval,
    MINIMUM_TAIL_SAMPLES,
};
use crate::telemetry::TelemetryMetric;

const BOOTSTRAP_SEED: u64 = 0x70726f66696c6572;
const FAMILYWISE_ERROR_RATE: f64 = 0.05;
const COLD_UTILIZATION_CEILING: f64 = 0.10;
const WARM_UTILIZATION_FLOOR: f64 = 0.50;
const COMPLETION_SHIFT_TOLERANCE: f64 = 0.05;
const MINIMUM_COMPARISON_SAMPLES: usize = 5;

const NO_SUCCESSFUL_REQUESTS: &str = "no_successful_requests";
const NOT_REPORTED: &str = "not_reported";
const REQUIRES_STREAMING: &str = "requires_streaming";
const COLLECTOR_NOT_CONFIGURED: &str = "collector_not_configured";

const MEMORY_METRICS: [TelemetryMetric; 3] = [
    TelemetryMetric::HostMemoryUsedBytes,
    TelemetryMetric::ServerResidentBytes,
    TelemetryMetric::GpuMemoryUsedBytes,
];

text_enum!(Verdict {
    Improvement => "improvement",
    Regression => "regression",
    Inconclusive => "inconclusive",
    RejectedReliability => "rejected_reliability",
    Confounded => "confounded",
    NotComparable => "not_comparable",
});

struct MetricDefinition {
    name: &'static str,
    unit: &'static str,
    requires_streaming: bool,
    extract: fn(&RequestObservation) -> Option<f64>,
}

const REQUEST_METRICS: [MetricDefinition; 14] = [
    metric("connect_ms", "ms", false, |seen| seen.connect_ms),
    metric("ttft_any_ms", "ms", true, |seen| seen.ttft_any_ms),
    metric("ttft_visible_ms", "ms", true, |seen| seen.ttft_visible_ms),
    metric("end_to_end_ms", "ms", false, |seen| {
        Some(seen.end_to_end_ms)
    }),
    metric("prefill_ms", "ms", false, |seen| seen.timings.prefill_ms),
    metric("decode_ms", "ms", false, |seen| seen.timings.decode_ms),
    metric("unattributed_ms", "ms", false, unattributed_ms),
    metric("prefill_tokens_per_second", "tokens/s", false, |seen| {
        seen.timings.prefill_tokens_per_second
    }),
    metric("decode_tokens_per_second", "tokens/s", false, |seen| {
        seen.timings.decode_tokens_per_second
    }),
    metric(
        "observed_decode_tokens_per_second",
        "tokens/s",
        true,
        |seen| seen.observed_decode_tokens_per_second,
    ),
    metric("prompt_tokens", "tokens", false, |seen| {
        seen.usage.prompt_tokens.map(|count| count as f64)
    }),
    metric("completion_tokens", "tokens", false, |seen| {
        seen.usage.completion_tokens.map(|count| count as f64)
    }),
    metric("reasoning_tokens", "tokens", false, |seen| {
        seen.usage.reasoning_tokens.map(|count| count as f64)
    }),
    metric("cache_utilization", "ratio", false, cache_utilization),
];

struct ComparisonMetric {
    name: &'static str,
    lower_is_better: bool,
    depends_on_completion_length: bool,
}

const COMPARISON_METRICS: [ComparisonMetric; 3] = [
    ComparisonMetric {
        name: "end_to_end_ms",
        lower_is_better: true,
        depends_on_completion_length: true,
    },
    ComparisonMetric {
        name: "ttft_visible_ms",
        lower_is_better: true,
        depends_on_completion_length: false,
    },
    ComparisonMetric {
        name: "decode_tokens_per_second",
        lower_is_better: false,
        depends_on_completion_length: false,
    },
];

#[derive(Clone, Debug, PartialEq)]
pub struct CellSummary {
    pub attempted: usize,
    pub failed: usize,
    pub failures: BTreeMap<String, usize>,
    pub failure_interval: Option<Interval>,
    pub metrics: Vec<MetricSummary>,
    pub requests_per_second: Observed<f64>,
    pub output_tokens_per_second: Observed<f64>,
    pub cache_utilization: Observed<f64>,
    pub visible_response_rate: Observed<f64>,
}

impl CellSummary {
    pub fn metric(&self, name: &str) -> Option<&Distribution> {
        self.metrics
            .iter()
            .find(|summary| summary.metric == name)
            .and_then(|summary| summary.value.known())
    }

    fn failure_rate(&self) -> f64 {
        self.failed as f64 / self.attempted.max(1) as f64
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub document: Json,
    pub table: String,
}

struct Effect {
    metric: &'static str,
    baseline_count: usize,
    candidate_count: usize,
    baseline_p50: f64,
    candidate_p50: f64,
    interval: Option<Interval>,
}

struct Judgement {
    cell_key: String,
    effect: Effect,
    verdict: Verdict,
    rationale: &'static str,
}

struct Comparison {
    baseline: ExperimentHeader,
    changed_variables: Vec<String>,
    changed_environment: Vec<String>,
    unmatched_cells: Vec<String>,
    confidence: f64,
    judgements: Vec<Judgement>,
}

pub fn summarize_cell(cell: &CellRecord) -> CellSummary {
    let attempted = measured_observations(cell);
    let succeeded = successful_observations(cell);
    let mut failures: BTreeMap<String, usize> = BTreeMap::new();
    for failure in attempted.iter().filter_map(|seen| seen.failure.as_ref()) {
        *failures
            .entry(failure.kind.as_str().to_string())
            .or_insert(0) += 1;
    }
    let failed = attempted.len() - succeeded.len();
    let seconds = cell.wall_ms / 1000.0;
    let rate = |quantity: Option<f64>, reason: &str| -> Observed<f64> {
        if succeeded.is_empty() || seconds <= 0.0 {
            return Observed::unknown(NO_SUCCESSFUL_REQUESTS);
        }
        Observed::from_option(quantity.map(|total| total / seconds), reason)
    };
    let ratio = |quantity: Option<f64>, reason: &str| -> Observed<f64> {
        if succeeded.is_empty() {
            return Observed::unknown(NO_SUCCESSFUL_REQUESTS);
        }
        Observed::from_option(quantity, reason)
    };
    let completion_total = token_total(&succeeded, |seen| seen.usage.completion_tokens);
    let prompt_total = token_total(&succeeded, |seen| seen.usage.prompt_tokens);
    let cached_total = token_total(&succeeded, |seen| seen.usage.cached_prompt_tokens);
    let utilization = match (cached_total, prompt_total) {
        (Some(cached), Some(prompt)) if prompt > 0.0 => Some(cached / prompt),
        _ => None,
    };
    let rendered = succeeded
        .iter()
        .filter(|seen| seen.visible_characters > 0)
        .count();
    let visible_rate = rendered as f64 / succeeded.len().max(1) as f64;
    CellSummary {
        attempted: attempted.len(),
        failed,
        failures,
        failure_interval: wilson_interval(failed, attempted.len()),
        metrics: REQUEST_METRICS
            .iter()
            .map(|definition| summarize_metric(cell, definition))
            .collect(),
        requests_per_second: rate(Some(succeeded.len() as f64), NO_SUCCESSFUL_REQUESTS),
        output_tokens_per_second: rate(completion_total, NOT_REPORTED),
        cache_utilization: ratio(utilization, NOT_REPORTED),
        visible_response_rate: ratio(Some(visible_rate), NO_SUCCESSFUL_REQUESTS),
    }
}

pub fn build_report(record: &ExperimentRecord, baseline: Option<&ExperimentRecord>) -> Report {
    let summaries: Vec<CellSummary> = record.cells.iter().map(summarize_cell).collect();
    let comparison = baseline.map(|reference| compare_experiments(reference, record));
    let factor_effects = factor_effects(record);
    let cells = record
        .cells
        .iter()
        .zip(summaries.iter())
        .map(|(cell, summary)| cell_document(cell, summary, &factor_effects))
        .collect();
    let document = Json::object(vec![
        ("report_schema_version", REPORT_SCHEMA_VERSION.into()),
        ("generated_by", PROFILER_VERSION.into()),
        ("experiment", header_document(&record.header)),
        ("configuration", record.configuration.clone()),
        ("environment", record.environment.clone()),
        ("cells", Json::Array(cells)),
        (
            "baseline_comparison",
            comparison.as_ref().map(comparison_document).into(),
        ),
        (
            "governance",
            Json::object(vec![
                ("applies_configuration_changes", false.into()),
                ("promotion_requires", "independent_acceptance_gate".into()),
            ]),
        ),
        ("notices", notices(record, &summaries).into()),
    ]);
    Report {
        document,
        table: cell_table(record, &summaries, comparison.as_ref()),
    }
}

const fn metric(
    name: &'static str,
    unit: &'static str,
    requires_streaming: bool,
    extract: fn(&RequestObservation) -> Option<f64>,
) -> MetricDefinition {
    MetricDefinition {
        name,
        unit,
        requires_streaming,
        extract,
    }
}

fn unattributed_ms(observation: &RequestObservation) -> Option<f64> {
    let timings = &observation.timings;
    let attributed = observation.connect_ms? + timings.prefill_ms? + timings.decode_ms?;
    Some(observation.end_to_end_ms - attributed)
}

fn cache_utilization(observation: &RequestObservation) -> Option<f64> {
    let prompt = observation.usage.prompt_tokens? as f64;
    let cached = observation.usage.cached_prompt_tokens? as f64;
    (prompt > 0.0).then_some(cached / prompt)
}

fn measured_observations(cell: &CellRecord) -> Vec<&RequestObservation> {
    cell.requests
        .iter()
        .filter(|request| request.phase == RequestPhase::Measured)
        .map(|request| &request.observation)
        .collect()
}

fn successful_observations(cell: &CellRecord) -> Vec<&RequestObservation> {
    measured_observations(cell)
        .into_iter()
        .filter(|observation| observation.failure.is_none())
        .collect()
}

fn token_total(
    observations: &[&RequestObservation],
    extract: fn(&RequestObservation) -> Option<u64>,
) -> Option<f64> {
    let mut total = 0;
    for observation in observations {
        total += extract(observation)?;
    }
    Some(total as f64)
}

fn metric_values(cell: &CellRecord, definition: &MetricDefinition) -> Vec<f64> {
    successful_observations(cell)
        .into_iter()
        .filter_map(|observation| (definition.extract)(observation))
        .collect()
}

fn named_metric_values(cell: &CellRecord, name: &str) -> Vec<f64> {
    REQUEST_METRICS
        .iter()
        .find(|definition| definition.name == name)
        .map(|definition| metric_values(cell, definition))
        .unwrap_or_default()
}

fn summarize_metric(cell: &CellRecord, definition: &MetricDefinition) -> MetricSummary {
    let reason = if successful_observations(cell).is_empty() {
        NO_SUCCESSFUL_REQUESTS
    } else if definition.requires_streaming && !cell.plan.spec.streaming {
        REQUIRES_STREAMING
    } else {
        NOT_REPORTED
    };
    let distribution = summarize(&metric_values(cell, definition), BOOTSTRAP_SEED);
    MetricSummary {
        metric: definition.name,
        unit: definition.unit,
        value: Observed::from_option(distribution, reason),
    }
}

fn measure_effect(
    metric: &'static str,
    baseline: &CellRecord,
    candidate: &CellRecord,
    confidence: f64,
) -> Option<Effect> {
    let reference = named_metric_values(baseline, metric);
    let alternative = named_metric_values(candidate, metric);
    Some(Effect {
        metric,
        baseline_count: reference.len(),
        candidate_count: alternative.len(),
        baseline_p50: percentile(&sorted(&reference), 0.5)?,
        candidate_p50: percentile(&sorted(&alternative), 0.5)?,
        interval: bootstrap_difference(&reference, &alternative, 0.5, confidence, BOOTSTRAP_SEED),
    })
}

fn adjusted_confidence(comparisons: usize) -> f64 {
    1.0 - FAMILYWISE_ERROR_RATE / comparisons.max(1) as f64
}

fn factor_effects(record: &ExperimentRecord) -> BTreeMap<i64, Vec<Effect>> {
    let mut effects = BTreeMap::new();
    let Some(baseline) = record.cells.iter().find(|cell| cell.plan.is_baseline) else {
        return effects;
    };
    let contrasts = record.cells.len().saturating_sub(1) * COMPARISON_METRICS.len();
    for cell in record.cells.iter().filter(|cell| !cell.plan.is_baseline) {
        let measured = COMPARISON_METRICS
            .iter()
            .filter_map(|metric| {
                measure_effect(metric.name, baseline, cell, adjusted_confidence(contrasts))
            })
            .collect();
        effects.insert(cell.cell_id, measured);
    }
    effects
}

fn compare_experiments(baseline: &ExperimentRecord, candidate: &ExperimentRecord) -> Comparison {
    let changed_variables = changed_paths(
        &comparable_configuration(&baseline.configuration),
        &comparable_configuration(&candidate.configuration),
    );
    let changed_environment = changed_paths(
        &flattened(&baseline.environment),
        &flattened(&candidate.environment),
    );
    let mut pairs = Vec::new();
    let mut unmatched_cells = Vec::new();
    for cell in &candidate.cells {
        let reference = baseline
            .cells
            .iter()
            .find(|other| other.plan.spec == cell.plan.spec);
        match reference {
            Some(reference) => pairs.push((reference, cell)),
            None => unmatched_cells.push(cell.plan.spec.key()),
        }
    }
    let blocker = comparison_blocker(
        &baseline.header,
        &candidate.header,
        &changed_variables,
        &changed_environment,
    );
    let confidence = adjusted_confidence(pairs.len() * COMPARISON_METRICS.len());
    let mut judgements = Vec::new();
    for (reference, cell) in pairs {
        for metric in &COMPARISON_METRICS {
            let Some(effect) = measure_effect(metric.name, reference, cell, confidence) else {
                continue;
            };
            let (verdict, rationale) =
                blocker.unwrap_or_else(|| judge(metric, &effect, reference, cell));
            judgements.push(Judgement {
                cell_key: cell.plan.spec.key(),
                effect,
                verdict,
                rationale,
            });
        }
    }
    Comparison {
        baseline: baseline.header.clone(),
        changed_variables,
        changed_environment,
        unmatched_cells,
        confidence,
        judgements,
    }
}

fn comparison_blocker(
    baseline: &ExperimentHeader,
    candidate: &ExperimentHeader,
    changed_variables: &[String],
    changed_environment: &[String],
) -> Option<(Verdict, &'static str)> {
    if baseline.status != ExperimentStatus::Completed
        || candidate.status != ExperimentStatus::Completed
    {
        return Some((Verdict::NotComparable, "experiment_not_completed"));
    }
    if baseline.evidence_class != candidate.evidence_class {
        return Some((Verdict::NotComparable, "evidence_classes_differ"));
    }
    if candidate.evidence_class == EvidenceClass::Unverified {
        return Some((Verdict::NotComparable, "evidence_is_unverified"));
    }
    if !changed_environment.is_empty() {
        return Some((Verdict::Confounded, "environment_changed"));
    }
    match changed_variables.len() {
        0 => Some((Verdict::Inconclusive, "no_variable_changed")),
        1 => None,
        _ => Some((Verdict::Confounded, "multiple_variables_changed")),
    }
}

fn judge(
    metric: &ComparisonMetric,
    effect: &Effect,
    baseline: &CellRecord,
    candidate: &CellRecord,
) -> (Verdict, &'static str) {
    if effect.baseline_count.min(effect.candidate_count) < MINIMUM_COMPARISON_SAMPLES {
        return (Verdict::Inconclusive, "insufficient_samples");
    }
    let Some(interval) = effect.interval else {
        return (Verdict::Inconclusive, "insufficient_samples");
    };
    let decreased = interval.upper < 0.0;
    let increased = interval.lower > 0.0;
    if !decreased && !increased {
        return (Verdict::Inconclusive, "interval_includes_zero");
    }
    if decreased != metric.lower_is_better {
        return (Verdict::Regression, "interval_excludes_zero");
    }
    if metric.depends_on_completion_length && completion_shifted(baseline, candidate) {
        return (Verdict::Confounded, "completion_length_changed");
    }
    if usable_response_rate(candidate) < usable_response_rate(baseline) {
        return (Verdict::RejectedReliability, "reliability_degraded");
    }
    (Verdict::Improvement, "interval_excludes_zero")
}

fn completion_shifted(baseline: &CellRecord, candidate: &CellRecord) -> bool {
    let reference = percentile(
        &sorted(&named_metric_values(baseline, "completion_tokens")),
        0.5,
    );
    let alternative = percentile(
        &sorted(&named_metric_values(candidate, "completion_tokens")),
        0.5,
    );
    match (reference, alternative) {
        (Some(before), Some(after)) => (after - before).abs() > COMPLETION_SHIFT_TOLERANCE * before,
        _ => true,
    }
}

fn usable_response_rate(cell: &CellRecord) -> f64 {
    let attempted = measured_observations(cell).len();
    let usable = successful_observations(cell)
        .iter()
        .filter(|observation| observation.visible_characters > 0)
        .count();
    usable as f64 / attempted.max(1) as f64
}

fn comparable_configuration(configuration: &Json) -> BTreeMap<String, String> {
    let mut comparable = flattened(configuration);
    comparable.remove("name");
    let endpoint = configuration
        .at(&["target", "base_url"])
        .and_then(Json::as_str)
        .and_then(|url| Endpoint::parse(url).ok());
    if let Some(endpoint) = endpoint {
        comparable.insert("target.base_url".to_string(), endpoint.host);
    }
    comparable
}

fn flattened(document: &Json) -> BTreeMap<String, String> {
    let mut entries = BTreeMap::new();
    flatten_into("", document, &mut entries);
    entries
}

fn flatten_into(path: &str, value: &Json, entries: &mut BTreeMap<String, String>) {
    match value {
        Json::Object(members) => {
            for (key, member) in members {
                let separator = if path.is_empty() { "" } else { "." };
                flatten_into(&format!("{path}{separator}{key}"), member, entries);
            }
        }
        _ => {
            entries.insert(path.to_string(), value.to_string());
        }
    }
}

fn changed_paths(
    baseline: &BTreeMap<String, String>,
    candidate: &BTreeMap<String, String>,
) -> Vec<String> {
    let paths: BTreeSet<&String> = baseline.keys().chain(candidate.keys()).collect();
    paths
        .into_iter()
        .filter(|path| baseline.get(*path) != candidate.get(*path))
        .map(|path| path.to_string())
        .collect()
}

fn cache_manipulation(cell: &CellRecord, summary: &CellSummary) -> &'static str {
    let Some(utilization) = summary.cache_utilization.known() else {
        return "unverifiable";
    };
    let effective = match cell.plan.spec.cache_mode {
        CacheMode::Cold => *utilization <= COLD_UTILIZATION_CEILING,
        CacheMode::Warm => *utilization >= WARM_UTILIZATION_FLOOR,
    };
    if effective {
        "confirmed"
    } else {
        "violated"
    }
}

fn memory_peak(cell: &CellRecord, metric: TelemetryMetric) -> Observed<f64> {
    let matching: Vec<&Observed<f64>> = cell
        .telemetry
        .iter()
        .filter(|entry| entry.metric == metric.as_str())
        .map(|entry| &entry.peak)
        .collect();
    let highest = matching
        .iter()
        .filter_map(|peak| peak.known().copied())
        .reduce(f64::max);
    match (highest, matching.first()) {
        (Some(value), _) => Observed::Known(value),
        (None, Some(Observed::Unknown(reason))) => Observed::unknown(reason),
        _ => Observed::unknown(COLLECTOR_NOT_CONFIGURED),
    }
}

fn notices(record: &ExperimentRecord, summaries: &[CellSummary]) -> Vec<String> {
    let mut notices = Vec::new();
    match record.header.evidence_class {
        EvidenceClass::Simulated => notices.push(
            "Simulated evidence: values characterize the mock server and the profiler, not an inference engine."
                .to_string(),
        ),
        EvidenceClass::Unverified => notices.push(
            "Unverified evidence: no request to the declared live endpoint succeeded.".to_string(),
        ),
        EvidenceClass::Live => {}
    }
    for (cell, summary) in record.cells.iter().zip(summaries) {
        let key = cell.plan.spec.key();
        if summary.attempted < MINIMUM_TAIL_SAMPLES {
            notices.push(format!(
                "{key}: p95 rests on fewer than {MINIMUM_TAIL_SAMPLES} requests and is dominated by the slowest."
            ));
        }
        if summary.failed > 0 {
            notices.push(format!(
                "{key}: latency statistics exclude {} failed requests.",
                summary.failed
            ));
        }
        if cache_manipulation(cell, summary) == "violated" {
            notices.push(format!(
                "{key}: reported cache utilization contradicts the declared cache mode."
            ));
        }
    }
    notices
}

fn header_document(header: &ExperimentHeader) -> Json {
    Json::object(vec![
        ("experiment_id", header.experiment_id.into()),
        ("name", header.name.as_str().into()),
        ("config_sha256", header.config_sha256.as_str().into()),
        ("profiler_version", header.profiler_version.as_str().into()),
        (
            "declared_evidence",
            header.declared_evidence.as_str().into(),
        ),
        ("evidence_class", header.evidence_class.as_str().into()),
        ("status", header.status.as_str().into()),
        ("run_nonce", header.run_nonce.into()),
        ("started_unix_ms", header.started_unix_ms.into()),
        ("finished_unix_ms", header.finished_unix_ms.into()),
    ])
}

fn cell_document(
    cell: &CellRecord,
    summary: &CellSummary,
    factor_effects: &BTreeMap<i64, Vec<Effect>>,
) -> Json {
    let succeeded = summary.attempted - summary.failed;
    let mut metrics = BTreeMap::new();
    for entry in &summary.metrics {
        metrics.insert(
            entry.metric.to_string(),
            distribution_document(entry, succeeded),
        );
    }
    let mut failures = BTreeMap::new();
    for (kind, count) in &summary.failures {
        failures.insert(kind.clone(), Json::from(*count));
    }
    let mut memory_peaks = BTreeMap::new();
    for metric in MEMORY_METRICS {
        memory_peaks.insert(
            metric.as_str().to_string(),
            observed_document(&memory_peak(cell, metric)),
        );
    }
    let effects: Vec<Json> = factor_effects
        .get(&cell.cell_id)
        .map(|effects| effects.iter().map(effect_document).collect())
        .unwrap_or_default();
    Json::object(vec![
        ("cell_key", cell.plan.spec.key().into()),
        ("execution_order", cell.execution_order.into()),
        ("factors", cell_to_json(&cell.plan.spec)),
        ("is_baseline", cell.plan.is_baseline.into()),
        ("varied_factors", cell.plan.varied_factors.clone().into()),
        ("wall_ms", cell.wall_ms.into()),
        (
            "reliability",
            Json::object(vec![
                ("attempted", summary.attempted.into()),
                ("failed", summary.failed.into()),
                ("failure_rate", summary.failure_rate().into()),
                (
                    "failure_rate_interval_95",
                    interval_document(summary.failure_interval),
                ),
                ("failures", Json::Object(failures)),
                (
                    "visible_response_rate",
                    observed_document(&summary.visible_response_rate),
                ),
            ]),
        ),
        (
            "throughput",
            Json::object(vec![
                (
                    "requests_per_second",
                    observed_document(&summary.requests_per_second),
                ),
                (
                    "output_tokens_per_second",
                    observed_document(&summary.output_tokens_per_second),
                ),
            ]),
        ),
        (
            "cache",
            Json::object(vec![
                ("utilization", observed_document(&summary.cache_utilization)),
                ("manipulation", cache_manipulation(cell, summary).into()),
            ]),
        ),
        ("metrics", Json::Object(metrics)),
        ("memory_peaks", Json::Object(memory_peaks)),
        (
            "telemetry",
            Json::Array(cell.telemetry.iter().map(telemetry_document).collect()),
        ),
        (
            "unobserved_phases",
            Json::object(vec![
                ("queueing", "not_exposed_by_protocol".into()),
                ("tool_execution", "not_exercised_by_workload".into()),
            ]),
        ),
        ("effects_versus_baseline_cell", effects.into()),
    ])
}

fn telemetry_document(entry: &TelemetrySummary) -> Json {
    Json::object(vec![
        ("metric", entry.metric.as_str().into()),
        ("device", entry.device.as_str().into()),
        ("samples", entry.samples.into()),
        ("known_samples", entry.known_samples.into()),
        ("mean", observed_document(&entry.mean)),
        ("peak", observed_document(&entry.peak)),
    ])
}

fn distribution_document(entry: &MetricSummary, succeeded: usize) -> Json {
    match &entry.value {
        Observed::Known(distribution) => Json::object(vec![
            ("status", "known".into()),
            ("unit", entry.unit.into()),
            ("count", distribution.count.into()),
            ("missing", (succeeded - distribution.count).into()),
            ("minimum", distribution.minimum.into()),
            ("mean", distribution.mean.into()),
            ("standard_deviation", distribution.standard_deviation.into()),
            ("p50", distribution.p50.into()),
            (
                "p50_interval_95",
                interval_document(distribution.p50_interval),
            ),
            ("p95", distribution.p95.into()),
            (
                "p95_interval_95",
                interval_document(distribution.p95_interval),
            ),
            ("maximum", distribution.maximum.into()),
        ]),
        Observed::Unknown(reason) => Json::object(vec![
            ("status", "unknown".into()),
            ("unit", entry.unit.into()),
            ("reason", reason.as_str().into()),
        ]),
    }
}

fn comparison_document(comparison: &Comparison) -> Json {
    Json::object(vec![
        ("baseline_experiment", header_document(&comparison.baseline)),
        (
            "changed_variables",
            comparison.changed_variables.clone().into(),
        ),
        (
            "changed_environment",
            comparison.changed_environment.clone().into(),
        ),
        ("unmatched_cells", comparison.unmatched_cells.clone().into()),
        ("familywise_error_rate", FAMILYWISE_ERROR_RATE.into()),
        ("confidence_level", comparison.confidence.into()),
        (
            "judgements",
            Json::Array(
                comparison
                    .judgements
                    .iter()
                    .map(|judgement| {
                        Json::object(vec![
                            ("cell_key", judgement.cell_key.as_str().into()),
                            ("effect", effect_document(&judgement.effect)),
                            ("verdict", judgement.verdict.as_str().into()),
                            ("rationale", judgement.rationale.into()),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn effect_document(effect: &Effect) -> Json {
    Json::object(vec![
        ("metric", effect.metric.into()),
        ("baseline_count", effect.baseline_count.into()),
        ("candidate_count", effect.candidate_count.into()),
        ("baseline_p50", effect.baseline_p50.into()),
        ("candidate_p50", effect.candidate_p50.into()),
        (
            "absolute_change",
            (effect.candidate_p50 - effect.baseline_p50).into(),
        ),
        ("relative_change", relative_change(effect).into()),
        ("change_interval", interval_document(effect.interval)),
    ])
}

fn relative_change(effect: &Effect) -> Option<f64> {
    (effect.baseline_p50 != 0.0)
        .then(|| (effect.candidate_p50 - effect.baseline_p50) / effect.baseline_p50)
}

fn interval_document(interval: Option<Interval>) -> Json {
    match interval {
        Some(bounds) => vec![bounds.lower, bounds.upper].into(),
        None => Json::Null,
    }
}

fn observed_document(value: &Observed<f64>) -> Json {
    match value {
        Observed::Known(number) => Json::object(vec![
            ("status", "known".into()),
            ("value", (*number).into()),
        ]),
        Observed::Unknown(reason) => Json::object(vec![
            ("status", "unknown".into()),
            ("reason", reason.as_str().into()),
        ]),
    }
}

fn cell_table(
    record: &ExperimentRecord,
    summaries: &[CellSummary],
    comparison: Option<&Comparison>,
) -> String {
    let mut lines = Vec::new();
    for (cell, summary) in record.cells.iter().zip(summaries) {
        let columns = cell_columns(&record.header, cell, summary, comparison);
        if lines.is_empty() {
            let names: Vec<String> = columns.iter().map(|(name, _)| name.clone()).collect();
            lines.push(names.join(","));
        }
        let values: Vec<String> = columns.iter().map(|(_, value)| csv_field(value)).collect();
        lines.push(values.join(","));
    }
    lines.push(String::new());
    lines.join("\n")
}

fn cell_columns(
    header: &ExperimentHeader,
    cell: &CellRecord,
    summary: &CellSummary,
    comparison: Option<&Comparison>,
) -> Vec<(String, String)> {
    let spec = &cell.plan.spec;
    let mut columns = vec![
        column("experiment_id", header.experiment_id.to_string()),
        column("evidence_class", header.evidence_class.as_str().to_string()),
        column("config_sha256", header.config_sha256.clone()),
        column("cell_key", spec.key()),
        column("is_baseline", cell.plan.is_baseline.to_string()),
        column("prompt_words", spec.prompt_words.to_string()),
        column("completion_budget", spec.completion_budget.to_string()),
        column("cache_mode", spec.cache_mode.as_str().to_string()),
        column("concurrency", spec.concurrency.to_string()),
        column("streaming", spec.streaming.to_string()),
        column("attempted", summary.attempted.to_string()),
        column("failed", summary.failed.to_string()),
        column("failure_rate", number_text(Some(summary.failure_rate()))),
        column(
            "failure_rate_lower_95",
            number_text(summary.failure_interval.map(|bounds| bounds.lower)),
        ),
        column(
            "failure_rate_upper_95",
            number_text(summary.failure_interval.map(|bounds| bounds.upper)),
        ),
        column(
            "requests_per_second",
            number_text(summary.requests_per_second.known().copied()),
        ),
        column(
            "output_tokens_per_second",
            number_text(summary.output_tokens_per_second.known().copied()),
        ),
        column(
            "visible_response_rate",
            number_text(summary.visible_response_rate.known().copied()),
        ),
        column(
            "cache_manipulation",
            cache_manipulation(cell, summary).to_string(),
        ),
    ];
    for entry in &summary.metrics {
        let distribution = entry.value.known();
        for (statistic, value) in [
            ("count", distribution.map(|known| known.count as f64)),
            ("p50", distribution.map(|known| known.p50)),
            ("p95", distribution.map(|known| known.p95)),
        ] {
            let name = format!("{}_{statistic}", entry.metric);
            columns.push(column(&name, number_text(value)));
        }
    }
    for metric in MEMORY_METRICS {
        let name = format!("{}_peak", metric.as_str());
        let peak = memory_peak(cell, metric).known().copied();
        columns.push(column(&name, number_text(peak)));
    }
    for metric in &COMPARISON_METRICS {
        let judgement = comparison.and_then(|comparison| {
            comparison.judgements.iter().find(|judgement| {
                judgement.cell_key == spec.key() && judgement.effect.metric == metric.name
            })
        });
        let change = judgement.and_then(|judgement| relative_change(&judgement.effect));
        let verdict = judgement.map_or("unknown", |judgement| judgement.verdict.as_str());
        columns.push(column(
            &format!("{}_relative_change", metric.name),
            number_text(change),
        ));
        columns.push(column(
            &format!("{}_verdict", metric.name),
            verdict.to_string(),
        ));
    }
    columns
}

fn column(name: &str, value: String) -> (String, String) {
    (name.to_string(), value)
}

fn number_text(value: Option<f64>) -> String {
    match value {
        Some(number) => format!("{number:?}"),
        None => "unknown".to_string(),
    }
}

fn csv_field(value: &str) -> String {
    if value.contains(|symbol: char| ",\"\r\n".contains(symbol)) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}
