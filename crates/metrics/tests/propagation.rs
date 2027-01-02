//! Tests for W3C trace context propagation.

use std::collections::BTreeMap;

use pawells_metrics::{
    Carrier, Context, SpanContext, SpanId, TraceContextPropagator, TraceId, TraceState,
};

type Headers = BTreeMap<String, String>;

const VALID: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

fn headers(traceparent: Option<&str>, tracestate: Option<&str>) -> Headers {
    let mut h = Headers::new();
    if let Some(v) = traceparent {
        h.set("traceparent", v.to_owned());
    }
    if let Some(v) = tracestate {
        h.set("tracestate", v.to_owned());
    }
    h
}

fn extract(h: &Headers) -> Option<Context> {
    TraceContextPropagator::new().extract(h)
}

#[test]
fn types_are_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<TraceContextPropagator>();
}

#[test]
fn valid_headers_extract_a_remote_context() {
    let cx = extract(&headers(Some(VALID), None)).unwrap();
    let span = cx.span_context().unwrap();
    assert_eq!(
        span.trace_id.to_string(),
        "0af7651916cd43dd8448eb211c80319c"
    );
    assert_eq!(span.span_id.to_string(), "b7ad6b7169203331");
    assert!(span.sampled && span.remote);
    assert!(span.tracestate.is_empty());
}

#[test]
fn flags_table() {
    let rows = [
        ("00", false),
        ("01", true),
        ("02", false),
        ("03", true),
        ("ff", true),
        ("fe", false),
    ];
    for (flags, sampled) in rows {
        let tp = format!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-{flags}");
        let cx = extract(&headers(Some(&tp), None)).unwrap();
        assert_eq!(cx.span_context().unwrap().sampled, sampled, "{flags}");
    }
}

#[test]
fn invalid_traceparent_table() {
    let rows = [
        "",
        "garbage",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-1",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-xx",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-011",
        " 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01 ",
        "ff-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "01-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "cc-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-what",
        "0-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-001",
        "00-0AF7651916CD43DD8448EB211C80319C-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319c-B7AD6B7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-0A",
        "00-00000000000000000000000000000000-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
        "00-0af7651916cd43dd8448eb211c80319-b7ad6b71692033311-01",
        "00-0af7651916cd43dd8448eb211c80319cc-b7ad6b716920333-01",
        "00-0af7651916cd43dd8448eb211c80319g-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b716920333g-01",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-0g",
        "00_0af7651916cd43dd8448eb211c80319c_b7ad6b7169203331_01",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331\u{e9}01",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-+1",
    ];
    for row in rows {
        assert!(extract(&headers(Some(row), None)).is_none(), "{row:?}");
    }
    assert!(extract(&headers(None, Some("a=b"))).is_none());
}

