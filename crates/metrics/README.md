# pawells-metrics

Metrics and traces aggregated in process, sent as OTLP/HTTP JSON or rendered as Prometheus text.

- **Metrics:** counters, up-down counters, gauges, histograms and observable instruments with cardinality limits and exemplars.
- **Traces:** spans, head samplers and W3C trace context.

Everything outside the `http` feature does no I/O and builds for `wasm32-unknown-unknown`. The public API and behaviour are described in [`SPEC.md`](./SPEC.md).

## Installation

The crate is published to a public Cargo registry, not to crates.io. No version is published yet. Add the registry to your project:

```toml
# .cargo/config.toml
[registries.pawells]
index = "sparse+https://cargo-registry.pragma-once.net/"
```

```toml
[dependencies]
pawells-metrics = { version = "2.0.0", registry = "pawells", features = ["http"] }
```

## Features

No feature is on by default, and each builds alone.

| Feature | Enables |
|---|---|
| (always) | instruments, `Telemetry`, flush and shutdown, diagnostics, spans, samplers, trace context, the exporter traits, `NullExporter`, `BatchQueue`, retry classification and the `Transport` contract |
| `redaction` | the `redaction` module: attribute policy, text redaction and label-name screening |
| `prometheus` | the `prometheus` module: name translation, the text 0.0.4 encoder and `scrape` (turns on `redaction`) |
| `otlp` | the endpoint policy, the OTLP/JSON encoders, `OtlpTraceExporter` and `OtlpMetricExporter` (turns on `redaction`) |
| `http` | `HttpTransport`, sender threads with retry and a circuit breaker, and the periodic metrics reader; native only (turns on `otlp`) |
| `testing` | the `testing` module (`FixedIds`, exporter contracts), `InMemoryMetricExporter`, `InMemorySpanExporter` and `RecordingTransport` |

## Usage

A clock is required and the crate supplies none. The examples use `ManualClock` from `pawells-core` (feature `clock`); `SystemClock` is in `pawells-core-native` (feature `clock`). Library code takes a `Meter` or a `Tracer`, not the global handle.

Record and scrape (feature `prometheus`):

```rust
use std::sync::Arc;

use pawells_core::clock::ManualClock;
use pawells_metrics::prometheus::scrape;
use pawells_metrics::{Attributes, Key, Resource, Telemetry, Value};

let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
    .clock(Arc::new(ManualClock::new(1_000)))
    .metrics_pull(true)
    .build()?;

let meter = telemetry.meter("my.crate");
let jobs = meter.counter::<u64>("jobs.done").label_names(&["queue"]).build()?;
let latency = meter.histogram("job.duration").unit("s").build()?;

jobs.add(3, &Attributes::from_pairs([(Key::new("queue")?, Value::from("a"))]));
latency.record(0.2, &Attributes::new());

let response = scrape(&telemetry, Some("text/plain"));
assert!(response.body().contains("jobs_done_total{queue=\"a\"} 3"));
assert_eq!(response.content_type(), "text/plain; version=0.0.4; charset=utf-8");
```

Flush to an exporter (feature `testing` for the in-memory one):

```rust
use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::{Attributes, InMemoryMetricExporter, Resource, Telemetry};

let exporter = Arc::new(InMemoryMetricExporter::new());
let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
    .clock(Arc::new(ManualClock::new(1_000)))
    .exporter(exporter.clone())
    .build()?;
let jobs = telemetry.meter("my.crate").counter::<u64>("jobs.done").build()?;
jobs.add(1, &Attributes::new());

let report = telemetry.force_flush(Duration::from_secs(1));
assert_eq!(report.exported(), 1);
assert_eq!(exporter.snapshots().len(), 1);
let _ = telemetry.shutdown(Duration::from_secs(1));
```

Trace one span and flush it (feature `testing`):

```rust
use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::testing::FixedIds;
use pawells_metrics::{InMemorySpanExporter, Resource, SpanKind, Telemetry};

let exporter = Arc::new(InMemorySpanExporter::new());
let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
    .clock(Arc::new(ManualClock::new(1_000)))
    .span_exporter(exporter.clone())
    .id_generator(Arc::new(FixedIds::new(1)))
    .build()?;

let tracer = telemetry.tracer("my.crate");
let span = tracer
    .span("job.run")
    .kind(SpanKind::Internal)
    .attribute("queue", "a")
    .start();
span.end();

let report = telemetry.force_flush(Duration::from_secs(1));
assert_eq!(report.exported(), 1);
assert_eq!(exporter.spans().len(), 1);
```

