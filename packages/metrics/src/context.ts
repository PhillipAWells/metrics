/** The part of a span that travels between processes. */
export interface ISpanContext {
	/** 32 lowercase hex characters. */
	readonly traceId: string;
	/** 16 lowercase hex characters. */
	readonly spanId: string;
	readonly sampled: boolean;
	/** True when it was read from a carrier. */
	readonly remote: boolean;
	/** The W3C `tracestate` list, unchanged. */
	readonly traceState?: string;
}

/** Whether the ids have the right form and are not all zero. */
export function IsValidSpanContext(context: unknown): context is ISpanContext {
	const { traceId, spanId } = (context ?? {}) as Partial<ISpanContext>;
	return (
		typeof traceId === 'string' &&
		typeof spanId === 'string' &&
		/^(?!0{32})[0-9a-f]{32}$/.test(traceId) &&
		/^(?!0{16})[0-9a-f]{16}$/.test(spanId)
	);
}
