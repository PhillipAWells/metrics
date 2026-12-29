import { Utf8Length } from '../attributes.js';
import { TelemetryError } from '../errors.js';
import { IsSensitiveKey } from '../redaction.js';

export type TInstrumentKind = 'counter' | 'up_down_counter' | 'gauge' | 'histogram' | 'observable_gauge';

export interface IInstrumentOptions {
	description?: string;
	/** A UCUM unit such as `s` or `By`. */
	unit?: string;
	/** The closed set of labels the instrument accepts. */
	labelNames?: readonly string[];
	/** Histogram upper bounds. */
	buckets?: readonly number[];
	seriesLimit?: number;
}

export interface IDescriptor {
	readonly name: string;
	readonly kind: TInstrumentKind;
	readonly description: string;
	readonly unit: string;
	/** Sorted. */
	readonly labelNames: readonly string[];
	/** Histograms only. */
	readonly buckets?: readonly number[];
}

export const DEFAULT_BUCKETS: readonly number[] = Object.freeze([0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10]);

/** The label of the series that takes the excess. */
export const OVERFLOW_LABEL = 'otel.metric.overflow';

/** Instruments under this prefix belong to the library. */
export const SELF_PREFIX = 'pawells.telemetry.';

const MAX_LABELS = 32;
const MAX_BUCKETS = 512;

function IsLabelName(label: unknown): boolean {
	return (
		typeof label === 'string' &&
		label.length <= 255 &&
		/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(label) &&
		label !== 'le' &&
		!label.startsWith('__') &&
		!IsSensitiveKey(label)
	);
}

/**
 * Validates and freezes a descriptor; the caller's objects are copied.
 *
 * @throws {TelemetryError} for a bad name, unit, description, label set or bucket list
 */
export function CreateDescriptor(kind: TInstrumentKind, name: string, options: IInstrumentOptions = {}): IDescriptor {
	const { description = '', unit = '', labelNames = [], buckets } = options;
	if (typeof name !== 'string' || !/^[a-zA-Z][a-zA-Z0-9_.:-]{0,254}$/.test(name) || name.startsWith(SELF_PREFIX)) {
		throw new TelemetryError('invalid_name');
	}
	if (typeof unit !== 'string' || !/^[!-~]{0,63}$/.test(unit)) throw new TelemetryError('invalid_name');
	if (typeof description !== 'string' || Utf8Length(description) > 1024 || labelNames.length > MAX_LABELS) {
		throw new TelemetryError('limit_exceeded');
	}
	const labels = [...labelNames].sort();
	if (!labels.every(IsLabelName) || new Set(labels).size !== labels.length) throw new TelemetryError('invalid_label');
	let bounds: readonly number[] | undefined;
	if (kind === 'histogram') {
		bounds = Object.freeze([...(buckets ?? DEFAULT_BUCKETS)]);
		const ascending = bounds.every((bound, i) => Number.isFinite(bound) && (i === 0 || bound > (bounds as number[])[i - 1]!));
		if (bounds.length === 0 || bounds.length > MAX_BUCKETS || !ascending) throw new TelemetryError('invalid_buckets');
	} else if (buckets !== undefined) {
		throw new TelemetryError('invalid_buckets');
	}
	return Object.freeze({
		name,
		kind,
		description,
		unit,
		labelNames: Object.freeze(labels),
		...(bounds === undefined ? {} : { buckets: bounds }),
	});
}

/** Whether two registrations of one name are the same instrument. */
export function SameDescriptor(a: IDescriptor, b: IDescriptor): boolean {
	return JSON.stringify(a) === JSON.stringify(b);
}
