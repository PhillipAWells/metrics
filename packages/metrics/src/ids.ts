import { TelemetryError } from './errors.js';
import { GlobalRandom, type TRandomSource } from './platform.js';

export type { TRandomSource };

const ATTEMPTS = 8;

/**
 * The given source, or `crypto.getRandomValues`. There is no other fallback.
 *
 * @throws {TelemetryError} `missing_random` when the host has no source and none was given
 */
export function ResolveRandom(random?: TRandomSource): TRandomSource {
	const source = random ?? GlobalRandom();
	if (source === undefined) throw new TelemetryError('missing_random');
	return source;
}

function Id(random: TRandomSource, size: number): string {
	const bytes = new Uint8Array(size);
	for (let attempt = 0; attempt < ATTEMPTS && bytes.every((byte) => byte === 0); attempt++) random(bytes);
	// A source that only returns zeros still must not produce the invalid all-zero id.
	if (bytes.every((byte) => byte === 0)) bytes[size - 1] = 1;
	return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
}

/** A trace id: 32 lowercase hex characters, not all zero. */
export function GenerateTraceId(random: TRandomSource): string {
	return Id(random, 16);
}

/** A span id: 16 lowercase hex characters, not all zero. */
export function GenerateSpanId(random: TRandomSource): string {
	return Id(random, 8);
}
