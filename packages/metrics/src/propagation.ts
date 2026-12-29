import { IsValidSpanContext, type ISpanContext } from './context.js';

/** A `Headers`-like object or a plain record with lowercase names. */
export type TCarrier = { get(name: string): string | null | undefined; set(name: string, value: string): unknown } | object;

const TRACEPARENT = /^00-(?!0{32})([0-9a-f]{32})-(?!0{16})([0-9a-f]{16})-([0-9a-f]{2})$/;
const STATE_KEY = /^(?:[a-z][a-z0-9_*/-]{0,255}|[a-z0-9][a-z0-9_*/-]{0,240}@[a-z][a-z0-9_*/-]{0,13})$/;
const STATE_VALUE = /^[ -+\--<>-~]{0,255}[!-+\--<>-~]$/;
const MAX_MEMBERS = 32;
const MAX_STATE_LENGTH = 512;

function Read(carrier: TCarrier, name: string): string | undefined {
	const getter = (carrier as { get?: unknown }).get;
	const value: unknown =
		typeof getter === 'function'
			? getter.call(carrier, name)
			: Object.prototype.hasOwnProperty.call(carrier, name)
				? (carrier as Record<string, unknown>)[name]
				: undefined;
	return typeof value === 'string' ? value : undefined;
}

function Write(carrier: TCarrier, name: string, value: string): void {
	const setter = (carrier as { set?: unknown }).set;
	if (typeof setter === 'function') setter.call(carrier, name, value);
	else (carrier as Record<string, unknown>)[name] = value;
}

/** The normalised list, or `undefined` when a member breaks the grammar or a limit. */
function ParseTraceState(header: string | undefined): string | undefined {
	if (header === undefined || header.length > 4 * MAX_STATE_LENGTH) return undefined;
	const members: string[] = [];
	const keys = new Set<string>();
	for (const part of header.split(',')) {
		const member = part.replace(/^[ \t]+|[ \t]+$/g, '');
		if (member === '') continue;
		const equals = member.indexOf('=');
		const key = member.slice(0, equals);
		if (equals < 0 || !STATE_KEY.test(key) || !STATE_VALUE.test(member.slice(equals + 1)) || keys.has(key)) return undefined;
		keys.add(key);
		members.push(member);
	}
	const list = members.join(',');
	return members.length === 0 || members.length > MAX_MEMBERS || list.length > MAX_STATE_LENGTH ? undefined : list;
}

/** Writes `traceparent`, and `tracestate` when there is one. An invalid context writes nothing. */
export function Inject(context: ISpanContext, carrier: TCarrier): void {
	try {
		if (!IsValidSpanContext(context)) return;
		Write(carrier, 'traceparent', `00-${context.traceId}-${context.spanId}-${context.sampled ? '01' : '00'}`);
		const state = ParseTraceState(context.traceState);
		if (state !== undefined) Write(carrier, 'tracestate', state);
	} catch {
		// A carrier that refuses writes gets no context.
	}
}

/** Reads a remote context, or `undefined`. Never throws. */
export function Extract(carrier: TCarrier): ISpanContext | undefined {
	try {
		const header = Read(carrier, 'traceparent');
		// The length check also refuses a trailing newline, which `$` accepts.
		const match = header?.length === 55 ? TRACEPARENT.exec(header) : null;
		if (match === null) return undefined;
		const traceState = ParseTraceState(Read(carrier, 'tracestate'));
		return {
			traceId: match[1] as string,
			spanId: match[2] as string,
			sampled: (parseInt(match[3] as string, 16) & 1) === 1,
			remote: true,
			...(traceState === undefined ? {} : { traceState }),
		};
	} catch {
		return undefined;
	}
}