Export OTLP/JSON through a transport (features `otlp` and `testing`; `RecordingTransport` stands in for the network):

```rust
use std::sync::Arc;
use std::time::Duration;

use pawells_core::clock::ManualClock;
use pawells_metrics::testing::FixedIds;
use pawells_metrics::{
    Attributes, Endpoint, EndpointOptions, OtlpMetricExporter, OtlpTraceExporter,
    RecordingTransport, Resource, Telemetry,
};

let transport = Arc::new(RecordingTransport::new());
let endpoint = Endpoint::parse("https://otel.example.com", &EndpointOptions::default())?;
let metrics = OtlpMetricExporter::builder(endpoint.clone(), transport.clone()).build()?;
let traces = OtlpTraceExporter::builder(endpoint, transport.clone()).build()?;

let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
    .clock(Arc::new(ManualClock::new(1_000)))
    .exporter(Arc::new(metrics))
    .span_exporter(Arc::new(traces))
    .id_generator(Arc::new(FixedIds::new(1)))
    .build()?;

let jobs = telemetry.meter("my.crate").counter::<u64>("jobs.done").build()?;
jobs.add(1, &Attributes::new());
telemetry.tracer("my.crate").span("job.run").start().end();

let report = telemetry.force_flush(Duration::from_secs(1));
assert_eq!(report.exported(), 2);
```

Send spans from a sender thread (feature `http`; native only). The id generator needs real entropy, which the application supplies, for example `OsEntropy` from `pawells-core-native`:

```rust
use std::sync::Arc;
use std::time::Duration;

use pawells_core::ids::Entropy;
use pawells_core_native::clock::SystemClock;
use pawells_metrics::{
    Endpoint, EndpointOptions, EntropyIds, HttpTransport, HttpTransportConfig, OtlpTraceExporter,
    Resource, SenderConfig, Telemetry,
};

fn start(entropy: Arc<dyn Entropy + Send + Sync>) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = Endpoint::parse("https://tempo.example.com:4318", &EndpointOptions::default())?;
    let transport = Arc::new(HttpTransport::new(HttpTransportConfig::default())?);
    let exporter = OtlpTraceExporter::builder(endpoint, transport).build()?;

    let telemetry = Telemetry::builder(Resource::builder("my-service").build()?)
        .clock(Arc::new(SystemClock))
        .id_generator(Arc::new(EntropyIds::new(entropy.clone())))
        .span_sender(Arc::new(exporter), SenderConfig::default().with_entropy(entropy))
        .build()?;

    telemetry.tracer("my.crate").span("job.run").start().end();
    let _report = telemetry.shutdown(Duration::from_secs(5));
    Ok(())
}
```

## Behaviour to know

- Record paths never block, return errors or panic. Invalid values, unknown labels and over-limit attributes are dropped and counted in `Telemetry::diagnostics`.
- Series beyond the per-instrument cap fold into one overflow series labelled `otel.metric.overflow = true`.
- For a hot series recorded from many threads, use a bound handle (`Counter::bind`, `Histogram::bind`, `start_timer`).
- `scrape` always answers with Prometheus text 0.0.4, whatever the `Accept` header says.
- Spans are recorded only when the `Telemetry` has a span exporter; otherwise they are non-recording and keep their ids.
- `span_exporter` lanes are sent only by `force_flush` and `shutdown`, with one attempt. Retry, backoff and the circuit breaker belong to `span_sender` lanes.
- With a redaction feature, metric label values, span attributes and error text are redacted before they are stored or sent. `TelemetryBuilder::no_attribute_policy` opts label values out.
- `EndpointOptions` does not resolve DNS names, so it is not protection against server-side request forgery.
- Redirects are never followed, response bodies are read up to 64 KiB and proxy environment variables are ignored.

## License

MIT. See [LICENSE](./LICENSE).
