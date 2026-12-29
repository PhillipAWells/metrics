import { afterEach, describe, expect, it, vi } from 'vitest';

import { Utf8Length } from '../src/attributes.js';
import { KEEPALIVE_BUDGET, OtlpExporter, type IOtlpExporterOptions } from '../src/export/otlp-exporter.js';
import type { IMetricSnapshot } from '../src/metrics/snapshot.js';
import type { ISpanData } from '../src/trace/span.js';
import { FakeFetch, Resource, Response, Snapshot } from './helpers.js';

const endpoint = 'https://c.example.com';

afterEach(() => {
	vi.useRealTimers();
	vi.unstubAllGlobals();
});

function Metrics(value: number, count = value, series = 1): IMetricSnapshot {
	const points = (extra: object) =>
		Array.from({ length: series }, (_, i) => ({
			attributes: { i },
			startTimeUnixNano: '1',
			timeUnixNano: String(value + 1),
			...extra,
		}));
	const base = { scope: 's', description: '', unit: '' };
	return Snapshot({
		resource: { attributes: {} },
		families: [
			{ ...base, name: 'c', kind: 'counter', points: points({ value }) },
			{ ...base, name: 'h', kind: 'histogram', points: points({ count, sum: count, bounds: [1], bucketCounts: [count, 0] }) },
			{ ...base, name: 'u', kind: 'up_down_counter', points: points({ value }) },
		],
	});
}

const Span: ISpanData = {
	scope: 's',
	resource: { attributes: {} },
	context: { traceId: 'a'.repeat(32), spanId: 'b'.repeat(16), sampled: true, remote: false },
	name: 'n'.repeat(1000),
	kind: 'internal',
	startTimeUnixNano: 1n,
	endTimeUnixNano: 2n,
	attributes: {},
	droppedAttributesCount: 0,
	events: [],
	droppedEventsCount: 0,
	links: [],
	droppedLinksCount: 0,
	status: { code: 'unset' },
};

/* eslint-disable @typescript-eslint/no-explicit-any */
function Sent(body: string): Record<string, any> {
	const metrics = JSON.parse(body).resourceMetrics[0].scopeMetrics[0].metrics;
	return Object.fromEntries(metrics.map((m: any) => [m.name, (m.sum ?? m.histogram).dataPoints[0]]));
}

function Exporter(options: Partial<IOtlpExporterOptions> = {}, ...replies: Parameters<typeof FakeFetch>) {
	const fetch = FakeFetch(...replies);
	return { fetch, exporter: new OtlpExporter({ endpoint, fetch, jitter: () => 0.5, ...options }) };
}

