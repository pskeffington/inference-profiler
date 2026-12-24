use crate::config::{CellOrder, DesignKind, FactorLevels, WorkloadConfig};
use crate::contracts::{CacheMode, CellSpec, RequestPhase};
use crate::digest::sha256_hex;
use crate::statistics::SplitMix64;

const VOCABULARY: [&str; 48] = [
    "time", "water", "light", "stone", "river", "field", "house", "paper", "green", "sound",
    "world", "table", "night", "point", "board", "plant", "metal", "cloud", "north", "south",
    "glass", "bread", "chair", "train", "music", "horse", "beach", "clock", "dream", "earth",
    "flame", "grain", "heart", "index", "joint", "layer", "month", "ocean", "phase", "queen",
    "range", "scale", "tower", "union", "value", "wheel", "youth", "zebra",
];

const CLOSING_INSTRUCTION: [&str; 8] = [
    "Continue",
    "this",
    "text",
    "with",
    "many",
    "ordinary",
    "complete",
    "sentences.",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedCell {
    pub spec: CellSpec,
    pub is_baseline: bool,
    pub varied_factors: Vec<String>,
}

pub fn build_plan(workload: &WorkloadConfig) -> Vec<PlannedCell> {
    let baseline = &workload.baseline;
    let candidates = match workload.design {
        DesignKind::OneFactorAtATime => single_factor_specs(baseline, &workload.factors),
        DesignKind::FullFactorial => factorial_specs(baseline, &workload.factors),
    };
    let mut specs = vec![baseline.clone()];
    for candidate in candidates {
        if !specs.contains(&candidate) {
            specs.push(candidate);
        }
    }
    let mut cells: Vec<PlannedCell> = specs
        .into_iter()
        .map(|spec| {
            let varied_factors = varied_factors(baseline, &spec);
            PlannedCell {
                is_baseline: varied_factors.is_empty(),
                varied_factors,
                spec,
            }
        })
        .collect();
    if workload.order == CellOrder::Randomized {
        SplitMix64::new(workload.seed).shuffle(&mut cells);
    }
    cells
}

pub fn synthetic_prompt(
    seed: u64,
    run_nonce: u64,
    spec: &CellSpec,
    phase: RequestPhase,
    sequence: u32,
) -> String {
    let distinguisher = match spec.cache_mode {
        CacheMode::Cold => format!("{}-{sequence}", phase.as_str()),
        CacheMode::Warm => "shared".to_string(),
    };
    let identity = format!("{seed}-{run_nonce}-{}-{distinguisher}", spec.key());
    let digest = sha256_hex(identity.as_bytes());
    let prefix = &digest[..16];
    let mut generator = SplitMix64::new(u64::from_str_radix(prefix, 16).unwrap_or(seed));
    let filler = (spec.prompt_words as usize).saturating_sub(CLOSING_INSTRUCTION.len() + 1);
    let mut words = Vec::with_capacity(spec.prompt_words as usize);
    words.push(prefix);
    for _ in 0..filler {
        words.push(VOCABULARY[generator.below(VOCABULARY.len())]);
    }
    words.extend(CLOSING_INSTRUCTION);
    words.join(" ")
}

fn single_factor_specs(baseline: &CellSpec, factors: &FactorLevels) -> Vec<CellSpec> {
    let mut specs = Vec::new();
    for level in &factors.prompt_words {
        let mut spec = baseline.clone();
        spec.prompt_words = *level;
        specs.push(spec);
    }
    for level in &factors.completion_budget {
        let mut spec = baseline.clone();
        spec.completion_budget = *level;
        specs.push(spec);
    }
    for level in &factors.cache_mode {
        let mut spec = baseline.clone();
        spec.cache_mode = *level;
        specs.push(spec);
    }
    for level in &factors.concurrency {
        let mut spec = baseline.clone();
        spec.concurrency = *level;
        specs.push(spec);
    }
    for level in &factors.streaming {
        let mut spec = baseline.clone();
        spec.streaming = *level;
        specs.push(spec);
    }
    specs
}

fn factorial_specs(baseline: &CellSpec, factors: &FactorLevels) -> Vec<CellSpec> {
    let mut specs = Vec::new();
    for prompt_words in levels(&factors.prompt_words, baseline.prompt_words) {
        for completion_budget in levels(&factors.completion_budget, baseline.completion_budget) {
            for cache_mode in levels(&factors.cache_mode, baseline.cache_mode) {
                for concurrency in levels(&factors.concurrency, baseline.concurrency) {
                    for streaming in levels(&factors.streaming, baseline.streaming) {
                        specs.push(CellSpec {
                            prompt_words,
                            completion_budget,
                            cache_mode,
                            concurrency,
                            streaming,
                        });
                    }
                }
            }
        }
    }
    specs
}

fn levels<T: Copy>(declared: &[T], fallback: T) -> Vec<T> {
    if declared.is_empty() {
        vec![fallback]
    } else {
        declared.to_vec()
    }
}

fn varied_factors(baseline: &CellSpec, spec: &CellSpec) -> Vec<String> {
    let comparisons = [
        ("prompt_words", spec.prompt_words != baseline.prompt_words),
        (
            "completion_budget",
            spec.completion_budget != baseline.completion_budget,
        ),
        ("cache_mode", spec.cache_mode != baseline.cache_mode),
        ("concurrency", spec.concurrency != baseline.concurrency),
        ("streaming", spec.streaming != baseline.streaming),
    ];
    comparisons
        .iter()
        .filter(|(_, differs)| *differs)
        .map(|(factor, _)| factor.to_string())
        .collect()
}
