import { afterEach, describe, expect, it, vi } from 'vitest';

import { SYSTEM_CLOCK, ToNanos } from '../src/clock.js';
import { After, Every, MonotonicMs } from '../src/platform.js';

afterEach(() => {
	vi.useRealTimers();
	vi.unstubAllGlobals();
});

describe('clock', () => {
	it('reads wall and monotonic time', () => {
		expect(SYSTEM_CLOCK.Now()).toBeGreaterThan(0);
		expect(SYSTEM_CLOCK.Monotonic()).toBeGreaterThanOrEqual(0);
		vi.stubGlobal('performance', undefined);
		expect(MonotonicMs()).toBeGreaterThan(1_000_000);
	});

	it('converts to nanoseconds', () => {
		expect(ToNanos(1_700_000_000_100)).toBe(1_700_000_000_100_000_000n);
		expect(ToNanos(1.5)).toBe(1_500_000n);
		expect([ToNanos(-1), ToNanos(NaN), ToNanos(Infinity)]).toEqual([0n, 0n, 0n]);
	});

	it('runs and cancels timers', () => {
		vi.useFakeTimers();
		const once = vi.fn();
		const often = vi.fn();
		After(10, once).Cancel();
		const timer = Every(10, often);
		vi.advanceTimersByTime(35);
		timer.Cancel();
		vi.advanceTimersByTime(100);
		expect(once).not.toHaveBeenCalled();
		expect(often).toHaveBeenCalledTimes(3);
	});
});
