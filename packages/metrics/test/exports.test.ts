import { readFileSync, readdirSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

import * as root from '../src/index.js';
import * as prometheus from '../src/prometheus.js';

describe('exports', () => {
	it('are exactly the documented values', () => {
		expect(Object.keys(root).sort()).toMatchInlineSnapshot(`
			[
			  "AlwaysOff",
			  "AlwaysOn",
			  "DEFAULT_LIMITS",
			  "ExportError",
			  "Extract",
			  "InMemoryExporter",
			  "Inject",
			  "OtlpExporter",
			  "ParentBased",
			  "SYSTEM_CLOCK",
			  "Telemetry",
			  "TelemetryError",
			  "TraceIdRatio",
			]
		`);
		expect(Object.keys(prometheus).sort()).toMatchInlineSnapshot(`
			[
			  "PROMETHEUS_CONTENT_TYPE",
			  "RenderPrometheus",
			]
		`);
	});

	it('keep the Prometheus module out of the root entry', () => {
		const src = new URL('../src/', import.meta.url);
		const files = readdirSync(src, { recursive: true, encoding: 'utf8' }).filter((file) => file.endsWith('.ts'));
		const importers = files.filter((file) =>
			/from '[./]*(prometheus|prometheus-names|units)\.js'/.test(readFileSync(new URL(file.replaceAll('\\', '/'), src), 'utf8')),
		);
		expect(importers.sort()).toEqual(['prometheus-names.ts', 'prometheus.ts']);
	});
});
