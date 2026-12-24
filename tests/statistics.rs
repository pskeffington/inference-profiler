use inference_profiler::statistics::{percentile, sorted, summarize, wilson_interval, SplitMix64};

#[test]
fn sorting() {
    assert_eq!(sorted(&[3.0, 1.0, 2.0]), vec![1.0, 2.0, 3.0]);
}

#[test]
fn median() {
    assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 0.5), Some(2.5));
}

#[test]
fn empty_distribution() {
    assert!(summarize(&[], 42).is_none());
}

#[test]
fn distribution_summary() {
    let result = summarize(&[1.0, 2.0, 3.0], 42).unwrap();

    assert_eq!(result.count, 3);
    assert_eq!(result.minimum, 1.0);
    assert_eq!(result.maximum, 3.0);
    assert_eq!(result.mean, 2.0);
    assert_eq!(result.p50, 2.0);
}

#[test]
fn deterministic_rng() {
    let mut a = SplitMix64::new(42);
    let mut b = SplitMix64::new(42);

    for _ in 0..100 {
        assert_eq!(a.next_u64(), b.next_u64());
    }
}

#[test]
fn wilson_reference_interval() {
    let interval = wilson_interval(50, 100).unwrap();

    assert!((interval.lower - 0.4038).abs() < 0.0002);
    assert!((interval.upper - 0.5962).abs() < 0.0002);
}
