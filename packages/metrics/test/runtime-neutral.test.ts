import { execFileSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

const dist = new URL('../dist/', import.meta.url);

/** Hides the Node.js globals, then loads the built package and records with it. */
const SCRIPT = `
const [root, prometheus] = process.argv.slice(1);
const log = console.log;
for (const name of ['process', 'Buffer', 'require', 'global', 'setImmediate']) globalThis[name] = undefined;
const { Telemetry, InMemoryExporter, OtlpExporter } = await import(root);
const { RenderPrometheus } = await import(prometheus);
const memory = new InMemoryExporter();
const fetch = async () => ({ status: 200, headers: { get: () => null }, text: async () => '' });
const telemetry = new Telemetry({
	resource: { serviceName: 'neutral' },
	metricExporters: [memory, new OtlpExporter({ endpoint: '/otlp', fetch })],
	spanExporters: [memory],
});
telemetry.Meter('m').Counter('jobs').Add(1);
telemetry.Tracer('t').StartSpan('work').End();
const report = await telemetry.Shutdown();
log(JSON.stringify({ ok: report.ok, spans: memory.Spans.length, text: RenderPrometheus(telemetry.Collect()).includes('jobs_total 1') }));
`;

describe('built package', () => {
	it('loads and records without Node.js globals', () => {
		expect(existsSync(new URL('index.js', dist)), 'run `yarn build` first').toBe(true);
		const args = ['--input-type=module', '-e', SCRIPT, new URL('index.js', dist).href, new URL('prometheus.js', dist).href];
		const output = execFileSync(process.execPath, args, { encoding: 'utf8', timeout: 30_000 });
		expect(JSON.parse(output)).toEqual({ ok: true, spans: 1, text: true });
	});
});
