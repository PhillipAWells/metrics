# @pawells/metrics

Metrics and traces for browsers and Node.js, sent as OTLP/HTTP JSON.

[![npm](https://img.shields.io/npm/v/@pawells/metrics)](https://www.npmjs.com/package/@pawells/metrics)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](./LICENSE)
[![Sponsor](https://img.shields.io/github/sponsors/PhillipAWells)](https://github.com/sponsors/PhillipAWells)

The API is specified in [SPEC.md](./SPEC.md).

## Installation

Only dev builds of 2.0.0 are published so far. Without `@dev` you get an empty placeholder.

```bash
yarn add @pawells/metrics@dev
```

The package is ESM-only, has no dependencies and supports Node.js 22 and later, current browsers and React Native. Where `crypto.getRandomValues` is missing, pass `random` to `Telemetry`.

## Usage

### Node.js

```ts
import { OtlpExporter, Telemetry } from '@pawells/metrics';

const otlp = new OtlpExporter({ endpoint: 'http://localhost:4318' });
const telemetry = new Telemetry({
	resource: { serviceName: 'checkout', serviceVersion: '1.0.0' },
	metricExporters: [otlp],
	spanExporters: [otlp],
});

const requests = telemetry.Meter('http').Counter('http.server.requests', { labelNames: ['method'] });
requests.Add(1, { method: 'GET' });

const span = telemetry.Tracer('http').StartSpan('GET /cart', { kind: 'server' });
span.End();

process.once('SIGTERM', () => void telemetry.Shutdown());
```

To serve Prometheus instead of, or besides, pushing:

```ts
import { PROMETHEUS_CONTENT_TYPE, RenderPrometheus } from '@pawells/metrics/prometheus';

response.setHeader('Content-Type', PROMETHEUS_CONTENT_TYPE);
response.end(RenderPrometheus(telemetry.Collect()));
```

### React

Create one instance for the application, outside the components.

```tsx
import { Inject, OtlpExporter, Telemetry } from '@pawells/metrics';

const otlp = new OtlpExporter({ endpoint: '/otlp', temporality: 'delta' });
export const telemetry = new Telemetry({
	resource: { serviceName: 'storefront' },
	metricExporters: [otlp],
	spanExporters: [otlp],
});
const clicks = telemetry.Meter('ui').Counter('ui.clicks', { labelNames: ['button'] });

export function BuyButton() {
	const onClick = async () => {
		clicks.Add(1, { button: 'buy' });
		const span = telemetry.Tracer('ui').StartSpan('buy', { kind: 'client' });
		const headers = new Headers();
		Inject(span.Context(), headers);
		try {
			await fetch('/api/buy', { method: 'POST', headers });
		} catch (error) {
			span.RecordError(error);
			span.SetStatus('error');
		} finally {
			span.End();
		}
	};
	return <button onClick={onClick}>Buy</button>;
}
```

There is no ambient context: pass `parent: span.Context()` to start a child span.

### Sending before the page goes away

The library adds no DOM listeners. Flush when the page is hidden:

```ts
document.addEventListener('visibilitychange', () => {
	if (document.visibilityState === 'hidden') void telemetry.ForceFlush({ keepalive: true });
});
```

A keepalive flush sends at most 60 KiB and counts what it drops. Its requests start before the page goes away only when the exporter `headers` are synchronous (a record, or a function that returns one, not a promise).

## Browser metrics need delta and a collector

Many tabs sending cumulative values under one identity corrupt each other's series. Use `temporality: 'delta'` and a receiver that converts to cumulative: a collector with the `deltatocumulative` processor, or Prometheus with its experimental `otlp-deltatocumulative` feature. A response lost on the way can count an interval twice.

## Security

- **Anything in a browser bundle is public, tokens included.** Send through a same-origin proxy, or to a collector with a CORS allow-list. Do not ship long-lived credentials.
- A public ingestion endpoint receives untrusted data: set rate and size limits on the server.
- Redaction goes by key name and strips credentials and queries from URLs. **Values are not scanned for secrets**, so do not record them.
- `traceparent` is added only where you call `Inject`; do not send it to third parties.

## Migrating from 1.x

2.0.0 is a rewrite: values are aggregated in process and exporters receive snapshots.

| 1.x | 2.0.0 |
|---|---|
| `Instrumentation` singleton, `Reset` | `new Telemetry(options)` |
| `RegisterDescriptor` and `RecordMetric(value)` | `meter.Counter(name, options).Add(value, labels)` and its siblings |
| `MetricsExporter` (`OnDescriptorRegistered`, `OnMetricRecorded`) | `IMetricExporter.Export(snapshot)`, `ISpanExporter.Export(spans)` |
| `FlushAll`, `ShutdownAll` | `ForceFlush`, `Shutdown` |
| `SetDefaultLabels` | resource attributes |
| `SetMaxDescriptors`, `SetMaxSeriesPerDescriptor` | `limits`, per-instrument `seriesLimit` |
| `GetDiagnostics`, `SetDiagnosticHandler` | `Diagnostics()`, `onDiagnostic` |
| `GetDescriptor`, `ListDescriptors` | `Collect()` |
| `NullExporter`, `CallbackExporter` | `InMemoryExporter`, or your own exporter |
| `SUMMARY`, `quantiles` | removed; use a histogram |
| Zod schemas, `Assert*`, `Validate*`, `Environments` | removed |
| `./testing` | removed; use `InMemoryExporter` |
| `MetricsExporterError` from record calls | record calls never throw |

## License

MIT. See [LICENSE](./LICENSE).
