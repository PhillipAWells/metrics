import { describe, expect, it } from 'vitest';

import { EncodeTraces } from '../src/export/otlp-traces.js';
import type { ISpanData } from '../src/trace/span.js';
import { Attributes, Resource, Vectors } from './helpers.js';

/* eslint-disable @typescript-eslint/no-explicit-any */
const { cases } = Vectors<{ cases: { name: string; input: { resource: any; spans: any[] }; expected: unknown }[] }>('otlp-traces');

function Spans(input: { resource: any; spans: any[] }): ISpanData[] {
	const resource = Resource(input.resource.attributes);
	return input.spans.map(({ traceId, spanId, traceState, events, links, ...span }) => ({
		...span,
		resource,
		context: { traceId, spanId, sampled: true, remote: false, ...(traceState === undefined ? {} : { traceState }) },
		startTimeUnixNano: BigInt(span.startTimeUnixNano),
		endTimeUnixNano: BigInt(span.endTimeUnixNano),
		attributes: Attributes(span.attributes),
		droppedAttributesCount: 0,
		events: events.map((event: any) => ({
			...event,
			timeUnixNano: BigInt(event.timeUnixNano),
			attributes: Attributes(event.attributes),
			droppedAttributesCount: 0,
		})),
		droppedEventsCount: 0,
		links: links.map(({ attributes, ...context }: any) => ({ context, attributes: Attributes(attributes), droppedAttributesCount: 0 })),
		droppedLinksCount: 0,
	}));
}

describe('otlp traces', () => {
	it.each(cases)('$name', ({ input, expected }) => expect(EncodeTraces(Spans(input))).toEqual(expected));
});
