export type TVerdict = 'success' | 'retry' | 'permanent';

const RETRYABLE = new Set([408, 429, 502, 503, 504]);
const MAX_RETRY_AFTER_SECONDS = 60;

/** The OTLP retry rule. `Retry-After` is read as whole seconds only and capped. */
export function ClassifyStatus(status: number, retryAfter: string | null = null): { verdict: TVerdict; retryAfterSeconds: number | null } {
	const verdict: TVerdict = status >= 200 && status <= 299 ? 'success' : RETRYABLE.has(status) ? 'retry' : 'permanent';
	const digits = verdict === 'retry' ? /^[ \t]*(\d+)[ \t]*$/.exec(retryAfter ?? '')?.[1] : undefined;
	return { verdict, retryAfterSeconds: digits === undefined ? null : Math.min(Number(digits), MAX_RETRY_AFTER_SECONDS) };
}

export interface IBackoff {
	strategy: 'exponential' | 'linear';
	initialMs: number;
	maxMs: number;
	multiplier: number;
	/** A fraction of the capped delay, from 0 to 1. */
	jitter: number;
}

export const DEFAULT_BACKOFF: Readonly<IBackoff> = Object.freeze({
	strategy: 'exponential',
	initialMs: 1000,
	maxMs: 30_000,
	multiplier: 2,
	jitter: 0.2,
});

export const MAX_RETRIES = 3;

/** Delay after the zero-based `attempt`; never above `maxMs`, jitter included. */
export function BackoffDelay(attempt: number, random: number, backoff: Readonly<IBackoff> = DEFAULT_BACKOFF): number {
	const { strategy, initialMs, maxMs, multiplier, jitter } = backoff;
	const growth = strategy === 'linear' ? attempt + 1 : multiplier ** attempt;
	const capped = Math.min(initialMs === 0 ? 0 : initialMs * growth, maxMs);
	const sample = Number.isFinite(random) ? Math.min(Math.max(random, 0), 1) : 0.5;
	return Math.min(Math.max(0, Math.floor(capped + capped * jitter * (sample * 2 - 1))), maxMs);
}

const FAILURES_TO_PAUSE = 5;
const PAUSE_MS = 30_000;

/** After 5 failed batches in a row nothing is sent for 30 s; one more failure then pauses again. */
export class Breaker {
	private _Failures = 0;
	private _PausedUntil = 0;

	public Allows(now: number): boolean {
		return now >= this._PausedUntil;
	}

	public Succeeded(): void {
		this._Failures = 0;
		this._PausedUntil = 0;
	}

	public Failed(now: number): void {
		if (++this._Failures >= FAILURES_TO_PAUSE) this._PausedUntil = now + PAUSE_MS;
	}
}
