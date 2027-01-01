# metrics

Application metrics and tracing, sent as OTLP/HTTP JSON.

[![CI](https://github.com/PhillipAWells/metrics/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/PhillipAWells/metrics/actions/workflows/ci.yml)
[![Release](https://github.com/PhillipAWells/metrics/actions/workflows/release.yml/badge.svg?event=push)](https://github.com/PhillipAWells/metrics/actions/workflows/release.yml)
[![GitHub release](https://img.shields.io/github/v/release/PhillipAWells/metrics)](https://github.com/PhillipAWells/metrics/releases)
[![npm](https://img.shields.io/npm/v/@pawells/metrics)](https://www.npmjs.com/package/@pawells/metrics)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](./LICENSE)
[![Sponsor](https://img.shields.io/github/sponsors/PhillipAWells)](https://github.com/sponsors/PhillipAWells)

| Package | Description |
|---|---|
| [`@pawells/metrics`](./packages/metrics/README.md) | Metrics and traces for browsers, Node.js and React Native |

## Installation

Only dev builds of 2.0.0 are published so far. Without `@dev` you get an empty placeholder.

```bash
yarn add @pawells/metrics@dev
```

## Usage

```ts
import { OtlpExporter, Telemetry } from '@pawells/metrics';

const otlp = new OtlpExporter({ endpoint: 'http://localhost:4318' });
const telemetry = new Telemetry({ resource: { serviceName: 'checkout' }, metricExporters: [otlp] });
telemetry.Meter('jobs').Counter('jobs.done').Add(1);
await telemetry.Shutdown();
```

See the [package README](./packages/metrics/README.md) and [specification](./packages/metrics/SPEC.md).

## Development

```bash
sh scripts/check.sh
```

## License

MIT. See [LICENSE](./LICENSE).
