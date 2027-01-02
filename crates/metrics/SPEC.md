# pawells-metrics specification

## Scope

Metrics and traces, aggregated in process. Metrics leave as Prometheus text 0.0.4 or OTLP/HTTP JSON; traces leave as OTLP/HTTP JSON. The crate has no logs, no profiles, no OTLP protobuf, no OpenMetrics output and no request compression.

Signatures are described by rustdoc. This file states the behaviour that callers may rely on.

## Features

| Feature | Adds | Implies |
|---|---|---|
| (always) | model, instruments, aggregation, spans, context, propagation, sampling, diagnostics, exporter traits, `NullExporter`, `NullSpanExporter`, `BatchQueue`, retry classification, `Transport` | |
| `redaction` | `redaction::AttributePolicy`, text redaction, label-name screening | |
| `prometheus` | `prometheus` module | `redaction` |
| `otlp` | `Endpoint`, OTLP/JSON encoders, both OTLP exporters, `Secret` | `redaction` |
| `http` | `HttpTransport`, sender threads, periodic reader | `otlp` |
| `testing` | `testing` module, in-memory exporters, `RecordingTransport` | |

Each builds alone. All but `http` build for `wasm32-unknown-unknown`.

## Injected services

The crate reads no wall clock and holds no entropy. `pawells_core::clock::Clock` is required on the builder. A span exporter or span sender also needs an `IdGenerator`; `EntropyIds` builds one from a `pawells_core::ids::Entropy`.

## Telemetry handle

`Telemetry` is cheap to clone, `Send` and `Sync`, and is built by `Telemetry::builder(resource)`.

- `build` fails with `MissingClock`, `NoExporter` (no exporter of any signal and metrics pull off), `MissingIdGenerator`, `SpanOptionsWithoutExporter` or `LimitExceeded` (a fifth span sender).
- `meter(scope)` and `tracer(scope)` hand out instruments and spans. Libraries take these, not the global handle.
- `collect` returns a cumulative snapshot in a deterministic order.
- `force_flush(timeout)` and `shutdown(timeout)` report exported, dropped and timed-out counts per exporter. Metric exporters run first, then span lanes in registration order, under one deadline. `shutdown` is idempotent.
- Dropping the last handle flushes with a 1 s bound. `ShutdownGuard` shuts down on drop within 5 s or the bound given to `with_bound`.
- `install_global` sets a process handle once; a second call is `AlreadyInstalled`.

## Metrics

- Instruments: counter, up-down counter, gauge, histogram, observable gauge, observable counter, observable up-down counter.
- Names are OpenTelemetry style: `[a-zA-Z][a-zA-Z0-9_.:-]{0,254}`. Units are UCUM (`s`, `By`, `1`).
- Label names are declared at build time: `[a-zA-Z_][a-zA-Z0-9_]*`, at most 32, and with `redaction` not a sensitive name.
- Bucket bounds are non-empty, finite and strictly ascending.
- Registering the same name with the same descriptor returns the same instrument; a different descriptor is `ConflictingDescriptor`. With `prometheus`, names that collide after translation are rejected.
- At most 1000 instruments, and 2000 series per instrument unless `series_limit` says otherwise. Further series fold into one series with `otel.metric.overflow = true`.
- Counters never decrease and saturate. Unknown labels, invalid values and over-limit attributes are dropped and counted.
- Observable callbacks run only during collection, with a time budget; a panicking or slow callback is skipped and counted. Series a callback stops reporting are removed.
- Histograms and counters keep at most one exemplar per series and bucket from the ambient sampled span. Exemplars appear in OTLP only.

## Attributes

Defaults: 128 attributes, keys of 256 bytes, values of 1024 bytes, lists of 64 items. Keys are non-empty without control characters. Long values are cut with a marker, and attributes past the count limit are dropped and counted.

## Traces

