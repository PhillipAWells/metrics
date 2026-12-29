import { describe, expect, it } from 'vitest';

import { DropCounters } from '../src/diagnostics.js';

describe('diagnostics', () => {
	it('counts per signal and reason', () => {
		const drops = new DropCounters();
		drops.Record('traces', 'limits', 2);
		drops.Record('metrics', 'limits');
		drops.Record('traces', 'limits');
		drops.Record('traces', 'limits', 0);
		expect(drops.Snapshot()).toEqual([
			{ signal: 'metrics', reason: 'limits', count: 1 },
			{ signal: 'traces', reason: 'limits', count: 3 },
		]);
	});

	it('contains a throwing or re-entering handler', () => {
		let calls = 0;
		const drops: DropCounters = new DropCounters(() => {
			calls++;
			drops.Record('metrics', 'rejected');
			throw new Error('handler');
		});
		expect(() => drops.Record('metrics', 'limits')).not.toThrow();
		drops.Record('metrics', 'limits');
		expect(calls).toBe(2);
		expect(drops.Snapshot()).toHaveLength(2);
	});
});
