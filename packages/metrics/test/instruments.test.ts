import { describe, expect, it } from 'vitest';

import { DEFAULT_LIMITS } from '../src/attributes.js';
import { Meter, Registry, type IMeterCore, type TObserve } from '../src/metrics/instruments.js';
import { CORE } from './helpers.js';

function Setup(limits = {}): { core: IMeterCore; registry: Registry; meter: Meter } {
	const core = { ...CORE(), limits: { ...DEFAULT_LIMITS, ...limits }, stopped: false };
	const registry = new Registry(core);
	return { core, registry, meter: new Meter(registry, 'test') };
}

const Points = (registry: Registry, name: string) =>
	(registry.Collect().find((family) => family.descriptor.name === name)?.points ?? []).map((point) => ({
		...point,
		attributes: { ...point.attributes },
	}));

describe('instruments', () => {
	it('returns the same instrument for the same definition only', () => {
		const { meter } = Setup();
		expect(meter.Counter('c', { unit: 's' })).toBe(meter.Counter('c', { unit: 's' }));
		expect(() => meter.Counter('c')).toThrow('conflicting descriptor');
		expect(() => meter.Gauge('c', { unit: 's' })).toThrow('conflicting descriptor');
		expect(() => meter.Gauge('g', { seriesLimit: 0 })).toThrow('invalid config');
	});

	it('records sums, gauges and histograms', () => {
		const { meter, registry } = Setup();
		const counter = meter.Counter('c', { labelNames: ['k'] });
		counter.Add(2, { k: 'a' });
		counter.Add(3, { k: 'a' });
		const upDown = meter.UpDownCounter('u');
		upDown.Add(1);
		upDown.Add(-3);
		meter.Gauge('g').Set(-1.5);
		meter.Histogram('h', { buckets: [1] }).Record(1);
		expect(Points(registry, 'c')).toMatchObject([{ attributes: { k: 'a' }, value: 5 }]);
		expect(Points(registry, 'u')).toMatchObject([{ value: -2 }]);
		expect(Points(registry, 'g')).toMatchObject([{ value: -1.5 }]);
		expect(Points(registry, 'h')).toMatchObject([{ count: 1, sum: 1, bucketCounts: [1, 0] }]);
	});

	it('refuses bad values without throwing', () => {
		const { core, meter, registry } = Setup();
		const counter = meter.Counter('c');
		counter.Add(-1);
		counter.Add(NaN);
		counter.Add('1' as unknown as number);
		meter.Gauge('g').Set(Infinity);
		meter.Histogram('h').Record('x' as unknown as number);
		expect(core.drops.Snapshot()).toEqual([{ signal: 'metrics', reason: 'invalid_value', count: 5 }]);
		expect(registry.Collect()).toEqual([]);
	});

	it('drops unknown and unusable labels and bounds values', () => {
		const { core, meter, registry } = Setup();
		const counter = meter.Counter('c', { labelNames: ['a', 'b'] });
		counter.Add(1, { a: 'x'.repeat(2000), b: {} as unknown as string, extra: 'y' });
		const [point] = Points(registry, 'c');
		expect((point?.attributes.a as string).length).toBe(1024);
		expect(Object.keys(point?.attributes ?? {})).toEqual(['a']);
		expect(core.drops.Snapshot().map((d) => d.reason)).toEqual(['invalid_value', 'limits', 'unknown_label']);
		const throwing = {
			get a(): string {
				throw new Error('no');
			},
		};
		expect(() => counter.Add(1, throwing)).not.toThrow();
	});

	it('caps series and instruments', () => {
		const { core, meter, registry } = Setup({ maxInstruments: 1 });
		const counter = meter.Counter('c', { labelNames: ['k'], seriesLimit: 2 });
		for (const k of ['1', '2', '3', '4']) counter.Add(1, { k });
		expect(Points(registry, 'c').map((p) => p.attributes)).toEqual([{ k: '1' }, { k: '2' }, { 'otel.metric.overflow': true }]);
		expect(registry.Overflowed()).toEqual(['c']);
		expect(() => meter.Counter('d')).toThrow('limit exceeded');
		expect(core.drops.Snapshot()).toEqual([
			{ signal: 'metrics', reason: 'cardinality', count: 2 },
			{ signal: 'metrics', reason: 'limits', count: 1 },
		]);
	});

	it('runs observable callbacks on collect only, contained, and evicts', () => {
		const { core, meter, registry } = Setup();
		let rooms = ['a', 'b'];
		let calls = 0;
		let late: TObserve | undefined;
		meter.ObservableGauge(
			'o',
			(observe) => {
				calls++;
				late = observe;
				for (const room of rooms) observe(1, { room });
				observe(NaN);
			},
			{ labelNames: ['room'] },
		);
		meter.ObservableGauge('bad', () => {
			throw new Error('callback');
		});
		expect(calls).toBe(0);
		expect(Points(registry, 'o')).toHaveLength(2);
		rooms = ['b'];
		expect(Points(registry, 'o')).toMatchObject([{ attributes: { room: 'b' } }]);
		late?.(1, { room: 'c' });
		expect(Points(registry, 'o')).toHaveLength(1);
		expect(core.drops.Snapshot().map((d) => d.reason)).toContain('callback_error');
	});

	it('handles a rejecting async callback', async () => {
		const { core, meter, registry } = Setup();
		meter.ObservableGauge('o', async () => {
			throw new Error('late');
		});
		registry.Collect();
		await Promise.resolve();
		expect(core.drops.Snapshot()).toEqual([{ signal: 'metrics', reason: 'callback_error', count: 1 }]);
	});

	it('ignores records after stop', () => {
		const { core, meter, registry } = Setup();
		core.stopped = true;
		meter.Counter('c').Add(1);
		meter.Histogram('h').Record(1);
		expect(registry.Collect()).toEqual([]);
	});
});
