# @pawells/metrics specification

The contract of the package. See [README.md](./README.md) for usage.

Metrics and traces are recorded in process and sent as OTLP/HTTP JSON from browsers, Node.js and React Native. Test vectors shared with other implementations are in `testdata/vectors/` at the repository root.

## Rules that hold everywhere

- Record paths (instrument updates, span methods, `Inject`, `Extract`) never throw, block or grow without bound.
- Construction and registration throw `TelemetryError`. Its message and `Code` carry no name, value, URL or header.
- Exports reject with `ExportError` (`Reason`: `export_failed` or `circuit_open`), which carries no URL, header or response text.
- The library uses `fetch`, `crypto.getRandomValues`, `performance.now`, `Date.now`, timers and `AbortController` only. No Node.js API and no DOM listeners. `Math.random` is used for backoff jitter alone, never for ids.
- Timers that repeat or wait for a retry are `unref`ed where the method exists.

## Exports

`@pawells/metrics`: `Telemetry`, `OtlpExporter`, `InMemoryExporter`, `Inject`, `Extract`, `AlwaysOn`, `AlwaysOff`, `TraceIdRatio`, `ParentBased`, `TelemetryError`, `ExportError`, `DEFAULT_LIMITS`, `SYSTEM_CLOCK` and the types. It does not load the Prometheus module.

`@pawells/metrics/prometheus`: `RenderPrometheus`, `PROMETHEUS_CONTENT_TYPE`.

## Telemetry

```ts
new Telemetry({
	resource: { serviceName, serviceVersion?, attributes? },
	metricExporters?, spanExporters?,
	sampler?, clock?, random?,
	metricIntervalMs?: 60_000, spanIntervalMs?: 5_000,
	limits?, onDiagnostic?,
});
```

- Throws `invalid_config` without a `serviceName` or with a bad limit, and `missing_random` when there are span exporters, no `random` and no `crypto.getRandomValues`. Without span exporters and without a source, ids come from a counter; such spans record nothing.
- `sampler` defaults to `ParentBased(AlwaysOn)` with a span exporter and `AlwaysOff` without.
- `clock` is `{ Now(): number; Monotonic(): number }` in milliseconds. `random` is `(bytes: Uint8Array) => void`.
- An interval of 0 disables that timer. A flush that is still running is skipped, per exporter.
- A full span batch is sent without waiting for the timer. Each span exporter has its own queue.

| Method                                           | Behaviour                                                                                                                                                                      |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Meter(scope)`                                   | Instruments, below                                                                                                                                                             |
| `Tracer(scope)`                                  | Spans, below                                                                                                                                                                   |
| `Collect()`                                      | A `IMetricSnapshot` of cumulative values, families by name, points by labels. Runs observable callbacks.                                                                       |
| `Diagnostics()`                                  | `{ signal, reason, count }[]`, sorted                                                                                                                                          |
| `ForceFlush({ timeoutMs?: 10_000, keepalive? })` | Exports a snapshot and every queued span. Resolves to `{ ok, exports: { signal, exporter, outcome }[] }`, `outcome` being `ok`, `failed` or `timed_out`. Never rejects.        |
| `Shutdown({ timeoutMs?: 5_000 })`                | Stops the timers, flushes, calls each exporter's `Shutdown` once, within the timeout. Later calls of it or of `ForceFlush` return the same promise. Later records are ignored. |

### Limits

| Name                                       | Default |
| ------------------------------------------ | ------- |
| `maxInstruments`                           | 1000    |
| `maxSeriesPerInstrument`                   | 2000    |
| `maxAttributes`                            | 128     |
| `maxKeyBytes`                              | 256     |
| `maxValueBytes`                            | 1024    |
| `maxArrayLength`                           | 64      |
| `maxEventsPerSpan`, `maxLinksPerSpan`      | 128     |
| `maxAttributesPerEvent` (events and links) | 32      |
| `queueSize` (spans, newest dropped)        | 2048    |
| `batchSize`                                | 512     |
| `exportTimeoutMs`                          | 30 000  |

A limit is a positive integer; `maxAttributes`, `maxArrayLength`, `maxEventsPerSpan`, `maxLinksPerSpan`, `maxAttributesPerEvent`, `maxInstruments` and `queueSize` may also be 0. An `undefined` limit keeps its default; any other value throws `invalid_config`.

### Drop reasons

`unknown_label`, `invalid_value`, `limits`, `cardinality`, `callback_error`, `export_failed`, `queue_full`, `rejected`, `circuit_open`. `onDiagnostic` is called synchronously for each; a throwing handler is contained and is not re-entered.

### Self-metrics

Scope `pawells-metrics`, present in `Collect()` once they have a value and not counted against `maxInstruments`:

| Name                                    | Kind      | Labels              |
| --------------------------------------- | --------- | ------------------- |
| `pawells.telemetry.records.dropped`     | counter   | `signal`, `reason`  |
| `pawells.telemetry.series.overflow`     | gauge     | `instrument`        |
| `pawells.telemetry.exports`             | counter   | `signal`, `outcome` |
| `pawells.telemetry.export.duration` (s) | histogram | `signal`            |
| `pawells.telemetry.queue.size`          | gauge     | `signal`            |

## Attributes and redaction

`TAttributeValue` is `string | number | boolean | readonly string[]`.

- Keys are not empty, have no control characters and are at most 256 bytes. Beyond the count limit, the keys sorting last are dropped.
- Over-long strings are cut at a character boundary and end in `...`. Control characters are escaped. Non-finite numbers become `NaN`, `+Inf` or `-Inf`.
- A sensitive key has its value replaced by `[REDACTED]`. The rule is that of `testdata/vectors/sensitive-keys.json`: the key is split into words at separators, case changes and digits; it is sensitive when the joined words contain a keyword such as `password`, `secret`, `token`, `apikey`, `authorization`, `cookie` or `privatekey`, or one word is `key`, `pin`, `auth`, `session`, `sig` and the like.
- `scheme://` URLs in strings lose user info, query and fragment. In free text a URL ends at whitespace, `<` or `>`, not at a quote; closing quotes and brackets at its end are kept, and a query or fragment takes the rest of that run with it. The values of `url.full`, `url.original`, `url.path`, `http.url` and `http.target`, relative ones too, are one URL each: everything from the first `?` or `#` is removed. `url.query` and `http.query` are redacted whole.
- **Values are not scanned for secrets.** A secret in a message, or under an innocent key, is sent as it is.

