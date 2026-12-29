import { MonotonicMs } from './platform.js';

/** The time source of a `Telemetry`. */
export interface IClock {
	/** Wall-clock milliseconds since the Unix epoch. */
	Now(): number;
	/** Milliseconds that never go backwards, from an arbitrary origin. */
	Monotonic(): number;
}

/** `Date.now` and `performance.now`. */
export const SYSTEM_CLOCK: IClock = { Now: () => Date.now(), Monotonic: MonotonicMs };

/** Milliseconds as whole nanoseconds, never negative. */
export function ToNanos(ms: number): bigint {
	if (!Number.isFinite(ms) || ms <= 0) return 0n;
	const whole = Math.floor(ms);
	return BigInt(whole) * 1_000_000n + BigInt(Math.round((ms - whole) * 1_000_000));
}
