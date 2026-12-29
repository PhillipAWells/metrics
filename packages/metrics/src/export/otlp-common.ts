/** OTLP/JSON pieces shared by metrics and traces. 64-bit integers are decimal strings. */
import { NonFiniteText, SortedKeys, type TAttributes, type TAttributeValue } from '../attributes.js';

/** A safe integer is an `intValue`, any other number a `doubleValue`. */
function AnyValue(value: TAttributeValue): object {
	if (typeof value === 'string') return { stringValue: value };
	if (typeof value === 'boolean') return { boolValue: value };
	if (typeof value === 'number') {
		if (Number.isSafeInteger(value)) return { intValue: String(value) };
		return Number.isFinite(value) ? { doubleValue: value } : { stringValue: NonFiniteText(value) };
	}
	return { arrayValue: { values: value.map((item) => ({ stringValue: item })) } };
}

export function KeyValues(attributes: TAttributes): object[] {
	return SortedKeys(attributes).map((key) => ({ key, value: AnyValue(attributes[key] as TAttributeValue) }));
}

/** A double in proto3 JSON. */
export function Double(value: number): number | string {
	if (Number.isFinite(value)) return value;
	return Number.isNaN(value) ? 'NaN' : value > 0 ? 'Infinity' : '-Infinity';
}

/** Groups in order of first appearance. */
export function GroupBy<T, K>(items: readonly T[], key: (item: T) => K): Map<K, T[]> {
	const groups = new Map<K, T[]>();
	for (const item of items) {
		const group = groups.get(key(item));
		if (group === undefined) groups.set(key(item), [item]);
		else group.push(item);
	}
	return groups;
}

/** The count of a `partialSuccess` reply; 0 for anything else, including a malformed body. */
export function PartialSuccess(body: string, field: 'rejectedDataPoints' | 'rejectedSpans'): number {
	try {
		const count = Number((JSON.parse(body) as { partialSuccess?: Record<string, unknown> }).partialSuccess?.[field] ?? 0);
		return Number.isSafeInteger(count) && count > 0 ? count : 0;
	} catch {
		return 0;
	}
}
