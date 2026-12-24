pub const RESAMPLES: usize = 2000;
pub const MINIMUM_TAIL_SAMPLES: usize = 20;

const STANDARD_NORMAL_975: f64 = 1.959963984540054;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Interval {
    pub lower: f64,
    pub upper: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Distribution {
    pub count: usize,
    pub minimum: f64,
    pub mean: f64,
    pub maximum: f64,
    pub standard_deviation: Option<f64>,
    pub p50: f64,
    pub p95: f64,
    pub p50_interval: Option<Interval>,
    pub p95_interval: Option<Interval>,
}

#[derive(Clone, Debug)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        SplitMix64 { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
        let mut mixed = self.state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d049bb133111eb);
        mixed ^ (mixed >> 31)
    }

    pub fn below(&mut self, bound: usize) -> usize {
        ((u128::from(self.next_u64()) * bound as u128) >> 64) as usize
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            let other = self.below(index + 1);
            items.swap(index, other);
        }
    }
}

pub fn sorted(values: &[f64]) -> Vec<f64> {
    let mut ordered = values.to_vec();
    ordered.sort_by(|left, right| left.total_cmp(right));
    ordered
}

pub fn percentile(ordered: &[f64], quantile: f64) -> Option<f64> {
    let last = ordered.len().checked_sub(1)?;
    let position = quantile * last as f64;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    let weight = position - lower as f64;
    Some(ordered[lower] + weight * (ordered[upper] - ordered[lower]))
}

pub fn summarize(values: &[f64], seed: u64) -> Option<Distribution> {
    let ordered = sorted(values);
    let count = ordered.len();
    let p50 = percentile(&ordered, 0.5)?;
    let p95 = percentile(&ordered, 0.95)?;
    let mean = ordered.iter().sum::<f64>() / count as f64;
    let squared: f64 = ordered.iter().map(|value| (value - mean).powi(2)).sum();
    let p95_interval = if count >= MINIMUM_TAIL_SAMPLES {
        bootstrap_percentile(&ordered, 0.95, 0.95, seed)
    } else {
        None
    };
    Some(Distribution {
        count,
        minimum: ordered[0],
        mean,
        maximum: ordered[count - 1],
        standard_deviation: (count > 1).then(|| (squared / (count - 1) as f64).sqrt()),
        p50,
        p95,
        p50_interval: bootstrap_percentile(&ordered, 0.5, 0.95, seed),
        p95_interval,
    })
}

pub fn bootstrap_percentile(
    values: &[f64],
    quantile: f64,
    confidence: f64,
    seed: u64,
) -> Option<Interval> {
    if values.len() < 2 {
        return None;
    }
    let mut generator = SplitMix64::new(seed);
    let mut estimates = Vec::with_capacity(RESAMPLES);
    for _ in 0..RESAMPLES {
        estimates.push(resampled_percentile(values, quantile, &mut generator)?);
    }
    central_interval(&estimates, confidence)
}

pub fn bootstrap_difference(
    baseline: &[f64],
    candidate: &[f64],
    quantile: f64,
    confidence: f64,
    seed: u64,
) -> Option<Interval> {
    if baseline.len() < 2 || candidate.len() < 2 {
        return None;
    }
    let mut generator = SplitMix64::new(seed);
    let mut differences = Vec::with_capacity(RESAMPLES);
    for _ in 0..RESAMPLES {
        let reference = resampled_percentile(baseline, quantile, &mut generator)?;
        let alternative = resampled_percentile(candidate, quantile, &mut generator)?;
        differences.push(alternative - reference);
    }
    central_interval(&differences, confidence)
}

pub fn wilson_interval(events: usize, trials: usize) -> Option<Interval> {
    if trials == 0 {
        return None;
    }
    let count = trials as f64;
    let proportion = events as f64 / count;
    let squared = STANDARD_NORMAL_975 * STANDARD_NORMAL_975;
    let denominator = 1.0 + squared / count;
    let center = (proportion + squared / (2.0 * count)) / denominator;
    let spread = proportion * (1.0 - proportion) / count + squared / (4.0 * count * count);
    let margin = STANDARD_NORMAL_975 * spread.sqrt() / denominator;
    Some(Interval {
        lower: (center - margin).max(0.0),
        upper: (center + margin).min(1.0),
    })
}

fn resampled_percentile(
    values: &[f64],
    quantile: f64,
    generator: &mut SplitMix64,
) -> Option<f64> {
    let resample: Vec<f64> = (0..values.len())
        .map(|_| values[generator.below(values.len())])
        .collect();
    percentile(&sorted(&resample), quantile)
}

fn central_interval(estimates: &[f64], confidence: f64) -> Option<Interval> {
    let ordered = sorted(estimates);
    let tail = (1.0 - confidence) / 2.0;
    Some(Interval {
        lower: percentile(&ordered, tail)?,
        upper: percentile(&ordered, 1.0 - tail)?,
    })
}
