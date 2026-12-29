import { IsSensitiveKey, REDACTED, RedactString, RedactText } from './redaction.js';

/** An attribute value. */
export type TAttributeValue = string | number | boolean | readonly string[];

/** Attributes by key. Records returned by the library have no prototype. */
export type TAttributes = Readonly<Record<string, TAttributeValue>>;

/** Size limits of one `Telemetry`. */
export interface ILimits {
	maxAttributes: number;
	maxKeyBytes: number;
	maxValueBytes: number;
	maxArrayLength: number;
	maxEventsPerSpan: number;
	maxLinksPerSpan: number;
	maxAttributesPerEvent: number;
	maxInstruments: number;
	maxSeriesPerInstrument: number;
	queueSize: number;
	batchSize: number;
	/** Longest one export may take before it counts as failed. */
	exportTimeoutMs: number;
}

export const DEFAULT_LIMITS: Readonly<ILimits> = Object.freeze({
	maxAttributes: 128,
	maxKeyBytes: 256,
	maxValueBytes: 1024,
	maxArrayLength: 64,
	maxEventsPerSpan: 128,
	maxLinksPerSpan: 128,
	maxAttributesPerEvent: 32,
	maxInstruments: 1000,
	maxSeriesPerInstrument: 2000,
	queueSize: 2048,
	batchSize: 512,
	exportTimeoutMs: 30_000,
});

/** Bytes of `text` in UTF-8. */
export function Utf8Length(text: string): number {
	let bytes = 0;
	for (const c of text) {
		const code = c.codePointAt(0) as number;
		bytes += code < 0x80 ? 1 : code < 0x800 ? 2 : code < 0x10000 ? 3 : 4;
	}
	return bytes;
}

const MARKER = '...';

/** Cuts at a character boundary so that the result, marker included, fits in `max` bytes. */
export function Truncate(text: string, max: number): string {
	// Every UTF-16 unit is at least one byte, so a short enough string needs no walk.
	if (text.length * 3 <= max || (text.length <= max && Utf8Length(text) <= max)) return text;
	const marker = max >= MARKER.length ? MARKER : '';
	let bytes = marker.length;
	let out = '';
	for (const c of text) {
		bytes += Utf8Length(c);
		if (bytes > max) break;
		out += c;
	}
	return out + marker;
}

const ESCAPES: Readonly<Record<string, string>> = { '\n': '\\n', '\r': '\\r', '\t': '\\t' };

/** Escapes control characters, then truncates. */
export function SanitizeText(text: string, max: number): { text: string; truncated: boolean } {
	const head = text.length > max + 1 ? text.slice(0, max + 1) : text;
	// eslint-disable-next-line no-control-regex
	const escaped = head.replace(/[\u0000-\u001f\u007f-\u009f]/g, (c) => ESCAPES[c] ?? `\\u{${c.charCodeAt(0).toString(16)}}`);
	const cut = Truncate(escaped, max);
	return { text: cut, truncated: cut !== escaped || head !== text };
}

/** What replaces a number no wire format carries. */
export function NonFiniteText(value: number): string {
	return Number.isNaN(value) ? 'NaN' : value > 0 ? '+Inf' : '-Inf';
}

/** Whether a key can be stored: not empty, no control characters, within the limit. */
export function IsValidKey(key: string, limits: Readonly<ILimits> = DEFAULT_LIMITS): boolean {
	// eslint-disable-next-line no-control-regex
	return key !== '' && Utf8Length(key) <= limits.maxKeyBytes && !/[\u0000-\u001f\u007f-\u009f]/.test(key);
}

/**
 * The redacted, bounded form of one value, or `undefined` for a type that is not an attribute.
 * `cut` is called for each thing that was shortened.
 */
export function SanitizeValue(
	key: string,
	value: unknown,
	limits: Readonly<ILimits> = DEFAULT_LIMITS,
	cut: () => void = () => undefined,
): TAttributeValue | undefined {
	const text = (raw: string): string => {
		const result = SanitizeText(raw, limits.maxValueBytes);
		if (result.truncated) cut();
		return result.text;
	};
	const type = typeof value;
	if (type !== 'string' && type !== 'number' && type !== 'boolean' && type !== 'bigint' && !Array.isArray(value)) return undefined;
	if (IsSensitiveKey(key)) return REDACTED;
	if (typeof value === 'string') return text(RedactString(key, value));
	if (typeof value === 'number') return Number.isFinite(value) ? value : NonFiniteText(value);
	if (typeof value === 'boolean') return value;
	if (typeof value === 'bigint') return text(value.toString());
	const items = value as unknown[];
	if (items.length > limits.maxArrayLength) cut();
	return Object.freeze(items.slice(0, limits.maxArrayLength).map((item) => text(RedactText(String(item)))));
}

/** A frozen record without prototype, so that no key can reach `Object.prototype`. */
export function MakeAttributes(entries: Iterable<readonly [string, TAttributeValue]> = []): TAttributes {
	const record = Object.create(null) as Record<string, TAttributeValue>;
	for (const [key, value] of entries) record[key] = value;
	return Object.freeze(record);
}

/** The keys in code unit order, the order of every encoder. */
export function SortedKeys(record: object): string[] {
	return Object.keys(record).sort();
}

/**
 * Redacts and bounds an attribute set. Never throws. When there are too many, the keys sorting
 * last are dropped. `dropped` counts attributes lost, `truncated` the values shortened.
 */
export function NormalizeAttributes(
	input: unknown,
	limits: Readonly<ILimits> = DEFAULT_LIMITS,
	maxAttributes: number = limits.maxAttributes,
): { attributes: TAttributes; dropped: number; truncated: number } {
	const entries: [string, TAttributeValue][] = [];
	let dropped = 0;
	let truncated = 0;
	try {
		if (typeof input === 'object' && input !== null) {
			for (const key of SortedKeys(input)) {
				const raw = (input as Record<string, unknown>)[key];
				if (raw === undefined || raw === null) continue;
				const value =
					IsValidKey(key, limits) && entries.length < maxAttributes ? SanitizeValue(key, raw, limits, () => truncated++) : undefined;
				if (value === undefined) dropped++;
				else entries.push([key, value]);
			}
		}
	} catch {
		// A throwing getter or proxy loses the rest of the set.
		dropped++;
	}
	return { attributes: MakeAttributes(entries), dropped, truncated };
}
