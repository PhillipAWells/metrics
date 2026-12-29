import { describe, expect, it } from 'vitest';

import { BackoffDelay, Breaker, ClassifyStatus } from '../src/export/retry.js';
import { Vectors } from './helpers.js';

interface IStatusCase {
	status: number;
	retryAfter: string | null;
	verdict: string;
	retryAfterSeconds: number | null;
}

interface IBackoffCase {
	name: string;
	strategy: 'exponential' | 'linear';
	initialMs: number;
	maxMs: number;
	multiplier: number;
	jitter: number;
	attempt: number;
	random: number;
	expectedMs: number;
}

describe('retry', () => {
	it.each(Vectors<{ cases: IStatusCase[] }>('retry-status').cases)('$status $retryAfter', (entry) => {
		expect(ClassifyStatus(entry.status, entry.retryAfter)).toEqual({
			verdict: entry.verdict,
			retryAfterSeconds: entry.retryAfterSeconds,
		});
	});

	it.each(Vectors<{ cases: IBackoffCase[] }>('backoff').cases)('$name', ({ attempt, random, expectedMs, ...backoff }) => {
		expect(BackoffDelay(attempt, random, backoff)).toBe(expectedMs);
	});

	it('pauses after five failures and again after one more', () => {
		const breaker = new Breaker();
		for (let i = 0; i < 4; i++) breaker.Failed(0);
		expect(breaker.Allows(0)).toBe(true);
		breaker.Failed(0);
		expect([breaker.Allows(29_999), breaker.Allows(30_000)]).toEqual([false, true]);
		breaker.Failed(30_000);
		expect(breaker.Allows(30_001)).toBe(false);
		breaker.Succeeded();
		expect(breaker.Allows(30_001)).toBe(true);
	});
});
