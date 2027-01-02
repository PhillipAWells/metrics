//! Samplers (M2-2).

use pawells_metrics::{
    AlwaysOff, AlwaysOn, Attributes, Decision, ParentBased, Sampler, SpanContext, SpanId, SpanKind,
    TelemetryError, TraceId, TraceIdRatio,
};

const VECTORS: &str = include_str!("golden/traceidratio_vectors.txt");
const RATIOS: [f64; 6] = [0.0, 0.1, 0.25, 0.5, 0.9, 1.0];

fn trace(n: u8) -> TraceId {
    TraceId::from_bytes([n; 16]).unwrap()
}

fn decide(s: &dyn Sampler, parent: Option<&SpanContext>, id: TraceId) -> Decision {
    s.should_sample(parent, id, "work", SpanKind::Internal, &Attributes::new())
}

fn parent(sampled: bool, remote: bool) -> SpanContext {
    SpanContext::new(trace(7), SpanId::from_bytes([7; 8]).unwrap(), sampled).with_remote(remote)
}

/// Splitmix64, a fixed-seed generator for the property test.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[test]
fn ratio_zero_samples_nothing_and_one_samples_everything() {
    let zero = TraceIdRatio::new(0.0).unwrap();
    let one = TraceIdRatio::new(1.0).unwrap();
    let mut rng = Rng(1);
    for _ in 0..1000 {
        let mut bytes = [0_u8; 16];
        bytes[..8].copy_from_slice(&rng.next().to_be_bytes());
        bytes[8..].copy_from_slice(&rng.next().to_be_bytes());
        let Some(id) = TraceId::from_bytes(bytes) else {
            continue;
        };
        assert_eq!(decide(&zero, None, id), Decision::Drop);
        assert_eq!(decide(&one, None, id), Decision::Sample);
    }
    let max = trace(0xff);
    assert_eq!(decide(&one, None, max), Decision::Sample);
    assert_eq!(decide(&zero, None, max), Decision::Drop);
}

#[test]
fn stored_vectors_are_reproduced() {
    let samplers: Vec<TraceIdRatio> = RATIOS
        .iter()
        .map(|r| TraceIdRatio::new(*r).unwrap())
        .collect();
    let mut rows = 0;
    for line in VECTORS
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let mut fields = line.split(' ');
        let id: TraceId = fields.next().unwrap().parse().unwrap();
        let expected: Vec<&str> = fields.collect();
        assert_eq!(expected.len(), RATIOS.len(), "{line}");
        for (sampler, want) in samplers.iter().zip(expected) {
            let got = if decide(sampler, None, id).is_sampled() {
                "1"
            } else {
                "0"
            };
            assert_eq!(got, want, "{line} at threshold {}", sampler.threshold());
        }
        rows += 1;
    }
    assert!(rows >= 50, "only {rows} vectors");
}

#[test]
fn thresholds_match_the_documented_values() {
    let expected: [u64; 6] = [
        0,
        7_205_759_403_792_794,
        18_014_398_509_481_984,
        36_028_797_018_963_968,
        64_851_834_634_135_144,
        72_057_594_037_927_936,
    ];
    for (ratio, want) in RATIOS.iter().zip(expected) {
        assert_eq!(TraceIdRatio::new(*ratio).unwrap().threshold(), want);
    }
}

#[test]
fn sampling_is_monotonic_in_the_ratio() {
    let ratios = [0.0, 0.01, 0.1, 0.25, 0.5, 0.75, 0.9, 0.999, 1.0];
    let samplers: Vec<TraceIdRatio> = ratios
        .iter()
        .map(|r| TraceIdRatio::new(*r).unwrap())
        .collect();
    let mut rng = Rng(0xA5EC);
    for _ in 0..5000 {
        let mut bytes = [0_u8; 16];
        bytes[..8].copy_from_slice(&rng.next().to_be_bytes());
        bytes[8..].copy_from_slice(&rng.next().to_be_bytes());
        let Some(id) = TraceId::from_bytes(bytes) else {
            continue;
        };
        let mut seen = false;
        for sampler in &samplers {
            let now = sampler.samples(id);
            assert!(
                now || !seen,
                "a lower ratio sampled but a higher one did not"
            );
            seen = now;
        }
    }
}

#[test]
fn invalid_ratio_is_config_error() {
    for bad in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.1,
        1.000_001,
        2.0,
    ] {
        assert_eq!(TraceIdRatio::new(bad), Err(TelemetryError::Config), "{bad}");
    }
    assert!(TraceIdRatio::new(-0.0).is_ok());
}

#[test]
fn parent_based_follows_local_parent_flag() {
    let sampler = ParentBased::new(AlwaysOff);
    let id = trace(1);
    assert_eq!(
        decide(&sampler, Some(&parent(true, false)), id),
        Decision::Sample
    );
    assert_eq!(
        decide(&sampler, Some(&parent(false, false)), id),
        Decision::Drop
    );
    assert_eq!(decide(&sampler, None, id), Decision::Drop);
    let on = ParentBased::new(AlwaysOn);
    assert_eq!(decide(&on, None, id), Decision::Sample);
    assert_eq!(decide(&on, Some(&parent(false, false)), id), Decision::Drop);
    let custom = ParentBased::new(AlwaysOn).with_local_parent_not_sampled(AlwaysOn);
    assert_eq!(
        decide(&custom, Some(&parent(false, false)), id),
        Decision::Sample
    );
}

#[test]
fn remote_parent_flag_ignored_by_default() {
    let sampler = ParentBased::new(AlwaysOn);
    assert!(!sampler.trust_remote_sampling());
    // An unsampled remote parent is treated as no parent: the root sampler decides.
    assert_eq!(
        decide(&sampler, Some(&parent(false, true)), trace(1)),
        Decision::Sample
    );
    let off = ParentBased::new(AlwaysOff);
    assert_eq!(
        decide(&off, Some(&parent(true, true)), trace(1)),
        Decision::Drop
    );
}

#[test]
fn remote_parent_flag_trusted_when_enabled() {
    let on = ParentBased::new(AlwaysOn).with_trust_remote_sampling(true);
    assert_eq!(
        decide(&on, Some(&parent(false, true)), trace(1)),
        Decision::Drop
    );
    let off = ParentBased::new(AlwaysOff).with_trust_remote_sampling(true);
    assert_eq!(
        decide(&off, Some(&parent(true, true)), trace(1)),
        Decision::Sample
    );
    let custom = ParentBased::new(AlwaysOn)
        .with_trust_remote_sampling(true)
        .with_remote_parent_sampled(AlwaysOff);
    assert_eq!(
        decide(&custom, Some(&parent(true, true)), trace(1)),
        Decision::Drop
    );
}

#[test]
fn samplers_are_send_sync_and_dyn_safe() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AlwaysOn>();
    assert_send_sync::<AlwaysOff>();
    assert_send_sync::<TraceIdRatio>();
    assert_send_sync::<ParentBased>();
    assert_send_sync::<Box<dyn Sampler>>();
    let all: Vec<Box<dyn Sampler>> = vec![
        Box::new(AlwaysOn),
        Box::new(AlwaysOff),
        Box::new(TraceIdRatio::new(0.5).unwrap()),
        Box::new(ParentBased::new(AlwaysOn)),
    ];
    assert_eq!(all.len(), 4);
    assert!(format!("{:?}", ParentBased::new(AlwaysOn)).contains("ParentBased"));
}
