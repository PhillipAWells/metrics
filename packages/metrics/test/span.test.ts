import { describe, expect, it } from 'vitest';

import { DEFAULT_LIMITS } from '../src/attributes.js';
import { NonRecordingSpan, RecordingSpan, type ISpanData } from '../src/trace/span.js';
import { ManualClock, RESOURCE } from './helpers.js';

const context = { traceId: 'a'.repeat(32), spanId: 'b'.repeat(16), sampled: true, remote: false };

function Start(limits = {}): { span: RecordingSpan; ended: ISpanData[]; dropped: number[]; clock: ManualClock } {
	const ended: ISpanData[] = [];
	const dropped: number[] = [];
	const clock = new ManualClock();
	const span = new RecordingSpan({
		scope: 's',
		resource: RESOURCE,
		context,
		parentSpanId: undefined,
		name: 'GET https://u:p@a.example/x?q=1',
		kind: 'client',
		attributes: { a: 1 },
		links: [{ context }, { context }],
		clock,
		limits: { ...DEFAULT_LIMITS, ...limits },
		onEnd: (data, count) => {
			ended.push(data);
			dropped.push(count);
		},
	});
	return { span, ended, dropped, clock };
}

describe('span', () => {
	it('applies limits, counts drops and ends once', () => {
		const { span, ended, dropped, clock } = Start({ maxAttributes: 2, maxEventsPerSpan: 1, maxLinksPerSpan: 1 });
		span.SetAttribute('b', 2);
		span.SetAttribute('b', 3);
		span.SetAttribute('c', 4);
		span.AddEvent('one', { k: 'v' });
		span.AddEvent('two');
		clock.Ms += 250;
		expect(span.IsRecording()).toBe(true);
		span.End();
		span.End();
		span.SetAttribute('d', 1);
		span.AddEvent('three');
		expect(span.IsRecording()).toBe(false);
		expect(ended).toHaveLength(1);
		expect(dropped).toEqual([3]);
		const [data] = ended;
		expect(data).toMatchObject({ droppedAttributesCount: 1, droppedEventsCount: 1, droppedLinksCount: 1 });
		expect({ ...data?.attributes }).toEqual({ a: 1, b: 3 });
		expect(data?.name).toBe('GET https://a.example/x');
		expect(data!.endTimeUnixNano - data!.startTimeUnixNano).toBe(250_000_000n);
	});

	it('records errors as redacted text', () => {
		const { span, ended } = Start();
		const error = new Error('fetch https://u:p@a.example/?token=1 failed', { cause: 'timeout' });
		span.RecordError(error);
		span.RecordError({ secret: 'x' });
		span.End();
		const [first, second] = ended[0]!.events;
		expect({ ...first?.attributes }).toEqual({
			'exception.message': 'fetch https://a.example/ failed: timeout',
			'exception.type': 'Error',
		});
		expect(second?.attributes['exception.message']).toBe('non-error object');
		expect(ended[0]?.status).toEqual({ code: 'unset' });
	});

	it('lets ok be final', () => {
		const { span, ended } = Start();
		span.SetStatus('unset');
		span.SetStatus('error', 'see //x and https://a.example/?k=1');
		span.SetStatus('ok');
		span.SetStatus('error', 'late');
		span.End();
		expect(ended[0]?.status).toEqual({ code: 'ok' });
		const other = Start();
		other.span.SetStatus('error', 'https://a.example/?k=1');
		other.span.End();
		expect(other.ended[0]?.status).toEqual({ code: 'error', message: 'https://a.example/' });
	});

	it('carries only its context when not recording', () => {
		const span = new NonRecordingSpan(context);
		span.SetAttribute();
		span.AddEvent();
		span.RecordError();
		span.SetStatus();
		span.End();
		expect([span.IsRecording(), span.Context()]).toEqual([false, context]);
	});
});