#[test]
fn tracestate_table() {
    let long_value = "v".repeat(257);
    let many = (0..33)
        .map(|i| format!("k{i}=v"))
        .collect::<Vec<_>>()
        .join(",");
    let big = (0..9)
        .map(|i| format!("k{i}={}", "v".repeat(60)))
        .collect::<Vec<_>>()
        .join(",");
    let invalid: Vec<String> = vec![
        "novalue".into(),
        "=v".into(),
        "k=".into(),
        "K=v".into(),
        "k=v=w".into(),
        "a=1,a=2".into(),
        "1k=v".into(),
        format!("k={long_value}"),
        "k=v ,bad key=1".into(),
        "a=b,c".into(),
        many,
        big,
    ];
    for row in invalid {
        let cx = extract(&headers(Some(VALID), Some(&row))).unwrap();
        let span = cx.span_context().unwrap();
        assert!(span.tracestate.is_empty(), "{row:?}");
        assert_eq!(
            span.trace_id.to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
    }

    let valid = [
        ("a=1", "a=1"),
        ("a=1,b=2", "a=1,b=2"),
        (" a=1 ,\tb=2\t", "a=1,b=2"),
        ("a=1,,b=2", "a=1,b=2"),
        ("t@sys=x y", "t@sys=x y"),
        ("", ""),
        (",", ""),
    ];
    for (input, expected) in valid {
        let cx = extract(&headers(Some(VALID), Some(input))).unwrap();
        assert_eq!(
            cx.span_context().unwrap().tracestate.to_string(),
            expected,
            "{input:?}"
        );
    }
}

#[test]
fn inject_without_span_writes_nothing() {
    let mut h = Headers::new();
    TraceContextPropagator::new().inject(&Context::empty(), &mut h);
    assert!(h.is_empty());
}

#[test]
fn inject_writes_tracestate_only_when_present() {
    let trace = TraceId::from_bytes([0xab; 16]).unwrap();
    let span = SpanId::from_bytes([0x01; 8]).unwrap();
    let cx = Context::with_span(SpanContext::new(trace, span, false));
    let mut h = Headers::new();
    TraceContextPropagator::new().inject(&cx, &mut h);
    assert_eq!(
        h.get("traceparent").map(String::as_str),
        Some("00-abababababababababababababababab-0101010101010101-00")
    );
    assert!(!h.contains_key("tracestate"));
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn string(&mut self, alphabet: &[u8], min: usize, max: usize) -> String {
        let len = min + self.below(max - min + 1);
        (0..len)
            .map(|_| alphabet[self.below(alphabet.len())] as char)
            .collect()
    }
}

fn random_nonzero<const N: usize>(rng: &mut Rng) -> [u8; N] {
    let mut out = [0u8; N];
    for b in &mut out {
        *b = rng.next().to_le_bytes()[0];
    }
    out[0] |= 1;
    out
}

fn random_context(rng: &mut Rng) -> Context {
    let trace = TraceId::from_bytes(random_nonzero(rng)).unwrap();
    let span = SpanId::from_bytes(random_nonzero(rng)).unwrap();
    let mut members: Vec<(String, String)> = Vec::new();
    for i in 0..rng.below(6) {
        let key = format!("{}{i}", rng.string(b"abcxyz_-*/", 1, 10));
        let key = format!("k{key}");
        let key = if rng.below(2) == 0 {
            format!("t{i}@{}", &key[..key.len().min(10)])
        } else {
            key
        };
        let value = rng.string(b"abc XYZ0189:;.!~", 1, 40);
        let value = value.trim_end().to_owned();
        let value = if value.is_empty() {
            "v".to_owned()
        } else {
            value
        };
        members.push((key, value));
    }
    let state = TraceState::from_members(members).unwrap();
    Context::with_span(SpanContext::new(trace, span, rng.below(2) == 0).with_tracestate(state))
}

#[test]
fn round_trip_property() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let propagator = TraceContextPropagator::new();
    for _ in 0..2000 {
        let cx = random_context(&mut rng);
        let mut h = Headers::new();
        propagator.inject(&cx, &mut h);
        let back = propagator.extract(&h).unwrap();
        let (a, b) = (cx.span_context().unwrap(), back.span_context().unwrap());
        assert_eq!(a.trace_id, b.trace_id);
        assert_eq!(a.span_id, b.span_id);
        assert_eq!(a.sampled, b.sampled);
        assert_eq!(a.tracestate, b.tracestate);
        assert!(b.remote && !a.remote);
        assert!(b.tracestate.len() <= 32 && b.tracestate.encoded_len() <= 512);
    }
}

fn mutate(rng: &mut Rng, text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    match rng.below(3) {
        0 if !bytes.is_empty() => {
            let at = rng.below(bytes.len());
            bytes[at] = rng.next().to_le_bytes()[0];
        }
        1 if !bytes.is_empty() => bytes.truncate(rng.below(bytes.len())),
        _ => {
            let at = rng.below(bytes.len() + 1);
            bytes.insert(at, rng.next().to_le_bytes()[0]);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[test]
fn mutations_never_panic_and_accepted_results_reinject() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let propagator = TraceContextPropagator::new();
    let mut accepted = 0usize;
    for _ in 0..10_000 {
        let cx = random_context(&mut rng);
        let mut h = Headers::new();
        propagator.inject(&cx, &mut h);
        let tp = mutate(&mut rng, &h["traceparent"]);
        let ts = h
            .get("tracestate")
            .map(|s| mutate(&mut rng, s))
            .or_else(|| (rng.below(4) == 0).then(|| mutate(&mut rng, "a=b")));
        let mutated = headers(Some(&tp), ts.as_deref());
        let Some(parsed) = propagator.extract(&mutated) else {
            continue;
        };
        accepted += 1;
        let mut out = Headers::new();
        propagator.inject(&parsed, &mut out);
        let again = propagator.extract(&out).unwrap();
        assert_eq!(parsed.span_context(), again.span_context());
        let line = &out["traceparent"];
        assert_eq!(line.len(), 55, "{line}");
        assert!(
            line.bytes()
                .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }
    assert!(accepted > 0);
}
