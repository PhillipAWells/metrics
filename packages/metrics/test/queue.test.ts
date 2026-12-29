import { describe, expect, it } from 'vitest';

import { BatchQueue } from '../src/export/queue.js';

describe('queue', () => {
	it('drops the newest when full and hands out one batch at a time', () => {
		const queue = new BatchQueue<number>(3, 2);
		expect([1, 2, 3, 4].map((n) => queue.Push(n))).toEqual([true, true, true, false]);
		expect(queue.Take()).toEqual([1, 2]);
		expect(queue.Take()).toBeUndefined();
		queue.Done();
		expect(queue.Take()).toEqual([3]);
		queue.Done();
		expect(queue.Take()).toBeUndefined();
	});

	it('drains everything in batches', () => {
		const queue = new BatchQueue<number>(10, 2);
		[1, 2, 3].forEach((n) => queue.Push(n));
		expect(queue.Drain()).toEqual([[1, 2], [3]]);
		expect(queue.Size).toBe(0);
	});
});
