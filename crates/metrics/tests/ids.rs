//! Tests for trace and span ids.

use pawells_core::ids::{Entropy, Id128, IdError, SeededEntropy};
use pawells_core::testing::XorShift;
use pawells_metrics::{EntropyIds, IdGenerator, SpanId, TraceId};

const GOLDEN_TRACES: [&str; 5] = [
    "d70d3259e4e1cb631c663cf4d73c4c04",
    "022ab1ba804098e6cb293e6770eb3a95",
    "da211e6a663bd37311aabecb86beda3f",
    "f6d0c233a1c4cb77febe023d51d6fc53",
    "616750997ac05e226953798876a2c369",
];
const GOLDEN_SPANS: [&str; 5] = [
    "ebfab5059be7821a",
    "2c63dd28b74ebaf5",
    "4eb3454adf5403eb",
    "306401a324990fdf",
    "e6155f0b2d9b2fdd",
];

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn handles_are_send_sync() {
    assert_send_sync::<TraceId>();
    assert_send_sync::<SpanId>();
    assert_send_sync::<EntropyIds<SeededEntropy>>();
    let _: &dyn IdGenerator = &EntropyIds::new(SeededEntropy::new(1));
}

#[test]
fn golden_vector_with_seed_7() {
    let ids = EntropyIds::new(SeededEntropy::new(7));
    let traces: Vec<String> = (0..5).map(|_| ids.new_trace_id().to_string()).collect();
    let spans: Vec<String> = (0..5).map(|_| ids.new_span_id().to_string()).collect();
    assert_eq!(traces, GOLDEN_TRACES);
    assert_eq!(spans, GOLDEN_SPANS);
}

#[test]
fn trace_id_parse_table() {
    let ok = "0af7651916cd43dd8448eb211c80319c";
    assert!(ok.parse::<TraceId>().is_ok());
    let upper = ok.to_uppercase();
    assert_eq!(
        upper.parse::<TraceId>(),
        Err(IdError::InvalidCharacter { index: 1 })
    );
    assert_eq!(
        "0af7".parse::<TraceId>(),
        Err(IdError::InvalidLength { length: 4 })
    );
    assert_eq!(
        format!("{ok}0").parse::<TraceId>(),
        Err(IdError::InvalidLength { length: 33 })
    );
    assert_eq!(
        "0af7651916cd43dd8448eb211c80319g".parse::<TraceId>(),
        Err(IdError::InvalidCharacter { index: 31 })
    );
    assert_eq!(
        " 0af7651916cd43dd8448eb211c80319".parse::<TraceId>(),
        Err(IdError::InvalidCharacter { index: 0 })
    );
    assert_eq!("0".repeat(32).parse::<TraceId>(), Err(IdError::OutOfRange));
    assert!("".parse::<TraceId>().is_err());
}

#[test]
fn span_id_parse_table() {
    assert!("b7ad6b7169203331".parse::<SpanId>().is_ok());
    assert_eq!(
        "B7AD6B7169203331".parse::<SpanId>(),
        Err(IdError::InvalidCharacter { index: 0 })
    );
    assert_eq!(
        "b7ad".parse::<SpanId>(),
        Err(IdError::InvalidLength { length: 4 })
    );
    assert_eq!("0".repeat(16).parse::<SpanId>(), Err(IdError::OutOfRange));
    assert_eq!(
        "b7ad6b716920333z".parse::<SpanId>(),
        Err(IdError::InvalidCharacter { index: 15 })
    );
}

#[test]
fn parse_errors_never_echo_the_text() {
    let secret = "s3cr3t-sentinel-text-that-is-32-b";
    let err = secret.parse::<TraceId>().unwrap_err();
    assert!(!format!("{err} {err:?}").contains("s3cr3t"));
}

#[test]
fn from_bytes_rejects_zero() {
    let bytes = Id128::from(1u128);
    let id = TraceId::from_bytes(*bytes.as_bytes()).unwrap();
    assert_eq!(id.to_id128(), bytes);
    assert_eq!(TraceId::from_bytes([0; 16]), None);
    assert_eq!(SpanId::from_bytes([0; 8]), None);
    assert!(SpanId::from_bytes([0, 0, 0, 0, 0, 0, 0, 1]).is_some());
}

#[test]
fn debug_shows_the_hex() {
    let id: SpanId = "b7ad6b7169203331".parse().unwrap();
    assert_eq!(format!("{id:?}"), "SpanId(b7ad6b7169203331)");
}

#[test]
fn ten_thousand_ids_are_non_zero_and_round_trip() {
    let mut rng = XorShift::new(0x5eed);
    let ids = EntropyIds::new(SeededEntropy::new(rng.next_u64()));
    for _ in 0..10_000 {
        let t = ids.new_trace_id();
        let s = ids.new_span_id();
        assert!(t.as_bytes().iter().any(|b| *b != 0));
        assert!(s.as_bytes().iter().any(|b| *b != 0));
        assert_eq!(t.to_string().parse::<TraceId>(), Ok(t));
        assert_eq!(s.to_string().parse::<SpanId>(), Ok(s));
    }
}

struct Zeros;

impl Entropy for Zeros {
    fn fill(&self, dest: &mut [u8]) {
        dest.fill(0);
    }
}

#[test]
fn all_zero_entropy_still_yields_non_zero_ids() {
    let ids = EntropyIds::new(Zeros);
    assert!(ids.new_trace_id().as_bytes().iter().any(|b| *b != 0));
    assert!(ids.new_span_id().as_bytes().iter().any(|b| *b != 0));
}