## Metrics

```ts
const meter = telemetry.Meter(scope);
meter.Counter(name, options).Add(value, labels);
meter.UpDownCounter(name, options).Add(value, labels);
meter.Gauge(name, options).Set(value, labels);
meter.Histogram(name, options).Record(value, labels);
meter.ObservableGauge(name, (observe) => observe(value, labels), options);
```

`options`: `{ description?, unit?, labelNames?, buckets?, seriesLimit? }`.

- Names match `[a-zA-Z][a-zA-Z0-9_.:-]{0,254}` and do not start with `pawells.telemetry.`. Units are at most 63 printable ASCII characters without spaces, descriptions at most 1024 bytes.
- Label names match `[a-zA-Z_][a-zA-Z0-9_]*`, at most 255 characters and 32 per instrument. `le`, names starting `__` and sensitive names are refused.
- `buckets` is for histograms: 1 to 512 finite, strictly ascending upper bounds, inclusive. Default `0.005 0.01 0.025 0.05 0.1 0.25 0.5 1 2.5 5 10`.
- The same name with the same definition returns the same instrument; the first scope and callback stay. A different definition throws `conflicting_descriptor`. Over `maxInstruments` throws `limit_exceeded`.
- Labels are a closed set. An undeclared label is dropped (`unknown_label`) and the value is still recorded; a declared label may be absent.
- Beyond the series limit, records fold into one series `otel.metric.overflow=true` (`cardinality`).
- A counter refuses negative and non-finite values, up-down counters and gauges non-finite ones (`invalid_value`). A histogram counts non-finite values in a bucket and in `count`, not in `sum`.
- Observable callbacks run only during collection. Series not reported by a run are evicted. A throwing callback is counted (`callback_error`) and its series are kept. Callbacks are synchronous.

## Traces

```ts
const span = telemetry.Tracer(scope).StartSpan(name, { kind?, parent?, attributes?, links? });
span.SetAttribute(key, value);
span.AddEvent(name, attributes?);
span.RecordError(error);
span.SetStatus('ok' | 'error', message?);
span.Context(); // { traceId, spanId, sampled, remote, traceState? }
span.IsRecording();
span.End();
```

- There is no ambient context. A span without a valid `parent` context starts a new trace.
- `kind` is `internal` (default), `server`, `client`, `producer` or `consumer`.
- An unsampled span records nothing and still carries a context to propagate.
- Excess attributes, events and links are dropped and counted on the span. `End` is idempotent; calls after it do nothing.
- `RecordError` adds an `exception` event with `exception.type` and `exception.message` (the error and up to four causes, URLs stripped, no stack). It does not set the status. `ok` is final.
- Span names, event names and status messages have URLs stripped and are cut to 1024 bytes.

### Sampling

