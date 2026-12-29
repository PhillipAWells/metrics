import { describe, expect, it } from 'vitest';

import { Observe, SeriesMap, type IHistogramCell } from '../src/metrics/aggregation.js';
import { Attributes } from './helpers.js';

describe('aggregation', () => {
	it('puts a value equal to a bound in its bucket', () => {
		const cell: IHistogramCell = { attributes: Attributes({}), start: 0n, count: 0, sum: 0, bucketCounts: [0, 0, 0] };
		for (const value of [1, 1.5, 2, 3, NaN, Infinity]) Observe(cell, [1, 2], value);
		expect(cell.bucketCounts).toEqual([1, 2, 3]);
		expect([cell.count, cell.sum]).toEqual([6, 7.5]);
	});

	it('folds the excess into one series and frees places', () => {
		const map = new SeriesMap(1, (attributes) => ({ attributes, start: 0n }));
		expect(map.Resolve([['a', '1']]).folded).toBe(false);
		expect(map.Overflowed).toBe(false);
		expect(map.Resolve([['a', '2']]).folded).toBe(true);
		expect(map.Resolve([['a', '3']]).folded).toBe(true);
		expect(map.Resolve([['a', '1']]).folded).toBe(false);
		expect(map.Cells().map((cell) => ({ ...cell.attributes }))).toEqual([{ a: '1' }, { 'otel.metric.overflow': true }]);
		map.Retain(() => false);
		expect(map.Overflowed).toBe(false);
		expect(map.Resolve([['a', '2']]).folded).toBe(false);
	});
});