describe('otlp exporter', () => {
	it('posts to the signal paths with the headers', async () => {
		const { fetch, exporter } = Exporter({ headers: { 'x-key': 'v' } });
		await exporter.Export(Metrics(1));
		await exporter.Export([Span]);
		await exporter.Export([]);
		expect(fetch.calls.map((call) => call.url)).toEqual([`${endpoint}/v1/metrics`, `${endpoint}/v1/traces`]);
		expect(fetch.calls[0]?.init.headers).toEqual({ 'x-key': 'v', 'Content-Type': 'application/json' });
	});

	it('calls a header function for each request', async () => {
		let n = 0;
		const { fetch, exporter } = Exporter({ headers: async () => ({ n: String(++n) }) });
		await exporter.Export([Span]);
		await exporter.Export([Span]);
		expect(fetch.calls[1]?.init.headers.n).toBe('2');
		const failing = Exporter({ headers: () => Promise.reject(new Error('secret')) });
		await expect(failing.exporter.Export([Span])).rejects.toThrow('export failed');
		const throwing = Exporter({
			headers: () => {
				throw new Error('secret');
			},
		});
		await expect(throwing.exporter.Export([Span])).rejects.toThrow('export failed');
	});

	it('gives up on a header callback that never settles', async () => {
		vi.useFakeTimers();
		const { fetch, exporter } = Exporter({ headers: () => new Promise(() => undefined), timeoutMs: 100 });
		const failed = expect(exporter.Export([Span])).rejects.toThrow('export failed');
		await vi.advanceTimersByTimeAsync(100);
		await failed;
		expect(fetch.calls).toHaveLength(0);
	});

	it('sends deltas and carries a failed export into the next', async () => {
		const { fetch, exporter } = Exporter({ temporality: 'delta' }, Response(200), Response(400));
		await exporter.Export(Metrics(5));
		await expect(exporter.Export(Metrics(8))).rejects.toThrow('export failed');
		await exporter.Export(Metrics(10));
		const last = Sent(fetch.calls[2]!.init.body);
		expect(last.c).toMatchObject({ asInt: '5', startTimeUnixNano: '6' });
		expect(last.h).toMatchObject({ count: '5', sum: 5, bucketCounts: ['5', '0'] });
		expect(last.u).toMatchObject({ asInt: '10', startTimeUnixNano: '1' });
		expect(JSON.parse(fetch.calls[0]!.init.body).resourceMetrics[0].scopeMetrics[0].metrics[0].sum.aggregationTemporality).toBe(1);
		await exporter.Export(Metrics(10));
		expect(Object.keys(Sent(fetch.calls[3]!.init.body))).toEqual(['u']);
	});

	it('does not count what is in flight twice on keepalive', async () => {
		let release = (): void => undefined;
		const bodies: string[] = [];
		const fetch = (_url: string, init: { body: string }) =>
			new Promise<ReturnType<typeof Response>>((resolve) => {
				bodies.push(init.body);
				if (bodies.length === 1) release = () => resolve(Response(200));
				else resolve(Response(200));
			});
		const exporter = new OtlpExporter({ endpoint, fetch, temporality: 'delta' });
		const first = exporter.Export(Metrics(5));
		await Promise.resolve();
		const second = exporter.Export(Metrics(8), { keepalive: true });
		expect(bodies).toHaveLength(2);
		expect(Sent(bodies[1]!).c.asInt).toBe('3');
		release();
		await Promise.all([first, second]);
		// The older request finishing last must not move the baseline back.
		await exporter.Export(Metrics(9));
		expect(Sent(bodies[2]!).c.asInt).toBe('1');
	});

	it('sends nothing while disabled', async () => {
		let enabled = false;
		const { fetch, exporter } = Exporter({ enabled: () => enabled });
		await exporter.Export(Metrics(1));
		await exporter.Export([Span]);
		expect(fetch.calls).toHaveLength(0);
		enabled = true;
		await exporter.Export([Span]);
		expect(fetch.calls).toHaveLength(1);
		const broken = Exporter({
			enabled: () => {
				throw new Error('no');
			},
		});
		await broken.exporter.Export([Span]);
		expect(broken.fetch.calls).toHaveLength(0);
	});

	it('retries with Retry-After and backoff', async () => {
		vi.useFakeTimers();
		const { fetch, exporter } = Exporter({}, Response(503, '', { 'retry-after': '2' }), new Error('down'));
		const done = exporter.Export([Span]);
		await vi.advanceTimersByTimeAsync(1999);
		expect(fetch.calls).toHaveLength(1);
		await vi.advanceTimersByTimeAsync(1);
		expect(fetch.calls).toHaveLength(2);
		await vi.advanceTimersByTimeAsync(2000);
		await done;
		expect(fetch.calls).toHaveLength(3);
	});

	it('gives up after three retries, at a deadline, on keepalive and after shutdown', async () => {
		vi.useFakeTimers();
		const down = (): Error[] => Array.from({ length: 8 }, () => new Error('down'));
		const all = Exporter({}, ...down());
		const failed = expect(all.exporter.Export([Span])).rejects.toThrow('export failed');
		await vi.advanceTimersByTimeAsync(10_000);
		await failed;
		expect(all.fetch.calls).toHaveLength(4);
		for (const [context, stop] of [
			[{ timeoutMs: 500 }, false],
			[{ keepalive: true }, false],
			[{}, true],
		] as const) {
			const once = Exporter({}, ...down());
			if (stop) once.exporter.Shutdown();
			await expect(once.exporter.Export([Span], context)).rejects.toThrow('export failed');
			expect(once.fetch.calls).toHaveLength(1);
		}
	});

	it('pauses after five failed batches and reports partial success', async () => {
		const { fetch, exporter } = Exporter({}, ...Array.from({ length: 5 }, () => Response(400)));
		for (let i = 0; i < 5; i++) await expect(exporter.Export([Span])).rejects.toThrow('export failed');
		await expect(exporter.Export([Span])).rejects.toThrow('circuit open');
		expect(fetch.calls).toHaveLength(5);
		const partial = Exporter({}, Response(200, '{"partialSuccess":{"rejectedSpans":"1"}}'));
		expect(await partial.exporter.Export([Span])).toEqual({ rejected: 1, dropped: 0 });
		expect(partial.fetch.calls).toHaveLength(1);
	});

	it('keeps a keepalive flush within its budget and counts the rest', async () => {
		const { fetch, exporter } = Exporter({ temporality: 'delta' });
		const budget = { remaining: KEEPALIVE_BUDGET };
		const spans = await exporter.Export(Array(100).fill(Span), { keepalive: true, budget });
		expect(spans.dropped).toBeGreaterThan(0);
		expect(spans.dropped).toBeLessThan(100);
		expect(fetch.calls[0]!.init.body.length).toBeLessThanOrEqual(KEEPALIVE_BUDGET);
		expect(await exporter.Export([Span], { keepalive: true, budget: { remaining: 10 } })).toEqual({ dropped: 1 });
		const metrics = await exporter.Export(Metrics(1, 1, 100), { keepalive: true, budget: { remaining: 15_000 } });
		// An instrument that does not fit is dropped whole.
		expect(metrics.dropped).toBe(200);
		expect(fetch.calls[1]!.init.body.length).toBeLessThanOrEqual(15_000);
		expect(await exporter.Export(Metrics(1), { keepalive: true, budget: { remaining: 0 } })).toEqual({ dropped: 2 });
		await exporter.Export(Metrics(1, 1, 500));
		// What was dropped was not acknowledged and is still sent: all of h, and only what is new of c.
		const sent = JSON.parse(fetch.calls[2]!.init.body).resourceMetrics[0].scopeMetrics[0].metrics;
		expect(sent[0]).toMatchObject({ name: 'c' });
		expect(sent[0].sum.dataPoints).toHaveLength(400);
		expect(sent[1]).toMatchObject({ name: 'h' });
		expect(sent[1].histogram.dataPoints).toHaveLength(500);
	});

	it('counts the resource against the keepalive budget', async () => {
		const { fetch, exporter } = Exporter();
		const resource = Resource(Object.fromEntries(Array.from({ length: 10 }, (_, i) => [`r${i}`, 'é'.repeat(500)])));
		const result = await exporter.Export({ ...Metrics(1, 1, 100), resource }, { keepalive: true, budget: { remaining: 15_000 } });
		expect(result.dropped).toBe(300);
		expect(fetch.calls).toHaveLength(0);
		await exporter.Export({ ...Metrics(1), resource }, { keepalive: true, budget: { remaining: 15_000 } });
		expect(Utf8Length(fetch.calls[0]!.init.body)).toBeLessThanOrEqual(15_000);
	});

	it('counts each scope name against the keepalive budget', async () => {
		const { fetch, exporter } = Exporter();
		const [counter] = Metrics(1).families;
		const families = Array.from({ length: 10 }, (_, i) => ({ ...counter!, scope: `${i}`.repeat(1000) }));
		const result = await exporter.Export({ ...Metrics(1), families }, { keepalive: true, budget: { remaining: 5000 } });
		expect(result.dropped).toBeGreaterThan(0);
		expect(Utf8Length(fetch.calls[0]!.init.body)).toBeLessThanOrEqual(5000);
	});

	it('requires a fetch and a good endpoint', () => {
		expect(() => new OtlpExporter({ endpoint: '//x' })).toThrow('invalid endpoint');
		expect(new OtlpExporter({ endpoint })).toBeInstanceOf(OtlpExporter);
		vi.stubGlobal('fetch', undefined);
		expect(() => new OtlpExporter({ endpoint })).toThrow('missing fetch');
	});
});