`AlwaysOn`, `AlwaysOff`, `TraceIdRatio(ratio)`, `ParentBased(root, { trustRemote? })`, or an object with `ShouldSample(parent, traceId, name, kind, attributes): boolean`.

`TraceIdRatio` takes the last 7 bytes of the trace id as `R` and samples when `R < floor(ratio * 2^56)`; a ratio outside 0 to 1 throws `invalid_config`. `ParentBased` follows a local parent; a remote parent's flag counts only with `trustRemote`.

### Propagation

`Inject(context, carrier)` and `Extract(carrier)` use W3C `traceparent` (version `00` only) and `tracestate` (at most 32 members and 512 characters, dropped whole when invalid). A carrier has `get`/`set` (such as `Headers`) or is a record with lowercase names. Neither function throws. Headers are written only by `Inject`.

## Exporters

```ts
interface IMetricExporter { Export(snapshot, context?): void | IExportResult | Promise<...>; Shutdown?() }
interface ISpanExporter   { Export(spans, context?): void | IExportResult | Promise<...>; Shutdown?() }
```

`context` is `{ timeoutMs?, keepalive?, budget?: { remaining } }`; the result `{ rejected?, dropped? }` is counted. A throwing, rejecting or hanging exporter affects no other exporter and no record call. `InMemoryExporter` keeps the newest 100 `Snapshots` and 10 000 `Spans`; `Reset()` clears them.

### OtlpExporter

```ts
new OtlpExporter({ endpoint, headers?, fetch?, timeoutMs?: 10_000, temporality?: 'cumulative' | 'delta',
	enabled?, allowInsecureHttp?, jitter? });
```

It serves as metric and as span exporter. `headers` is a record or a function returning one (or a promise), called for every attempt. It posts to `<endpoint>/v1/metrics` and `<endpoint>/v1/traces`.

- **Endpoint:** an absolute `https:` URL; `http:` only to loopback (`localhost`, `*.localhost`, `127.0.0.0/8`, `[::1]`) or with `allowInsecureHttp`; or a same-origin path starting with exactly one `/`. No user info, query or fragment. Anything else throws `invalid_endpoint`. Host names are ASCII and not resolved: this is not an SSRF control. Without a `fetch` it throws `missing_fetch`.
- **Requests** use `credentials: 'omit'` and `redirect: 'error'`, and at most 64 KiB of a response is read.
- **Retry:** 408, 429, 502, 503, 504 and network errors (a refused redirect is one), 3 retries, backoff 1 s to 30 s with jitter 0.2. `Retry-After` in seconds overrides it, capped at 60. Other statuses are not retried. No retry starts past `context.timeoutMs`, after `Shutdown` or on a keepalive export.
- **Pause:** after 5 failed batches of a signal, its exports fail with `circuit_open` for 30 s without a request.
- **Partial success** is counted as `rejected`, not retried.
- **`enabled`** returning false (or throwing) sends nothing. Spans given meanwhile are discarded. Metric values stay accumulated and go out once it returns true again.
- **Order:** exports of one signal run one after another. A keepalive export starts at once.
- **JSON:** hex ids, 64-bit integers as strings, integer enums, lowerCamelCase keys. A safe integer is sent as `asInt` or `intValue`, any other number as a double.

#### Delta temporality

`delta` applies to counters and histograms; up-down counters and gauges stay cumulative. The exporter keeps the last acknowledged value of each series and advances it only on success, so a failed export is carried into the next one. Unchanged series are not sent. **A lost response can count an interval twice.** A keepalive export assumes the request in flight will arrive; if that one then fails, its interval is lost.

#### Keepalive

`ForceFlush({ keepalive: true })` sends each request once with `keepalive`, metrics first. It starts every request before it returns only when `headers` is a record or a function that returns one. With a function that returns a promise, no request has started when it returns and a closing page can lose the data, so keepalive use needs synchronous headers. All of them together hold at most 60 KiB, because browsers limit keepalive bodies to 64 KiB. An instrument or span that does not fit is left out and counted under `limits`.

## Prometheus

`RenderPrometheus(snapshot, { targetInfo? }): string`, text format 0.0.4; serve it as `PROMETHEUS_CONTENT_TYPE`.

- Names: characters outside `[a-zA-Z0-9_:]` become `_`; the unit is appended as a word (`s` to `_seconds`, `By/s` to `_bytes_per_second`, `1` on a gauge to `_ratio`, `{...}` dropped); counters end in `_total`.
- Families are ordered by name. Label values and help text are escaped, so a value cannot forge a line.
- A family whose name is over 255 characters or clashes with an earlier one is left out; the clash is not reported at registration.

## Not provided

Observable counters, exemplars, ambient context, value scanning, logs, profiles, OTLP protobuf, gzip and OpenMetrics.
