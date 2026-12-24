use std::env;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::Instant;

use crate::client::{InferenceClient, RequestShape};
use crate::config::ExperimentConfig;
use crate::contracts::{
    milliseconds, CellMeasurement, CellSpec, EvidenceClass, ExperimentStatus, RequestPhase,
    RequestRecord,
};
use crate::error::ProfilerError;
use crate::json::Json;
use crate::plan::{build_plan, synthetic_prompt};
use crate::report::summarize_cell;
use crate::store::Store;
use crate::telemetry::{CollectorSet, TelemetrySampler};

#[derive(Debug, Default)]
struct EvidenceTally {
    marker_seen: bool,
    response_succeeded: bool,
}

impl EvidenceTally {
    fn absorb(&mut self, requests: &[RequestRecord]) {
        for request in requests {
            self.marker_seen |= request.observation.simulated_endpoint;
            self.response_succeeded |= request.observation.failure.is_none();
        }
    }

    fn classify(&self, declared: EvidenceClass) -> EvidenceClass {
        if self.marker_seen || declared == EvidenceClass::Simulated {
            EvidenceClass::Simulated
        } else if self.response_succeeded {
            EvidenceClass::Live
        } else {
            EvidenceClass::Unverified
        }
    }
}

pub fn run_experiment(
    config: &ExperimentConfig,
    store: &Store,
    collectors: CollectorSet,
    run_nonce: u64,
) -> Result<i64, ProfilerError> {
    let client = InferenceClient::new(config)?;
    let experiment_id = store.begin_experiment(config, run_nonce, &describe_environment())?;
    let mut tally = EvidenceTally::default();
    let outcome = measure_plan(
        config,
        store,
        &client,
        collectors,
        run_nonce,
        experiment_id,
        &mut tally,
    );
    let evidence = tally.classify(config.declared_evidence);
    if let Err(error) = outcome {
        store.conclude_experiment(experiment_id, ExperimentStatus::Failed, evidence)?;
        return Err(error);
    }
    store.conclude_experiment(experiment_id, ExperimentStatus::Completed, evidence)?;
    for cell in &store.load_experiment(experiment_id)?.cells {
        store.record_summaries(cell.cell_id, &summarize_cell(cell).metrics)?;
    }
    Ok(experiment_id)
}

fn measure_plan(
    config: &ExperimentConfig,
    store: &Store,
    client: &InferenceClient,
    collectors: CollectorSet,
    run_nonce: u64,
    experiment_id: i64,
    tally: &mut EvidenceTally,
) -> Result<(), ProfilerError> {
    let workload = &config.workload;
    let mut collectors = collectors;
    for (execution_order, plan) in (0..).zip(build_plan(workload)) {
        if execution_order > 0 && !workload.cooldown.is_zero() {
            thread::sleep(workload.cooldown);
        }
        let prompts = |phase: RequestPhase, total: u32| -> Vec<String> {
            (0..total)
                .map(|sequence| {
                    synthetic_prompt(workload.seed, run_nonce, &plan.spec, phase, sequence)
                })
                .collect()
        };
        let warmup_prompts = prompts(
            RequestPhase::Warmup,
            workload.warmup_requests * plan.spec.concurrency,
        );
        let measured_prompts = prompts(RequestPhase::Measured, workload.requests_per_cell);
        let mut requests =
            drive_requests(client, &plan.spec, RequestPhase::Warmup, &warmup_prompts)?;
        let sampler = TelemetrySampler::start(collectors, config.telemetry.interval);
        let outcome = drive_requests(
            client,
            &plan.spec,
            RequestPhase::Measured,
            &measured_prompts,
        );
        let (returned_collectors, telemetry) = sampler.finish()?;
        collectors = returned_collectors;
        let measured = outcome?;
        let wall_ms = active_wall_ms(&measured);
        requests.extend(measured);
        tally.absorb(&requests);
        let measurement = CellMeasurement {
            plan,
            wall_ms,
            requests,
            telemetry,
        };
        store.record_cell(experiment_id, execution_order, &measurement)?;
    }
    Ok(())
}

fn drive_requests(
    client: &InferenceClient,
    spec: &CellSpec,
    phase: RequestPhase,
    prompts: &[String],
) -> Result<Vec<RequestRecord>, ProfilerError> {
    let workers = (spec.concurrency as usize).min(prompts.len());
    let shape = RequestShape {
        completion_budget: spec.completion_budget,
        streaming: spec.streaming,
    };
    let next = AtomicUsize::new(0);
    let barrier = Barrier::new(workers);
    let origin = Instant::now();
    let mut records = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(scope.spawn(|| {
                barrier.wait();
                drain_queue(client, prompts, shape, phase, &next, origin)
            }));
        }
        let mut collected = Vec::with_capacity(prompts.len());
        for handle in handles {
            match handle.join() {
                Ok(records) => collected.extend(records),
                Err(_) => {
                    return Err(ProfilerError::Execution(
                        "request worker panicked".to_string(),
                    ))
                }
            }
        }
        Ok(collected)
    })?;
    records.sort_by_key(|record: &RequestRecord| record.sequence);
    Ok(records)
}

fn drain_queue(
    client: &InferenceClient,
    prompts: &[String],
    shape: RequestShape,
    phase: RequestPhase,
    next: &AtomicUsize,
    origin: Instant,
) -> Vec<RequestRecord> {
    let mut records = Vec::new();
    loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(prompt) = prompts.get(index) else {
            return records;
        };
        let started_ms = milliseconds(origin.elapsed());
        records.push(RequestRecord {
            phase,
            sequence: index as u32,
            started_ms,
            observation: client.execute(prompt, shape),
        });
    }
}

fn active_wall_ms(records: &[RequestRecord]) -> f64 {
    let first = records
        .iter()
        .map(|record| record.started_ms)
        .fold(f64::INFINITY, f64::min);
    let last = records
        .iter()
        .map(|record| record.started_ms + record.observation.end_to_end_ms)
        .fold(0.0, f64::max);
    (last - first).max(0.0)
}

fn describe_environment() -> Json {
    let processors = thread::available_parallelism()
        .ok()
        .map(|count| count.get());
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|release| release.trim().to_string());
    let processor_model = fs::read_to_string("/proc/cpuinfo").ok().and_then(|text| {
        text.lines()
            .find(|line| line.starts_with("model name"))
            .and_then(|line| line.split_once(':'))
            .map(|(_, model)| model.trim().to_string())
    });
    Json::object(vec![
        ("operating_system", env::consts::OS.into()),
        ("architecture", env::consts::ARCH.into()),
        ("logical_processors", processors.into()),
        ("kernel_release", kernel.into()),
        ("processor_model", processor_model.into()),
    ])
}
