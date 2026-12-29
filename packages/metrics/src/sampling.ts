import type { TAttributes } from './attributes.js';
import type { ISpanContext } from './context.js';
import { TelemetryError } from './errors.js';

export type TSpanKind = 'internal' | 'server' | 'client' | 'producer' | 'consumer';

/** Decides at span start whether a span records. */
export interface ISampler {
	ShouldSample(parent: ISpanContext | undefined, traceId: string, name: string, kind: TSpanKind, attributes: TAttributes): boolean;
}

export const AlwaysOn: ISampler = Object.freeze({ ShouldSample: () => true });

export const AlwaysOff: ISampler = Object.freeze({ ShouldSample: () => false });

/**
 * Samples the traces whose last 7 id bytes are below `floor(ratio * 2^56)`.
 *
 * @throws {TelemetryError} `invalid_config` for a ratio that is not from 0 to 1
 */
export function TraceIdRatio(ratio: number): ISampler {
	if (!(ratio >= 0 && ratio <= 1)) throw new TelemetryError('invalid_config');
	// Multiplying by a power of two is exact.
	const threshold = BigInt(Math.floor(ratio * 2 ** 56));
	return Object.freeze({
		ShouldSample: (_parent: ISpanContext | undefined, traceId: string) => BigInt(`0x${traceId.slice(-14)}`) < threshold,
	});
}

/** Follows the parent's decision; a remote parent's only with `trustRemote`. Otherwise `root` decides. */
export function ParentBased(root: ISampler, options: { trustRemote?: boolean } = {}): ISampler {
	return Object.freeze({
		ShouldSample: (...args: Parameters<ISampler['ShouldSample']>) => {
			const parent = args[0];
			return parent !== undefined && (!parent.remote || options.trustRemote === true) ? parent.sampled : root.ShouldSample(...args);
		},
	});
}
