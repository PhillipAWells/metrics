import type { ISpanContext } from '../context.js';
import type { TSpanKind } from '../sampling.js';
import type { ISpanData, TStatusCode } from '../trace/span.js';
import { GroupBy, KeyValues } from './otlp-common.js';

const KINDS: Readonly<Record<TSpanKind, number>> = { internal: 1, server: 2, client: 3, producer: 4, consumer: 5 };
const STATUS: Readonly<Record<TStatusCode, number>> = { unset: 0, ok: 1, error: 2 };

function Ids(context: ISpanContext): object {
	return {
		traceId: context.traceId,
		spanId: context.spanId,
		...(context.traceState === undefined ? {} : { traceState: context.traceState }),
	};
}

/** One OTLP `Span`. */
export function EncodeSpan(span: ISpanData): object {
	const { code, message } = span.status;
	return {
		...Ids(span.context),
		...(span.parentSpanId === undefined ? {} : { parentSpanId: span.parentSpanId }),
		name: span.name,
		kind: KINDS[span.kind],
		startTimeUnixNano: String(span.startTimeUnixNano),
		endTimeUnixNano: String(span.endTimeUnixNano),
		attributes: KeyValues(span.attributes),
		droppedAttributesCount: span.droppedAttributesCount,
		events: span.events.map((event) => ({
			timeUnixNano: String(event.timeUnixNano),
			name: event.name,
			attributes: KeyValues(event.attributes),
			droppedAttributesCount: event.droppedAttributesCount,
		})),
		droppedEventsCount: span.droppedEventsCount,
		links: span.links.map((link) => ({
			...Ids(link.context),
			attributes: KeyValues(link.attributes),
			droppedAttributesCount: link.droppedAttributesCount,
		})),
		droppedLinksCount: span.droppedLinksCount,
		status: { code: STATUS[code], ...(message === undefined ? {} : { message }) },
	};
}

/** An `ExportTraceServiceRequest`, grouped by resource and then by sorted scope. */
export function EncodeTraces(spans: readonly ISpanData[]): object {
	return {
		resourceSpans: [...GroupBy(spans, (span) => span.resource)].map(([resource, group]) => {
			const scopes = GroupBy(group, (span) => span.scope);
			return {
				resource: { attributes: KeyValues(resource.attributes) },
				scopeSpans: [...scopes.keys()]
					.sort()
					.map((name) => ({ scope: { name }, spans: (scopes.get(name) as ISpanData[]).map(EncodeSpan) })),
			};
		}),
	};
}