- The default sampler is `ParentBased(AlwaysOn)` when spans are enabled. `AlwaysOn`, `AlwaysOff`, `TraceIdRatio` and `ParentBased` are provided.
- `TraceIdRatio` reads the 56 low bits of the trace id as `R` and samples when `R < floor(ratio * 2^56)`. `testdata/vectors/sampling.json` pins the rule.
- A remote parent's sampled flag is honoured only with `trust_remote_sampling` (default off).
- A span that is not sampled records nothing; its context still propagates.
- Per span: 128 attributes, 128 events, 128 links and 32 attributes per event. The excess is counted.
- `record_error` and status descriptions keep redacted text only. Without `redaction`, only the error type name is kept.
- `TraceContextPropagator` reads and writes W3C `traceparent` and `tracestate`. It accepts version `00` only, rejects malformed and all-zero ids, and bounds `tracestate` to 32 members and 512 bytes.
- The ambient context is a thread-local stack; `in_context` carries it across polls of a future.

## Export and delivery

- A record path never blocks, panics or returns an error.
- Each span exporter has its own bounded queue (2048 spans, batches of 512, 5 s interval, 10 s export timeout). A full queue drops the newest span.
- An exporter makes one attempt per call. `span_exporter` lanes are drained only by `force_flush`, `shutdown` and the drop flush.
- `span_sender` lanes (`http`) have one thread each, with retry (exponential backoff, 3 retries) and a circuit breaker.
- `periodic_reader` (`http`) exports metric snapshots on a timer, with the same retry policy.
- Retryable: timeouts, connection errors and HTTP `408`, `429`, `502`, `503`, `504`. `Retry-After` in seconds is honoured up to 60 s. Every other failure drops the batch.
- A panic in an exporter is contained and counted.

## OTLP and HTTP

- Requests are `application/json` to `{endpoint}/v1/traces` and `/v1/metrics`; per-signal endpoints are used as given.
- Trace and span ids are lowercase hex, 64-bit integers are decimal strings and enums are numbers.
- The OTLP partial-success reply is counted as rejected and not retried.
- Endpoints are `https`. Plain `http` needs `allow_insecure_dev` and a loopback host, or also `allow_private_hosts` and a private address literal. User info is rejected. Names are not resolved.
- A tenant is sent as `X-Scope-OrgID` only when configured; bearer and basic credentials are `Secret` values.
- `HttpTransport` is blocking, opens one connection per request, follows no redirect and reads no proxy environment variable. Defaults: 3 s connect, 10 s read, 10 s write, 30 s total, 64 KiB of response. Name resolution is not bounded by the total timeout.

## Prometheus

`prometheus::scrape(&telemetry, accept)` is a pure function that returns text 0.0.4 and its content type; `accept` does not change the output. Dots become underscores, units become suffixes and monotonic sums end in `_total`. Histograms have cumulative `le` buckets, `_sum` and `_count`. Output is sorted and escaped. The application serves the text from its own listener.

## Errors and diagnostics

`TelemetryError`, `ExportError` and `TransportError` carry no values, URLs or headers. `Telemetry::diagnostics` counts drops and failures per signal and reason, and a `DiagnosticHandler` is told about them. The same numbers are recorded as `pawells.telemetry.records.dropped`, `pawells.telemetry.exports`, `pawells.telemetry.export.duration`, `pawells.telemetry.queue.size` and `pawells.telemetry.series.overflow`.

## Redaction

With `redaction`, sensitive keys are denied, values are scanned for secrets, and URL values lose user info, query and fragment. Label values are redacted when a series is created; span data and resource attributes at export; error text when recorded. `attribute_policy` replaces the policy and `no_attribute_policy` opts label values and exemplar attributes out. In-memory exporters receive data as recorded.

## Testing

`testing` provides `FixedIds`, `run_exporter_contract` and `run_span_exporter_contract`. Shared vectors in `testdata/vectors/` are checked by both the Rust and TypeScript implementations.
