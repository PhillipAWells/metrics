import { afterEach, describe, expect, it, vi } from 'vitest';

import { InMemoryExporter } from '../src/export/memory.js';
import { OtlpExporter } from '../src/export/otlp-exporter.js';
import { Telemetry, type ITelemetryOptions } from '../src/telemetry.js';
import { CountingRandom, FakeFetch, ManualClock } from './helpers.js';

const resource = { serviceName: 'checkout' };

afterEach(() => {
	vi.useRealTimers();
	vi.unstubAllGlobals();
});

function Setup(options: Partial<ITelemetryOptions> = {}): { memory: InMemoryExporter; telemetry: Telemetry } {
	const memory = new InMemoryExporter();
	const telemetry = new Telemetry({
		resource,
		metricExporters: [memory],
		spanExporters: [memory],
		clock: new ManualClock(),
		random: CountingRandom(),
		...options,
	});
	return { memory, telemetry };
}

const names = (telemetry: Telemetry): string[] => telemetry.Collect().families.map((family) => family.descriptor.name);

describe('telemetry', () => {
	it('flushes periodically', async () => {
		vi.useFakeTimers();
		const { memory, telemetry } = Setup();
		telemetry.Meter('m').Counter('c').Add(1);
		telemetry.Tracer('t').StartSpan('s').End();
		await vi.advanceTimersByTimeAsync(5000);
		expect(memory.Spans).toHaveLength(1);
		await vi.advanceTimersByTimeAsync(55_000);
		expect(memory.Snapshots).toHaveLength(1);
		await telemetry.Shutdown();
		expect(vi.getTimerCount()).toBe(0);
	});

	it('sends a full batch at once', async () => {
		vi.useFakeTimers();
		const { memory, telemetry } = Setup({ limits: { batchSize: 2, queueSize: 3 } });
		for (let i = 0; i < 5; i++) telemetry.Tracer('t').StartSpan('s').End();
		await vi.advanceTimersByTimeAsync(0);
		expect(memory.Spans).toHaveLength(3);
		expect(telemetry.Diagnostics()).toEqual([{ signal: 'traces', reason: 'queue_full', count: 2 }]);
		await telemetry.Shutdown();
	});

	it('skips overlapping flushes and isolates a hanging or failing exporter', async () => {
		vi.useFakeTimers();
		const hanging = { Export: vi.fn(() => new Promise<void>(() => undefined)) };
		const failing = {
			Export: (): void => {
				throw new Error('https://secret.example.com');
			},
		};
		const { memory, telemetry } = Setup({
			metricExporters: [hanging, failing, new InMemoryExporter()],
			metricIntervalMs: 1000,
			limits: { exportTimeoutMs: 5000 },
		});
		await vi.advanceTimersByTimeAsync(4000);
		expect(hanging.Export).toHaveBeenCalledTimes(1);
		telemetry.Meter('m').Counter('c').Add(1);
		const flush = telemetry.ForceFlush({ timeoutMs: 100 });
		await vi.advanceTimersByTimeAsync(10_000);
		const report = await flush;
		expect(report.ok).toBe(false);
		expect(report.exports.map((entry) => entry.outcome)).toEqual(['timed_out', 'failed', 'ok', 'ok'].slice(0, report.exports.length));
		expect(JSON.stringify(telemetry.Diagnostics())).not.toContain('secret');
		expect(memory.Spans).toEqual([]);
		const stop = telemetry.Shutdown({ timeoutMs: 100 });
		await vi.advanceTimersByTimeAsync(20_000);
		expect((await stop).ok).toBe(false);
	});

	it('reports itself', async () => {
		const { telemetry } = Setup();
		const meter = telemetry.Meter('m');
		const counter = meter.Counter('c', { labelNames: ['k'], seriesLimit: 1 });
		counter.Add(1, { k: '1' });
		counter.Add(1, { k: '2' });
		telemetry.Tracer('t').StartSpan('s').End();
		expect(names(telemetry)).toContain('pawells.telemetry.queue.size');
		await telemetry.ForceFlush();
		expect(names(telemetry)).toEqual([
			'c',
			'pawells.telemetry.export.duration',
			'pawells.telemetry.exports',
			'pawells.telemetry.queue.size',
			'pawells.telemetry.records.dropped',
			'pawells.telemetry.series.overflow',
		]);
		await telemetry.Shutdown();
	});

	it('shuts down once, then ignores records', async () => {
		const shutdown = vi.fn(() => {
			throw new Error('no');
		});
		const exporter = { Export: vi.fn(), Shutdown: shutdown };
		const { telemetry } = Setup({ metricExporters: [exporter], spanExporters: [exporter] });
		const counter = telemetry.Meter('m').Counter('c');
		const span = telemetry.Tracer('t').StartSpan('s');
		const first = telemetry.Shutdown();
		expect(telemetry.Shutdown()).toBe(first);
		expect(telemetry.ForceFlush()).toBe(first);
		expect((await first).ok).toBe(true);
		counter.Add(1);
		span.End();
		expect(shutdown).toHaveBeenCalledTimes(1);
		expect(names(telemetry)).not.toContain('c');
		expect(telemetry.Diagnostics()).toContainEqual({ signal: 'traces', reason: 'rejected', count: 1 });
	});

	it('bounds a hanging Shutdown', async () => {
		vi.useFakeTimers();
		const never = () => new Promise<void>(() => undefined);
		const { telemetry } = Setup({ metricExporters: [{ Export: () => undefined, Shutdown: never }] });
		const stop = telemetry.Shutdown({ timeoutMs: 50 });
		await vi.advanceTimersByTimeAsync(50);
		expect((await stop).ok).toBe(true);
	});

	it('starts keepalive requests at once, metrics first', async () => {
		const fetch = FakeFetch();
		const otlp = new OtlpExporter({ endpoint: '/otlp', fetch });
		const { telemetry } = Setup({ metricExporters: [otlp], spanExporters: [otlp] });
		telemetry.Meter('m').Counter('c').Add(1);
		telemetry.Tracer('t').StartSpan('s').End();
		const flush = telemetry.ForceFlush({ keepalive: true });
		expect(fetch.calls.map((call) => call.url)).toEqual(['/otlp/v1/metrics', '/otlp/v1/traces']);
		expect(fetch.calls.every((call) => call.init.keepalive)).toBe(true);
		expect((await flush).ok).toBe(true);
		await telemetry.Shutdown();
	});

	it('needs a random source only to record spans', () => {
		vi.stubGlobal('crypto', undefined);
		expect(() => new Telemetry({ resource, spanExporters: [new InMemoryExporter()] })).toThrow('missing random');
		const telemetry = new Telemetry({ resource });
		const [first, second] = [telemetry.Tracer('t').StartSpan('a'), telemetry.Tracer('t').StartSpan('b')];
		expect(first.IsRecording()).toBe(false);
		expect(first.Context().traceId).not.toBe(second.Context().traceId);
	});

	it('keeps what an in-memory exporter holds bounded', () => {
		const memory = new InMemoryExporter();
		for (let i = 0; i < 101; i++) memory.Export({ resource: { attributes: {} }, families: [] });
		expect(memory.Snapshots).toHaveLength(100);
		memory.Reset();
		expect(memory.Snapshots).toHaveLength(0);
	});
});
